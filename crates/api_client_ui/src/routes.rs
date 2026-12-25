use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use api_client::{HttpMethod, QueryParam, RequestId, path_places};
use editor::Editor;
use gpui::{Action, App, AppContext as _, Context, Entity, Task, TaskExt as _, Window};
use language::{Bias, Buffer, LanguageServerId, Point, PointUtf16};
use project::{
    CodeAction, InProcessCodeActionContext, InProcessCodeActions, LspAction, Project,
    register_in_process_code_actions,
};
use schemars::JsonSchema;
use search_everywhere::{EntryAction, SearchEntry, SearchSource, register_search_source};
use semantic_index::languages;
use semantic_index::routes::{Address, Route, last_part, may_have_routes, routes_in_text};
use serde::Deserialize;
use symbol_index::routes_of_the_project::{Place, RouteOfAFile, RoutesOfTheProject};
use ui::IconName;
use util::ResultExt as _;
use workspace::notifications::NotificationId;
use workspace::{OpenOptions, Toast, Workspace};

use crate::panel::open_request;
use crate::request_view::RequestView;
use crate::store::ApiClientStore;

/// The id the actions are filed under. There is no server behind it.
const SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1026);

/// Stands for the program in the address of a new request until an environment says where it
/// runs.
const UNKNOWN_SERVER: &str = "{{base_url}}";

gpui::actions!(
    api_client,
    [
        /// Goes to the function of the project that answers the open request.
        GoToHandler
    ]
);

/// Opens the request that asks for a route of the project, and writes one if there is none: for
/// the route under the cursor, unless another is named.
#[derive(Clone, PartialEq, Default, Deserialize, JsonSchema, Action)]
#[action(namespace = api_client)]
#[serde(deny_unknown_fields)]
pub struct OpenRoute {
    /// `GET /users/{id}`
    #[serde(default)]
    pub route: Option<String>,
}

pub(crate) fn init(cx: &mut App) {
    register_search_source(Arc::new(RoutesOfTheCode), cx);
    register_in_process_code_actions(Arc::new(OffersToSend), cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(open_route);
        workspace.register_action(|workspace, _: &GoToHandler, window, cx| {
            if let Some(view) = workspace.active_item_as::<RequestView>(cx) {
                let (method, url) = view.read(cx).asks_for(cx);
                go_to_handler(workspace, &method, &url, window, cx);
            }
        });
    })
    .detach();
}

/// Nothing for a project whose names are not read, as one on another machine.
fn routes_of(project: &Entity<Project>, cx: &App) -> Option<RoutesOfTheProject> {
    symbol_index::of_project(project, cx)?.read(cx).routes()
}

fn say(workspace: &mut Workspace, message: impl Into<String>, cx: &mut Context<Workspace>) {
    let id = NotificationId::unique::<GoToHandler>();
    workspace.show_toast(Toast::new(id, message.into()).autohide(), cx);
}

struct RoutesOfTheCode;

