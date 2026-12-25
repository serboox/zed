mod go;
mod java;
mod javascript;
mod python;
mod rust;

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::Result;
use regex::bytes::Regex;
use tree_sitter::Node;
use util::ResultExt as _;

use crate::definitions::Definition;
use crate::symbols::Symbols;
use crate::tests_of;

/// An address that a program answers, as far as one file tells of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// `GET`, and nothing where every method is answered.
    pub method: String,
    /// `/api/users/{id}`. What another file puts before it is not here.
    pub path: String,
    /// The function that answers, as it is written there: `users.Get`. Nothing where it has no
    /// name.
    pub handler: String,
    /// Zero-based, where the address is written.
    pub row: u32,
}

/// The addresses that a file tells of, in the order they are written.
pub fn routes_in(language: &str, root: Node, contents: &[u8]) -> Vec<Route> {
    let read: fn(&mut Reader, Node) = match language {
        "go" => go::read,
        "java" => java::read,
        "javascript" | "typescript" | "tsx" => javascript::read,
        "proto" => read_proto,
        "python" => python::read,
        "rust" => rust::read,
        _ => return Vec::new(),
    };
    if !may_have_routes(language, contents) {
        return Vec::new();
    }
    let mut reader = Reader {
        contents,
        constants: HashMap::new(),
        taken_in: HashMap::new(),
        found: HashMap::new(),
        routes: Vec::new(),
        is_of_a_server: OnceCell::new(),
    };
    reader.read_constants(root, MOST_LEVELS_TO_A_CONSTANT);
    for _ in 0..MOST_READINGS {
        reader.routes.clear();
        reader.found.clear();
        read(&mut reader, root);
        if reader.found == reader.taken_in {
            break;
        }
        reader.taken_in = std::mem::take(&mut reader.found);
    }
    let mut routes = reader.routes;
    routes.sort_by_key(|route| route.row);
    routes.dedup();
    routes
}

/// The same for text that is not parsed yet.
pub fn routes_in_text(language: &str, text: &str) -> Vec<Route> {
    let Some(grammar) = crate::languages::grammar_parsing(language) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return Vec::new();
    }
    crate::languages::parsed(&mut parser, language, text.as_bytes())
        .map(|tree| routes_in(language, tree.root_node(), text.as_bytes()))
        .unwrap_or_default()
}

/// A router may be taken in by another one below the place where its addresses are, and that
/// one by a third.
const MOST_READINGS: usize = 4;

/// From the root of a Java file to a field of a class in it.
const MOST_LEVELS_TO_A_CONSTANT: usize = 6;

/// Most files have none, which is told without going through their trees.
pub fn may_have_routes(language: &str, contents: &[u8]) -> bool {
    macro_rules! says {
        ($pattern:expr) => {{
            static PATTERN: LazyLock<Option<Regex>> =
                LazyLock::new(|| Regex::new($pattern).log_err());
            PATTERN
                .as_ref()
                .is_some_and(|pattern| pattern.is_match(contents))
        }};
    }
    match language {
        "go" => says!(
            r#"(?-u)\.\s*(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|Any|Handle|HandleFunc|HandlerFunc|Match)\(|"[^"\n]*/(?:chi|fiber|[\w-]*mux|[\w-]*router)(?:/v\d+)?""#
        ),
        "java" => says!(r"(?-u)@(?:\w+Mapping|Path|GET|POST|PUT|PATCH|DELETE)\b"),
        "proto" => says!(r"(?-u)google\.api\.http"),
        "python" => says!(
            r"(?-u)@[\w.]+\.(?:get|post|put|patch|delete|head|options|route|api_route|view|websocket|websocket_route)\(|\.add_(?:get|post|put|patch|delete|head|route|view|api_route|url_rule)\(|\bweb\.(?:get|post|put|patch|delete|head|view)\(|\b(?:WebSocket)?Route\(|\bdjango\.(?:urls|conf\.urls)\b"
        ),
        "rust" => says!(
            r"(?-u)\.route\(|\bweb::resource\(|#\[(?:\w+::)*(?:get|post|put|patch|delete|head|options|route)\("
        ),
        _ => says!(
            r#"(?-u)\.(?:get|post|put|patch|delete|head|options|all)\(\s*(?:["'`]/|`|[A-Z])|\.route\(|@(?:Get|Post|Put|Patch|Delete|All)\("#
        ),
    }
}

