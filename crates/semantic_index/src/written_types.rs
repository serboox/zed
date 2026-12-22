use std::fmt;

use tree_sitter::Node;

use crate::definitions::{Signature, Takes};
use crate::go_signatures;
use crate::per_language;

/// A type as a declaration writes it, as far as finding a member of it goes:
/// `&mut Shelf`, `Box<Shelf>` and `*Shelf` are all `Shelf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenType {
    /// The name with whatever qualifies it, in every language separated by `::`.
    pub named: String,
    /// What a `Result`, an `Option`, a future or a C++ smart pointer holds. Kept
    /// because one more step takes it out, and until then the members are the
    /// wrapper's own.
    pub holding: Option<Box<WrittenType>>,
}

/// Stands for every type that has no name to look a member up under: an array,
/// a tuple, a function. No language can declare a type called this.
const NAMELESS: &str = "[]";

pub(crate) const FUTURE: &str = "Future";

/// What Rust reaches the members of a value through without being asked.
const LOOKED_THROUGH: &[&str] = &["Box", "Rc", "Arc"];

const HOLDING_ONE_VALUE: &[&str] = &["Result", "Option"];

pub(crate) const SMART_POINTERS: &[&str] = &["unique_ptr", "shared_ptr"];

/// Traits written beside the one a value is used by.
const MARKERS: &[&str] = &["Send", "Sync", "Unpin", "Sized"];

impl WrittenType {
    pub(crate) fn plain(named: impl Into<String>) -> Self {
        Self {
            named: named.into(),
            holding: None,
        }
    }

    pub(crate) fn around(named: impl Into<String>, held: Option<WrittenType>) -> Self {
        Self {
            named: named.into(),
            holding: held.map(Box::new),
        }
    }

    /// Reads back what [`fmt::Display`] wrote.
    pub fn parse(text: &str) -> Self {
        match text
            .split_once('<')
            .and_then(|(named, held)| Some((named, held.strip_suffix('>')?)))
        {
            Some((named, held)) => Self::around(named, Some(Self::parse(held))),
            None => Self::plain(text),
        }
    }

    pub fn last_name(&self) -> &str {
        last_of(&self.named)
    }
}

pub(crate) fn last_of(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

impl fmt::Display for WrittenType {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.holding {
            Some(held) => write!(out, "{}<{held}>", self.named),
            None => out.write_str(&self.named),
        }
    }
}

/// One type a declaration names as what it is built on: the trait an `impl`
/// block is of, a base class, an interface, an embedded struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// The type built on it, by its last name.
    pub of: String,
    /// The base as it is written, separated by `::`.
    pub written: String,
    /// One-based, where the declaration that says so starts and ends.
    pub line: u32,
    pub last_line: u32,
}

fn text_of<'a>(node: Node, contents: &'a [u8]) -> Option<&'a str> {
    node.utf8_text(contents)
        .ok()
        .filter(|text| !text.is_empty())
}

fn is_a_c_language(language: &str) -> bool {
    matches!(language, "c" | "cpp")
}

/// The type a node writes, or `None` where the text does not say which: an
/// inferred one, a type parameter, one of several.
pub(crate) fn written_type(language: &str, node: Node, contents: &[u8]) -> Option<WrittenType> {
    let written = match language {
        "rust" => rust_type(node, contents),
        "go" => go_type(node, contents),
        "java" => java_type(node, contents),
        "c" | "cpp" => c_type(node, contents),
        _ => None,
    }?;
    (!is_a_type_parameter(language, node, &written.named, contents)).then_some(written)
}