impl SearchSource for RoutesOfTheCode {
    fn entries(&self, project: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>> {
        let Some(routes) = routes_of(project, cx) else {
            return Task::ready(Vec::new());
        };
        cx.background_spawn(async move {
            let all = routes.all().log_err().unwrap_or_default().into_iter();
            all.map(|one| entry_of(one, &routes)).collect()
        })
    }
}

fn entry_of(one: RouteOfAFile, routes: &RoutesOfTheProject) -> SearchEntry {
    let route = one.route.clone();
    let kind = match route.method.as_str() {
        "" => "route".to_string(),
        method => format!("{method} route"),
    };
    let from = format!("{}:{}", one.file, route.row + 1);
    let handler = last_part(&route.handler).to_string();
    let line = routes.told_at(&one);
    let distance_to = {
        let route = route.clone();
        move |typed: &str| {
            let distance = Address::of(typed)?.distance_to(&route)?;
            Some(distance.as_number())
        }
    };
    let routes = routes.clone();
    let path = route.path.clone();
    let mut entry = SearchEntry::new(
        kind,
        path,
        from,
        IconName::Link,
        move |workspace, window, cx| {
            let (routes, one) = (routes.clone(), one.clone());
            let looking = cx.background_spawn(async move { routes.place_of(&one) });
            let workspace = workspace.clone();
            window
                .spawn(cx, async move |cx| {
                    let place = looking.await?;
                    workspace.update_in(cx, |workspace, window, cx| {
                        open_at(workspace, place, window, cx)
                    })
                })
                .detach_and_log_err(cx);
        },
    )
    .also_named(handler);
    entry.on_enter.words = "to go to its handler".into();
    entry.on_secondary_enter = Some(EntryAction {
        words: "to send".into(),
        act: Arc::new(move |workspace, window, cx| {
            let opened = workspace.update(cx, |workspace, cx| {
                open_request_for(workspace, &route, window, cx)
            });
            opened.log_err();
        }),
    });
    entry.line = Some((line.path, line.row));
    entry.distance_to = Some(Arc::new(distance_to));
    entry
}

fn open_at(
    workspace: &mut Workspace,
    place: Place,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let options = OpenOptions {
        focus: Some(true),
        ..OpenOptions::default()
    };
    let opening = workspace.open_abs_path(place.path, options, window, cx);
    cx.spawn_in(window, async move |_, cx| {
        let item = opening.await?;
        if let Some(editor) = item.downcast::<Editor>() {
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let start = snapshot.clip_point(Point::new(place.row, 0), Bias::Left);
                editor.go_to_singleton_buffer_point(start, window, cx);
            })?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// Goes to what answers a request, or lists what may where several routes fit it as well.
pub(crate) fn go_to_handler(
    workspace: &mut Workspace,
    method: &str,
    url: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(routes) = routes_of(workspace.project(), cx) else {
        return say(
            workspace,
            "The code of this project is not read, so its routes are not known",
            cx,
        );
    };
    let Some(address) = address_of(url).map(|address| address.with_method(method)) else {
        return say(workspace, "This request has no path to look for", cx);
    };
    let asked = format!("{method} {}", address.path());
    let looking = cx.background_spawn(async move { routes.answering(&address) });
    cx.spawn_in(window, async move |workspace, cx| {
        let places = looking.await?;
        workspace.update_in(cx, |workspace, window, cx| match places.as_slice() {
            [] => say(
                workspace,
                format!("No route of this project answers {asked}"),
                cx,
            ),
            [place] => open_at(workspace, place.clone(), window, cx),
            _ => search_everywhere::search_for(workspace, &asked, window, cx),
        })
    })
    .detach_and_log_err(cx);
}

/// The address in the field of a request, where the name of a server may stand alone.
fn address_of(url: &str) -> Option<Address> {
    Address::of(url).or_else(|| Address::of(url.get(url.find('/')?..)?))
}

fn open_route(
    workspace: &mut Workspace,
    action: &OpenRoute,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(route) = &action.route {
        let (method, path) = route.split_once(' ').unwrap_or(("", route));
        let route = Route {
            method: method.to_string(),
            path: path.to_string(),
            handler: String::new(),
            row: 0,
        };
        return open_request_for(workspace, &route, window, cx);
    }
    let editor = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx));
    let under_the_cursor = editor.and_then(|editor| {
        editor.update(cx, |editor, cx| {
            let head = editor.selections.newest_anchor().head();
            let (buffer, at) = editor
                .buffer()
                .read(cx)
                .text_anchor_for_position(head, cx)?;
            let row = language::ToPoint::to_point(&at, &buffer.read(cx).snapshot()).row;
            Some((buffer, row))
        })
    });
    let Some((buffer, row)) = under_the_cursor else {
        return;
    };
    let looking = routes_on(&buffer, row, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let routes = looking.await;
        workspace.update_in(cx, |workspace, window, cx| match routes.first() {
            Some(route) => open_request_for(workspace, route, window, cx),
            None => say(workspace, "There is no route on this line", cx),
        })
    })
    .detach_and_log_err(cx);
}

