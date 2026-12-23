use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use editor::Editor;
use gpui::{
    Action as _, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Render, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{Button, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, cyberpunk, prelude::*};
use util::ResultExt as _;
use workspace::notifications::DetachAndPromptErr as _;
use workspace::{ModalView, OpenOptions, Workspace};
use zed_actions::local_history::ShowDeleted;

use crate::{LocalHistory, written_at};

/// How many files of a project are looked at, the last changed ones.
const MOST_LOOKED_AT: usize = 2000;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(show);
    })
    .detach();
}

fn show(
    workspace: &mut Workspace,
    _: &ShowDeleted,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let roots: Vec<Arc<Path>> = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .filter(|worktree| worktree.read(cx).is_local())
        .map(|worktree| worktree.read(cx).abs_path())
        .collect();
    let history = cx.global::<LocalHistory>().clone();
    let fs = workspace.project().read(cx).fs().clone();
    let gone = cx.background_spawn({
        let history = history.clone();
        async move {
            let mut gone = Vec::new();
            for root in roots {
                let known = history
                    .ask(|store| store.newest_below(&root.to_string_lossy(), MOST_LOOKED_AT))
                    .log_err()
                    .unwrap_or_default();
                for (path, version) in known {
                    let path = PathBuf::from(path);
                    if fs.is_file(&path).await {
                        continue;
                    }
                    let name = path.strip_prefix(&root).unwrap_or(&path);
                    gone.push(DeletedFile {
                        name: name.to_string_lossy().into_owned(),
                        written_at: written_at(version.at),
                        version: version.id,
                        path,
                    });
                }
            }
            gone
        }
    });
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        DeletedFiles::new(history, workspace_handle, gone, window, cx)
    });
}

#[derive(Debug, Clone)]
struct DeletedFile {
    /// Its path in the project.
    name: String,
    written_at: String,
    version: i64,
    path: PathBuf,
}

pub(crate) struct DeletedFiles {
    picker: Entity<Picker<DeletedFilesDelegate>>,
}

impl DeletedFiles {
    fn new(
        history: LocalHistory,
        workspace: WeakEntity<Workspace>,
        gone: Task<Vec<DeletedFile>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = DeletedFilesDelegate {
            history,
            workspace,
            modal: cx.weak_entity(),
            gone: None,
            matches: Vec::new(),
            selected: 0,
            focus_handle: cx.focus_handle(),
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        let focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, _| picker.delegate.focus_handle = focus_handle);
        cx.spawn_in(window, async move |this, cx| {
            let gone = gone.await;
            this.update_in(cx, |this, window, cx| {
                this.picker.update(cx, |picker, cx| {
                    picker.delegate.gone = Some(gone);
                    picker.refresh(window, cx);
                });
            })
            .ok();
        })
        .detach();
        Self { picker }
    }
}

impl ModalView for DeletedFiles {}
impl EventEmitter<DismissEvent> for DeletedFiles {}

impl Focusable for DeletedFiles {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for DeletedFiles {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DeletedFiles")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

pub(crate) struct DeletedFilesDelegate {
    history: LocalHistory,
    workspace: WeakEntity<Workspace>,
    modal: WeakEntity<DeletedFiles>,
    /// `None` until the disk has been looked at.
    gone: Option<Vec<DeletedFile>>,
    /// The files whose names hold what was typed, with the places to mark in them.
    matches: Vec<(DeletedFile, Vec<usize>)>,
    selected: usize,
    focus_handle: FocusHandle,
}

impl DeletedFilesDelegate {
    /// Opens the file with the text it had. It is there again once it is saved.
    fn bring_back(&self, file: DeletedFile, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let history = self.history.clone();
        let text =
            cx.background_spawn(async move { history.ask(|store| store.text_of(file.version)) });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let text = text.await?;
            let opened = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(file.path, OpenOptions::default(), window, cx)
                })?
                .await?;
            let saved = workspace.update(cx, |workspace, cx| {
                let editor = opened
                    .act_as::<Editor>(cx)
                    .context("the file opens in no editor")?;
                let buffer = editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .context("the file is not a single one")?;
                // Somebody else may have made the file again meanwhile.
                if !buffer.read(cx).is_empty() {
                    return anyhow::Ok(Task::ready(Ok(())));
                }
                buffer.update(cx, |buffer, cx| buffer.edit([(0..0, text)], None, cx));
                Ok(workspace
                    .project()
                    .update(cx, |project, cx| project.save_buffer(buffer, cx)))
            })??;
            saved.await
        })
        .detach_and_prompt_err("Failed to bring this file back", window, cx, |_, _, _| None);
    }
}

