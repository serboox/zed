use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use gpui::{App, AppContext as _, BackgroundExecutor, Context, Global, Task, WeakEntity};
use language::BufferEvent;
use parking_lot::Mutex;
use project::buffer_store::BufferStoreEvent;
use project::git_store::{GitStoreEvent, RepositoryEvent, RepositoryId};
use project::worktree_store::WorktreeStoreEvent;
use project::{PathChange, Project, ProjectPath, WorktreeId};
use text::Rope;
use util::ResultExt as _;
use worktree::{Entry, UpdatedEntriesSet};

use crate::store::{KEPT_FOR, MOST_BYTES_KEPT, Source, Store};

mod deleted_files;
mod store;
mod version_picker;

/// How long after the first of several changes the files are read. Not put off by the
/// changes that follow: a file that is written all the time is read all the same.
const READ_AFTER: Duration = Duration::from_secs(1);
/// More files than this at once are a branch switch or a generator, and git knows them.
const MOST_FILES_AT_ONCE: usize = 300;
const LARGEST_FILE: u64 = 1024 * 1024;
const TRIMMED_AFTER: Duration = Duration::from_secs(3 * 60);
const TRIMMED_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

pub fn init(cx: &mut App) {
    let history = LocalHistory::kept_at(paths::data_dir().join("local_history/versions.db"));
    cx.background_spawn({
        let history = history.clone();
        let executor = cx.background_executor().clone();
        async move {
            executor.timer(TRIMMED_AFTER).await;
            loop {
                history
                    .ask(|store| store.trim(now(), KEPT_FOR, MOST_BYTES_KEPT))
                    .log_err();
                executor.timer(TRIMMED_EVERY).await;
            }
        }
    })
    .detach();
    init_with(history, cx);
}

fn init_with(history: LocalHistory, cx: &mut App) {
    cx.set_global(history);
    cx.observe_new(|project: &mut Project, _, cx| {
        if project.is_local() {
            watch(project, cx);
        }
    })
    .detach();
    version_picker::init(cx);
    deleted_files::init(cx);
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// The one history of every project, opened when it is first needed.
#[derive(Clone)]
pub(crate) struct LocalHistory {
    path: Arc<PathBuf>,
    store: Arc<Mutex<Option<Store>>>,
}

impl Global for LocalHistory {}

impl LocalHistory {
    fn kept_at(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
            store: Arc::default(),
        }
    }

    /// Waits for the disk, so never on the thread that draws.
    pub(crate) fn ask<Answer>(
        &self,
        question: impl FnOnce(&Store) -> Result<Answer>,
    ) -> Result<Answer> {
        let mut store = self.store.lock();
        if store.is_none() {
            *store = Some(Store::open(&self.path).context("opening the local history")?);
        }
        question(store.as_ref().context("the store was just opened")?)
    }
}

/// A file that changed, and what is known of the time before.
struct Changed {
    /// The text of an open buffer that has not taken the change in yet.
    before: Option<Rope>,
    is_gone: bool,
}

struct Watch {
    project: WeakEntity<Project>,
    changed: HashMap<ProjectPath, Changed>,
    /// What the editor itself has saved meanwhile. The change of the file is reported
    /// first, and only then its buffer counts as saved.
    saved_here: HashSet<ProjectPath>,
    /// The repositories whose changed files have been kept as they were found.
    looked_through: HashSet<RepositoryId>,
    /// What has changed since the project was opened, so was not found changed. In a
    /// repository without changes the first status to be reported is that of the first
    /// change.
    changed_since: HashSet<ProjectPath>,
    is_waiting: bool,
}

