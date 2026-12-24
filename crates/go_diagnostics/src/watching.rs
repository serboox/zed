use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use gpui::{App, AppContext as _, AsyncApp, Entity, WeakEntity, actions};
use language::{Buffer, DiagnosticSourceKind};
use project::Project;
use project::buffer_store::BufferStoreEvent;
use project::project_checks::{CheckScope, CheckTurn, ProjectChecks, stop_with_owner};

use crate::fixing::Fixes;
use crate::packages::{LISTED, Packages};
use crate::{Reported, what_the_compiler_reported, what_vet_reported};

actions!(
    go_diagnostics,
    [
        /// Asks the Go toolchain what is wrong with this module and shows the
        /// answer, without a language server.
        Check
    ]
);

/// The id these diagnostics are filed under. There is no server behind it, in
/// the way `cargo_diagnostics` has none: the editor's diagnostics are keyed by
/// server, so a source that is not a server still needs an id. Chosen far
/// above any a running server would be assigned, and one apart from the SQL
/// validator's and cargo's.
pub(crate) const GO_SERVER_ID: language::LanguageServerId =
    language::LanguageServerId(usize::MAX - 1002);

/// Idle time after a save before the toolchain is asked. A save often comes in
/// a burst -- format-on-save writes, then a multi-file rename -- and each one
/// would otherwise start a build that the next one makes stale.
const SETTLE: Duration = Duration::from_millis(400);

/// Where the built binaries go, which is nowhere: `go build` writes an
/// executable for every main package unless told otherwise, and a diagnostics
/// check that litters the module with binaries is not one anybody would leave
/// on. `go` special-cases this path and skips the link entirely.
#[cfg(windows)]
const NOWHERE: &str = "NUL";
#[cfg(not(windows))]
const NOWHERE: &str = "/dev/null";

/// The source of a project's Go diagnostics: what it last reported, and what
/// it is running now.
struct Watching {
    /// Files that had diagnostics last time. A file that has been fixed has to
    /// be told so -- the editor keeps what it was last given until it is given
    /// something else, so a cleared file needs an empty report rather than
    /// silence.
    reported_in: HashSet<PathBuf>,
    checks: ProjectChecks,
}

impl Default for Watching {
    fn default() -> Self {
        Self {
            reported_in: HashSet::default(),
            checks: ProjectChecks::new("go"),
        }
    }
}

pub fn init(cx: &mut App) {
    // One store for the whole application rather than one per workspace: the
    // source that reads it is registered once, and a file belongs to
    // whichever run last reported on it.
    let fixes = Arc::new(Mutex::new(Fixes::default()));
    crate::fixing::init(fixes.clone(), cx);
    cx.observe_new(move |workspace: &mut workspace::Workspace, _, cx| {
        let project = workspace.project().clone();
        let watching = Rc::new(RefCell::new(Watching::default()));
        let fixes = fixes.clone();
        stop_with_owner(
            {
                let watching = watching.clone();
                move || watching.borrow_mut().checks.stop()
            },
            cx,
        );

        // Every buffer already open, and every one opened later. Collected
        // first: reading the store borrows the context that watching one needs
        // mutably.
        let already_open: Vec<Entity<Buffer>> =
            project.read(cx).buffer_store().read(cx).buffers().collect();
        for buffer in already_open {
            watch_one(&project, &buffer, &watching, &fixes, cx);
        }
        let buffer_store = project.read(cx).buffer_store().clone();
        cx.subscribe(&buffer_store, {
            // The store belongs to the project, so a strong handle here would
            // keep a closed project alive for good.
            let project = project.downgrade();
            let watching = watching.clone();
            let fixes = fixes.clone();
            move |_: &mut workspace::Workspace, _, event, cx| {
                if let BufferStoreEvent::BufferAdded(buffer) = event
                    && let Some(project) = project.upgrade()
                {
                    watch_one(&project, buffer, &watching, &fixes, cx);
                }
            }
        })
        .detach();

        workspace.register_action({
            let project = project.clone();
            let watching = watching.clone();
            let fixes = fixes.clone();
            move |_, _: &Check, _, cx| {
                ask_the_toolchain(&project, &watching, &fixes, CheckScope::Whole, cx);
            }
        });
    })
    .detach();
}

