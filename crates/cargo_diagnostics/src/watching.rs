use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{App, AppContext as _, AsyncApp, Entity, WeakEntity, actions};
use language::{Buffer, DiagnosticSourceKind};
use project::Project;
use project::buffer_store::BufferStoreEvent;
use project::project_checks::{CheckScope, CheckTurn, ProjectChecks, stop_with_owner};

use crate::fixing::Fixes;
use crate::packages::{Checked, Packages, what_was_checked};
use crate::{Reported, what_the_compiler_reported};

actions!(
    cargo_diagnostics,
    [
        /// Asks the compiler what is wrong with this project and shows the
        /// answer, without a language server.
        Check
    ]
);

/// The id these diagnostics are filed under. There is no server behind it, in
/// the way `db_client_ui`'s SQL validator has none: the editor's diagnostics
/// are keyed by server, so a source that is not a server still needs an id.
/// Chosen far above any a running server would be assigned, and one apart
/// from the SQL validator's.
pub(crate) const CARGO_SERVER_ID: language::LanguageServerId =
    language::LanguageServerId(usize::MAX - 1001);

/// Idle time after a save before the compiler is asked. A save often comes in
/// a burst -- format-on-save writes, then a multi-file rename -- and each one
/// would otherwise start a check that the next one makes stale. `cargo check`
/// on a large project costs minutes, so starting one to throw it away is the
/// most expensive mistake this file could make.
const SETTLE: Duration = Duration::from_millis(400);

/// Files, each with the directory of the package its diagnostics came from.
type ReportedIn = HashMap<PathBuf, Option<PathBuf>>;

/// The source of a project's compiler diagnostics: what it last reported, and
/// what it is running now.
struct Watching {
    /// Files that have diagnostics. A file that has been fixed has to be told so --
    /// the editor keeps what it was last given until it is given something
    /// else, so a cleared file needs an empty report rather than silence.
    reported_in: ReportedIn,
    checks: ProjectChecks,
}

impl Default for Watching {
    fn default() -> Self {
        Self {
            reported_in: HashMap::default(),
            checks: ProjectChecks::new("cargo check"),
        }
    }
}

pub fn init(cx: &mut App) {
    // One store for the whole application rather than one per workspace: the
    // source that reads it is registered once, and a file belongs to whichever
    // check last reported on it.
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
        // first: reading the store borrows the context that watching one
        // needs mutably.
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
                ask_the_compiler(&project, &watching, &fixes, CheckScope::Whole, cx);
            }
        });
    })
    .detach();
}

/// Watches one buffer for saves, and asks the compiler after each -- but only
/// where no language server is doing it already.
///
/// That condition is the whole design. A project with rust-analyzer running
/// already has its diagnostics, and asking the compiler as well would be
/// paying twice for one answer. A project without one has nothing, and this
/// is what it gets. So the feature turns itself on exactly where it is
/// needed, and needs no setting to say so.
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
            if !is_rust(&buffer, cx) {
                return;
            }
            let Some(project) = project.upgrade() else {
                return;
            };
            let lsp_store = project.read(cx).lsp_store();
            // Nested this way round because asking needs the buffer and the
            // application both, and the buffer's own update is what hands
            // over one without holding the other -- the same shape
            // `edit_prediction_cli` uses for the same call.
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
            let scope = buffer
                .read(cx)
                .file()
                .and_then(|file| file.as_local())
                .map_or(CheckScope::Whole, |file| {
                    CheckScope::of_file(file.abs_path(cx))
                });
            ask_the_compiler(&project, &watching, &fixes, scope, cx);
        }
    })
    .detach();
}

fn is_rust(buffer: &Entity<Buffer>, cx: &App) -> bool {
    buffer
        .read(cx)
        .language()
        .is_some_and(|language| language.name().as_ref() == "Rust")
}

/// Starts a check, ending whichever one was running. The previous answer is
/// about a file that has since changed, and finishing it would show the reader
/// a diagnostic they have already fixed. What it had not covered yet is
/// covered by this one.
fn ask_the_compiler(
    project: &Entity<Project>,
    watching: &Rc<RefCell<Watching>>,
    fixes: &Arc<Mutex<Fixes>>,
    scope: CheckScope,
    cx: &mut gpui::Context<workspace::Workspace>,
) {
    let Some(root) = a_cargo_project_root(project, cx) else {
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
        let reporting: HashSet<PathBuf> = held
            .borrow()
            .reported_in
            .values()
            .flatten()
            .cloned()
            .collect();
        let asked = cx
            .background_spawn(async move { run_cargo_check(&turn, &reporting).await })
            .await;
        let answer = match asked {
            Ok(answer) => answer,
            Err(error) => {
                // A missing cargo, or a manifest that will not parse, is not
                // something to keep quiet about -- but it is also not a
                // reason to clear what the reader was already shown.
                log::warn!("asking the compiler about {}: {error:#}", root.display());
                held.borrow_mut().checks.failed();
                return;
            }
        };
        if answer.is_complete {
            held.borrow_mut().checks.finished();
        }
        if let Err(error) = show_what_it_said(&project, answer, &held, &fixes, cx) {
            log::warn!("showing what the compiler said: {error:#}");
        }
    });
    watching.borrow_mut().checks.started(stop, task);
}