struct Reader<'a> {
    contents: &'a [u8],
    constants: HashMap<String, String>,
    /// What stands before the addresses of a router that another one takes in, by the name of
    /// the router or of the function that makes it. Nothing where two are taken in by one name.
    taken_in: HashMap<String, Option<String>>,
    /// The same as this reading has found it, for the next one.
    found: HashMap<String, Option<String>>,
    routes: Vec<Route>,
    /// Asked for once: it takes a look through the whole text.
    is_of_a_server: OnceCell<bool>,
}

/// One call of `router.route("/x").get(show)`.
struct Link<'tree, 'a> {
    name: &'a str,
    arguments: Vec<Node<'tree>>,
}

struct Chain<'tree, 'a> {
    /// What the first of them is called of: `router`.
    base: Option<Node<'tree>>,
    links: Vec<Link<'tree, 'a>>,
}

/// What stands before the addresses of the routers that are known at some place.
#[derive(Clone, Default)]
struct Scope {
    by_name: HashMap<String, String>,
    /// That of all others.
    around: String,
}

impl Scope {
    fn around(prefix: String) -> Self {
        Self {
            by_name: HashMap::new(),
            around: prefix,
        }
    }

    fn before(&self, router: &str) -> &str {
        self.by_name.get(router).unwrap_or(&self.around)
    }
}