fn watch(project: &mut Project, cx: &mut Context<Project>) {
    let weak_project = cx.weak_entity();
    let watch = cx.new(|_| Watch {
        project: weak_project,
        changed: HashMap::default(),
        saved_here: HashSet::default(),
        looked_through: HashSet::default(),
        changed_since: HashSet::default(),
        is_waiting: false,
    });
    let git_store = project.git_store().clone();
    cx.subscribe(&project.worktree_store(), {
        let watch = watch.clone();
        move |project, _, event, cx| {
            if let WorktreeStoreEvent::WorktreeUpdatedEntries(worktree_id, changes) = event {
                let changed = changed_files(project, *worktree_id, changes, cx);
                watch.update(cx, |watch, cx| watch.note(changed, cx));
            }
        }
    })
    .detach();
    cx.subscribe(&project.buffer_store().clone(), {
        let watch = watch.clone();
        move |_, _, event, cx| {
            let BufferStoreEvent::BufferAdded(buffer) = event else {
                return;
            };
            let watch = watch.clone();
            cx.subscribe(buffer, move |_, buffer, event, cx| {
                if !matches!(event, BufferEvent::Saved) {
                    return;
                }
                let buffer = buffer.read(cx);
                let Some(file) = project::File::from_dyn(buffer.file()) else {
                    return;
                };
                let path = ProjectPath {
                    worktree_id: file.worktree_id(cx),
                    path: file.path.clone(),
                };
                watch.update(cx, |watch, cx| {
                    watch.saved_here.insert(path);
                    watch.read_in_a_while(cx);
                });
            })
            .detach();
        }
    })
    .detach();
    cx.subscribe(&git_store, move |project, _, event, cx| {
        if let GitStoreEvent::RepositoryUpdated(id, RepositoryEvent::StatusesChanged, _) = event
            && !watch.read(cx).looked_through.contains(id)
        {
            let mut found = changed_in_the_repository(project, *id, cx);
            watch.update(cx, |watch, cx| {
                watch.looked_through.insert(*id);
                found.retain(|path| !watch.changed_since.contains(path));
                watch.keep_as_found(found, cx);
            });
        }
    })
    .detach();
}

/// Whether copies of a file may be kept: not of what git leaves out, which is made anew by
/// whatever made it, nor of what the settings call private.
fn may_be_kept(entry: &Entry) -> bool {
    entry.is_file()
        && !entry.is_ignored
        && !entry.is_private
        && !entry.is_external
        && !entry.is_fifo
        && entry.size <= LARGEST_FILE
}

fn changed_files(
    project: &Project,
    worktree_id: WorktreeId,
    changes: &UpdatedEntriesSet,
    cx: &App,
) -> Vec<(ProjectPath, Changed)> {
    let Some(worktree) = project.worktree_for_id(worktree_id, cx) else {
        return Vec::new();
    };
    let worktree = worktree.read(cx);
    let Some(settings) = worktree.as_local().map(|local| local.settings()) else {
        return Vec::new();
    };
    if !worktree.is_visible() {
        return Vec::new();
    }
    let buffers = project.buffer_store().read(cx);
    let git_store = project.git_store().read(cx);
    changes
        .iter()
        .filter_map(|(path, _, change)| {
            let project_path = ProjectPath {
                worktree_id,
                path: path.clone(),
            };
            match change {
                PathChange::Loaded => None,
                // Nothing is left to ask whether it is private but its path.
                PathChange::Removed if settings.is_path_private(path) => None,
                PathChange::Removed => Some((
                    project_path,
                    Changed {
                        before: None,
                        is_gone: true,
                    },
                )),
                PathChange::Added | PathChange::Updated | PathChange::AddedOrUpdated => {
                    let entry = worktree.entry_for_path(path)?;
                    if !may_be_kept(entry) {
                        return None;
                    }
                    // Where git keeps nothing, this is what a program keeps for itself.
                    if entry.is_hidden
                        && git_store
                            .repository_and_path_for_project_path(&project_path, cx)
                            .is_none()
                    {
                        return None;
                    }
                    let before = buffers
                        .get_by_path(&project_path)
                        .map(|buffer| buffer.read(cx))
                        .filter(|buffer| !buffer.is_dirty() && buffer.len() as u64 <= LARGEST_FILE)
                        .map(|buffer| buffer.as_rope().clone());
                    Some((
                        project_path,
                        Changed {
                            before,
                            is_gone: false,
                        },
                    ))
                }
            }
        })
        // One more than is ever kept tells that there were too many.
        .take(MOST_FILES_AT_ONCE + 1)
        .collect()
}

/// The files with changes that no commit holds: nothing else could bring them back.
fn changed_in_the_repository(
    project: &Project,
    repository_id: RepositoryId,
    cx: &App,
) -> Vec<ProjectPath> {
    let Some(repository) = project
        .git_store()
        .read(cx)
        .repositories()
        .get(&repository_id)
    else {
        return Vec::new();
    };
    let repository = repository.read(cx);
    repository
        .cached_status()
        .take(MOST_FILES_AT_ONCE)
        .filter_map(|status| repository.repo_path_to_project_path(&status.repo_path, cx))
        .filter(|path| project.entry_for_path(path, cx).is_some_and(may_be_kept))
        .collect()
}