impl PickerDelegate for DeletedFilesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "deleted files"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Files that are gone from the project…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(match &self.gone {
            None => "Looking for them…".into(),
            Some(gone) if gone.is_empty() => {
                "No file that was changed here has been deleted.".into()
            }
            Some(_) => "No matches".into(),
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, at: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = at;
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_ascii_lowercase();
        self.matches = self
            .gone
            .iter()
            .flatten()
            .filter_map(|file| {
                let at = file.name.to_ascii_lowercase().find(&query)?;
                let marked = file
                    .name
                    .char_indices()
                    .map(|(index, _)| index)
                    .filter(|index| (at..at + query.len()).contains(index))
                    .collect();
                Some((file.clone(), marked))
            })
            .collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some((file, _)) = self.matches.get(self.selected).cloned() else {
            return;
        };
        self.bring_back(file, window, cx);
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let (file, marked) = self.matches.get(at)?;
        Some(
            ListItem::new(("deleted-file", at))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .debug_selector(move || format!("DELETED-FILE-{at}"))
                        .child(
                            HighlightedLabel::new(file.name.clone(), marked.clone())
                                .truncate_start(),
                        ),
                )
                .end_slot(
                    Label::new(file.written_at.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }
        let key = KeyBinding::for_action_in(&menu::Confirm, &self.focus_handle, cx)
            .size(rems_from_px(12_f32));
        Some(
            cyberpunk::dialog_footer()
                .child(
                    Button::new("deleted-file-bring-back", "Bring Back")
                        .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                        .style(cyberpunk::Rank::Accent.style())
                        .key_binding(key)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Source;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn a_deleted_file_is_listed_and_comes_back_with_the_text_it_had(cx: &mut TestAppContext) {
        let held = tempfile::tempdir().expect("a directory");
        let history = LocalHistory::kept_at(held.path().join("versions.db"));
        history
            .ask(|store| {
                for (at, (path, text)) in [
                    (path!("/work/deep/gone.rs"), "first\n"),
                    (path!("/work/deep/gone.rs"), "last\n"),
                    (path!("/work/here.rs"), "it is here\n"),
                    (path!("/elsewhere/gone.rs"), "not of this project\n"),
                ]
                .into_iter()
                .enumerate()
                {
                    store.record(path, text, Source::SavedHere, at as i64 * 60_000)?;
                }
                Ok(())
            })
            .expect("the history is written");
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init_with(history, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/work"), json!({ "here.rs": "it is here\n" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/work").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.dispatch_action(ShowDeleted);
        cx.run_until_parked();
        let names = workspace.read_with(&cx, |workspace, cx| {
            workspace
                .active_modal::<DeletedFiles>(cx)
                .expect("the list is open")
                .read(cx)
                .picker
                .read(cx)
                .delegate
                .matches
                .iter()
                .map(|(file, _)| file.name.replace('\\', "/"))
                .collect::<Vec<_>>()
        });
        assert_eq!(names, ["deep/gone.rs"]);

        let row = cx
            .debug_bounds("DELETED-FILE-0")
            .expect("the row is drawn")
            .center();
        cx.simulate_click(row, gpui::Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(&cx, |workspace, cx| {
            assert!(workspace.active_modal::<DeletedFiles>(cx).is_none());
            let editor = workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx))
                .expect("the file is open");
            let editor = editor.read(cx);
            assert_eq!(editor.text(cx), "last\n");
            assert!(!editor.buffer().read(cx).read(cx).is_dirty());
        });
        assert_eq!(
            fs.load(path!("/work/deep/gone.rs").as_ref()).await.ok(),
            Some("last\n".to_string()),
            "it is on the disk again, and its directory too"
        );
    }
}
