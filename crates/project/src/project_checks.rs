use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Output;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::channel::oneshot;
use futures::future;
use gpui::{App, Context, Global, Task};
use util::process::{GroupStop, output_of_group};

use crate::running_work::{RunningWorkRegistry, StopWork};

/// What a check of a project has to cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckScope {
    /// What these files can have changed the answer for.
    ChangedFiles(BTreeSet<PathBuf>),
    Whole,
}

impl CheckScope {
    pub fn of_file(path: PathBuf) -> Self {
        Self::ChangedFiles(BTreeSet::from([path]))
    }

    fn include(&mut self, other: CheckScope) {
        match (self, other) {
            (Self::Whole, _) => {}
            (Self::ChangedFiles(files), Self::ChangedFiles(others)) => files.extend(others),
            (this, Self::Whole) => *this = Self::Whole,
        }
    }
}

/// Runs of one tool over one project: a newer run replaces the one in
/// progress and takes over what that one did not finish.
pub struct ProjectChecks {
    tool: &'static str,
    root: Option<PathBuf>,
    /// Everything no finished run has covered yet. The first run of a session
    /// covers the whole project, so a check limited to the changed packages
    /// always has a complete answer to add to.
    uncovered: CheckScope,
    running: Option<RunningCheck>,
}

struct RunningCheck {
    stop: GroupStop,
    _task: Task<()>,
}

impl ProjectChecks {
    pub fn new(tool: &'static str) -> Self {
        Self {
            tool,
            root: None,
            uncovered: CheckScope::Whole,
            running: None,
        }
    }

    /// Ends the run in progress and prepares the one that replaces it. The
    /// caller starts it and hands its task to [`Self::started`].
    pub fn replace(&mut self, root: PathBuf, scope: CheckScope, cx: &mut App) -> CheckRun {
        self.stop();
        self.uncovered.include(scope);
        if self.root.as_ref() != Some(&root) {
            self.uncovered = CheckScope::Whole;
            self.root = Some(root.clone());
        }
        CheckRun {
            turns: cx
                .default_global::<Turns>()
                .0
                .entry((self.tool, root.clone()))
                .or_default()
                .clone(),
            root,
            scope: self.uncovered.clone(),
            stop: GroupStop::default(),
        }
    }

    pub fn started(&mut self, run: GroupStop, task: Task<()>, cx: &mut App) {
        let project = self.root.as_ref().and_then(|root| root.file_name());
        let project = project.unwrap_or_default().to_string_lossy();
        let name = format!("Checking {project} with {}", self.tool);
        // The task is dropped, and what the tool has started with it. The first half of an
        // answer must not be taken for the whole of it.
        let (stop, stopped) = oneshot::channel::<()>();
        let stop = Mutex::new(Some(stop));
        let stop: StopWork = Arc::new(move |_| {
            let stop = stop.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(stop) = stop {
                stop.send(()).ok();
            }
        });
        let listed = RunningWorkRegistry::add(cx, name, Some(stop));
        let task = cx.spawn(async move |_| {
            let stopped = async {
                if stopped.await.is_err() {
                    future::pending::<()>().await;
                }
            };
            future::select(task, pin!(stopped)).await;
            drop(listed);
        });
        self.running = Some(RunningCheck {
            stop: run,
            _task: task,
        });
    }

    /// The run in progress reached its end and its answer is shown.
    pub fn finished(&mut self) {
        self.uncovered = CheckScope::ChangedFiles(BTreeSet::new());
    }

    /// The run in progress could not answer, so nothing narrower than the
    /// whole project is known to be right any more.
    pub fn failed(&mut self) {
        self.uncovered = CheckScope::Whole;
    }

    pub fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.stop.stop();
        }
    }
}

