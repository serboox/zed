use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fs::MTime;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, Subscription, Task, WeakEntity,
};
use language::{Buffer, Diagnostic, DiagnosticSourceKind, LanguageServerId, Point};
use project::Project;
use project::lsp_store::DocumentDiagnosticsUpdate;
use task::{SpawnInTerminal, TaskId};
use tempfile::TempDir;
use terminal::{Modes, TaskStatus, Terminal};
use terminal_view::TerminalView;
use util::ResultExt as _;
use workspace::Workspace;

use crate::command_line::CommandLine;
use crate::coverage::{self, Coverage, CoveredFile, FileCoverage, Texts};
use crate::coverage_marks;
use crate::places::{Places, Wanted, file_of_a_module};
use crate::reading::TestOutput;
use crate::report::{Outcome, Report, Summary, Test, Tool};
use crate::tail::{Lines, Tail};

/// Tools print faster than anybody reads, and the text of a terminal is only to be had on the
/// thread that draws the window.
pub(crate) const READ_AT_MOST_EVERY: Duration = Duration::from_millis(250);

/// Most terminals never run a test, and those that do can wait so long to be noticed.
const LOOK_FOR_TESTS_EVERY: Duration = Duration::from_millis(500);

/// How many times longer than a read the pause after it is.
const PAUSE_PER_READ: u32 = 20;

/// The id the marks are filed under. There is no server behind it.
pub(crate) const TESTS_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1025);

/// With more failures than this it is not the lines they stopped at that are wrong.
const MOST_MARKS: usize = 200;

/// The results of terminals that are closed are kept, but not of all of them. The same goes
/// for what was run again.
const MOST_CLOSED: usize = 8;

/// The runs of tests in the terminals of one window.
pub struct TestRuns {
    workspace: WeakEntity<Workspace>,
    /// The one whose tests were started last is the last one.
    runs: Vec<Run>,
    marked: HashMap<PathBuf, Vec<Mark>>,
    /// The runs whose failed tests were run again, by the task that did it.
    run_again: Vec<(TaskId, Arc<Summary>)>,
    coverage: Option<Arc<Coverage>>,
    reports: Vec<AwaitedReport>,
    /// Goes with the window, and what the tools have left there does too.
    directory_of_the_reports: Option<TempDir>,
    reports_asked: usize,
    /// How many times the coverage was read or forgotten: only the last answer is shown.
    coverage_asked: usize,
    /// The files of the failed tests, or that there is none, since the last run began.
    found: Found,
    runs_begun: usize,
    marks_are_stale: bool,
    marking: Option<Task<()>>,
}

struct Run {
    id: EntityId,
    terminal: WeakEntity<Terminal>,
    tail: Tail,
    /// What was printed and is not read yet.
    news: Vec<News>,
    /// What was read of the lines that will not change any more. Away while it reads, which
    /// it does not do on the main thread.
    settled: Option<TestOutput>,
    /// The program has ended, and all it had to say was taken.
    is_over: bool,
    pause: Duration,
    pausing: Option<Task<()>>,
    directory: Option<PathBuf>,
    task: Option<Arc<SpawnInTerminal>>,
    results: Option<Results>,
    report_of_coverage: Option<ReportOfCoverage>,
    /// The results that the reader wants to see no more, though the terminal still shows them.
    forgotten: Option<Arc<Summary>>,
    _subscriptions: Vec<Subscription>,
}

/// What a tool writes when it has run the tests.
struct ReportOfCoverage {
    file: PathBuf,
    /// The lines of the report are those of the files as they are when the run begins.
    texts: Texts,
    began: SystemTime,
}

/// What came of a run, and how it was started.
#[derive(Clone)]
pub(crate) struct Results {
    pub(crate) summary: Arc<Summary>,
    pub(crate) directory: Option<PathBuf>,
    pub(crate) task: Option<Arc<SpawnInTerminal>>,
    /// The run whose failed tests are run again here. Most tools do not name those that pass.
    pub(crate) again_of: Option<Arc<Summary>>,
    /// The task whose tests are run here for the coverage.
    pub(crate) instead_of: Option<Arc<SpawnInTerminal>>,
}

/// What a tool will write about the coverage.
#[derive(Clone)]
pub(crate) struct AwaitedReport {
    pub(crate) task: TaskId,
    pub(crate) file: PathBuf,
    pub(crate) instead_of: Option<Arc<SpawnInTerminal>>,
}

impl Results {
    /// Some tools print nothing at the end, so in a shell only a test that is known to run
    /// tells that the run goes on.
    pub(crate) fn is_running(&self) -> bool {
        let is_known = self.task.is_some() || self.summary.counts.running > 0;
        is_known && !self.summary.report.is_over
    }

    /// Whether the tests have run to their end, and did not fail before they began.
    fn has_run(&self) -> bool {
        let summary = &self.summary;
        let is_known = |test: &Test| !test.name.is_empty() && !test.group.ends_with("._FailedTest");
        summary.report.is_over
            && summary.failed().all(is_known)
            && summary.counts.failed + summary.counts.passed + summary.counts.groups > 0
    }