impl<'a> Reader<'a> {
    fn text(&self, node: Node) -> &'a str {
        node.utf8_text(self.contents).unwrap_or_default()
    }

    fn tell(&mut self, at: Node, method: &str, path: String, handler: String) {
        self.routes.push(Route {
            method: method.to_uppercase(),
            path,
            handler,
            row: at.start_position().row as u32,
        });
    }

    /// Remembers that the addresses of a router, or of the one that a function makes, come
    /// behind some other.
    fn take_in(&mut self, router: Node, prefix: &str) {
        let mut router = router;
        while is_a_call(router)
            && let Some(function) = router.child_by_field_name("function")
        {
            router = function;
        }
        if is_a_name(router) {
            self.take_in_by_name(last_part(self.text(router)), prefix);
        }
    }

    fn take_in_by_name(&mut self, name: &str, prefix: &str) {
        let known = self.found.get(name);
        let is_the_only_one = known.is_none_or(|known| known.as_deref() == Some(prefix));
        let prefix = is_the_only_one.then(|| prefix.to_string());
        self.found.insert(name.to_string(), prefix);
    }

    /// What stands before the addresses of a router, or of the one that a function makes.
    fn before(&self, name: &str) -> String {
        let known = self.taken_in.get(name).cloned().flatten();
        known.unwrap_or_default()
    }

    fn read_constants(&mut self, node: Node, levels: usize) {
        let (name, value) = match node.kind() {
            "const_spec" | "var_spec" | "const_item" | "static_item" | "variable_declarator" => {
                ("name", "value")
            }
            "assignment" => ("left", "right"),
            "block" | "statement_block" | "func_literal" => return,
            _ if levels == 0 => return,
            _ => {
                for child in named_children(node) {
                    self.read_constants(child, levels - 1);
                }
                return;
            }
        };
        let (Some(name), Some(value)) = (
            node.child_by_field_name(name),
            node.child_by_field_name(value),
        ) else {
            return;
        };
        let value = match value.kind() {
            "expression_list" => value.named_child(0),
            _ => Some(value),
        };
        if let Some(value) = value.and_then(|value| self.string(value)) {
            self.constants.insert(self.text(name).to_string(), value);
        }
    }

    /// What a string is when the program runs, with `{name}` for each part that the file does
    /// not tell. One at the beginning is left out: it is the address of the program itself.
    fn string(&self, node: Node) -> Option<String> {
        let mut parts = Vec::new();
        self.parts_of(node, &mut parts);
        let mut text = String::new();
        let mut is_told = false;
        for part in parts {
            match part {
                Ok(told) => {
                    text.push_str(&told);
                    is_told = true;
                }
                Err(name) if is_told => {
                    text.push('{');
                    text.push_str(last_part(&name));
                    text.push('}');
                }
                Err(_) => {}
            }
        }
        is_told.then_some(text)
    }

    /// The path of a route, which is `{name}` where only a name is there that another file
    /// tells of.
    fn path(&self, node: Node) -> Option<String> {
        self.string(node).or_else(|| {
            let is_told_elsewhere = is_a_name(node) && !matches!(self.text(node), "nil" | "None");
            is_told_elsewhere.then(|| format!("{{{}}}", last_part(self.text(node))))
        })
    }

    /// The parts of a string, and the names of those that are not told.
    fn parts_of(&self, node: Node, parts: &mut Vec<Result<String, String>>) {
        match node.kind() {
            "interpreted_string_literal"
            | "raw_string_literal"
            | "string_literal"
            | "string"
            | "template_string" => {
                let mut are_parts = false;
                for child in named_children(node) {
                    match child.kind() {
                        "interpolation" | "template_substitution" => {
                            are_parts = true;
                            match child.named_child(0) {
                                Some(inner) => self.parts_of(inner, parts),
                                None => parts.push(Err(String::new())),
                            }
                        }
                        "string_start" | "string_end" => {}
                        _ => {
                            are_parts = true;
                            parts.push(Ok(self.text(child).to_string()));
                        }
                    }
                }
                if !are_parts {
                    parts.push(Ok(without_quotes(self.text(node)).to_string()));
                }
            }
            "concatenated_string" => {
                for child in named_children(node) {
                    self.parts_of(child, parts);
                }
            }
            "binary_expression" | "binary_operator" => {
                for side in ["left", "right"] {
                    if let Some(side) = node.child_by_field_name(side) {
                        self.parts_of(side, parts);
                    }
                }
            }
            "parenthesized_expression" | "expression_list" => {
                if let Some(inner) = node.named_child(0) {
                    self.parts_of(inner, parts);
                }
            }
            _ if is_a_name(node) => {
                let name = self.text(node);
                parts.push(match self.constants.get(last_part(name)) {
                    Some(value) => Ok(value.clone()),
                    None => Err(name.to_string()),
                });
            }
            _ => parts.push(Err("…".to_string())),
        }
    }

    /// The strings of a list, such as `[]string{"GET", "POST"}` or `methods=["GET"]`.
    fn strings_in(&self, node: Node) -> Vec<String> {
        if let Some(text) = self.string(node).filter(|_| node.kind().contains("string")) {
            return vec![text];
        }
        named_children(node)
            .into_iter()
            .flat_map(|child| self.strings_in(child))
            .collect()
    }

    fn chain<'tree>(&self, call: Node<'tree>) -> Chain<'tree, 'a> {
        let mut links = Vec::new();
        let mut call = call;
        let base = loop {
            let arguments = call.child_by_field_name("arguments");
            let arguments = arguments.map(named_children).unwrap_or_default();
            let Some(function) = call.child_by_field_name("function") else {
                break None;
            };
            let Some((of, name)) = member(function) else {
                if is_a_name(function) {
                    let name = self.text(function);
                    links.push(Link { name, arguments });
                }
                break None;
            };
            let name = self.text(name);
            links.push(Link { name, arguments });
            match is_a_call(of) {
                true => call = of,
                false => break Some(of),
            }
        };
        links.reverse();
        Chain { base, links }
    }

    /// The function that answers. One that is given to others, as in `authorized(users.Get)`,
    /// is the one that is meant.
    fn handler(&self, node: Node) -> String {
        if is_a_name(node) {
            return without_spaces(self.text(node));
        }
        if !is_a_call(node) {
            let inner = match node.kind() {
                "array" => node.named_child(node.named_child_count().saturating_sub(1) as u32),
                "unary_expression"
                | "parenthesized_expression"
                | "await_expression"
                | "as_expression" => node.named_child(0),
                _ => None,
            };
            return inner.map(|inner| self.handler(inner)).unwrap_or_default();
        }
        let Some(function) = node.child_by_field_name("function") else {
            return String::new();
        };
        if let Some((of, name)) = member(function)
            && matches!(self.text(name), "bind" | "as_view")
        {
            return self.handler(of);
        }
        let arguments = node.child_by_field_name("arguments");
        let arguments = arguments.map(named_children).unwrap_or_default();
        let given = arguments.into_iter().rev().find(|argument| {
            is_a_name(*argument) || is_a_call(*argument) || is_nameless(*argument)
        });
        match given {
            Some(given) if is_nameless(given) => String::new(),
            Some(given) => self.handler(given),
            None => without_spaces(self.text(function)),
        }
    }
}

