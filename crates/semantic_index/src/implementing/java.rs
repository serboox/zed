use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::Result;
use tree_sitter::Node;

use super::{
    BODY_ENDS, BODY_STARTS, BuiltOn, Change, Implementing, Import, Lacking, Member, Place, Source,
    Stubs, everything_in, is_inside, on_one_line, part_of_kind, parts_of,
};
use crate::meaning::{JavaTypes, Meant, OF_JAVA_LANG};
use crate::per_language;

/// How many types one class is followed through. Two that extend each other would lead on
/// for ever.
const MOST_TYPES: usize = 1000;

/// An interface may ask for these again, and every class has them.
const OF_EVERY_CLASS: &[(&str, &[&str])] = &[
    ("equals", &["Object"]),
    ("hashCode", &[]),
    ("toString", &[]),
];

const OF_EVERY_ENUM: &[&str] = &[
    "compareTo",
    "describeConstable",
    "getDeclaringClass",
    "name",
    "ordinal",
];

const TYPES: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];

/// A part of a written type, for it to be written again in another file.
#[derive(Debug, Clone)]
enum Piece {
    Text(String),
    /// The outermost name of a type and the path that is declared at, which is empty where
    /// nothing says it.
    Type {
        name: String,
        path: String,
    },
}

/// What stands for a type parameter.
#[derive(Debug, Clone)]
struct Argument {
    written: Vec<Piece>,
    erased: String,
}

type Arguments = HashMap<String, Argument>;

/// What tells one method of a class from another: its name and the types it takes.
type Key = (String, Vec<String>);

struct Method {
    key: Key,
    is_abstract: bool,
    is_of_a_class: bool,
    declared: (PathBuf, usize),
    access: &'static str,
    type_parameters: Vec<Piece>,
    gives: Vec<Piece>,
    parameters: Vec<(Vec<Piece>, String)>,
    throws: Vec<Vec<Piece>>,
}

impl Method {
    fn gives_an_object(&self) -> bool {
        match self.gives.as_slice() {
            [Piece::Text(name)] | [Piece::Type { name, .. }] => name.trim() == "Object",
            _ => false,
        }
    }
}

#[derive(Clone)]
struct Declared {
    source: Rc<Source>,
    name: String,
    line: u32,
}

pub(super) fn lacking_at(
    asked: &Implementing,
    at: usize,
    of: Option<&str>,
) -> Result<Option<Lacking>> {
    let source = asked.open_source();
    let Some(class) = class_around(&source, at) else {
        return Ok(None);
    };
    let Some(body) = body_of(class) else {
        return Ok(None);
    };
    let named = built_on(&source, class);
    if named.is_empty() {
        return Ok(None);
    }

    let walk = Walk {
        asked,
        known: RefCell::default(),
        gone_through: RefCell::default(),
        overridden: RefCell::default(),
        left: Cell::new(MOST_TYPES),
    };
    let mut from_above: Vec<(String, Option<Vec<Method>>)> = Vec::new();
    for one in named {
        let name = last_name(&source, one).to_string();
        let methods = walk.methods_of(&source, one, &Arguments::new())?;
        from_above.push((name, methods));
    }

    let own = written_in(&source, class, body);
    let overridden = walk.overridden.borrow();
    let by_a_superclass: HashSet<&Key> = from_above
        .iter()
        .flat_map(|(_, methods)| methods.iter().flatten())
        .filter(|method| method.is_of_a_class && !method.is_abstract)
        .map(|method| &method.key)
        .collect();
    let is_lacking = |method: &Method| {
        let (name, takes) = &method.key;
        let is_of_every_class = !method.is_of_a_class
            && OF_EVERY_CLASS
                .iter()
                .any(|(known, taken)| known == name && taken == takes);
        method.is_abstract
            && !own.contains(&method.key)
            && !overridden.contains(&method.declared)
            && !by_a_superclass.contains(&method.key)
            && !is_of_every_class
            && !(class.kind() == "enum_declaration" && OF_EVERY_ENUM.contains(&name.as_str()))
    };

    let built_on = from_above
        .iter()
        .map(|(name, methods)| BuiltOn {
            name: name.clone(),
            lacks: methods.as_ref().map(|methods| {
                let lacking: HashSet<&Key> = methods
                    .iter()
                    .filter(|method| is_lacking(method))
                    .map(|method| &method.key)
                    .collect();
                lacking.len()
            }),
        })
        .collect();

    let mut seen = Seen::from(&walk, &source, class);
    let mut taken: HashSet<&Key> = HashSet::new();
    let mut members = Vec::new();
    let lacking: Vec<&Method> = from_above
        .iter()
        .filter(|(name, _)| of.is_none_or(|of| of == name))
        .flat_map(|(_, methods)| methods.iter().flatten())
        .filter(|method| is_lacking(method))
        .collect();
    for method in &lacking {
        if taken.insert(&method.key) {
            // Two interfaces may differ in what the method gives, and an `Object` is what
            // any other answer is as well.
            let method = lacking
                .iter()
                .filter(|other| other.key == method.key)
                .find(|other| !other.gives_an_object())
                .unwrap_or(method);
            members.push(Member {
                text: seen.stub_of(method)?,
                is_a_line: false,
            });
        }
    }
    let count = members.len();
    let stubs = place_in(&source, class, body, asked.indentation).and_then(|(place, ending)| {
        let (change, first_body) = place.filled_with(&members)?;
        Some(put_together(ending, change, first_body, seen.imports))
    });
    Ok(Some(Lacking {
        built_on,
        count,
        are_methods: true,
        stubs,
    }))
}

fn put_together(
    ending: Option<Change>,
    change: Change,
    first_body: Range<usize>,
    imports: Vec<Import>,
) -> Stubs {
    let changes: Vec<Change> = ending.into_iter().chain([change]).collect();
    Stubs {
        first_body: (changes.len() - 1, first_body),
        changes,
        imports,
    }
}

