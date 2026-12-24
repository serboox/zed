use std::ops::Range;

use tree_sitter::Node;

use crate::rewrite::{Edit, Rewrite, Written};
use crate::syntax::{
    Language, SourceFile, ancestors, called, children, field_of, has_child_of_kind,
    holds_statements, indexed, is_a_block, is_a_comprehension, is_a_function, is_a_literal,
    is_a_loop, is_a_name, is_a_number, is_a_value, is_an_expression, is_inside, is_worked_out_once,
    is_written_to, member, needs_brackets_around_its_lines, operator_of, pointed_to_by, walk,
    without_parentheses,
};
use crate::values::{Value, is_what_is_called};

/// Where the variable is declared.
#[derive(Debug, Clone, Copy)]
pub enum Place<'tree> {
    /// Right before this statement of a block.
    Before(Node<'tree>),
    /// This statement is a whole body without braces, which the two of them need.
    Within(Node<'tree>),
    /// This expression is what a closure or an arm of a `match` gives.
    Giving(Node<'tree>),
}

impl<'tree> Place<'tree> {
    pub fn node(self) -> Node<'tree> {
        match self {
            Self::Before(node) | Self::Within(node) | Self::Giving(node) => node,
        }
    }
}

/// The selection without the blanks and the semicolon at its ends.
pub fn trimmed(file: &SourceFile, selection: Range<usize>) -> Range<usize> {
    let text = file.text_in(selection.clone());
    let end = text
        .trim_end_matches(|character: char| character.is_whitespace() || character == ';')
        .len();
    let start = end - text.get(..end).unwrap_or_default().trim_start().len();
    selection.start + start..selection.start + end
}

/// The expression that is selected, or the one around the cursor. `wider` says how many times
/// the reader has asked for a larger one.
pub fn chosen_expression(
    file: &SourceFile,
    selection: Range<usize>,
    wider: usize,
) -> Result<Node<'_>, String> {
    let selected = trimmed(file, selection.clone());
    if selected.is_empty() {
        return expression_around(file, selection.start, wider);
    }
    let node = file
        .node_over(selected.clone())
        .filter(|node| node.byte_range() == selected)
        .ok_or("The selection is not a whole expression")?;
    let mut same_text = std::iter::once(node)
        .chain(ancestors(node))
        .take_while(|around| around.byte_range() == selected);
    if let Some(expression) = same_text.find(|node| is_a_value(file, *node)) {
        // The parentheses may belong to an `if` and not to the expression.
        return Ok(without_parentheses(expression));
    }
    let quoted = file.quoted(node);
    if is_written_to(file, node) {
        return Err(format!(
            "{quoted} is written to here, so it is not a value to give a name to"
        ));
    }
    if is_what_is_called(node) {
        return Err(format!(
            "{quoted} is what is called here: select the whole call"
        ));
    }
    Err(format!("{quoted} is not an expression with a value here"))
}

fn expression_around(file: &SourceFile, cursor: usize, wider: usize) -> Result<Node<'_>, String> {
    let is_in_a_word = |at: Option<char>| {
        at.is_some_and(|character| character.is_alphanumeric() || character == '_')
    };
    let after = file.text_in(cursor..file.text.len()).chars().next();
    let before = file.text_in(0..cursor).chars().next_back();
    let at = match before {
        Some(letter) if !is_in_a_word(after) && !letter.is_whitespace() => {
            cursor - letter.len_utf8()
        }
        _ => cursor,
    };
    let mut found: Vec<Node> = Vec::new();
    // A range of nothing would belong to what ends there.
    let mut around = file.node_over(at..(at + 1).min(file.text.len()));
    while let Some(node) = around {
        if holds_statements(file.language, node) {
            break;
        }
        let says_nothing_by_itself = is_a_name(node)
            || matches!(
                node.kind(),
                "this"
                    | "self"
                    | "nil"
                    | "null"
                    | "none"
                    | "undefined"
                    | "null_literal"
                    | "true"
                    | "false"
                    | "boolean_literal"
                    | "scoped_identifier"
                    | "qualified_identifier"
                    | "parenthesized_expression"
                    | "assignment_expression"
                    | "update_expression"
            );
        if !says_nothing_by_itself && is_a_value(file, node) {
            found.push(node);
        }
        around = node.parent();
    }
    found.get(wider).copied().ok_or_else(|| {
        match wider {
            0 => "There is no expression at the cursor to give a name to",
            _ => "There is no larger expression around the cursor",
        }
        .to_string()
    })
}

