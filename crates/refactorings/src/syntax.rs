use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::LazyLock;

use anyhow::{Context as _, Result};
use regex::Regex;
use semantic_index::languages;
use tree_sitter::{Node, Tree};
use util::ResultExt as _;

use crate::names::Names;
use crate::types::Type;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    C,
    Cpp,
    Go,
    Java,
    JavaScript,
    Python,
    Rust,
    TypeScript,
}

impl Language {
    /// `grammar` is a language as the index names it.
    pub fn of_grammar(grammar: &str) -> Option<Self> {
        Some(match grammar {
            "c" => Self::C,
            "cpp" => Self::Cpp,
            "go" => Self::Go,
            "java" => Self::Java,
            "javascript" => Self::JavaScript,
            "python" => Self::Python,
            "rust" => Self::Rust,
            "typescript" | "tsx" => Self::TypeScript,
            _ => return None,
        })
    }

    pub fn is_a_script(self) -> bool {
        matches!(self, Self::JavaScript | Self::TypeScript)
    }

    pub fn is_c_or_cpp(self) -> bool {
        matches!(self, Self::C | Self::Cpp)
    }

    pub fn writes_types(self) -> bool {
        !matches!(self, Self::JavaScript | Self::Python)
    }

    /// Whether assigning a structure copies it, so that a change of the copy is not seen in
    /// what it was copied from.
    pub fn copies_structures(self) -> bool {
        matches!(self, Self::C | Self::Cpp | Self::Go | Self::Rust)
    }
}

/// A text with its syntax tree and what its names mean.
pub struct SourceFile {
    pub language: Language,
    pub text: String,
    pub names: Names,
    /// What one level of indentation is where the text itself does not show it.
    pub indentation: String,
    /// The types of the variables that were asked for already. One that is being worked out is
    /// here without a type, so that `let x = x` ends.
    pub known_types: RefCell<HashMap<usize, Option<Type>>>,
    /// Other files of the project, read for the types they declare.
    pub others: Vec<SourceFile>,
    /// The names of what neither this file nor the others declare.
    pub missed: RefCell<BTreeSet<String>>,
    /// The types of the members of types that were asked for already.
    pub known_members: RefCell<HashMap<(String, String), Option<Type>>>,
    /// The variables that were asked for already, and whether other code has a way to them.
    pub lent: RefCell<HashMap<usize, bool>>,
    pub functions: OnceCell<HashMap<String, Vec<Range<usize>>>>,
    pub constants: OnceCell<HashMap<String, bool>>,
    tree: Tree,
}

/// Rust gives the arguments of a macro as bare tokens. These macros take expressions, so they
/// are read as the calls they look like.
static MACROS_LIKE_CALLS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:anyhow|assert|assert_eq|assert_ne|bail|dbg|debug|debug_assert|debug_assert_eq|debug_assert_ne|ensure|eprint|eprintln|error|format|format_args|info|panic|print|println|todo|trace|unimplemented|unreachable|warn|write|writeln)!\s*\(",
    )
    .log_err()
});

impl SourceFile {
    /// Nothing for a language there are no refactorings for.
    pub fn read(grammar: &str, text: String, indentation: String) -> Result<Option<Self>> {
        let Some(language) = Language::of_grammar(grammar) else {
            return Ok(None);
        };
        let mut readable = text.clone().into_bytes();
        if language == Language::Rust
            && let Some(macros) = MACROS_LIKE_CALLS.as_ref()
        {
            for found in macros.find_iter(&text) {
                let sign = found.as_str().find('!').map(|at| found.start() + at);
                if let Some(sign) = sign.and_then(|at| readable.get_mut(at)) {
                    *sign = b' ';
                }
            }
        }
        let mut parser = tree_sitter::Parser::new();
        let parsed_by = languages::grammar_parsing(grammar)
            .with_context(|| format!("the editor ships no grammar for {grammar}"))?;
        parser
            .set_language(&parsed_by)
            .with_context(|| format!("loading the {grammar} grammar"))?;
        let tree = languages::parsed(&mut parser, grammar, &readable)
            .with_context(|| format!("parsing this {grammar} text"))?;
        let names = Names::read(language, grammar, &readable, &text, tree.root_node())?;
        Ok(Some(Self {
            language,
            text,
            names,
            indentation,
            known_types: RefCell::default(),
            others: Vec::new(),
            missed: RefCell::default(),
            known_members: RefCell::default(),
            lent: RefCell::default(),
            functions: OnceCell::new(),
            constants: OnceCell::new(),
            tree,
        }))
    }

    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    pub fn text_of(&self, node: Node) -> &str {
        self.text_in(node.byte_range())
    }