/// Watches one buffer for saves, and asks the toolchain after each -- but only
/// where no language server is doing it already.
///
/// That condition is the whole design. A project with gopls running already
/// has its diagnostics, and building as well would be paying twice for one
/// answer. A project without one has nothing, and this is what it gets. So the
/// feature turns itself on exactly where it is needed, and needs no setting to
/// say so.
fn watch_one(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    watching: &Rc<RefCell<Watching>>,
    fixes: &Arc<Mutex<Fixes>>,
    cx: &mut gpui::Context<workspace::Workspace>,
) {
    cx.subscribe(buffer, {
        let project = project.downgrade();
        let watching = watching.clone();
        let fixes = fixes.clone();
        move |_: &mut workspace::Workspace, buffer, event, cx| {
            if !matches!(event, language::BufferEvent::Saved) {
                return;
            }
            // Asked here rather than before subscribing: a buffer's language
            // is often settled after the store reports it added, so a check
            // made once at subscription time misses the first file of a
            // session entirely.
            if !is_go(&buffer, cx) {
                return;
            }
            let Some(project) = project.upgrade() else {
                return;
            };
            let lsp_store = project.read(cx).lsp_store();
            // Nested this way round because asking needs the buffer and the
            // application both, and the buffer's own update is what hands over
            // one without holding the other.
            let served = buffer.update(cx, |buffer, cx| {
                lsp_store.update(cx, |lsp_store, cx| {
                    !lsp_store
                        .language_servers_for_local_buffer(buffer, cx)
                        .is_empty()
                })
            });
            if served {
                return;
            }
            let scope = what_a_save_changes(&buffer, cx);
            ask_the_toolchain(&project, &watching, &fixes, scope, cx);
        }
    })
    .detach();
}

/// A Go file changes the answer for its package and what depends on it;
/// `go.mod` and `go.work` change it for every package there is.
fn what_a_save_changes(buffer: &Entity<Buffer>, cx: &App) -> CheckScope {
    let buffer = buffer.read(cx);
    let is_go_source = buffer
        .language()
        .is_some_and(|language| language.name().as_ref() == "Go");
    buffer
        .file()
        .filter(|_| is_go_source)
        .and_then(|file| file.as_local())
        .map_or(CheckScope::Whole, |file| {
            CheckScope::of_file(file.abs_path(cx))
        })
}

/// Whether saving this buffer is a reason to ask the toolchain again.
///
/// `go.mod` and `go.work` are their own languages in the editor and neither is
/// named "Go", so a check that only accepted "Go" never ran for them -- and
/// those two files are exactly the ones whose edit invalidates the answer for
/// every other file in the module. Requiring a dependency, raising the language
/// version or dropping a module from the workspace changes what builds; asking
/// again after such a save is the point.
fn is_go(buffer: &Entity<Buffer>, cx: &App) -> bool {
    buffer
        .read(cx)
        .language()
        .is_some_and(|language| matches!(language.name().as_ref(), "Go" | "Go Mod" | "Go Work"))
}

