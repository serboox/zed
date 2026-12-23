use std::sync::Arc;

use anyhow::Result;
use editor::Editor;
use git_ui::text_diff_view::TextDiffView;
use gpui::{
    Action as _, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Render, SharedString, Task, WeakEntity, Window,
};
use language::Buffer;
use picker::{Picker, PickerDelegate};
use ui::{
    Button, DiffStat, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, cyberpunk,
    prelude::*,
};
use util::ResultExt as _;
use workspace::notifications::DetachAndPromptErr as _;
use workspace::{ModalView, Workspace};
use zed_actions::local_history::Show;

use crate::store::Source;
use crate::{LocalHistory, ShownVersion, versions_of, written_at};

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(show);
    })
    .detach();
}

fn show(workspace: &mut Workspace, _: &Show, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return;
    };
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let Some(path) = buffer
        .read(cx)
        .file()
        .and_then(|file| Some(file.as_local()?.abs_path(cx)))
    else {
        return;
    };
    let history = cx.global::<LocalHistory>().clone();
    let versions = versions_of(
        history.clone(),
        path.to_string_lossy().into_owned(),
        cx.background_executor(),
    );
    let name: SharedString = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
        .into();
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        VersionPicker::new(
            VersionPickerDelegate {
                history,
                name,
                editor,
                buffer,
                workspace: workspace_handle,
                picker: WeakEntity::new_invalid(),
                versions: None,
                matches: Vec::new(),
                selected: 0,
                focus_handle: cx.focus_handle(),
            },
            versions,
            window,
            cx,
        )
    });
}

pub(crate) struct VersionPicker {
    picker: Entity<Picker<VersionPickerDelegate>>,
}

impl VersionPicker {
    fn new(
        mut delegate: VersionPickerDelegate,
        versions: Task<Result<Vec<ShownVersion>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        delegate.picker = cx.weak_entity();
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        let focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, _| picker.delegate.focus_handle = focus_handle);
        cx.spawn_in(window, async move |this, cx| {
            let versions = versions.await.log_err().unwrap_or_default();
            this.update_in(cx, |this, window, cx| {
                this.picker.update(cx, |picker, cx| {
                    picker.delegate.versions = Some(
                        versions
                            .into_iter()
                            .map(|shown| Row {
                                written_at: written_at(shown.version.at),
                                shown,
                            })
                            .collect(),
                    );
                    picker.refresh(window, cx);
                });
            })
            .log_err();
        })
        .detach();
        Self { picker }
    }
}

impl ModalView for VersionPicker {}
impl EventEmitter<DismissEvent> for VersionPicker {}

impl Focusable for VersionPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for VersionPicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("LocalHistory")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

#[derive(Clone)]
struct Row {
    shown: ShownVersion,
    written_at: String,
}

pub(crate) struct VersionPickerDelegate {
    history: LocalHistory,
    name: SharedString,
    editor: Entity<Editor>,
    buffer: Entity<Buffer>,
    workspace: WeakEntity<Workspace>,
    picker: WeakEntity<VersionPicker>,
    /// `None` until they are read.
    versions: Option<Vec<Row>>,
    /// The rows that match what was typed, with the places to mark in the time.
    matches: Vec<(Row, Vec<usize>)>,
    selected: usize,
    focus_handle: FocusHandle,
}

impl VersionPickerDelegate {
    fn text_of(&self, row: &Row, cx: &App) -> Task<Result<String>> {
        let history = self.history.clone();
        let id = row.shown.version.id;
        cx.background_spawn(async move { history.ask(|store| store.text_of(id)) })
    }

