use std::sync::Arc;

use gpui::{App, Entity, SharedString, Task, WeakEntity, Window};
use project::Project;
use search_everywhere::{EntryAction, SearchEntry, SearchSource, register_search_source};
use util::ResultExt as _;
use workspace::Workspace;

use crate::configurations_store::{ConfigurationsStore, store_for};
use crate::configurations_toolbar::{Pointing, RowKind, choose_on_the_plaque, listed_in};

pub(crate) fn init(cx: &mut App) {
    register_search_source(Arc::new(ListOfThePlaque), cx);
}

/// What the list in the title bar offers to run.
struct ListOfThePlaque;

impl SearchSource for ListOfThePlaque {
    fn entries(&self, project: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>> {
        let store = store_for(project, cx).read(cx);
        let entries = listed_in(store)
            .into_iter()
            .map(|(name, pointing)| entry_of(name, pointing, store));
        Task::ready(entries.collect())
    }
}

fn entry_of(name: SharedString, pointing: Pointing, store: &ConfigurationsStore) -> SearchEntry {
    let row = RowKind::of(&pointing);
    let kind = match row {
        RowKind::Debugged => "Debug configuration",
        RowKind::Kept | RowKind::Temporary => "Run configuration",
    };
    let (task, from) = match &pointing {
        Pointing::Kept { kind, at } => {
            let configuration = store.get(*kind, *at);
            let task = configuration.and_then(|configuration| configuration.task.as_ref());
            (task, format!(".zed/{}", kind.file_name()))
        }
        Pointing::Remembered { label } => {
            let mut remembered = store.temporary().iter();
            let task = remembered.find(|task| task.label == *label);
            (task, "run on the spot".to_string())
        }
    };
    let command = task.map(|task| format!("{} {}", task.command, task.args.join(" ")));
    let choosing = |run: bool| {
        let (name, pointing) = (name.clone(), pointing.clone());
        move |workspace: &WeakEntity<Workspace>, window: &mut Window, cx: &mut App| {
            choose(workspace, &name, &pointing, run, window, cx)
        }
    };
    let icon = row.icon();
    let mut entry = SearchEntry::new(kind, name.clone(), from, icon, choosing(false))
        .also_named(command.unwrap_or_default().trim().to_string());
    entry.on_enter.words = "to choose for Run".into();
    entry.on_secondary_enter = Some(EntryAction {
        words: "to run now".into(),
        act: Arc::new(choosing(true)),
    });
    entry
}

fn choose(
    workspace: &WeakEntity<Workspace>,
    name: &SharedString,
    pointing: &Pointing,
    run: bool,
    window: &mut Window,
    cx: &mut App,
) {
    workspace
        .update(cx, |workspace, cx| {
            // A place in a file names whatever is there now, and the file may have been edited
            // since the list was made.
            let listed = listed_in(store_for(workspace.project(), cx).read(cx));
            let of_this_name = || listed.iter().filter(|(known, _)| known == name);
            let chosen = of_this_name()
                .find(|(_, known)| known == pointing)
                .or_else(|| of_this_name().next())
                .map(|(_, known)| known.clone());
            let is_chosen = chosen
                .is_some_and(|pointing| choose_on_the_plaque(workspace, pointing, run, window, cx));
            if !is_chosen {
                window.dispatch_action(Box::new(crate::OpenRunConfigurations), cx);
            }
        })
        .log_err();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};
    use project::FakeFs;
    use serde_json::json;
    use util::path;
    use workspace::MultiWorkspace;

    use crate::configurations_toolbar::ConfigurationsToolbar;

    async fn a_window_with_the_plaque(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<ConfigurationsToolbar>,
        VisualTestContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            search_everywhere::init(cx);
            crate::init(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("ctrl-enter", menu::SecondaryConfirm, None),
            ]);
        });
        let fs = FakeFs::new(cx.executor());
        let tasks = r#"[
            { "label": "api server", "command": "go", "args": ["run", "./cmd/api"] },
            { "label": "unit tests", "command": "go test ./..." },
            { "label": "broken", "command": "$ZED_CUSTOM_UNKNOWN_VARIABLE" }
        ]"#;
        fs.insert_tree(
            path!("/project"),
            json!({ ".zed": { "tasks.json": tasks } }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let plaque = workspace.update_in(&mut cx, |workspace, _, cx| {
            cx.new(|cx| ConfigurationsToolbar::new(workspace, cx))
        });
        cx.run_until_parked();
        (workspace, plaque, cx)
    }

    fn search(query: &str, key: &str, cx: &mut VisualTestContext) {
        cx.dispatch_action(search_everywhere::Toggle);
        cx.simulate_input(query);
        cx.run_until_parked();
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn enter_points_the_plaque_at_a_configuration_and_the_other_key_runs_it(
        cx: &mut TestAppContext,
    ) {
        let (workspace, plaque, mut cx) = a_window_with_the_plaque(cx).await;
        let shown = |cx: &VisualTestContext| {
            plaque.read_with(cx, |plaque, cx| {
                let (name, _) = plaque.what_it_points_at(cx).expect("something to run");
                name.to_string()
            })
        };
        let messages = |cx: &VisualTestContext| {
            workspace.read_with(cx, |workspace, _| workspace.notification_ids().len())
        };
        assert_eq!(shown(&cx), "api server");
        search("unit te", "enter", &mut cx);
        assert_eq!(shown(&cx), "unit tests");
        search("cmd/api", "enter", &mut cx);
        assert_eq!(shown(&cx), "api server", "it is found by its command too");

        search("broken", "enter", &mut cx);
        assert_eq!((shown(&cx).as_str(), messages(&cx)), ("broken", 0));
        search("broken", "ctrl-enter", &mut cx);
        assert_eq!(
            messages(&cx),
            1,
            "it was started: its command cannot be resolved, and that is said"
        );
    }

    #[gpui::test]
    async fn the_entries_say_what_they_are_and_where_they_are_from(cx: &mut TestAppContext) {
        let (workspace, _plaque, mut cx) = a_window_with_the_plaque(cx).await;
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
        let entries = cx
            .update(|_, cx| ListOfThePlaque.entries(&project, cx))
            .await;
        let first = entries.first().expect("the configurations are listed");
        assert_eq!(first.name.as_ref(), "api server");
        assert_eq!(first.kind.as_ref(), "Run configuration");
        assert_eq!(first.from.as_ref(), ".zed/tasks.json");
        assert_eq!(first.other_name.as_deref(), Some("go run ./cmd/api"));
        assert_eq!(entries.len(), 3);
    }
}