fn rust_type(node: Node, contents: &[u8]) -> Option<WrittenType> {
    let through = |field: &str| written_type("rust", node.child_by_field_name(field)?, contents);
    match node.kind() {
        "type_identifier" | "identifier" | "primitive_type" => {
            let named = text_of(node, contents)?;
            (named != "_").then(|| WrittenType::plain(named))
        }
        "scoped_type_identifier" | "scoped_identifier" => {
            let path = rust_path(node, contents)?;
            // `Self::Output` and `T::Item` are whatever some `impl` says.
            let is_associated = path
                .rsplit_once("::")
                .is_some_and(|(qualifier, _)| names_a_type_in_rust(last_of(qualifier)));
            (!is_associated).then(|| WrittenType::plain(path))
        }
        "generic_type" | "generic_type_with_turbofish" => {
            let base = through("type")?;
            let first_argument = || {
                let arguments = node.child_by_field_name("type_arguments")?;
                let mut cursor = arguments.walk();
                let first = arguments
                    .named_children(&mut cursor)
                    .find(|argument| argument.kind() != "lifetime")?;
                written_type("rust", first, contents)
            };
            if LOOKED_THROUGH.contains(&base.last_name()) {
                return first_argument();
            }
            if HOLDING_ONE_VALUE.contains(&base.last_name()) {
                return Some(WrittenType::around(base.named, first_argument()));
            }
            Some(base)
        }
        "reference_type" | "pointer_type" => through("type"),
        "dynamic_type" | "abstract_type" => through("trait"),
        "bounded_type" => {
            let mut cursor = node.walk();
            let mut bounds = node
                .named_children(&mut cursor)
                .filter(|bound| bound.kind() != "lifetime")
                .filter(|bound| {
                    !text_of(*bound, contents).is_some_and(|text| MARKERS.contains(&text))
                });
            match (bounds.next(), bounds.next()) {
                (Some(only), None) => written_type("rust", only, contents),
                _ => None,
            }
        }
        // `&(dyn Sweeps + Send)`: the brackets make no tuple of it.
        "tuple_type"
            if node.named_child_count() == 1
                && node
                    .named_child(0)
                    .is_some_and(|only| only.kind() == "bounded_type") =>
        {
            written_type("rust", node.named_child(0)?, contents)
        }
        "array_type" | "tuple_type" | "unit_type" | "function_type" => {
            Some(WrittenType::plain(NAMELESS))
        }
        _ => None,
    }
}

/// A Rust path with the arguments written inside it left out.
pub(crate) fn rust_path(node: Node, contents: &[u8]) -> Option<String> {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            let name = text_of(node.child_by_field_name("name")?, contents)?;
            match node.child_by_field_name("path") {
                Some(path) => Some(format!("{}::{name}", rust_path(path, contents)?)),
                None => Some(name.to_string()),
            }
        }
        "generic_type" | "generic_type_with_turbofish" => {
            rust_path(node.child_by_field_name("type")?, contents)
        }
        "identifier" | "type_identifier" | "crate" | "self" | "super" => {
            text_of(node, contents).map(str::to_string)
        }
        _ => None,
    }
}

