use std::backtrace::Backtrace;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Local};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{ActionStatistics, App, AppContext as _, ThreadTaskStatistics};
use ui::{Color, IconName, LabelSize, prelude::*};
use util::ResultExt as _;
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::notifications::{NotificationId, NotifyTaskExt as _, show_app_notification};
use workspace::{OpenOptions as HowToOpen, OpenVisible};

const MOST_ACTIONS: usize = 30;
const MOST_REPORTS: usize = 10;
const MOST_IN_ONE_SESSION: usize = 3;
const LONGEST_MESSAGE: usize = 300;

/// In seconds. An editor that is silent for so long is taken for one that stays so.
const LONG_SILENCE: u64 = 15;
const SECONDS_BETWEEN_ASKS: u64 = 4;

const ENDING: &str = ".txt";
const ENDING_OF_SEEN: &str = ".seen.txt";
const MESSAGE: &str = "Message: ";

struct Session {
    version: String,
    started: Instant,
    main_thread: ThreadId,
}

static SESSION: OnceLock<Session> = OnceLock::new();

/// The names of what was done last, and when. What was typed is not among it.
static LAST_ACTIONS: Mutex<VecDeque<(DateTime<Local>, &'static str)>> = Mutex::new(VecDeque::new());

fn kept_in() -> PathBuf {
    paths::logs_dir().join("reports")
}

/// Keeps a report of a panic in a file of its own. Nothing of it reaches the log, and what
/// is written to the standard error of an editor started from the desktop is seen by nobody.
pub(crate) fn install(version: String) {
    let is_new = SESSION
        .set(Session {
            version,
            started: Instant::now(),
            main_thread: thread::current().id(),
        })
        .is_ok();
    if !is_new {
        return;
    }
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        static WRITTEN: AtomicUsize = AtomicUsize::new(0);
        let ends_the_editor = is_the_main_thread();
        if (ends_the_editor || WRITTEN.fetch_add(1, Ordering::Relaxed) < MOST_IN_ONE_SESSION)
            && let Err(error) = write_about_a_panic(info, ends_the_editor)
        {
            eprintln!("no report of the panic was written: {error:#}");
        }
        before(info);
    }));
}

fn is_the_main_thread() -> bool {
    SESSION
        .get()
        .is_some_and(|session| session.main_thread == thread::current().id())
}

fn write_about_a_panic(info: &PanicHookInfo, ends_the_editor: bool) -> Result<()> {
    let backtrace = Backtrace::force_capture();
    remember(&gpui::profiler::take_action_stats());
    let current = thread::current();
    let report = Report {
        kind: match ends_the_editor {
            true => Kind::Crash,
            false => Kind::Failure,
        },
        at: Local::now(),
        thread: current.name().unwrap_or("without a name").to_string(),
        message: info
            .payload_as_str()
            .unwrap_or("a panic without words")
            .to_string(),
        place: info.location().map(ToString::to_string),
    };
    let (_, mut file) = report.write_to(&kept_in())?;
    // The names of the functions take a while to look up, and what is written by now stays
    // whatever becomes of that.
    writeln!(file, "\n## Backtrace\n\n{backtrace}")?;
    Ok(())
}

/// Takes down what was done since it was asked the last time. Nothing is known of what took
/// less than a tenth of a millisecond.
pub(crate) fn remember(actions: &ActionStatistics) {
    let now = Local::now();
    let mut done: Vec<_> = actions
        .longest_runtimes(true)
        .map(|action| (now - action.start.elapsed(), action.name))
        .collect();
    done.sort_by_key(|(at, _)| *at);
    let mut last = LAST_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    for (at, name) in done {
        add_action(&mut last, at, name);
    }
}

