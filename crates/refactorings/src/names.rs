use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use semantic_index::scopes::{InScope, LocalNames};
use tree_sitter::Node;
use util::ResultExt as _;

use crate::syntax::{
    Language, children, field_of, is_a_comprehension, is_a_function, is_a_name, is_a_string, walk,
};

/// Something a file binds a name to below its top level: a variable, a parameter, a local type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub name: String,
    pub declared: Range<usize>,
    /// Every place that means it, the declaration among them, in order.
    pub places: Vec<Range<usize>>,
    /// Where its name written means it, unless something nearer is called the same.
    pub seen_over: Range<usize>,
    pub is_a_type: bool,
    /// Bound at the top level of a script or in the body of a class.
    pub is_global: bool,
    /// The strings that read it by its name, as `"{total}"` does in Rust.
    pub in_strings: Vec<Range<usize>>,
}

#[derive(Debug, Default)]
pub struct Names {
    variables: Vec<Variable>,
    /// Which of them is written at a byte.
    at: HashMap<usize, usize>,
}

impl Names {
    /// `readable` is the text as it was parsed, `text` the one of the file. Both are of one
    /// length.
    pub fn read(
        language: Language,
        grammar: &str,
        readable: &[u8],
        text: &str,
        root: Node,
    ) -> Result<Self> {
        let mut names = match language {
            Language::Python | Language::JavaScript | Language::TypeScript => {
                Scopes::read(language, text, root)
            }
            _ => Self::of_the_index(&LocalNames::in_text(grammar, readable)?, text, root),
        };
        if language == Language::Rust {
            names.find_those_in_strings(text, root);
        }
        for variable in &mut names.variables {
            variable.places.sort_by_key(|place| place.start);
            variable.places.dedup();
        }
        Ok(names)
    }

    pub fn at(&self, start: usize) -> Option<usize> {
        self.at.get(&start).copied()
    }

    pub fn get(&self, id: usize) -> Option<&Variable> {
        self.variables.get(id)
    }

    pub fn all(&self) -> impl Iterator<Item = (usize, &Variable)> {
        self.variables.iter().enumerate()
    }

    /// The variable that `name` would mean if it were written at `offset`.
    pub fn seen_from(&self, name: &str, offset: usize) -> Option<usize> {
        self.variables
            .iter()
            .enumerate()
            .filter(|(_, variable)| {
                variable.name == name
                    && variable.seen_over.start <= offset
                    && offset <= variable.seen_over.end
            })
            .max_by_key(|(_, variable)| {
                (
                    variable.seen_over.start,
                    std::cmp::Reverse(variable.seen_over.end),
                )
            })
            .map(|(id, _)| id)
    }

    fn of_the_index(local_names: &LocalNames, text: &str, root: Node) -> Self {
        let mut names = Self::default();
        let mut by_declaration: HashMap<usize, usize> = HashMap::new();
        walk(root, &mut |node| {
            // A label shares no names with anything else.
            if node.is_extra() || matches!(node.kind(), "lifetime" | "label") {
                return false;
            }
            if node.child_count() > 0 || !node.is_named() {
                return true;
            }
            let InScope::Local(local) = local_names.meaning_of("", node.start_byte()) else {
                return false;
            };
            let id = *by_declaration
                .entry(local.declared.start)
                .or_insert_with(|| {
                    names.variables.push(Variable {
                        name: text
                            .get(local.declared.clone())
                            .unwrap_or_default()
                            .to_string(),
                        declared: local.declared.clone(),
                        places: Vec::new(),
                        seen_over: local.seen_over.clone(),
                        is_a_type: local.is_a_type,
                        is_global: false,
                        in_strings: Vec::new(),
                    });
                    names.variables.len() - 1
                });
            if let Some(variable) = names.variables.get_mut(id) {
                variable.places.push(node.byte_range());
                names.at.insert(node.start_byte(), id);
            }
            false
        });
        names
    }

    fn find_those_in_strings(&mut self, text: &str, root: Node) {
        static IN_A_FORMAT: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r"\{([a-z_][A-Za-z0-9_]*)\s*[:}]").log_err());
        let Some(pattern) = IN_A_FORMAT.as_ref() else {
            return;
        };
        let mut found = Vec::new();
        walk(root, &mut |node| {
            if !is_a_string(node) {
                return true;
            }
            if !is_given_to_a_macro(node, text) {
                return false;
            }
            let string = text.get(node.byte_range()).unwrap_or_default();
            for captures in pattern.captures_iter(string) {
                let Some(name) = captures.get(1) else {
                    continue;
                };
                let is_escaped = string
                    .get(..name.start())
                    .is_some_and(|before| before.ends_with("{{"));
                if !is_escaped && let Some(id) = self.seen_from(name.as_str(), node.start_byte()) {
                    let start = node.start_byte() + name.start();
                    found.push((id, start..start + name.as_str().len()));
                }
            }
            false
        });
        for (id, place) in found {
            if let Some(variable) = self.variables.get_mut(id) {
                variable.in_strings.push(place);
            }
        }
    }
}