fn read_proto(reader: &mut Reader, node: Node) {
    static ANNOTATION: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(r#"\b(get|put|post|delete|patch)\s*:\s*"([^"]+)""#).log_err()
    });
    if node.kind() != "rpc" {
        for child in named_children(node) {
            read_proto(reader, child);
        }
        return;
    }
    let name = named_children(node)
        .into_iter()
        .find(|child| child.kind() == "rpc_name");
    let handler = name.map(|name| reader.text(name)).unwrap_or_default();
    let Some(annotation) = ANNOTATION.as_ref() else {
        return;
    };
    let text = reader.text(node);
    for found in annotation.captures_iter(text) {
        let (Some(whole), Some(method), Some(path)) = (found.get(0), found.get(1), found.get(2))
        else {
            continue;
        };
        let rows_above = text[..whole.start()].matches('\n').count();
        reader.routes.push(Route {
            method: method.as_str().to_uppercase(),
            path: joined("", path.as_str()),
            handler: handler.to_string(),
            row: (node.start_position().row + rows_above) as u32,
        });
    }
}

fn named_children(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.kind().contains("comment"))
        .collect()
}

fn is_a_call(node: Node) -> bool {
    matches!(node.kind(), "call_expression" | "call")
}

fn is_a_name(node: Node) -> bool {
    matches!(
        node.kind(),
        "identifier" | "scoped_identifier" | "field_access" | "dotted_name" | "type_identifier"
    ) || member(node).is_some()
}

/// A function that is written where it is used.
fn is_nameless(node: Node) -> bool {
    matches!(
        node.kind(),
        "func_literal"
            | "arrow_function"
            | "function_expression"
            | "function"
            | "closure_expression"
            | "lambda"
    )
}

/// `users` and `Get` of `users.Get`.
fn member(node: Node) -> Option<(Node, Node)> {
    let (of, name) = match node.kind() {
        "selector_expression" => ("operand", "field"),
        "field_expression" => ("value", "field"),
        "member_expression" => ("object", "property"),
        "attribute" => ("object", "attribute"),
        "scoped_identifier" => ("path", "name"),
        _ => return None,
    };
    Some((
        node.child_by_field_name(of)?,
        node.child_by_field_name(name)?,
    ))
}

/// Where the function is declared that answers at an address which a file tells of. Nothing if
/// it has no name there, or is of a library.
pub fn handler_of(store: &Symbols, path: &str, route: &Route) -> Result<Option<Definition>> {
    let name = last_part(&route.handler);
    let Some(language) = store.language_of(path)?.filter(|_| !name.is_empty()) else {
        return Ok(None);
    };
    let languages: &[&str] = match language.as_str() {
        // What a file of this kind describes is written in another language.
        "proto" => &[
            "go",
            "java",
            "python",
            "rust",
            "typescript",
            "cpp",
            "csharp",
        ],
        language => &[language],
    };
    let mut found = Vec::new();
    for language in languages {
        found = store.every_declaration(language, name, MOST_DECLARATIONS)?;
        found.retain(|one| !tests_of::is_a_test_file(&one.language, &one.path));
        if !found.is_empty() {
            break;
        }
    }
    let of_what = route
        .handler
        .trim_end_matches(name)
        .trim_end_matches(['.', ':']);
    let of_what = last_part(of_what).to_lowercase();
    let belongs = |one: &Definition| {
        let is_called_so = |name: &str| name.to_lowercase() == of_what;
        let mut parts = one.path.split(['/', '.']);
        !of_what.is_empty()
            && (one.owner.as_deref().is_some_and(is_called_so) || parts.any(is_called_so))
    };
    Ok(found.into_iter().min_by_key(|one| {
        let is_a_function = one.kind.contains("function")
            || (one.kind.starts_with("method") && !one.kind.ends_with("_elem"));
        (
            !is_a_function,
            is_generated(&one.path),
            !belongs(one),
            Reverse(tests_of::nearness(path, &one.path)),
            one.path.clone(),
        )
    }))
}

