use std::sync::Arc;

use db_client::connection::ConnectionId;
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Window,
    prelude::*,
};
use ui::{
    Button, Icon, IconName, Label, LabelSize, PopoverMenu, PopoverMenuHandle, cyberpunk, prelude::*,
};
use util::ResultExt;
use workspace::{ModalView, StatusItemView, item::ItemHandle};

use sqlparser::dialect::Dialect;

use crate::sql_ast::splitting_dialect_for_driver;
use crate::store::{DatabaseStore, DatabaseStoreEvent};

/// Splits `text` into individual SQL statements using the same quote/comment
/// aware boundary detection as the query console's statement-at-cursor
/// resolution, so a heavy multi-statement script is never split mid-string.
pub(crate) fn split_sql_statements(text: &str, dialect: Option<&dyn Dialect>) -> Vec<String> {
    crate::panel::statement_runs_in_range(text, 0..text.len(), dialect)
        .into_iter()
        .map(|run| run.sql)
        .collect()
}

/// One statement's outcome within an [`ExecJob`], recorded so the detail
/// popover can show exactly which statements failed and why.
#[derive(Clone, Debug)]
pub struct ExecStatementOutcome {
    pub index: usize,
    pub error: Option<String>,
}

/// Tracks a single "Exec" run (a pasted or file-loaded multi-statement
/// script) executed sequentially against one connection. Cancellation is
/// checked between statements only -- a statement already in flight always
/// runs to completion, mirroring the same limitation `table_copy`'s
/// cancel-mid-batch accepts for the same reason (no per-statement cancel
/// token is exposed by `DbProvider`).
#[derive(Clone, Debug)]
pub struct ExecJob {
    pub id: usize,
    pub connection_id: ConnectionId,
    pub label: SharedString,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub done: bool,
    pub outcomes: Vec<ExecStatementOutcome>,
}

impl ExecJob {
    pub fn is_running(&self) -> bool {
        !self.done && !self.cancelled
    }
}