/// The class with a body that is right around a place: nothing a class holds is between
/// the two.
fn class_around<'tree>(source: &'tree Source, at: usize) -> Option<Node<'tree>> {
    let mut node = source.tree.root_node().descendant_for_byte_range(at, at)?;
    loop {
        match node.kind() {
            "class_declaration" | "enum_declaration" | "record_declaration" => return Some(node),
            "object_creation_expression" if part_of_kind(node, "class_body").is_some() => {
                return Some(node);
            }
            "interface_declaration"
            | "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration"
            | "field_declaration"
            | "static_initializer"
            | "enum_constant"
            | "block"
                if is_inside(node, at) =>
            {
                return None;
            }
            _ => node = node.parent()?,
        }
    }
}

fn body_of(class: Node) -> Option<Node> {
    class
        .child_by_field_name("body")
        .or_else(|| part_of_kind(class, "class_body"))
}

/// The types a declaration names as what it is built on, a class before the interfaces.
fn built_on<'tree>(source: &Source, declaration: Node<'tree>) -> Vec<Node<'tree>> {
    if declaration.kind() == "object_creation_expression" {
        let made = declaration.child_by_field_name("type");
        return made
            .map(|made| said_by_the_variable(source, declaration, made).unwrap_or(made))
            .into_iter()
            .collect();
    }
    let extended = declaration
        .child_by_field_name("superclass")
        .and_then(|superclass| parts_of(superclass).last());
    let listed = ["super_interfaces", "extends_interfaces"]
        .into_iter()
        .filter_map(|kind| part_of_kind(declaration, kind))
        .filter_map(|listing| part_of_kind(listing, "type_list"))
        .flat_map(parts_of);
    extended.into_iter().chain(listed).collect()
}

/// The type of the variable that holds a `new Comparator<>() {}`, which leaves its own
/// arguments out.
fn said_by_the_variable<'tree>(
    source: &Source,
    creation: Node<'tree>,
    made: Node<'tree>,
) -> Option<Node<'tree>> {
    let is_left_out = part_of_kind(made, "type_arguments")
        .is_some_and(|arguments| parts_of(arguments).next().is_none());
    let declarator = creation
        .parent()
        .filter(|parent| parent.kind() == "variable_declarator")?;
    declarator
        .parent()?
        .child_by_field_name("type")
        .filter(|written| is_left_out && last_name(source, *written) == last_name(source, made))
}

/// `Entry` of `java.util.Map.Entry<K, V>`.
fn last_name<'source>(source: &'source Source, written: Node) -> &'source str {
    match written.kind() {
        "generic_type" => parts_of(written)
            .next()
            .map_or("", |named| last_name(source, named)),
        "annotated_type" | "scoped_type_identifier" => parts_of(written)
            .last()
            .map_or("", |named| last_name(source, named)),
        _ => source.text_of(written),
    }
}

fn is_a_type(node: Node) -> bool {
    per_language::declares_a_type("java", node.kind())
}

fn name_of<'source>(source: &'source Source, declaration: Node) -> &'source str {
    declaration
        .child_by_field_name("name")
        .map_or("", |name| source.text_of(name))
}

/// The members of a type, those of an enum that follow its constants.
fn members_in(body: Node) -> Vec<Node> {
    match part_of_kind(body, "enum_body_declarations") {
        Some(declarations) => parts_of(declarations).collect(),
        None => parts_of(body).collect(),
    }
}

fn modifiers_of<'tree>(node: Node<'tree>) -> Vec<&'tree str> {
    part_of_kind(node, "modifiers")
        .map(|modifiers| {
            everything_in(modifiers)
                .into_iter()
                .map(|modifier| modifier.kind())
                .collect()
        })
        .unwrap_or_default()
}

fn dimensions_of(source: &Source, node: Node) -> usize {
    node.child_by_field_name("dimensions")
        .map_or(0, |dimensions| {
            source.text_of(dimensions).matches('[').count()
        })
}

/// The names of the type parameters a declaration has.
fn type_parameters_of<'source>(source: &'source Source, declaration: Node) -> Vec<&'source str> {
    declaration
        .child_by_field_name("type_parameters")
        .into_iter()
        .flat_map(parts_of)
        .filter_map(|parameter| part_of_kind(parameter, "type_identifier"))
        .map(|name| source.text_of(name))
        .collect()
}

/// The first type that a parameter of a declaration has to extend.
fn bound_of<'tree>(source: &Source, declaration: Node<'tree>, name: &str) -> Option<Node<'tree>> {
    let parameters = declaration.child_by_field_name("type_parameters")?;
    let parameter = parts_of(parameters).find(|parameter| {
        part_of_kind(*parameter, "type_identifier")
            .is_some_and(|named| source.text_of(named) == name)
    })?;
    parts_of(part_of_kind(parameter, "type_bound")?).next()
}

/// The declaration around a place that has a type parameter of this name.
fn parameter_of<'tree>(source: &Source, node: Node<'tree>, name: &str) -> Option<Node<'tree>> {
    let mut current = node;
    while let Some(parent) = current.parent() {
        if type_parameters_of(source, parent).contains(&name) {
            return Some(parent);
        }
        current = parent;
    }
    None
}