/// Starts a check, ending whichever one was running. The previous answer is
/// about a file that has since changed, and finishing it would show the reader
/// a diagnostic they have already fixed. What it had not covered yet is
/// covered by this one.
fn ask_the_toolchain(
    project: &Entity<Project>,
    watching: &Rc<RefCell<Watching>>,
    fixes: &Arc<Mutex<Fixes>>,
    scope: CheckScope,
    cx: &mut gpui::Context<workspace::Workspace>,
) {
    let Some(root) = a_go_module_root(project, cx) else {
        return;
    };
    let run = watching.borrow_mut().checks.replace(root, scope, cx);
    let stop = run.stop_handle();
    let project = project.downgrade();
    let held = watching.clone();
    let fixes = fixes.clone();
    let task = cx.spawn(async move |_, cx| {
        cx.background_executor().timer(SETTLE).await;
        let turn = run.wait_for_turn().await;
        let root = turn.root.clone();
        let asked = cx
            .background_spawn(async move { run_go(&turn).await })
            .await;
        let answer = match asked {
            Ok(answer) => answer,
            Err(error) => {
                // A missing go, or a module that will not load, is not
                // something to keep quiet about -- but it is also not a reason
                // to clear what the reader was already shown.
                log::warn!("asking the toolchain about {}: {error:#}", root.display());
                held.borrow_mut().checks.failed();
                return;
            }
        };
        held.borrow_mut().checks.finished();
        if let Err(error) = show_what_it_said(&project, answer, &held, &fixes, cx) {
            log::warn!("showing what the toolchain said: {error:#}");
        }
    });
    watching.borrow_mut().checks.started(stop, task, cx);
}

/// The root of the Go module this editor has open, or nothing where it has not
/// opened one. The first visible worktree with a `go.mod` at its top: `go` is
/// run there, and the compiler's paths are relative to it.
fn a_go_module_root(project: &Entity<Project>, cx: &App) -> Option<PathBuf> {
    project
        .read(cx)
        .visible_worktrees(cx)
        .filter_map(|worktree| {
            let worktree = worktree.read(cx);
            let root = worktree.abs_path().to_path_buf();
            root.join("go.mod").is_file().then_some(root)
        })
        .next()
}

struct Answer {
    reported: Vec<Reported>,
    /// Directories whose files this run found nothing out about.
    not_answered_for: HashSet<PathBuf>,
}

/// Builds and vets the packages the scope can have changed, or all of them.
///
/// `go list` reads only the import clauses, so naming the dependents of a
/// changed package costs a fraction of building the module.
async fn run_go(turn: &CheckTurn) -> Result<Answer> {
    let go = which::which("go").context("go is not on PATH")?;
    let listed = turn
        .output(&go, ["list", "-e", "-f", LISTED, "./..."])
        .await?;
    let packages = Packages::read(&String::from_utf8_lossy(&listed.stdout));
    let to_check = packages.to_check(&turn.scope);
    let named = || -> Vec<&str> {
        match &to_check {
            Some(names) => names.iter().copied().collect(),
            None => vec!["./..."],
        }
    };

    let built = turn
        .output(
            &go,
            ["build", "-json", "-o", NOWHERE].into_iter().chain(named()),
        )
        .await?;
    let vetted = turn
        .output(&go, ["vet", "-json"].into_iter().chain(named()))
        .await?;

    let built = String::from_utf8(built.stdout).context("the compiler's report is not text")?;
    // `go vet -json` writes the analyzers' JSON to standard error, not to
    // standard output: the JSON is the tool's, and `go` passes it through its
    // own reporting, which is where it prints each package's name as well.
    let vetted = String::from_utf8(vetted.stderr).context("vet's report is not text")?;

    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let mut reported = what_the_compiler_reported(&built, &turn.root, read);
    let broken = reported
        .iter()
        .filter_map(|one| one.path.parent())
        .collect();
    let not_answered_for = packages.not_answered_for(to_check.as_ref(), &broken);
    reported.extend(what_vet_reported(&vetted, &turn.root, read));
    Ok(Answer {
        reported,
        not_answered_for,
    })
}