/// The routes that a line of a buffer tells of, as it is now.
fn routes_on(buffer: &Entity<Buffer>, row: u32, cx: &App) -> Task<Vec<Route>> {
    let buffer = buffer.read(cx);
    let file = buffer.file().map(|file| file.file_name(cx).to_string());
    let language = file.and_then(|file| languages::claiming(&file));
    let Some(language) = language else {
        return Task::ready(Vec::new());
    };
    let text = buffer.as_rope().clone();
    cx.background_spawn(async move {
        let text = text.to_string();
        if !may_have_routes(language, text.as_bytes()) {
            return Vec::new();
        }
        let mut routes = routes_in_text(language, &text);
        routes.retain(|route| route.row == row);
        routes
    })
}

/// Opens the request that asks for a route, or writes one.
fn open_request_for(
    workspace: &mut Workspace,
    route: &Route,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(store) = ApiClientStore::global(cx) else {
        return;
    };
    let project = workspace.project().read(cx);
    let name = project.visible_worktrees(cx).next().map(|worktree| {
        let name = worktree.read(cx).root_name_str();
        name.to_string()
    });
    let name = name.unwrap_or_else(|| "Routes".to_string());
    let known = known_request_for(store.read(cx), &name, route);
    let id = known
        .unwrap_or_else(|| store.update(cx, |store, cx| write_a_request(store, name, route, cx)));
    let workspace = workspace.weak_handle();
    // The workspace that it opens in is being updated.
    window.defer(cx, move |window, cx| {
        open_request(&workspace, &store, id, window, cx)
    });
}

/// The saved request that is nearest to a route. One in the collection of the project comes
/// before those that may ask another program.
fn known_request_for(store: &ApiClientStore, project: &str, route: &Route) -> Option<RequestId> {
    let near = store.requests.iter().filter_map(|request| {
        let address = address_of(&request.url)?.with_method(request.method.as_str());
        let distance = address.distance_to(route)?;
        if !address.is_an_example_of(route) {
            return None;
        }
        let collection = store
            .collections
            .iter()
            .find(|collection| collection.id == request.collection_id);
        let is_of_another = collection.is_none_or(|collection| collection.name != project);
        Some(((is_of_another, distance), request.id))
    });
    near.min_by_key(|(nearness, _)| *nearness).map(|(_, id)| id)
}

fn write_a_request(
    store: &mut ApiClientStore,
    project: String,
    route: &Route,
    cx: &mut Context<ApiClientStore>,
) -> RequestId {
    let known = store
        .collections
        .iter()
        .find(|collection| collection.name == project)
        .map(|collection| collection.id);
    let collection = known.unwrap_or_else(|| store.create_collection(project, cx));
    // The other requests to this program say where it runs.
    let mut servers: HashMap<&str, usize> = HashMap::new();
    for request in &store.requests {
        if request.collection_id == collection
            && let Some(server) = server_in(&request.url)
        {
            *servers.entry(server).or_default() += 1;
        }
    }
    let server = servers
        .into_iter()
        .max_by_key(|(server, times)| (*times, *server));
    let server = server.map_or(UNKNOWN_SERVER, |(server, _)| server);
    let url = format!("{server}{}", path_with_places(&route.path));
    let method = match route.method.as_str() {
        "" => HttpMethod::Get,
        method => method_called(method),
    };
    let name = format!("{} {}", method.as_str(), route.path);
    let id = store.create_request(collection, name, None, cx);
    store.update_request(id, cx, |request| {
        request.method = method;
        request.params = path_places(&url)
            .into_iter()
            .map(|place| QueryParam {
                key: place,
                value: String::new(),
                enabled: true,
                description: None,
            })
            .collect();
        request.url = url;
    });
    id
}

fn method_called(name: &str) -> HttpMethod {
    let known = [
        HttpMethod::Get,
        HttpMethod::Post,
        HttpMethod::Put,
        HttpMethod::Patch,
        HttpMethod::Delete,
        HttpMethod::Head,
        HttpMethod::Options,
    ];
    let method = known.into_iter().find(|method| method.as_str() == name);
    method.unwrap_or_else(|| HttpMethod::Custom(name.to_string()))
}

/// `https://shop.example` of `https://shop.example/users`, and `{{server}}` of
/// `{{server}}/users`.
fn server_in(url: &str) -> Option<&str> {
    let begins_at = match url.find("://") {
        Some(at) => at + "://".len(),
        None => 0,
    };
    let host = url.get(begins_at..)?;
    let host = host.get(..host.find(['/', '?']).unwrap_or(host.len()))?;
    let server = url.get(..begins_at + host.len())?;
    (!host.is_empty()).then_some(server)
}