    pub fn text_in(&self, range: Range<usize>) -> &str {
        self.text.get(range).unwrap_or_default()
    }

    /// The text of an expression on one line and not longer than a message can hold.
    pub fn quoted(&self, node: Node) -> String {
        self.quoted_in(node.byte_range())
    }

    pub fn quoted_in(&self, range: Range<usize>) -> String {
        const LONGEST: usize = 40;
        let mut text = self
            .text_in(range)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.chars().count() > LONGEST {
            text = text.chars().take(LONGEST).collect::<String>() + "…";
        }
        format!("`{text}`")
    }

    pub fn line_of(&self, offset: usize) -> usize {
        1 + self
            .text_in(0..offset)
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
    }

    pub fn start_of_line(&self, offset: usize) -> usize {
        self.text_in(0..offset).rfind('\n').map_or(0, |at| at + 1)
    }

    /// The end of the line `offset` is on, its line break included.
    pub fn end_of_line(&self, offset: usize) -> usize {
        self.text
            .get(offset..)
            .and_then(|rest| rest.find('\n'))
            .map_or(self.text.len(), |at| offset + at + 1)
    }

    /// The blanks the line of `offset` starts with.
    pub fn indentation_at(&self, offset: usize) -> &str {
        let line = self.text_in(self.start_of_line(offset)..self.text.len());
        let blanks = line
            .find(|character| character != ' ' && character != '\t')
            .unwrap_or(line.len());
        line.get(..blanks).unwrap_or_default()
    }

    pub fn is_first_on_its_line(&self, offset: usize) -> bool {
        self.text_in(self.start_of_line(offset)..offset)
            .chars()
            .all(char::is_whitespace)
    }

    pub fn node_over(&self, range: Range<usize>) -> Option<Node<'_>> {
        self.root()
            .named_descendant_for_byte_range(range.start, range.end)
    }

    /// The function or method, closures included, that `node` is in.
    pub fn function_around<'tree>(&self, node: Node<'tree>) -> Option<Node<'tree>> {
        ancestors(node).find(|around| is_a_function(*around))
    }

    /// The same, but the outermost one that is not itself inside a function.
    pub fn outermost_function_around<'tree>(&self, node: Node<'tree>) -> Option<Node<'tree>> {
        ancestors(node)
            .filter(|around| is_a_function(*around))
            .last()
    }

    /// The outermost function around, or the whole file outside of any.
    pub fn whole_function_around<'tree>(&'tree self, node: Node<'tree>) -> Node<'tree> {
        self.outermost_function_around(node)
            .unwrap_or_else(|| self.root())
    }

    /// One level of indentation as the body of this function shows it.
    pub fn level_of(&self, function: Node) -> Option<&str> {
        let body = function.child_by_field_name("body")?;
        let list = match children(body)[..] {
            [list] if list.kind() == "statement_list" => list,
            _ => body,
        };
        let first = children(list).first()?.start_byte();
        let outer = self.indentation_at(function.start_byte());
        self.is_first_on_its_line(first)
            .then(|| self.indentation_at(first).strip_prefix(outer))
            .flatten()
            .filter(|level| !level.is_empty())
    }

    /// The same for the functions around `node`, or what the settings say.
    pub fn level_around(&self, node: Node) -> &str {
        ancestors(node)
            .filter(|around| is_a_function(*around))
            .find_map(|function| self.level_of(function))
            .unwrap_or(&self.indentation)
    }

    /// Whether statements of this file end with a semicolon.
    pub fn ends_statements_with_semicolons(&self) -> bool {
        match self.language {
            Language::Go | Language::Python => false,
            Language::JavaScript | Language::TypeScript => {
                let mut answer = None;
                walk(self.root(), &mut |node| {
                    if answer.is_none()
                        && matches!(
                            node.kind(),
                            "expression_statement"
                                | "lexical_declaration"
                                | "import_statement"
                                | "return_statement"
                        )
                    {
                        answer = Some(self.text_of(node).ends_with(';'));
                    }
                    answer.is_none()
                });
                answer.unwrap_or(true)
            }
            _ => true,
        }
    }

    /// Whether both are written the same, whatever blanks and comments stand between.
    pub fn is_written_the_same(&self, one: Node, other: Node) -> bool {
        one.kind_id() == other.kind_id()
            && one.descendant_count() == other.descendant_count()
            && self.tokens_of(one) == self.tokens_of(other)
    }

    /// The texts an expression is made of, without blanks and comments.
    fn tokens_of<'a>(&'a self, node: Node) -> Vec<&'a str> {
        let mut tokens = Vec::new();
        walk(node, &mut |part| {
            if part.is_extra() {
                return false;
            }
            let is_whole = part.child_count() == 0 || holds_text(part);
            if is_whole {
                tokens.push(self.text_of(part));
            }
            !is_whole
        });
        tokens
    }
}

