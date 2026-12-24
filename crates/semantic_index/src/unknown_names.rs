use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use anyhow::{Context as _, Result};
use tree_sitter::Node;

use crate::definitions;
use crate::go_packages;
use crate::languages;
use crate::meaning::{
    OF_JAVA_LANG, RUST_ITEMS, derived_from_the_rust_library, in_the_rust_prelude,
    inline_modules_around,
};
use crate::per_language;
use crate::said::{What, said_by_a_use, said_in};
use crate::scopes::{InScope, LocalNames};

/// How a name is written where it is used, which says what it can be the name of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Use {
    Type,
    Value,
    /// In front of a dot or a `::`, so it is a package, a module or a type.
    Qualifier,
    Macro,
    Derive,
}

/// How many names selected from one are enough to tell what it stands for.
const MOST_MEMBERS: usize = 64;

/// A name that a text uses and neither declares nor imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownName {
    pub name: String,
    /// What C++ writes in front of it: `shop` for `shop::Shelf`.
    pub scope: Option<String>,
    pub uses: BTreeSet<Use>,
    /// What is selected from it: `NewShelf` for `stock.NewShelf`.
    pub members: Vec<String>,
    /// Every place it is written at, from the name itself to the end of what is selected
    /// from it.
    pub written: Vec<Range<usize>>,
    /// The modules inside a Rust file that hold every place of it, outermost first, as
    /// `tests` most often does.
    pub within: Vec<String>,
    /// Something the text does not show may still declare it, such as a base class.
    pub may_be_known: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnknownNames {
    pub names: Vec<UnknownName>,
    /// The packages, modules and namespaces the text takes in whole: `java.util` for
    /// `import java.util.*;`.
    pub taken_whole: Vec<String>,
}

/// What an import line of Python, TypeScript or JavaScript gives a name to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Imported {
    Named(String),
    TheDefault,
    TheModule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenImport {
    /// What the imported thing is called in the file.
    pub binds: String,
    /// As it is written, so perhaps relative to the file.
    pub module: String,
    pub what: Imported,
}

/// Whether the names a file of `language` lacks can be told.
pub fn are_told_for(language: &str) -> bool {
    matches!(language, "go" | "java" | "python" | "rust" | "c" | "cpp") || is_a_script(language)
}

pub fn is_a_script(language: &str) -> bool {
    matches!(language, "typescript" | "tsx" | "javascript")
}

impl UnknownNames {
    pub fn in_text(language: &str, text: &str) -> Result<Self> {
        if !are_told_for(language) {
            return Ok(Self::default());
        }
        let contents = text.as_bytes();
        let grammar = languages::grammar_parsing(language)
            .with_context(|| format!("the editor ships no grammar for {language}"))?;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar)
            .with_context(|| format!("loading the {language} grammar"))?;
        let tree = languages::parsed(&mut parser, language, contents)
            .with_context(|| format!("parsing this {language} text"))?;

        let walk = Walk::over(tree.root_node(), contents);
        let mut collected = Collected {
            contents,
            locals: LocalNames::in_tree(language, &tree, contents),
            ..Collected::default()
        };
        match language {
            "go" => collected.read_go(&walk, text),
            "java" => collected.read_java(&walk),
            "python" => collected.read_python(&walk),
            "rust" => collected.read_rust(&walk),
            "c" | "cpp" => collected.read_c(&walk, language)?,
            _ => collected.read_a_script(&walk),
        }
        Ok(Self {
            names: collected.names,
            taken_whole: collected.taken_whole,
        })
    }
}

/// What the import lines of a text give names to, wherever in it they are.
pub fn imports_written_in(language: &str, text: &str) -> Vec<WrittenImport> {
    let Some(tree) = tree_of(language, text) else {
        return Vec::new();
    };
    let walk = Walk::over(tree.root_node(), text.as_bytes());
    walk.steps
        .iter()
        .flat_map(|step| imports_by(language, step.node, text.as_bytes()))
        .collect()
}

/// The names that others can import from a script, and the way they do it.
pub fn exports_written_in(language: &str, text: &str) -> Vec<(String, Imported)> {
    let Some(tree) = tree_of(language, text) else {
        return Vec::new();
    };
    let contents = text.as_bytes();
    let mut found = Vec::new();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for statement in root.named_children(&mut cursor) {
        if statement.kind() != "export_statement" {
            continue;
        }
        let mut parts = statement.walk();
        let is_the_default = statement
            .children(&mut parts)
            .any(|part| part.kind() == "default");
        let what = |name: &str| match is_the_default {
            true => Imported::TheDefault,
            false => Imported::Named(name.to_string()),
        };
        let mut names = HashSet::new();
        if let Some(declared) = statement.child_by_field_name("declaration") {
            match declared.child_by_field_name("name") {
                Some(name) => names_in_a_pattern(name, contents, &mut names),
                None => {
                    let mut declarators = declared.walk();
                    for declarator in declared.named_children(&mut declarators) {
                        if let Some(name) = declarator.child_by_field_name("name") {
                            names_in_a_pattern(name, contents, &mut names);
                        }
                    }
                }
            }
        }
        if let Some(value) = statement
            .child_by_field_name("value")
            .filter(|value| value.kind() == "identifier")
        {
            names_in_a_pattern(value, contents, &mut names);
        }
        found.extend(names.into_iter().map(|name| {
            let what = what(&name);
            (name, what)
        }));
        let mut clauses = statement.walk();
        for clause in statement.named_children(&mut clauses) {
            if clause.kind() != "export_clause" {
                continue;
            }
            let mut specifiers = clause.walk();
            for specifier in clause.named_children(&mut specifiers) {
                let field = |field: &str| {
                    specifier
                        .child_by_field_name(field)
                        .and_then(|node| node.utf8_text(contents).ok())
                };
                let Some(name) = field("name") else {
                    continue;
                };
                match field("alias") {
                    Some("default") => found.push((name.to_string(), Imported::TheDefault)),
                    Some(alias) => {
                        found.push((alias.to_string(), Imported::Named(alias.to_string())));
                    }
                    None => found.push((name.to_string(), Imported::Named(name.to_string()))),
                }
            }
        }
    }
    found.sort_by(|(one, _), (other, _)| one.cmp(other));
    found
}

fn tree_of(language: &str, text: &str) -> Option<tree_sitter::Tree> {
    let grammar = languages::grammar_parsing(language)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&grammar).ok()?;
    languages::parsed(&mut parser, language, text.as_bytes())
}

fn imports_by(language: &str, statement: Node, contents: &[u8]) -> Vec<WrittenImport> {
    match statement.kind() {
        "import_from_statement" | "import_statement" if language == "python" => {
            imports_by_python(statement, contents)
        }
        "import_statement" if is_a_script(language) => imports_by_a_script(statement, contents),
        _ => Vec::new(),
    }
}