/// The text still has the sign of the macro that the tree was built without.
fn is_given_to_a_macro(node: Node, text: &str) -> bool {
    node.parent()
        .and_then(|arguments| arguments.parent())
        .and_then(|call| call.child_by_field_name("function"))
        .and_then(|function| text.get(function.end_byte()..))
        .is_some_and(|after| after.starts_with('!'))
}

/// One scope of a script: JavaScript and Python see a name over the whole of the scope that
/// binds it, wherever in it that is written.
struct Scope<'a> {
    around: Option<usize>,
    over: Range<usize>,
    kind: ScopeKind,
    names: HashMap<&'a str, usize>,
    /// `global` and `nonlocal`.
    bound_outside: HashSet<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    File,
    Class,
    Function,
    Block,
}

/// Where a place binds its name.
enum Bound {
    Here,
    InTheFunction,
}

struct Scopes<'a> {
    language: Language,
    text: &'a str,
    scopes: Vec<Scope<'a>>,
    names: Names,
}

impl<'a> Scopes<'a> {
    fn read(language: Language, text: &'a str, root: Node) -> Names {
        let mut scopes = Self {
            language,
            text,
            scopes: vec![Scope {
                around: None,
                over: root.byte_range(),
                kind: ScopeKind::File,
                names: HashMap::new(),
                bound_outside: HashSet::new(),
            }],
            names: Names::default(),
        };
        // First every binding, since a name may be read above the place that binds it.
        let mut read = Vec::new();
        let mut waiting = vec![(root, 0)];
        while let Some((node, scope)) = waiting.pop() {
            if node.is_extra() {
                continue;
            }
            if is_a_name(node) {
                scopes.bind(node, scope);
                read.push((node, scope));
                continue;
            }
            if matches!(node.kind(), "global_statement" | "nonlocal_statement") {
                if let Some(scope) = scopes.scopes.get_mut(scope) {
                    scope.bound_outside.extend(
                        children(node)
                            .into_iter()
                            .filter_map(|name| text.get(name.byte_range())),
                    );
                }
                continue;
            }
            let inside = scopes.opened_by(node, scope);
            let mut parts = children(node);
            parts.reverse();
            for part in parts {
                let belongs_outside =
                    inside != scope && scopes.is_read_outside(node, part) && node != root;
                waiting.push((part, if belongs_outside { scope } else { inside }));
            }
        }
        for (node, scope) in read {
            if scopes.names.at.contains_key(&node.start_byte()) || !scopes.is_a_reference(node) {
                continue;
            }
            let Some(name) = text.get(node.byte_range()) else {
                continue;
            };
            if let Some(id) = scopes.meant(name, scope)
                && let Some(variable) = scopes.names.variables.get_mut(id)
            {
                variable.places.push(node.byte_range());
                scopes.names.at.insert(node.start_byte(), id);
            }
        }
        scopes.names
    }

    fn opened_by(&mut self, node: Node, around: usize) -> usize {
        let kind = match node.kind() {
            "class_definition" => ScopeKind::Class,
            _ if is_a_function(node) => ScopeKind::Function,
            _ if is_a_comprehension(node) => ScopeKind::Block,
            "statement_block" | "for_statement" | "for_in_statement" | "switch_body"
            | "catch_clause"
                if self.language.is_a_script() =>
            {
                ScopeKind::Block
            }
            _ => return around,
        };
        self.scopes.push(Scope {
            around: Some(around),
            over: node.byte_range(),
            kind,
            names: HashMap::new(),
            bound_outside: HashSet::new(),
        });
        self.scopes.len() - 1
    }

    /// Whether a part of the node that opens a scope sees nothing of what it binds.
    fn is_read_outside(&self, opener: Node, part: Node) -> bool {
        let field = field_of(part);
        match opener.kind() {
            "function_declaration" | "generator_function_declaration" | "class_definition" => {
                matches!(field, Some("name" | "superclasses"))
            }
            "function_definition" => matches!(field, Some("name" | "return_type")),
            _ => false,
        }
    }

    fn function_of(&self, mut scope: usize) -> usize {
        while let Some(held) = self.scopes.get(scope) {
            match held.around {
                Some(around) if held.kind == ScopeKind::Block => scope = around,
                _ => break,
            }
        }
        scope
    }