impl DatabaseStore {
    /// Splits `sql_text` into statements and runs them sequentially against
    /// `id`/`database`, updating the returned job's progress as each
    /// statement finishes. Returns `None` (no job started) for a
    /// whitespace-only script.
    pub fn start_exec_job(
        &mut self,
        id: ConnectionId,
        database: String,
        label: SharedString,
        sql_text: String,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let dialect = self
            .connections()
            .iter()
            .find(|connection| connection.config.id == id)
            .and_then(|connection| splitting_dialect_for_driver(connection.config.driver));
        let statements = split_sql_statements(&sql_text, dialect.as_deref());
        if statements.is_empty() {
            return None;
        }
        let job_id = self.next_exec_job_id;
        self.next_exec_job_id += 1;
        self.exec_jobs.push(ExecJob {
            id: job_id,
            connection_id: id,
            label,
            total: statements.len(),
            completed: 0,
            failed: 0,
            cancelled: false,
            done: false,
            outcomes: Vec::new(),
        });
        cx.emit(DatabaseStoreEvent::ExecJobsChanged);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let stops_before = this
                .read_with(cx, |store, _| store.stop_requests(id))
                .unwrap_or_default();
            for (index, statement) in statements.into_iter().enumerate() {
                // A stop asked for elsewhere, from the status bar or the keyboard,
                // between two statements ends the script as well.
                let cancelled = this
                    .update(cx, |store, cx| {
                        let stopped_elsewhere = store.stop_requests(id) != stops_before;
                        let Some(job) = store.exec_jobs.iter_mut().find(|job| job.id == job_id)
                        else {
                            return true;
                        };
                        if stopped_elsewhere && !job.cancelled {
                            job.cancelled = true;
                            cx.emit(DatabaseStoreEvent::ExecJobsChanged);
                            cx.notify();
                        }
                        job.cancelled
                    })
                    .unwrap_or(true);
                if cancelled {
                    break;
                }

                let task = this
                    .update(cx, |store, cx| {
                        store.execute_query(id, database.clone(), statement, cx)
                    })
                    .ok();
                let Some(task) = task else { break };
                let result = task.await;

                let updated = this
                    .update(cx, |store, cx| {
                        let Some(job) = store.exec_jobs.iter_mut().find(|job| job.id == job_id)
                        else {
                            return false;
                        };
                        job.completed += 1;
                        if let Err(error) = result {
                            // A statement stopped on request ends the script
                            // and is not a failure of the statement.
                            if crate::query_runs::is_cancelled(&error) {
                                job.cancelled = true;
                            } else {
                                job.failed += 1;
                                job.outcomes.push(ExecStatementOutcome {
                                    index,
                                    error: Some(error.to_string()),
                                });
                            }
                        }
                        cx.emit(DatabaseStoreEvent::ExecJobsChanged);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !updated {
                    break;
                }
            }
            this.update(cx, |store, cx| {
                if let Some(job) = store.exec_jobs.iter_mut().find(|job| job.id == job_id) {
                    job.done = true;
                }
                cx.emit(DatabaseStoreEvent::ExecJobsChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();

        Some(job_id)
    }

    /// Ends the script after the statement it is on, and stops that statement
    /// on the server, rolling back the transaction it had open.
    pub fn cancel_exec_job(&mut self, job_id: usize, cx: &mut Context<Self>) {
        let mut connection = None;
        if let Some(job) = self.exec_jobs.iter_mut().find(|job| job.id == job_id) {
            job.cancelled = true;
            connection = Some(job.connection_id);
        }
        cx.emit(DatabaseStoreEvent::ExecJobsChanged);
        cx.notify();
        if let Some(connection) = connection {
            drop(self.stop_queries(connection, cx));
        }
    }

    pub fn dismiss_exec_job(&mut self, job_id: usize, cx: &mut Context<Self>) {
        self.exec_jobs.retain(|job| job.id != job_id);
        cx.emit(DatabaseStoreEvent::ExecJobsChanged);
        cx.notify();
    }
}

/// Invoked when the Exec dialog is confirmed with the script text to run.
pub type ExecRunCallback = Arc<dyn Fn(String, &mut Window, &mut App)>;

/// A modal offering a pasted or file-loaded multi-statement SQL script to run
/// against a connection, kept entirely separate from the connection's
/// persistent query console file.
pub struct ExecDialog {
    focus_handle: FocusHandle,
    connection_label: SharedString,
    sql_editor: Entity<Editor>,
    on_run: Option<ExecRunCallback>,
}

pub enum ExecDialogEvent {
    Dismissed,
}

impl ExecDialog {
    pub fn new(
        connection_label: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sql_editor = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_placeholder_text(
                "Paste a heavy or multi-statement SQL script, or load one from a file…",
                window,
                cx,
            );
            editor
        });
        Self {
            focus_handle: cx.focus_handle(),
            connection_label,
            sql_editor,
            on_run: None,
        }
    }

    pub fn on_run(mut self, callback: ExecRunCallback) -> Self {
        self.on_run = Some(callback);
        self
    }

    /// Replaces the editor's text with `text` (called after a file is loaded
    /// from disk), so the dialog can preview/edit it before running.
    pub fn set_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.sql_editor.update(cx, |editor, cx| {
            editor.set_text(text, window, cx);
        });
    }

    pub fn text(&self, cx: &App) -> String {
        self.sql_editor.read(cx).text(cx)
    }

    fn load_from_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path_rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = path_rx
                .await
                .log_err()
                .and_then(|result| result.log_err())
                .flatten()
                .and_then(|paths| paths.into_iter().next())
            else {
                return;
            };
            let text = cx
                .background_executor()
                .spawn(async move { std::fs::read_to_string(&path) })
                .await;
            let Some(text) = text.log_err() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.set_text(text, window, cx);
            })
            .ok();
        })
        .detach();
    }
}

impl EventEmitter<ExecDialogEvent> for ExecDialog {}
impl EventEmitter<DismissEvent> for ExecDialog {}
impl ModalView for ExecDialog {}