fn imports_by_python(statement: Node, contents: &[u8]) -> Vec<WrittenImport> {
    let text_of = |node: Node| node.utf8_text(contents).unwrap_or_default().to_string();
    let from = statement.child_by_field_name("module_name").map(text_of);
    let mut cursor = statement.walk();
    statement
        .children_by_field_name("name", &mut cursor)
        .filter_map(|named| {
            let (name, alias) = match named.kind() {
                "aliased_import" => (
                    text_of(named.child_by_field_name("name")?),
                    named.child_by_field_name("alias").map(text_of),
                ),
                _ => (text_of(named), None),
            };
            Some(match &from {
                Some(module) => WrittenImport {
                    binds: alias.unwrap_or_else(|| name.clone()),
                    module: module.clone(),
                    what: Imported::Named(name),
                },
                None => WrittenImport {
                    // `import a.b` gives a name to `a` alone.
                    binds: alias.unwrap_or_else(|| {
                        name.split('.').next().unwrap_or(name.as_str()).to_string()
                    }),
                    module: name,
                    what: Imported::TheModule,
                },
            })
        })
        .collect()
}

fn imports_by_a_script(statement: Node, contents: &[u8]) -> Vec<WrittenImport> {
    let text_of = |node: Node| node.utf8_text(contents).unwrap_or_default().to_string();
    let mut found = Vec::new();
    let mut cursor = statement.walk();
    for clause in statement.named_children(&mut cursor) {
        let source = clause
            .child_by_field_name("source")
            .or_else(|| statement.child_by_field_name("source"));
        let Some(module) =
            source.map(|source| text_of(source).trim_matches(['"', '\'', '`']).to_string())
        else {
            continue;
        };
        let mut add = |binds: String, what: Imported| {
            found.push(WrittenImport {
                binds,
                module: module.clone(),
                what,
            });
        };
        if clause.kind() == "import_require_clause" {
            if let Some(name) = clause.named_child(0) {
                add(text_of(name), Imported::TheModule);
            }
            continue;
        }
        if clause.kind() != "import_clause" {
            continue;
        }
        let mut parts = clause.walk();
        for part in clause.named_children(&mut parts) {
            match part.kind() {
                "identifier" => add(text_of(part), Imported::TheDefault),
                "namespace_import" => {
                    if let Some(name) = part.named_child(0) {
                        add(text_of(name), Imported::TheModule);
                    }
                }
                "named_imports" => {
                    let mut specifiers = part.walk();
                    for specifier in part.named_children(&mut specifiers) {
                        let Some(name) = specifier.child_by_field_name("name").map(text_of) else {
                            continue;
                        };
                        let binds = specifier
                            .child_by_field_name("alias")
                            .map_or_else(|| name.clone(), text_of);
                        let what = match name.as_str() {
                            "default" => Imported::TheDefault,
                            _ => Imported::Named(name),
                        };
                        add(binds, what);
                    }
                }
                _ => {}
            }
        }
    }
    found
}

/// Every name that a pattern of Python, TypeScript or JavaScript binds.
fn names_in_a_pattern(pattern: Node, contents: &[u8], into: &mut HashSet<String>) {
    match pattern.kind() {
        "identifier" | "type_identifier" | "shorthand_property_identifier_pattern" => {
            into.extend(pattern.utf8_text(contents).ok().map(str::to_string));
        }
        "attribute"
        | "subscript"
        | "call"
        | "member_expression"
        | "subscript_expression"
        | "property_identifier"
        | "computed_property_name" => {}
        "pair_pattern" => {
            if let Some(value) = pattern.child_by_field_name("value") {
                names_in_a_pattern(value, contents, into);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(left) = pattern.child_by_field_name("left") {
                names_in_a_pattern(left, contents, into);
            }
        }
        _ => {
            let mut cursor = pattern.walk();
            for part in pattern.named_children(&mut cursor) {
                names_in_a_pattern(part, contents, into);
            }
        }
    }
}

/// One named node of a tree, with what a question about it needs to know of the nodes
/// around: asking the tree itself for a parent starts from the root each time.
pub(crate) struct Step<'tree> {
    pub(crate) node: Node<'tree>,
    pub(crate) field: Option<&'tree str>,
    pub(crate) parent: usize,
}

pub(crate) struct Walk<'tree, 'text> {
    pub(crate) steps: Vec<Step<'tree>>,
    contents: &'text [u8],
}

impl<'tree, 'text> Walk<'tree, 'text> {
    /// Every named node, each before what is inside it.
    pub(crate) fn over(root: Node<'tree>, contents: &'text [u8]) -> Self {
        let mut steps = vec![Step {
            node: root,
            field: None,
            parent: 0,
        }];
        let mut around = vec![0];
        let mut cursor = root.walk();
        let mut has_more = cursor.goto_first_child();
        while has_more {
            let node = cursor.node();
            if node.is_named() {
                let at = steps.len();
                steps.push(Step {
                    node,
                    field: cursor.field_name(),
                    parent: around.last().copied().unwrap_or_default(),
                });
                if cursor.goto_first_child() {
                    around.push(at);
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    has_more = false;
                    break;
                }
                around.pop();
            }
        }
        Self { steps, contents }
    }