/// Whether a part of the text of a node is in none of the nodes inside of it.
fn holds_text(node: Node) -> bool {
    matches!(
        node.kind(),
        "string_content"
            | "format_specifier"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "string_literal"
            | "char_literal"
            | "character_literal"
            | "regex"
    )
}

/// The named parts of a node, without comments.
pub fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect()
}

pub fn children_called<'tree>(node: Node<'tree>, field: &str) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.children_by_field_name(field, &mut cursor).collect()
}

pub fn has_child_of_kind(node: Node, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| child.kind() == kind)
}

/// What the node around calls this part of it.
pub fn field_of(node: Node<'_>) -> Option<&str> {
    let around = node.parent()?;
    let mut cursor = around.walk();
    // A block may have thousands of children.
    cursor.goto_first_child_for_byte(node.start_byte())?;
    loop {
        if cursor.node() == node {
            return cursor.field_name();
        }
        if !cursor.goto_next_sibling() {
            return None;
        }
    }
}

/// From the node around `node` outwards.
pub fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), |around| around.parent())
}

pub fn is_inside(inner: Node, outer: Node) -> bool {
    outer.start_byte() <= inner.start_byte() && inner.end_byte() <= outer.end_byte()
}

/// Shows `visit` the node and all there is in it in the order of the text. What is in a node is
/// left out when `visit` says no.
pub fn walk<'tree>(node: Node<'tree>, visit: &mut dyn FnMut(Node<'tree>) -> bool) {
    let mut waiting = vec![node];
    while let Some(node) = waiting.pop() {
        if visit(node) {
            let mut cursor = node.walk();
            let parts = node.children(&mut cursor).collect::<Vec<_>>();
            waiting.extend(parts.into_iter().rev());
        }
    }
}

pub fn is_a_name(node: Node) -> bool {
    matches!(
        node.kind(),
        "identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "shorthand_field_identifier"
    )
}

/// `for_each_entry(entry, list) { … }` is a loop made by a macro, and C knows of no function inside
/// of another one that it could be instead.
fn is_a_loop_of_a_macro(node: Node) -> bool {
    node.kind() == "function_definition"
        && node.parent().is_some_and(|around| {
            matches!(
                around.kind(),
                "compound_statement"
                    | "case_statement"
                    | "if_statement"
                    | "else_clause"
                    | "for_statement"
                    | "while_statement"
                    | "labeled_statement"
            )
        })
}

