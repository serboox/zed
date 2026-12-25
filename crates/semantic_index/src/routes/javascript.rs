use tree_sitter::Node;

use super::{
    Link, Reader, Scope, is_a_call, is_a_method, is_a_name, is_nameless, joined, last_part,
    named_children,
};

pub(super) fn read(reader: &mut Reader, root: Node) {
    read_node(reader, root, &mut Scope::default());
}

/// Whether the file says that it is of a server. What asks one is often called `api` too.
fn is_of_a_server(reader: &Reader) -> bool {
    *reader.is_of_a_server.get_or_init(|| {
        let text = String::from_utf8_lossy(reader.contents);
        ["express", "fastify", "hono", "koa", "Router("]
            .into_iter()
            .any(|word| text.contains(word))
    })
}

fn read_node(reader: &mut Reader, node: Node, scope: &mut Scope) {
    match node.kind() {
        "call_expression" => read_chain(reader, node, scope),
        "class_declaration" | "class" => {
            read_class(reader, node);
            read_children(reader, node, scope);
        }
        // What is taken in may be the function that is given the router, or what it is kept in.
        "function_declaration" => {
            let name = node.child_by_field_name("name");
            let name = name.map(|name| reader.text(name)).unwrap_or_default();
            read_children(reader, node, &mut Scope::around(reader.before(name)));
        }
        "variable_declarator" => {
            let (Some(name), Some(value)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("value"),
            ) else {
                return;
            };
            let name = reader.text(name);
            let before = reader.before(name);
            if is_nameless(value) && !before.is_empty() {
                read_children(reader, value, &mut Scope::around(before));
                return;
            }
            if makes_a_router(reader, value) {
                scope.by_name.insert(name.to_string(), before);
            }
            read_node(reader, value, scope);
        }
        _ => read_children(reader, node, scope),
    }
}

fn read_children(reader: &mut Reader, node: Node, scope: &mut Scope) {
    for child in named_children(node) {
        read_node(reader, child, scope);
    }
}

/// `express.Router()`, `new Hono()`
fn makes_a_router(reader: &Reader, value: Node) -> bool {
    let made_by = match value.kind() {
        "new_expression" => value.child_by_field_name("constructor"),
        "call_expression" => value.child_by_field_name("function"),
        _ => None,
    };
    let name = made_by.map(|made_by| last_part(reader.text(made_by)).to_lowercase());
    name.is_some_and(|name| {
        ["router", "express", "fastify", "hono", "elysia"].contains(&name.as_str())
    })
}

fn read_chain(reader: &mut Reader, call: Node, scope: &mut Scope) {
    let chain = reader.chain(call);
    let base = chain.base.map(|base| reader.text(base)).unwrap_or_default();
    let prefix = scope.before(base).to_string();
    // `router.route("/items").get(list).post(add)`
    let mut path_of_the_chain: Option<(Node, String)> = None;
    for link in &chain.links {
        let arguments = link.arguments.as_slice();
        match (link.name, arguments) {
            ("route", [options]) if options.kind() == "object" => {
                read_options(reader, *options, &prefix);
                continue;
            }
            ("route", [path]) => {
                let told = reader.string(*path);
                path_of_the_chain = told.map(|told| (*path, joined(&prefix, &told)));
                continue;
            }
            // `app.use("/api", api)`, and `app.route("/api", api)` of others.
            ("use" | "route" | "mount", [path, .., router]) => {
                if let Some(told) = reader.string(*path).filter(|told| told.starts_with('/')) {
                    let below = joined(&prefix, &told);
                    reader.take_in(*router, &below);
                    read_node(reader, *router, &mut Scope::around(below));
                    continue;
                }
            }
            // `fastify.register(items, { prefix: "/items" })`
            ("register", [plugin, options]) if options.kind() == "object" => {
                let told =
                    value_of(reader, *options, "prefix").and_then(|told| reader.string(told));
                if let Some(told) = told {
                    let below = joined(&prefix, &told);
                    reader.take_in(*plugin, &below);
                    read_node(reader, *plugin, &mut Scope::around(below));
                    continue;
                }
            }
            (name, [.., handler]) if is_a_verb(name) => {
                let method = name.trim_start_matches("all");
                let told = match &path_of_the_chain {
                    Some((at, path)) => Some((*at, path.clone())),
                    None => path_of(reader, scope, base, link)
                        .map(|(at, told)| (at, joined(&prefix, &told))),
                };
                if let Some((at, path)) = told {
                    let handler = reader.handler(*handler);
                    reader.tell(at, method, path, handler);
                    continue;
                }
            }
            _ => {}
        }
        for argument in arguments {
            read_node(reader, *argument, scope);
        }
    }
}