    fn bind(&mut self, node: Node, scope: usize) {
        let Some(bound) = self.binding(node) else {
            return;
        };
        let scope = match bound {
            Bound::Here => scope,
            Bound::InTheFunction => self.function_of(scope),
        };
        let Some(name) = self.text.get(node.byte_range()) else {
            return;
        };
        let Some(held) = self.scopes.get_mut(scope) else {
            return;
        };
        if held.bound_outside.contains(name) || name == "_" && self.language == Language::Python {
            return;
        }
        let variables = &mut self.names.variables;
        let id = *held.names.entry(name).or_insert_with(|| {
            variables.push(Variable {
                name: name.to_string(),
                declared: node.byte_range(),
                places: Vec::new(),
                seen_over: held.over.clone(),
                is_a_type: false,
                is_global: matches!(held.kind, ScopeKind::File | ScopeKind::Class),
                in_strings: Vec::new(),
            });
            variables.len() - 1
        });
        if let Some(variable) = variables.get_mut(id) {
            variable.places.push(node.byte_range());
            self.names.at.insert(node.start_byte(), id);
        }
    }

    fn meant(&self, name: &str, from: usize) -> Option<usize> {
        let mut scope = Some(from);
        let mut is_the_first = true;
        while let Some(held) = scope.and_then(|at| self.scopes.get(at)) {
            // A method does not see what the body of its class binds.
            if (held.kind != ScopeKind::Class || is_the_first)
                && !held.bound_outside.contains(name)
                && let Some(id) = held.names.get(name)
            {
                return Some(*id);
            }
            is_the_first = false;
            scope = held.around;
        }
        None
    }

    fn binding(&self, node: Node) -> Option<Bound> {
        let mut part = node;
        loop {
            let around = part.parent()?;
            let field = field_of(part);
            let holds_a_pattern = match around.kind() {
                "pattern_list"
                | "tuple_pattern"
                | "list_pattern"
                | "list_splat_pattern"
                | "dictionary_splat_pattern"
                | "typed_parameter"
                | "as_pattern_target"
                | "object_pattern"
                | "array_pattern"
                | "rest_pattern" => field != Some("type"),
                "pair_pattern" => field == Some("value"),
                "object_assignment_pattern" | "assignment_pattern" => field == Some("left"),
                _ => false,
            };
            if holds_a_pattern {
                part = around;
                continue;
            }
            return match self.language {
                Language::Python => Self::binding_in_python(node, part, around, field),
                _ => Self::binding_in_a_script(around, field),
            };
        }
    }

    fn binding_in_python(
        node: Node,
        part: Node,
        around: Node,
        field: Option<&str>,
    ) -> Option<Bound> {
        let is_bound = match around.kind() {
            "parameters" | "lambda_parameters" => true,
            "default_parameter" | "typed_default_parameter" => field == Some("name"),
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                field == Some("left")
            }
            "named_expression" if field == Some("name") => return Some(Bound::InTheFunction),
            "as_pattern" => field == Some("alias"),
            "function_definition" | "class_definition" => field == Some("name"),
            "aliased_import" => field == Some("alias"),
            "dotted_name" => {
                let holder = around.parent()?;
                let is_the_first = children(around).first() == Some(&part);
                match holder.kind() {
                    "import_statement" => is_the_first,
                    "import_from_statement" => field_of(around) == Some("name"),
                    "case_pattern" => children(around).len() == 1,
                    _ => false,
                }
            }
            _ => false,
        };
        (is_bound && is_a_name(node)).then_some(Bound::Here)
    }

    fn binding_in_a_script(around: Node, field: Option<&str>) -> Option<Bound> {
        match around.kind() {
            "variable_declarator" if field == Some("name") => match around.parent()?.kind() {
                "variable_declaration" => Some(Bound::InTheFunction),
                _ => Some(Bound::Here),
            },
            "required_parameter" | "optional_parameter" => {
                (field == Some("pattern")).then_some(Bound::Here)
            }
            "arrow_function" | "catch_clause" => {
                (field == Some("parameter")).then_some(Bound::Here)
            }
            "for_in_statement" if field == Some("left") => {
                let kind = around.child_by_field_name("kind")?;
                Some(match kind.kind() {
                    "var" => Bound::InTheFunction,
                    _ => Bound::Here,
                })
            }
            "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "enum_declaration" => (field == Some("name")).then_some(Bound::Here),
            "import_clause" | "namespace_import" | "formal_parameters" => Some(Bound::Here),
            "import_specifier" => {
                let is_renamed = around.child_by_field_name("alias").is_some();
                (field == Some("alias") || !is_renamed).then_some(Bound::Here)
            }
            _ => None,
        }
    }

    fn is_a_reference(&self, node: Node) -> bool {
        let Some(around) = node.parent() else {
            return false;
        };
        match (around.kind(), field_of(node)) {
            ("attribute", Some("attribute"))
            | ("keyword_argument", Some("name"))
            | ("import_specifier", _)
            | ("import_clause", _) => false,
            ("dotted_name", _) => !matches!(
                around.parent().map(|holder| holder.kind()),
                Some("import_statement" | "import_from_statement" | "aliased_import")
            ),
            _ => true,
        }
    }
}