/// By the spelling alone, which rustc holds everyone to.
pub(crate) fn names_a_type_in_rust(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

fn go_type(node: Node, contents: &[u8]) -> Option<WrittenType> {
    match node.kind() {
        "type_identifier" => text_of(node, contents).map(WrittenType::plain),
        "qualified_type" => {
            let package = text_of(node.child_by_field_name("package")?, contents)?;
            let name = text_of(node.child_by_field_name("name")?, contents)?;
            Some(WrittenType::plain(format!("{package}::{name}")))
        }
        "pointer_type" | "parenthesized_type" | "type_elem" => match node.named_child_count() {
            1 => written_type("go", node.named_child(0)?, contents),
            _ => None,
        },
        "generic_type" => written_type("go", node.child_by_field_name("type")?, contents),
        // Of several results the first is the one the others are about: an
        // error, or whether there was one.
        "parameter_list" => written_type(
            "go",
            node.named_child(0)?.child_by_field_name("type")?,
            contents,
        ),
        "struct_type" => Some(WrittenType::plain("struct")),
        "interface_type" => Some(WrittenType::plain(GO_INTERFACE)),
        "slice_type"
        | "array_type"
        | "implicit_length_array_type"
        | "map_type"
        | "channel_type"
        | "function_type" => Some(WrittenType::plain(NAMELESS)),
        _ => None,
    }
}

/// What a Go `type X interface { .. }` is recorded as giving.
pub(crate) const GO_INTERFACE: &str = "interface";

fn java_type(node: Node, contents: &[u8]) -> Option<WrittenType> {
    match node.kind() {
        "type_identifier" | "identifier" => {
            let named = text_of(node, contents)?;
            (named != "var").then(|| WrittenType::plain(named))
        }
        "scoped_type_identifier" => {
            let mut cursor = node.walk();
            let segments = node
                .named_children(&mut cursor)
                .filter(|segment| {
                    matches!(
                        segment.kind(),
                        "type_identifier" | "scoped_type_identifier" | "generic_type"
                    )
                })
                .map(|segment| java_type(segment, contents).map(|written| written.named))
                .collect::<Option<Vec<_>>>()?;
            Some(WrittenType::plain(segments.join("::")))
        }
        "generic_type" => java_type(node.named_child(0)?, contents),
        "annotated_type" => {
            let last = node.named_child_count().checked_sub(1)?;
            java_type(node.named_child(last as u32)?, contents)
        }
        "integral_type" | "floating_point_type" | "boolean_type" | "void_type" => {
            text_of(node, contents).map(WrittenType::plain)
        }
        "array_type" => Some(WrittenType::plain(NAMELESS)),
        _ => None,
    }
}

fn c_type(node: Node, contents: &[u8]) -> Option<WrittenType> {
    match node.kind() {
        "type_identifier"
        | "primitive_type"
        | "sized_type_specifier"
        | "namespace_identifier"
        | "identifier" => text_of(node, contents).map(WrittenType::plain),
        "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier" => {
            match node.child_by_field_name("name") {
                Some(name) => c_type(name, contents),
                None => name_of_a_nameless_struct(node, contents).map(WrittenType::plain),
            }
        }
        "template_type" | "template_function" => {
            let base = c_type(node.child_by_field_name("name")?, contents)?;
            if !SMART_POINTERS.contains(&base.last_name()) {
                return Some(base);
            }
            let held = node
                .child_by_field_name("arguments")
                .and_then(|arguments| arguments.named_child(0))
                .and_then(|first| written_type("cpp", first, contents));
            Some(WrittenType::around(base.named, held))
        }
        "qualified_identifier" => {
            let inner = c_type(node.child_by_field_name("name")?, contents)?;
            let Some(scope) = node.child_by_field_name("scope") else {
                return Some(inner);
            };
            let scope = c_type(scope, contents)?;
            Some(WrittenType {
                named: format!("{}::{}", scope.named, inner.named),
                holding: inner.holding,
            })
        }
        "type_descriptor" => c_type(node.child_by_field_name("type")?, contents),
        _ => None,
    }
}

/// Whether some declaration around `node` takes `name` as a type parameter,
/// which is then no type of the project whatever else is called that.
pub(crate) fn is_a_type_parameter(language: &str, node: Node, name: &str, contents: &[u8]) -> bool {
    if language == "c" || name.contains("::") || name == NAMELESS {
        return false;
    }
    let mut current = node;
    while let Some(parent) = current.parent() {
        let parameters = match parent.kind() {
            "template_declaration" => parent.child_by_field_name("parameters"),
            _ => parent.child_by_field_name("type_parameters"),
        };
        if parameters.is_some_and(|parameters| takes_a_type_parameter(parameters, name, contents)) {
            return true;
        }
        // `func (s *Stack[T]) Pop() T` names the parameter of its type there.
        if parent.kind() == "method_declaration"
            && language == "go"
            && parent
                .child_by_field_name("receiver")
                .is_some_and(|receiver| is_an_argument_of_the_receiver(receiver, name, contents))
        {
            return true;
        }
        current = parent;
    }
    false
}

fn takes_a_type_parameter(parameters: Node, name: &str, contents: &[u8]) -> bool {
    let mut cursor = parameters.walk();
    parameters.named_children(&mut cursor).any(|parameter| {
        let mut naming = parameter.walk();
        let mut named = parameter
            .children_by_field_name("name", &mut naming)
            .peekable();
        if named.peek().is_some() {
            return named.any(|node| text_of(node, contents) == Some(name));
        }
        let mut inside = parameter.walk();
        parameter
            .named_children(&mut inside)
            .find(|child| matches!(child.kind(), "type_identifier" | "identifier"))
            .is_some_and(|node| text_of(node, contents) == Some(name))
    })
}

fn is_an_argument_of_the_receiver(receiver: Node, name: &str, contents: &[u8]) -> bool {
    let Some(mut written) = receiver
        .named_child(0)
        .and_then(|parameter| parameter.child_by_field_name("type"))
    else {
        return false;
    };
    if written.kind() == "pointer_type"
        && let Some(pointed_at) = written.named_child(0)
    {
        written = pointed_at;
    }
    let Some(arguments) = written.child_by_field_name("type_arguments") else {
        return false;
    };
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .any(|argument| text_of(argument, contents) == Some(name))
}

/// The type a declaration is a member of, by its last name, in the languages
/// where C++'s own rule does not say.
pub(crate) fn owner_of(language: &str, defined: Node, contents: &[u8]) -> Option<String> {
    match language {
        "rust" => rust_owner(defined, contents),
        "go" => go_owner(defined, contents),
        "java" => java_owner(defined, contents),
        "python" => python_owner(defined, contents),
        _ => None,
    }
}

fn python_owner(defined: Node, contents: &[u8]) -> Option<String> {
    let mut current = defined;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "class_definition" => return name_of(parent, contents),
            "function_definition" => return None,
            _ => current = parent,
        }
    }
    None
}

fn name_of(declaration: Node, contents: &[u8]) -> Option<String> {
    text_of(declaration.child_by_field_name("name")?, contents).map(str::to_string)
}