/// What a type is to a compiler that tells overloads apart.
fn erased(source: &Source, node: Node, arguments: &Arguments) -> String {
    match node.kind() {
        "type_identifier" => {
            let name = source.text_of(node);
            match parameter_of(source, node, name) {
                Some(declaration) if is_a_type(declaration) => arguments
                    .get(name)
                    .map_or_else(|| name.to_string(), |argument| argument.erased.clone()),
                Some(method) => bound_of(source, method, name)
                    .filter(|bound| {
                        // A bound that is a parameter too has one of its own, and so on.
                        !type_parameters_of(source, method).contains(&source.text_of(*bound))
                    })
                    .map_or_else(
                        || "Object".to_string(),
                        |bound| erased(source, bound, arguments),
                    ),
                None => name.to_string(),
            }
        }
        "generic_type" => parts_of(node)
            .next()
            .map_or_else(String::new, |named| erased(source, named, arguments)),
        "annotated_type" => parts_of(node)
            .last()
            .map_or_else(String::new, |named| erased(source, named, arguments)),
        "array_type" => {
            let element = node
                .child_by_field_name("element")
                .map_or_else(String::new, |element| erased(source, element, arguments));
            element + &"[]".repeat(dimensions_of(source, node))
        }
        _ => last_name(source, node).to_string(),
    }
}

/// What a file says of its package and of what it imports.
struct Head {
    package: String,
    /// The types imported by name.
    imported: Vec<String>,
    /// The packages and the types that all is imported of.
    whole: Vec<String>,
}

impl Head {
    fn of(source: &Source) -> Self {
        let mut head = Self {
            package: String::new(),
            imported: Vec::new(),
            whole: Vec::new(),
        };
        for line in parts_of(source.tree.root_node()) {
            let path = || {
                parts_of(line)
                    .find(|part| matches!(part.kind(), "scoped_identifier" | "identifier"))
                    .map(|path| source.text_of(path).split_whitespace().collect::<String>())
                    .unwrap_or_default()
            };
            match line.kind() {
                "package_declaration" => head.package = path(),
                "import_declaration" => {
                    let is_static = everything_in(line)
                        .iter()
                        .any(|part| part.kind() == "static");
                    if is_static {
                        continue;
                    }
                    match part_of_kind(line, "asterisk") {
                        Some(_) => head.whole.push(path()),
                        None => head.imported.push(path()),
                    }
                }
                _ => {}
            }
        }
        head
    }

    fn imports(&self, name: &str) -> Option<&String> {
        self.imported.iter().find(|path| last_of(path) == name)
    }

    fn in_its_package(&self, name: &str) -> String {
        below(&self.package, name)
    }
}

fn last_of(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

fn below(path: &str, name: &str) -> String {
    match path.is_empty() {
        true => name.to_string(),
        false => format!("{path}.{name}"),
    }
}

/// Goes up through everything a class is built on.
struct Walk<'a> {
    asked: &'a Implementing<'a>,
    known: RefCell<HashMap<String, Option<Declared>>>,
    /// The paths of the types gone through. What one of them declares inside itself every
    /// type built on it sees without an import.
    gone_through: RefCell<HashSet<String>>,
    /// The methods that have another in their place further down.
    overridden: RefCell<HashSet<(PathBuf, usize)>>,
    left: Cell<usize>,
}