/// Where a variable for `expression` can be declared so that it is worked out where it was.
fn place_for<'tree>(file: &SourceFile, expression: Node<'tree>) -> Result<Place<'tree>, String> {
    let language = file.language;
    let mut inner = expression;
    while let Some(around) = inner.parent() {
        let field = field_of(inner);
        if holds_statements(language, around) && field != Some("value") {
            if around
                .parent()
                .is_some_and(|holder| holder.kind() == "class_definition")
            {
                return Err("A variable here would become a member of the class".to_string());
            }
            return Ok(Place::Before(inner));
        }
        let is_braced = is_a_block(inner);
        let is_an_else_if = matches!(inner.kind(), "if_statement" | "if_expression")
            && (field == Some("alternative") || around.kind() == "else_clause")
            || matches!(inner.kind(), "elif_clause" | "else_clause");
        match (around.kind(), field) {
            ("if_statement", Some("consequence" | "alternative")) | ("else_clause", _)
                if !is_braced && !is_an_else_if =>
            {
                return Ok(Place::Within(inner));
            }
            (
                "while_statement"
                | "do_statement"
                | "for_statement"
                | "for_in_statement"
                | "enhanced_for_statement"
                | "for_range_loop",
                Some("body"),
            ) if !is_braced => return Ok(Place::Within(inner)),
            ("labeled_statement", _) if language.is_c_or_cpp() => {
                return Ok(Place::Within(inner));
            }
            ("case_statement", field) if field != Some("value") => {
                return match inner.kind() {
                    "declaration" => Err(
                        "Nothing can be declared between the labels of a `switch` without braces"
                            .to_string(),
                    ),
                    _ => Ok(Place::Within(inner)),
                };
            }
            ("switch_rule", _) if !is_braced => {
                return Err("Put the body of this `case` into braces first".to_string());
            }
            ("arrow_function" | "closure_expression", Some("body"))
            | ("match_arm", Some("value"))
                if !is_braced =>
            {
                return Ok(Place::Giving(inner));
            }
            ("lambda_expression", Some("body")) if !is_braced => {
                let may_give_nothing = matches!(
                    inner.kind(),
                    "method_invocation"
                        | "object_creation_expression"
                        | "assignment_expression"
                        | "update_expression"
                );
                return match may_give_nothing {
                    true => Err("Put the body of this lambda into braces first".to_string()),
                    false => Ok(Place::Giving(inner)),
                };
            }
            (
                "switch_label"
                | "enumerator"
                | "array_declarator"
                | "bitfield_clause"
                | "template_argument_list"
                | "annotation"
                | "const_item"
                | "static_item"
                | "array_type",
                _,
            )
            | ("case_statement", Some("value")) => {
                return Err("Only a constant can stand here".to_string());
            }
            ("class_body" | "declaration_list" | "field_declaration_list", _) => break,
            (_, Some("parameters" | "parameter")) if language != Language::Python => break,
            ("explicit_constructor_invocation", _) => {
                return Err(
                    "Nothing can stand in front of the call of another constructor".to_string(),
                );
            }
            _ => {}
        }
        inner = around;
    }
    Err("There is no statement here to put a variable in front of".to_string())
}