/// The path of a route, if it is one: a client is asked for `/items` in the same words.
fn path_of<'tree>(
    reader: &Reader,
    scope: &Scope,
    base: &str,
    link: &Link<'tree, '_>,
) -> Option<(Node<'tree>, String)> {
    let [path, .., handler] = link.arguments.as_slice() else {
        return None;
    };
    let told = reader.string(*path).filter(|told| told.starts_with('/'))?;
    let name = last_part(base).to_lowercase();
    let is_a_client = [
        "axios", "client", "http", "request", "agent", "fetch", "page",
    ]
    .into_iter()
    .any(|word| name.contains(word));
    let is_a_router = ["app", "router", "server", "fastify", "routes"]
        .into_iter()
        .any(|word| name.contains(word))
        || scope.by_name.contains_key(base)
        || (name.contains("api") && is_of_a_server(reader));
    let is_a_function = is_nameless(*handler);
    let may_be_one = is_a_name(*handler) || is_a_call(*handler) || handler.kind() == "array";
    let is_a_route =
        !base.is_empty() && !is_a_client && (is_a_function || (is_a_router && may_be_one));
    is_a_route.then_some((*path, told))
}

/// `{ method: "GET", url: "/items", handler: list }`
fn read_options(reader: &mut Reader, options: Node, prefix: &str) {
    let path = value_of(reader, options, "url").or_else(|| value_of(reader, options, "path"));
    let methods = value_of(reader, options, "method");
    let (Some(path), Some(methods)) = (path, methods) else {
        return;
    };
    let Some(told) = reader.string(path) else {
        return;
    };
    let handler = value_of(reader, options, "handler").map(|handler| reader.handler(handler));
    let handler = handler.unwrap_or_default();
    for method in reader.strings_in(methods) {
        reader.tell(path, &method, joined(prefix, &told), handler.clone());
    }
}

fn value_of<'tree>(reader: &Reader, object: Node<'tree>, key: &str) -> Option<Node<'tree>> {
    named_children(object).into_iter().find_map(|pair| {
        let its_key = pair.child_by_field_name("key")?;
        let is_it = reader.text(its_key).trim_matches(['"', '\'']) == key;
        is_it.then(|| pair.child_by_field_name("value"))?
    })
}

/// `@Controller("items") class Items { @Get(":id") one() {} }`
fn read_class(reader: &mut Reader, node: Node) {
    let mut decorators = decorators_among(&named_children(node));
    if let Some(parent) = node
        .parent()
        .filter(|parent| parent.kind() == "export_statement")
    {
        decorators.extend(decorators_among(&named_children(parent)));
    }
    let controller = decorators.into_iter().find_map(|call| {
        let chain = reader.chain(call);
        let link = chain.links.into_iter().last()?;
        (link.name == "Controller").then_some(link.arguments)
    });
    let Some(arguments) = controller else {
        return;
    };
    let own = arguments.first().and_then(|first| match first.kind() {
        "object" => reader.string(value_of(reader, *first, "path")?),
        _ => reader.string(*first),
    });
    let own = own.unwrap_or_default();
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut above: Vec<Node> = Vec::new();
    for member in named_children(body) {
        if member.kind() == "decorator" {
            above.push(member);
            continue;
        }
        let decorators = decorators_among(&std::mem::take(&mut above));
        let Some(name) = member.child_by_field_name("name") else {
            continue;
        };
        for call in decorators {
            let chain = reader.chain(call);
            let Some(link) = chain.links.last() else {
                continue;
            };
            let method = link.name.to_uppercase();
            let is_a_route = is_a_method(&method) || method == "ALL";
            if !is_a_route || !link.name.starts_with(|letter: char| letter.is_uppercase()) {
                continue;
            }
            let path = link.arguments.first();
            let told = path
                .and_then(|path| reader.string(*path))
                .unwrap_or_default();
            let handler = reader.text(name).to_string();
            let at = path.copied().unwrap_or(name);
            let method = method.trim_start_matches("ALL");
            reader.tell(at, method, joined(&joined("", &own), &told), handler);
        }
    }
}