fn rust_owner(defined: Node, contents: &[u8]) -> Option<String> {
    if defined.kind() == "impl_item" {
        return None;
    }
    let mut current = defined;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "impl_item" => {
                let implemented_for = parent.child_by_field_name("type")?;
                return written_type("rust", implemented_for, contents)
                    .map(|written| written.last_name().to_string());
            }
            "trait_item" | "struct_item" | "union_item" | "enum_item" => {
                return name_of(parent, contents);
            }
            // A field of a variant is no field of the enum, and what a function
            // body declares is no member of what the function is a member of.
            "enum_variant" | "block" | "mod_item" => return None,
            _ => {}
        }
        current = parent;
    }
    None
}

fn go_owner(defined: Node, contents: &[u8]) -> Option<String> {
    if defined.kind() == "method_declaration" {
        let receiver = defined.child_by_field_name("receiver")?.named_child(0)?;
        return written_type("go", receiver.child_by_field_name("type")?, contents)
            .map(|written| written.last_name().to_string());
    }
    let mut current = defined;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "field_declaration" | "field_declaration_list" => {}
            "struct_type" | "interface_type" => {
                return parent
                    .parent()
                    .filter(|declared| declared.kind() == "type_spec")
                    .and_then(|declared| name_of(declared, contents));
            }
            _ => return None,
        }
        current = parent;
    }
    None
}

const JAVA_TYPES: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];

fn java_owner(defined: Node, contents: &[u8]) -> Option<String> {
    let mut current = defined;
    while let Some(parent) = current.parent() {
        if JAVA_TYPES.contains(&parent.kind()) {
            return name_of(parent, contents);
        }
        // The body of an anonymous class or of one enum constant.
        if matches!(
            parent.kind(),
            "object_creation_expression" | "enum_constant" | "block"
        ) {
            return None;
        }
        current = parent;
    }
    None
}

/// What a declaration says about itself besides its name: the type a field has
/// or a function returns, and the whole signature of a Go method.
pub(crate) fn signature_of(
    language: &str,
    defined: Node,
    captured: Node,
    contents: &[u8],
) -> Signature {
    let gives = match language {
        "rust" => rust_gives(defined, contents),
        "go" => go_gives(defined, contents),
        "java" => java_gives(defined, captured, contents),
        "c" | "cpp" => c_gives(language, defined, captured, contents),
        _ => None,
    };
    let is_a_go_method =
        language == "go" && matches!(defined.kind(), "method_declaration" | "method_elem");
    Signature {
        gives: gives.map(|written| written.to_string()),
        of_a_go_method: is_a_go_method
            .then(|| go_signatures::signature_of(defined, contents))
            .flatten(),
        takes: match language {
            "java" => java_takes(defined),
            "cpp" => cpp_takes(captured, contents),
            _ => None,
        },
    }
}

fn java_takes(defined: Node) -> Option<Takes> {
    if !matches!(
        defined.kind(),
        "method_declaration" | "constructor_declaration"
    ) {
        return None;
    }
    let parameters = defined.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let mut least = 0u16;
    let mut has_an_end = true;
    for parameter in parameters.named_children(&mut cursor) {
        match parameter.kind() {
            "formal_parameter" => least = least.saturating_add(1),
            "spread_parameter" => has_an_end = false,
            _ => {}
        }
    }
    Some(Takes {
        least,
        most: has_an_end.then_some(least),
    })
}

fn cpp_takes(captured: Node, contents: &[u8]) -> Option<Takes> {
    let declarator = captured
        .parent()
        .filter(|parent| parent.kind() == "function_declarator")?;
    let parameters = declarator.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let (mut least, mut most) = (0u16, 0u16);
    let mut has_an_end = true;
    for parameter in parameters.children(&mut cursor) {
        match parameter.kind() {
            "parameter_declaration" if text_of(parameter, contents) == Some("void") => {}
            "parameter_declaration" => {
                least = least.saturating_add(1);
                most = most.saturating_add(1);
            }
            "optional_parameter_declaration" => most = most.saturating_add(1),
            "variadic_parameter_declaration" | "variadic_parameter" | "..." => has_an_end = false,
            _ => {}
        }
    }
    Some(Takes {
        least,
        most: has_an_end.then_some(most),
    })
}

fn rust_gives(defined: Node, contents: &[u8]) -> Option<WrittenType> {
    match defined.kind() {
        "function_item" | "function_signature_item" => {
            let returned = written_type(
                "rust",
                defined.child_by_field_name("return_type")?,
                contents,
            )?;
            let mut cursor = defined.walk();
            let is_async = defined
                .named_children(&mut cursor)
                .find(|child| child.kind() == "function_modifiers")
                .and_then(|modifiers| text_of(modifiers, contents))
                .is_some_and(|modifiers| modifiers.split_whitespace().any(|word| word == "async"));
            Some(match is_async {
                true => WrittenType::around(FUTURE, Some(returned)),
                false => returned,
            })
        }
        "field_declaration" | "const_item" | "static_item" | "type_item" => {
            written_type("rust", defined.child_by_field_name("type")?, contents)
        }
        _ => None,
    }
}