/// The conditions of its statement that are looked at before the expression is.
fn conditions_before<'tree>(
    file: &SourceFile,
    expression: Node<'tree>,
    statement: Node<'tree>,
) -> Vec<Node<'tree>> {
    let mut conditions = Vec::new();
    let mut inner = expression;
    while inner != statement
        && let Some(around) = inner.parent()
    {
        let field = field_of(inner);
        let part = |name: &str| around.child_by_field_name(name);
        match (around.kind(), field) {
            ("binary_expression" | "boolean_operator", Some("right"))
                if matches!(
                    operator_of(file, around).as_str(),
                    "&&" | "||" | "??" | "and" | "or"
                ) =>
            {
                conditions.extend(part("left"));
            }
            (
                "ternary_expression" | "conditional_expression",
                Some("consequence" | "alternative"),
            )
            | ("if_statement" | "if_expression", Some("alternative")) => {
                conditions.extend(part("condition"));
            }
            ("augmented_assignment_expression", Some("right"))
                if matches!(operator_of(file, around).as_str(), "&&=" | "||=" | "??=") =>
            {
                conditions.extend(part("left"));
            }
            // `user?.names[at]` asks for `at` only when there is a user.
            ("subscript_expression" | "call_expression", Some("index" | "arguments")) => {
                let path = part("object").or_else(|| part("function"));
                conditions.extend(path.filter(|path| {
                    has_child_of_kind(around, "optional_chain")
                        || file.language.is_a_script() && file.text_of(*path).contains("?.")
                }));
            }
            // What is said when the first part is false.
            ("assert_statement", _) => {
                conditions.extend(
                    children(around)
                        .first()
                        .copied()
                        .filter(|first| *first != inner),
                );
            }
            ("conditional_expression", None) => {
                let parts = children(around);
                if let [_, condition, _] = parts[..]
                    && condition != inner
                {
                    conditions.push(condition);
                }
            }
            ("else_clause", _) => {
                conditions.extend(
                    around
                        .parent()
                        .and_then(|whole| whole.child_by_field_name("condition")),
                );
            }
            _ => {}
        }
        inner = around;
    }
    conditions
}

/// Why no variable can hold the expression.
fn cannot_be_held(file: &SourceFile, expression: Node) -> Option<String> {
    let quoted = file.quoted(expression);
    if expression.has_error() {
        return Some(format!("There is a syntax error in {quoted}"));
    }
    let bare = without_parentheses(expression);
    let has_no_type = match file.language {
        Language::Go => bare.kind() == "nil",
        Language::Java => matches!(
            bare.kind(),
            "null_literal" | "lambda_expression" | "method_reference"
        ),
        Language::C | Language::Cpp => bare.kind() == "null",
        _ => false,
    };
    if has_no_type {
        return Some(format!("{quoted} has no type of its own"));
    }
    let is_a_statement = expression
        .parent()
        .is_some_and(|around| around.kind() == "expression_statement")
        && matches!(
            bare.kind(),
            "assignment_expression"
                | "augmented_assignment_expression"
                | "compound_assignment_expr"
                | "update_expression"
        );
    if is_a_statement {
        return Some(format!("{quoted} is a statement and not a value"));
    }
    let is_a_call_of_the_constructor_above = bare
        .child_by_field_name("function")
        .is_some_and(|function| function.kind() == "super");
    if is_a_call_of_the_constructor_above {
        return Some(format!("{quoted} gives nothing back"));
    }
    if file.gives_nothing(bare) {
        return Some(format!("{quoted} gives nothing back"));
    }
    if let Some(function) = file.function_called_by(bare) {
        let given = match file.language {
            Language::Go => file.results_of(function).map(|results| results.len()),
            Language::Java | Language::C | Language::Cpp | Language::Rust => {
                Some(usize::from(file.type_given_by(function).is_some()))
            }
            _ => None,
        };
        match given {
            Some(0) => return Some(format!("{quoted} gives nothing back")),
            Some(1) | None => {}
            Some(many) => return Some(format!("{quoted} gives {many} values back")),
        }
    }
    file.names
        .all()
        .filter(|(_, variable)| {
            expression.start_byte() <= variable.declared.start
                && variable.declared.end <= expression.end_byte()
        })
        .find(|(_, variable)| {
            variable
                .places
                .iter()
                .any(|place| place.start >= expression.end_byte())
        })
        .map(|(_, variable)| {
            format!(
                "`{}` is declared in {quoted} and used after it",
                variable.name
            )
        })
}

