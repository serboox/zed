use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use db_client::{ConnectionId, DEFAULT_PAGE_SIZE, DatabaseDriver, TableName};
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, SharedString,
    Subscription, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{Icon, IconName, Label, ListItem, ListItemSpacing, prelude::*};
use workspace::{ModalView, Workspace};

use crate::result_view::{ResultView, format_query_error};
use crate::store::{DatabaseStore, SchemaObjectKind, SchemaObjectRef};

/// A workspace modal wrapping the go-to-object fuzzy picker. Confirming an
/// entry opens that table/view's data grid (or its owning table's, for a
/// column entry) in the active pane.
pub struct GoToObjectPalette {
    picker: Entity<Picker<GoToObjectDelegate>>,
    _subscription: Subscription,
}

impl GoToObjectPalette {
    pub fn new(
        store: Entity<DatabaseStore>,
        workspace: WeakEntity<Workspace>,
        connection_id: ConnectionId,
        connection_label: SharedString,
        driver: DatabaseDriver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let objects = store.read(cx).schema_objects(connection_id);
        let delegate = GoToObjectDelegate::new(
            store,
            workspace,
            connection_id,
            connection_label,
            driver,
            objects,
        );
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        // The picker emits DismissEvent on confirm/escape; forward it so the
        // workspace's modal layer (which watches THIS view, not the inner
        // picker) actually closes the palette.
        let subscription = cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| {
            cx.emit(DismissEvent);
        });
        Self {
            picker,
            _subscription: subscription,
        }
    }
}

impl ModalView for GoToObjectPalette {}

impl EventEmitter<DismissEvent> for GoToObjectPalette {}

impl Focusable for GoToObjectPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for GoToObjectPalette {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

pub struct GoToObjectDelegate {
    store: Entity<DatabaseStore>,
    workspace: WeakEntity<Workspace>,
    connection_id: ConnectionId,
    connection_label: SharedString,
    driver: DatabaseDriver,
    objects: Vec<SchemaObjectRef>,
    // The label of each object, in the same order. Made once, when the palette
    // opens: neither changes while it is open.
    candidates: Arc<Vec<StringMatchCandidate>>,
    matches: Vec<StringMatch>,
    selected_index: usize,
    // Tells the search for an earlier query to stop.
    cancel_search: Arc<AtomicBool>,
}

impl GoToObjectDelegate {
    fn new(
        store: Entity<DatabaseStore>,
        workspace: WeakEntity<Workspace>,
        connection_id: ConnectionId,
        connection_label: SharedString,
        driver: DatabaseDriver,
        objects: Vec<SchemaObjectRef>,
    ) -> Self {
        let candidates = objects
            .iter()
            .enumerate()
            .map(|(id, object)| StringMatchCandidate::new(id, &object.display_label()))
            .collect();
        Self {
            store,
            workspace,
            connection_id,
            connection_label,
            driver,
            objects,
            candidates: Arc::new(candidates),
            matches: Vec::new(),
            selected_index: 0,
            cancel_search: Arc::default(),
        }
    }

    fn icon_for(kind: SchemaObjectKind) -> IconName {
        match kind {
            SchemaObjectKind::Database => IconName::DatabaseZap,
            SchemaObjectKind::Table => IconName::FileGeneric,
            SchemaObjectKind::View => IconName::Eye,
            SchemaObjectKind::Column => IconName::Hash,
        }
    }