    /// Whether the tests were chosen by name, so that a package may have others.
    fn is_of_some_tests(&self) -> bool {
        let line = self.task.as_deref().and_then(CommandLine::of);
        line.is_some_and(|line| {
            line.commands().flatten().any(|word| {
                let name = word.read.trim_start_matches('-');
                let name = name.split('=').next().unwrap_or(name);
                word.read.starts_with('-') && matches!(name, "run" | "skip")
            })
        })
    }
}

/// A line that a failed test stopped at.
#[derive(Debug, Clone)]
struct Mark {
    test: String,
    message: String,
    line: u32,
    range: lsp::Range,
}

/// What a terminal shows that it did not when it was looked at the last time.
#[derive(Default)]
struct News {
    lines: Lines,
    /// For a program that has ended, what is to be said of the tests that have not.
    unfinished: Option<Outcome>,
}

type Found = HashMap<Wanted, Option<PathBuf>>;

#[derive(Default)]
struct RunsOfWindows(HashMap<EntityId, Entity<TestRuns>>);

impl Global for RunsOfWindows {}

/// Never reads the workspace itself, which may be the one that asks.
pub(crate) fn runs_of(workspace: &Entity<Workspace>, cx: &mut App) -> Entity<TestRuns> {
    let id = workspace.entity_id();
    if let Some(runs) = cx.default_global::<RunsOfWindows>().0.get(&id) {
        return runs.clone();
    }
    let handle = workspace.downgrade();
    let runs = cx.new(|_| TestRuns {
        workspace: handle,
        runs: Vec::new(),
        marked: HashMap::new(),
        run_again: Vec::new(),
        coverage: None,
        reports: Vec::new(),
        directory_of_the_reports: None,
        reports_asked: 0,
        coverage_asked: 0,
        found: Found::default(),
        runs_begun: 0,
        marks_are_stale: false,
        marking: None,
    });
    cx.default_global::<RunsOfWindows>()
        .0
        .insert(id, runs.clone());
    cx.observe_release(workspace, move |workspace, cx| {
        cx.default_global::<RunsOfWindows>().0.remove(&id);
        coverage_marks::forget(workspace.project().entity_id(), cx);
    })
    .detach();
    runs
}

pub(crate) fn follow_the_terminal_of(view: &mut TerminalView, cx: &mut Context<TerminalView>) {
    let Some(workspace) = view.workspace().upgrade() else {
        return;
    };
    let runs = runs_of(&workspace, cx);
    let terminal = view.terminal().clone();
    runs.update(cx, |runs, cx| runs.follow(&terminal, cx));
    // A task that is run again puts another terminal into the same tab.
    cx.observe_self(move |view, cx| {
        let terminal = view.terminal().clone();
        runs.update(cx, |runs, cx| runs.follow(&terminal, cx));
    })
    .detach();
}

/// The reader that has read them, and what is known now of the last run of tests if that is
/// more than before.
fn read(
    mut settled: TestOutput,
    news: Vec<News>,
    before: Option<Arc<Summary>>,
) -> (TestOutput, Option<Arc<Summary>>) {
    let mut unsettled = "";
    let mut unfinished = None;
    for news in &news {
        if news.lines.is_anew {
            settled = settled.anew(before.as_ref().map(|before| before.report.number));
        }
        settled.read(&news.lines.settled);
        unsettled = &news.lines.unsettled;
        unfinished = news.unfinished;
    }
    let mut output = settled.clone();
    match unfinished {
        Some(outcome) => {
            output.read(unsettled);
            output.ended(outcome);
        }
        // The last line may be only the beginning of what it will be.
        None => output.read(
            unsettled
                .rsplit_once('\n')
                .map_or("", |(whole_lines, _)| whole_lines),
        ),
    }
    let Some(mut summary) = output.into_report().map(Report::summed_up) else {
        return (settled, None);
    };
    if let Some(before) = before.filter(|before| before.report.number == summary.report.number) {
        if before.tells_the_same(&summary) {
            return (settled, None);
        }
        // The screen was cleared between two looks at it, and all of the run was there.
        if !before.may_go_on_as(&summary) {
            settled.count_from(before.report.number);
            summary.report.number += 1;
        }
    }
    (settled, Some(Arc::new(summary)))
}

impl TestRuns {
    pub(crate) fn latest(&self) -> Option<&Results> {
        self.runs.iter().rev().find_map(|run| run.results.as_ref())
    }

    /// Remembers what a task runs again, to know what has passed when it has.
    pub(crate) fn will_run_again(&mut self, task: TaskId, summary: Arc<Summary>) {
        self.run_again.retain(|(known, _)| *known != task);
        self.run_again.push((task, summary));
        let too_many = self.run_again.len().saturating_sub(MOST_CLOSED);
        self.run_again.drain(..too_many);
    }