/// The calls of the decorators among some nodes.
fn decorators_among<'tree>(nodes: &[Node<'tree>]) -> Vec<Node<'tree>> {
    let decorators = nodes.iter().filter(|node| node.kind() == "decorator");
    decorators
        .filter_map(|decorator| decorator.named_child(0))
        .filter(|call| is_a_call(*call))
        .collect()
}

fn is_a_verb(name: &str) -> bool {
    name == "all"
        || (name.chars().all(|letter| letter.is_ascii_lowercase())
            && is_a_method(&name.to_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::super::tests::told_by;

    #[test]
    fn the_routes_of_express_are_read() {
        let text = r#"import express from "express";

const BASE = "/api";
const app = express();
const items = express.Router();

items.get("/", listItems);
items.get("/:id", audited, (request, response) => {});
items.route("/:id/labels").get(labels.list).post(labels.add.bind(labels));

app.use(BASE, items);
app.use(audited);
app.all("/old", [audited, gone]);
app.delete(`${BASE}/shelf/:id`, removeShelf);

function addOrders(router) {
  router.put("/orders/:id", putOrder);
}
app.use("/shop", addOrders(express.Router()));

axios.get("/items", options);
request(app).get("/items", done);
map.get("/items", fallback);
app.get("env");
api.get("/v2/items", listItems);
"#;
        for language in ["javascript", "typescript", "tsx"] {
            assert_eq!(
                told_by(language, text),
                [
                    "6: GET /api -> listItems",
                    "7: GET /api/:id -> ",
                    "8: GET /api/:id/labels -> labels.list",
                    "8: POST /api/:id/labels -> labels.add",
                    "12: ANY /old -> gone",
                    "13: DELETE /api/shelf/:id -> removeShelf",
                    "16: PUT /shop/orders/:id -> putOrder",
                    "24: GET /v2/items -> listItems",
                ],
                "{language}"
            );
        }
        let text = r#"import axios from "axios";
const api = axios.create({ baseURL: "/api" });
api.post("/items", item);
"#;
        assert_eq!(told_by("typescript", text), Vec::<String>::new());
    }

    #[test]
    fn the_routes_of_fastify_are_read() {
        let text = r#"const items = async (fastify) => {
  fastify.get("/", { schema }, list);
  fastify.route({ method: ["PUT", "PATCH"], url: "/:id", handler: put });
};

server.register(items, { prefix: "/items" });
server.register(async (scope) => {
  scope.get("/live", async () => "ok");
}, { prefix: "/system" });
"#;
        assert_eq!(
            told_by("javascript", text),
            [
                "1: GET /items -> list",
                "2: PUT /items/:id -> put",
                "2: PATCH /items/:id -> put",
                "7: GET /system/live -> ",
            ]
        );
    }

    #[test]
    fn the_routes_of_controllers_are_read() {
        let text = r#"import { Controller, Get, Post } from "@nestjs/common";

@Controller("items")
export class ItemsController {
  @Get()
  all() {}

  @Get(":id")
  @Audited()
  async one(@Param("id") id: string) {}

  @Post("/:id/labels")
  label() {}

  helper() {}
}

@Injectable()
class Items {
  @Get("/no")
  no() {}
}
"#;
        assert_eq!(
            told_by("typescript", text),
            [
                "5: GET /items -> all",
                "7: GET /items/:id -> one",
                "11: POST /items/:id/labels -> label",
            ]
        );
    }
}
