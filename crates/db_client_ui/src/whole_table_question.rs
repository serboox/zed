use std::ops::Range;

use db_client::whole_table::{WholeTableChange, whole_table_changes};
use db_client::{ConnectionId, DatabaseDriver};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    HighlightStyle, ScrollHandle, SharedString, StyledText, Window, prelude::*,
};
use settings::Settings as _;
use ui::{Button, Label, LabelSize, ScrollAxes, Scrollbars, WithScrollbar, cyberpunk, prelude::*};
use workspace::{DismissDecision, ModalView, Workspace};

use crate::panel::connection_env_color;
use crate::sql_highlight::highlighted_ranges;
use crate::statement_chooser::DatabaseConsoleSettings;
use crate::store::DatabaseStore;

/// More of a statement than this says nothing new, and laying it out is slow.
const SHOWN_CHARACTERS: usize = 20_000;

/// What `statements` are to be asked about before they run on the connection:
/// nothing when the question is switched off, and nothing on a connection that
/// refuses writes anyway.
pub(crate) fn changes_to_ask_about<'a>(
    store: &Entity<DatabaseStore>,
    connection_id: ConnectionId,
    statements: impl IntoIterator<Item = &'a str>,
    cx: &App,
) -> Vec<WholeTableChange> {
    if !DatabaseConsoleSettings::get_global(cx).confirm_whole_table_changes {
        return Vec::new();
    }
    let Some(driver) = store
        .read(cx)
        .connections()
        .iter()
        .find(|connection| connection.config.id == connection_id)
        .filter(|connection| !connection.config.read_only)
        .map(|connection| connection.config.driver)
    else {
        return Vec::new();
    };
    statements
        .into_iter()
        .flat_map(|statement| whole_table_changes(driver, statement))
        .collect()
}

pub(crate) type OnAnswer = Box<dyn FnOnce(&mut Window, &mut App)>;

struct ShownChange {
    headline: SharedString,
    target: Option<SharedString>,
    sql: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    hidden_characters: usize,
}

impl ShownChange {
    fn new(change: WholeTableChange, driver: DatabaseDriver, cx: &App) -> Self {
        let mut sql = change.statement;
        let mut hidden_characters = 0;
        if let Some((cut, _)) = sql.char_indices().nth(SHOWN_CHARACTERS) {
            hidden_characters = sql.chars().count() - SHOWN_CHARACTERS;
            sql.truncate(cut);
        }
        Self {
            headline: change.headline.into(),
            target: change.target.map(SharedString::from),
            highlights: highlighted_ranges(&sql, driver, cx),
            sql: sql.into(),
            hidden_characters,
        }
    }
}

/// Asks before statements that change a whole table run.
pub(crate) struct WholeTableQuestion {
    focus_handle: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    scroll_handle: ScrollHandle,
    title: &'static str,
    connection_label: SharedString,
    driver: DatabaseDriver,
    env_color: Option<gpui::Hsla>,
    changes: Vec<ShownChange>,
    on_confirm: Option<OnAnswer>,
    on_cancel: Option<OnAnswer>,
}

impl WholeTableQuestion {
    pub(crate) fn set_title(&mut self, title: &'static str, cx: &mut Context<Self>) {
        self.title = title;
        cx.notify();
    }

    pub(crate) fn open(
        workspace: &mut Workspace,
        store: &Entity<DatabaseStore>,
        connection_id: ConnectionId,
        changes: Vec<WholeTableChange>,
        on_confirm: OnAnswer,
        on_cancel: Option<OnAnswer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let env_color = connection_env_color(&store.downgrade(), connection_id, cx);
        let Some((connection_label, driver)) = store
            .read(cx)
            .connections()
            .iter()
            .find(|connection| connection.config.id == connection_id)
            .map(|connection| (connection.config.label.clone(), connection.config.driver))
        else {
            return;
        };
        workspace.toggle_modal(window, cx, move |_, cx| Self {
            focus_handle: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            confirm_focus: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            title: "This Changes a Whole Table",
            connection_label: connection_label.into(),
            driver,
            env_color,
            changes: changes
                .into_iter()
                .map(|change| ShownChange::new(change, driver, cx))
                .collect(),
            on_confirm: Some(on_confirm),
            on_cancel,
        });
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(on_confirm) = self.on_confirm.take() else {
            return;
        };
        self.on_cancel = None;
        cx.emit(DismissEvent);
        window.defer(cx, on_confirm);
    }

    fn answer_with_the_focused_button(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_focus.is_focused(window) {
            self.confirm(window, cx);
        } else {
            cx.emit(DismissEvent);
        }
    }