/// What to tell the editor, and what to remember having told it.
///
/// Two halves, and the second is the one that is easy to forget: what the
/// editor was last given it keeps until it is given something else. A file
/// whose error the reader has just fixed reports nothing, and reporting
/// nothing about it leaves the old error on screen -- so it needs an empty
/// report, which is a different thing from silence. A file this run did not
/// answer for is the opposite: nothing was found out about it, so what it
/// shows stays.
fn what_to_tell(
    reported: Vec<Reported>,
    reported_in_last_time: &HashSet<PathBuf>,
    not_answered_for: &HashSet<PathBuf>,
) -> (Vec<(PathBuf, Vec<lsp::Diagnostic>)>, HashSet<PathBuf>) {
    let mut by_file: HashMap<PathBuf, Vec<lsp::Diagnostic>> = HashMap::default();
    for one in reported {
        by_file.entry(one.path).or_default().push(one.diagnostic);
    }
    let mut now: HashSet<PathBuf> = by_file.keys().cloned().collect();
    let mut telling: Vec<_> = by_file.into_iter().collect();
    for path in reported_in_last_time {
        if now.contains(path) {
            continue;
        }
        let is_unknown = path
            .parent()
            .is_some_and(|directory| not_answered_for.contains(directory));
        if is_unknown {
            now.insert(path.clone());
        } else {
            telling.push((path.clone(), Vec::new()));
        }
    }
    (telling, now)
}