fn go_gives(defined: Node, contents: &[u8]) -> Option<WrittenType> {
    let says_it = match defined.kind() {
        "function_declaration" | "method_declaration" | "method_elem" => {
            defined.child_by_field_name("result")
        }
        "type_spec" | "type_alias" => defined.child_by_field_name("type"),
        // A field and a package variable are captured by their name.
        "field_identifier" | "identifier" => defined.parent()?.child_by_field_name("type"),
        _ => None,
    }?;
    written_type("go", says_it, contents)
}

fn java_gives(defined: Node, captured: Node, contents: &[u8]) -> Option<WrittenType> {
    if !matches!(defined.kind(), "method_declaration" | "field_declaration") {
        return None;
    }
    let is_an_array = defined.child_by_field_name("dimensions").is_some()
        || captured
            .parent()
            .filter(|parent| parent.kind() == "variable_declarator")
            .is_some_and(|declarator| declarator.child_by_field_name("dimensions").is_some());
    if is_an_array {
        return Some(WrittenType::plain(NAMELESS));
    }
    written_type("java", defined.child_by_field_name("type")?, contents)
}

fn c_gives(language: &str, defined: Node, captured: Node, contents: &[u8]) -> Option<WrittenType> {
    if matches!(defined.kind(), "type_definition" | "alias_declaration") {
        return written_type(language, defined.child_by_field_name("type")?, contents);
    }
    let has_a_type_of_its_own = per_language::is_a_c_type_specifier(defined)
        || matches!(
            defined.kind(),
            "enumerator"
                | "namespace_definition"
                | "concept_definition"
                | "preproc_def"
                | "preproc_function_def"
        );
    if has_a_type_of_its_own {
        return None;
    }
    let declaration = per_language::declaration_around(captured)?;
    c_declared_type(language, captured, declaration, contents)
}

/// The type `declaration` gives the name declared by `declarator`, which sits
/// somewhere inside it.
pub(crate) fn c_declared_type(
    language: &str,
    declarator: Node,
    declaration: Node,
    contents: &[u8],
) -> Option<WrittenType> {
    let mut current = declarator;
    while let Some(parent) = current.parent()
        && parent != declaration
    {
        match parent.kind() {
            "array_declarator" => return Some(WrittenType::plain(NAMELESS)),
            // `Shelf (*callback)(int)` is a pointer to a function.
            "function_declarator" if current.kind() == "parenthesized_declarator" => {
                return Some(WrittenType::plain(NAMELESS));
            }
            "function_declarator" => break,
            _ => {}
        }
        current = parent;
    }
    written_type(language, declaration.child_by_field_name("type")?, contents)
}

/// Everything one file says its types are built on.
pub(crate) fn bases_in(language: &str, root: Node, contents: &[u8]) -> Vec<Base> {
    let mut found = Vec::new();
    if !matches!(language, "rust" | "go" | "java" | "cpp") {
        return found;
    }
    let mut walking = vec![root];
    while let Some(node) = walking.pop() {
        if let Some((of, written)) = built_on(language, node, contents) {
            found.extend(written.into_iter().map(|written| Base {
                of: of.clone(),
                written: written.named,
                line: node.start_position().row as u32 + 1,
                last_line: node.end_position().row as u32 + 1,
            }));
        }
        // What a function body declares is seen by that function alone.
        if matches!(
            node.kind(),
            "block" | "compound_statement" | "constructor_body"
        ) {
            continue;
        }
        let mut cursor = node.walk();
        walking.extend(node.named_children(&mut cursor));
    }
    found.sort_by(|one, other| {
        (one.line, &one.of, &one.written).cmp(&(other.line, &other.of, &other.written))
    });
    found
}