impl Walk<'_> {
    fn declared_at(&self, path: &str) -> Result<Option<Declared>> {
        if let Some(known) = self.known.borrow().get(path) {
            return Ok(known.clone());
        }
        let types = JavaTypes {
            store: self.asked.store,
            surroundings: self.asked.surroundings,
        };
        let found = match types.at_the_path(path)? {
            Meant::This(one) => self.asked.source_of(&one).map(|source| (source, one)),
            Meant::Outside { among, .. } => self.asked.found_abroad(among),
            Meant::CannotTell => None,
        };
        let declared = found.map(|(source, one)| Declared {
            source,
            name: one.name,
            line: one.line,
        });
        self.known
            .borrow_mut()
            .insert(path.to_string(), declared.clone());
        Ok(declared)
    }

    /// The path of the type a name means where `node` is written, or nothing where that is
    /// not known.
    fn path_of(&self, source: &Source, node: Node, name: &str) -> Result<String> {
        let head = Head::of(source);
        let mut around = Vec::new();
        let mut current = node;
        while let Some(parent) = current.parent() {
            if is_a_type(parent) {
                around.push(parent);
            }
            current = parent;
        }
        let mut path = head.package.clone();
        let mut nearest = None;
        for declaration in around.iter().rev() {
            path = below(&path, name_of(source, *declaration));
            if name_of(source, *declaration) == name {
                nearest = Some(path.clone());
            }
            let holds_it = declaration
                .child_by_field_name("body")
                .into_iter()
                .flat_map(members_in)
                .any(|member| is_a_type(member) && name_of(source, member) == name);
            if holds_it {
                nearest = Some(below(&path, name));
            }
        }
        if let Some(nearest) = nearest {
            return Ok(nearest);
        }
        if let Some(imported) = head.imports(name) {
            return Ok(imported.clone());
        }
        let beside = head.in_its_package(name);
        let is_in_the_file = parts_of(source.tree.root_node())
            .any(|declaration| is_a_type(declaration) && name_of(source, declaration) == name);
        if is_in_the_file {
            return Ok(beside);
        }
        // No package of the platform hides a type of `java.lang` behind one of its own.
        let is_of_the_language = OF_JAVA_LANG.contains(&name);
        let may_be_hidden = source.of_the_project.is_some();
        if (!is_of_the_language || may_be_hidden) && self.declared_at(&beside)?.is_some() {
            return Ok(beside);
        }
        if is_of_the_language {
            return Ok(below("java.lang", name));
        }
        for package in &head.whole {
            let path = below(package, name);
            if self.declared_at(&path)?.is_some() {
                return Ok(path);
            }
        }
        Ok(String::new())
    }

    /// A type as it is written, without its annotations, and with `arguments` in the place
    /// of the parameters of the types around it.
    fn written(
        &self,
        source: &Source,
        node: Node,
        arguments: &Arguments,
        into: &mut Vec<Piece>,
    ) -> Result<()> {
        if node.kind() == "type_identifier" {
            let name = source.text_of(node);
            let scope = node
                .parent()
                .filter(|parent| parent.kind() == "scoped_type_identifier");
            if scope.is_some_and(|scope| scope.named_child(0) != Some(node)) {
                into.push(Piece::Text(name.to_string()));
                return Ok(());
            }
            match parameter_of(source, node, name) {
                Some(declaration) => match arguments.get(name) {
                    Some(argument) if is_a_type(declaration) => {
                        into.extend(argument.written.iter().cloned());
                    }
                    _ => into.push(Piece::Text(name.to_string())),
                },
                // `java` of `java.util.List`.
                None if scope.is_some() && name.starts_with(char::is_lowercase) => {
                    into.push(Piece::Text(name.to_string()));
                }
                None => into.push(Piece::Type {
                    name: name.to_string(),
                    path: self.path_of(source, node, name)?,
                }),
            }
            return Ok(());
        }
        if node.child_count() == 0 {
            into.push(Piece::Text(source.text_of(node).to_string()));
            return Ok(());
        }
        let mut ended_at: Option<usize> = None;
        for part in everything_in(node) {
            if matches!(
                part.kind(),
                "marker_annotation" | "annotation" | "line_comment" | "block_comment"
            ) {
                continue;
            }
            if ended_at.is_some_and(|end| end < part.start_byte()) {
                into.push(Piece::Text(" ".to_string()));
            }
            self.written(source, part, arguments, into)?;
            ended_at = Some(part.end_byte());
        }
        Ok(())
    }

    /// Everything the type written at `node` has, its own and from above. `None` where it
    /// is not found.
    fn methods_of(
        &self,
        source: &Source,
        node: Node,
        arguments: &Arguments,
    ) -> Result<Option<Vec<Method>>> {
        let node = match node.kind() {
            "annotated_type" => parts_of(node).last().unwrap_or(node),
            _ => node,
        };
        let (named, given) = match node.kind() {
            "generic_type" => (
                parts_of(node).next().unwrap_or(node),
                part_of_kind(node, "type_arguments"),
            ),
            _ => (node, None),
        };
        let Some(path) = self.path_written(source, named)? else {
            return Ok(None);
        };
        let Some(declared) = self.declared_at(&path)? else {
            return Ok(None);
        };
        let Some(left) = self.left.get().checked_sub(1) else {
            return Ok(Some(Vec::new()));
        };
        self.left.set(left);
        let there = &declared.source;
        let Some(declaration) = there.declaration(TYPES, &declared.name, Some(declared.line))
        else {
            return Ok(None);
        };
        self.gone_through.borrow_mut().insert(path);

        let given: Vec<Node> = given.into_iter().flat_map(parts_of).collect();
        let mut handed_on = Arguments::new();
        let parameters = declaration
            .child_by_field_name("type_parameters")
            .into_iter()
            .flat_map(parts_of);
        for (at, parameter) in parameters.enumerate() {
            let Some(name) = part_of_kind(parameter, "type_identifier") else {
                continue;
            };
            let argument = match given.get(at) {
                Some(given) => {
                    let mut written = Vec::new();
                    self.written(source, *given, arguments, &mut written)?;
                    Argument {
                        written,
                        erased: erased(source, *given, arguments),
                    }
                }
                None => self.of_a_raw_type(there, parameter)?,
            };
            handed_on.insert(there.text_of(name).to_string(), argument);
        }

        let mut methods = Vec::new();
        for above in built_on(there, declaration) {
            let found = self.methods_of(there, above, &handed_on)?;
            methods.extend(found.unwrap_or_default());
        }
        let is_of_a_class = !matches!(
            declaration.kind(),
            "interface_declaration" | "annotation_type_declaration"
        );
        let members = declaration
            .child_by_field_name("body")
            .into_iter()
            .flat_map(members_in)
            .filter(|member| member.kind() == "method_declaration");
        for member in members {
            let Some(method) = self.method(there, member, &handed_on, is_of_a_class)? else {
                continue;
            };
            methods.retain(|above| {
                let is_in_its_place = above.key == method.key;
                if is_in_its_place {
                    self.overridden.borrow_mut().insert(above.declared.clone());
                }
                !is_in_its_place
            });
            methods.push(method);
        }
        Ok(Some(methods))
    }

    /// What a parameter stands for where a type is named without its arguments.
    fn of_a_raw_type(&self, source: &Source, parameter: Node) -> Result<Argument> {
        let bound = part_of_kind(parameter, "type_bound").and_then(|bound| parts_of(bound).next());
        let nothing = Arguments::new();
        let Some(bound) = bound else {
            return Ok(Argument {
                written: vec![Piece::Text("Object".to_string())],
                erased: "Object".to_string(),
            });
        };
        let named = match bound.kind() {
            "generic_type" => parts_of(bound).next().unwrap_or(bound),
            _ => bound,
        };
        let mut written = Vec::new();
        self.written(source, named, &nothing, &mut written)?;
        Ok(Argument {
            written,
            erased: erased(source, named, &nothing),
        })
    }

    /// The path of a type that is written as one, or as the names of the types around it.
    fn path_written(&self, source: &Source, named: Node) -> Result<Option<String>> {
        let mut pieces = Vec::new();
        self.written(source, named, &Arguments::new(), &mut pieces)?;
        let mut path = String::new();
        for piece in pieces {
            match piece {
                Piece::Text(text) => path.push_str(text.trim()),
                Piece::Type { path: known, .. } if known.is_empty() => return Ok(None),
                Piece::Type { path: known, .. } => path.push_str(&known),
            }
        }
        Ok(Some(path))
    }

    fn method(
        &self,
        source: &Source,
        node: Node,
        arguments: &Arguments,
        is_of_a_class: bool,
    ) -> Result<Option<Method>> {
        let modifiers = modifiers_of(node);
        let is = |modifier: &str| modifiers.contains(&modifier);
        let (Some(gives), Some(taken)) = (
            node.child_by_field_name("type"),
            node.child_by_field_name("parameters"),
        ) else {
            return Ok(None);
        };
        if is("static") || is("private") {
            return Ok(None);
        }
        let written = |node: Node, after: &str| -> Result<Vec<Piece>> {
            let mut written = Vec::new();
            self.written(source, node, arguments, &mut written)?;
            if !after.is_empty() {
                written.push(Piece::Text(after.to_string()));
            }
            Ok(written)
        };

        let mut parameters = Vec::new();
        for parameter in parts_of(taken) {
            match parameter.kind() {
                "formal_parameter" => {
                    if let (Some(kind), Some(name)) = (
                        parameter.child_by_field_name("type"),
                        parameter.child_by_field_name("name"),
                    ) {
                        let after = "[]".repeat(dimensions_of(source, parameter));
                        parameters.push((written(kind, &after)?, source.text_of(name).to_string()));
                    }
                }
                "spread_parameter" => {
                    let kind = parts_of(parameter)
                        .find(|part| !matches!(part.kind(), "modifiers" | "variable_declarator"));
                    let name = part_of_kind(parameter, "variable_declarator")
                        .and_then(|declarator| declarator.child_by_field_name("name"));
                    if let (Some(kind), Some(name)) = (kind, name) {
                        parameters.push((written(kind, "...")?, source.text_of(name).to_string()));
                    }
                }
                _ => {}
            }
        }
        let throws = part_of_kind(node, "throws")
            .into_iter()
            .flat_map(parts_of)
            .map(|thrown| written(thrown, ""))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(Method {
            key: key_of(source, node, arguments),
            is_abstract: match is_of_a_class {
                true => is("abstract"),
                false => node.child_by_field_name("body").is_none(),
            },
            is_of_a_class,
            declared: (source.path.clone(), node.start_byte()),
            access: match is_of_a_class {
                false => "public ",
                true if is("public") => "public ",
                true if is("protected") => "protected ",
                true => "",
            },
            type_parameters: match node.child_by_field_name("type_parameters") {
                Some(parameters) => written(parameters, " ")?,
                None => Vec::new(),
            },
            gives: written(gives, &"[]".repeat(dimensions_of(source, node)))?,
            parameters,
            throws,
        }))
    }
}