/// Whether all that is done with the value is to look into it, so that the variable must not be
/// a copy of it.
fn is_used_in_place(file: &SourceFile, place: Node) -> bool {
    let Some(around) = place.parent() else {
        return false;
    };
    let is_the_object = member(around).is_some_and(|(object, _)| object == place)
        || indexed(around).is_some_and(|object| object == place);
    let is_borrowed = around.kind() == "reference_expression";
    // These macros borrow what they write out.
    let is_printed = file.language == Language::Rust
        && around.kind() == "arguments"
        && around.parent().and_then(called).is_some_and(|called| {
            matches!(
                file.text_of(called.name),
                "debug"
                    | "eprint"
                    | "eprintln"
                    | "error"
                    | "format"
                    | "info"
                    | "print"
                    | "println"
                    | "trace"
                    | "warn"
                    | "write"
                    | "writeln"
            ) && file
                .text_in(called.name.end_byte()..file.text.len())
                .starts_with('!')
        });
    is_the_object || is_borrowed || is_printed || file.may_be_taken_by_reference(place)
}

/// What to write in front of the value, so that the variable is the thing itself where the
/// language would copy it or move it away.
fn borrowed_as(
    file: &SourceFile,
    expression: Node,
    places: &[Node],
) -> Result<&'static str, String> {
    let bare = without_parentheses(expression);
    let is_a_place = is_a_name(bare)
        || member(bare).is_some()
        || indexed(bare).is_some_and(|_| bare.kind() != "slice_expression")
        || pointed_to_by(file, bare).is_some();
    if !is_a_place || !file.language.copies_structures() {
        return Ok("");
    }
    let written = file.type_of_value(bare);
    let are_used_in_place = places.iter().all(|place| is_used_in_place(file, *place));
    let changed = places.iter().find(|place| file.is_changed_at(**place));
    let only_a_copy = |changed: &Node| {
        format!(
            "{} is changed on line {}, and a variable could be a copy of it",
            file.quoted(expression),
            file.line_of(changed.start_byte())
        )
    };
    Ok(match (file.language, changed) {
        // Said by the declaration: `auto &items = order.items;`.
        (Language::Cpp, _) => {
            let is_a_pointer = written.is_some_and(|written| written.text.ends_with('*'));
            let is_looked_into = places.iter().any(|place| is_used_in_place(file, *place));
            let is_taken = places
                .iter()
                .any(|place| file.may_be_taken_by_reference(*place));
            if is_taken || is_looked_into && !is_a_pointer {
                "&"
            } else {
                ""
            }
        }
        (Language::Go, Some(changed)) => match written {
            Some(written) if written.is_a_reference(Language::Go) => "",
            Some(_) if are_used_in_place => "&",
            _ => return Err(only_a_copy(changed)),
        },
        (Language::Go, None) => match written {
            Some(written) if written.is_changed_by_its_methods() && are_used_in_place => "&",
            _ => "",
        },
        (Language::C, Some(changed)) => {
            let is_a_structure = changed
                .parent()
                .is_some_and(|around| member(around).is_some() && operator_of(file, around) == ".");
            if is_a_structure {
                return Err(only_a_copy(changed));
            }
            ""
        }
        (Language::Rust, _)
            if written
                .as_ref()
                .is_some_and(|written| written.is_copied_in_rust()) =>
        {
            ""
        }
        (Language::Rust, changed) => match changed {
            Some(changed) if !are_used_in_place => return Err(only_a_copy(changed)),
            Some(_) => "&mut ",
            None if are_used_in_place => "&",
            None => "",
        },
        _ => "",
    })
}