    fn compare(&self, row: &Row, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let text = self.text_of(row, cx);
        let label = SharedString::from(row.written_at.clone());
        let editor = self.editor.clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let text = text.await?;
            let opening = workspace.update_in(cx, |workspace, window, cx| {
                TextDiffView::open_version(text, label, editor, workspace, window, cx)
            })?;
            if let Some(opening) = opening {
                opening.await?;
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Failed to show this version", window, cx, |_, _, _| None);
    }

    /// Puts the text into the open file, as an edit that can be undone and is not saved.
    fn restore(&self, row: &Row, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let text = self.text_of(row, cx);
        let buffer = self.buffer.clone();
        cx.spawn_in(window, async move |_, cx| {
            let text = text.await?;
            let diff = buffer.update(cx, |buffer, cx| buffer.diff(text, cx)).await;
            buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.apply_diff(diff, cx);
                buffer.finalize_last_transaction();
            });
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Failed to restore this version", window, cx, |_, _, _| None);
    }
}

impl PickerDelegate for VersionPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "local history"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        format!("Earlier versions of {}…", self.name).into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(match &self.versions {
            None => "Reading the history…".into(),
            Some(versions) if versions.is_empty() => "No earlier versions of this file yet.".into(),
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
        let query = query.trim().to_lowercase();
        self.matches = self
            .versions
            .iter()
            .flatten()
            .filter_map(|row| {
                if query.is_empty() {
                    return Some((row.clone(), Vec::new()));
                }
                let written_at = row.written_at.to_lowercase();
                if written_at.len() == row.written_at.len()
                    && let Some(at) = written_at.find(&query)
                {
                    let marked = written_at
                        .char_indices()
                        .map(|(index, _)| index)
                        .filter(|index| (at..at + query.len()).contains(index))
                        .collect();
                    return Some((row.clone(), marked));
                }
                let source = row.shown.version.source.label().to_lowercase();
                source.contains(&query).then(|| (row.clone(), Vec::new()))
            })
            .collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some((row, _)) = self.matches.get(self.selected).cloned() else {
            return;
        };
        match secondary {
            true => self.restore(&row, window, cx),
            false => self.compare(&row, window, cx),
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker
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
        let (row, marked) = self.matches.get(at)?;
        let source = row.shown.version.source;
        let icon = match source {
            Source::SavedHere => IconName::Pencil,
            Source::ChangedOutside => IconName::Terminal,
            Source::Before => IconName::Clock,
            Source::Committed => IconName::GitCommit,
        };
        let changed_lines = row.shown.added + row.shown.removed > 0;
        Some(
            ListItem::new(("local-history", at))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .debug_selector(move || format!("LOCAL-HISTORY-{at}"))
                        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                        .child(HighlightedLabel::new(
                            row.written_at.clone(),
                            marked.clone(),
                        ))
                        .child(
                            Label::new(source.label())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .when(changed_lines, |item| {
                    item.end_slot(DiffStat::new(
                        ("local-history-lines", at),
                        row.shown.added,
                        row.shown.removed,
                    ))
                }),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }
        let key = |action: &dyn gpui::Action, cx: &App| {
            KeyBinding::for_action_in(action, &self.focus_handle, cx).size(rems_from_px(12_f32))
        };
        Some(
            cyberpunk::dialog_footer()
                .child(
                    Button::new("local-history-restore", "Restore File")
                        .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                        .style(cyberpunk::Rank::Neutral.style())
                        .key_binding(key(&menu::SecondaryConfirm, cx))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx);
                        }),
                )
                .child(
                    Button::new("local-history-compare", "Compare")
                        .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                        .style(cyberpunk::Rank::Accent.style())
                        .key_binding(key(&menu::Confirm, cx))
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
    use fs::FakeFs;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::MultiWorkspace;

    struct Opened {
        _held: tempfile::TempDir,
        workspace: Entity<Workspace>,
        editor: Entity<Editor>,
    }

    async fn a_file_with_a_history(cx: &mut TestAppContext) -> (Opened, VisualTestContext) {
        let held = tempfile::tempdir().expect("a directory");
        let history = LocalHistory::kept_at(held.path().join("versions.db"));
        let shelf = path!("/work/shelf.rs");
        let now = crate::now();
        history
            .ask(|store| {
                store.record(shelf, "one\ntwo\n", Source::Before, now - 200_000)?;
                store.record(
                    shelf,
                    "one\nTWO\nthree\n",
                    Source::ChangedOutside,
                    now - 100_000,
                )
            })
            .expect("the history is written");
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init_with(history, cx);
            cx.bind_keys([
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("ctrl-enter", menu::SecondaryConfirm, None),
            ]);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/work"), json!({ "shelf.rs": "one\nTWO\nthree\n" }))
            .await;
        let project = Project::test(fs, [path!("/work").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(shelf.into(), Default::default(), window, cx)
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        cx.run_until_parked();
        cx.dispatch_action(Show);
        cx.run_until_parked();
        let opened = Opened {
            _held: held,
            workspace,
            editor,
        };
        (opened, cx)
    }

    fn rows(opened: &Opened, cx: &mut VisualTestContext) -> Vec<(Source, usize, usize)> {
        opened.workspace.read_with(cx, |workspace, cx| {
            let picker = workspace
                .active_modal::<VersionPicker>(cx)
                .expect("the history is open")
                .read(cx)
                .picker
                .read(cx);
            picker
                .delegate
                .matches
                .iter()
                .map(|(row, _)| (row.shown.version.source, row.shown.added, row.shown.removed))
                .collect()
        })
    }

    #[gpui::test]
    async fn the_versions_say_where_they_come_from_and_what_they_changed(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_file_with_a_history(cx).await;
        assert_eq!(
            rows(&opened, &mut cx),
            [(Source::ChangedOutside, 2, 1), (Source::Before, 0, 0)]
        );
        cx.simulate_input("before the");
        cx.run_until_parked();
        assert_eq!(rows(&opened, &mut cx), [(Source::Before, 0, 0)]);
    }

    #[gpui::test]
    async fn an_earlier_version_comes_back_as_an_edit_that_can_be_undone(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_file_with_a_history(cx).await;
        let row = cx
            .debug_bounds("LOCAL-HISTORY-1")
            .expect("the older version is shown")
            .center();
        cx.simulate_mouse_move(row, None, Modifiers::none());
        cx.simulate_keystrokes("down ctrl-enter");
        cx.run_until_parked();
        let text =
            |cx: &mut VisualTestContext| opened.editor.read_with(cx, |editor, cx| editor.text(cx));
        assert_eq!(text(&mut cx), "one\ntwo\n");
        opened.workspace.read_with(&cx, |workspace, cx| {
            assert!(workspace.active_modal::<VersionPicker>(cx).is_none());
        });
        opened.editor.update_in(&mut cx, |editor, window, cx| {
            assert!(
                editor.buffer().read(cx).read(cx).is_dirty(),
                "nothing is saved without being asked"
            );
            editor.undo(&Default::default(), window, cx);
        });
        assert_eq!(text(&mut cx), "one\nTWO\nthree\n");
    }

    #[gpui::test]
    async fn a_click_shows_what_has_changed_since_a_version(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_file_with_a_history(cx).await;
        let row = cx
            .debug_bounds("LOCAL-HISTORY-1")
            .expect("the older version is shown")
            .center();
        cx.simulate_click(row, Modifiers::none());
        cx.run_until_parked();
        let title = opened.workspace.read_with(&cx, |workspace, cx| {
            let item = workspace.active_item(cx).expect("something is open");
            assert!(item.downcast::<TextDiffView>().is_some());
            item.tab_content_text(0, cx).to_string()
        });
        assert!(title.ends_with(" ↔ shelf.rs"), "{title}");
    }
}