/// What a class itself has by now, whatever way it came to it.
fn written_in(source: &Source, class: Node, body: Node) -> HashSet<Key> {
    let methods_in = |body: Node| -> HashSet<Key> {
        members_in(body)
            .into_iter()
            .filter(|member| member.kind() == "method_declaration")
            .map(|member| key_of(source, member, &Arguments::new()))
            .collect()
    };
    let mut own = methods_in(body);
    if class.kind() == "record_declaration" {
        let components = class.child_by_field_name("parameters");
        own.extend(
            components
                .into_iter()
                .flat_map(parts_of)
                .filter_map(|component| component.child_by_field_name("name"))
                .map(|name| (source.text_of(name).to_string(), Vec::new())),
        );
    }
    // What every constant has in a body of its own the enum need not have.
    let of_the_constants = parts_of(body)
        .filter(|part| part.kind() == "enum_constant")
        .map(|constant| {
            constant
                .child_by_field_name("body")
                .map(methods_in)
                .unwrap_or_default()
        })
        .reduce(|one, other| one.intersection(&other).cloned().collect());
    own.extend(of_the_constants.unwrap_or_default());
    own
}

fn key_of(source: &Source, method: Node, arguments: &Arguments) -> Key {
    let takes = method
        .child_by_field_name("parameters")
        .into_iter()
        .flat_map(parts_of)
        .filter_map(|parameter| match parameter.kind() {
            "formal_parameter" => {
                let kind = parameter.child_by_field_name("type")?;
                let dimensions = "[]".repeat(dimensions_of(source, parameter));
                Some(erased(source, kind, arguments) + &dimensions)
            }
            "spread_parameter" => {
                let kind = parts_of(parameter)
                    .find(|part| !matches!(part.kind(), "modifiers" | "variable_declarator"))?;
                Some(erased(source, kind, arguments) + "[]")
            }
            _ => None,
        })
        .collect();
    (name_of(source, method).to_string(), takes)
}

/// How types are written in the file of the class, which imports what it does not see yet.
struct Seen<'a> {
    walk: &'a Walk<'a>,
    package: String,
    /// The names the file knows a type by, with the path of each.
    bound: HashMap<String, String>,
    whole: Vec<String>,
    imports: Vec<Import>,
}

impl<'a> Seen<'a> {
    fn from(walk: &'a Walk<'a>, source: &Source, class: Node) -> Self {
        let head = Head::of(source);
        let mut bound: HashMap<String, String> = head
            .imported
            .iter()
            .map(|path| (last_of(path).to_string(), path.clone()))
            .collect();
        for declaration in parts_of(source.tree.root_node()).filter(|one| is_a_type(*one)) {
            let name = name_of(source, declaration);
            bound.insert(name.to_string(), head.in_its_package(name));
        }
        let mut around = Vec::new();
        let mut current = Some(class);
        while let Some(node) = current {
            if is_a_type(node) {
                around.push(node);
            }
            current = node.parent();
        }
        let mut path = head.package.clone();
        for declaration in around.into_iter().rev() {
            path = below(&path, name_of(source, declaration));
            let nested = declaration
                .child_by_field_name("body")
                .into_iter()
                .flat_map(members_in)
                .filter(|member| is_a_type(*member));
            for one in nested {
                let name = name_of(source, one);
                bound.insert(name.to_string(), below(&path, name));
            }
        }
        Self {
            walk,
            package: head.package,
            bound,
            whole: head.whole,
            imports: Vec::new(),
        }
    }

