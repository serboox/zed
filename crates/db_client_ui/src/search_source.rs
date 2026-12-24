use std::sync::Arc;

use gpui::{App, AppContext as _, Entity, Task};
use project::Project;
use search_everywhere::{SearchEntry, SearchSource, register_search_source};
use ui::IconName;

use crate::panel::open_table_data;
use crate::store::{DatabaseStore, KnownTable};

pub(crate) fn init(cx: &mut App) {
    register_search_source(Arc::new(TablesOfTheExplorer), cx);
}

/// The tables and views the Database Explorer has read before.
struct TablesOfTheExplorer;

impl SearchSource for TablesOfTheExplorer {
    fn entries(&self, _: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>> {
        let Some(store) = DatabaseStore::global(cx) else {
            return Task::ready(Vec::new());
        };
        let connections = store.read(cx).known_tables();
        cx.background_spawn(async move {
            connections
                .iter()
                .flat_map(|known| {
                    let tables = known.tables().into_iter();
                    tables.map(|table| entry_of(table, &known.connection))
                })
                .collect()
        })
    }
}

fn entry_of(table: KnownTable, connection: &str) -> SearchEntry {
    let (kind, icon) = match table.is_view {
        true => ("View", IconName::Eye),
        false => ("Table", IconName::Table),
    };
    let from = match table.database.is_empty() {
        true => connection.to_string(),
        false => format!("{}  ·  {connection}", table.database),
    };
    let name = table.name.clone();
    let full_name = format!("{}.{name}", table.database);
    SearchEntry::new(kind, name, from, icon, move |workspace, window, cx| {
        if let Some(store) = DatabaseStore::global(cx) {
            open_table_data(workspace.clone(), &store, table.clone(), window, cx);
        }
    })
    .also_named(full_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use db_client::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};
    use db_client::{ConnectionConfig, DbProvider};
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use settings::SettingsStore;
    use workspace::{Item as _, MultiWorkspace, Workspace};

    use crate::result_view::ResultView;
    use crate::store::GlobalDatabaseStore;

    /// A shop with one table and one view, which counts how often it is asked anything.
    struct Shop {
        asked: Arc<AtomicUsize>,
    }

    impl Shop {
        fn answer<T>(&self, answer: T) -> anyhow::Result<T> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(answer)
        }
    }

    #[async_trait::async_trait]
    impl DbProvider for Shop {
        async fn ping(&self) -> anyhow::Result<()> {
            self.answer(())
        }

        async fn list_databases(&self) -> anyhow::Result<Vec<DatabaseInfo>> {
            self.answer(vec![DatabaseInfo {
                name: "shop".into(),
            }])
        }

        async fn list_tables(&self, _: &str) -> anyhow::Result<Vec<TableInfo>> {
            self.answer(vec![TableInfo {
                name: "customers".into(),
                kind: TableKind::Table,
            }])
        }

        async fn list_views(&self, _: &str) -> anyhow::Result<Vec<String>> {
            self.answer(vec!["best_customers".into()])
        }

        async fn describe_table(&self, _: &str, _: &str) -> anyhow::Result<Vec<ColumnInfo>> {
            self.answer(Vec::new())
        }

        async fn execute_query(&self, _: &str, _: &str) -> anyhow::Result<QueryResult> {
            self.answer(QueryResult {
                columns: vec!["id".into()],
                rows: vec![vec![Some("1".into())]],
                rows_affected: 1,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }

        async fn get_table_ddl(&self, _: &str, _: &str) -> anyhow::Result<String> {
            self.answer(String::new())
        }

        async fn get_database_ddl(&self, _: &str) -> anyhow::Result<String> {
            self.answer(String::new())
        }
    }

    async fn a_window_over_the_shop(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Arc<AtomicUsize>, VisualTestContext) {
        let asked = Arc::new(AtomicUsize::new(0));
        let store = cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            search_everywhere::init(cx);
            crate::init(cx);
            cx.bind_keys([gpui::KeyBinding::new("enter", menu::Confirm, None)]);
            let store = cx.new(DatabaseStore::new);
            cx.set_global(GlobalDatabaseStore(store.clone()));
            store
        });
        store.update(cx, |store, cx| {
            let folder = store.add_folder("Production".into(), None, cx);
            let config = ConnectionConfig {
                label: "orders".into(),
                folder_id: folder,
                auto_connect: false,
                ..Default::default()
            };
            let id = config.id;
            let provider = Shop {
                asked: asked.clone(),
            };
            store.add_connected_for_test(config, Arc::new(provider), cx);
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let cx = VisualTestContext::from_window(window.into(), cx);
        (workspace, asked, cx)
    }

    fn shown_table(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Option<String> {
        workspace.read_with(cx, |workspace, cx| {
            let view = workspace.active_item_as::<ResultView>(cx)?;
            Some(view.read(cx).tab_content_text(0, cx).to_string())
        })
    }

    #[gpui::test]
    async fn a_table_is_found_without_asking_the_server_and_opens(cx: &mut TestAppContext) {
        let (workspace, asked, mut cx) = a_window_over_the_shop(cx).await;
        let asked_before = asked.load(Ordering::SeqCst);
        cx.dispatch_action(search_everywhere::Toggle);
        cx.simulate_input("customers");
        cx.run_until_parked();
        assert_eq!(
            asked.load(Ordering::SeqCst),
            asked_before,
            "typing asks nothing"
        );
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(shown_table(&workspace, &cx).as_deref(), Some("customers"));
        assert!(asked.load(Ordering::SeqCst) > asked_before);

        cx.dispatch_action(search_everywhere::Toggle);
        cx.simulate_input("view production best");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            shown_table(&workspace, &cx).as_deref(),
            Some("best_customers"),
            "a view is found by the folder of its connection as well"
        );
    }

    #[gpui::test]
    async fn the_entries_say_what_they_are_and_where_they_are_from(cx: &mut TestAppContext) {
        let (workspace, _, mut cx) = a_window_over_the_shop(cx).await;
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
        let entries = cx
            .update(|_, cx| TablesOfTheExplorer.entries(&project, cx))
            .await;
        let said: Vec<_> = entries
            .iter()
            .map(|entry| {
                (
                    entry.kind.as_ref(),
                    entry.name.as_ref(),
                    entry.from.as_ref(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("Table", "customers", "shop  ·  Production/orders"),
                ("View", "best_customers", "shop  ·  Production/orders"),
            ]
        );
    }
}