impl Focusable for ExecDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ExecDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::widgets::dialog_surface_large("Exec SQL", window, cx)
            .track_focus(&self.focus_handle)
            .key_context("ExecDialog")
            .child(crate::widgets::dialog_header(
                format!("Exec on {}…", self.connection_label),
                "exec-dialog-close",
                cx.listener(|_, _, _, cx| {
                    cx.emit(ExecDialogEvent::Dismissed);
                    cx.emit(DismissEvent);
                }),
                cx,
            ))
            .child(
                cyberpunk::dialog_body().child(
                    v_flex()
                        .id("exec-dialog-body")
                        .size_full()
                        .px_2()
                        .pb_2()
                        .gap_1()
                        .child(
                            Label::new(
                                "Runs a script of one or more statements sequentially, \
                                 separately from this connection's SQL Queries console.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        )
                        .child(cyberpunk::dialog_field_fill(
                            "Script",
                            cx,
                            // The box has a definite size from the flex layout,
                            // which a multi-line editor needs to avoid painting
                            // a sliver.
                            div().size_full().child(self.sql_editor.clone()),
                        )),
                ),
            )
            .child(
                cyberpunk::dialog_footer()
                    .child(
                        Button::new("exec-load-file", "Load from file…")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Quiet.style())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.load_from_file(window, cx);
                            })),
                    )
                    .child(
                        Button::new("exec-cancel", "Cancel")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Neutral.style())
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ExecDialogEvent::Dismissed);
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("exec-run", "Run")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Accent.style())
                            .on_click(cx.listener(|this, _, window, cx| {
                                let text = this.sql_editor.read(cx).text(cx);
                                if let Some(callback) = this.on_run.clone() {
                                    callback(text, window, cx);
                                }
                                cx.emit(DismissEvent);
                            })),
                    ),
            )
    }
}

/// Global status-bar indicator for background "Exec" jobs, mirroring
/// `activity_indicator`'s always-present-but-usually-empty pattern: renders
/// nothing when there are no jobs, otherwise a small clickable summary that
/// opens a popover listing every job with its progress and a Cancel/Dismiss
/// action.
pub struct ExecStatusIndicator {
    // The Database Explorer's `DatabaseStore` is a lazily-initialized app
    // global (set only once the panel itself loads), which can postdate this
    // indicator's own construction in the status bar -- so the binding is
    // acquired lazily on first render, not required up front.
    store: Option<Entity<DatabaseStore>>,
    popover_handle: PopoverMenuHandle<ui::ContextMenu>,
    _subscription: Option<gpui::Subscription>,
}

impl ExecStatusIndicator {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            store: None,
            popover_handle: PopoverMenuHandle::default(),
            _subscription: None,
        }
    }

    fn ensure_bound_to_store(&mut self, cx: &mut Context<Self>) {
        if self.store.is_some() {
            return;
        }
        let Some(store) = DatabaseStore::global(cx) else {
            return;
        };
        let subscription = cx.subscribe(&store, |_, _, event, cx| {
            if matches!(event, DatabaseStoreEvent::ExecJobsChanged) {
                cx.notify();
            }
        });
        self.store = Some(store);
        self._subscription = Some(subscription);
    }
}