fn add_action(
    last: &mut VecDeque<(DateTime<Local>, &'static str)>,
    at: DateTime<Local>,
    name: &'static str,
) {
    // One that still runs is told of again and again.
    let is_known = last.iter().rev().any(|(known_at, known)| {
        *known == name && (at - *known_at).abs() < chrono::TimeDelta::milliseconds(100)
    });
    if is_known {
        return;
    }
    last.push_back((at, name));
    while last.len() > MOST_ACTIONS {
        last.pop_front();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The main thread panicked, and the editor is gone.
    Crash,
    /// Another thread did. The editor may have gone on.
    Failure,
    Hang,
}

impl Kind {
    fn in_a_file_name(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Failure => "failure",
            Self::Hang => "hang",
        }
    }

    fn of_a_file(name: &str) -> Option<Self> {
        [Self::Crash, Self::Failure, Self::Hang]
            .into_iter()
            .find(|kind| name.contains(kind.in_a_file_name()))
    }

    fn told(self) -> &'static str {
        match self {
            Self::Crash => "The editor stopped unexpectedly",
            Self::Failure => "Something failed in the background of the editor",
            Self::Hang => "The editor did not answer any more",
        }
    }
}

struct Report {
    kind: Kind,
    at: DateTime<Local>,
    thread: String,
    message: String,
    place: Option<String>,
}