impl Watch {
    fn note(&mut self, changed: Vec<(ProjectPath, Changed)>, cx: &mut Context<Self>) {
        if changed.is_empty() {
            return;
        }
        for (path, change) in changed {
            self.changed_since.insert(path.clone());
            match self.changed.get_mut(&path) {
                // The first change of several is the one that knows what was before.
                Some(known) => known.is_gone = change.is_gone,
                None => {
                    self.changed.insert(path, change);
                }
            }
        }
        self.read_in_a_while(cx);
    }

    fn read_in_a_while(&mut self, cx: &mut Context<Self>) {
        if self.is_waiting {
            return;
        }
        self.is_waiting = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(READ_AFTER).await;
            this.update(cx, |this, cx| {
                this.is_waiting = false;
                let changed = std::mem::take(&mut this.changed);
                let saved_here = std::mem::take(&mut this.saved_here);
                if changed.len() > MOST_FILES_AT_ONCE {
                    log::debug!("{} files changed at once: not kept", changed.len());
                } else {
                    this.keep(changed, saved_here, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn keep(
        &self,
        changed: HashMap<ProjectPath, Changed>,
        saved_here: HashSet<ProjectPath>,
        cx: &mut Context<Self>,
    ) {
        let history = cx.global::<LocalHistory>().clone();
        let project = self.project.clone();
        cx.spawn(async move |_, cx| {
            for (path, change) in changed {
                let source = match saved_here.contains(&path) {
                    true => Source::SavedHere,
                    false => Source::ChangedOutside,
                };
                keep_one(&project, &history, path, change, source, cx)
                    .await
                    .log_err();
            }
        })
        .detach();
    }

    fn keep_as_found(&self, found: Vec<ProjectPath>, cx: &mut Context<Self>) {
        let history = cx.global::<LocalHistory>().clone();
        let project = self.project.clone();
        cx.spawn(async move |_, cx| {
            for path in found {
                let Ok((abs_path, fs)) = place_of(&project, &path, cx) else {
                    return;
                };
                let Some(text) = fs.load(&abs_path).await.ok() else {
                    continue;
                };
                let history = history.clone();
                cx.background_spawn(async move {
                    let path = abs_path.to_string_lossy();
                    history.ask(|store| store.record(&path, &text, Source::Before, now()))
                })
                .await
                .log_err();
            }
        })
        .detach();
    }
}

fn place_of(
    project: &WeakEntity<Project>,
    path: &ProjectPath,
    cx: &mut gpui::AsyncApp,
) -> Result<(PathBuf, Arc<dyn fs::Fs>)> {
    project.read_with(cx, |project, cx| {
        let abs_path = project
            .absolute_path(path, cx)
            .context("the file is in no folder of the project")?;
        anyhow::Ok((abs_path, project.fs().clone()))
    })?
}

async fn keep_one(
    project: &WeakEntity<Project>,
    history: &LocalHistory,
    path: ProjectPath,
    change: Changed,
    source: Source,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    let (abs_path, fs) = place_of(project, &path, cx)?;
    let name = abs_path.to_string_lossy().into_owned();
    let is_known = cx
        .background_spawn({
            let (history, name) = (history.clone(), name.clone());
            async move { history.ask(|store| store.knows(&name)) }
        })
        .await?;

    let mut committed = None;
    if change.before.is_none() && !is_known {
        let loading = project.update(cx, |project, cx| {
            let git_store = project.git_store().clone();
            let (repository, repo_path) = git_store
                .read(cx)
                .repository_and_path_for_project_path(&path, cx)?;
            Some(repository.update(cx, |repository, cx| {
                repository.committed_text(repo_path, cx)
            }))
        })?;
        if let Some(loading) = loading {
            committed = loading
                .await
                .log_err()
                .flatten()
                .filter(|text| text.len() as u64 <= LARGEST_FILE);
        }
    }
    // Not text, or gone again: there is nothing to keep of it.
    let text = match change.is_gone {
        true => None,
        false => fs.load(&abs_path).await.ok(),
    };

    let history = history.clone();
    cx.background_spawn(async move {
        let at = now();
        history.ask(|store| {
            if let Some(before) = change.before {
                store.record(&name, &before.to_string(), Source::Before, at)?;
            }
            if let Some(committed) = committed {
                store.record(&name, &committed, Source::Committed, at)?;
            }
            if let Some(text) = text {
                store.record(&name, &text, source, at)?;
            }
            Ok(())
        })
    })
    .await
}

/// The versions of one file with what each changed, the newest first.
#[derive(Debug, Clone)]
pub(crate) struct ShownVersion {
    pub(crate) version: store::Version,
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

pub(crate) fn versions_of(
    history: LocalHistory,
    path: String,
    executor: &BackgroundExecutor,
) -> Task<Result<Vec<ShownVersion>>> {
    const MOST_SHOWN: usize = 200;
    executor.spawn(async move {
        history.ask(|store| {
            let versions = store.versions_of(&path, MOST_SHOWN)?;
            let mut shown: Vec<ShownVersion> = Vec::with_capacity(versions.len());
            let mut later: Option<String> = None;
            for version in versions {
                let text = store.text_of(version.id)?;
                if let (Some(later), Some(last)) = (&later, shown.last_mut()) {
                    for (removed, added) in language::line_diff(&text, later) {
                        last.added += added.len();
                        last.removed += removed.len();
                    }
                }
                shown.push(ShownVersion {
                    version,
                    added: 0,
                    removed: 0,
                });
                later = Some(text);
            }
            Ok(shown)
        })
    })
}

/// When something was written, as the reader reads the time.
pub(crate) fn written_at(at: i64) -> String {
    let now = time::OffsetDateTime::now_utc();
    time_format::format_localized_timestamp(
        time::OffsetDateTime::from_unix_timestamp(at / 1000).unwrap_or(now),
        now,
        time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC),
        time_format::TimestampFormat::EnhancedAbsolute,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{Entity, TestAppContext};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    struct Opened {
        _held: tempfile::TempDir,
        fs: Arc<FakeFs>,
        project: Entity<Project>,
        history: LocalHistory,
    }

    async fn a_project(cx: &mut TestAppContext) -> Opened {
        let held = tempfile::tempdir().expect("a directory");
        let history = LocalHistory::kept_at(held.path().join("versions.db"));
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            init_with(history.clone(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work"),
            json!({
                ".git": {},
                ".gitignore": "made\n",
                "shelf.rs": "committed\n",
                "changed.rs": "not in a commit\n",
                "made": { "out.rs": "generated\n" },
                ".env": "TOKEN=one\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            path!("/work/.git").as_ref(),
            &[
                ("shelf.rs", "committed\n".to_string()),
                ("changed.rs", "as committed\n".to_string()),
                (".env", "TOKEN=committed by mistake\n".to_string()),
            ],
        );
        let project = Project::test(fs.clone(), [path!("/work").as_ref()], cx).await;
        cx.executor().run_until_parked();
        Opened {
            _held: held,
            fs,
            project,
            history,
        }
    }

    impl Opened {
        fn quiet(&self, cx: &mut TestAppContext) {
            cx.executor().run_until_parked();
            cx.executor().advance_clock(READ_AFTER * 2);
            cx.executor().run_until_parked();
        }

        async fn written_outside(&self, path: &str, text: &str, cx: &mut TestAppContext) {
            self.fs
                .write(path.as_ref(), text.as_bytes())
                .await
                .expect("it is written");
            self.quiet(cx);
        }

        fn kept(&self, path: &str) -> Vec<(Source, String)> {
            self.history
                .ask(|store| {
                    store
                        .versions_of(path, 100)?
                        .into_iter()
                        .map(|one| Ok((one.source, store.text_of(one.id)?)))
                        .collect()
                })
                .expect("the history answers")
        }
    }

    #[gpui::test]
    async fn what_an_agent_overwrites_is_kept_with_what_was_there_before(cx: &mut TestAppContext) {
        let opened = a_project(cx).await;
        let shelf = path!("/work/shelf.rs");
        assert_eq!(opened.kept(shelf), []);
        opened.written_outside(shelf, "by an agent\n", cx).await;
        assert_eq!(
            opened.kept(shelf),
            [
                (Source::ChangedOutside, "by an agent\n".to_string()),
                (Source::Committed, "committed\n".to_string()),
            ]
        );
    }

    #[gpui::test]
    async fn the_first_change_in_a_repository_without_changes_keeps_the_text_before_it(
        cx: &mut TestAppContext,
    ) {
        let opened = a_project(cx).await;
        let folder = path!("/clean");
        opened
            .fs
            .insert_tree(folder, json!({ ".git": {}, "shelf.rs": "committed\n" }))
            .await;
        opened.fs.set_head_and_index_for_repo(
            path!("/clean/.git").as_ref(),
            &[("shelf.rs", "committed\n".to_string())],
        );
        let _project = Project::test(opened.fs.clone(), [folder.as_ref()], cx).await;
        opened.quiet(cx);
        let shelf = path!("/clean/shelf.rs");
        assert_eq!(opened.kept(shelf), []);
        opened.written_outside(shelf, "by an agent\n", cx).await;
        assert_eq!(
            opened.kept(shelf),
            [
                (Source::ChangedOutside, "by an agent\n".to_string()),
                (Source::Committed, "committed\n".to_string()),
            ]
        );
    }

    #[gpui::test]
    async fn a_change_of_very_many_files_at_once_is_left_to_git(cx: &mut TestAppContext) {
        let opened = a_project(cx).await;
        opened
            .fs
            .create_dir(path!("/work/many").as_ref())
            .await
            .expect("a folder for them");
        let names: Vec<String> = (0..MOST_FILES_AT_ONCE + 10)
            .map(|number| format!("{}/{number}.rs", path!("/work/many")))
            .collect();
        for name in &names {
            opened.fs.insert_file(name, b"made\n".to_vec()).await;
        }
        opened.quiet(cx);
        assert!(names.iter().all(|name| opened.kept(name).is_empty()));
        // And the next small change is kept again.
        opened.written_outside(&names[0], "changed\n", cx).await;
        assert_eq!(
            opened.kept(&names[0]),
            [(Source::ChangedOutside, "changed\n".to_string())]
        );
    }

    #[gpui::test]
    async fn changes_without_a_commit_are_kept_as_the_project_opens(cx: &mut TestAppContext) {
        let opened = a_project(cx).await;
        opened.quiet(cx);
        let changed = path!("/work/changed.rs");
        assert_eq!(
            opened.kept(changed),
            [(Source::Before, "not in a commit\n".to_string())]
        );
    }

    #[gpui::test]
    async fn a_save_in_the_editor_is_told_from_a_change_by_another_program(
        cx: &mut TestAppContext,
    ) {
        let opened = a_project(cx).await;
        let shelf = path!("/work/shelf.rs");
        let buffer = opened
            .project
            .update(cx, |project, cx| project.open_local_buffer(shelf, cx))
            .await
            .expect("the file opens");
        buffer.update(cx, |buffer, cx| buffer.set_text("typed here\n", cx));
        opened
            .project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .expect("the file is saved");
        opened.quiet(cx);
        assert_eq!(
            opened.kept(shelf).first(),
            Some(&(Source::SavedHere, "typed here\n".to_string()))
        );
        opened.written_outside(shelf, "by an agent\n", cx).await;
        assert_eq!(
            opened.kept(shelf).first(),
            Some(&(Source::ChangedOutside, "by an agent\n".to_string()))
        );
    }

    #[gpui::test]
    async fn neither_private_files_nor_what_git_leaves_out_are_kept(cx: &mut TestAppContext) {
        let opened = a_project(cx).await;
        for path in [path!("/work/.env"), path!("/work/made/out.rs")] {
            opened.written_outside(path, "another\n", cx).await;
            assert_eq!(opened.kept(path), [], "{path}");
            opened
                .fs
                .remove_file(path.as_ref(), Default::default())
                .await
                .expect("it is removed");
            opened.quiet(cx);
            assert_eq!(opened.kept(path), [], "{path} is gone, and git has it");
        }
    }

    #[gpui::test]
    async fn a_deleted_file_can_be_brought_back(cx: &mut TestAppContext) {
        let opened = a_project(cx).await;
        let shelf = path!("/work/shelf.rs");
        opened
            .fs
            .remove_file(shelf.as_ref(), Default::default())
            .await
            .expect("it is removed");
        opened.quiet(cx);
        assert_eq!(
            opened.kept(shelf),
            [(Source::Committed, "committed\n".to_string())]
        );
    }
}