/// A name that is declared more often says nothing of which one is meant.
const MOST_DECLARATIONS: usize = 200;

/// Whether a program has written the file. What it wrote for an address calls the function that
/// somebody wrote by hand, which has the same name.
fn is_generated(path: &str) -> bool {
    let (directories, file) = path.rsplit_once('/').unwrap_or(("", path));
    let mut directories = directories.split('/');
    [
        ".gen.",
        "_gen.",
        ".pb.",
        "_pb2",
        ".generated.",
        "_generated.",
    ]
    .into_iter()
    .any(|mark| file.contains(mark))
        || directories.any(|one| matches!(one, "gen" | "generated" | "mock" | "mocks"))
}

/// `Get` of `users.Get`.
pub fn last_part(name: &str) -> &str {
    name.rsplit(['.', ':']).next().unwrap_or(name).trim()
}

fn without_spaces(text: &str) -> String {
    text.split_whitespace().collect()
}

fn without_quotes(text: &str) -> &str {
    let text = text.trim_start_matches(['r', 'b', 'f', 'u', 'R', 'B', 'F', 'U', '#']);
    text.trim_end_matches('#').trim_matches(['"', '\'', '`'])
}

fn is_a_method(word: &str) -> bool {
    const METHODS: &[&str] = &[
        "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "CONNECT",
    ];
    METHODS.contains(&word)
}

/// `/api/users` of `/api/` and `users`, without the patterns that say what fits a part.
fn joined(before: &str, path: &str) -> String {
    let before = before.trim_end_matches('/');
    let path = without_patterns(path);
    let path = path.trim_start_matches('/');
    let mut whole = match (before.is_empty(), path.is_empty()) {
        (true, true) => "/".to_string(),
        (false, true) => before.to_string(),
        _ => format!("{before}/{path}"),
    };
    if !whole.starts_with('/') {
        whole.insert(0, '/');
    }
    if whole.len() > 1 && whole.ends_with('/') {
        whole.pop();
    }
    whole
}

/// `{id}` of `{id:[0-9]{4}}`, and `{rest...}` where the pattern takes in several parts.
fn without_patterns(path: &str) -> String {
    let mut plain = String::with_capacity(path.len());
    let mut depth = 0;
    let mut pattern: Option<String> = None;
    for letter in path.chars() {
        match letter {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        match &mut pattern {
            Some(told) if depth > 0 => told.push(letter),
            Some(told) => {
                if matches!(told.as_str(), ".*" | ".+" | "path" | "*") {
                    plain.push_str("...");
                }
                plain.push('}');
                pattern = None;
            }
            None if letter == ':' && depth == 1 => pattern = Some(String::new()),
            None => plain.push(letter),
        }
    }
    plain
}

/// An address that somebody has, to be found among the routes: `GET https://shop.example/api/users/42?page=2`,
/// or less of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    method: Option<String>,
    parts: Vec<String>,
}

/// How far a route is from an address, the nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Distance {
    /// The parts before it that the route does not tell of. Another file may.
    before: usize,
    /// The parts that would fit any other text just as well.
    loose: usize,
    is_of_any_method: bool,
}

impl Distance {
    pub fn as_number(self) -> usize {
        let Self {
            before,
            loose,
            is_of_any_method,
        } = self;
        before * 100 + loose * 2 + usize::from(is_of_any_method)
    }
}

impl Address {
    /// Nothing if the text is no address but words to look for.
    pub fn of(text: &str) -> Option<Self> {
        let text = text.trim();
        let (method, text) = match text.split_once(char::is_whitespace) {
            Some((word, rest)) if is_a_method(&word.to_uppercase()) => {
                (Some(word.to_uppercase()), rest.trim_start())
            }
            Some(_) => return None,
            None => (None, text),
        };
        let path = path_of(text)?;
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let parts = path.split('/').filter(|part| !part.is_empty());
        Some(Self {
            method,
            parts: parts.map(str::to_string).collect(),
        })
    }