/// `/users/:id` of `/users/{id}`, which is how a request names the places in its path. In a
/// part with more than the place it is a variable: `/files/{{name}}.json`.
fn path_with_places(path: &str) -> String {
    let parts = path.split('/').map(|part| {
        if part.starts_with(':') {
            return part.to_string();
        }
        if part.starts_with('*') {
            let name = part.trim_start_matches('*');
            let name = if name.is_empty() { "rest" } else { name };
            return format!(":{name}");
        }
        let (Some(from), Some(to)) = (part.find(['{', '<']), part.rfind(['}', '>'])) else {
            return part.to_string();
        };
        let Some(inside) = part.get(from + 1..to) else {
            return part.to_string();
        };
        let name = inside.rsplit(':').next().unwrap_or(inside);
        let name = name.trim_matches(['.', '*', '=', ' ']);
        match (part.get(..from), part.get(to + 1..)) {
            (Some(""), Some("")) => format!(":{name}"),
            (before, after) => format!(
                "{}{{{{{name}}}}}{}",
                before.unwrap_or_default(),
                after.unwrap_or_default()
            ),
        }
    });
    parts.collect::<Vec<_>>().join("/")
}

/// Offers to open the request for a route where the route is written.
struct OffersToSend;

impl InProcessCodeActions for OffersToSend {
    fn server_id(&self) -> LanguageServerId {
        SERVER_ID
    }

    fn code_actions(
        &self,
        _: &InProcessCodeActionContext,
        buffer: &Entity<Buffer>,
        range: Range<PointUtf16>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        let row = range.start.row;
        let at = buffer.read(cx).anchor_before(PointUtf16::new(row, 0));
        let looking = routes_on(buffer, row, cx);
        cx.background_spawn(async move {
            let routes = looking.await.into_iter();
            let offered = routes.map(|route| {
                let method = match route.method.as_str() {
                    "" => "GET",
                    method => method,
                };
                let route = format!("{method} {}", route.path);
                let title = format!("Open {route} in the API Client");
                CodeAction {
                    server_id: SERVER_ID,
                    range: at..at,
                    lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                        kind: Some(lsp::CodeActionKind::EMPTY),
                        command: Some(lsp::Command {
                            title: title.clone(),
                            command: OpenRoute::name_for_type().to_string(),
                            arguments: Some(vec![serde_json::json!({ "route": route })]),
                        }),
                        title,
                        ..Default::default()
                    })),
                    resolved: true,
                }
            });
            offered.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::FakeFs;
    use workspace::MultiWorkspace;

    use crate::store::GlobalApiClientStore;

    const ROUTES: &str = r#"package shop

import "github.com/labstack/echo/v4"

func Register(router *echo.Echo, items *Items) {
	api := router.Group("/api")
	api.GET("/items/:id", items.Get)
	api.POST("/items", items.Add)
	api.GET("/live", func(c echo.Context) error { return nil })
}
"#;

    const ITEMS: &str = r#"package shop

type Items struct{}

func (i *Items) Get(c echo.Context) error {
	return nil
}

func (i *Items) Add(c echo.Context) error {
	return nil
}
"#;

    struct Shop {
        workspace: Entity<Workspace>,
        store: Entity<ApiClientStore>,
        _on_disk: tempfile::TempDir,
        _index: tempfile::TempDir,
    }