/// What the macro that makes a loop of `body` is given: `entry` and `list` of
/// `for_each(entry, list) { … }`. Without a semicolon it is read as a call that misses one, or as a
/// function.
pub fn given_to_a_macro_loop(body: Node<'_>) -> Option<Node<'_>> {
    if body.kind() != "compound_statement" {
        return None;
    }
    if let Some(around) = body.parent().filter(|around| is_a_loop_of_a_macro(*around)) {
        return around
            .child_by_field_name("declarator")?
            .child_by_field_name("parameters");
    }
    let before = body
        .prev_named_sibling()
        .filter(|before| before.kind() == "expression_statement")?;
    let mut cursor = before.walk();
    let misses_its_end = before
        .children(&mut cursor)
        .any(|part| part.kind() == ";" && part.is_missing());
    let call = children(before).first().copied()?;
    (misses_its_end && call.kind() == "call_expression")
        .then(|| call.child_by_field_name("arguments"))
        .flatten()
}

pub fn is_a_function(node: Node) -> bool {
    if is_a_loop_of_a_macro(node) {
        return false;
    }
    matches!(
        node.kind(),
        "function_declaration"
            | "method_declaration"
            | "func_literal"
            | "constructor_declaration"
            | "compact_constructor_declaration"
            | "lambda_expression"
            | "function_definition"
            | "lambda"
            | "function_item"
            | "closure_expression"
            | "async_block"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
    )
}

pub fn is_a_loop(node: Node) -> bool {
    matches!(
        node.kind(),
        "for_statement"
            | "enhanced_for_statement"
            | "while_statement"
            | "do_statement"
            | "for_in_statement"
            | "for_range_loop"
            | "for_expression"
            | "while_expression"
            | "loop_expression"
    ) || is_a_loop_of_a_macro(node)
        || given_to_a_macro_loop(node).is_some()
}

/// What a `break` leaves besides a loop.
pub fn is_a_switch(language: Language, node: Node) -> bool {
    language != Language::Python
        && matches!(
            node.kind(),
            "switch_statement"
                | "switch_expression"
                | "expression_switch_statement"
                | "type_switch_statement"
                | "select_statement"
        )
}

pub fn is_a_comprehension(node: Node) -> bool {
    matches!(
        node.kind(),
        "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    )
}

/// Whether what is inside of `node` is worked out later than the node itself: a function, or a
/// generator that nobody goes through right there.
pub fn runs_later(node: Node) -> bool {
    is_a_function(node)
        || node.kind() == "generator_expression"
            && node.parent().is_none_or(|around| around.kind() != "call")
}

/// Whether `node`, somewhere inside `repeated`, is worked out only once, before the first turn.
pub fn is_worked_out_once(repeated: Node, node: Node) -> bool {
    let is_in = |field: &str, around: Node| {
        around
            .child_by_field_name(field)
            .is_some_and(|part| is_inside(node, part))
    };
    match repeated.kind() {
        "for_statement" => {
            is_in("initializer", repeated)
                || is_in("init", repeated)
                || is_in("right", repeated)
                || children(repeated)
                    .into_iter()
                    .any(|clause| match clause.kind() {
                        "for_clause" => is_in("initializer", clause),
                        "range_clause" => is_in("right", clause),
                        _ => false,
                    })
        }
        "enhanced_for_statement" | "for_expression" => is_in("value", repeated),
        "for_in_statement" | "for_range_loop" => is_in("right", repeated),
        _ => false,
    }
}

/// Whether the parts of this node are statements that follow each other.
pub fn holds_statements(language: Language, node: Node) -> bool {
    match node.kind() {
        "statement_list" => true,
        "block" => language != Language::Go,
        "module" => language == Language::Python,
        "program" => language.is_a_script(),
        "statement_block" | "switch_case" | "switch_default" => language.is_a_script(),
        "compound_statement" => true,
        "switch_block_statement_group" | "constructor_body" => language == Language::Java,
        _ => false,
    }
}

pub fn is_a_block(node: Node) -> bool {
    matches!(
        node.kind(),
        "block" | "statement_block" | "compound_statement"
    )
}

/// `a.b`: what is looked into, and the name that is looked for in it.
pub fn member(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let (object, name) = match node.kind() {
        "selector_expression" => ("operand", "field"),
        "field_access" => ("object", "field"),
        "attribute" => ("object", "attribute"),
        "member_expression" => ("object", "property"),
        "field_expression" => match node.child_by_field_name("value") {
            Some(_) => ("value", "field"),
            None => ("argument", "field"),
        },
        _ => return None,
    };
    Some((
        node.child_by_field_name(object)?,
        node.child_by_field_name(name)?,
    ))
}

/// `a[b]`: what is looked into.
pub fn indexed(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "index_expression" | "slice_expression" => node
            .child_by_field_name("operand")
            .or_else(|| children(node).first().copied()),
        "array_access" => node.child_by_field_name("array"),
        "subscript" => node.child_by_field_name("value"),
        "subscript_expression" => node
            .child_by_field_name("object")
            .or_else(|| node.child_by_field_name("argument")),
        _ => None,
    }
}

pub fn operator_of(file: &SourceFile, node: Node) -> String {
    if let Some(operator) = node.child_by_field_name("operator") {
        return file.text_of(operator).to_string();
    }
    let mut cursor = node.walk();
    let signs = node
        .children(&mut cursor)
        .filter(|child| !child.is_named() && !matches!(child.kind(), "(" | ")"))
        .map(|sign| sign.kind().to_string())
        .collect::<Vec<_>>();
    signs.first().cloned().unwrap_or_default()
}

/// `*p`: what is looked behind.
pub fn pointed_to_by<'tree>(file: &SourceFile, node: Node<'tree>) -> Option<Node<'tree>> {
    (matches!(node.kind(), "unary_expression" | "pointer_expression")
        && operator_of(file, node) == "*")
        .then(|| {
            node.child_by_field_name("operand")
                .or_else(|| node.child_by_field_name("argument"))
                .or_else(|| children(node).first().copied())
        })
        .flatten()
}

