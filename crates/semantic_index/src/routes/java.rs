use tree_sitter::Node;

use super::{Reader, is_a_method, is_a_name, joined, last_part, named_children};

pub(super) fn read(reader: &mut Reader, root: Node) {
    read_types(reader, root, &[String::new()], &[]);
}

/// `@GetMapping(value = "/{id}")`
struct Annotation<'tree, 'a> {
    name: &'a str,
    arguments: Option<Node<'tree>>,
}

/// `prefixes` and `methods` are those that the classes around say for all their addresses.
fn read_types(reader: &mut Reader, node: Node, prefixes: &[String], methods: &[String]) {
    for child in named_children(node) {
        let is_a_type = matches!(
            child.kind(),
            "class_declaration" | "interface_declaration" | "record_declaration"
        );
        if !is_a_type {
            if matches!(child.kind(), "class_body" | "interface_body") {
                read_types(reader, child, prefixes, methods);
            }
            continue;
        }
        let annotations = annotations_of(reader, child);
        // It asks another program for these addresses.
        let is_a_client = annotations
            .iter()
            .any(|annotation| annotation.name.ends_with("Client"));
        if is_a_client {
            continue;
        }
        let own = annotations
            .iter()
            .find(|annotation| matches!(annotation.name, "RequestMapping" | "Path" | "Controller"));
        let methods = match own.map(|own| methods_of(reader, own)) {
            Some(own) if !own.is_empty() => own,
            _ => methods.to_vec(),
        };
        let own = own.map(|own| paths_of(reader, own)).unwrap_or_default();
        // The name of a controller may be there as well.
        let own: Vec<&String> = own
            .iter()
            .map(|(_, path)| path)
            .filter(|path| path.contains(['/', '{']) || own_is_a_path(&annotations))
            .collect();
        let prefixes: Vec<String> = match own.is_empty() {
            true => prefixes.to_vec(),
            false => prefixes
                .iter()
                .flat_map(|before| own.iter().map(move |path| joined(before, path)))
                .collect(),
        };
        if let Some(body) = child.child_by_field_name("body") {
            for member in named_children(body) {
                if member.kind() == "method_declaration" {
                    read_method(reader, member, &prefixes, &methods);
                }
            }
            read_types(reader, body, &prefixes, &methods);
        }
    }
}

fn own_is_a_path(annotations: &[Annotation]) -> bool {
    let mut names = annotations.iter().map(|annotation| annotation.name);
    names.any(|name| matches!(name, "RequestMapping" | "Path"))
}

fn read_method(
    reader: &mut Reader,
    node: Node,
    prefixes: &[String],
    methods_of_the_class: &[String],
) {
    let name = node.child_by_field_name("name");
    let Some(name) = name else {
        return;
    };
    let annotations = annotations_of(reader, node);
    let mut methods: Vec<String> = Vec::new();
    let mut paths = Vec::new();
    let mut answers = false;
    for annotation in &annotations {
        match annotation.name {
            "RequestMapping" => {
                answers = true;
                methods.extend(methods_of(reader, annotation));
                paths = paths_of(reader, annotation);
            }
            // The address of a part of a service, which has no method of its own.
            "Path" => paths = paths_of(reader, annotation),
            // With an address it is of a client, which asks another program for it.
            method if is_a_method(method) && annotation.arguments.is_none() => {
                answers = true;
                methods.push(method.to_string());
            }
            other => {
                let method = other.strip_suffix("Mapping").map(str::to_uppercase);
                if let Some(method) = method.filter(|method| is_a_method(method)) {
                    answers = true;
                    methods.push(method);
                    paths = paths_of(reader, annotation);
                }
            }
        }
    }
    if !answers {
        return;
    }
    if methods.is_empty() {
        methods.extend_from_slice(methods_of_the_class);
    }
    if methods.is_empty() {
        methods.push(String::new());
    }
    if paths.is_empty() {
        paths.push((name, String::new()));
    }
    let handler = reader.text(name);
    for (at, path) in &paths {
        for prefix in prefixes {
            for method in &methods {
                reader.tell(*at, method, joined(prefix, path), handler.to_string());
            }
        }
    }
}