    /// Opens the data grid for the entry's table (for a table/view entry) or
    /// its owning table (for a column entry). Database entries have nothing
    /// to page through and are ignored on confirm.
    fn open_data(&self, object: &SchemaObjectRef, window: &mut Window, cx: &mut App) {
        let Some(table) = &object.table else { return };
        let Some(sql) = self
            .driver
            .preview_query(TableName::new(&object.database, table), DEFAULT_PAGE_SIZE)
        else {
            return;
        };
        let connection_id = self.connection_id;
        let database = object.database.clone();
        let title = SharedString::from(table.clone());
        let task = self.store.update(cx, |store, cx| {
            store.execute_query(connection_id, database, sql, cx)
        });
        let store_weak = self.store.downgrade();
        let env_color = crate::panel::connection_env_color(&store_weak, connection_id, cx);
        let result_view = cx.new(|cx| ResultView::new(title, cx).with_env_color(env_color));
        let rv = result_view.clone();
        let workspace = self.workspace.clone();
        window
            .spawn(cx, async move |cx| {
                let outcome = task.await;
                rv.update(cx, |view, cx| match outcome {
                    Ok(result) => view.set_result(result, cx),
                    Err(err) => view.set_error(format_query_error(&err), cx),
                });
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        crate::panel::add_result_item(workspace, result_view, window, cx);
                    })
                    .ok();
            })
            .detach();
    }
}

impl PickerDelegate for GoToObjectDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "go to database object"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        format!(
            "Go to database, table, view, or column in {}...",
            self.connection_label
        )
        .into()
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.cancel_search.store(true, Ordering::Relaxed);
        self.cancel_search = Arc::default();

        if query.is_empty() {
            self.matches = self
                .candidates
                .iter()
                .map(|candidate| StringMatch {
                    candidate_id: candidate.id,
                    score: 0.,
                    positions: Vec::new(),
                    string: candidate.string.clone(),
                })
                .collect();
            self.selected_index = 0;
            cx.notify();
            return Task::ready(());
        }

        let candidates = self.candidates.clone();
        let cancel_search = self.cancel_search.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = match_strings(
                candidates,
                &query,
                true,
                true,
                200,
                cancel_search.clone(),
                executor,
            )
            .await;
            if cancel_search.load(Ordering::Relaxed) {
                return;
            }
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                    cx.notify();
                })
                .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(m) = self.matches.get(self.selected_index) else {
            return;
        };
        let Some(object) = self.objects.get(m.candidate_id).cloned() else {
            return;
        };
        self.open_data(&object, window, cx);
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let m = self.matches.get(ix)?;
        let object = self.objects.get(m.candidate_id)?;
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(Self::icon_for(object.kind)))
                .child(Label::new(object.display_label())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(table: &str, column: &str) -> SchemaObjectRef {
        SchemaObjectRef {
            kind: SchemaObjectKind::Column,
            database: "shop".to_string(),
            table: Some(table.to_string()),
            column: Some(column.to_string()),
        }
    }

    #[gpui::test]
    fn typing_searches_in_the_background_and_only_the_last_query_counts(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let store = cx.new(DatabaseStore::new);
        let objects = vec![
            column("users", "id"),
            column("users", "name"),
            column("orders", "total"),
        ];
        let (picker, cx) = cx.add_window_view(|window, cx| {
            let delegate = GoToObjectDelegate::new(
                store,
                WeakEntity::new_invalid(),
                ConnectionId::nil(),
                "shop".into(),
                DatabaseDriver::MySQL,
                objects,
            );
            Picker::uniform_list(delegate, window, cx)
        });
        cx.run_until_parked();
        let labels = |picker: &Picker<GoToObjectDelegate>| {
            picker
                .delegate
                .matches
                .iter()
                .map(|found| found.string.clone())
                .collect::<Vec<_>>()
        };
        let candidates = picker.read_with(cx, |picker, _| {
            assert_eq!(labels(picker).len(), 3, "an empty query lists everything");
            picker.delegate.candidates.clone()
        });

        picker.update_in(cx, |picker, window, cx| {
            picker.update_matches("total".to_string(), window, cx);
            let earlier_search = picker.delegate.cancel_search.clone();
            assert_eq!(
                labels(picker).len(),
                3,
                "the search must not run before the keystroke is handled"
            );
            picker.update_matches("name".to_string(), window, cx);
            assert!(earlier_search.load(Ordering::Relaxed));
        });
        cx.run_until_parked();

        picker.read_with(cx, |picker, _| {
            assert_eq!(labels(picker), vec!["shop.users.name".to_string()]);
            assert!(
                Arc::ptr_eq(&picker.delegate.candidates, &candidates),
                "the labels are made once"
            );
        });
    }
}