/// The type `node` declares and the types it names as its bases.
fn built_on(language: &str, node: Node, contents: &[u8]) -> Option<(String, Vec<WrittenType>)> {
    let every_type_in = |list: Node| {
        let mut cursor = list.walk();
        list.named_children(&mut cursor)
            .filter_map(|child| written_type(language, child, contents))
            .collect::<Vec<_>>()
    };
    match (language, node.kind()) {
        ("rust", "impl_item") => {
            let implemented = written_type("rust", node.child_by_field_name("trait")?, contents)?;
            let implemented_for =
                written_type("rust", node.child_by_field_name("type")?, contents)?;
            Some((implemented_for.last_name().to_string(), vec![implemented]))
        }
        ("rust", "trait_item") => Some((
            name_of(node, contents)?,
            every_type_in(node.child_by_field_name("bounds")?),
        )),
        ("go", "type_spec") => {
            let declared = node.child_by_field_name("type")?;
            let embedded = match declared.kind() {
                "interface_type" => {
                    let mut cursor = declared.walk();
                    declared
                        .named_children(&mut cursor)
                        .filter(|child| child.kind() == "type_elem")
                        .filter_map(|child| written_type("go", child, contents))
                        .collect()
                }
                "struct_type" => {
                    let fields = declared.named_child(0)?;
                    let mut cursor = fields.walk();
                    fields
                        .named_children(&mut cursor)
                        .filter(|field| field.kind() == "field_declaration")
                        .filter(|field| field.child_by_field_name("name").is_none())
                        .filter_map(|field| {
                            written_type("go", field.child_by_field_name("type")?, contents)
                        })
                        .collect()
                }
                _ => return None,
            };
            Some((name_of(node, contents)?, embedded))
        }
        ("java", kind) if JAVA_TYPES.contains(&kind) => {
            let mut bases = Vec::new();
            let mut cursor = node.walk();
            for clause in node.named_children(&mut cursor) {
                match clause.kind() {
                    "superclass" => bases.extend(every_type_in(clause)),
                    "super_interfaces" | "extends_interfaces" => {
                        if let Some(listed) = clause.named_child(0) {
                            bases.extend(every_type_in(listed));
                        }
                    }
                    _ => {}
                }
            }
            Some((name_of(node, contents)?, bases))
        }
        ("cpp", "class_specifier" | "struct_specifier") => {
            let mut cursor = node.walk();
            let clause = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "base_class_clause")?;
            let of = c_type(node.child_by_field_name("name")?, contents)?;
            Some((of.last_name().to_string(), every_type_in(clause)))
        }
        _ => None,
    }
}

/// The name a C or C++ struct, union or class goes by, or `None` where it has
/// none and its members are not reached through a type.
pub(crate) enum StructName {
    Named(String),
    /// Written inside another with no name and no variable of its own, so its
    /// members are the outer one's.
    PartOfTheOuter,
    Nameless,
}

pub(crate) fn name_of_a_struct(specifier: Node, contents: &[u8]) -> StructName {
    if let Some(name) = specifier.child_by_field_name("name") {
        return c_type(name, contents).map_or(StructName::Nameless, |written| {
            StructName::Named(written.last_name().to_string())
        });
    }
    let Some(parent) = specifier.parent() else {
        return StructName::Nameless;
    };
    let declarator = parent.child_by_field_name("declarator");
    match (parent.kind(), declarator) {
        ("type_definition", Some(name)) if name.kind() == "type_identifier" => {
            text_of(name, contents).map_or(StructName::Nameless, |name| {
                StructName::Named(name.to_string())
            })
        }
        ("field_declaration", None) => StructName::PartOfTheOuter,
        _ => name_of_a_nameless_struct(specifier, contents)
            .map_or(StructName::Nameless, StructName::Named),
    }
}

/// What the members of `struct { .. } held;` are owned by: the variable or the
/// field and its line, which no type can be called.
fn name_of_a_nameless_struct(specifier: Node, contents: &[u8]) -> Option<String> {
    let parent = specifier.parent()?;
    if !matches!(parent.kind(), "field_declaration" | "declaration")
        || specifier.child_by_field_name("body").is_none()
    {
        return None;
    }
    let declarator = parent.child_by_field_name("declarator")?;
    let name = text_of(per_language::the_declared_name("cpp", declarator), contents)?;
    Some(format!("{name}@{}", specifier.start_position().row + 1))
}