    /// A new directory for what a tool writes about the coverage.
    pub(crate) fn directory_for_a_report(&mut self) -> anyhow::Result<PathBuf> {
        let all = match self.directory_of_the_reports.take() {
            Some(directory) => directory,
            None => tempfile::Builder::new().prefix("coverage-").tempdir()?,
        };
        self.reports_asked += 1;
        let directory = all.path().join(self.reports_asked.to_string());
        self.directory_of_the_reports = Some(all);
        std::fs::create_dir(&directory)?;
        Ok(directory)
    }

    /// Reads what the tests cover from a file each time that a task has written it.
    pub(crate) fn wait_for_a_report(&mut self, report: AwaitedReport) {
        self.reports.push(report);
    }

    fn report_of(&self, task: Option<&SpawnInTerminal>) -> Option<&AwaitedReport> {
        let task = &task?.id;
        self.reports.iter().find(|report| report.task == *task)
    }

    pub(crate) fn coverage(&self) -> Option<Arc<Coverage>> {
        self.coverage.clone()
    }

    fn show_the_coverage(&mut self, coverage: Option<Arc<Coverage>>, cx: &mut Context<Self>) {
        self.coverage = coverage.clone();
        cx.notify();
        let workspace = self.workspace.clone();
        // The window itself may be the one that asks.
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                coverage_marks::show(&workspace, coverage, cx);
            }
        });
    }

    fn read_the_coverage(
        &mut self,
        report: ReportOfCoverage,
        directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project(cx) else {
            return;
        };
        self.coverage_asked += 1;
        let asked = self.coverage_asked;
        let places = Places::of(project.read(cx), cx);
        let ReportOfCoverage { file, texts, began } = report;

        cx.spawn(async move |runs, cx| {
            let reading = cx.background_spawn(async move {
                let text = places.text_of(&file).await?;
                places.remove(&file).await.log_err();
                let mut files = covered_files(&text, &places, directory.as_deref()).await;
                for file in &mut files {
                    let is_older = |written: &MTime| written.timestamp_for_user() <= began;
                    file.written = file.written.filter(is_older);
                }
                anyhow::Ok(Coverage::new(files, texts))
            });
            // The tool says in its terminal what has kept it from writing a report.
            let coverage = reading.await.log_err();
            runs.update(cx, |runs, cx| {
                if runs.coverage_asked == asked {
                    let coverage = coverage.filter(|coverage| !coverage.files.is_empty());
                    runs.show_the_coverage(coverage.map(Arc::new), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn forget_the_results(&mut self, cx: &mut Context<Self>) {
        self.runs.retain(|run| run.terminal.is_upgradable());
        for run in &mut self.runs {
            if let Some(results) = run.results.take() {
                run.forgotten = Some(results.summary);
            }
            run.report_of_coverage = None;
        }
        self.coverage_asked += 1;
        self.show_the_coverage(None, cx);
        self.mark_the_failures(cx);
        cx.notify();
    }

    fn follow(&mut self, terminal: &Entity<Terminal>, cx: &mut Context<Self>) {
        let id = terminal.entity_id();
        if self.runs.iter().any(|run| run.id == id) {
            return;
        }
        let subscriptions = vec![
            cx.subscribe(terminal, move |runs, _, event, cx| {
                if matches!(event, terminal::Event::Wakeup) {
                    runs.terminal_changed(id, cx);
                }
            }),
            // The end of a task comes with no wakeup.
            cx.observe(terminal, move |runs, _, cx| runs.terminal_changed(id, cx)),
            cx.observe_release(terminal, move |runs, terminal, cx| {
                runs.terminal_closed(id, terminal, cx)
            }),
        ];
        self.runs.insert(
            0,
            Run {
                id,
                terminal: terminal.downgrade(),
                tail: Tail::default(),
                news: Vec::new(),
                settled: Some(TestOutput::default()),
                is_over: false,
                pause: READ_AT_MOST_EVERY,
                pausing: None,
                directory: None,
                task: None,
                results: None,
                report_of_coverage: None,
                forgotten: None,
                _subscriptions: subscriptions,
            },
        );
        let task = terminal.read(cx).task().map(|task| &task.spawned_task);
        if let Some(file) = self.report_of(task).map(|report| report.file.clone()) {
            let runs = cx.weak_entity();
            // The window itself may be the one that asks.
            cx.defer(move |cx| {
                runs.update(cx, |runs, cx| runs.tests_begin_to_read(id, file, cx))
                    .ok();
            });
        }
    }

    /// Remembers the texts of the files, whose lines the report will tell of.
    fn tests_begin_to_read(&mut self, id: EntityId, file: PathBuf, cx: &mut Context<Self>) {
        let project = self.project(cx);
        let buffers = project.map(|project| project.read(cx).opened_buffers(cx));
        let buffers = buffers.into_iter().flatten();
        let texts = buffers.map(|buffer| {
            let buffer = buffer.read(cx);
            (buffer.remote_id(), buffer.saved_version().clone())
        });
        let texts = texts.collect();
        if let Some(run) = self.run_mut(id) {
            let began = SystemTime::now();
            run.report_of_coverage = Some(ReportOfCoverage { file, texts, began });
        }
    }

    fn run_mut(&mut self, id: EntityId) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.id == id)
    }

    fn terminal_changed(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let Some(run) = self.run_mut(id) else {
            return;
        };
        if run.is_over || run.pausing.is_some() {
            return;
        }
        let pause = run.pause;
        run.pausing = Some(cx.spawn(async move |runs, cx| {
            cx.background_executor().timer(pause).await;
            runs.update(cx, |runs, cx| {
                if let Some(run) = runs.run_mut(id) {
                    run.pausing = None;
                    if let Some(terminal) = run.terminal.upgrade() {
                        run.listen_to(terminal.read(cx), false);
                    }
                }
                runs.read_the_news_of(id, cx);
            })
            .ok();
        }));
    }

    /// A tab that closes after a task, or that the next one takes, does not undo its results.
    fn terminal_closed(&mut self, id: EntityId, terminal: &Terminal, cx: &mut Context<Self>) {
        if let Some(run) = self.run_mut(id).filter(|run| !run.is_over) {
            run.listen_to(terminal, true);
        }
        self.read_the_news_of(id, cx);
        self.forget_the_oldest_closed();
    }

    fn forget_the_oldest_closed(&mut self) {
        let is_closed = |run: &Run| run.is_over && !run.terminal.is_upgradable();
        let is_read = |run: &Run| run.news.is_empty() && run.settled.is_some();
        self.runs
            .retain(|run| !is_closed(run) || run.results.is_some() || !is_read(run));
        let closed = self.runs.iter().filter(|run| is_closed(run)).count();
        let mut too_many = closed.saturating_sub(MOST_CLOSED);
        self.runs.retain(|run| {
            let goes = too_many > 0 && is_closed(run);
            too_many -= usize::from(goes);
            !goes
        });
    }

    fn read_the_news_of(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let Some(run) = self.run_mut(id).filter(|run| !run.news.is_empty()) else {
            return;
        };
        // What comes while something is read has its turn after it.
        let Some(settled) = run.settled.take() else {
            return;
        };
        let news = std::mem::take(&mut run.news);
        let has_ended = news.iter().any(|news| news.unfinished.is_some());

        let shown = run.results.as_ref().map(|results| results.summary.clone());
        let before = shown.or_else(|| run.forgotten.clone());
        cx.spawn(async move |runs, cx| {
            let reading = cx.background_spawn(async move { read(settled, news, before) });
            let (settled, summary) = reading.await;
            runs.update(cx, |runs, cx| {
                let report = runs.run_mut(id).and_then(|run| {
                    run.settled = Some(settled);
                    // Some tools write it after all that they print.
                    let report = run.report_of_coverage.take_if(|_| has_ended)?;
                    Some((report, run.directory.clone()))
                });
                if let Some(summary) = summary {
                    runs.take_in(id, summary, cx);
                }
                if let Some((report, directory)) = report {
                    runs.read_the_coverage(report, directory, cx);
                }

                runs.read_the_news_of(id, cx);
                runs.forget_the_oldest_closed();
            })
            .ok();
        })
        .detach();
    }

    fn take_in(&mut self, id: EntityId, summary: Arc<Summary>, cx: &mut Context<Self>) {
        let Some(at) = self.runs.iter().position(|run| run.id == id) else {
            return;
        };
        let instead_of = self.report_of(self.runs[at].task.as_deref());
        let instead_of = instead_of.and_then(|report| report.instead_of.clone());
        let run = &mut self.runs[at];
        let number = summary.report.number;
        let forgotten = run.forgotten.as_ref();
        if forgotten.is_some_and(|forgotten| forgotten.report.number == number) {
            return;
        }
        let run_again = run.task.as_ref().and_then(|task| {
            let known = self.run_again.iter().find(|(known, _)| *known == task.id);
            known.map(|(_, summary)| summary.clone())
        });

        let before = run.results.replace(Results {
            summary,
            directory: run.directory.clone(),
            task: run.task.clone(),
            again_of: run_again,
            instead_of,
        });

        if before.is_none_or(|before| before.summary.report.number != number) {
            let run = self.runs.remove(at);
            self.runs.push(run);
            self.found.clear();
            self.runs_begun += 1;
        }
        self.mark_the_failures(cx);
        cx.notify();
    }

    fn mark_the_failures(&mut self, cx: &mut Context<Self>) {
        self.marks_are_stale = true;
        if self.marking.is_some() {
            return;
        }
        self.marking = Some(cx.spawn(async move |runs, cx| {
            while let Ok(Some((places, results, mut found, runs_begun))) =
                runs.update(cx, |runs, cx| runs.what_to_mark(cx))
            {
                let looking = cx.background_spawn(async move {
                    let marks = marks_of(&places, &results, &mut found).await;
                    (marks, found)
                });
                let (marks, found) = looking.await;
                runs.update(cx, |runs, cx| {
                    // Another run has made the files anew, or may have.
                    if runs.runs_begun == runs_begun {
                        runs.found = found;
                    }
                    runs.show_the_marks(marks, cx)
                })
                .ok();
            }
        }));
    }

    fn what_to_mark(&mut self, cx: &App) -> Option<(Places, Vec<Results>, Found, usize)> {
        let project = self.project(cx);
        // The files of a remote project are not at hand, and neither is what marks them.
        let project = project.filter(|project| project.read(cx).is_local());
        let is_stale = std::mem::take(&mut self.marks_are_stale);
        let Some(project) = project.filter(|_| is_stale) else {
            self.marking = None;
            return None;
        };
        let latest_first = self.runs.iter().rev();
        let results = latest_first.filter_map(|run| run.results.clone());
        let places = Places::of(project.read(cx), cx);
        Some((
            places,
            results.collect(),
            self.found.clone(),
            self.runs_begun,
        ))
    }

    fn project(&self, cx: &App) -> Option<Entity<Project>> {
        let workspace = self.workspace.upgrade()?;
        Some(workspace.read(cx).project().clone())
    }

    fn show_the_marks(&mut self, marks: HashMap<PathBuf, Vec<Mark>>, cx: &mut Context<Self>) {
        let Some(project) = self.project(cx) else {
            return;
        };
        let before = std::mem::replace(&mut self.marked, marks);
        let files: HashSet<&PathBuf> = before.keys().chain(self.marked.keys()).collect();
        let lsp_store = project.read(cx).lsp_store();
        lsp_store.update(cx, |lsp_store, cx| {
            for path in files {
                let marks = self.marked.get(path).map_or(&[][..], Vec::as_slice);
                let before = before.get(path).map_or(&[][..], Vec::as_slice);
                let is_known = |mark: &Mark| before.iter().any(|known| known.is_same(mark));
                if marks.len() == before.len() && marks.iter().all(is_known) {
                    continue;
                }
                let Ok(uri) = lsp::Uri::from_file_path(path) else {
                    continue;
                };
                let fresh = marks.iter().filter(|mark| !is_known(mark));
                let diagnostics: Vec<lsp::Diagnostic> = fresh.map(Mark::diagnostic).collect();
                let sources = diagnostics.iter().filter_map(|mark| mark.source.clone());
                let update = DocumentDiagnosticsUpdate {
                    // The tests have run with what is on the disk, and the buffer may differ.
                    disk_based_sources: Cow::Owned(sources.collect()),
                    diagnostics: lsp::PublishDiagnosticsParams {
                        uri,
                        diagnostics,
                        version: None,
                    },
                    result_id: None,
                    registration_id: None,
                    server_id: TESTS_SERVER_ID,
                };
                // What was marked before may have been moved by edits since, so it stays
                // where it is.
                let stays = |_: &lsp::Uri, known: &Diagnostic, _: &App| {
                    marks
                        .iter()
                        .any(|mark| is_known(mark) && mark.is_told_by(known))
                };
                lsp_store
                    .merge_lsp_diagnostics(DiagnosticSourceKind::Other, vec![update], stays, cx)
                    .log_err();
            }
        });
    }
}

impl Run {
    fn listen_to(&mut self, terminal: &Terminal, is_closing: bool) {
        let began = Instant::now();
        // A program that draws the whole screen prints no lines.
        let is_drawn = terminal.last_content.mode.contains(Modes::ALT_SCREEN);
        let lines = match is_drawn {
            true => None,
            false => self.tail.read(|row| terminal.content_from_row(row)),
        };
        let is_running = self.results.as_ref().is_some_and(Results::is_running);
        let pause = match is_running {
            true => READ_AT_MOST_EVERY,
            false => LOOK_FOR_TESTS_EVERY,
        };
        self.pause = pause.max(began.elapsed() * PAUSE_PER_READ);

        let unfinished = match terminal.task().map(|task| task.status) {
            Some(TaskStatus::Completed { success: true }) => Some(Outcome::Passed),
            // The test that ran when the program broke down.
            Some(TaskStatus::Completed { success: false }) => Some(Outcome::Failed),
            Some(TaskStatus::Unknown) => Some(Outcome::Skipped),
            Some(TaskStatus::Running) | None => is_closing.then_some(Outcome::Skipped),
        };
        self.is_over = unfinished.is_some();
        if lines.is_none() && !self.is_over {
            return;
        }
        if let (None, Some(task)) = (&self.task, terminal.task()) {
            self.task = Some(Arc::new(task.spawned_task.clone()));
        }
        let of_the_task = self.task.as_ref().and_then(|task| task.cwd.clone());
        self.directory = of_the_task.or_else(|| terminal.working_directory());
        self.news.push(News {
            lines: lines.unwrap_or_else(|| self.tail.unchanged()),
            unfinished,
        });
    }
}

impl Mark {
    fn is_same(&self, other: &Self) -> bool {
        self.test == other.test && self.message == other.message && self.line == other.line
    }

    fn source(&self) -> String {
        source_of_marks(&self.test)
    }

    fn is_told_by(&self, diagnostic: &Diagnostic) -> bool {
        diagnostic.source.as_deref() == Some(self.source().as_str())
            && diagnostic.message.as_str() == self.message
    }

    fn diagnostic(&self) -> lsp::Diagnostic {
        lsp::Diagnostic {
            range: self.range,
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            source: Some(self.source()),
            message: self.message.clone().into(),
            ..Default::default()
        }
    }
}

/// The lines of the tests that failed when they were run last, in whatever terminal that was.
async fn marks_of(
    places: &Places,
    latest_first: &[Results],
    found: &mut Found,
) -> HashMap<PathBuf, Vec<Mark>> {
    let mut later = Later::default();
    let mut stopped = Vec::new();
    for results in latest_first {
        let report = &results.summary.report;
        for test in results.summary.failed() {
            let is_news = !later.tells_of(report.tool, test);
            let wanted = Wanted::of(report, test, results.directory.as_deref());
            if let Some(wanted) = wanted.filter(|_| is_news && stopped.len() < MOST_MARKS) {
                stopped.push((wanted, test));
            }
        }
        later.take_in(results);
    }
    if stopped.is_empty() {
        return HashMap::new();
    }
    let wanted: HashSet<Wanted> = stopped
        .iter()
        .map(|(wanted, _)| wanted)
        .filter(|wanted| !found.contains_key(wanted))
        .cloned()
        .collect();
    if !wanted.is_empty() {
        let mut files = places.find(wanted.clone()).await;
        found.extend(wanted.into_iter().map(|wanted| {
            let file = files.remove(&wanted);
            (wanted, file)
        }));
    }
    let mut by_file: HashMap<&PathBuf, Vec<&Test>> = HashMap::new();
    for (wanted, test) in &stopped {
        let file = found.get(wanted).and_then(Option::as_ref);
        if let Some(path) = file.filter(|path| places.has(path)) {
            by_file.entry(path).or_default().push(test);
        }
    }
    let mut marks = HashMap::new();
    for (path, tests) in by_file {
        let Some(text) = places.text_of(path).await.log_err() else {
            continue;
        };
        let of_the_file: Vec<Mark> = tests
            .into_iter()
            .filter_map(|test| mark_on(&text, test))
            .collect();
        marks.insert(path.clone(), of_the_file);
    }
    marks
}

/// What was told by the runs after some other one, which has nothing more to say of it.
#[derive(Default)]
struct Later<'a> {
    tests: HashMap<&'a str, Vec<(Tool, &'a str)>>,
    /// Nothing more is said of the tests of a package of Go that passes, unless it is asked
    /// for.
    passed_as_a_whole: Vec<(Tool, &'a str)>,
}

impl<'a> Later<'a> {
    fn take_in(&mut self, results: &'a Results) {
        let tool = results.summary.report.tool;
        let is_whole = !results.is_of_some_tests();
        for test in results.summary.tests() {
            let group = (tool, test.group.as_str());
            if !test.name.is_empty() {
                let known = self.tests.entry(test.name.as_str()).or_default();
                known.push(group);
            } else if is_whole && test.outcome == Outcome::Passed {
                self.passed_as_a_whole.push(group);
            }
        }
        // Whatever was run again and has not failed has passed.
        let Some(before) = results.again_of.as_deref().filter(|_| results.has_run()) else {
            return;
        };
        for test in before.failed().filter(|test| !test.name.is_empty()) {
            let known = self.tests.entry(test.name.as_str()).or_default();
            known.push((before.report.tool, test.group.as_str()));
        }
    }

    fn tells_of(&self, tool: Tool, test: &Test) -> bool {
        let is_its_group = |group: &(Tool, &str)| is_the_same_group(*group, (tool, &test.group));
        let named = self.tests.get(test.name.as_str());
        named.is_some_and(|groups| groups.iter().any(is_its_group))
            || self.passed_as_a_whole.iter().any(is_its_group)
    }
}

/// Two tools that can run the same tests do not call what holds them the same.
fn is_the_same_group((tool, group): (Tool, &str), (other_tool, other): (Tool, &str)) -> bool {
    if tool == other_tool {
        return group == other;
    }
    match (tool, other_tool) {
        // `example.com/shop/till` is `till` for the other one.
        (Tool::Go, Tool::Gotestsum) => Path::new(group).ends_with(other),
        (Tool::Gotestsum, Tool::Go) => Path::new(other).ends_with(group),
        // And `tests/opening.rs` is `shop::opening`.
        (Tool::Cargo, Tool::Nextest) | (Tool::Nextest, Tool::Cargo) => {
            let last = |group: &str| -> String {
                let last = group.rsplit([':', '/']).next().unwrap_or(group);
                last.strip_suffix(".rs").unwrap_or(last).to_string()
            };
            last(group) == last(other)
        }
        _ => false,
    }
}

/// The files of a project that a tool tells of. Those of libraries are left out, and all of them
/// if the tests are of another project.
pub(crate) async fn covered_files(
    text: &str,
    places: &Places,
    directory: Option<&Path>,
) -> Vec<CoveredFile> {
    let directory = match directory {
        Some(directory) => match places.as_in_the_project(directory).await {
            Some(directory) => Some(directory),
            None => return Vec::new(),
        },
        None => None,
    };
    let directory = directory.as_deref();
    let modules = match coverage::is_of_go(text) {
        true => places.modules_of_go(directory).await,
        false => Vec::new(),
    };
    let mut files: Vec<(PathBuf, FileCoverage)> = Vec::new();
    let mut wanted: HashMap<Wanted, FileCoverage> = HashMap::new();
    let told = coverage::read(text).into_iter();
    for (name, coverage) in told.filter(|(_, coverage)| coverage.all > 0) {
        match file_of_a_module(&name, &modules, directory) {
            Some(path) => files.push((path, coverage)),
            None => {
                wanted.insert(Wanted::source(&name, directory), coverage);
            }
        }
    }
    for (source, path) in places.find(wanted.keys().cloned().collect()).await {
        files.extend(wanted.remove(&source).map(|coverage| (path, coverage)));
    }
    let mut covered = Vec::new();
    for (path, coverage) in files {
        if places.has(&path)
            && let Some(written) = places.written(&path).await
        {
            covered.push(CoveredFile {
                path,
                coverage,
                written: Some(written),
            });
        }
    }
    covered
}

/// The row that a failed test has stopped at, where it is marked. It moves with the text.
pub(crate) fn marked_row(buffer: &Buffer, test: &str) -> Option<u32> {
    let source = source_of_marks(test);
    let snapshot = buffer.snapshot();
    let whole = Point::zero()..snapshot.max_point();
    let mut marks = snapshot.diagnostics_in_range::<_, Point>(whole, false);
    let mark = marks.find(|mark| mark.diagnostic.source.as_ref() == Some(&source))?;
    Some(mark.range.start.row)
}

fn source_of_marks(test: &str) -> String {
    format!("test {test}")
}

/// The line that a test stopped at, from its first letter to its last.
fn mark_on(text: &str, test: &Test) -> Option<Mark> {
    let line = test.place.as_ref()?.line;
    let row = line.checked_sub(1)?;
    let content = text.lines().nth(row as usize)?;
    let length_of = |text: &str| text.encode_utf16().count() as u32;
    let indentation = content.len() - content.trim_start().len();
    let from = lsp::Position::new(row, length_of(content.get(..indentation)?));
    let to = lsp::Position::new(row, length_of(content.trim_end()));
    let name = match test.name.as_str() {
        "" => test.group.as_str(),
        name => name,
    };
    Some(Mark {
        test: name.to_string(),
        message: match test.message.as_str() {
            "" => "This test has failed".to_string(),
            message => message.to_string(),
        },
        line,
        range: lsp::Range::new(from, to.max(from)),
    })
}

#[cfg(test)]
mod tests {
    use crate::report::{Place, Report};

    use super::*;

    #[test]
    fn a_mark_goes_from_the_first_letter_to_the_last() {
        let mut report = Report::new(Tool::Go);
        let test = report.finish("example.com/shop", "TestTill", Outcome::Failed);
        test.message = "got 3, want 4".to_string();
        let mut at = |line| {
            test.place = Some(Place {
                file: "till_test.go".to_string(),
                line,
            });
            mark_on("one\n\t\u{43f}\u{43e}\u{440}\u{430}()  \n", test)
        };
        let mark = at(2).expect("a mark");
        assert_eq!(
            mark.range,
            lsp::Range::new(lsp::Position::new(1, 1), lsp::Position::new(1, 7))
        );
        assert_eq!(mark.source(), "test TestTill");
        assert_eq!(mark.message, "got 3, want 4");
        assert!(at(3).is_none());
        assert!(at(0).is_none());
    }

    #[test]
    fn two_tools_do_not_call_a_package_the_same() {
        let is_same = |one: (Tool, &str), two: (Tool, &str)| {
            assert_eq!(is_the_same_group(one, two), is_the_same_group(two, one));
            is_the_same_group(one, two)
        };
        assert!(is_same(
            (Tool::Go, "example.com/shop/till"),
            (Tool::Gotestsum, "till")
        ));
        assert!(!is_same(
            (Tool::Go, "example.com/shop/one/store"),
            (Tool::Go, "example.com/shop/two/store")
        ));
        assert!(!is_same(
            (Tool::Go, "example.com/shop/one/store"),
            (Tool::Gotestsum, "two/store")
        ));
        assert!(is_same(
            (Tool::Cargo, "tests/opening.rs"),
            (Tool::Nextest, "shop::opening")
        ));
        assert!(is_same((Tool::Cargo, "shop"), (Tool::Nextest, "shop")));
        assert!(!is_same((Tool::Cargo, "shop"), (Tool::Cargo, "shelf")));
    }

    fn results(text: &str, line: Option<&str>) -> Results {
        let mut output = TestOutput::default();
        output.read(text);
        let report = output.into_report().expect("a run of tests");
        Results {
            summary: Arc::new(report.summed_up()),
            directory: None,
            again_of: None,
            instead_of: None,
            task: line.map(|line| {
                Arc::new(SpawnInTerminal {
                    command: Some(line.to_string()),
                    ..SpawnInTerminal::default()
                })
            }),
        }
    }

    #[test]
    fn a_package_that_passes_as_a_whole_has_no_failures_left() {
        let failed = results(
            "--- FAIL: TestA (0.00s)\nFAIL\nFAIL\texample.com/one/store\t0.1s\n",
            None,
        );
        let test = failed.summary.failed().next().expect("a failed test");
        for (text, line, is_outdated) in [
            ("ok  \texample.com/one/store\t0.1s\n", None, true),
            ("ok  \texample.com/two/store\t0.1s\n", None, false),
            // Others of its tests were run, and nobody has said which.
            (
                "ok  \texample.com/one/store\t0.1s\n",
                Some("go test -run TestB ./..."),
                false,
            ),
            (
                "--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/one/store\t0.1s\n",
                None,
                true,
            ),
        ] {
            let run = results(text, line);
            let mut later = Later::default();
            later.take_in(&run);
            assert_eq!(
                later.tells_of(Tool::Go, test),
                is_outdated,
                "{text} {line:?}"
            );
        }
    }

    #[test]
    fn what_was_run_again_and_has_not_failed_has_passed() {
        let two = "FAILED a.py::test_one - assert 1\nFAILED a.py::test_two - assert 1\n2 failed in 0.1s\n";
        let first = results(two, None);
        for (text, left) in [
            ("2 passed in 0.1s\n", &[][..]),
            (
                "FAILED a.py::test_two - assert 1\n1 failed, 1 passed in 0.1s\n",
                &[],
            ),
            // Not one of them has run.
            (
                "ERROR a.py - ModuleNotFoundError\n1 error in 0.1s\n",
                &["test_one", "test_two"],
            ),
        ] {
            let mut again = results(text, None);
            again.again_of = Some(first.summary.clone());
            let mut later = Later::default();
            later.take_in(&again);
            let failed = first.summary.failed();
            let left_over: Vec<&str> = failed
                .filter(|test| !later.tells_of(Tool::Pytest, test))
                .map(|test| test.name.as_str())
                .collect();
            assert_eq!(left_over, left, "{text}");
        }
    }

    #[test]
    fn a_tool_that_draws_its_lines_anew_is_read_right() {
        let lines = |settled: &str, unsettled: &str| News {
            lines: Lines {
                is_anew: false,
                settled: settled.to_string(),
                unsettled: unsettled.to_string(),
            },
            unfinished: None,
        };
        let counts_of = |summary: Option<Arc<Summary>>| {
            let counts = summary.expect("it is news").counts;
            (counts.failed, counts.passed)
        };
        let start = " RUN  v1.6.0 /w\n\n";
        let (settled, none) = read(
            TestOutput::default(),
            vec![lines(
                "",
                &format!("{start} ❯ a.test.js 1/3\n Test Files 0\n$"),
            )],
            None,
        );
        assert_eq!(none, None);
        let (settled, summary) = read(
            settled,
            vec![lines(
                "",
                &format!("{start} ✓ a.test.js > one 3ms\n × a.test.js > two 3ms\n$"),
            )],
            None,
        );
        assert_eq!(counts_of(summary.clone()), (1, 1));
        // The same lines have gone up above the screen, which is no news.
        let (settled, none) = read(
            settled,
            vec![lines(
                &format!("{start} ✓ a.test.js > one 3ms\n × a.test.js > two 3ms\n"),
                "$",
            )],
            summary.clone(),
        );
        assert_eq!(none, None);
        // Another run that ends the same way is.
        let same = format!("{start} \u{2713} a.test.js > one 3ms\n \u{d7} a.test.js > two 3ms\n");
        let (settled, again) = read(settled, vec![lines(&same, "$")], summary.clone());
        let again = again.expect("it is news");
        let first = summary.expect("it was news");
        assert_eq!(again.report.number, first.report.number + 1);
        let summary = again;
        // Neither is a screen that is cleared, and what follows it is another run.
        let cleared = News {
            lines: Lines {
                is_anew: true,
                ..Lines::default()
            },
            unfinished: None,
        };
        let (settled, none) = read(settled, vec![cleared], Some(summary.clone()));
        assert_eq!(none, None);
        let (_, next) = read(
            settled,
            vec![lines("", &format!("{start} ✓ a.test.js > one 3ms\n$"))],
            Some(summary.clone()),
        );
        let next = next.expect("it is news");
        assert_eq!((next.counts.failed, next.counts.passed), (0, 1));
        assert!(next.report.number > summary.report.number);
    }
}