/// The expression without the parentheses around it.
pub fn without_parentheses(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let [inner] = children(node)[..] else {
            break;
        };
        node = inner;
    }
    node
}

fn is_in_brackets_of_its_own(node: Node) -> bool {
    is_a_comprehension(node)
        || matches!(
            node.kind(),
            "parenthesized_expression"
                | "argument_list"
                | "parameters"
                | "list"
                | "dictionary"
                | "set"
                | "tuple"
                | "string"
                | "interpolation"
        )
}

/// Whether a statement of Python would end in the middle of the expression, which only the
/// brackets around it have kept together.
pub fn needs_brackets_around_its_lines(file: &SourceFile, node: Node) -> bool {
    if file.language != Language::Python {
        return false;
    }
    let mut is_broken = false;
    walk(node, &mut |part| {
        if is_broken || is_in_brackets_of_its_own(part) {
            return false;
        }
        let mut cursor = part.walk();
        let mut last_ends_at = part.start_byte();
        for inner in part.children(&mut cursor) {
            is_broken |= file
                .text_in(last_ends_at..inner.start_byte())
                .contains('\n');
            if inner.kind() == "[" {
                break;
            }
            last_ends_at = inner.end_byte();
        }
        !is_broken
    });
    is_broken
}

/// Whether a line can end anywhere at this place, since there are brackets around it.
pub fn is_inside_brackets(node: Node) -> bool {
    ancestors(node)
        .take_while(|around| !around.kind().ends_with("_statement") && !is_a_block(*around))
        .any(is_in_brackets_of_its_own)
}

/// A call, taken apart.
pub struct Called<'tree> {
    /// The last name of what is called.
    pub name: Node<'tree>,
    /// What a method is called on.
    pub receiver: Option<Node<'tree>>,
    /// What stands before a `::`.
    pub scope: Option<Node<'tree>>,
    pub arguments: Vec<Node<'tree>>,
}