impl Render for ExecStatusIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_bound_to_store(cx);
        let Some(store) = self.store.clone() else {
            return div().into_any_element();
        };
        let jobs = store.read(cx).exec_jobs.clone();
        if jobs.is_empty() {
            return div().into_any_element();
        }

        let running = jobs.iter().filter(|job| job.is_running()).count();
        let summary = if running > 0 {
            let job = jobs.iter().find(|job| job.is_running()).expect("running");
            format!("Exec {}/{}", job.completed, job.total)
        } else {
            let failed: usize = jobs.iter().map(|job| job.failed).sum();
            if failed > 0 {
                format!("Exec: {failed} failed")
            } else {
                "Exec: done".to_string()
            }
        };

        div()
            .debug_selector(|| "exec-status-indicator".to_string())
            .child(
                PopoverMenu::new("exec-status-popover")
                    .menu(move |window, cx| {
                        let store = store.clone();
                        let jobs = store.read(cx).exec_jobs.clone();
                        Some(ui::ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for job in jobs {
                                let label = if job.done {
                                    format!(
                                        "{} — {}/{} done, {} failed",
                                        job.label, job.completed, job.total, job.failed
                                    )
                                } else {
                                    format!(
                                        "{} — {}/{} running…",
                                        job.label, job.completed, job.total
                                    )
                                };
                                let store_for_entry = store.clone();
                                let job_id = job.id;
                                let done = job.done;
                                menu = menu.entry(label, None, move |_, cx| {
                                    store_for_entry.update(cx, |store, cx| {
                                        if done {
                                            store.dismiss_exec_job(job_id, cx);
                                        } else {
                                            store.cancel_exec_job(job_id, cx);
                                        }
                                    });
                                });
                            }
                            menu
                        }))
                    })
                    .with_handle(self.popover_handle.clone())
                    .trigger(
                        Button::new("exec-status-trigger", summary)
                            .style(cyberpunk::Rank::Quiet.style())
                            .start_icon(
                                Icon::new(if running > 0 {
                                    IconName::ArrowCircle
                                } else {
                                    IconName::Check
                                })
                                .size(IconSize::XSmall),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl StatusItemView for ExecStatusIndicator {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}

#[cfg(test)]
mod tests {
    /// The shell's own border, plus rounding slack: a row inside it
    /// cannot be flush with its outer edge.
    const BORDER_AND_A_LITTLE: gpui::Pixels = px(1.5);

    use super::*;
    use gpui::px;

    #[test]
    fn split_sql_statements_separates_a_multi_statement_script() {
        let text = "INSERT INTO t VALUES (1);\nUPDATE t SET a = 1 WHERE id = 1;\n";
        let statements = split_sql_statements(text, None);
        assert_eq!(
            statements,
            vec![
                "INSERT INTO t VALUES (1)".to_string(),
                "UPDATE t SET a = 1 WHERE id = 1".to_string(),
            ]
        );
    }

    #[test]
    fn split_sql_statements_ignores_semicolons_inside_string_literals() {
        let text = "INSERT INTO t (name) VALUES ('a;b');\nSELECT 1;";
        let statements = split_sql_statements(text, None);
        assert_eq!(
            statements,
            vec![
                "INSERT INTO t (name) VALUES ('a;b')".to_string(),
                "SELECT 1".to_string(),
            ]
        );
    }

    #[test]
    fn split_sql_statements_is_empty_for_blank_input() {
        assert!(split_sql_statements("   \n\t  ", None).is_empty());
    }

    #[gpui::test]
    async fn start_exec_job_runs_every_statement_and_reports_failures(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::store::DatabaseStore;
        use db_client::provider::DbProvider;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl DbProvider for CountingProvider {
            async fn ping(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn list_databases(&self) -> anyhow::Result<Vec<db_client::schema::DatabaseInfo>> {
                Ok(Vec::new())
            }
            async fn list_tables(
                &self,
                _database: &str,
            ) -> anyhow::Result<Vec<db_client::schema::TableInfo>> {
                Ok(Vec::new())
            }
            async fn describe_table(
                &self,
                _database: &str,
                _table: &str,
            ) -> anyhow::Result<Vec<db_client::schema::ColumnInfo>> {
                Ok(Vec::new())
            }
            async fn execute_query(
                &self,
                _database: &str,
                sql: &str,
            ) -> anyhow::Result<db_client::schema::QueryResult> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if sql.contains("FAIL") {
                    anyhow::bail!("simulated failure");
                }
                Ok(db_client::schema::QueryResult {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    rows_affected: 1,
                    execution_time_ms: 0,
                    timing: None,
                    raw_documents: None,
                })
            }
            async fn get_table_ddl(&self, _database: &str, _table: &str) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let store = cx.new(DatabaseStore::new);
        let config = db_client::ConnectionConfig {
            label: "exec-test".to_string(),
            ..Default::default()
        };
        let connection_id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(
                config,
                Arc::new(CountingProvider {
                    calls: calls.clone(),
                }),
                cx,
            );
        });

        let job_id = store.update(cx, |store, cx| {
            store.start_exec_job(
                connection_id,
                "mydb".to_string(),
                "exec-test".into(),
                "INSERT INTO t VALUES (1);\nSELECT FAIL;\nSELECT 1;".to_string(),
                cx,
            )
        });
        assert!(job_id.is_some(), "a non-empty script must start a job");
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let job = store
                .exec_jobs
                .iter()
                .find(|job| job.id == job_id.unwrap())
                .expect("job should still be tracked after completion");
            assert!(job.done, "job must be marked done once every statement ran");
            assert_eq!(job.total, 3);
            assert_eq!(
                job.completed, 3,
                "every statement must run even after a failure"
            );
            assert_eq!(job.failed, 1);
            assert_eq!(job.outcomes.len(), 1);
            assert_eq!(job.outcomes[0].index, 1);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[gpui::test]
    async fn cancel_exec_job_stops_before_the_next_statement(cx: &mut gpui::TestAppContext) {
        use crate::store::DatabaseStore;
        use db_client::provider::DbProvider;
        use std::sync::Arc;

        struct SlowProvider;

        #[async_trait::async_trait]
        impl DbProvider for SlowProvider {
            async fn ping(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn list_databases(&self) -> anyhow::Result<Vec<db_client::schema::DatabaseInfo>> {
                Ok(Vec::new())
            }
            async fn list_tables(
                &self,
                _database: &str,
            ) -> anyhow::Result<Vec<db_client::schema::TableInfo>> {
                Ok(Vec::new())
            }
            async fn describe_table(
                &self,
                _database: &str,
                _table: &str,
            ) -> anyhow::Result<Vec<db_client::schema::ColumnInfo>> {
                Ok(Vec::new())
            }
            async fn execute_query(
                &self,
                _database: &str,
                _sql: &str,
            ) -> anyhow::Result<db_client::schema::QueryResult> {
                Ok(db_client::schema::QueryResult {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    rows_affected: 1,
                    execution_time_ms: 0,
                    timing: None,
                    raw_documents: None,
                })
            }
            async fn get_table_ddl(&self, _database: &str, _table: &str) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let store = cx.new(DatabaseStore::new);
        let config = db_client::ConnectionConfig {
            label: "exec-cancel-test".to_string(),
            ..Default::default()
        };
        let connection_id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SlowProvider), cx);
        });

        let job_id = store
            .update(cx, |store, cx| {
                store.start_exec_job(
                    connection_id,
                    "mydb".to_string(),
                    "exec-cancel-test".into(),
                    "SELECT 1;\nSELECT 2;\nSELECT 3;".to_string(),
                    cx,
                )
            })
            .unwrap();

        store.update(cx, |store, cx| {
            store.cancel_exec_job(job_id, cx);
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let job = store
                .exec_jobs
                .iter()
                .find(|job| job.id == job_id)
                .expect("cancelled job stays visible until dismissed");
            assert!(
                job.completed < job.total,
                "cancelling before the loop starts must stop it short of completion"
            );
        });
    }
    // The same reference shape as every other dialog in this crate, measured on
    // this one: the way out in the header's far corner, the confirming action in
    // the footer's, and nothing hanging past the window's edge.
    #[gpui::test]
    async fn the_way_out_and_the_confirming_action_end_in_opposite_corners(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let window = cx.add_window(|window, cx| ExecDialog::new("qa".into(), window, cx));
        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);

        let shell = cx
            .debug_bounds("DIALOG-SHELL")
            .expect("the dialog shell is painted");
        let header = cx
            .debug_bounds("DIALOG-HEADER")
            .expect("the header is painted");
        let close = cx
            .debug_bounds("DIALOG-CLOSE")
            .expect("the way out is painted");
        let footer = cx
            .debug_bounds("DIALOG-FOOTER")
            .expect("the footer is painted");
        let run = cx
            .debug_bounds("BUTTON-Run")
            .expect("the confirming action is painted");

        assert!(
            close.right() > header.left() + header.size.width * 0.85
                && close.right() <= header.right() + px(0.5),
            "the way out ends at {:?} in a header spanning {:?}..{:?}, so it is not in the corner",
            close.right(),
            header.left(),
            header.right()
        );
        // Inside the shell's border, not flush with its outer edge: the shell
        // draws a 1px border, so its first row starts a pixel in. Measured, not
        // assumed -- the first form of this assertion asked for equality and
        // failed on exactly that pixel.
        assert!(
            header.top() <= shell.top() + BORDER_AND_A_LITTLE,
            "the header starts at {:?} in a shell starting at {:?}, so it is not the top row",
            header.top(),
            shell.top()
        );
        assert!(
            run.right() > footer.left() + footer.size.width * 0.85
                && run.right() <= footer.right() + px(0.5),
            "the confirming action ends at {:?} in a bar spanning {:?}..{:?}, so it is not in \
             the corner",
            run.right(),
            footer.left(),
            footer.right()
        );
        assert!(
            footer.top() > header.bottom()
                && footer.bottom() <= shell.bottom() + px(0.5)
                && run.size.height > px(8.),
            "the bar spans {:?}..{:?} under a header ending at {:?}, in a shell ending at {:?} \
             -- the actions have been squeezed or pushed past the edge",
            footer.top(),
            footer.bottom(),
            header.bottom(),
            shell.bottom()
        );
    }

    #[gpui::test]
    async fn the_script_field_follows_the_window_and_leaves_thin_margins(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let window = cx.add_window(|window, cx| ExecDialog::new("qa".into(), window, cx));
        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);

        let measure = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            let shell = cx
                .debug_bounds("DIALOG-SHELL")
                .expect("the dialog shell is painted");
            let field = cx
                .debug_bounds("DIALOG-FIELD-Script")
                .expect("the script field is painted");
            (shell, field)
        };

        cx.simulate_resize(gpui::size(px(1400.), px(1000.)));
        let (tall_shell, tall_field) = measure(cx);
        cx.simulate_resize(gpui::size(px(1000.), px(600.)));
        let (short_shell, short_field) = measure(cx);

        assert!(
            tall_field.size.height > short_field.size.height + px(300.),
            "the script field is {:?} tall in a 1000px window and {:?} in a 600px one, so it \
             does not follow the window",
            tall_field.size.height,
            short_field.size.height
        );
        assert!(
            tall_field.size.width > short_field.size.width + px(300.),
            "the script field is {:?} wide in a 1400px window and {:?} in a 1000px one",
            tall_field.size.width,
            short_field.size.width
        );
        let side_margin = tall_field.left() - tall_shell.left();
        assert!(
            side_margin <= px(16.) && tall_shell.right() - tall_field.right() <= px(16.),
            "the field is {side_margin:?} from the left edge of the dialog, a wide frame"
        );
        assert!(
            short_field.size.height > px(220.) && short_field.bottom() < short_shell.bottom(),
            "the field is {:?} tall in a short window and must stay inside {:?}",
            short_field.size.height,
            short_shell.bottom()
        );
    }

    fn a_store_with_a_server_that_hangs(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<DatabaseStore>,
        ConnectionId,
        std::sync::Arc<crate::query_runs::test_support::HangingProvider>,
    ) {
        let provider = crate::query_runs::test_support::HangingProvider::new(true, false);
        let store = cx.new(DatabaseStore::new);
        let config = db_client::ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });
        (store, id, provider)
    }

    /// Cancelling a job used to leave its running statement to finish on the
    /// server; it now stops it, and the rest of the script is not run.
    #[gpui::test]
    async fn cancelling_a_job_stops_its_running_statement_on_the_server(
        cx: &mut gpui::TestAppContext,
    ) {
        let (store, id, provider) = a_store_with_a_server_that_hangs(cx);
        let job = store
            .update(cx, |store, cx| {
                store.start_exec_job(
                    id,
                    "shop".into(),
                    "script".into(),
                    "SELECT 1; SELECT 2;".into(),
                    cx,
                )
            })
            .expect("a job started");
        cx.run_until_parked();
        assert_eq!(
            *provider
                .statements
                .lock()
                .expect("the lock is not poisoned"),
            ["SELECT 1"]
        );

        store.update(cx, |store, cx| store.cancel_exec_job(job, cx));
        for _ in 0..5 {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(150));
        }
        cx.run_until_parked();

        assert_eq!(
            *provider
                .interrupts
                .lock()
                .expect("the lock is not poisoned"),
            [db_client::interrupt::Interrupt::Statement]
        );
        assert_eq!(
            *provider
                .statements
                .lock()
                .expect("the lock is not poisoned"),
            ["SELECT 1"],
            "the second statement never ran"
        );
        let (cancelled, failed, done) = store.read_with(cx, |store, _| {
            let job = store
                .exec_jobs
                .iter()
                .find(|j| j.id == job)
                .expect("the job");
            (job.cancelled, job.failed, job.done)
        });
        assert!(cancelled && done, "the job ended");
        assert_eq!(failed, 0, "stopping is not a failure of the statement");
    }

    /// A stop asked for from the status bar or the keyboard ends the job too.
    #[gpui::test]
    async fn a_stop_from_elsewhere_ends_a_job_without_counting_a_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        let (store, id, provider) = a_store_with_a_server_that_hangs(cx);
        let job = store
            .update(cx, |store, cx| {
                store.start_exec_job(
                    id,
                    "shop".into(),
                    "script".into(),
                    "SELECT 1; SELECT 2;".into(),
                    cx,
                )
            })
            .expect("a job started");
        cx.run_until_parked();

        drop(store.update(cx, |store, cx| store.stop_queries(id, cx)));
        for _ in 0..5 {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(150));
        }
        cx.run_until_parked();

        assert_eq!(
            *provider
                .statements
                .lock()
                .expect("the lock is not poisoned"),
            ["SELECT 1"]
        );
        let (cancelled, failed) = store.read_with(cx, |store, _| {
            let job = store
                .exec_jobs
                .iter()
                .find(|j| j.id == job)
                .expect("the job");
            (job.cancelled, job.failed)
        });
        assert!(cancelled);
        assert_eq!(failed, 0);
    }
}
