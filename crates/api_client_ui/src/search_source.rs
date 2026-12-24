use std::sync::Arc;

use api_client::Request;
use gpui::{App, Entity, Task};
use project::Project;
use search_everywhere::{SearchEntry, SearchSource, register_search_source};
use ui::IconName;

use crate::panel::open_request;
use crate::store::ApiClientStore;

pub(crate) fn init(cx: &mut App) {
    register_search_source(Arc::new(SavedRequests), cx);
}

struct SavedRequests;

impl SearchSource for SavedRequests {
    fn entries(&self, _: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>> {
        let Some(store) = ApiClientStore::global(cx) else {
            return Task::ready(Vec::new());
        };
        let store = store.read(cx);
        let entries = store
            .requests
            .iter()
            .map(|request| entry_of(request, store));
        Task::ready(entries.collect())
    }
}

fn entry_of(request: &Request, store: &ApiClientStore) -> SearchEntry {
    let path = store.path_of(request);
    let folder = path
        .strip_suffix(request.name.as_str())
        .unwrap_or(&path)
        .trim_end_matches('/');
    let id = request.id;
    SearchEntry::new(
        format!("{} request", request.method.as_str()),
        request.name.clone(),
        folder.to_string(),
        IconName::Send,
        move |workspace, window, cx| {
            if let Some(store) = ApiClientStore::global(cx) {
                open_request(workspace, &store, id, window, cx);
            }
        },
    )
    .also_named(request.url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use api_client::HttpMethod;
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};
    use project::FakeFs;
    use workspace::{MultiWorkspace, Workspace};

    use crate::request_view::RequestView;
    use crate::store::GlobalApiClientStore;

    async fn a_window_with_saved_requests(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, VisualTestContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            search_everywhere::init(cx);
            crate::init(cx);
            cx.bind_keys([gpui::KeyBinding::new("enter", menu::Confirm, None)]);
            let store = cx.new(ApiClientStore::new);
            cx.set_global(GlobalApiClientStore(store.clone()));
            store.update(cx, |store, cx| {
                let shop = store.create_collection("Shop".into(), cx);
                let customers = store.create_folder(shop, "Customers".into(), None, cx);
                store.create_request(shop, "Health".into(), None, cx);
                let id = store.create_request(shop, "Add a customer".into(), customers, cx);
                if let Some(request) = store.requests.iter_mut().find(|one| one.id == id) {
                    request.method = HttpMethod::Post;
                    request.url = "https://shop.example/v1/people".into();
                }
            });
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let cx = VisualTestContext::from_window(window.into(), cx);
        (workspace, cx)
    }

    #[gpui::test]
    async fn a_saved_request_is_found_by_its_name_or_its_address_and_opens(
        cx: &mut TestAppContext,
    ) {
        let (workspace, mut cx) = a_window_with_saved_requests(cx).await;
        for query in ["add a cust", "v1/people"] {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.close_all_items_and_panes(&Default::default(), window, cx);
            });
            cx.run_until_parked();
            cx.dispatch_action(search_everywhere::Toggle);
            cx.simulate_input(query);
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            let title = workspace.read_with(&cx, |workspace, cx| {
                let view = workspace.active_item_as::<RequestView>(cx);
                let view = view.expect("the request is open");
                workspace::Item::tab_content_text(view.read(cx), 0, cx).to_string()
            });
            assert!(title.contains("Add a customer"), "{title} for {query}");
        }
    }

    #[gpui::test]
    async fn the_entries_say_what_they_are_and_where_they_are_from(cx: &mut TestAppContext) {
        let (workspace, mut cx) = a_window_with_saved_requests(cx).await;
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
        let entries = cx.update(|_, cx| SavedRequests.entries(&project, cx)).await;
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
                ("GET request", "Health", "Shop"),
                ("POST request", "Add a customer", "Shop/Customers"),
            ]
        );
    }
}