fn annotations_of<'tree, 'a>(reader: &Reader<'a>, node: Node<'tree>) -> Vec<Annotation<'tree, 'a>> {
    let modifiers = named_children(node)
        .into_iter()
        .find(|child| child.kind() == "modifiers");
    let annotations = modifiers.map(named_children).unwrap_or_default();
    annotations
        .into_iter()
        .filter(|one| matches!(one.kind(), "annotation" | "marker_annotation"))
        .filter_map(|one| {
            Some(Annotation {
                name: last_part(reader.text(one.child_by_field_name("name")?)),
                arguments: one.child_by_field_name("arguments"),
            })
        })
        .collect()
}

/// The paths of an annotation, whether it names them or not.
fn paths_of<'tree>(
    reader: &Reader,
    annotation: &Annotation<'tree, '_>,
) -> Vec<(Node<'tree>, String)> {
    let arguments = annotation.arguments.map(named_children).unwrap_or_default();
    let mut paths = Vec::new();
    for argument in arguments {
        let value = match argument.kind() {
            "element_value_pair" => {
                let key = argument.child_by_field_name("key");
                let is_a_path = key.is_some_and(|key| matches!(reader.text(key), "value" | "path"));
                match argument.child_by_field_name("value").filter(|_| is_a_path) {
                    Some(value) => value,
                    None => continue,
                }
            }
            _ => argument,
        };
        let values = match value.kind() {
            "element_value_array_initializer" => named_children(value),
            _ => vec![value],
        };
        for value in values {
            paths.extend(reader.path(value).map(|path| (value, path)));
        }
    }
    paths
}

/// `RequestMethod.POST` of `method = RequestMethod.POST`, or those of a list.
fn methods_of(reader: &Reader, annotation: &Annotation) -> Vec<String> {
    let arguments = annotation.arguments.map(named_children).unwrap_or_default();
    let value = arguments.into_iter().find_map(|argument| {
        let key = argument.child_by_field_name("key")?;
        let is_it = reader.text(key) == "method";
        is_it.then(|| argument.child_by_field_name("value"))?
    });
    let Some(value) = value else {
        return Vec::new();
    };
    let names = match is_a_name(value) {
        true => vec![value],
        false => named_children(value),
    };
    let names = names.into_iter().map(|name| last_part(reader.text(name)));
    names
        .filter(|name| is_a_method(name))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::told_by;

    #[test]
    fn the_routes_of_spring_are_read() {
        let text = r#"package shop;

@RestController
@RequestMapping(ItemController.BASE)
class ItemController {
    static final String BASE = "/api/items";

    @GetMapping
    List<Item> all() { return null; }

    @GetMapping({"/{id}", "/by-id/{id}"})
    Item one(@PathVariable long id) { return null; }

    @PostMapping(path = "/{id}/labels", consumes = "text/plain")
    void label(@PathVariable long id) {}

    @RequestMapping(value = "/old", method = {RequestMethod.PUT, RequestMethod.PATCH})
    void old() {}

    @RequestMapping("/any")
    void any() {}

    void helper() {}
}

@FeignClient("stock")
interface StockClient {
    @GetMapping("/stock")
    Stock stock();
}
"#;
        assert_eq!(
            told_by("java", text),
            [
                "8: GET /api/items -> all",
                "10: GET /api/items/{id} -> one",
                "10: GET /api/items/by-id/{id} -> one",
                "13: POST /api/items/{id}/labels -> label",
                "16: PUT /api/items/old -> old",
                "16: PATCH /api/items/old -> old",
                "19: ANY /api/items/any -> any",
            ]
        );
    }

    #[test]
    fn the_routes_of_services_with_paths_are_read() {
        let text = r#"package shop;

@Path("items")
public class Items {
    @GET
    @Path("/{id: [0-9]+}")
    @Produces("application/json")
    public Item one(@PathParam("id") long id) { return null; }

    @DELETE
    public void clear() {}

    @Path("labels")
    public Labels labels() { return null; }
}

@Path(Paths.ORDERS)
class Orders {
    @GET
    public Order all() { return null; }
}

@RequestMapping(path = "/audit", method = RequestMethod.POST)
class Audit {
    @RequestMapping("/log")
    void log() {}
}

interface StockApi {
    @GET("v1/stock")
    Call<Stock> stock();
}
"#;
        assert_eq!(
            told_by("java", text),
            [
                "5: GET /items/{id} -> one",
                "10: DELETE /items -> clear",
                "19: GET /{ORDERS} -> all",
                "24: POST /audit/log -> log",
            ]
        );
    }
}