    /// The index reads the disk itself, and the editor a file system in memory, so the project
    /// is there twice at one path.
    async fn a_shop(cx: &mut TestAppContext) -> (Shop, VisualTestContext) {
        let store = cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            search_everywhere::init(cx);
            crate::init(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("ctrl-enter", menu::SecondaryConfirm, None),
            ]);
            let store = cx.new(ApiClientStore::new);
            cx.set_global(GlobalApiClientStore(store.clone()));
            store
        });
        let on_disk = tempfile::tempdir().expect("a directory");
        let root = on_disk.path().join("shop");
        std::fs::create_dir(&root).expect("a directory");
        let fs = FakeFs::new(cx.executor());
        for (name, text) in [("routes.go", ROUTES), ("items.go", ITEMS)] {
            std::fs::write(root.join(name), text).expect("a file");
        }
        fs.insert_tree(
            &root,
            serde_json::json!({ "routes.go": ROUTES, "items.go": ITEMS }),
        )
        .await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let index = tempfile::tempdir().expect("a directory");
        cx.update(|cx| {
            symbol_index::ensure_index_at(project.clone(), index.path().join("names"), cx)
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let shop = Shop {
            workspace,
            store,
            _on_disk: on_disk,
            _index: index,
        };
        (shop, cx)
    }

    impl Shop {
        /// The file that is open, and the row of the cursor counted from one.
        fn cursor(&self, cx: &mut VisualTestContext) -> Option<(String, u32)> {
            self.workspace.update(cx, |workspace, cx| {
                let editor = workspace.active_item_as::<Editor>(cx)?;
                editor.update(cx, |editor, cx| {
                    let buffer = editor.buffer().read(cx).as_singleton()?;
                    let name = buffer.read(cx).file()?.file_name(cx).to_string();
                    let snapshot = editor.display_snapshot(cx);
                    let head = editor.selections.newest::<Point>(&snapshot).head();
                    Some((name, head.row + 1))
                })
            })
        }

        /// The method and the address of the open request.
        fn request(&self, cx: &mut VisualTestContext) -> Option<(String, String)> {
            self.workspace.update(cx, |workspace, cx| {
                let view = workspace.active_item_as::<RequestView>(cx)?;
                Some(view.read(cx).asks_for(cx))
            })
        }

        fn search(&self, text: &str, cx: &mut VisualTestContext) {
            self.workspace.update_in(cx, |workspace, window, cx| {
                search_everywhere::search_for(workspace, text, window, cx)
            });
            cx.run_until_parked();
        }

        fn write(&self, method: HttpMethod, url: &str, cx: &mut VisualTestContext) -> RequestId {
            self.store.update(cx, |store, cx| {
                let known = store.collections.first().map(|collection| collection.id);
                let collection =
                    known.unwrap_or_else(|| store.create_collection("shop".to_string(), cx));
                let id = store.create_request(collection, "a request".to_string(), None, cx);
                store.update_request(id, cx, |request| {
                    request.method = method;
                    request.url = url.to_string();
                });
                id
            })
        }

        fn open(&self, id: RequestId, cx: &mut VisualTestContext) {
            let workspace = self.workspace.downgrade();
            cx.update(|window, cx| open_request(&workspace, &self.store, id, window, cx));
            cx.run_until_parked();
        }
    }

    fn at(name: &str, row: u32) -> Option<(String, u32)> {
        Some((name.to_string(), row))
    }

    #[gpui::test]
    async fn an_address_that_is_typed_leads_to_what_answers(cx: &mut TestAppContext) {
        let (shop, mut cx) = a_shop(cx).await;
        let cx = &mut cx;
        shop.search("https://shop.example/api/items/42?page=2", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(shop.cursor(cx), at("items.go", 5));

        // A function without a name is where the address is.
        shop.search("GET /api/live", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(shop.cursor(cx), at("routes.go", 9));

        // The other key writes a request for it.
        shop.search("POST /api/items", cx);
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        let asked = Some(("POST".to_string(), "{{base_url}}/api/items".to_string()));
        assert_eq!(shop.request(cx), asked);
    }

    #[gpui::test]
    async fn a_request_leads_to_the_function_that_answers_it(cx: &mut TestAppContext) {
        let (shop, mut cx) = a_shop(cx).await;
        let cx = &mut cx;
        let id = shop.write(HttpMethod::Get, "{{server}}/api/items/{{id}}", cx);
        shop.open(id, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let button = cx.debug_bounds("request-handler").expect("a button");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(shop.cursor(cx), at("items.go", 5));

        // Nothing answers this one, and the request stays open.
        let id = shop.write(HttpMethod::Delete, "https://shop.example/api/items/7", cx);
        shop.open(id, cx);
        cx.dispatch_action(GoToHandler);
        cx.run_until_parked();
        assert_eq!(shop.cursor(cx), None);
        shop.workspace.read_with(cx, |workspace, _| {
            let id = NotificationId::unique::<GoToHandler>();
            assert!(workspace.notification_ids().contains(&id), "it says so");
        });
    }

    #[gpui::test]
    async fn a_route_leads_to_the_request_for_it(cx: &mut TestAppContext) {
        let (shop, mut cx) = a_shop(cx).await;
        let cx = &mut cx;
        // This one is of another route, though its address would fit.
        shop.write(HttpMethod::Get, "https://shop.example/api/items/best", cx);
        shop.search("/api/live", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let stand_on = |row: u32, cx: &mut VisualTestContext| {
            shop.workspace.update_in(cx, |workspace, window, cx| {
                let editor = workspace.active_item_as::<Editor>(cx).expect("an editor");
                editor.update(cx, |editor, cx| {
                    editor.go_to_singleton_buffer_point(Point::new(row - 1, 0), window, cx)
                });
            });
        };
        stand_on(7, cx);
        cx.dispatch_action(OpenRoute::default());
        cx.run_until_parked();
        let asked = Some((
            "GET".to_string(),
            "https://shop.example/api/items/:id".to_string(),
        ));
        assert_eq!(shop.request(cx), asked);
        let requests = |cx: &VisualTestContext| {
            shop.store.read_with(cx, |store, _| {
                let requests = store.requests.iter();
                let told = requests.map(|request| {
                    let places = request.params.iter().map(|param| param.key.clone());
                    (request.name.clone(), places.collect::<Vec<_>>())
                });
                told.collect::<Vec<_>>()
            })
        };
        let written = vec![
            ("a request".to_string(), Vec::new()),
            ("GET /api/items/:id".to_string(), vec![":id".to_string()]),
        ];
        assert_eq!(requests(cx), written);

        // The same request is opened again, and no other is written.
        shop.search("GET /api/items/{id}", cx);
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        assert_eq!(shop.request(cx), asked);
        assert_eq!(requests(cx), written);
    }

    #[gpui::test]
    async fn a_line_with_a_route_offers_to_open_a_request(cx: &mut TestAppContext) {
        let (shop, mut cx) = a_shop(cx).await;
        let cx = &mut cx;
        shop.search("/api/live", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let buffer = shop.workspace.read_with(cx, |workspace, cx| {
            let editor = workspace.active_item_as::<Editor>(cx).expect("an editor");
            let buffer = editor.read(cx).buffer().read(cx).as_singleton();
            buffer.expect("one file")
        });
        // It is offered for the text as it is now, saved or not.
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// The routes.\n")], None, cx);
        });
        for (row, expected) in [
            (7, vec!["Open GET /api/items/:id in the API Client"]),
            (8, vec!["Open POST /api/items in the API Client"]),
            (3, vec![]),
        ] {
            let context = InProcessCodeActionContext {
                worktree_roots: Vec::new(),
            };
            let place = PointUtf16::new(row, 2);
            let offered =
                cx.update(|_, cx| OffersToSend.code_actions(&context, &buffer, place..place, cx));
            let titles: Vec<String> = offered
                .await
                .iter()
                .map(|action| action.lsp_action.title().to_string())
                .collect();
            assert_eq!(titles, expected, "row {row}");
        }
    }

    #[test]
    fn a_path_is_written_the_way_that_requests_have_it() {
        for (path, written) in [
            ("/users/{id}", "/users/:id"),
            ("/users/<int:id>/orders", "/users/:id/orders"),
            ("/users/:id", "/users/:id"),
            ("/files/{path...}", "/files/:path"),
            ("/files/*", "/files/:rest"),
            ("/files/*path", "/files/:path"),
            ("/files/{name}.json", "/files/{{name}}.json"),
            ("/", "/"),
        ] {
            assert_eq!(path_with_places(path), written, "{path}");
        }
        for (url, server) in [
            ("https://shop.example/users", Some("https://shop.example")),
            ("http://localhost:8080", Some("http://localhost:8080")),
            ("{{server}}/users?page=1", Some("{{server}}")),
            ("/users", None),
            ("", None),
        ] {
            assert_eq!(server_in(url), server, "{url}");
        }
    }
}