    pub(crate) fn text_of(&self, node: Node) -> &'text str {
        node.utf8_text(self.contents).unwrap_or_default()
    }

    pub(crate) fn parent_of(&self, step: &Step<'tree>) -> &Step<'tree> {
        // The root is its own parent, and is always there.
        self.steps.get(step.parent).unwrap_or(&self.steps[0])
    }

    pub(crate) fn kind_around(&self, step: &Step<'tree>) -> &'tree str {
        self.parent_of(step).node.kind()
    }

    pub(crate) fn is_inside(
        &self,
        step: &Step<'tree>,
        is_the_one: impl Fn(&Step<'tree>) -> bool,
    ) -> bool {
        let mut current = step;
        while current.parent != 0 {
            current = self.parent_of(current);
            if is_the_one(current) {
                return true;
            }
        }
        false
    }
}

#[derive(Default)]
struct Collected<'text> {
    contents: &'text [u8],
    locals: LocalNames,
    known: HashSet<String>,
    names: Vec<UnknownName>,
    by_name: HashMap<(String, Option<String>), usize>,
    taken_whole: Vec<String>,
}

impl<'text> Collected<'text> {
    fn text_of(&self, node: Node) -> &'text str {
        node.utf8_text(self.contents).unwrap_or_default()
    }

    fn knows(&mut self, names: impl IntoIterator<Item = impl Into<String>>) {
        self.known.extend(names.into_iter().map(Into::into));
    }

    fn is_known(&self, name: Node) -> bool {
        let text = self.text_of(name);
        self.known.contains(text)
            || self.locals.meaning_of(text, name.start_byte()) != InScope::NotLocal
    }

    fn uses(&mut self, name: Node, how: Use, member: Option<Node>) {
        self.uses_in(name, how, member, None, false);
    }

    fn uses_in(
        &mut self,
        name: Node,
        how: Use,
        member: Option<Node>,
        scope: Option<String>,
        may_be_known: bool,
    ) {
        let text = self.text_of(name);
        if text.is_empty() || (scope.is_none() && self.is_known(name)) {
            return;
        }
        let selected = member.map(|member| self.text_of(member).to_string());
        let end = member.map_or(name.end_byte(), |member| member.end_byte());
        let at = match self.by_name.get(&(text.to_string(), scope.clone())) {
            Some(at) => *at,
            None => {
                let at = self.names.len();
                self.names.push(UnknownName {
                    name: text.to_string(),
                    scope: scope.clone(),
                    uses: BTreeSet::new(),
                    members: Vec::new(),
                    written: Vec::new(),
                    within: Vec::new(),
                    may_be_known: true,
                });
                self.by_name.insert((text.to_string(), scope), at);
                at
            }
        };
        let Some(unknown) = self.names.get_mut(at) else {
            return;
        };
        unknown.uses.insert(how);
        unknown.written.push(name.start_byte()..end);
        // One use that nothing else can explain is enough to be sure.
        unknown.may_be_known &= may_be_known;
        if let Some(selected) = selected
            && unknown.members.len() < MOST_MEMBERS
            && !unknown.members.contains(&selected)
        {
            unknown.members.push(selected);
        }
    }

    fn read_go(&mut self, walk: &Walk, text: &str) {
        if let Some(grammar) = go_packages::grammar() {
            self.knows(
                go_packages::imports_of(text, grammar)
                    .into_iter()
                    .map(|import| import.binds),
            );
        }
        for step in &walk.steps {
            match step.node.kind() {
                "identifier" | "type_identifier" if step.field == Some("name") => {
                    let declares = matches!(
                        walk.kind_around(step),
                        "function_declaration"
                            | "var_spec"
                            | "const_spec"
                            | "type_spec"
                            | "type_alias"
                    );
                    let is_in_a_body =
                        || walk.is_inside(step, |around| around.node.kind() == "block");
                    if declares && !is_in_a_body() {
                        self.knows([walk.text_of(step.node)]);
                    }
                }
                "import_spec" => {
                    let name = step.node.child_by_field_name("name");
                    if name.is_some_and(|name| walk.text_of(name) == ".")
                        && let Some(path) = step.node.child_by_field_name("path")
                    {
                        let path = walk.text_of(path).trim_matches(['"', '`']);
                        self.taken_whole.push(path.to_string());
                    }
                }
                _ => {}
            }
        }
        for step in &walk.steps {
            let (package, member) = match step.node.kind() {
                "selector_expression" => ("operand", "field"),
                "qualified_type" => ("package", "name"),
                _ => continue,
            };
            let (Some(package), Some(member)) = (
                step.node.child_by_field_name(package),
                step.node.child_by_field_name(member),
            ) else {
                continue;
            };
            if matches!(package.kind(), "identifier" | "package_identifier")
                && walk.text_of(member).starts_with(char::is_uppercase)
            {
                self.uses(package, Use::Qualifier, Some(member));
            }
        }
    }

    fn read_java(&mut self, walk: &Walk) {
        self.knows(OF_JAVA_LANG.iter().copied());
        if let Some(root) = walk.steps.first() {
            for said in said_in("java", root.node, walk.contents) {
                match said.what {
                    What::Imports | What::ImportsAMember => self.knows([said.name]),
                    What::ImportsAll => self.taken_whole.push(said.means),
                    _ => {}
                }
            }
        }
        for step in &walk.steps {
            let declares = step.field == Some("name")
                && (per_language::declares_a_type("java", walk.kind_around(step))
                    || matches!(
                        walk.kind_around(step),
                        "variable_declarator" | "enum_constant" | "formal_parameter"
                    ));
            if declares {
                self.knows([walk.text_of(step.node)]);
            }
        }
        for step in &walk.steps {
            let node = step.node;
            let around = walk.parent_of(step);
            let is_the_first = around.node.named_child(0) == Some(node);
            let text = walk.text_of(node);
            if !text.starts_with(char::is_uppercase) {
                continue;
            }
            match (node.kind(), around.node.kind(), step.field) {
                ("type_identifier", "type_parameter", _) => {}
                ("type_identifier", "scoped_type_identifier", _) => {
                    if is_the_first {
                        self.uses(node, Use::Qualifier, around.node.named_child(1));
                    }
                }
                ("type_identifier", _, _) => self.uses(node, Use::Type, None),
                ("identifier", "marker_annotation" | "annotation", Some("name")) => {
                    self.uses(node, Use::Type, None);
                }
                ("identifier", "method_invocation" | "field_access", Some("object")) => {
                    let member = match around.node.kind() {
                        "method_invocation" => "name",
                        _ => "field",
                    };
                    // `LIMIT.next()` may be a constant that a base class declares.
                    let may_be_a_constant = !text.contains(char::is_lowercase);
                    let member = around.node.child_by_field_name(member);
                    self.uses_in(node, Use::Qualifier, member, None, may_be_a_constant);
                }
                ("identifier", "method_reference", _) if is_the_first => {
                    self.uses(node, Use::Qualifier, None);
                }
                _ => {}
            }
        }
    }

    fn read_python(&mut self, walk: &Walk) {
        self.knows(OF_PYTHON_ITSELF.iter().copied());
        for step in &walk.steps {
            self.known
                .extend(bound_by_python(walk, step).into_iter().map(str::to_string));
            self.known.extend(
                imports_by("python", step.node, walk.contents)
                    .into_iter()
                    .map(|import| import.binds),
            );
            if step.node.kind() == "wildcard_import"
                && let Some(module) = walk.parent_of(step).node.child_by_field_name("module_name")
            {
                self.taken_whole.push(walk.text_of(module).to_string());
            }
        }
        for step in &walk.steps {
            let node = step.node;
            if node.kind() != "identifier" {
                continue;
            }
            let around = walk.parent_of(step);
            let text = walk.text_of(node);
            if text == "_" || (text.starts_with("__") && text.ends_with("__")) {
                continue;
            }
            match (around.node.kind(), step.field) {
                ("attribute", Some("attribute"))
                | ("keyword_argument", Some("name"))
                | (
                    "aliased_import" | "import_prefix" | "keyword_pattern" | "splat_pattern"
                    | "global_statement" | "nonlocal_statement" | "ERROR",
                    _,
                ) => {}
                ("attribute", Some("object")) => {
                    let member = around.node.child_by_field_name("attribute");
                    self.uses(node, Use::Qualifier, member);
                }
                ("dotted_name", _) => {
                    let is_a_pattern = matches!(
                        walk.kind_around(around),
                        "class_pattern" | "case_pattern" | "keyword_pattern"
                    );
                    if is_a_pattern && around.node.named_child(0) == Some(node) {
                        match around.node.named_child(1) {
                            Some(member) => self.uses(node, Use::Qualifier, Some(member)),
                            None => self.uses(node, Use::Type, None),
                        }
                    }
                }
                ("type", _) => self.uses(node, Use::Type, None),
                _ => self.uses(node, Use::Value, None),
            }
        }
    }

    fn read_rust(&mut self, walk: &Walk) {
        self.knows(OF_RUST_ITSELF.iter().copied());
        let mut macros = HashSet::new();
        for step in &walk.steps {
            let node = step.node;
            match node.kind() {
                "use_declaration" => {
                    for said in said_by_a_use(node, walk.contents) {
                        match said.what {
                            What::ImportsAll => self.taken_whole.push(said.means),
                            _ => {
                                macros.insert(said.name.clone());
                                self.knows([said.name]);
                            }
                        }
                    }
                }
                "extern_crate_declaration" => {
                    let named = node
                        .child_by_field_name("alias")
                        .or_else(|| node.child_by_field_name("name"));
                    self.knows(named.map(|name| walk.text_of(name)));
                }
                // What a macro between the items is given may be what it declares.
                "identifier"
                    if walk.kind_around(step) == "token_tree"
                        && !walk.is_inside(step, |around| {
                            matches!(around.node.kind(), "block" | "attribute")
                        }) =>
                {
                    self.knows([walk.text_of(node)]);
                }
                kind if RUST_ITEMS.contains(&kind) => {
                    if let Some(name) = node.child_by_field_name("name") {
                        match kind {
                            "macro_definition" => {
                                macros.insert(walk.text_of(name).to_string());
                            }
                            _ => self.knows([walk.text_of(name)]),
                        }
                    }
                }
                _ => {}
            }
        }

        for step in &walk.steps {
            let node = step.node;
            let around = walk.parent_of(step);
            let text = walk.text_of(node);
            let in_the_prelude = |is_a_macro: bool| in_the_rust_prelude(text, is_a_macro).is_some();
            match (node.kind(), around.node.kind(), step.field) {
                (
                    "type_identifier",
                    "scoped_type_identifier"
                    | "type_parameter"
                    | "associated_type"
                    | "type_binding"
                    | "const_parameter",
                    Some("name"),
                ) => {}
                ("type_identifier", kind, Some("name")) if RUST_ITEMS.contains(&kind) => {}
                ("type_identifier", _, _) if !in_the_prelude(false) => {
                    self.uses(node, Use::Type, None);
                }
                ("identifier", "token_tree", _) => {
                    let after = node.next_sibling().map(|token| walk.text_of(token));
                    let before = node.prev_sibling().map(|token| walk.text_of(token));
                    if is_in_a_derive(walk, step) {
                        let is_a_path = after == Some("::") || before == Some("::");
                        let is_of_the_library = derived_from_the_rust_library(text).is_some();
                        if !is_a_path && !is_of_the_library {
                            self.uses(node, Use::Derive, None);
                        }
                    } else if after == Some("::")
                        && !matches!(before, Some("::" | "."))
                        && text.starts_with(char::is_uppercase)
                        && !in_the_prelude(false)
                        && !is_in_an_attribute(walk, step)
                    {
                        self.uses(node, Use::Qualifier, node.next_named_sibling());
                    }
                }
                ("identifier", "macro_invocation", Some("macro")) => {
                    if !in_the_prelude(true) && !macros.contains(text) {
                        // What `macro_rules!` declares may be in scope with no import.
                        let known = std::mem::take(&mut self.known);
                        self.uses_in(node, Use::Macro, None, None, true);
                        self.known = known;
                    }
                }
                ("identifier", "scoped_identifier" | "scoped_type_identifier", Some("path")) => {
                    let is_in_a_use = walk.is_inside(step, |around| {
                        matches!(
                            around.node.kind(),
                            "use_declaration" | "visibility_modifier"
                        )
                    });
                    if !is_in_a_use && !in_the_prelude(false) {
                        let member = around.node.child_by_field_name("name");
                        // A crate the manifest names.
                        let may_be_a_crate = !text.starts_with(char::is_uppercase);
                        self.uses_in(node, Use::Qualifier, member, None, may_be_a_crate);
                    }
                }
                (
                    "identifier",
                    "scoped_identifier"
                    | "scoped_use_list"
                    | "use_list"
                    | "use_as_clause"
                    | "use_wildcard"
                    | "use_declaration"
                    | "extern_crate_declaration"
                    | "attribute"
                    | "enum_variant"
                    | "lifetime"
                    | "label"
                    | "ERROR",
                    _,
                ) => {}
                ("identifier", kind, Some("name")) if RUST_ITEMS.contains(&kind) => {}
                ("identifier", _, _) if !in_the_prelude(false) => {
                    self.uses(node, Use::Value, None);
                }
                _ => {}
            }
        }

        let Some(root) = walk.steps.first() else {
            return;
        };
        for unknown in &mut self.names {
            let mut around = unknown.written.iter().filter_map(|place| {
                let word = root
                    .node
                    .descendant_for_byte_range(place.start, place.start)?;
                Some(inline_modules_around(word, walk.contents))
            });
            let first = around.next().unwrap_or_default();
            unknown.within = around.fold(first, |shared, modules| {
                shared
                    .into_iter()
                    .zip(modules)
                    .take_while(|(one, other)| one == other)
                    .map(|(one, _)| one)
                    .collect()
            });
        }
    }

    fn read_c(&mut self, walk: &Walk, language: &str) -> Result<()> {
        // The outline of the file has its macros, its constants and its types.
        let readable = languages::readable_named(language)?;
        let mut parser = tree_sitter::Parser::new();
        let declared = definitions::in_file("", walk.contents, readable, &mut parser)?;
        self.knows(declared.into_iter().map(|one| one.name));
        for step in &walk.steps {
            self.known.extend(per_language::names_bound_in_a_scope(
                language,
                step.node,
                walk.contents,
            ));
            if step.field == Some("name") && walk.kind_around(step) == "enumerator" {
                self.knows([walk.text_of(step.node)]);
            }
        }
        if let Some(root) = walk.steps.first() {
            for said in said_in(language, root.node, walk.contents) {
                match said.what {
                    What::ImportsAll => self.taken_whole.push(said.means),
                    What::Imports => self.knows([said.name]),
                    _ => {}
                }
            }
        }
        for step in &walk.steps {
            let node = step.node;
            let around = walk.parent_of(step);
            match (node.kind(), around.node.kind(), step.field) {
                (kind, "qualified_identifier", Some("name")) => {
                    let name = match kind {
                        "identifier" | "type_identifier" => Some(node),
                        "template_type" | "template_function" => node.child_by_field_name("name"),
                        _ => None,
                    };
                    // `void Till::go() {` declares `go`, and lacks no more than `Till`.
                    let is_declared_here = around.field == Some("declarator")
                        && walk.kind_around(around) == "function_declarator";
                    if let Some(name) = name.filter(|_| !is_declared_here) {
                        let scope = last_scope_of(walk, around);
                        self.uses_in(name, how_c_uses(name), None, scope, false);
                    }
                }
                ("namespace_identifier", "qualified_identifier", Some("scope")) => {
                    // Nearly always a namespace, which no header is asked for.
                    let member = around.node.child_by_field_name("name");
                    self.uses_in(node, Use::Qualifier, member, None, true);
                }
                (_, "template_type" | "template_function", Some("name"))
                    if walk.kind_around(around) == "qualified_identifier"
                        && around.field == Some("name") => {}
                (
                    _,
                    "preproc_def"
                    | "preproc_function_def"
                    | "preproc_params"
                    | "preproc_defined"
                    | "preproc_ifdef"
                    | "preproc_if"
                    | "preproc_elif"
                    | "attribute"
                    | "using_declaration"
                    | "namespace_definition"
                    | "namespace_alias_definition"
                    | "nested_namespace_specifier"
                    | "ERROR",
                    _,
                ) => {}
                ("type_identifier" | "identifier", _, _) => {
                    self.uses(node, how_c_uses(node), None);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn read_a_script(&mut self, walk: &Walk) {
        self.knows(OF_EVERY_SCRIPT.iter().copied());
        for step in &walk.steps {
            bound_by_a_script(walk, step, &mut self.known);
            self.known.extend(
                imports_by("typescript", step.node, walk.contents)
                    .into_iter()
                    .map(|import| import.binds),
            );
        }
        for step in &walk.steps {
            let node = step.node;
            let around = walk.parent_of(step);
            let text = walk.text_of(node);
            if !matches!(
                node.kind(),
                "identifier" | "type_identifier" | "shorthand_property_identifier"
            ) {
                continue;
            }
            let mut uses = |how: Use, member: Option<Node>| {
                self.uses_in(node, how, member, None, is_of_the_page(text));
            };
            match (around.node.kind(), step.field) {
                (
                    "import_specifier"
                    | "import_clause"
                    | "namespace_import"
                    | "infer_type"
                    | "import_require_clause"
                    | "ERROR",
                    _,
                )
                | ("nested_type_identifier", Some("name")) => {}
                ("export_specifier", field) => {
                    let is_handed_on = walk.is_inside(step, |around| {
                        around.node.kind() == "export_statement"
                            && around.node.child_by_field_name("source").is_some()
                    });
                    if field == Some("name") && !is_handed_on {
                        uses(Use::Value, None);
                    }
                }
                ("nested_type_identifier", _) => {
                    let member = around.node.child_by_field_name("name");
                    uses(Use::Qualifier, member);
                }
                ("member_expression" | "nested_identifier", Some("object")) => {
                    let member = around.node.child_by_field_name("property");
                    uses(Use::Qualifier, member);
                }
                (
                    "jsx_opening_element" | "jsx_closing_element" | "jsx_self_closing_element",
                    Some("name"),
                ) => {
                    if text.starts_with(char::is_uppercase) {
                        uses(Use::Value, None);
                    }
                }
                _ => {
                    let how = match node.kind() {
                        "type_identifier" => Use::Type,
                        _ => Use::Value,
                    };
                    uses(how, None);
                }
            }
        }
    }
}

fn how_c_uses(name: Node) -> Use {
    match name.kind() {
        "type_identifier" => Use::Type,
        _ => Use::Value,
    }
}

/// The name in front of the last `::` of a C++ path.
fn last_scope_of(walk: &Walk, qualified: &Step) -> Option<String> {
    let scope = qualified.node.child_by_field_name("scope")?;
    let named = scope.child_by_field_name("name").unwrap_or(scope);
    Some(walk.text_of(named).to_string())
}

fn is_in_an_attribute(walk: &Walk, step: &Step) -> bool {
    walk.is_inside(step, |around| around.node.kind() == "attribute")
}

fn is_in_a_derive(walk: &Walk, step: &Step) -> bool {
    walk.is_inside(step, |around| {
        around.node.kind() == "attribute"
            && around
                .node
                .named_child(0)
                .is_some_and(|name| walk.text_of(name) == "derive")
    })
}

/// What one node of a Python tree gives names to, wherever in the file they are seen.
fn bound_by_python<'text>(walk: &Walk<'_, 'text>, step: &Step) -> HashSet<&'text str> {
    let node = step.node;
    let mut names = HashSet::new();
    let mut bind = |pattern: Option<Node>| {
        let mut waiting: Vec<Node> = pattern.into_iter().collect();
        while let Some(node) = waiting.pop() {
            match node.kind() {
                "identifier" => {
                    names.insert(walk.text_of(node));
                }
                "attribute" | "subscript" | "call" => {}
                _ => {
                    let mut cursor = node.walk();
                    waiting.extend(node.named_children(&mut cursor));
                }
            }
        }
    };
    let field = |name: &str| node.child_by_field_name(name);
    let first_name_in = |mut node: Node<'_>| loop {
        if node.kind() == "identifier" {
            return Some(walk.text_of(node));
        }
        match node.named_child(0) {
            Some(inside) => node = inside,
            None => return None,
        }
    };
    let mut found = Vec::new();
    match node.kind() {
        "function_definition" | "class_definition" => {
            bind(field("name"));
            if let Some(parameters) = field("type_parameters") {
                let mut cursor = parameters.walk();
                found.extend(
                    parameters
                        .named_children(&mut cursor)
                        .filter_map(first_name_in),
                );
            }
        }
        "type_alias_statement" => {
            if let Some(left) = field("left") {
                found.extend(first_name_in(left));
                let parameters = left.named_child(0).and_then(|named| named.named_child(1));
                if let Some(parameters) = parameters {
                    let mut cursor = parameters.walk();
                    found.extend(
                        parameters
                            .named_children(&mut cursor)
                            .filter_map(first_name_in),
                    );
                }
            }
        }
        "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
            bind(field("left"));
        }
        "named_expression" => bind(field("name")),
        "as_pattern_target" | "splat_pattern" | "global_statement" | "nonlocal_statement" => {
            bind(Some(node));
        }
        "parameters" | "lambda_parameters" => {
            let mut cursor = node.walk();
            for parameter in node.named_children(&mut cursor) {
                bind(match parameter.kind() {
                    "default_parameter" | "typed_default_parameter" => {
                        parameter.child_by_field_name("name")
                    }
                    "typed_parameter" => parameter.named_child(0),
                    _ => Some(parameter),
                });
            }
        }
        // `case held:` and `case Shelf(width=held):` give a name, and `case color.RED:`
        // does not.
        "dotted_name" if node.named_child_count() == 1 => {
            if matches!(walk.kind_around(step), "case_pattern" | "keyword_pattern") {
                bind(Some(node));
            }
        }
        // The `as` of a `case`; everywhere else what it gives a name to is a target.
        "as_pattern" => {
            let last = node
                .named_child_count()
                .checked_sub(1)
                .and_then(|last| node.named_child(last as u32));
            bind(last.filter(|last| last.kind() == "identifier"));
        }
        _ => {}
    }
    names.extend(found);
    names
}

/// The same for one of TypeScript or JavaScript.
fn bound_by_a_script(walk: &Walk, step: &Step, into: &mut HashSet<String>) {
    let node = step.node;
    let field = match node.kind() {
        "variable_declarator"
        | "function_declaration"
        | "generator_function_declaration"
        | "function_expression"
        | "generator_function"
        | "function_signature"
        | "class_declaration"
        | "abstract_class_declaration"
        | "class"
        | "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration"
        | "internal_module"
        | "module"
        | "type_parameter"
        | "mapped_type_clause"
        | "index_signature" => "name",
        "required_parameter" | "optional_parameter" => "pattern",
        "arrow_function" | "catch_clause" => "parameter",
        "for_in_statement" => "left",
        // One member of an enum is written in the value of another.
        "property_identifier"
            if matches!(walk.kind_around(step), "enum_body" | "enum_assignment") =>
        {
            into.insert(walk.text_of(node).to_string());
            return;
        }
        "infer_type" | "import_alias" => {
            if let Some(name) = node.named_child(0) {
                names_in_a_pattern(name, walk.contents, into);
            }
            return;
        }
        _ => return,
    };
    if let Some(bound) = node.child_by_field_name(field) {
        names_in_a_pattern(bound, walk.contents, into);
    }
}

/// Whether a browser or the usual runners of tests may declare this for every script. Many a
/// project has a `Text` or a `Request` of its own, so it may be either.
pub fn is_of_the_page(name: &str) -> bool {
    let is_an_element = name.starts_with("HTML") || name.starts_with("SVG");
    is_an_element && name.ends_with("Element")
        || name.ends_with("Event")
        || OF_THE_PAGE.contains(&name)
}

const OF_RUST_ITSELF: &[&str] = &[
    "Self",
    "alloc",
    "bool",
    "char",
    "core",
    "crate",
    "f32",
    "f64",
    "i128",
    "i16",
    "i32",
    "i64",
    "i8",
    "isize",
    "proc_macro",
    "self",
    "std",
    "str",
    "super",
    "u128",
    "u16",
    "u32",
    "u64",
    "u8",
    "usize",
];

const OF_PYTHON_ITSELF: &[&str] = &[
    "ArithmeticError",
    "AssertionError",
    "AttributeError",
    "BaseException",
    "BaseExceptionGroup",
    "BlockingIOError",
    "BrokenPipeError",
    "BufferError",
    "BytesWarning",
    "ChildProcessError",
    "ConnectionAbortedError",
    "ConnectionError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "DeprecationWarning",
    "EOFError",
    "Ellipsis",
    "EncodingWarning",
    "EnvironmentError",
    "Exception",
    "ExceptionGroup",
    "False",
    "FileExistsError",
    "FileNotFoundError",
    "FloatingPointError",
    "FutureWarning",
    "GeneratorExit",
    "IOError",
    "ImportError",
    "ImportWarning",
    "IndentationError",
    "IndexError",
    "InterruptedError",
    "IsADirectoryError",
    "KeyError",
    "KeyboardInterrupt",
    "LookupError",
    "MemoryError",
    "ModuleNotFoundError",
    "NameError",
    "None",
    "NotADirectoryError",
    "NotImplemented",
    "NotImplementedError",
    "OSError",
    "OverflowError",
    "PendingDeprecationWarning",
    "PermissionError",
    "ProcessLookupError",
    "RecursionError",
    "ReferenceError",
    "ResourceWarning",
    "RuntimeError",
    "RuntimeWarning",
    "StopAsyncIteration",
    "StopIteration",
    "SyntaxError",
    "SyntaxWarning",
    "SystemError",
    "SystemExit",
    "TabError",
    "TimeoutError",
    "True",
    "TypeError",
    "UnboundLocalError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
    "UnicodeError",
    "UnicodeTranslateError",
    "UnicodeWarning",
    "UserWarning",
    "ValueError",
    "Warning",
    "WindowsError",
    "ZeroDivisionError",
    "abs",
    "aiter",
    "all",
    "anext",
    "any",
    "ascii",
    "bin",
    "bool",
    "breakpoint",
    "bytearray",
    "bytes",
    "callable",
    "chr",
    "classmethod",
    "cls",
    "compile",
    "complex",
    "copyright",
    "credits",
    "delattr",
    "dict",
    "dir",
    "divmod",
    "enumerate",
    "eval",
    "exec",
    "exit",
    "filter",
    "float",
    "format",
    "frozenset",
    "getattr",
    "globals",
    "hasattr",
    "hash",
    "help",
    "hex",
    "id",
    "input",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "license",
    "list",
    "locals",
    "map",
    "max",
    "memoryview",
    "min",
    "next",
    "object",
    "oct",
    "open",
    "ord",
    "pow",
    "print",
    "property",
    "quit",
    "range",
    "repr",
    "reveal_locals",
    "reveal_type",
    "reversed",
    "round",
    "self",
    "set",
    "setattr",
    "slice",
    "sorted",
    "staticmethod",
    "str",
    "sum",
    "super",
    "tuple",
    "type",
    "vars",
    "zip",
];

/// What the language and Node.js declare for every script.
const OF_EVERY_SCRIPT: &[&str] = &[
    "AggregateError",
    "Array",
    "ArrayBuffer",
    "ArrayLike",
    "AsyncGenerator",
    "AsyncIterable",
    "AsyncIterableIterator",
    "AsyncIterator",
    "Atomics",
    "Awaited",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Boolean",
    "Buffer",
    "Capitalize",
    "ConstructorParameters",
    "DataView",
    "Date",
    "Error",
    "EvalError",
    "Exclude",
    "Extract",
    "FinalizationRegistry",
    "Float32Array",
    "Float64Array",
    "Function",
    "Generator",
    "Infinity",
    "InstanceType",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "Intl",
    "Iterable",
    "IterableIterator",
    "Iterator",
    "JSON",
    "Lowercase",
    "Map",
    "Math",
    "NaN",
    "NonNullable",
    "Number",
    "Object",
    "Omit",
    "OmitThisParameter",
    "Parameters",
    "Partial",
    "Pick",
    "Promise",
    "PromiseLike",
    "PropertyKey",
    "Proxy",
    "RangeError",
    "Readonly",
    "ReadonlyArray",
    "ReadonlyMap",
    "ReadonlySet",
    "Record",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "RegExpExecArray",
    "RegExpMatchArray",
    "Required",
    "ReturnType",
    "Set",
    "SharedArrayBuffer",
    "String",
    "Symbol",
    "SyntaxError",
    "TextDecoder",
    "TextEncoder",
    "ThisParameterType",
    "ThisType",
    "TypeError",
    "URIError",
    "URL",
    "URLSearchParams",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Uncapitalize",
    "Uppercase",
    "WeakMap",
    "WeakRef",
    "WeakSet",
    "WebAssembly",
    "__dirname",
    "__filename",
    "arguments",
    "atob",
    "btoa",
    "clearImmediate",
    "clearInterval",
    "clearTimeout",
    "console",
    "decodeURI",
    "decodeURIComponent",
    "encodeURI",
    "encodeURIComponent",
    "escape",
    "eval",
    "exports",
    "fetch",
    "global",
    "globalThis",
    "isFinite",
    "isNaN",
    "module",
    "parseFloat",
    "parseInt",
    "process",
    "queueMicrotask",
    "require",
    "setImmediate",
    "setInterval",
    "setTimeout",
    "structuredClone",
    "undefined",
    "unescape",
];

const OF_THE_PAGE: &[&str] = &[
    "AbortController",
    "AbortSignal",
    "Audio",
    "AudioContext",
    "Blob",
    "BroadcastChannel",
    "CSS",
    "CanvasRenderingContext2D",
    "Crypto",
    "CustomEvent",
    "DOMException",
    "DOMParser",
    "DOMRect",
    "DataTransfer",
    "Document",
    "DocumentFragment",
    "Element",
    "EventSource",
    "EventTarget",
    "File",
    "FileList",
    "FileReader",
    "FormData",
    "Headers",
    "Image",
    "ImageData",
    "IntersectionObserver",
    "JSX",
    "Location",
    "MessageChannel",
    "MutationObserver",
    "Node",
    "NodeJS",
    "NodeList",
    "Notification",
    "Performance",
    "PerformanceObserver",
    "ReadableStream",
    "Request",
    "RequestInit",
    "ResizeObserver",
    "Response",
    "SharedWorker",
    "Storage",
    "Text",
    "TransformStream",
    "WebSocket",
    "Window",
    "Worker",
    "WritableStream",
    "XMLHttpRequest",
    "afterAll",
    "afterEach",
    "alert",
    "beforeAll",
    "beforeEach",
    "cancelAnimationFrame",
    "confirm",
    "crypto",
    "customElements",
    "describe",
    "document",
    "expect",
    "getComputedStyle",
    "history",
    "indexedDB",
    "it",
    "jest",
    "localStorage",
    "location",
    "matchMedia",
    "name",
    "navigator",
    "performance",
    "prompt",
    "requestAnimationFrame",
    "screen",
    "self",
    "sessionStorage",
    "suite",
    "test",
    "vi",
    "window",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every unknown name with what is selected from it, in the order of the text.
    fn unknown_in(language: &str, text: &str) -> Vec<String> {
        UnknownNames::in_text(language, text)
            .expect("the text parses")
            .names
            .into_iter()
            .map(|unknown| {
                let mut told = match unknown.scope {
                    Some(scope) => format!("{scope}::{}", unknown.name),
                    None => unknown.name,
                };
                for member in unknown.members {
                    told.push('.');
                    told.push_str(&member);
                }
                told
            })
            .collect()
    }

    #[test]
    fn a_go_file_lacks_the_packages_it_names_and_does_not_import() {
        for (text, expected) in [
            (
                "package till\n\nfunc open() {\n\tstock.NewShelf()\n\tvar one stock.Shelf\n}\n",
                vec!["stock.NewShelf.Shelf"],
            ),
            (
                "package till\n\nimport \"example.com/shop/stock\"\n\nfunc open() { stock.NewShelf() }\n",
                vec![],
            ),
            (
                "package till\n\nimport st \"example.com/shop/stock\"\n\nfunc open() { st.NewShelf() }\n",
                vec![],
            ),
            (
                "package till\n\nfunc open(stock Till) { stock.NewShelf() }\n",
                vec![],
            ),
            (
                "package till\n\nfunc open() { stock.NewShelf() }\n\nvar stock Till\n",
                vec![],
            ),
            (
                "package till\n\nfunc one() { var stock Till; stock.Go() }\n\nfunc two() { stock.Go() }\n",
                vec!["stock.Go"],
            ),
            (
                "package till\n\n// stock.NewShelf\nvar text = \"stock.NewShelf\"\nvar held = till.shelf\n",
                vec![],
            ),
        ] {
            assert_eq!(unknown_in("go", text), expected, "{text}");
        }
    }

    #[test]
    fn a_java_file_lacks_the_types_nothing_in_it_explains() {
        for (text, expected) in [
            (
                "package a;\nimport b.Known;\nclass Till<T extends Bound> extends Base {\n  Shelf held = Bin.open(LIMIT);\n  T one; Known two; String three; Inner four;\n  class Inner {}\n}\n",
                vec!["Bound", "Base", "Shelf", "Bin.open"],
            ),
            (
                "class Till {\n  Map.Entry<String, Row> held;\n  java.util.List<Row> all;\n  @Marked void f() { this.Shelf = Color.RED; }\n}\n",
                vec!["Map.Entry", "Row", "Marked", "Color.RED"],
            ),
            (
                "class Till {\n  // Shelf\n  String held = \"Shelf\";\n  void f(Deep d) { d.Shelf(); LIMIT.next(); }\n}\n",
                vec!["Deep", "LIMIT.next"],
            ),
        ] {
            assert_eq!(unknown_in("java", text), expected, "{text}");
        }
        let unknown = UnknownNames::in_text(
            "java",
            "import java.util.*;\nclass Till { void f() { LIMIT.next(); Shelf.open(); } }\n",
        )
        .expect("the text parses");
        assert_eq!(unknown.taken_whole, ["java.util"]);
        let sure: Vec<bool> = unknown.names.iter().map(|one| !one.may_be_known).collect();
        assert_eq!(sure, [false, true], "a constant may come from a base class");
    }

    #[test]
    fn a_python_file_lacks_what_no_scope_of_it_binds() {
        for (text, expected) in [
            (
                "def run(count, *rest, key=Default()):\n    return Shelf(count).open(width=wide)\n",
                vec!["Default", "Shelf", "wide"],
            ),
            (
                "from stock import Shelf as Held\nimport os.path\nos.getcwd()\nHeld()\nShelf()\n",
                vec!["Shelf"],
            ),
            (
                "def one():\n    return later()\n\ndef later():\n    pass\n",
                vec![],
            ),
            (
                "class Till(Base):\n    held: Bin = None\n    def sell(self) -> Receipt:\n        self.held = json.dumps(self.name)\n        return len(self.held)\n",
                vec!["Base", "Bin", "Receipt", "json.dumps"],
            ),
            (
                "with open(name) as (one, two):\n    pass\ntry:\n    pass\nexcept Trouble as trouble:\n    print(trouble, one, f\"{Shown!r}\")\n[each for each in every if each]\n",
                vec!["name", "Trouble", "Shown", "every"],
            ),
            (
                "match held:\n    case Point(x=0, y=down) | [first, *others]:\n        print(down, first, others)\n    case color.RED as red:\n        print(red)\n    case other:\n        print(other)\n",
                vec!["held", "Point", "color.RED"],
            ),
            (
                "def first[T: Bound](given: list[T]) -> T:\n    \"\"\"Shelf\"\"\"\n    # Shelf\n    return given[0]\n\ntype Pair[K] = tuple[K, K]\n",
                vec!["Bound"],
            ),
        ] {
            assert_eq!(unknown_in("python", text), expected, "{text}");
        }
        let unknown = UnknownNames::in_text("python", "from .stock import *\nShelf()\n")
            .expect("the text parses");
        assert_eq!(unknown.taken_whole, [".stock"]);
    }

    #[test]
    fn a_rust_file_lacks_what_no_item_or_use_of_it_names() {
        for (text, expected) in [
            (
                "use crate::a::{B, c::D as E};\nfn go(b: B, e: E, d: D) -> Option<Shelf> { open_it(LIMIT, b) }\n",
                vec!["D", "Shelf", "open_it", "LIMIT"],
            ),
            (
                "fn go() { let held = Shelf { width: 1 }; held.sweep(); Color::Red; stock::take(); HashMap::<Key, u32>::new(); }\nstruct Shelf { width: usize }\n",
                vec!["Color.Red", "stock.take", "HashMap", "Key"],
            ),
            (
                "#[derive(Clone, Serialize)]\n#[serde(rename = \"a\")]\nstruct Held<T: Bound>(Vec<T>);\nimpl<T> Display for Held<T> { type Item = T; }\n",
                vec!["Serialize", "Bound", "Display"],
            ),
            (
                "fn go() { info!(\"{}\", Shelf::new()); println!(\"Bin\"); std::mem::swap(a, b); }\nactions!(editor, [Foo]);\nfn on(_: &Foo) {}\n",
                vec!["info", "Shelf.new", "a", "b", "actions"],
            ),
            (
                "fn go() { use crate::stock::Shelf; Shelf::new(); }\n// Bin\nconst TEXT: &str = \"Bin\";\n",
                vec![],
            ),
        ] {
            assert_eq!(unknown_in("rust", text), expected, "{text}");
        }
        let text = "fn go() { Near::new(); }\nmod tests {\n    fn a() { Near::new(); Far::new(); }\n    mod deep { fn b() { Far::new(); } }\n}\n";
        let unknown = UnknownNames::in_text("rust", text).expect("the text parses");
        let within: Vec<_> = unknown
            .names
            .iter()
            .map(|one| (one.name.as_str(), one.within.join("::")))
            .collect();
        assert_eq!(
            within,
            [("Near", String::new()), ("Far", "tests".to_string())]
        );
    }

    #[test]
    fn a_script_lacks_what_it_neither_binds_nor_imports() {
        for (language, text, expected) in [
            (
                "typescript",
                "import { Bin as Box } from \"./bin\";\nexport function open(held: Shelf, { width, key: wide = WIDE }: Size): Box {\n  return make(held.width, width, wide, Math.max(1, 2));\n}\n",
                vec!["Shelf", "WIDE", "Size", "make"],
            ),
            (
                "typescript",
                "type Held<T extends Bound> = { [K in keyof T]: Row<K> };\ntype One = Held<string> extends Array<infer U> ? U : never;\nconst all = { short, key: value, other() {} };\nstock.open();\nlet one: ns.Kind;\n",
                vec!["Bound", "Row", "short", "value", "stock.open", "ns.Kind"],
            ),
            (
                "tsx",
                "export const View = () => <div onClick={run}><Row wide /><Held.Part>{shown}</Held.Part></div>;\n",
                vec!["run", "Row", "Held.Part", "shown"],
            ),
            (
                "javascript",
                "import Shelf, * as all from \"./shelf\";\n// Bin\nfor (const one of all.list) { try { Shelf(one, \"Bin\"); } catch (trouble) { console.log(trouble); } }\nlater();\nfunction later() {}\n",
                vec![],
            ),
        ] {
            assert_eq!(unknown_in(language, text), expected, "{text}");
        }
    }

    #[test]
    fn a_c_file_lacks_what_it_does_not_declare_itself() {
        for (language, text, expected) in [
            (
                "c",
                "#define WIDE 1\nstruct near { int a; };\nint go(struct near *n, shelf *s) { int one = WIDE; return sweep(s, one, DEEP); }\n",
                vec!["shelf", "sweep", "DEEP"],
            ),
            (
                "cpp",
                "using namespace shop;\nclass Bin;\nvoid Till::go(Row row) { shop::Shelf shelf; Bin *bin; auto made = std::make_unique<Wide>(); row.sweep(); }\n",
                vec![
                    "Till.go",
                    "Row",
                    "shop.Shelf",
                    "shop::Shelf",
                    "std.make_unique<Wide>",
                    "std::make_unique",
                    "Wide",
                ],
            ),
        ] {
            assert_eq!(unknown_in(language, text), expected, "{text}");
        }
    }

    #[test]
    fn a_script_says_what_others_can_import_from_it() {
        let text = "export class Shelf {}\nexport const one = 1, { two } = held;\nexport default function open() {}\nconst hidden = 1;\nexport { hidden as shown };\nexport { Bin } from \"./bin\";\nexport type Size = number;\n";
        let named = |name: &str| (name.to_string(), Imported::Named(name.to_string()));
        assert_eq!(
            exports_written_in("typescript", text),
            [
                named("Bin"),
                named("Shelf"),
                named("Size"),
                named("one"),
                ("open".to_string(), Imported::TheDefault),
                named("shown"),
                named("two"),
            ]
        );
        assert_eq!(
            exports_written_in("tsx", "const View = 1;\nexport default View;\n"),
            [("View".to_string(), Imported::TheDefault)]
        );
    }
}