/// The root of the cargo project this editor has open, or nothing where it has
/// not opened one. The first visible worktree with a `Cargo.toml` at its top:
/// cargo itself is run there, and every path in its report is relative to it.
fn a_cargo_project_root(project: &Entity<Project>, cx: &App) -> Option<PathBuf> {
    project
        .read(cx)
        .visible_worktrees(cx)
        .filter_map(|worktree| {
            let worktree = worktree.read(cx);
            let root = worktree.abs_path().to_path_buf();
            root.join("Cargo.toml").is_file().then_some(root)
        })
        .next()
}

struct Answer {
    /// Whether every package that was asked for was reached. An error in one
    /// keeps cargo from the ones that depend on it.
    is_complete: bool,
    reported: Vec<Reported>,
    checked: Checked,
}

/// Checks the packages the scope names, or the whole workspace.
///
/// A save checks the package it was made in and not the ones that depend on
/// it: those are what makes a check of a large workspace cost minutes. What a
/// change breaks elsewhere shows at the next whole check, which is the first
/// one of a session and every one asked for by hand.
async fn run_cargo_check(turn: &CheckTurn, reporting: &HashSet<PathBuf>) -> Result<Answer> {
    let cargo = which::which("cargo").context("cargo is not on PATH")?;
    let listed = turn
        .output(&cargo, ["metadata", "--no-deps", "--format-version=1"])
        .await?;
    let packages = Packages::read(&listed.stdout)
        .inspect_err(|error| log::warn!("checking the whole workspace: {error:#}"))
        .ok();
    let to_check = packages
        .as_ref()
        .and_then(|packages| packages.to_check(&turn.scope, reporting));
    let mut arguments = vec!["check", "--all-targets", "--message-format=json"];
    match &to_check {
        Some(names) => arguments.extend(names.iter().flat_map(|name| ["--package", *name])),
        None => arguments.push("--workspace"),
    }
    let asked = turn.output(&cargo, arguments).await?;
    let output = String::from_utf8(asked.stdout).context("cargo's report is not text")?;
    let checked = what_was_checked(&output, to_check.is_none()).with_context(|| {
        format!(
            "cargo could not build: {}",
            String::from_utf8_lossy(&asked.stderr).trim()
        )
    })?;
    let is_complete = match &packages {
        Some(packages) => packages.were_all_checked(to_check.as_ref(), &checked),
        None => checked == Checked::Everything,
    };
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    Ok(Answer {
        is_complete,
        reported: what_the_compiler_reported(&output, &turn.root, read),
        checked,
    })
}

/// What to tell the editor, and what to remember having told it.
///
/// Two halves, and the second is the one that is easy to forget: what the
/// editor was last given it keeps until it is given something else. A file
/// whose error the reader has just fixed reports nothing, and reporting
/// nothing about it leaves the old error on screen -- so it needs an empty
/// report, which is a different thing from silence. A file of a package this
/// check did not reach is the opposite: nothing was found out about it, so
/// what it shows stays.
fn what_to_tell(
    reported: Vec<Reported>,
    reported_in_last_time: &ReportedIn,
    checked: &Checked,
) -> (Vec<(PathBuf, Vec<lsp::Diagnostic>)>, ReportedIn) {
    let mut by_file: HashMap<PathBuf, Vec<lsp::Diagnostic>> = HashMap::default();
    let mut now = ReportedIn::default();
    for one in reported {
        now.insert(one.path.clone(), one.package);
        by_file.entry(one.path).or_default().push(one.diagnostic);
    }
    let mut telling: Vec<_> = by_file.into_iter().collect();
    for (path, package) in reported_in_last_time {
        if now.contains_key(path) {
            continue;
        }
        if checked.covers(package.as_deref()) {
            telling.push((path.clone(), Vec::new()));
        } else {
            now.insert(path.clone(), package.clone());
        }
    }
    (telling, now)
}