pub fn called(node: Node<'_>) -> Option<Called<'_>> {
    let arguments = || {
        node.child_by_field_name("arguments")
            .map(children)
            .unwrap_or_default()
    };
    match node.kind() {
        "method_invocation" => Some(Called {
            name: node.child_by_field_name("name")?,
            receiver: node.child_by_field_name("object"),
            scope: None,
            arguments: arguments(),
        }),
        "call_expression" | "call" => {
            let mut function = node.child_by_field_name("function")?;
            loop {
                function = match function.kind() {
                    "generic_function" => function.child_by_field_name("function")?,
                    "template_function" => function.child_by_field_name("name")?,
                    "non_null_expression" | "type_instantiation_expression" => {
                        children(function).first().copied()?
                    }
                    _ => break,
                };
            }
            if let Some((receiver, name)) = member(function) {
                return Some(Called {
                    name,
                    receiver: Some(receiver),
                    scope: None,
                    arguments: arguments(),
                });
            }
            let (name, scope) = match function.kind() {
                "scoped_identifier" => (
                    function.child_by_field_name("name")?,
                    function.child_by_field_name("path"),
                ),
                "qualified_identifier" => {
                    let mut name = function.child_by_field_name("name")?;
                    while name.kind() == "qualified_identifier" {
                        name = name.child_by_field_name("name")?;
                    }
                    if name.kind() == "template_function" {
                        name = name.child_by_field_name("name")?;
                    }
                    (name, function.child_by_field_name("scope"))
                }
                "identifier" => (function, None),
                _ => return None,
            };
            Some(Called {
                name,
                receiver: None,
                scope,
                arguments: arguments(),
            })
        }
        _ => None,
    }
}

/// Every place that `node` itself writes to: what is left of `=`, the `x` of `x++`, of `&mut x`
/// and of `&x` where a pointer can be written through.
pub fn written_by<'tree>(file: &SourceFile, node: Node<'tree>) -> Vec<Node<'tree>> {
    let field = |name: &str| children_called(node, name);
    let first = || children(node).first().copied().into_iter().collect();
    let targets: Vec<Node> = match node.kind() {
        "assignment_statement"
        | "assignment_expression"
        | "assignment"
        | "short_var_declaration"
        | "range_clause"
        | "receive_statement"
        | "augmented_assignment"
        | "augmented_assignment_expression"
        | "compound_assignment_expr"
        | "for_in_clause" => field("left"),
        "for_in_statement" if node.child_by_field_name("kind").is_none() => field("left"),
        "for_statement" if file.language == Language::Python => field("left"),
        "inc_statement" | "dec_statement" | "update_expression" => first(),
        "unary_expression" if file.language == Language::Go => {
            match operator_of(file, node).as_str() {
                "&" => first(),
                _ => Vec::new(),
            }
        }
        "unary_expression" if file.language.is_a_script() => {
            match operator_of(file, node).as_str() {
                "delete" => first(),
                _ => Vec::new(),
            }
        }
        "pointer_expression" => match operator_of(file, node).as_str() {
            "&" => first(),
            _ => Vec::new(),
        },
        "reference_expression" if has_child_of_kind(node, "mutable_specifier") => field("value"),
        "delete_statement" | "delete_expression" => children(node),
        "named_expression" => field("name"),
        "as_pattern" => field("alias"),
        "binary_expression"
            if file.language == Language::Cpp
                && operator_of(file, node) == ">>"
                && ancestors(node)
                    .find(|around| around.kind() != "binary_expression")
                    .is_some_and(|around| around.kind() == "expression_statement") =>
        {
            field("right")
        }
        _ => return Vec::new(),
    };
    let mut places = Vec::new();
    let mut waiting = targets;
    waiting.reverse();
    while let Some(target) = waiting.pop() {
        let is_a_container = matches!(
            target.kind(),
            "expression_list"
                | "pattern_list"
                | "tuple_pattern"
                | "list_pattern"
                | "tuple"
                | "list"
                | "array"
                | "array_pattern"
                | "object_pattern"
                | "rest_pattern"
                | "list_splat_pattern"
                | "parenthesized_expression"
                | "tuple_expression"
                | "as_pattern_target"
        );
        match target.kind() {
            "pair_pattern" => waiting.extend(target.child_by_field_name("value")),
            "object_assignment_pattern" | "assignment_pattern" => {
                waiting.extend(target.child_by_field_name("left"));
            }
            _ if is_a_container => waiting.extend(children(target).into_iter().rev()),
            _ => places.push(target),
        }
    }
    places
}