    fn stub_of(&mut self, method: &Method) -> Result<String> {
        let mut parameters = Vec::with_capacity(method.parameters.len());
        for (kind, name) in &method.parameters {
            parameters.push(format!("{} {name}", self.written(kind)?));
        }
        let mut throws = Vec::with_capacity(method.throws.len());
        for thrown in &method.throws {
            throws.push(self.written(thrown)?);
        }
        let throws = match throws.is_empty() {
            true => String::new(),
            false => format!(" throws {}", throws.join(", ")),
        };
        Ok(format!(
            "@Override\n{}{}{} {}({}){throws} {{\n\
             \t{BODY_STARTS}throw new UnsupportedOperationException();{BODY_ENDS}\n}}",
            method.access,
            self.written(&method.type_parameters)?,
            self.written(&method.gives)?,
            method.key.0,
            parameters.join(", "),
        ))
    }

    fn written(&mut self, pieces: &[Piece]) -> Result<String> {
        let mut written = String::new();
        for piece in pieces {
            match piece {
                Piece::Text(text) => written.push_str(text),
                Piece::Type { name, path } => written.push_str(&self.named(name, path)?),
            }
        }
        // `<K, V> ` keeps the space it ends with.
        Ok(match written.ends_with(' ') {
            true => on_one_line(&written) + " ",
            false => on_one_line(&written),
        })
    }

    fn named(&mut self, name: &str, path: &str) -> Result<String> {
        let Some((within, _)) = path.rsplit_once('.') else {
            return Ok(name.to_string());
        };
        // The package of the class comes before all that is imported whole, and an import
        // by name would hide what it has.
        let is_in_the_package = || -> Result<bool> {
            let beside = self.walk.declared_at(&below(&self.package, name))?;
            Ok(beside.is_some())
        };
        let is_seen = match self.bound.get(name) {
            Some(bound) => bound == path,
            None => {
                let is_brought_in =
                    within == "java.lang" || self.whole.iter().any(|whole| whole == within);
                within == self.package
                    || self.walk.gone_through.borrow().contains(within)
                    || is_brought_in && !is_in_the_package()?
            }
        };
        if is_seen {
            return Ok(name.to_string());
        }
        if self.bound.contains_key(name) || is_in_the_package()? {
            return Ok(path.to_string());
        }
        self.bound.insert(name.to_string(), path.to_string());
        self.imports.push(Import {
            path: path.to_string(),
            alias: None,
        });
        Ok(name.to_string())
    }
}

/// Where new methods go. The constants of an enum have to be ended first where nothing
/// follows them yet.
fn place_in(
    source: &Source,
    class: Node,
    body: Node,
    level: &str,
) -> Option<(Place, Option<Change>)> {
    let place_after =
        |follows: Option<usize>| Place::at_the_end_of(body, follows, class, &source.text, level);
    if body.kind() != "enum_body" {
        return Some((place_after(end_of_the_last_in(body))?, None));
    }
    if let Some(declarations) = part_of_kind(body, "enum_body_declarations") {
        let follows = end_of_the_last_in(declarations).unwrap_or(declarations.end_byte());
        return Some((place_after(Some(follows))?, None));
    }
    let constant = parts_of(body)
        .filter(|part| part.kind() == "enum_constant")
        .last();
    let Some(constant) = constant else {
        let mut place = place_after(None)?;
        place.before = format!("\n{};\n\n", place.indentation);
        return Some((place, None));
    };
    let comma = everything_in(body)
        .into_iter()
        .find(|part| part.kind() == "," && part.start_byte() >= constant.end_byte());
    let ending = Change {
        range: match comma {
            Some(comma) => comma.byte_range(),
            None => constant.end_byte()..constant.end_byte(),
        },
        text: ";".to_string(),
    };
    let follows = end_of_the_last_in(body).unwrap_or_default();
    let place = place_after(Some(follows.max(ending.range.end)))?;
    Some((place, Some(ending)))
}

/// A comment is the last thing in a body like any other.
fn end_of_the_last_in(body: Node) -> Option<usize> {
    let last = body.named_child_count().checked_sub(1)?;
    Some(body.named_child(last as u32)?.end_byte())
}

#[cfg(test)]
mod tests {
    use crate::implementing::tests::a_world;

    const COMPARATOR: (&str, &str) = (
        "jdk/java.base/java/util/Comparator.java",
        "package java.util;\n\npublic interface Comparator<T> {\n    \
         int compare(T one, T two);\n    boolean equals(Object other);\n    \
         default Comparator<T> reversed() { return null; }\n    \
         static <T> Comparator<T> natural() { return null; }\n}\n",
    );

    /// What is written for a class of the package `shop.till` in a project with `files`.
    fn written(files: &[(&str, &str)], class: &str) -> (String, Vec<String>) {
        const TILL: &str = "src/shop/till/Till.java";
        let saved = class.replacen('|', "", 1);
        let path = format!("project/{TILL}");
        let mut files = files.to_vec();
        files.push((&path, &saved));
        a_world(&files).written(TILL, class)
    }