/// `total := `, `let total = `, … with the value and whatever ends a statement.
fn declaration(
    file: &SourceFile,
    name: &str,
    expression: Node,
    borrowed: &str,
) -> Result<Written, String> {
    let bare = without_parentheses(expression);
    let value = file.text_of(bare);
    let end = match file.ends_statements_with_semicolons() {
        true => ";",
        false => "",
    };
    let new = Written::default();
    Ok(match file.language {
        Language::Go => match is_a_constant(bare) {
            // Without a type of its own, as the value had none.
            true => new.text("const ").name(name).text(&format!(" = {value}")),
            false => new.name(name).text(&format!(" := {borrowed}{value}")),
        },
        Language::Python => match needs_brackets_around_its_lines(file, bare) {
            true => new.name(name).text(&format!(" = ({value})")),
            false => new.name(name).text(&format!(" = {value}")),
        },
        Language::Java => {
            let is_narrow = |written: &String| {
                matches!(
                    written.as_str(),
                    "byte" | "short" | "char" | "Byte" | "Short" | "Character"
                )
            };
            let asked = file.type_asked_for(expression).map(|asked| asked.text);
            // `byte x = 1 + 2` takes an `int` only from a constant.
            let is_a_part_of_a_narrow_constant = std::iter::once(expression)
                .chain(ancestors(expression))
                .take_while(|around| is_an_expression(file.language, *around))
                .last()
                .and_then(|whole| file.type_asked_for(whole))
                .is_some_and(|asked| is_narrow(&asked.text));
            let written = match asked {
                Some(asked) if value.contains("<>") || is_narrow(&asked) => asked,
                None if value.contains("<>") => {
                    return Err(format!(
                        "The type arguments of `{value}` are only known where it stands"
                    ));
                }
                _ if is_a_part_of_a_narrow_constant => "final var".to_string(),
                _ => "var".to_string(),
            };
            new.text(&format!("{written} "))
                .name(name)
                .text(&format!(" = {value};"))
        }
        Language::Rust => new
            .text("let ")
            .name(name)
            .text(&format!(" = {borrowed}{value};")),
        Language::JavaScript | Language::TypeScript => new
            .text("const ")
            .name(name)
            .text(&format!(" = {value}{end}")),
        Language::Cpp => new
            .text(if borrowed.is_empty() {
                "auto "
            } else {
                "auto &"
            })
            .name(name)
            .text(&format!(" = {value};")),
        Language::C => {
            let written = file
                .type_of_value(bare)
                .or_else(|| file.type_asked_for(expression))
                .map(|written| written.handed_over().text)
                // What C calls `auto` says nothing about the type before C23.
                .unwrap_or_else(|| "__auto_type".to_string());
            let blank = if written.ends_with('*') { "" } else { " " };
            new.text(&format!("{written}{blank}"))
                .name(name)
                .text(&format!(" = {value};"))
        }
    })
}

pub fn is_a_constant(node: Node) -> bool {
    let mut is_constant = true;
    walk(node, &mut |part| {
        let is_plain = is_a_literal(part)
            || matches!(
                part.kind(),
                "binary_expression" | "unary_expression" | "parenthesized_expression"
            )
            || !part.is_named();
        is_constant &= is_plain;
        is_constant && !is_a_literal(part)
    });
    is_constant
}

/// Every other place of the block that says the same and means the same.
fn same_places<'tree>(
    file: &SourceFile,
    expression: Node<'tree>,
    value: &Value,
    place: Place<'tree>,
) -> Vec<Node<'tree>> {
    // The same digits seldom mean the same thing.
    let stands_alone = value.acts.is_some()
        || value.makes_something
        || is_a_number(without_parentheses(expression))
        || matches!(expression.kind(), "true" | "false" | "boolean_literal")
        || is_moved_when_used(file, expression);
    if stands_alone {
        return vec![expression];
    }
    let start = place.node().start_byte();
    let region = match place {
        Place::Before(statement) => statement.parent().unwrap_or(statement),
        Place::Within(node) | Place::Giving(node) => node,
    };
    let bare = without_parentheses(expression);
    let names = names_in(file, bare);
    let changes = file.changes_of(value, file.whole_function_around(expression));
    let mut places = Vec::new();
    walk(region, &mut |node| {
        if node.end_byte() <= start {
            return false;
        }
        if node == expression {
            places.push(node);
            return false;
        }
        let is_the_same = node.start_byte() >= start
            && file.is_written_the_same(node, bare)
            && is_a_value(file, node)
            && names_in(file, node) == names
            && file.changed_before(&changes, start, node).is_none();
        if is_the_same {
            places.push(node);
        }
        !is_the_same
    });
    places
}