/// Files the compiler complained about, and files it stopped complaining
/// about, both told to the editor. The second half is the one that is easy to
/// forget: what the editor was last given it keeps.
fn show_what_it_said(
    project: &WeakEntity<Project>,
    answer: Answer,
    watching: &Rc<RefCell<Watching>>,
    fixes: &Arc<Mutex<Fixes>>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let Answer {
        reported, checked, ..
    } = answer;
    let mut fixes = match fixes.lock() {
        Ok(fixes) => Some(fixes),
        // A poisoned store means a panic while it was held. The diagnostics
        // are still worth showing; only the fixes are lost.
        Err(error) => {
            log::warn!("keeping the compiler's fixes: {error}");
            None
        }
    };
    if let Some(fixes) = &mut fixes {
        fixes.remember(&reported);
    }
    let (telling, now_reported_in) =
        what_to_tell(reported, &watching.borrow().reported_in, &checked);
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
                // latter is a test-only helper, and reaching for it would
                // have made this crate need `project/test-support` to
                // compile at all.
                let merged = lsp_store.merge_lsp_diagnostics(
                    // The compiler is a build, not a live analysis, which is
                    // what this kind means -- and it is how the editor knows
                    // to keep them until the next build rather than expect
                    // them refreshed as the reader types.
                    DiagnosticSourceKind::Other,
                    vec![project::lsp_store::DocumentDiagnosticsUpdate {
                        diagnostics: lsp::PublishDiagnosticsParams {
                            uri,
                            diagnostics,
                            version: None,
                        },
                        result_id: None,
                        registration_id: None,
                        server_id: CARGO_SERVER_ID,
                        disk_based_sources: std::borrow::Cow::Borrowed(&[]),
                    }],
                    |_, _, _| false,
                    cx,
                );
                if let Err(error) = merged {
                    log::warn!(
                        "showing the compiler's report for {}: {error:#}",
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
            diagnostic: lsp::Diagnostic {
                message: "mismatched types".to_string().into(),
                ..Default::default()
            },
            fixes: Vec::new(),
            package: PathBuf::from(path).parent().map(Path::to_path_buf),
        }
    }

    fn last_time(paths: &[&str]) -> ReportedIn {
        paths
            .iter()
            .map(|path| (PathBuf::from(path), one_at(path).package))
            .collect()
    }

    fn counted(telling: Vec<(PathBuf, Vec<lsp::Diagnostic>)>) -> Vec<(String, usize)> {
        let mut counted: Vec<_> = telling
            .into_iter()
            .map(|(path, diagnostics)| (path.display().to_string(), diagnostics.len()))
            .collect();
        counted.sort();
        counted
    }

    /// A check of `base` alone found an error there and never looked at
    /// `app`: the error `app` already shows stays, and is still remembered so
    /// that a later check of `app` can clear it.
    #[test]
    fn a_package_that_was_not_checked_keeps_its_diagnostics() {
        let checked = Checked::Packages(HashSet::from([PathBuf::from("base")]));
        let (telling, now) = what_to_tell(
            vec![one_at("base/new.rs")],
            &last_time(&["base/old.rs", "app/main.rs"]),
            &checked,
        );
        assert_eq!(
            counted(telling),
            vec![
                ("base/new.rs".to_string(), 1),
                ("base/old.rs".to_string(), 0)
            ]
        );
        assert_eq!(now, last_time(&["base/new.rs", "app/main.rs"]));
    }

    /// A file that reported last time and does not now needs an empty report
    /// rather than silence: the editor keeps what it was last given, so
    /// saying nothing leaves an error the reader has already fixed on the
    /// screen.
    #[test]
    fn a_file_that_stopped_complaining_is_told_so_rather_than_left_alone() {
        let (telling, now) = what_to_tell(
            vec![one_at("a.rs")],
            &last_time(&["a.rs", "b.rs"]),
            &Checked::Everything,
        );

        assert_eq!(
            counted(telling),
            vec![("a.rs".to_string(), 1), ("b.rs".to_string(), 0)],
            "`b.rs` is told it is clean; saying nothing would leave its error up"
        );
        assert_eq!(
            now,
            last_time(&["a.rs"]),
            "and only the file that still reports is remembered"
        );
    }

    /// Several diagnostics in one file arrive as one report for that file:
    /// the editor replaces a file's whole set each time, so sending them one
    /// at a time would leave only the last.
    #[test]
    fn every_diagnostic_in_one_file_is_told_at_once() {
        let (telling, _) = what_to_tell(
            vec![one_at("a.rs"), one_at("a.rs"), one_at("b.rs")],
            &HashMap::default(),
            &Checked::Everything,
        );
        assert_eq!(
            counted(telling),
            vec![("a.rs".to_string(), 2), ("b.rs".to_string(), 1)]
        );
    }

    /// Nothing to say and nothing said last time is nothing to tell -- not an
    /// empty report for every file in the project.
    #[test]
    fn a_clean_project_that_was_always_clean_is_told_nothing() {
        let (telling, now) = what_to_tell(Vec::new(), &HashMap::default(), &Checked::Everything);
        assert!(telling.is_empty());
        assert!(now.is_empty());
    }
}
