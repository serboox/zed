use tree_sitter::Node;

use super::{Reader, Scope, is_a_call, is_a_method, joined, last_part, named_children};

pub(super) fn read(reader: &mut Reader, root: Node) {
    read_node(reader, root, &mut Scope::default());
}

fn read_node(reader: &mut Reader, node: Node, scope: &mut Scope) {
    match node.kind() {
        "call_expression" => read_chain(reader, node, scope),
        "function_item" => {
            read_attributes(reader, node);
            let name = node.child_by_field_name("name");
            let name = name.map(|name| reader.text(name)).unwrap_or_default();
            read_children(reader, node, &mut Scope::around(reader.before(name)));
        }
        "let_declaration" => {
            let name = node.child_by_field_name("pattern");
            let name = name.map(|name| reader.text(name)).unwrap_or_default();
            let before = reader.before(name.trim_start_matches("mut "));
            match before.is_empty() {
                true => read_children(reader, node, scope),
                false => read_children(reader, node, &mut Scope::around(before)),
            }
        }
        _ => read_children(reader, node, scope),
    }
}

fn read_children(reader: &mut Reader, node: Node, scope: &mut Scope) {
    for child in named_children(node) {
        read_node(reader, child, scope);
    }
}

fn read_chain(reader: &mut Reader, call: Node, scope: &mut Scope) {
    let chain = reader.chain(call);
    let mut prefix = scope.around.clone();
    // `web::resource("/items").route(web::get().to(list))`
    let mut path_of_the_chain: Option<(Node, String)> = None;
    for link in &chain.links {
        let told = |reader: &Reader| {
            let path = link.arguments.first()?;
            Some((*path, reader.path(*path)?))
        };
        match (link.name, link.arguments.as_slice()) {
            ("route", [_, answer]) => {
                if let Some((at, told)) =
                    told(reader).filter(|(_, told)| told.starts_with(['/', '{']))
                {
                    read_answer(reader, at, &joined(&prefix, &told), *answer);
                    continue;
                }
            }
            ("route", [answer]) => {
                if let Some((at, path)) = &path_of_the_chain {
                    read_answer(reader, *at, path, *answer);
                    continue;
                }
            }
            ("nest" | "nest_service", [_, router]) => {
                if let Some((_, told)) = told(reader) {
                    let below = joined(&prefix, &told);
                    reader.take_in(*router, &below);
                    read_node(reader, *router, &mut Scope::around(below));
                    continue;
                }
            }
            ("merge" | "service", [router]) if !prefix.is_empty() => {
                reader.take_in(*router, &prefix);
            }
            ("scope", [_]) => {
                if let Some((_, told)) = told(reader) {
                    prefix = joined(&prefix, &told);
                    continue;
                }
            }
            ("resource", [_]) => {
                path_of_the_chain = told(reader).map(|(at, told)| (at, joined(&prefix, &told)));
                continue;
            }
            _ => {}
        }
        for argument in &link.arguments {
            read_node(reader, *argument, &mut Scope::around(prefix.clone()));
        }
    }
}

/// `get(list).post(add)`, or `web::get().to(list)`.
fn read_answer(reader: &mut Reader, at: Node, path: &str, answer: Node) {
    if !is_a_call(answer) {
        return;
    }
    let chain = reader.chain(answer);
    let to = chain.links.iter().find(|link| link.name == "to");
    let to = to.and_then(|link| link.arguments.first().copied());
    for link in &chain.links {
        let name = link.name.trim_end_matches("_service");
        let method = match last_part(name).to_uppercase() {
            method if method == "ANY" => String::new(),
            method if is_a_method(&method) => method,
            _ => continue,
        };
        let handler = link.arguments.first().copied().or(to);
        let handler = handler.map(|handler| reader.handler(handler));
        reader.tell(at, &method, path.to_string(), handler.unwrap_or_default());
    }
}

/// `#[get("/items")]` above the function that answers.
fn read_attributes(reader: &mut Reader, function: Node) {
    let name = function.child_by_field_name("name");
    let name = name.map(|name| reader.text(name)).unwrap_or_default();
    let mut above = function.prev_named_sibling();
    while let Some(attribute) = above {
        match attribute.kind() {
            "attribute_item" => {}
            "line_comment" | "block_comment" => {
                above = attribute.prev_named_sibling();
                continue;
            }
            _ => break,
        }
        above = attribute.prev_named_sibling();
        let Some(inner) = attribute.named_child(0) else {
            continue;
        };
        let word = inner
            .named_child(0)
            .map(|word| last_part(reader.text(word)));
        let Some(word) = word.map(str::to_uppercase) else {
            continue;
        };
        if !is_a_method(&word) && word != "ROUTE" {
            continue;
        }
        let Some(arguments) = inner.child_by_field_name("arguments") else {
            continue;
        };
        let strings: Vec<(Node, String)> = named_children(arguments)
            .into_iter()
            .filter(|argument| argument.kind() == "string_literal")
            .filter_map(|argument| Some((argument, reader.string(argument)?)))
            .collect();
        let Some(((at, path), others)) = strings.split_first() else {
            continue;
        };
        if !path.starts_with('/') {
            continue;
        }
        let methods = match word.as_str() {
            "ROUTE" => others.iter().map(|(_, method)| method.clone()).collect(),
            _ => vec![word],
        };
        let whole = joined(&reader.before(name), path);
        for method in methods.iter().filter(|method| is_a_method(method)) {
            reader.tell(*at, method, whole.clone(), name.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::told_by;

    #[test]
    fn the_routes_of_axum_are_read() {
        let text = r#"use axum::{Router, routing::get};

const LIVE: &str = "/live";

fn routes(state: State) -> Router {
    let items = Router::new()
        .route("/", get(list).post(items::add))
        .route("/{id}", axum::routing::delete(remove));
    Router::new()
        .route(LIVE, get(|| async { "ok" }))
        .nest("/api", Router::new().nest("/items", items).merge(orders()))
        .nest("/system", system())
        .route("/old", any(gone))
        .route(paths::HEALTH, get(health))
        .with_state(state)
}

fn system() -> Router {
    Router::new().route("/version", get(version))
}

fn orders() -> Router {
    Router::new().route("/orders", get(list_orders))
}
"#;
        assert_eq!(
            told_by("rust", text),
            [
                "6: GET /api/items -> list",
                "6: POST /api/items -> items::add",
                "7: DELETE /api/items/{id} -> remove",
                "9: GET /live -> ",
                "12: ANY /old -> gone",
                "13: GET /{HEALTH} -> health",
                "18: GET /system/version -> version",
                "22: GET /api/orders -> list_orders",
            ]
        );
    }

    #[test]
    fn the_routes_of_actix_are_read() {
        let text = r#"use actix_web::{get, web};

/// Lists the items.
#[get("/items/{id}")]
async fn item(path: web::Path<u32>) -> impl Responder {}

#[route("/shelf", method = "GET", method = "PUT")]
#[audited]
async fn shelf() -> impl Responder {}

#[get]
fn not_one() {}

fn configure(app: &mut web::ServiceConfig) {
    app.service(
        web::scope("/api")
            .route("/live", web::get().to(live))
            .service(web::resource("/orders").route(web::post().to(orders::add)))
            .service(shelf),
    );
}
"#;
        assert_eq!(
            told_by("rust", text),
            [
                "3: GET /items/{id} -> item",
                "6: GET /api/shelf -> shelf",
                "6: PUT /api/shelf -> shelf",
                "16: GET /api/live -> live",
                "17: POST /api/orders -> orders::add",
            ]
        );
    }
}