/// The turn to run a tool in a directory, shared by every window: two windows
/// on one project would otherwise run the same check side by side.
#[derive(Default)]
struct Turns(HashMap<(&'static str, PathBuf), Arc<async_lock::Mutex<()>>>);

impl Global for Turns {}

type Turn = Arc<async_lock::MutexGuardArc<()>>;

/// One run that has not started a process yet.
pub struct CheckRun {
    pub root: PathBuf,
    pub scope: CheckScope,
    turns: Arc<async_lock::Mutex<()>>,
    stop: GroupStop,
}

impl CheckRun {
    pub fn stop_handle(&self) -> GroupStop {
        self.stop.clone()
    }

    /// Waits until no other run of this tool in this directory has a process
    /// left.
    pub async fn wait_for_turn(self) -> CheckTurn {
        let turn = Arc::new(self.turns.lock_arc().await);
        CheckTurn {
            root: self.root,
            scope: self.scope,
            stop: self.stop,
            turn,
        }
    }
}

/// The right to run the tool, held until its last process is gone.
#[derive(Clone)]
pub struct CheckTurn {
    pub root: PathBuf,
    pub scope: CheckScope,
    stop: GroupStop,
    turn: Turn,
}

impl CheckTurn {
    /// Runs `program` in the project's root. Dropping the future ends the
    /// program and everything it started.
    pub async fn output<Argument: AsRef<std::ffi::OsStr>>(
        &self,
        program: &Path,
        arguments: impl IntoIterator<Item = Argument>,
    ) -> Result<Output> {
        let mut command = util::command::new_std_command(program);
        command.current_dir(&self.root).args(arguments);
        output_of_group(command, &self.stop, self.turn.clone())
            .await
            .with_context(|| format!("running {} in {}", program.display(), self.root.display()))
    }
}

/// Calls `stop` when the entity goes away and when the application quits, so
/// a check does not outlive the window it was started for.
pub fn stop_with_owner<T: 'static>(stop: impl Fn() + 'static, cx: &Context<T>) {
    let stop = Rc::new(stop);
    cx.on_release({
        let stop = stop.clone();
        move |_, _| stop()
    })
    .detach();
    cx.on_app_quit(move |_, _| {
        stop();
        async {}
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn files(names: &[&str]) -> CheckScope {
        CheckScope::ChangedFiles(names.iter().map(PathBuf::from).collect())
    }

    #[gpui::test]
    fn a_run_covers_what_the_runs_it_replaced_did_not_finish(cx: &mut TestAppContext) {
        let root = PathBuf::from("/project");
        let mut checks = ProjectChecks::new("tool");
        let scope_after = |checks: &mut ProjectChecks, scope: CheckScope| {
            cx.update(|cx| checks.replace(root.clone(), scope, cx).scope)
        };

        assert_eq!(
            scope_after(&mut checks, files(&["a"])),
            CheckScope::Whole,
            "the first run of a session is the baseline"
        );
        assert_eq!(
            scope_after(&mut checks, files(&["a"])),
            CheckScope::Whole,
            "a baseline that was interrupted is still owed"
        );
        checks.finished();
        assert_eq!(scope_after(&mut checks, files(&["a"])), files(&["a"]));
        assert_eq!(
            scope_after(&mut checks, files(&["b"])),
            files(&["a", "b"]),
            "the interrupted check of `a` is not lost"
        );
        checks.finished();
        assert_eq!(scope_after(&mut checks, files(&["c"])), files(&["c"]));
        checks.failed();
        assert_eq!(scope_after(&mut checks, files(&["c"])), CheckScope::Whole);
    }

    #[gpui::test]
    fn another_root_starts_from_a_whole_check(cx: &mut TestAppContext) {
        let mut checks = ProjectChecks::new("tool");
        cx.update(|cx| {
            checks.replace(PathBuf::from("/one"), files(&["a"]), cx);
            checks.finished();
            let run = checks.replace(PathBuf::from("/two"), files(&["a"]), cx);
            assert_eq!(run.scope, CheckScope::Whole);
        });
    }

    #[gpui::test]
    fn a_check_is_stopped_when_what_it_was_started_for_goes_away(cx: &mut TestAppContext) {
        struct Owner;
        let stopped = Rc::new(Cell::new(0));
        let owner = cx.new(|cx| {
            let stopped = stopped.clone();
            stop_with_owner(move || stopped.set(stopped.get() + 1), cx);
            Owner
        });
        cx.run_until_parked();
        assert_eq!(stopped.get(), 0);
        drop(owner);
        cx.update(|_| {});
        cx.run_until_parked();
        assert_eq!(stopped.get(), 1);
    }

    #[cfg(unix)]
    fn wait_until(what: &str, cx: &mut TestAppContext, condition: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting until {what}"
            );
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn a_check_is_listed_and_stopped_from_there(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("a temporary directory");
        let root = directory.path().join("shop");
        std::fs::create_dir(&root).expect("the directory of the project");
        let mut checks = ProjectChecks::new("tool");
        let run = cx.update(|cx| checks.replace(root.clone(), CheckScope::Whole, cx));
        let stop = run.stop_handle();
        let answered = Arc::new(AtomicBool::new(false));
        let task = cx.background_executor.spawn({
            let answered = answered.clone();
            async move {
                let turn = run.wait_for_turn().await;
                let script = "trap 'touch stopped; exit 1' INT; touch started; sleep 30 & wait";
                turn.output(Path::new("/bin/sh"), ["-c", script]).await.ok();
                answered.store(true, Ordering::Relaxed);
            }
        });
        cx.update(|cx| checks.started(stop, task, cx));
        wait_until("the check is up", cx, || root.join("started").exists());
        cx.executor()
            .advance_clock(crate::running_work::WORTH_TELLING_AFTER);
        cx.run_until_parked();

        let listed = |cx: &mut TestAppContext| -> Vec<(usize, String)> {
            cx.update(|cx| {
                RunningWorkRegistry::all(cx)
                    .into_iter()
                    .map(|(id, work)| (id, work.name.to_string()))
                    .collect()
            })
        };
        let all = listed(cx);
        let [(id, name)] = all.as_slice() else {
            panic!("one check runs: {all:?}");
        };
        assert_eq!(name, "Checking shop with tool");
        cx.update(|cx| RunningWorkRegistry::stop(cx, *id));
        wait_until("the check is stopped", cx, || root.join("stopped").exists());
        for _ in 0..100 {
            cx.run_until_parked();
            if listed(cx).is_empty() {
                assert!(
                    !answered.load(Ordering::Relaxed),
                    "nobody reads what a stopped check has said"
                );
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("a check that has ended is still listed");
    }

    /// Two windows on one project, and two saves in one of them: at no moment
    /// do two processes of the tool run in that directory.
    #[cfg(unix)]
    #[gpui::test]
    async fn two_runs_of_one_tool_never_overlap(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("a temporary directory");
        let root = directory.path().to_path_buf();
        // `mkdir` fails where the directory is already there, which is where
        // another run is still alive. The trap runs on the interrupt.
        let script = "mkdir alive || { echo >> overlapped; exit 1; }; \
             trap 'sleep 0.2; rmdir alive; exit 1' INT; \
             echo >> started; sleep 30 & wait";

        let windows = [
            Rc::new(RefCell::new(ProjectChecks::new("tool"))),
            Rc::new(RefCell::new(ProjectChecks::new("tool"))),
        ];
        let start = |window: &Rc<RefCell<ProjectChecks>>, cx: &mut TestAppContext| {
            let run = cx.update(|cx| {
                window
                    .borrow_mut()
                    .replace(root.clone(), CheckScope::Whole, cx)
            });
            let stop = run.stop_handle();
            let task = cx.background_executor.spawn(async move {
                let turn = run.wait_for_turn().await;
                turn.output(Path::new("/bin/sh"), ["-c", script]).await.ok();
            });
            cx.update(|cx| window.borrow_mut().started(stop, task, cx));
        };
        let started = || {
            std::fs::read_to_string(root.join("started"))
                .map(|text| text.lines().count())
                .unwrap_or_default()
        };

        start(&windows[0], cx);
        wait_until("the first run is up", cx, || started() == 1);
        start(&windows[0], cx);
        wait_until("the second save's run is up", cx, || started() == 2);

        start(&windows[1], cx);
        for _ in 0..10 {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(started(), 2, "the other window waits for its turn");
        windows[0].borrow_mut().stop();
        wait_until("the other window's run is up", cx, || started() == 3);
        assert!(
            !root.join("overlapped").exists(),
            "a run started while another one was alive"
        );

        for window in &windows {
            window.borrow_mut().stop();
        }
        wait_until("the last process is gone", cx, || {
            !root.join("alive").exists()
        });
    }
}