/// Whether the members of this language's types are looked for at all.
pub fn members_are_known(language: &str) -> bool {
    matches!(language, "rust" | "go" | "java") || is_a_c_language(language)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definitions::{Definition, in_file};
    use crate::languages;

    fn declared_in(language: &str, source: &str) -> Vec<Definition> {
        let (readable, _) = languages::readable();
        let readable = readable
            .into_iter()
            .find(|one| one.name == language)
            .expect("one of the languages the editor ships");
        let mut parser = tree_sitter::Parser::new();
        in_file("one", source.as_bytes(), &readable, &mut parser).expect("the file parses")
    }

    /// The owner of `name` and the type it gives, as text.
    fn said_of(found: &[Definition], name: &str) -> Vec<(Option<String>, Option<String>)> {
        found
            .iter()
            .filter(|one| one.name == name)
            .map(|one| (one.owner.clone(), one.signature.gives.clone()))
            .collect()
    }

    fn assert_said(language: &str, source: &str, expected: &[(&str, Option<&str>, Option<&str>)]) {
        let found = declared_in(language, source);
        for (name, owner, gives) in expected {
            assert_eq!(
                said_of(&found, name),
                vec![(owner.map(str::to_string), gives.map(str::to_string))],
                "{language}: {name}"
            );
        }
    }

    fn bases_of(language: &str, source: &str) -> Vec<(String, String)> {
        let grammar = languages::grammar_parsing(language).expect("a grammar");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).expect("the grammar loads");
        let tree = parser.parse(source, None).expect("the text parses");
        bases_in(language, tree.root_node(), source.as_bytes())
            .into_iter()
            .map(|base| (base.of, base.written))
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(of, base)| (of.to_string(), base.to_string()))
            .collect()
    }

    #[test]
    fn a_written_type_reads_back_as_it_was_written() {
        for text in ["Shelf", "stock::Shelf", "Result<Option<stock::Shelf>>"] {
            assert_eq!(WrittenType::parse(text).to_string(), text);
        }
        let nested = WrittenType::parse("Result<Option<stock::Shelf>>");
        assert_eq!(nested.last_name(), "Result");
        assert_eq!(
            nested.holding.and_then(|held| held.holding),
            Some(Box::new(WrittenType::plain("stock::Shelf")))
        );
    }

    #[test]
    fn a_rust_member_belongs_to_the_type_its_impl_is_for() {
        assert_said(
            "rust",
            "pub struct Shelf<T> { held: Arc<Mutex<Bin>>, near: Box<Bin>, any: T, many: Vec<Bin> }\n\
             impl<T> Shelf<T> {\n\
             \x20   fn made() -> Self {}\n\
             \x20   fn tried(&self) -> anyhow::Result<&'static Bin> {}\n\
             \x20   async fn waited(&self) -> Bin { fn inside() {} }\n\
             \x20   fn taken(self) -> T {}\n\
             }\n\
             impl Sweeps for Shelf<u8> { fn sweep(&self) -> Self::Dust {} }\n\
             trait Counts { fn count(&self) -> Option<Self>; }\n\
             enum Kind { Small { width: Bin } }\n\
             fn free() -> stock::Bin {}\n",
            &[
                ("held", Some("Shelf"), Some("Mutex")),
                ("near", Some("Shelf"), Some("Bin")),
                ("any", Some("Shelf"), None),
                ("many", Some("Shelf"), Some("Vec")),
                ("made", Some("Shelf"), Some("Self")),
                ("tried", Some("Shelf"), Some("anyhow::Result<Bin>")),
                ("waited", Some("Shelf"), Some("Future<Bin>")),
                ("inside", None, None),
                ("taken", Some("Shelf"), None),
                ("sweep", Some("Shelf"), None),
                ("count", Some("Counts"), Some("Option<Self>")),
                ("Small", Some("Kind"), None),
                ("width", None, Some("Bin")),
                ("free", None, Some("stock::Bin")),
            ],
        );
    }

    #[test]
    fn a_go_member_belongs_to_its_receiver_or_to_the_type_it_is_written_in() {
        let source = "package shop\n\n\
             type Shelf[T any] struct {\n\theld *stock.Bin\n\tmany []Bin\n\tinner struct{ deep int }\n}\n\n\
             func (s *Shelf[T]) Sweep(a, b int, rest ...string) (*Bin, error) { return nil, nil }\n\n\
             func (s *Shelf[T]) Any() T { return s.any }\n\n\
             type Sweeper interface {\n\tOpen(int) Bin\n}\n\n\
             func NewShelf() *Shelf { return nil }\n";
        assert_said(
            "go",
            source,
            &[
                ("held", Some("Shelf"), Some("stock::Bin")),
                ("many", Some("Shelf"), Some("[]")),
                ("deep", None, Some("int")),
                ("Sweep", Some("Shelf"), Some("Bin")),
                ("Any", Some("Shelf"), None),
                ("Open", Some("Sweeper"), Some("Bin")),
                ("NewShelf", None, Some("Shelf")),
                ("Sweeper", None, Some("interface")),
            ],
        );
        let whole: Vec<(String, Option<String>)> = declared_in("go", source)
            .into_iter()
            .filter(|one| matches!(one.name.as_str(), "Sweep" | "Any" | "Open" | "NewShelf"))
            .map(|one| (one.name, one.signature.of_a_go_method))
            .collect();
        assert_eq!(
            whole,
            vec![
                (
                    "Sweep".to_string(),
                    Some("(int,int,...string)(*@Bin,error)".to_string())
                ),
                ("Any".to_string(), None),
                ("Open".to_string(), Some("(int)(@Bin)".to_string())),
                ("NewShelf".to_string(), None),
            ]
        );
    }

    #[test]
    fn a_java_member_belongs_to_the_class_around_it_and_not_past_an_anonymous_one() {
        assert_said(
            "java",
            "class Shelf<T> {\n\
             \x20   stock.Bin held;\n\
             \x20   Bin many[];\n\
             \x20   List<Bin> listed;\n\
             \x20   T any() { return null; }\n\
             \x20   Bin open() { return new Bin() { void hidden() {} }; }\n\
             \x20   class Inner { void deep() {} }\n\
             }\n",
            &[
                ("held", Some("Shelf"), Some("stock::Bin")),
                ("many", Some("Shelf"), Some("[]")),
                ("listed", Some("Shelf"), Some("List")),
                ("any", Some("Shelf"), None),
                ("open", Some("Shelf"), Some("Bin")),
                ("hidden", None, Some("void")),
                ("Inner", Some("Shelf"), None),
                ("deep", Some("Inner"), Some("void")),
            ],
        );
    }

    #[test]
    fn a_c_field_belongs_to_the_struct_it_is_reached_through() {
        assert_said(
            "c",
            "struct shelf { struct bin *held; struct { int inner; } named; struct { int part; }; };\n\
             typedef struct { int depth; } bin_t;\n\
             struct bin *opened(void) { return 0; }\n",
            &[
                ("inner", Some("named@1"), Some("int")),
                ("named", Some("shelf"), Some("named@1")),
                ("part", Some("shelf"), Some("int")),
                ("depth", Some("bin_t"), Some("int")),
                ("opened", None, Some("bin")),
            ],
        );
    }

    #[test]
    fn a_cpp_member_gives_the_type_written_before_its_declarator() {
        assert_said(
            "cpp",
            "template <typename T> class Shelf {\n\
             \x20   Bin *held;\n\
             \x20   std::unique_ptr<Bin> owned;\n\
             \x20   T any;\n\
             \x20   Bin &open() { return *held; }\n\
             };\n",
            &[
                ("held", Some("Shelf"), Some("Bin")),
                ("owned", Some("Shelf"), Some("std::unique_ptr<Bin>")),
                ("any", Some("Shelf"), None),
                ("open", Some("Shelf"), Some("Bin")),
            ],
        );
    }

    #[test]
    fn a_java_and_a_cpp_function_say_how_many_arguments_they_take() {
        let takes = |language: &str, source: &str| -> Vec<(u16, Option<u16>)> {
            declared_in(language, source)
                .into_iter()
                .filter(|one| one.name == "sweep" || one.name == "Shelf")
                .filter_map(|one| one.signature.takes)
                .map(|takes| (takes.least, takes.most))
                .collect()
        };
        assert_eq!(
            takes(
                "java",
                "class Shelf {\n    Shelf() {}\n    Shelf(int one, String two) {}\n    \
                 void sweep(int one, int... rest) {}\n}\n"
            ),
            vec![(0, Some(0)), (2, Some(2)), (1, None)]
        );
        assert_eq!(
            takes(
                "cpp",
                "struct Shelf {\n    Shelf(void);\n    Shelf(int one, int two = 2);\n    \
                 void sweep(int one, ...);\n};\n"
            ),
            vec![(0, Some(0)), (1, Some(2)), (1, None)]
        );
    }

    #[test]
    fn every_language_says_what_its_types_are_built_on() {
        assert_eq!(
            bases_of(
                "rust",
                "impl stock::Sweeps<u8> for Box<Shelf> {}\n\
                 impl<T> Sweeps for T {}\n\
                 impl Shelf {}\n\
                 trait Counts: Sweeps + 'static {}\n",
            ),
            pairs(&[("Shelf", "stock::Sweeps"), ("Counts", "Sweeps")]),
            "a blanket implementation is of no one type"
        );
        assert_eq!(
            bases_of(
                "go",
                "package shop\n\n\
                 type Shelf struct {\n\tBase\n\t*stock.Bin\n\theld Other\n}\n\n\
                 type Sweeper interface {\n\tio.Reader\n\tSweep()\n}\n",
            ),
            pairs(&[
                ("Shelf", "Base"),
                ("Shelf", "stock::Bin"),
                ("Sweeper", "io::Reader")
            ])
        );
        assert_eq!(
            bases_of(
                "java",
                "class Shelf extends stock.Base<Bin> implements Sweeps, Counts {}\n\
                 interface Sweeps extends Dusts {}\n\
                 enum Kind implements Counts { ONE }\n",
            ),
            pairs(&[
                ("Shelf", "Counts"),
                ("Shelf", "Sweeps"),
                ("Shelf", "stock::Base"),
                ("Sweeps", "Dusts"),
                ("Kind", "Counts"),
            ])
        );
        assert_eq!(
            bases_of(
                "cpp",
                "class Shelf : public Base<int>, private stock::Bin {};\nclass Alone {};\n",
            ),
            pairs(&[("Shelf", "Base"), ("Shelf", "stock::Bin")])
        );
    }
}