    pub fn path(&self) -> String {
        format!("/{}", self.parts.join("/"))
    }

    pub fn with_method(mut self, method: &str) -> Self {
        self.method = Some(method.to_uppercase());
        self
    }

    /// Whether it was written for this very route. `/users/me` fits `/users/{id}` as well as
    /// `/users/42` does, but there may be a route of that name.
    pub fn is_an_example_of(&self, route: &Route) -> bool {
        let Some(distance) = self.distance_to(route) else {
            return false;
        };
        let told = route.path.split('/').filter(|one| !one.is_empty());
        let parts = self.parts.iter().skip(distance.before);
        parts.zip(told).all(|(part, told)| {
            !takes_any(told)
                || takes_any(part)
                || part.contains(|letter: char| letter.is_ascii_digit())
        })
    }

    pub fn distance_to(&self, route: &Route) -> Option<Distance> {
        let is_of_any_method = route.method.is_empty();
        if let Some(method) = &self.method
            && !is_of_any_method
            && *method != route.method
        {
            return None;
        }
        let told: Vec<&str> = route
            .path
            .split('/')
            .filter(|one| !one.is_empty())
            .collect();
        let (told, takes_the_rest) = match told.split_last() {
            Some((last, others)) if takes_several(last) => (others, true),
            _ => (told.as_slice(), false),
        };
        let most_before = self.parts.len().checked_sub(told.len())?;
        let befores = match takes_the_rest {
            true => 0..=most_before,
            false => most_before..=most_before,
        };
        befores.into_iter().find_map(|before| {
            let mut loose = usize::from(takes_the_rest);
            for (part, told) in self.parts[before..].iter().zip(told) {
                if !fits(part, told) {
                    return None;
                }
                loose += usize::from(takes_any(told));
            }
            // Something of it has to be the same, or it would fit every other address too.
            let is_told = loose < told.len() || before == 0;
            is_told.then_some(Distance {
                before,
                loose,
                is_of_any_method,
            })
        })
    }
}

/// What stands behind the program in an address: `/users` of `https://shop.example/users`, of
/// `localhost:8080/users`, of `{{server}}/users`, and of itself.
fn path_of(text: &str) -> Option<&str> {
    let behind = |text: &str| text.find('/').unwrap_or(text.len());
    if text.starts_with('/') {
        return Some(text);
    }
    if let Some((scheme, rest)) = text.split_once("://") {
        let is_a_scheme = scheme.chars().all(|letter| letter.is_ascii_alphanumeric());
        return is_a_scheme.then(|| &rest[behind(rest)..]);
    }
    if text.starts_with("{{") {
        let (_, rest) = text.split_once("}}")?;
        return Some(&rest[behind(rest)..]);
    }
    let host = &text[..behind(text)];
    let has_a_port = host.rsplit_once(':').is_some_and(|(name, port)| {
        !name.is_empty() && !port.is_empty() && port.chars().all(|digit| digit.is_ascii_digit())
    });
    (has_a_port || host == "localhost").then(|| &text[host.len()..])
}

/// Whether a part of an address may stand where a part of a route does.
fn fits(part: &str, told: &str) -> bool {
    if !takes_any(told) {
        return part == told;
    }
    // `{name}.json` takes `list.json`, and not `list.txt`.
    let (Some(from), Some(to)) = (told.find(['{', '<']), told.rfind(['}', '>'])) else {
        return true;
    };
    let before = told.get(..from).unwrap_or_default();
    let after = told.get(to + 1..).unwrap_or_default();
    let inside = part
        .strip_prefix(before)
        .and_then(|part| part.strip_suffix(after));
    inside.is_some_and(|inside| !inside.is_empty())
}

/// `{id}`, `:id`, `<int:id>`, and what has such a thing in it, as `{name}.json`.
fn takes_any(part: &str) -> bool {
    part.starts_with(':') || part.contains(['{', '<', '*', '('])
}