/// Files the toolchain complained about, and files it stopped complaining
/// about, both told to the editor.
fn show_what_it_said(
    project: &WeakEntity<Project>,
    answer: Answer,
    watching: &Rc<RefCell<Watching>>,
    fixes: &Arc<Mutex<Fixes>>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let Answer {
        reported,
        not_answered_for,
    } = answer;
    let mut fixes = match fixes.lock() {
        Ok(fixes) => Some(fixes),
        // A poisoned store means a panic while it was held. The diagnostics
        // are still worth showing; only the fixes are lost.
        Err(error) => {
            log::warn!("keeping the analyzers' fixes: {error}");
            None
        }
    };
    if let Some(fixes) = &mut fixes {
        fixes.remember(&reported);
    }
    let (telling, now_reported_in) =
        what_to_tell(reported, &watching.borrow().reported_in, &not_answered_for);
    if let Some(mut fixes) = fixes {
        let cleared = telling
            .iter()
            .filter(|(_, diagnostics)| diagnostics.is_empty());
        fixes.forget(cleared.map(|(path, _)| path));
    }
    watching.borrow_mut().reported_in = now_reported_in;

    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            for (path, diagnostics) in telling {
                let Ok(uri) = lsp::Uri::from_file_path(&path) else {
                    continue;
                };
                // `merge_lsp_diagnostics` and not `update_diagnostics`: the
                // latter is a test-only helper, and reaching for it would have
                // made this crate need `project/test-support` to compile at
                // all.
                let merged = lsp_store.merge_lsp_diagnostics(
                    // A build, not a live analysis, which is what this kind
                    // means -- and it is how the editor knows to keep them
                    // until the next build rather than expect them refreshed
                    // as the reader types.
                    DiagnosticSourceKind::Other,
                    vec![project::lsp_store::DocumentDiagnosticsUpdate {
                        diagnostics: lsp::PublishDiagnosticsParams {
                            uri,
                            diagnostics,
                            version: None,
                        },
                        result_id: None,
                        registration_id: None,
                        server_id: GO_SERVER_ID,
                        disk_based_sources: std::borrow::Cow::Borrowed(&[]),
                    }],
                    |_, _, _| false,
                    cx,
                );
                if let Err(error) = merged {
                    log::warn!(
                        "showing the toolchain's report for {}: {error:#}",
                        path.display()
                    );
                }
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_at(path: &str) -> Reported {
        Reported {
            path: PathBuf::from(path),
            fixes: Vec::new(),
            diagnostic: lsp::Diagnostic {
                message: "undefined: missingHelper".to_string().into(),
                ..Default::default()
            },
        }
    }

    /// A file that reported last time and does not now needs an empty report
    /// rather than silence: the editor keeps what it was last given, so saying
    /// nothing leaves an error the reader has already fixed on the screen.
    #[test]
    fn a_file_that_stopped_complaining_is_told_so_rather_than_left_alone() {
        let last_time: HashSet<PathBuf> = ["a.go", "b.go"].into_iter().map(PathBuf::from).collect();
        let (telling, now) = what_to_tell(vec![one_at("a.go")], &last_time, &HashSet::default());

        let mut telling: Vec<(String, usize)> = telling
            .into_iter()
            .map(|(path, diagnostics)| (path.display().to_string(), diagnostics.len()))
            .collect();
        telling.sort();
        assert_eq!(
            telling,
            vec![("a.go".to_string(), 1), ("b.go".to_string(), 0)],
            "`b.go` is told it is clean; saying nothing would leave its error up"
        );
        assert_eq!(
            now,
            ["a.go"]
                .into_iter()
                .map(PathBuf::from)
                .collect::<HashSet<_>>(),
            "and only the file that still reports is remembered"
        );
    }

    /// A run over `store` alone never looked at `app`: the error `app` already
    /// shows stays, and is still remembered so that a later run can clear it.
    #[test]
    fn a_package_that_was_not_checked_keeps_its_diagnostics() {
        let last_time = HashSet::from_iter(["store/old.go", "app/main.go"].map(PathBuf::from));
        let (telling, now) = what_to_tell(
            Vec::new(),
            &last_time,
            &HashSet::from_iter([PathBuf::from("app")]),
        );
        assert_eq!(telling, vec![(PathBuf::from("store/old.go"), Vec::new())]);
        assert_eq!(now, HashSet::from_iter([PathBuf::from("app/main.go")]));
    }

    /// Several diagnostics in one file arrive as one report for that file: the
    /// editor replaces a file's whole set each time, so sending them one at a
    /// time would leave only the last.
    #[test]
    fn every_diagnostic_in_one_file_is_told_at_once() {
        let (telling, _) = what_to_tell(
            vec![one_at("a.go"), one_at("a.go"), one_at("b.go")],
            &HashSet::default(),
            &HashSet::default(),
        );
        let mut counted: Vec<(String, usize)> = telling
            .into_iter()
            .map(|(path, diagnostics)| (path.display().to_string(), diagnostics.len()))
            .collect();
        counted.sort();
        assert_eq!(
            counted,
            vec![("a.go".to_string(), 2), ("b.go".to_string(), 1)]
        );
    }

    /// Nothing to say and nothing said last time is nothing to tell -- not an
    /// empty report for every file in the module.
    #[test]
    fn a_clean_module_that_was_always_clean_is_told_nothing() {
        let (telling, now) = what_to_tell(Vec::new(), &HashSet::default(), &HashSet::default());
        assert!(telling.is_empty());
        assert!(now.is_empty());
    }

    /// The three languages a Go module is actually written in all reach the
    /// check, and nothing else does.
    ///
    /// `go.mod` and `go.work` are separate languages in the editor, named
    /// neither of them "Go", and they are the two files whose edit invalidates
    /// every other file's answer. A gate that reads the language name has to
    /// name all three or those saves are silently dropped.
    #[gpui::test]
    fn every_language_a_go_module_is_written_in_reaches_the_check(cx: &mut gpui::TestAppContext) {
        for (language, expected) in [
            ("Go", true),
            ("Go Mod", true),
            ("Go Work", true),
            ("Rust", false),
            ("Markdown", false),
        ] {
            let buffer = cx.new(|cx| language::Buffer::local("", cx));
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(
                    Some(Arc::new(language::Language::new(
                        language::LanguageConfig {
                            name: language.into(),
                            ..Default::default()
                        },
                        None,
                    ))),
                    cx,
                );
            });
            cx.update(|cx| {
                assert_eq!(
                    is_go(&buffer, cx),
                    expected,
                    "a save of a {language} buffer"
                );
            });
        }
    }
}