/// Whether the text of `node` is one that is worked out as a value where it stands, so that a
/// variable could be written in its place.
pub fn is_a_value(file: &SourceFile, node: Node) -> bool {
    if !is_an_expression(file.language, node) {
        return false;
    }
    let Some(around) = node.parent() else {
        return false;
    };
    if file.names_a_class_or_a_package(node) {
        return false;
    }
    let field = field_of(node);
    let language = file.language;
    match field {
        Some(
            "name" | "function" | "constructor" | "field" | "property" | "attribute" | "label"
            | "type" | "path" | "alias" | "parameters" | "parameter" | "pattern" | "declarator"
            | "macro" | "tag" | "source" | "alternatives" | "scope" | "superclasses",
        ) => return false,
        Some("key") if language != Language::Python => return false,
        _ => {}
    }
    let is_a_part_of_no_value = matches!(
        around.kind(),
        "break_statement"
            | "continue_statement"
            | "goto_statement"
            | "method_reference"
            | "inferred_parameters"
            | "global_statement"
            | "nonlocal_statement"
            | "parameters"
            | "lambda_parameters"
            | "list_splat_pattern"
            | "dictionary_splat_pattern"
            | "typed_parameter"
            | "dotted_name"
            | "aliased_import"
            | "import_from_statement"
            | "type"
            | "as_pattern_target"
            | "case_pattern"
            | "class_pattern"
            | "keyword_pattern"
            | "pattern_list"
            | "array_pattern"
            | "object_pattern"
            | "rest_pattern"
            | "concatenated_string"
            | "scoped_identifier"
            | "shorthand_field_initializer"
            | "match_pattern"
            | "tuple_pattern"
            | "tuple_struct_pattern"
            | "or_pattern"
            | "range_pattern"
            | "slice_pattern"
            | "reference_pattern"
            | "captured_pattern"
            | "attribute_item"
            | "token_tree"
            | "visibility_modifier"
            | "import_specifier"
            | "export_specifier"
            | "namespace_import"
            | "import_clause"
            | "literal_type"
            | "jsx_attribute"
            | "jsx_opening_element"
            | "jsx_closing_element"
            | "jsx_self_closing_element"
            | "switch_label"
            | "array_declarator"
            | "enumerator"
            | "bitfield_clause"
            | "template_argument_list"
            | "type_arguments"
            | "linkage_specification"
            | "annotation"
            | "annotation_argument_list"
            | "element_value_pair"
            | "structured_binding_declarator"
            | "lambda_capture_specifier"
            | "reference_declarator"
            | "import_spec"
    ) || (around.kind() == "array_type")
        || (around.kind() == "labeled_statement")
        || (around.kind() == "case_statement" && field == Some("value"))
        || (around.kind() == "pair_pattern" && field == Some("value"))
        || (matches!(
            around.kind(),
            "assignment_pattern" | "object_assignment_pattern" | "for_in_statement"
        ) && field == Some("left"))
        || (matches!(around.kind(), "jsx_element" | "jsx_fragment") && node.kind() != "jsx_text")
        || (around.kind() == "expression_statement"
            && matches!(node.kind(), "string" | "identifier"));
    if is_a_part_of_no_value {
        return false;
    }
    let measured_by = std::iter::successors(Some(around), |around| around.parent())
        .find(|around| around.kind() != "parenthesized_expression");
    if measured_by.is_some_and(|around| {
        matches!(
            around.kind(),
            "sizeof_expression" | "alignof_expression" | "decltype"
        )
    }) {
        return false;
    }
    if around.kind() == "literal_element"
        && node.kind() == "identifier"
        && field_of(around) == Some("key")
    {
        return false;
    }
    let is_a_declaration = file
        .names
        .at(node.start_byte())
        .and_then(|id| file.names.get(id))
        .is_some_and(|variable| variable.declared == node.byte_range());
    !is_a_declaration && !is_written_to(file, node)
}

/// Whether what is around `node` writes to it or takes its address.
pub fn is_written_to(file: &SourceFile, node: Node) -> bool {
    let mut around = node.parent();
    // No pattern is nested deeper by hand.
    for _ in 0..8 {
        let Some(writer) = around else {
            return false;
        };
        if written_by(file, writer).contains(&node) {
            return true;
        }
        around = writer.parent();
    }
    false
}

/// `node` and every longer path that starts with it: `a`, `a.b`, `a.b[0]`, `a.b[0].c`.
pub fn paths_from(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(Some(node), |inner| {
        inner.parent().filter(|around| {
            member(*around).is_some_and(|(object, _)| object == *inner)
                || indexed(*around) == Some(*inner)
        })
    })
}

/// Whether a part of what `node` names is written to: the `a.b` of `a.b.c = 1`.
pub fn is_written_into(file: &SourceFile, node: Node) -> bool {
    paths_from(node)
        .skip(1)
        .any(|path| is_written_to(file, path))
}

/// Whether a write to `node` also reads what was there before, as `+=` does.
pub fn is_read_when_written(file: &SourceFile, node: Node) -> bool {
    ancestors(node)
        .take(8)
        .find(|writer| written_by(file, *writer).contains(&node))
        .is_some_and(|writer| match writer.kind() {
            "assignment_statement" | "assignment_expression" => operator_of(file, writer) != "=",
            "assignment"
            | "short_var_declaration"
            | "range_clause"
            | "receive_statement"
            | "for_in_clause"
            | "for_in_statement"
            | "for_statement"
            | "named_expression"
            | "as_pattern" => false,
            _ => true,
        })
}