/// `*`, `*rest`, `{rest...}`, `{*rest}` or `<path:rest>`.
fn takes_several(part: &str) -> bool {
    part.starts_with('*')
        || part.ends_with("...}")
        || part.starts_with("{*")
        || part.starts_with("<path:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(address: &str, routes: &[(&str, &str)]) -> Vec<String> {
        let address = Address::of(address).expect("an address");
        let routes = routes.iter().map(|(method, path)| Route {
            method: method.to_string(),
            path: path.to_string(),
            handler: String::new(),
            row: 0,
        });
        let mut found: Vec<_> = routes
            .filter_map(|route| Some((address.distance_to(&route)?, route)))
            .collect();
        found.sort_by_key(|(distance, _)| *distance);
        let told = found
            .into_iter()
            .map(|(_, route)| format!("{} {}", route.method, route.path));
        told.collect()
    }

    #[test]
    fn an_address_leads_to_its_route() {
        let routes = [
            ("GET", "/api/users/{id}"),
            ("GET", "/api/users/me"),
            ("DELETE", "/api/users/:id"),
            ("GET", "/users/<int:id>"),
            ("GET", "/{id}"),
            ("", "/static/*"),
            ("GET", "/api/users"),
            ("GET", "/api/users/{id}/orders"),
        ];
        let by_id = ["GET /api/users/{id}", "GET /users/<int:id>"];
        for address in [
            "GET /api/users/42",
            "get https://shop.example:8080/api/users/42?page=2#top",
            "GET {{server}}/api/users/42/",
            "GET localhost:8080/api/users/42",
            "GET localhost/api/users/42",
        ] {
            assert_eq!(found(address, &routes), by_id, "{address}");
        }
        // Any method will do when none is told, and the word itself is nearer than a part that
        // takes any.
        assert_eq!(
            found("/api/users/me", &routes),
            [
                "GET /api/users/me",
                "GET /api/users/{id}",
                "DELETE /api/users/:id",
                "GET /users/<int:id>"
            ]
        );
        // Another file may put something before the address of a router.
        assert_eq!(found("/shop/v2/api/users", &routes), ["GET /api/users"]);
        assert_eq!(found("/static/css/shop.css", &routes), [" /static/*"]);
        assert_eq!(found("/42", &routes), ["GET /{id}"]);
        assert_eq!(found("/orders/42", &routes), Vec::<String>::new());
        let files = [("GET", "/files/{name}.json"), ("GET", "/files/{name}.txt")];
        assert_eq!(found("/files/list.txt", &files), ["GET /files/{name}.txt"]);
        assert_eq!(found("https://shop.example", &[("GET", "/")]), ["GET /"]);
    }

    #[test]
    fn a_word_may_be_that_of_another_route() {
        let route = Route {
            method: "GET".to_string(),
            path: "/users/{id}/orders".to_string(),
            handler: String::new(),
            row: 0,
        };
        for (address, is_an_example) in [
            ("https://shop.example/v1/users/42/orders", true),
            ("/users/:id/orders", true),
            ("/users/{{user}}/orders", true),
            ("/users/me/orders", false),
            ("/users/42", false),
        ] {
            let address = Address::of(address).expect("an address");
            assert_eq!(
                address.is_an_example_of(&route),
                is_an_example,
                "{address:?}"
            );
        }
    }

    #[test]
    fn words_are_no_address() {
        for text in [
            "users",
            "GET users",
            "users/42",
            "load users",
            "a://",
            "key: value",
        ] {
            let address = Address::of(text);
            let is_empty = address.is_none_or(|address| address.parts.is_empty());
            assert!(is_empty, "{text}");
        }
    }

    #[test]
    fn two_parts_of_an_address_are_joined() {
        for (before, path, whole) in [
            ("", "", "/"),
            ("", "users/", "/users"),
            ("/api/", "/users", "/api/users"),
            ("api", "", "/api"),
            ("/api", "/", "/api"),
            ("", "/users/{id:[0-9]{4}}/orders", "/users/{id}/orders"),
            ("", "/files/{path:.*}", "/files/{path...}"),
            ("", "/files/{name:path}", "/files/{name...}"),
        ] {
            assert_eq!(joined(before, path), whole);
        }
    }

    #[test]
    fn the_annotations_of_a_proto_file_are_read() {
        let text = r#"
syntax = "proto3";
package shop.v1;
import "google/api/annotations.proto";

service Shelf {
  rpc GetItem(GetItemRequest) returns (Item) {
    option (google.api.http) = {
      get: "/v1/items/{id}"
    };
  }
  rpc AddItem(AddItemRequest) returns (Item) {
    option (google.api.http) = { post: "/v1/items" body: "*" };
  }
  rpc Quiet(GetItemRequest) returns (Item);
}
"#;
        assert_eq!(
            told_by("proto", text),
            [
                "8: GET /v1/items/{id} -> GetItem",
                "12: POST /v1/items -> AddItem"
            ]
        );
    }

    #[test]
    fn the_function_that_answers_is_the_one_that_somebody_wrote() {
        let store = Symbols::open_in_memory().expect("a store");
        let declared =
            |name: &str, path: &str, kind: &str, line: u32, owner: Option<&str>| Definition {
                path: path.to_string(),
                name: name.to_string(),
                kind: kind.to_string(),
                line,
                language: "go".to_string(),
                standing: Default::default(),
                owner: owner.map(str::to_string),
                signature: Default::default(),
            };
        let generated = "internal/gen/api/server.gen.go";
        for (path, declarations) in [
            (
                generated,
                vec![
                    declared(
                        "GetItem",
                        generated,
                        "method_elem",
                        9,
                        Some("ServerInterface"),
                    ),
                    declared(
                        "GetItem",
                        generated,
                        "method_declaration",
                        30,
                        Some("Wrapper"),
                    ),
                ],
            ),
            (
                "internal/items/items.go",
                vec![
                    declared(
                        "GetItem",
                        "internal/items/items.go",
                        "method_declaration",
                        7,
                        Some("Items"),
                    ),
                    declared(
                        "Get",
                        "internal/items/items.go",
                        "method_declaration",
                        20,
                        Some("Items"),
                    ),
                ],
            ),
            (
                "internal/orders/orders.go",
                vec![declared(
                    "Get",
                    "internal/orders/orders.go",
                    "method_declaration",
                    5,
                    Some("Orders"),
                )],
            ),
            (
                "internal/items/items_test.go",
                vec![declared(
                    "Fake",
                    "internal/items/items_test.go",
                    "function_declaration",
                    3,
                    None,
                )],
            ),
        ] {
            store.record(path, &declarations).expect("recorded");
            let facts = crate::symbols::FileFacts {
                language: Some("go".to_string()),
                ..Default::default()
            };
            store.record_facts(path, &facts).expect("recorded");
        }
        let of = |handler: &str, path: &str| {
            let route = Route {
                method: "GET".to_string(),
                path: "/items/{id}".to_string(),
                handler: handler.to_string(),
                row: 0,
            };
            let found = handler_of(&store, path, &route).expect("an answer");
            found.map(|one| format!("{}:{}", one.path, one.line))
        };
        let by_hand = Some("internal/items/items.go:7".to_string());
        assert_eq!(of("wrapper.GetItem", generated), by_hand);
        // Two have this name, and what stands before it tells them apart.
        let of_orders = Some("internal/orders/orders.go:5".to_string());
        assert_eq!(of("orders.Get", "internal/routes.go"), None, "not read yet");
        assert_eq!(of("orders.Get", "internal/items/items.go"), of_orders);
        assert_eq!(
            of("s.Get", "internal/items/items.go").as_deref(),
            Some("internal/items/items.go:20"),
            "the nearest"
        );
        for handler in ["", "Fake", "promhttp.Handler"] {
            assert_eq!(of(handler, "internal/items/items.go"), None, "{handler}");
        }
    }

    /// Each route as one line.
    pub(super) fn told_by(language: &str, text: &str) -> Vec<String> {
        let routes = routes_in_text(language, text).into_iter();
        let told = routes.map(|route| {
            let method = match route.method.as_str() {
                "" => "ANY",
                method => method,
            };
            format!(
                "{}: {method} {} -> {}",
                route.row, route.path, route.handler
            )
        });
        told.collect()
    }
}