    fn focus_the_other_button(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let other = if self.cancel_focus.is_focused(window) {
            &self.confirm_focus
        } else {
            &self.cancel_focus
        };
        window.focus(other, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn headlines(&self) -> Vec<(String, Option<String>)> {
        self.changes
            .iter()
            .map(|change| {
                (
                    change.headline.to_string(),
                    change.target.as_ref().map(|target| target.to_string()),
                )
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn connection_shown(&self) -> (String, Option<gpui::Hsla>) {
        (self.connection_label.to_string(), self.env_color)
    }

    #[cfg(test)]
    pub(crate) fn cancel_is_focused(&self, window: &Window) -> bool {
        self.cancel_focus.is_focused(window)
    }

    #[cfg(test)]
    pub(crate) fn scroll_handle(&self) -> ScrollHandle {
        self.scroll_handle.clone()
    }

    fn render_change(change: &ShownChange, cx: &App) -> impl IntoElement + use<> {
        let buffer_font = theme::theme_settings(cx).buffer_font(cx).clone();
        v_flex()
            .flex_none()
            .items_start()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(change.headline.clone()).color(Color::Error))
                    .children(
                        change
                            .target
                            .clone()
                            .map(|target| Label::new(target).weight(FontWeight::BOLD)),
                    ),
            )
            .child(
                div()
                    .font(buffer_font)
                    .text_ui_sm(cx)
                    .whitespace_nowrap()
                    .child(
                        StyledText::new(change.sql.clone())
                            .with_highlights(change.highlights.iter().cloned()),
                    ),
            )
            .when(change.hidden_characters > 0, |column| {
                column.child(
                    Label::new(format!("… {} more characters", change.hidden_characters))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
    }
}

impl EventEmitter<DismissEvent> for WholeTableQuestion {}

impl ModalView for WholeTableQuestion {
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        if let Some(on_cancel) = self.on_cancel.take() {
            window.defer(cx, on_cancel);
        }
        DismissDecision::Dismiss(true)
    }
}

impl Focusable for WholeTableQuestion {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.cancel_focus.clone()
    }
}

impl Render for WholeTableQuestion {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let changes: Vec<_> = self
            .changes
            .iter()
            .map(|change| Self::render_change(change, cx))
            .collect();
        crate::widgets::dialog_surface("Whole Table Question", window, cx)
            .key_context("WholeTableQuestion")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.answer_with_the_focused_button(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.focus_the_other_button(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.focus_the_other_button(window, cx);
            }))
            .child(crate::widgets::dialog_header(
                self.title,
                "whole-table-close",
                cx.listener(|_, _, _, cx| cx.emit(DismissEvent)),
                cx,
            ))
            .child(
                h_flex()
                    .debug_selector(|| "WHOLE_TABLE_CONNECTION".to_string())
                    .flex_none()
                    .w_full()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .overflow_hidden()
                    .when_some(self.env_color, |row, color| {
                        row.bg(color.opacity(0.12)).child(
                            div()
                                .flex_none()
                                .w(px(8.))
                                .h(px(8.))
                                .rounded_full()
                                .bg(color),
                        )
                    })
                    .child(
                        div().min_w_0().child(
                            Label::new(self.connection_label.clone())
                                .weight(FontWeight::BOLD)
                                .truncate(),
                        ),
                    )
                    .child(
                        div().flex_none().child(
                            Label::new(self.driver.to_string())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    ),
            )
            .child(
                cyberpunk::dialog_body().child(
                    v_flex()
                        .id("whole-table-statements")
                        .debug_selector(|| "WHOLE_TABLE_STATEMENTS".to_string())
                        .w_full()
                        .items_start()
                        .p_3()
                        .gap_3()
                        .overflow_scroll()
                        .track_scroll(&self.scroll_handle)
                        .children(changes)
                        .custom_scrollbars(
                            Scrollbars::always_visible(ScrollAxes::Both)
                                .tracked_scroll_handle(&self.scroll_handle),
                            window,
                            cx,
                        ),
                ),
            )
            .child(
                cyberpunk::dialog_footer()
                    .child(
                        Button::new("whole-table-cancel", "Cancel")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Neutral.style())
                            .track_focus(&self.cancel_focus)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("whole-table-confirm", "Run Anyway")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Destructive.style())
                            .track_focus(&self.confirm_focus)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_runs::test_support::HangingProvider;

    #[gpui::test]
    async fn a_connection_that_refuses_writes_is_not_asked_about(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let store = cx.new(DatabaseStore::new);
        for (read_only, expected) in [(false, 1), (true, 0)] {
            let config = db_client::ConnectionConfig {
                read_only,
                ..Default::default()
            };
            let connection_id = config.id;
            store.update(cx, |store, cx| {
                store.add_connected_for_test(config, HangingProvider::new(true, false), cx);
            });
            let asked = cx.update(|cx| {
                changes_to_ask_about(
                    &store,
                    connection_id,
                    ["SELECT 1", "DELETE FROM orders"],
                    cx,
                )
            });
            assert_eq!(asked.len(), expected, "read-only: {read_only}");
        }
    }
}