    fn imports(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn an_argument_stands_in_the_place_of_its_parameter() {
        assert_eq!(
            written(
                &[COMPARATOR],
                "package shop.till;\n\nimport java.util.Comparator;\n\n\
                 class Till implements Comparator<Order>| {}\n",
            ),
            (
                "\
package shop.till;

import java.util.Comparator;

class Till implements Comparator<Order> {
    @Override
    public int compare(Order one, Order two) {
        «throw new UnsupportedOperationException();»
    }
}
"
                .to_string(),
                imports(&[])
            )
        );
    }

    #[test]
    fn of_two_answers_the_one_that_is_more_than_an_object_is_written() {
        let files = [
            (
                "project/src/shop/till/Wide.java",
                "package shop.till;\n\ninterface Wide {\n    Object get();\n}\n",
            ),
            (
                "project/src/shop/till/Narrow.java",
                "package shop.till;\n\ninterface Narrow {\n    String get();\n}\n",
            ),
        ];
        let (written, _) = written(
            &files,
            "package shop.till;\n\nclass Till implements Wide, Narrow {|}\n",
        );
        assert_eq!(written.matches(" get()").count(), 1, "{written}");
        assert!(written.contains("public String get()"), "{written}");
    }

    #[test]
    fn a_method_that_takes_what_a_parameter_is_erased_to_is_there_already() {
        let files = [(
            "project/src/shop/till/Kept.java",
            "package shop.till;\n\ninterface Kept {\n    <T> void put(T one);\n    \
             <T extends Number> void count(T one);\n    \
             <T extends Number> void weigh(T one);\n}\n",
        )];
        let (written, _) = written(
            &files,
            "package shop.till;\n\nclass Till implements Kept {|\n    \
             public void put(Object one) {}\n    public void count(Number one) {}\n}\n",
        );
        assert!(!written.contains("void put(T"), "{written}");
        assert!(!written.contains("void count(T"), "{written}");
        assert!(
            written.contains("<T extends Number> void weigh(T one)"),
            "{written}"
        );
    }

    #[test]
    fn a_raw_type_and_a_diamond_are_filled_in() {
        for (class, takes) in [
            (
                "import java.util.Comparator;\nclass Till implements Comparator {|}\n",
                "compare(Object one, Object two)",
            ),
            (
                "import java.util.Comparator;\nclass Till {\n    \
                 Comparator<Order> by = new Comparator<>() {|\n    };\n}\n",
                "compare(Order one, Order two)",
            ),
        ] {
            let (written, _) = written(&[COMPARATOR], class);
            assert!(written.contains(takes), "{written}");
        }
    }

    #[test]
    fn an_anonymous_class_is_written_in_its_own_indentation() {
        let (written, _) = written(
            &[COMPARATOR],
            "import java.util.Comparator;\nclass Till {\n\tint width;\n\n\t\
             Comparator<Order> by = new Comparator<Order>() {|\n\t};\n}\n",
        );
        assert_eq!(
            written,
            "import java.util.Comparator;\nclass Till {\n\tint width;\n\n\t\
             Comparator<Order> by = new Comparator<Order>() {\n\t\t@Override\n\t\t\
             public int compare(Order one, Order two) {\n\t\t\t\
             «throw new UnsupportedOperationException();»\n\t\t}\n\t};\n}\n"
        );
    }

    const SHELF: &[(&str, &str)] = &[
        (
            "project/src/shop/stock/Named.java",
            "package shop.stock;\n\npublic interface Named {\n    String name();\n}\n",
        ),
        (
            "project/src/shop/stock/Shelf.java",
            "\
package shop.stock;

import java.util.List;
import java.util.*;

public interface Shelf<K, V extends Book> extends Named {
    int WIDTH = 1;

    List<V> find(@Deprecated final K key, int... from) throws java.io.IOException, Full;

    void put(V book);

    void put(V book, Map.Entry<String, K[]> place);

    <T extends V> T first(Class<T> kind,
                          Slot at);

    default boolean isEmpty() {
        return true;
    }

    static void sweep() {}

    class Slot {}
}
",
        ),
        (
            "project/src/shop/stock/Book.java",
            "package shop.stock;\n\npublic class Book {}\n",
        ),
        (
            "project/src/shop/stock/Full.java",
            "package shop.stock;\n\npublic class Full extends Exception {}\n",
        ),
        (
            "jdk/java.base/java/util/Map.java",
            "package java.util;\n\npublic interface Map<K, V> {\n    \
             interface Entry<K, V> {}\n}\n",
        ),
        (
            "jdk/java.base/java/util/List.java",
            "package java.util;\n\npublic interface List<E> {}\n",
        ),
    ];

    #[test]
    fn what_is_missing_is_written_after_what_is_there_and_its_types_are_imported() {
        assert_eq!(
            written(
                SHELF,
                "\
package shop.till;

import shop.stock.Book;
import shop.stock.Shelf;

public class Till| implements Shelf<String, Book> {
    private int opened;

    @Override
    public void put(Book other) {
    }
    // The end.
}
",
            ),
            (
                "\
package shop.till;

import shop.stock.Book;
import shop.stock.Shelf;

public class Till implements Shelf<String, Book> {
    private int opened;

    @Override
    public void put(Book other) {
    }
    // The end.

    @Override
    public String name() {
        «throw new UnsupportedOperationException();»
    }

    @Override
    public List<Book> find(String key, int... from) throws java.io.IOException, Full {
        throw new UnsupportedOperationException();
    }

    @Override
    public void put(Book book, Map.Entry<String, String[]> place) {
        throw new UnsupportedOperationException();
    }

    @Override
    public <T extends Book> T first(Class<T> kind, Slot at) {
        throw new UnsupportedOperationException();
    }
}
"
                .to_string(),
                imports(&["shop.stock.Full", "java.util.List", "java.util.Map"])
            )
        );
    }

    #[test]
    fn a_name_the_file_has_for_another_type_is_written_with_its_package() {
        let mut files = SHELF.to_vec();
        files.push((
            "project/src/shop/till/Full.java",
            "package shop.till;\n\nclass Full {}\n",
        ));
        let (written, imported) = written(
            &files,
            "package shop.till;\n\nimport java.awt.List;\nimport shop.stock.*;\n\n\
             class Till implements Shelf<String, Book> {|}\n",
        );
        assert!(
            written.contains(
                "public java.util.List<Book> find(String key, int... from) \
                 throws java.io.IOException, shop.stock.Full {"
            ),
            "{written}"
        );
        assert_eq!(imported, imports(&["java.util.Map"]));
    }

    const DRAWER: &[(&str, &str)] = &[
        (
            "project/src/shop/till/Drawer.java",
            "\
package shop.till;

abstract class Drawer implements Shut {
    protected abstract boolean open(long code);

    abstract void lock();

    public void shut() {}

    abstract static class Inner {
        abstract void inside();
    }
}
",
        ),
        (
            "project/src/shop/till/Shut.java",
            "package shop.till;\n\ninterface Shut {\n    void shut();\n\n    void slam();\n}\n",
        ),
    ];

    #[test]
    fn what_a_superclass_has_written_is_not_missing() {
        const CLASS: &str =
            "package shop.till;\n\nclass Till extends Drawer implements Shut {|\n}\n";
        let (written, _) = written(DRAWER, CLASS);
        assert_eq!(
            written,
            "\
package shop.till;

class Till extends Drawer implements Shut {
    @Override
    public void slam() {
        «throw new UnsupportedOperationException();»
    }

    @Override
    protected boolean open(long code) {
        throw new UnsupportedOperationException();
    }

    @Override
    void lock() {
        throw new UnsupportedOperationException();
    }
}
"
        );

        let mut files = DRAWER.to_vec();
        files.push(("project/src/shop/till/Till.java", "class Till {}\n"));
        let world = a_world(&files);
        let lacking = |of: Option<&str>| {
            world
                .asked("src/shop/till/Till.java", CLASS, |asked, at| {
                    asked.lacking_at(at, of)
                })
                .expect("an answer")
                .expect("a class that is built on something")
        };
        let everything = lacking(None);
        let counted: Vec<(&str, Option<usize>)> = everything
            .built_on
            .iter()
            .map(|one| (one.name.as_str(), one.lacks))
            .collect();
        assert_eq!(counted, [("Drawer", Some(3)), ("Shut", Some(1))]);
        assert_eq!((everything.count, lacking(Some("Shut")).count), (3, 1));
    }

    #[test]
    fn nothing_is_missing_where_something_nearer_has_it() {
        let files = [
            (
                "project/src/shop/till/Top.java",
                "package shop.till;\ninterface Top { void sweep(); }\n",
            ),
            (
                "project/src/shop/till/Left.java",
                "package shop.till;\ninterface Left extends Top { default void sweep() {} }\n",
            ),
            (
                "project/src/shop/till/Shape.java",
                "package shop.till;\ninterface Shape { int x(); }\n",
            ),
            (
                "project/src/shop/till/Shown.java",
                "package shop.till;\ninterface Shown { String name(); String shown(); }\n",
            ),
        ];
        let world = a_world(&files);
        for (class, expected) in [
            (
                "class Till implements Left, Top {|}",
                vec![Some(0), Some(0)],
            ),
            (
                "record Till(int x, int y) implements Shape {|}",
                vec![Some(0)],
            ),
            (
                "class Till implements Unknown, Shape {|}",
                vec![None, Some(1)],
            ),
            ("enum Till implements Shown {| A, B }", vec![Some(1)]),
            (
                "enum Till implements Shown {| A { public String shown() { return null; } } }",
                vec![Some(0)],
            ),
            (
                "class Till<T> implements Shape {| public int x() { return 0; } }",
                vec![Some(0)],
            ),
        ] {
            let text = format!("package shop.till;\n{class}\n");
            let lacking = world
                .asked("src/shop/till/Till.java", &text, |asked, at| {
                    asked.lacking_at(at, None)
                })
                .expect("an answer")
                .expect("a class that is built on something");
            let lacks: Vec<Option<usize>> = lacking.built_on.iter().map(|one| one.lacks).collect();
            assert_eq!(lacks, expected, "{class}");
            assert_eq!(lacking.stubs.is_some(), lacking.count > 0, "{class}");
        }
    }

    #[test]
    fn the_constants_of_an_enum_are_ended_before_its_first_method() {
        const SHOWN: (&str, &str) = (
            "project/src/shop/till/Shown.java",
            "package shop.till;\ninterface Shown { String shown(); }\n",
        );
        const METHOD: &str = "    @Override\n    public String shown() {\n        \
                              «throw new UnsupportedOperationException();»\n    }\n";
        for (before, after) in [
            ("{|\n    NEAR, FAR\n}", "{\n    NEAR, FAR;\n\nMETHOD}"),
            ("{|\n    NEAR, FAR,\n}", "{\n    NEAR, FAR;\n\nMETHOD}"),
            (
                "{|\n    NEAR,\n    FAR // The last.\n}",
                "{\n    NEAR,\n    FAR; // The last.\n\nMETHOD}",
            ),
            (
                "{|\n    NEAR;\n\n    int width;\n}",
                "{\n    NEAR;\n\n    int width;\n\nMETHOD}",
            ),
            ("{|\n    NEAR;\n}", "{\n    NEAR;\n\nMETHOD}"),
            ("{|}", "{\n    ;\n\nMETHOD}"),
        ] {
            let (written, _) = written(
                &[SHOWN],
                &format!("package shop.till;\n\nenum Till implements Shown {before}\n"),
            );
            let expected = format!(
                "package shop.till;\n\nenum Till implements Shown {}\n",
                after.replace("METHOD", METHOD)
            );
            assert_eq!(written, expected, "{before}");
        }
    }

    #[test]
    fn a_method_or_a_class_that_is_built_on_nothing_is_no_place_for_it() {
        let world = a_world(&[COMPARATOR]);
        for text in [
            "class Till implements Comparator<Order> { void sweep() {|} }",
            "class Till {| }",
            "interface Till extends Comparator<Order> {| }",
        ] {
            let lacking = world
                .asked("src/Till.java", text, |asked, at| {
                    asked.lacking_at(at, None)
                })
                .expect("an answer");
            assert_eq!(lacking, None, "{text}");
        }
    }
}
