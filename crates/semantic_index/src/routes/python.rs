use tree_sitter::Node;

use super::{
    Link, Reader, Scope, is_a_call, is_a_method, is_a_name, joined, last_part, named_children,
};

pub(super) fn read(reader: &mut Reader, root: Node) {
    let text = String::from_utf8_lossy(reader.contents);
    let is_of_django = text.contains("django");
    read_node(reader, root, &mut Scope::default(), is_of_django);
}

fn read_node(reader: &mut Reader, node: Node, scope: &mut Scope, is_of_django: bool) {
    match node.kind() {
        "decorated_definition" => read_decorators(reader, node, scope),
        "assignment" => name_a_router(reader, node, scope),
        "call" if read_call(reader, node, scope, is_of_django) => return,
        _ => {}
    }
    for child in named_children(node) {
        read_node(reader, child, scope, is_of_django);
    }
}

/// `users = APIRouter(prefix="/users")`
fn name_a_router(reader: &mut Reader, node: Node, scope: &mut Scope) {
    let (Some(name), Some(value)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    if !is_a_call(value) {
        return;
    }
    let chain = reader.chain(value);
    let own = chain.links.last().and_then(|link| {
        let prefix = named(reader, link, "prefix").or_else(|| named(reader, link, "url_prefix"))?;
        reader.path(prefix)
    });
    let name = reader.text(name);
    let before = reader.before(last_part(name));
    if own.is_some() || !before.is_empty() {
        // Where a blueprint is registered with an address, that one stands instead of its own.
        let is_replaced = chain
            .links
            .last()
            .is_some_and(|link| link.name == "Blueprint" && !before.is_empty());
        let own = own.filter(|_| !is_replaced).unwrap_or_default();
        scope
            .by_name
            .insert(name.to_string(), joined(&before, &own));
    }
}

/// `@users.get("/{id}")` above the function that answers.
fn read_decorators(reader: &mut Reader, node: Node, scope: &Scope) {
    let definition = node.child_by_field_name("definition");
    let handler = definition.and_then(|definition| definition.child_by_field_name("name"));
    let handler = handler.map(|name| reader.text(name)).unwrap_or_default();
    for decorator in named_children(node) {
        let call = decorator.named_child(0).filter(|call| is_a_call(*call));
        let Some(call) = call.filter(|_| decorator.kind() == "decorator") else {
            continue;
        };
        let chain = reader.chain(call);
        let ([link], Some(router)) = (chain.links.as_slice(), chain.base) else {
            continue;
        };
        let methods = match link.name {
            "route" | "api_route" => {
                let methods = named(reader, link, "methods");
                let methods = methods.map(|methods| reader.strings_in(methods));
                methods.unwrap_or_else(|| vec!["GET".to_string()])
            }
            "view" => vec![String::new()],
            "websocket" | "websocket_route" => vec!["WS".to_string()],
            name if is_a_verb(name) => vec![name.to_string()],
            _ => continue,
        };
        let path = first(link).or_else(|| {
            let names = ["path", "rule"].into_iter();
            names.filter_map(|name| named(reader, link, name)).next()
        });
        let Some(path) = path else {
            continue;
        };
        let router = reader.text(router);
        let is_a_router = scope.by_name.contains_key(router)
            || ["app", "api", "route", "router", "bp", "blueprint"]
                .into_iter()
                .any(|name| last_part(router).to_lowercase().contains(name));
        let Some(told) = reader
            .string(path)
            .filter(|told| told.starts_with('/') || (told.is_empty() && is_a_router))
        else {
            continue;
        };
        let whole = joined(scope.before(router), &told);
        for method in &methods {
            reader.tell(path, method, whole.clone(), handler.to_string());
        }
    }
}

/// Whether everything in the call has been read.
fn read_call(reader: &mut Reader, node: Node, scope: &mut Scope, is_of_django: bool) -> bool {
    let chain = reader.chain(node);
    let base = chain.base.map(|base| reader.text(base)).unwrap_or_default();
    let Some(link) = chain.links.last() else {
        return false;
    };
    let arguments = positional(link);
    match (link.name, arguments.as_slice()) {
        ("include_router" | "register_blueprint", [router, ..]) => {
            let prefix =
                named(reader, link, "prefix").or_else(|| named(reader, link, "url_prefix"));
            let prefix = prefix.and_then(|prefix| reader.path(prefix));
            let prefix = joined(scope.before(base), prefix.as_deref().unwrap_or_default());
            if prefix != "/" {
                reader.take_in(*router, &prefix);
            }
            false
        }
        ("add_api_route" | "add_url_rule", [path, ..]) => {
            let handler = named(reader, link, "view_func")
                .or_else(|| named(reader, link, "endpoint").filter(|name| is_a_name(*name)))
                .or_else(|| arguments.get(1..).and_then(|others| others.last().copied()));
            tell_of_a_call(reader, scope.before(base), link, *path, handler, "GET");
            false
        }
        ("add_route" | "add_view", [method, path, handler, ..])
            if reader
                .string(*method)
                .is_some_and(|method| method == "*" || is_a_method(&method.to_uppercase())) =>
        {
            let method = reader.string(*method).unwrap_or_default();
            tell_of_a_call(
                reader,
                scope.before(base),
                link,
                *path,
                Some(*handler),
                method.trim_matches('*'),
            );
            false
        }
        ("add_route" | "add_view", [path, handler, ..]) => {
            tell_of_a_call(reader, scope.before(base), link, *path, Some(*handler), "");
            false
        }
        (name, [path, handler, ..])
            if name.strip_prefix("add_").is_some_and(is_a_verb)
                || (is_a_verb(name) && last_part(base) == "web") =>
        {
            let method = name.trim_start_matches("add_");
            let prefix = scope.before(base).to_string();
            tell_of_a_call(reader, &prefix, link, *path, Some(*handler), method);
            false
        }
        ("Route" | "WebSocketRoute", [path, ..]) => {
            let handler = named(reader, link, "endpoint").or_else(|| arguments.get(1).copied());
            let method = match (link.name, handler) {
                ("WebSocketRoute", _) => "WS",
                // A class says itself which methods it answers, and a function answers this one.
                (_, Some(handler)) if is_a_class(reader.text(handler)) => "",
                _ => "GET",
            };
            tell_of_a_call(reader, &scope.around, link, *path, handler, method);
            true
        }
        ("Mount", [path, ..]) => {
            let Some(path) = reader.string(*path) else {
                return false;
            };
            let below = joined(&scope.around, &path);
            for argument in &link.arguments {
                read_node(
                    reader,
                    *argument,
                    &mut Scope::around(below.clone()),
                    is_of_django,
                );
            }
            true
        }
        ("path" | "re_path" | "url", [pattern, view, ..]) if is_of_django && base.is_empty() => {
            read_django(reader, link.name, *pattern, *view, scope)
        }
        _ => false,
    }
}

fn read_django(reader: &mut Reader, name: &str, pattern: Node, view: Node, scope: &Scope) -> bool {
    let Some(told) = reader.string(pattern) else {
        return false;
    };
    let told = match name {
        "path" => told,
        _ => without_expressions(&told),
    };
    let whole = joined(&scope.around, &told);
    let is_a_group = is_a_call(view)
        && reader
            .chain(view)
            .links
            .last()
            .is_some_and(|link| link.name == "include");
    if is_a_group {
        read_node(reader, view, &mut Scope::around(whole), true);
        return true;
    }
    let handler = reader.handler(view);
    reader.tell(pattern, "", whole, handler);
    true
}

fn tell_of_a_call(
    reader: &mut Reader,
    prefix: &str,
    link: &Link,
    path: Node,
    handler: Option<Node>,
    method: &str,
) {
    let Some(told) = reader.string(path).filter(|told| told.starts_with('/')) else {
        return;
    };
    let handler = handler.map(|handler| reader.handler(handler));
    let handler = handler.unwrap_or_default();
    let methods = named(reader, link, "methods").map(|methods| reader.strings_in(methods));
    let methods = methods.unwrap_or_else(|| vec![method.to_string()]);
    for method in &methods {
        reader.tell(path, method, joined(prefix, &told), handler.clone());
    }
}

fn is_a_class(name: &str) -> bool {
    last_part(name).starts_with(char::is_uppercase)
}

fn is_a_verb(name: &str) -> bool {
    name.chars().all(|letter| letter.is_ascii_lowercase()) && is_a_method(&name.to_uppercase())
}

fn positional<'tree>(link: &Link<'tree, '_>) -> Vec<Node<'tree>> {
    let arguments = link.arguments.iter().copied();
    arguments
        .filter(|argument| argument.kind() != "keyword_argument")
        .collect()
}

fn first<'tree>(link: &Link<'tree, '_>) -> Option<Node<'tree>> {
    positional(link).first().copied()
}

/// The value of `name=value` among the arguments.
fn named<'tree>(reader: &Reader, link: &Link<'tree, '_>, name: &str) -> Option<Node<'tree>> {
    link.arguments.iter().find_map(|argument| {
        let is_it = argument.kind() == "keyword_argument"
            && argument
                .child_by_field_name("name")
                .is_some_and(|its_name| reader.text(its_name) == name);
        is_it.then(|| argument.child_by_field_name("value"))?
    })
}

/// `users/{id}/` of `^users/(?P<id>\d+)/$`.
fn without_expressions(pattern: &str) -> String {
    let pattern = pattern.trim_start_matches('^').trim_end_matches('$');
    let mut plain = String::new();
    let mut rest = pattern;
    while let Some((before, group)) = rest.split_once('(') {
        plain.push_str(before);
        let mut depth = 1;
        let end = group.char_indices().find_map(|(at, letter)| {
            match letter {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(at)
        });
        let Some(end) = end else {
            return pattern.to_string();
        };
        let name = group[..end]
            .split_once("P<")
            .and_then(|(_, named)| named.split_once('>'));
        plain.push('{');
        plain.push_str(name.map_or("", |(name, _)| name));
        plain.push('}');
        rest = &group[end + 1..];
    }
    plain.push_str(rest);
    plain
}

#[cfg(test)]
mod tests {
    use super::super::tests::told_by;

    #[test]
    fn the_routes_above_functions_are_read() {
        let text = r#"from fastapi import APIRouter, FastAPI

VERSION = "/v1"
app = FastAPI()
items = APIRouter(prefix="/items", tags=["items"])
orders = APIRouter()


@app.get("/")
async def index():
    return {}


@items.get("")
async def list_items(): ...


@items.post("/{item_id}/labels")
@audited
async def add_label(item_id: int): ...


@app.api_route(path=f"{VERSION}/any", methods=["GET", "POST"])
def any_of_them(): ...


@orders.websocket("/live")
async def live(socket): ...


@mock.patch("shop.items")
def test_items(patched): ...


@cache.get("orders")
def cached(): ...


app.include_router(items, prefix=VERSION)
app.include_router(orders, prefix=settings.ORDERS)
"#;
        assert_eq!(
            told_by("python", text),
            [
                "8: GET / -> index",
                "13: GET /v1/items -> list_items",
                "17: POST /v1/items/{item_id}/labels -> add_label",
                "22: GET /v1/any -> any_of_them",
                "22: POST /v1/any -> any_of_them",
                "26: WS /{ORDERS}/live -> live",
            ]
        );
        let text = r#"from flask import Blueprint, Flask

bp = Blueprint("items", __name__, url_prefix="/items")


def create_app():
    app = Flask(__name__)

    @app.route("/live")
    def live():
        return "ok"

    @bp.route("/<int:item_id>", methods=["GET", "DELETE"])
    def item(item_id):
        return ""

    app.add_url_rule("/old", "old", view_func=old)
    app.register_blueprint(orders, url_prefix="/v2/orders")
    return app


orders = Blueprint("orders", __name__, url_prefix="/orders")


@orders.get("/<int:order_id>")
def order(order_id): ...
"#;
        assert_eq!(
            told_by("python", text),
            [
                "8: GET /live -> live",
                "12: GET /items/<int:item_id> -> item",
                "12: DELETE /items/<int:item_id> -> item",
                "16: GET /old -> old",
                "24: GET /v2/orders/<int:order_id> -> order",
            ]
        );
    }

    #[test]
    fn the_routes_of_aiohttp_and_starlette_are_read() {
        let text = r#"from aiohttp import web

routes = web.RouteTableDef()


@routes.get("/items/{id}")
async def item(request): ...


@routes.view("/shelf")
class Shelf(web.View): ...


app.router.add_get("/live", live)
app.router.add_route("PUT", "/items", put_item)
app.router.add_route("*", "/old", gone)
app.add_routes([web.post("/items", add_item), web.static("/files", "files")])
"#;
        assert_eq!(
            told_by("python", text),
            [
                "5: GET /items/{id} -> item",
                "9: ANY /shelf -> Shelf",
                "13: GET /live -> live",
                "14: PUT /items -> put_item",
                "15: ANY /old -> gone",
                "16: POST /items -> add_item",
            ]
        );
        let text = r#"from starlette.routing import Mount, Route

routes = [
    Route("/", index),
    Route("/shelf", Shelf),
    Mount("/api", routes=[
        Route("/items", endpoint=items.listed, methods=["GET"]),
        WebSocketRoute("/live", live),
    ]),
]
"#;
        assert_eq!(
            told_by("python", text),
            [
                "3: GET / -> index",
                "4: ANY /shelf -> Shelf",
                "6: GET /api/items -> items.listed",
                "7: WS /api/live -> live",
            ]
        );
    }

    #[test]
    fn the_routes_of_django_are_read() {
        let text = r#"from django.urls import include, path, re_path

urlpatterns = [
    path("items/<int:pk>/", views.ItemView.as_view(), name="item"),
    path("", views.index),
    path("api/", include([
        path("orders/", views.orders),
    ])),
    path("others/", include("others.urls")),
    re_path(r"^archive/(?P<year>[0-9]{4})/$", views.archive),
]
"#;
        assert_eq!(
            told_by("python", text),
            [
                "3: ANY /items/<int:pk> -> views.ItemView",
                "4: ANY / -> views.index",
                "6: ANY /api/orders -> views.orders",
                "9: ANY /archive/{year} -> views.archive",
            ]
        );
    }
}