impl Report {
    fn write_to(&self, directory: &Path) -> Result<(PathBuf, File)> {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        static NUMBER: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "{}-{}-{}-{}{ENDING}",
            self.at.format("%Y-%m-%d_%H-%M-%S%.3f"),
            self.kind.in_a_file_name(),
            NUMBER.fetch_add(1, Ordering::Relaxed),
            std::process::id(),
        );
        let path = directory.join(name);
        let actions = LAST_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let text = self.text(SESSION.get(), &actions)?;
        let mut file =
            File::create_new(&path).with_context(|| format!("creating {}", path.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok((path, file))
    }

    fn text(
        &self,
        session: Option<&Session>,
        actions: &VecDeque<(DateTime<Local>, &'static str)>,
    ) -> Result<String> {
        let mut text = String::new();
        writeln!(
            text,
            "# {} on {}\n",
            self.kind.told(),
            self.at.format("%d %b %Y at %H:%M:%S")
        )?;
        writeln!(text, "{MESSAGE}{}", self.message)?;
        if let Some(place) = &self.place {
            writeln!(text, "Place: {place}")?;
        }
        writeln!(text, "Thread: {}", self.thread)?;
        if let Some(session) = session {
            let minutes = session.started.elapsed().as_secs() / 60;
            writeln!(text, "Version: {}", session.version)?;
            writeln!(text, "Started: {minutes} minutes before")?;
        }
        writeln!(text, "\n## What was done last\n")?;
        if actions.is_empty() {
            writeln!(text, "Nothing is known.")?;
        }
        for (at, name) in actions.iter().rev() {
            writeln!(text, "{}  {name}", at.format("%H:%M:%S"))?;
        }
        Ok(text)
    }
}

/// Asks the main thread for an answer now and then, and counts the seconds without one. What
/// it is stuck in need not be a task or an action: drawing is neither.
pub(crate) struct Pulse {
    asks: mpsc::UnboundedSender<()>,
    answers: Arc<AtomicUsize>,
    asked: usize,
    seconds_to_rest: u64,
    /// Counted by the looks, one a second. A clock would count the hours in which the
    /// computer slept as well.
    seconds_of_silence: u64,
}

impl Pulse {
    pub(crate) fn new(cx: &mut App) -> Self {
        let (asks, mut asked) = mpsc::unbounded();
        let answers = Arc::new(AtomicUsize::new(0));
        cx.spawn({
            let answers = answers.clone();
            async move |_| {
                while asked.next().await.is_some() {
                    answers.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .detach();
        Self {
            asks,
            answers,
            asked: 0,
            seconds_to_rest: 0,
            seconds_of_silence: 0,
        }
    }

    fn look(&mut self) -> u64 {
        if self.answers.load(Ordering::Relaxed) < self.asked {
            self.seconds_of_silence += 1;
            return self.seconds_of_silence;
        }
        self.seconds_of_silence = 0;
        if self.seconds_to_rest > 0 {
            self.seconds_to_rest -= 1;
        } else if self.asks.unbounded_send(()).is_ok() {
            self.asked += 1;
            self.seconds_to_rest = SECONDS_BETWEEN_ASKS;
        }
        0
    }
}

/// Writes a report while the editor does not answer: whoever has to end it by force leaves
/// nothing else behind.
struct HangWatch {
    told: Option<(PathBuf, u64)>,
    is_over: bool,
}

static HANGS: Mutex<HangWatch> = Mutex::new(HangWatch {
    told: None,
    is_over: false,
});

/// To be called once a second.
pub(crate) fn look_for_a_hang(
    pulse: &mut Pulse,
    tasks: &[ThreadTaskStatistics],
    actions: &ActionStatistics,
    main_thread: ThreadId,
) {
    let silence = pulse.look();
    let task = tasks
        .iter()
        .find(|thread| thread.thread_id == main_thread)
        .and_then(|thread| {
            thread
                .stats
                .longest_poll_times
                .iter()
                .max_by_key(|task| task.poll_duration())
        })
        .map(|task| (task.location.to_string(), task.poll_duration()));
    let action = actions
        .longest_runtimes(true)
        .max_by_key(|action| action.runtime())
        .map(|action| (action.name.to_string(), action.runtime()));
    let place = [task, action]
        .into_iter()
        .flatten()
        .max_by_key(|(_, lasts)| *lasts)
        .filter(|(_, lasts)| lasts.as_secs() >= LONG_SILENCE / 2)
        .map(|(place, _)| place);
    let mut hangs = HANGS.lock().unwrap_or_else(PoisonError::into_inner);
    hangs
        .update(&kept_in(), silence, place, what_the_main_thread_does)
        .log_err();
}

#[cfg(target_os = "linux")]
fn what_the_main_thread_does() -> Option<String> {
    use super::stack_of_a_thread::{stack_of, state_of};

    // The system gives the first thread the number of its process.
    let thread = libc::pid_t::try_from(std::process::id()).log_err()?;
    let state = state_of(thread).log_err().unwrap_or("nothing is known");
    let stack = stack_of(thread).unwrap_or_else(|error| format!("{error:#}\n"));
    Some(format!("Seen from outside, {state}.\n\n{stack}"))
}

#[cfg(not(target_os = "linux"))]
fn what_the_main_thread_does() -> Option<String> {
    None
}

/// An editor that is closed as usual has answered.
fn no_hang_is_left() {
    let mut hangs = HANGS.lock().unwrap_or_else(PoisonError::into_inner);
    hangs.update(&kept_in(), 0, None, || None).log_err();
    hangs.is_over = true;
}

impl HangWatch {
    fn update(
        &mut self,
        directory: &Path,
        silence: u64,
        place: Option<String>,
        what_it_does: impl FnOnce() -> Option<String>,
    ) -> Result<()> {
        if self.is_over {
            return Ok(());
        }
        if silence < LONG_SILENCE {
            if let Some((path, lasted)) = self.told.take() {
                let mut file = OpenOptions::new().append(true).open(&path)?;
                writeln!(file, "\nIt went on after {lasted} seconds.")?;
                // Whoever waited knows of it.
                mark_as_seen(&path)?;
            }
            return Ok(());
        }
        if let Some((_, lasted)) = &mut self.told {
            *lasted = silence;
            return Ok(());
        }
        let report = Report {
            kind: Kind::Hang,
            at: Local::now(),
            thread: "main".to_string(),
            message: format!("no answer for {silence} seconds"),
            place,
        };
        let (path, mut file) = report.write_to(directory)?;
        self.told = Some((path, silence));
        // What is written by now stays whatever becomes of the rest.
        if let Some(what) = what_it_does() {
            writeln!(file, "\n## What the main thread did\n\n{what}")?;
        }
        Ok(())
    }
}

fn mark_as_seen(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("a report without a name")?;
    let seen = path.with_file_name(format!(
        "{}{ENDING_OF_SEEN}",
        name.strip_suffix(ENDING).unwrap_or(name)
    ));
    std::fs::rename(path, &seen).with_context(|| format!("renaming {}", path.display()))?;
    Ok(seen)
}

/// Whether the editor that wrote a report still runs beside this one.
fn is_of_a_running_editor(report: &Path) -> bool {
    let number = report
        .file_name()
        .and_then(|name| name.to_str()?.strip_suffix(ENDING)?.rsplit('-').next())
        .and_then(|number| number.parse().ok());
    let Some(number) = number.filter(|number| *number != std::process::id()) else {
        return false;
    };
    let written_at = report
        .metadata()
        .and_then(|known| known.modified())
        .log_err()
        .and_then(|at| at.duration_since(UNIX_EPOCH).log_err());
    let Some(written_at) = written_at else {
        return false;
    };
    let editor = sysinfo::Pid::from_u32(number);
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[editor]),
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    // Another program may have the number by now.
    system
        .process(editor)
        .is_some_and(|process| process.start_time() <= written_at.as_secs())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Unseen {
    path: PathBuf,
    /// `The editor stopped unexpectedly`
    title: String,
    /// `24 Dec 2026 at 15:30:12`
    at: String,
    message: String,
    /// How many more there are.
    others: usize,
}

/// The report to tell of, and all of them are taken for seen from now on. The oldest go.
fn take_unseen(directory: &Path) -> Result<Option<Unseen>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("looking for reports"),
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.log_err()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(ENDING))
        .collect();
    // The names begin with the time.
    names.sort();
    let too_many = names.len().saturating_sub(MOST_REPORTS);
    for name in names.drain(..too_many) {
        std::fs::remove_file(directory.join(name)).log_err();
    }

    let mut unseen = Vec::new();
    for name in names.iter().filter(|name| !name.ends_with(ENDING_OF_SEEN)) {
        let kind = Kind::of_a_file(name);
        let path = directory.join(name);
        if kind == Some(Kind::Hang) && is_of_a_running_editor(&path) {
            // It may answer yet.
            continue;
        }
        unseen.push((kind, mark_as_seen(&path)?));
    }
    // What ended the editor says more than what failed beside it.
    let chosen = unseen
        .iter()
        .rev()
        .find(|(kind, _)| matches!(kind, Some(Kind::Crash | Kind::Hang)))
        .or(unseen.last());
    let Some((_, path)) = chosen else {
        return Ok(None);
    };
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let title = text.lines().next().unwrap_or_default();
    let title = title.trim_start_matches("# ");
    let (title, at) = title.rsplit_once(" on ").unwrap_or((title, ""));
    let message = text
        .lines()
        .find_map(|line| line.strip_prefix(MESSAGE))
        .unwrap_or_default();
    Ok(Some(Unseen {
        path: path.clone(),
        title: title.to_string(),
        at: at.to_string(),
        message: message.chars().take(LONGEST_MESSAGE).collect(),
        others: unseen.len() - 1,
    }))
}

/// Tells of what the last session left behind, once.
pub(crate) fn show_what_was_left(cx: &mut App) {
    cx.on_app_quit(|_| {
        no_hang_is_left();
        async {}
    })
    .detach();
    show_what_is_left_in(kept_in(), cx);
}

fn show_what_is_left_in(directory: PathBuf, cx: &mut App) {
    let looking = cx.background_spawn(async move { take_unseen(&directory) });
    cx.spawn(async move |cx| {
        if let Some(unseen) = looking.await.log_err().flatten() {
            cx.update(|cx| tell(unseen, cx));
        }
    })
    .detach();
}

struct WhatHappened;

fn tell(unseen: Unseen, cx: &mut App) {
    show_app_notification(NotificationId::unique::<WhatHappened>(), cx, move |cx| {
        let workspace = cx.weak_entity();
        let path = unseen.path.clone();
        let title = unseen.title.clone();
        let others = match unseen.others {
            0 => None,
            1 => Some("There is one more report beside it.".to_string()),
            others => Some(format!("There are {others} more reports beside it.")),
        };
        let below: Vec<String> = [unseen.at.clone(), unseen.message.clone()]
            .into_iter()
            .chain(others)
            .collect();
        cx.new(|cx| {
            MessageNotification::new_from_builder(cx, move |_, _| {
                v_flex()
                    .gap_1()
                    .debug_selector(|| "WHAT-HAPPENED".to_string())
                    .child(Label::new(title.clone()))
                    .children(below.iter().map(|line| {
                        Label::new(line.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    }))
                    .into_any_element()
            })
            .primary_message("Show Report")
            .button_style(ButtonStyle::Outlined)
            .primary_icon(IconName::File)
            .primary_on_click(move |window, cx| {
                let path = path.clone();
                let workspace = workspace.clone();
                window.defer(cx, move |window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let options = HowToOpen {
                                visible: Some(OpenVisible::None),
                                ..Default::default()
                            };
                            workspace
                                .open_abs_path(path, options, window, cx)
                                .detach_and_notify_err(workspace.weak_handle(), window, cx);
                        })
                        .log_err();
                });
            })
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    fn at(second: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 24, 15, 30, second)
            .single()
            .expect("a time")
    }

    fn report(kind: Kind, second: u32) -> Report {
        Report {
            kind,
            at: at(second),
            thread: "main".to_string(),
            message: "cannot read the till".to_string(),
            place: Some("crates/till/src/till.rs:12:5".to_string()),
        }
    }

    #[test]
    fn a_report_says_what_was_done_last() {
        let mut actions = VecDeque::new();
        for (second, name) in [(1, "editor::Newline"), (4, "till::Open"), (4, "till::Open")] {
            add_action(&mut actions, at(second), name);
        }
        let text = report(Kind::Crash, 5)
            .text(None, &actions)
            .expect("it is written");
        assert_eq!(
            text,
            "# The editor stopped unexpectedly on 24 Dec 2026 at 15:30:05\n\n\
             Message: cannot read the till\nPlace: crates/till/src/till.rs:12:5\nThread: main\n\n\
             ## What was done last\n\n15:30:04  till::Open\n15:30:01  editor::Newline\n"
        );
        for second in 0..60 {
            add_action(&mut actions, at(second), "editor::MoveDown");
        }
        assert_eq!(actions.len(), MOST_ACTIONS);
    }

    #[test]
    fn a_report_is_told_of_once_and_old_ones_go() {
        let directory = tempfile::tempdir().expect("a directory");
        let kept = directory.path().join("reports");
        assert_eq!(take_unseen(&kept).expect("nothing is there"), None);

        report(Kind::Crash, 5).write_to(&kept).expect("a report");
        report(Kind::Failure, 6).write_to(&kept).expect("a report");
        let unseen = take_unseen(&kept).expect("they are read").expect("one");
        assert_eq!(
            (
                unseen.title.as_str(),
                unseen.at.as_str(),
                unseen.message.as_str(),
                unseen.others
            ),
            (
                "The editor stopped unexpectedly",
                "24 Dec 2026 at 15:30:05",
                "cannot read the till",
                1
            )
        );
        assert!(unseen.path.is_file());
        assert_eq!(take_unseen(&kept).expect("they are read"), None);

        for second in 10..30 {
            report(Kind::Failure, second)
                .write_to(&kept)
                .expect("a report");
        }
        let unseen = take_unseen(&kept).expect("they are read").expect("one");
        assert_eq!(unseen.others, MOST_REPORTS - 1);
        let left = std::fs::read_dir(&kept).expect("the directory").count();
        assert_eq!(left, MOST_REPORTS);
    }

    fn silent_for(watch: &mut HangWatch, seconds: u64, directory: &Path) {
        let place = Some("till::Open".to_string());
        watch
            .update(directory, seconds, place, || Some("it waits".to_string()))
            .expect("what is to be written is written");
    }

    #[test]
    fn a_hang_is_told_of_where_it_did_not_end() {
        let directory = tempfile::tempdir().expect("a directory");
        let kept = directory.path().join("reports");
        let mut watch = HangWatch {
            told: None,
            is_over: false,
        };
        silent_for(&mut watch, LONG_SILENCE - 1, &kept);
        assert!(!kept.exists());
        for seconds in LONG_SILENCE..40 {
            silent_for(&mut watch, seconds, &kept);
        }
        silent_for(&mut watch, 0, &kept);
        assert_eq!(take_unseen(&kept).expect("they are read"), None);
        let written = std::fs::read_dir(&kept)
            .expect("the directory")
            .map(|entry| std::fs::read_to_string(entry.expect("a file").path()).expect("text"))
            .collect::<Vec<_>>();
        assert_eq!(written.len(), 1);
        for told in [
            "Message: no answer for 15 seconds\nPlace: till::Open\n",
            "\n## What the main thread did\n\nit waits\n",
            "\nIt went on after 39 seconds.\n",
        ] {
            assert!(written[0].contains(told), "{told} in {}", written[0]);
        }

        silent_for(&mut watch, 20, &kept);
        let unseen = take_unseen(&kept).expect("they are read").expect("one");
        assert_eq!(unseen.message, "no answer for 20 seconds");
    }

    #[test]
    fn a_hang_of_an_editor_that_still_runs_is_left_to_it() {
        let directory = tempfile::tempdir().expect("a directory");
        let kept = directory.path();
        // The process that is always there stands for another editor.
        let waits = kept.join("2026-12-24_15-30-05.000-hang-0-1.txt");
        let gone = kept.join("2026-12-24_15-30-04.000-hang-0-1.txt");
        for (path, written_at) in [(&waits, None), (&gone, Some(UNIX_EPOCH))] {
            let (written, file) = report(Kind::Hang, 5).write_to(kept).expect("a report");
            if let Some(at) = written_at {
                file.set_modified(at).expect("another time");
            }
            std::fs::rename(written, path).expect("another name");
        }
        let unseen = take_unseen(kept).expect("they are read").expect("one");
        if cfg!(target_os = "linux") {
            assert_eq!(unseen.others, 0);
            assert!(waits.exists());
        }
        assert!(!gone.exists());
    }

    #[gpui::test]
    fn the_main_thread_is_asked_for_an_answer(cx: &mut gpui::TestAppContext) {
        let mut pulse = cx.update(|cx| Pulse::new(cx));
        let mut seconds = |number: usize| (0..number).map(|_| pulse.look()).collect::<Vec<_>>();
        assert_eq!(seconds(4), [0, 1, 2, 3]);
        cx.run_until_parked();
        // It is left alone for a while after an answer.
        assert_eq!(seconds(7), [0, 0, 0, 0, 0, 1, 2]);
        cx.run_until_parked();
        assert_eq!(seconds(1), [0]);
    }

    #[gpui::test]
    async fn the_report_is_opened_from_its_notification(cx: &mut gpui::TestAppContext) {
        let app_state = cx.update(|cx| {
            let app_state = workspace::AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            app_state
        });
        let directory = tempfile::tempdir().expect("a directory");
        let (path, _) = report(Kind::Crash, 5)
            .write_to(directory.path())
            .expect("a report");
        let seen = path
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .replace(ENDING, ENDING_OF_SEEN);
        let text = std::fs::read_to_string(&path).expect("the report");
        app_state
            .fs
            .as_fake()
            .insert_tree(directory.path(), serde_json::json!({ (seen): text }))
            .await;

        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        cx.update(|cx| show_what_is_left_in(directory.path().to_path_buf(), cx));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.executor().allow_parking();
        cx.run_until_parked();

        assert!(cx.debug_bounds("WHAT-HAPPENED").is_some());
        let button = cx
            .debug_bounds("NOTIFICATION-PRIMARY")
            .expect("the button of the notification");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let editor = workspace
                .active_item_as::<editor::Editor>(cx)
                .expect("the report is open");
            assert!(editor.read(cx).text(cx).starts_with("# The editor stopped"));
        });
        assert!(cx.debug_bounds("WHAT-HAPPENED").is_none());
    }
}