/// What every name of an expression means, in order.
fn names_in(file: &SourceFile, node: Node) -> Vec<Option<usize>> {
    let mut names = Vec::new();
    walk(node, &mut |part| {
        if is_a_name(part) {
            names.push(file.names.at(part.start_byte()));
        }
        true
    });
    names
}

/// Rust gives a value away with its first use, unless it is a small one.
fn is_moved_when_used(file: &SourceFile, expression: Node) -> bool {
    if file.language != Language::Rust {
        return false;
    }
    let bare = without_parentheses(expression);
    if called(bare).is_none() && bare.kind() != "struct_expression" {
        return false;
    }
    !file.type_of_value(bare).is_some_and(|written| {
        written.text.starts_with('&')
            || !written.text.starts_with(|first: char| first.is_uppercase())
    })
}

pub fn extract_variable(
    file: &SourceFile,
    selection: Range<usize>,
    wider: usize,
) -> Result<Rewrite, String> {
    let expression = chosen_expression(file, selection, wider)?;
    let quoted = file.quoted(expression);
    if let Some(why) = cannot_be_held(file, expression) {
        return Err(why);
    }
    let place = place_for(file, expression)?;
    let statement = place.node();
    let inserted_at = statement.start_byte();
    let value = file.value_of(expression);

    for id in &value.variables {
        let Some(variable) = file.names.get(*id) else {
            continue;
        };
        let is_known_there =
            variable.declared.start < inserted_at && variable.seen_over.start <= inserted_at;
        if !is_known_there {
            return Err(format!(
                "`{}` is not known yet in front of the statement that {quoted} is in",
                variable.name
            ));
        }
    }
    for condition in conditions_before(file, expression, statement) {
        let is_risky = value.acts.is_some() || file.may_fail(expression);
        if is_risky || file.makes_sure_of(condition, &value) {
            return Err(format!(
                "{quoted} is only worked out after {} was looked at, and a variable would be worked out before",
                file.quoted(condition)
            ));
        }
    }
    let is_worked_out_again = ancestors(expression)
        .take_while(|around| is_inside(*around, statement))
        .any(|around| {
            is_a_loop(around) && !is_worked_out_once(around, expression)
                || is_a_comprehension(around)
                || is_a_function(around)
        });
    if is_worked_out_again && value.acts.is_some() {
        return Err(format!(
            "{quoted} is worked out again and again here, and a variable would hold only its first value"
        ));
    }
    // Which of two calls comes first is the reader's to judge, so it is told below.
    let without_calls = file.value_of(expression).without_what_it_does();
    let function = file.whole_function_around(expression);
    let changes = file.changes_of(&without_calls, function);
    if let Some(cause) = file.changed_before(&changes, inserted_at, expression) {
        return Err(format!(
            "{} on line {}, so {quoted} is something else in front of the statement",
            cause.what, cause.line
        ));
    }

    let value = value.of_the_thing_itself();
    let places = same_places(file, expression, &value, place);
    let name = file.name_for(expression, inserted_at);
    let borrowed = borrowed_as(file, expression, &places)?;
    let declared = declaration(file, &name, expression, borrowed)?;

    let mut told = Vec::new();
    if places.len() > 1 {
        told.push(format!("`{name}` now stands in {} places", places.len()));
    }
    if value.acts.is_some() {
        let changes = file.changes_of(&value, function);
        if let Some(cause) = file.changed_before(&changes, inserted_at, expression) {
            told.push(format!(
                "{quoted} is now worked out before this: {} on line {}",
                cause.what, cause.line
            ));
        } else if let Some(read) = file.read_before(expression, inserted_at, expression) {
            told.push(format!(
                "{quoted} is now worked out before {} is read, and may change it",
                file.quoted(read)
            ));
        }
    }
    let told = (!told.is_empty()).then(|| told.join(". "));

    let whole_statement = expression
        .parent()
        .filter(|around| around.kind() == "expression_statement");
    if whole_statement == Some(statement) {
        if !matches!(place, Place::Before(_)) {
            return Err(format!("Nothing uses the value of {quoted} here"));
        }
        let end = match has_child_of_kind(statement, ";") {
            true => statement.end_byte(),
            false => expression.end_byte(),
        };
        let mut edits = vec![Edit {
            is_looked_at: true,
            ..declared.in_place_of(statement.start_byte()..end)
        }];
        for place in places.iter().filter(|place| **place != expression) {
            edits.push(named_instead(file, *place, &name, borrowed));
        }
        return Rewrite::new(edits, told);
    }

    let mut edits = Vec::new();
    for place in &places {
        edits.push(Edit {
            is_looked_at: *place == expression,
            ..named_instead(file, *place, &name, borrowed)
        });
    }
    let indentation = file.indentation_at(inserted_at).to_string();
    let level = file.level_around(expression);
    match place {
        Place::Before(statement) => {
            let after = match file.is_first_on_its_line(inserted_at) {
                true => format!("\n{indentation}"),
                false if file.ends_statements_with_semicolons() => " ".to_string(),
                false => "; ".to_string(),
            };
            let at = statement.start_byte();
            edits.push(declared.text(&after).in_place_of(at..at));
        }
        Place::Within(statement) => {
            let owner = statement.parent().unwrap_or(statement);
            let outer = file.indentation_at(owner.start_byte()).to_string();
            let inner = format!("{outer}{level}");
            let before = statement
                .prev_sibling()
                .map_or(statement.start_byte(), |before| before.end_byte());
            let opening = Written::default()
                .text(&format!(" {{\n{inner}"))
                .then(declared)
                .text(&format!("\n{inner}"));
            edits.push(opening.in_place_of(before..statement.start_byte()));
            let end = statement.end_byte();
            edits.push(Edit::new(end..end, format!("\n{outer}}}")));
        }
        Place::Giving(given) => {
            let inner = format!("{indentation}{level}");
            let gives = match file.language {
                Language::Rust => "",
                _ => "return ",
            };
            let opening = Written::default()
                .text(&format!("{{\n{inner}"))
                .then(declared)
                .text(&format!("\n{inner}{gives}"));
            let (start, end) = (given.start_byte(), given.end_byte());
            edits.push(opening.in_place_of(start..start));
            let ends =
                match file.language != Language::Rust && file.ends_statements_with_semicolons() {
                    true => ";",
                    false => "",
                };
            edits.push(Edit::new(end..end, format!("{ends}\n{indentation}}}")));
        }
    }
    Rewrite::new(edits, told)
}

/// The name in the place of an expression, without the parentheses and the `&` it needs no more.
fn named_instead(file: &SourceFile, place: Node, name: &str, borrowed: &str) -> Edit {
    let mut replaced = place;
    while let Some(around) = replaced.parent()
        && around.kind() == "parenthesized_expression"
        && let Some(holder) = around.parent()
        && (is_an_expression(file.language, holder)
            || matches!(
                holder.kind(),
                "argument_list" | "arguments" | "expression_list"
            ))
    {
        replaced = around;
    }
    if file.language == Language::Rust
        && !borrowed.is_empty()
        && let Some(around) = replaced.parent()
        && around.kind() == "reference_expression"
        && has_child_of_kind(around, "mutable_specifier") == borrowed.contains("mut")
    {
        replaced = around;
    }
    Written::default()
        .name(name)
        .in_place_of(replaced.byte_range())
}