pub fn is_an_expression(language: Language, node: Node) -> bool {
    match node.kind() {
        "attribute" | "list" | "set" | "tuple" | "call" | "subscript" | "dictionary" => {
            language == Language::Python
        }
        "array" | "object" | "regex" => language.is_a_script(),
        // As a statement of its own it gives nothing.
        "switch_expression" => node
            .parent()
            .is_some_and(|around| !holds_statements(language, around)),
        "if_expression" | "match_expression" => node.parent().is_some_and(|around| {
            !holds_statements(language, around) && around.kind() != "expression_statement"
        }),
        "identifier" => true,
        "binary_expression"
        | "call_expression"
        | "composite_literal"
        | "false"
        | "float_literal"
        | "func_literal"
        | "imaginary_literal"
        | "index_expression"
        | "int_literal"
        | "interpreted_string_literal"
        | "nil"
        | "parenthesized_expression"
        | "raw_string_literal"
        | "rune_literal"
        | "selector_expression"
        | "slice_expression"
        | "true"
        | "type_assertion_expression"
        | "type_conversion_expression"
        | "unary_expression"
        | "array_access"
        | "array_creation_expression"
        | "assignment_expression"
        | "cast_expression"
        | "character_literal"
        | "decimal_integer_literal"
        | "hex_integer_literal"
        | "octal_integer_literal"
        | "binary_integer_literal"
        | "decimal_floating_point_literal"
        | "hex_floating_point_literal"
        | "null_literal"
        | "string_literal"
        | "field_access"
        | "instanceof_expression"
        | "lambda_expression"
        | "method_invocation"
        | "method_reference"
        | "object_creation_expression"
        | "ternary_expression"
        | "this"
        | "update_expression"
        | "class_literal"
        | "boolean_operator"
        | "comparison_operator"
        | "conditional_expression"
        | "lambda"
        | "not_operator"
        | "await"
        | "binary_operator"
        | "concatenated_string"
        | "dictionary_comprehension"
        | "float"
        | "generator_expression"
        | "integer"
        | "list_comprehension"
        | "none"
        | "set_comprehension"
        | "string"
        | "unary_operator"
        | "array_expression"
        | "async_block"
        | "await_expression"
        | "closure_expression"
        | "field_expression"
        | "macro_invocation"
        | "range_expression"
        | "reference_expression"
        | "scoped_identifier"
        | "self"
        | "struct_expression"
        | "try_expression"
        | "tuple_expression"
        | "type_cast_expression"
        | "boolean_literal"
        | "char_literal"
        | "integer_literal"
        | "arrow_function"
        | "as_expression"
        | "function_expression"
        | "member_expression"
        | "new_expression"
        | "non_null_expression"
        | "null"
        | "number"
        | "satisfies_expression"
        | "subscript_expression"
        | "template_string"
        | "undefined"
        | "jsx_element"
        | "jsx_self_closing_element"
        | "jsx_fragment"
        | "compound_literal_expression"
        | "number_literal"
        | "pointer_expression"
        | "sizeof_expression"
        | "qualified_identifier"
        | "user_defined_literal"
        | "co_await_expression" => true,
        _ => false,
    }
}

pub fn is_a_literal(node: Node) -> bool {
    matches!(
        node.kind(),
        "false"
            | "true"
            | "float_literal"
            | "int_literal"
            | "imaginary_literal"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "rune_literal"
            | "character_literal"
            | "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal"
            | "decimal_floating_point_literal"
            | "hex_floating_point_literal"
            | "string_literal"
            | "float"
            | "integer"
            | "string"
            | "boolean_literal"
            | "char_literal"
            | "integer_literal"
            | "number"
            | "number_literal"
    )
}

pub fn is_a_number(node: Node) -> bool {
    matches!(
        node.kind(),
        "float_literal"
            | "int_literal"
            | "imaginary_literal"
            | "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal"
            | "decimal_floating_point_literal"
            | "hex_floating_point_literal"
            | "float"
            | "integer"
            | "integer_literal"
            | "number"
            | "number_literal"
    )
}

pub fn is_a_string(node: Node) -> bool {
    matches!(
        node.kind(),
        "interpreted_string_literal"
            | "raw_string_literal"
            | "string_literal"
            | "string"
            | "template_string"
            | "concatenated_string"
    )
}
