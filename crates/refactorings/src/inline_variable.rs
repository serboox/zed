use std::ops::Range;

use tree_sitter::Node;

use crate::extract_variable::is_a_constant;
use crate::rewrite::{Edit, Rewrite};
use crate::syntax::{
    Language, SourceFile, ancestors, called, children, field_of, has_child_of_kind,
    holds_statements, indexed, is_a_block, is_a_comprehension, is_a_function, is_a_loop, is_a_name,
    is_a_number, is_a_switch, is_inside, is_inside_brackets, is_worked_out_once, member,
    needs_brackets_around_its_lines, operator_of, walk, without_parentheses,
};
use crate::types::Type;
use crate::values::{Use, is_looked_into};

/// The statement that gives a variable its only value.
struct Declaration<'tree> {
    /// What goes away: the statement, or the part of a header up to the condition.
    statement: Node<'tree>,
    value: Node<'tree>,
    /// Whether the declaration says a type, which may make another value of the one it is given.
    says_a_type: bool,
}

/// The variable the cursor is on, and the place of it that is meant.
fn variable_at(file: &SourceFile, selection: Range<usize>) -> Option<(usize, Range<usize>)> {
    let named_at = |range: Range<usize>| {
        let node = file.node_over(range).filter(|node| is_a_name(*node))?;
        let id = file.names.at(node.start_byte())?;
        Some((id, node.byte_range()))
    };
    if !selection.is_empty() {
        return named_at(selection);
    }
    let cursor = selection.start;
    named_at(cursor..(cursor + 1).min(file.text.len())).or_else(|| {
        // Right behind the name is still on it.
        let before = file.text_in(0..cursor).chars().next_back()?;
        named_at(cursor - before.len_utf8()..cursor)
    })
}

fn declaration_of<'tree>(
    file: &SourceFile,
    declared: Node<'tree>,
    name: &str,
) -> Result<Declaration<'tree>, String> {
    let from_something_else = |what: &str| Err(format!("`{name}` {what}"));
    let around = declared.parent().ok_or("There is no declaration")?;
    let field = |node: Node<'tree>, field: &str| node.child_by_field_name(field);
    let together = || format!("`{name}` is declared together with others");
    let no_value = || format!("`{name}` is declared without a value");
    match around.kind() {
        "expression_list" => {
            let statement = around.parent().ok_or_else(no_value)?;
            if statement.kind() == "range_clause" {
                return from_something_else("gets a value on every turn of the loop");
            }
            if statement.kind() != "short_var_declaration" {
                return from_something_else("is not declared by a statement of its own");
            }
            let values = children(field(statement, "right").ok_or_else(no_value)?);
            let ([_], [value]) = (&children(around)[..], &values[..]) else {
                return Err(together());
            };
            let is_in_a_loop = statement
                .parent()
                .is_some_and(|holder| holder.kind() == "for_clause");
            if is_in_a_loop {
                return from_something_else("belongs to the head of a loop");
            }
            Ok(Declaration {
                statement,
                value: *value,
                says_a_type: false,
            })
        }
        "var_spec" | "const_spec" => {
            let mut statement = around.parent().ok_or_else(no_value)?;
            if statement.kind() == "var_spec_list" {
                statement = statement.parent().ok_or_else(no_value)?;
            }
            let values = children(field(around, "value").ok_or_else(no_value)?);
            let names = children(around)
                .into_iter()
                .filter(|part| field_of(*part) == Some("name"))
                .count();
            let mut specs = 0;
            walk(statement, &mut |part| {
                specs += usize::from(part.kind() == around.kind());
                part.kind() != around.kind()
            });
            let ([value], 1, 1) = (&values[..], names, specs) else {
                return Err(together());
            };
            Ok(Declaration {
                statement,
                value: *value,
                says_a_type: field(around, "type").is_some(),
            })
        }
        "variable_declarator" => {
            let statement = around.parent().ok_or_else(no_value)?;
            let holder = statement.parent().ok_or_else(no_value)?;
            if statement.kind() == "field_declaration" {
                return from_something_else("is a field and not a variable");
            }
            if !holds_statements(file.language, holder) {
                return from_something_else("belongs to the head of a loop");
            }
            let declared_there = children(statement)
                .into_iter()
                .filter(|part| part.kind() == "variable_declarator")
                .count();
            if declared_there > 1 {
                return Err(together());
            }
            let says_a_type = match file.language {
                Language::Java => {
                    field(statement, "type").is_some_and(|written| file.text_of(written) != "var")
                }
                _ => field(around, "type").is_some(),
            };
            Ok(Declaration {
                statement,
                value: field(around, "value").ok_or_else(no_value)?,
                says_a_type,
            })
        }
        "assignment" => {
            let statement = around.parent().ok_or_else(no_value)?;
            let value = field(around, "right").ok_or_else(no_value)?;
            if statement.kind() != "expression_statement" || value.kind() == "assignment" {
                return Err(together());
            }
            Ok(Declaration {
                statement,
                value,
                says_a_type: false,
            })
        }
        "let_declaration" => {
            if has_child_of_kind(around, "mutable_specifier") {
                return from_something_else(
                    "is `mut`, and what changes it would change another value at every place",
                );
            }
            Ok(Declaration {
                statement: around,
                value: field(around, "value").ok_or_else(no_value)?,
                says_a_type: field(around, "type").is_some(),
            })
        }
        "parameter_declaration"
        | "variadic_parameter_declaration"
        | "formal_parameter"
        | "spread_parameter"
        | "parameters"
        | "default_parameter"
        | "typed_parameter"
        | "typed_default_parameter"
        | "lambda_parameters"
        | "parameter"
        | "closure_parameters"
        | "required_parameter"
        | "optional_parameter"
        | "optional_parameter_declaration"
        | "inferred_parameters" => from_something_else("is a parameter and has no value here"),
        "for_statement"
        | "for_in_statement"
        | "enhanced_for_statement"
        | "for_range_loop"
        | "for_expression"
        | "for_in_clause" => from_something_else("gets a value on every turn of the loop"),
        _ if file.language.is_c_or_cpp() => declaration_in_c(file, declared, name),
        _ => from_something_else("is not declared by a statement of its own"),
    }
}

fn declaration_in_c<'tree>(
    file: &SourceFile,
    declared: Node<'tree>,
    name: &str,
) -> Result<Declaration<'tree>, String> {
    let is_a_declarator = |node: &Node| node.kind().ends_with("_declarator");
    let whole = std::iter::successors(declared.parent().filter(is_a_declarator), |around| {
        around.parent().filter(is_a_declarator)
    })
    .last()
    .unwrap_or(declared);
    if declared
        .parent()
        .is_some_and(|around| around.kind() == "structured_binding_declarator")
    {
        return Err(format!("`{name}` is declared together with others"));
    }
    let statement = whole.parent().ok_or("There is no declaration")?;
    match statement.kind() {
        "declaration" => {}
        "parameter_declaration" | "optional_parameter_declaration" => {
            return Err(format!("`{name}` is a parameter and has no value here"));
        }
        "for_range_loop" => {
            return Err(format!("`{name}` gets a value on every turn of the loop"));
        }
        _ => {
            return Err(format!(
                "`{name}` is not declared by a statement of its own"
            ));
        }
    }
    let value = whole
        .child_by_field_name("value")
        .filter(|_| whole.kind() == "init_declarator")
        .ok_or_else(|| format!("`{name}` is declared without a value"))?;
    let declarators = children(statement)
        .into_iter()
        .filter(|part| field_of(*part) == Some("declarator"))
        .count();
    if declarators > 1 {
        return Err(format!("`{name}` is declared together with others"));
    }
    if matches!(value.kind(), "initializer_list" | "argument_list") {
        return Err(format!(
            "What `{name}` is made from is not a value of its own"
        ));
    }
    if !statement
        .parent()
        .is_some_and(|holder| holds_statements(file.language, holder))
    {
        return Err(format!("`{name}` belongs to the head of a statement"));
    }
    if children(statement)
        .iter()
        .any(|part| file.text_of(*part) == "static")
    {
        return Err(format!(
            "`{name}` is `static` and keeps its value between the calls"
        ));
    }
    let says_a_type = statement
        .child_by_field_name("type")
        .is_some_and(|written| !matches!(file.text_of(written), "auto" | "__auto_type"));
    Ok(Declaration {
        statement,
        value,
        says_a_type,
    })
}

/// Whether the place is only reached on some of the ways through the statements after the
/// declaration.
fn is_reached_only_sometimes(file: &SourceFile, place: Node, declared_in: Node) -> bool {
    let mut inner = place;
    while let Some(around) = inner.parent() {
        if around == declared_in {
            return false;
        }
        let field = field_of(inner);
        let is_skipped_sometimes = match around.kind() {
            "if_statement" | "if_expression" | "ternary_expression" | "while_statement"
            | "while_expression" | "elif_clause" => {
                !matches!(field, Some("condition" | "initializer"))
            }
            "conditional_expression" => {
                field != Some("condition") && children(around).get(1) != Some(&inner)
            }
            "else_clause"
            | "catch_clause"
            | "except_clause"
            | "match_arm"
            | "expression_case"
            | "type_case"
            | "communication_case"
            | "switch_case"
            | "switch_default"
            | "default_case"
            | "case_statement"
            | "case_clause"
            | "switch_rule"
            | "switch_block_statement_group" => true,
            "binary_expression" | "boolean_operator" => {
                field == Some("right")
                    && matches!(
                        operator_of(file, around).as_str(),
                        "&&" | "||" | "??" | "and" | "or"
                    )
            }
            _ => false,
        };
        if is_skipped_sometimes {
            return true;
        }
        inner = around;
    }
    false
}

/// Whether something between the byte `from` and the place may leave before the place is reached.
fn is_left_before(file: &SourceFile, place: Node, from: usize, declared_in: Node) -> bool {
    let mut is_left = false;
    walk(declared_in, &mut |node| {
        let is_outside = node.end_byte() <= from || node.start_byte() >= place.start_byte();
        if is_left || is_outside || is_a_function(node) {
            return false;
        }
        if node.end_byte() <= place.start_byte() {
            is_left = match node.kind() {
                "return_statement" | "return_expression" | "throw_statement"
                | "raise_statement" | "goto_statement" | "try_expression" => true,
                "break_statement"
                | "break_expression"
                | "continue_statement"
                | "continue_expression" => {
                    let is_a_break = node.kind().starts_with("break");
                    ancestors(node)
                        .find(|around| {
                            is_a_loop(*around) || is_a_break && is_a_switch(file.language, *around)
                        })
                        .is_none_or(|left| left.end_byte() >= place.end_byte())
                }
                _ => false,
            };
        }
        !is_left
    });
    is_left
}

/// Whether the place may be reached more often than the declaration.
fn is_reached_again(place: Node, declared_in: Node) -> bool {
    ancestors(place)
        .take_while(|around| *around != declared_in)
        .any(|around| {
            is_a_loop(around) && !is_worked_out_once(around, place)
                || is_a_comprehension(around)
                || is_a_function(around)
        })
}

/// How tightly an expression holds together. The larger number wins.
fn strength(file: &SourceFile, node: Node) -> u8 {
    const ATOM: u8 = 100;
    // `future.await` stands behind what it waits for.
    if file.language == Language::Rust && node.kind() == "await_expression" {
        return ATOM;
    }
    match node.kind() {
        "binary_expression"
        | "binary_operator"
        | "boolean_operator"
        | "comparison_operator"
        | "instanceof_expression" => strength_of_operator(file, node),
        "unary_expression"
        | "pointer_expression"
        | "cast_expression"
        | "reference_expression"
        | "await_expression"
        | "sizeof_expression"
        | "update_expression"
        | "unary_operator"
        | "delete_expression" => 90,
        "await" => 95,
        "new_expression" if node.child_by_field_name("arguments").is_none() => 90,
        "type_cast_expression" | "as_expression" | "satisfies_expression" => 86,
        "not_operator" => 45,
        "range_expression" => 32,
        "ternary_expression" | "conditional_expression" => 30,
        "lambda"
        | "lambda_expression"
        | "arrow_function"
        | "closure_expression"
        | "assignment_expression"
        | "augmented_assignment_expression"
        | "compound_assignment_expr"
        | "function_expression"
        | "switch_expression"
        | "if_expression"
        | "match_expression"
        | "async_block"
        | "func_literal" => 20,
        "named_expression" => 15,
        "yield"
        | "yield_expression"
        | "expression_list"
        | "sequence_expression"
        | "comma_expression" => 10,
        _ => ATOM,
    }
}

fn strength_of_operator(file: &SourceFile, node: Node) -> u8 {
    let operator = operator_of(file, node);
    let is_a_comparison =
        matches!(
            operator.as_str(),
            "<" | ">"
                | "<="
                | ">="
                | "=="
                | "!="
                | "==="
                | "!=="
                | "in"
                | "is"
                | "not"
                | "instanceof"
                | "is not"
                | "not in"
        ) || matches!(node.kind(), "comparison_operator" | "instanceof_expression");
    match (file.language, operator.as_str()) {
        (_, "&&" | "and") => 40,
        (_, "||" | "or") => 35,
        (_, "??") => 34,
        (Language::Go, "*" | "/" | "%" | "<<" | ">>" | "&" | "&^") => 80,
        (Language::Go, "+" | "-" | "|" | "^") => 75,
        (Language::Go, _) => 60,
        (_, "**") => 92,
        (_, "*" | "/" | "%" | "//" | "@") => 80,
        (_, "+" | "-") => 75,
        (_, "<<" | ">>" | ">>>") => 70,
        (Language::Python | Language::Rust, "&") => 68,
        (Language::Python | Language::Rust, "^") => 67,
        (Language::Python | Language::Rust, "|") => 66,
        (Language::Python | Language::Rust, _) if is_a_comparison => 60,
        (_, "==" | "!=" | "===" | "!==") => 60,
        (_, "&") => 55,
        (_, "^") => 50,
        (_, "|") => 45,
        _ => 65,
    }
}

/// How tightly an expression has to hold together to stand in the place of `place`.
fn strength_needed(file: &SourceFile, place: Node, value: Node) -> u8 {
    const ANYTHING: u8 = 0;
    const ATOM: u8 = 100;
    let Some(around) = place.parent() else {
        return ATOM;
    };
    let field = field_of(place);
    if is_looked_into(place) || field == Some("function") {
        // `5.fixed()` would read the point as a part of the number.
        let is_a_bare_number = is_a_number(value)
            && matches!(
                file.language,
                Language::JavaScript | Language::TypeScript | Language::Python | Language::Java
            );
        return if is_a_bare_number { ATOM + 1 } else { ATOM };
    }
    match around.kind() {
        "binary_expression"
        | "binary_operator"
        | "boolean_operator"
        | "comparison_operator"
        | "instanceof_expression" => {
            // A script takes `??` beside `||` or `&&` only with parentheses.
            let operators = [operator_of(file, around), operator_of(file, value)];
            let are_kept_apart = file.language.is_a_script()
                && value.kind() == "binary_expression"
                && operators.iter().any(|operator| operator == "??")
                && operators
                    .iter()
                    .any(|operator| matches!(operator.as_str(), "||" | "&&"));
            if are_kept_apart {
                return ATOM;
            }
            let own = strength_of_operator(file, around);
            let begins_with_a_sign = matches!(
                value.kind(),
                "unary_expression" | "unary_operator" | "pointer_expression"
            );
            match field {
                Some("right") if begins_with_a_sign => ATOM,
                Some("left") if operator_of(file, around) == "**" => ATOM,
                Some("left") if !matches!(own, 60 | 65) => own,
                _ => own + 1,
            }
        }
        "unary_expression" | "unary_operator" | "pointer_expression" | "reference_expression" => 91,
        "cast_expression" | "await_expression" | "spread_element" | "list_splat"
        | "dictionary_splat" => 90,
        "await" => ATOM,
        "type_cast_expression" | "as_expression" | "satisfies_expression" => 87,
        "not_operator" => 45,
        "try_expression" | "non_null_expression" => ATOM,
        "range_expression" => 33,
        "ternary_expression" | "conditional_expression" => 31,
        "arrow_function" | "lambda" | "lambda_expression" | "closure_expression" => 20,
        "for_in_clause" | "if_clause" => 33,
        "argument_list"
        | "arguments"
        | "array"
        | "array_expression"
        | "list"
        | "set"
        | "tuple"
        | "tuple_expression"
        | "array_initializer"
        | "initializer_list"
        | "keyword_argument"
        | "literal_element"
        | "pair"
        | "field_initializer"
        | "object"
        | "shorthand_field_initializer" => 11,
        "parenthesized_expression"
        | "expression_list"
        | "return_statement"
        | "return_expression"
        | "expression_statement"
        | "interpolation"
        | "template_substitution"
        | "jsx_expression"
        | "condition_clause"
        | "throw_statement"
        | "raise_statement"
        | "yield_statement"
        | "yield"
        | "yield_expression"
        | "send_statement"
        | "match_arm"
        | "switch_case"
        | "assert_statement"
        | "block"
        | "statement_list"
        | "subscript_argument_list"
        | "computed_property_name"
        | "with_item"
        | "print_statement" => ANYTHING,
        _ => match field {
            Some(
                "value" | "right" | "condition" | "initializer" | "default_value" | "index"
                | "subscript" | "body" | "size",
            ) => ANYTHING,
            _ if indexed(around).is_some() => ANYTHING,
            _ => ATOM,
        },
    }
}

/// Scripts read a `{` or a `function` at the start of a statement or of the body of an arrow
/// function as the start of something else than a value.
fn is_the_start_of_a_statement(place: Node) -> bool {
    std::iter::once(place)
        .chain(ancestors(place))
        .take_while(|around| around.start_byte() == place.start_byte())
        .any(|part| {
            part.kind() == "expression_statement"
                || field_of(part) == Some("body")
                    && part
                        .parent()
                        .is_some_and(|around| around.kind() == "arrow_function")
        })
}

/// Go and Rust read the `{` behind a type in the head of an `if` as the start of its body.
fn is_in_the_head_of_a_statement(place: Node) -> bool {
    let mut inner = place;
    while let Some(around) = inner.parent() {
        match around.kind() {
            "if_statement"
            | "for_statement"
            | "expression_switch_statement"
            | "type_switch_statement"
            | "if_expression"
            | "while_expression"
            | "match_expression"
            | "for_expression" => {
                return !is_a_block(inner)
                    && !matches!(inner.kind(), "match_block" | "else_clause");
            }
            "argument_list"
            | "arguments"
            | "parenthesized_expression"
            | "block"
            | "statement_list" => return false,
            _ => {}
        }
        inner = around;
    }
    false
}

fn holds_a_literal_with_a_type(value: Node) -> bool {
    let mut found = false;
    walk(value, &mut |part| {
        found |= matches!(part.kind(), "composite_literal" | "struct_expression");
        !matches!(
            part.kind(),
            "argument_list" | "arguments" | "parenthesized_expression"
        )
    });
    found
}

/// What has to be written in the place of one use, and where in it the value starts.
fn written_at(
    file: &SourceFile,
    declaration: &Declaration,
    written_type: Option<&Type>,
    place: Node,
    name: &str,
) -> Result<(String, usize), String> {
    let bare = without_parentheses(declaration.value);
    let text = file.text_of(bare);
    let around = place.parent();
    if let Some(string) = ancestors(place).find(|around| around.kind() == "string") {
        let marks = file
            .text_of(string)
            .trim_start_matches(|character: char| character.is_ascii_alphabetic());
        let mark = marks.chars().next().unwrap_or('"');
        if text.contains(mark) || text.contains(['\\', '\n']) {
            return Err(format!(
                "The value of `{name}` cannot be written inside of the string on line {}",
                file.line_of(place.start_byte())
            ));
        }
    }

    let mut strength_of_text = strength(file, bare);
    let mut text = text.to_string();
    let needed = strength_needed(file, place, bare);
    if let Some(converted) = converted(file, declaration, written_type, place, &text, name)? {
        (text, strength_of_text) = converted;
    }
    // `(&shelf).count()` says no more than `shelf.count()`.
    if is_looked_into(place)
        && file.language == Language::Rust
        && bare.kind() == "reference_expression"
        && let Some(held) = bare.child_by_field_name("value")
        && strength(file, held) == 100
    {
        (text, strength_of_text) = (file.text_of(held).to_string(), 100);
    }
    let opens_a_body = matches!(file.language, Language::Go | Language::Rust)
        && holds_a_literal_with_a_type(bare)
        && is_in_the_head_of_a_statement(place)
        || file.language.is_a_script()
            && matches!(bare.kind(), "object" | "function_expression")
            && is_the_start_of_a_statement(place);
    let would_end_too_early =
        needs_brackets_around_its_lines(file, bare) && !is_inside_brackets(place);
    if strength_of_text < needed || opens_a_body || would_end_too_early {
        text = format!("({text})");
    }
    let key = match (place.kind(), around.map(|around| around.kind())) {
        ("shorthand_property_identifier", _) | (_, Some("shorthand_field_initializer")) => {
            format!("{name}: ")
        }
        _ => String::new(),
    };
    let start = key.len();
    Ok((key + &text, start))
}

/// The value turned into the type its declaration says, where the use would notice.
fn converted(
    file: &SourceFile,
    declaration: &Declaration,
    written_type: Option<&Type>,
    place: Node,
    text: &str,
    name: &str,
) -> Result<Option<(String, u8)>, String> {
    if !declaration.says_a_type {
        return Ok(None);
    }
    let Some(written_type) = written_type else {
        return Ok(None);
    };
    let bare = without_parentheses(declaration.value);
    let of_the_value = file.type_of_value(bare).map(Type::handed_over);
    if of_the_value.as_ref() == Some(written_type) {
        return Ok(None);
    }
    let written = written_type.text.as_str();
    let held = match strength(file, bare) < 90 {
        true => format!("({text})"),
        false => text.to_string(),
    };
    Ok(match file.language {
        Language::Go => {
            let is_a_name = written
                .chars()
                .all(|sign| sign.is_alphanumeric() || matches!(sign, '_' | '.'));
            Some(match is_a_name {
                true => (format!("{written}({text})"), 100),
                false => (format!("({written})({text})"), 100),
            })
        }
        Language::Java => {
            if bare.kind() == "array_initializer" {
                return Ok(Some((format!("new {written} {text}"), 100)));
            }
            is_converted_in_java(file, bare, place, written_type)
                .then(|| (format!("({written}) {held}"), 90))
        }
        Language::Rust => {
            if let Some(typed) = with_a_type_of_rust(file, bare, written) {
                return Ok(Some((typed, strength(file, bare))));
            }
            const GIVE_WHAT_IS_ASKED_FOR: &[&str] = &[
                "collect", "default", "from", "into", "new", "parse", "product", "sum", "try_from",
                "try_into",
            ];
            let is_told_by_the_type = called(bare)
                .is_some_and(|called| GIVE_WHAT_IS_ASKED_FOR.contains(&file.text_of(called.name)))
                || written.contains("dyn ")
                || matches!(
                    bare.kind(),
                    "closure_expression" | "try_expression" | "macro_invocation" | "identifier"
                ) && file.type_of_value(bare).is_none();
            if is_told_by_the_type {
                return Err(format!(
                    "The value of `{name}` gets its type from `{written}`, which is only written at the declaration"
                ));
            }
            None
        }
        Language::TypeScript => {
            let is_shaped_by_the_type = matches!(
                bare.kind(),
                "object" | "array" | "arrow_function" | "function_expression"
            );
            is_shaped_by_the_type.then(|| (format!("{held} as {written}"), 86))
        }
        Language::C | Language::Cpp => {
            if !written_type.after_name.is_empty() {
                return Err(format!("`{name}` is an array"));
            }
            let is_a_class =
                !written.contains('*') && !written.contains('&') && written.contains("::");
            if written.ends_with('&') {
                None
            } else if is_a_class {
                Some((
                    format!("{}({text})", written.trim_start_matches("const ")),
                    100,
                ))
            } else {
                Some((format!("({written}) {held}"), 90))
            }
        }
        Language::JavaScript | Language::Python => None,
    })
}

/// `-1_i64` for a `-1` that only its declaration makes an `i64`.
fn with_a_type_of_rust(file: &SourceFile, value: Node, written: &str) -> Option<String> {
    let is_a_type_of_numbers = written
        .strip_prefix(['i', 'u', 'f'])
        .is_some_and(|size| size == "size" || size.parse::<u8>().is_ok());
    if !is_a_type_of_numbers || !is_a_constant(value) {
        return None;
    }
    let mut first = None;
    walk(value, &mut |part| {
        if first.is_none() && is_a_number(part) {
            first = Some(part);
        }
        first.is_none()
    });
    let first = first?;
    let says_it_already = file.type_of_value(first).is_some();
    let point = if file.text_of(first).ends_with('.') {
        "0"
    } else {
        ""
    };
    (!says_it_already).then(|| {
        format!(
            "{}{point}_{written}{}",
            file.text_in(value.start_byte()..first.end_byte()),
            file.text_in(first.end_byte()..value.end_byte())
        )
    })
}

/// Whether a value of Java would be another one at `place` without the type of its variable: a
/// number counts otherwise, or another method takes it.
fn is_converted_in_java(file: &SourceFile, value: Node, place: Node, declared: &Type) -> bool {
    let Some(around) = place.parent() else {
        return false;
    };
    let is_handed_over = around.kind() == "argument_list";
    if matches!(value.kind(), "lambda_expression" | "method_reference") {
        return is_handed_over || is_looked_into(place);
    }
    let of_the_value = file.type_of_value(value);
    if !declared.is_plain(Language::Java) || declared.text == "String" {
        return is_handed_over && of_the_value.is_some() && !declared.text.contains('<');
    }
    let is_declared_by_the_value = around.kind() == "variable_declarator"
        && around
            .parent()
            .and_then(|declaration| declaration.child_by_field_name("type"))
            .is_some_and(|written| file.text_of(written) == "var");
    if !is_declared_by_the_value && file.type_asked_for(place).as_ref() == Some(declared) {
        return false;
    }
    let is_calculated_as_an_int = declared.text == "int"
        && of_the_value.is_none_or(|written| matches!(written.text.as_str(), "byte" | "short"))
        && around.kind() == "binary_expression"
        && operator_of(file, around) != "+";
    !is_calculated_as_an_int
}

/// The names of the value that would mean something else at `place`.
fn means_something_else(file: &SourceFile, value: Node, place: Node) -> Option<String> {
    let mut found = None;
    walk(value, &mut |part| {
        if found.is_some() || !is_a_name(part) {
            return found.is_none();
        }
        let is_a_member = part
            .parent()
            .and_then(member)
            .is_some_and(|(_, name)| name == part);
        let meant = file.names.at(part.start_byte());
        let is_its_own = meant
            .and_then(|id| file.names.get(id))
            .is_some_and(|variable| {
                value.start_byte() <= variable.declared.start
                    && variable.declared.end <= value.end_byte()
            });
        let is_a_key = meant.is_none() && !file.names_something_outside(part);
        let name = file.text_of(part);
        if !is_a_member
            && !is_its_own
            && !is_a_key
            && file.names.seen_from(name, place.start_byte()) != meant
        {
            found = Some(name.to_string());
        }
        found.is_none()
    });
    found
}

pub fn inline_variable(file: &SourceFile, selection: Range<usize>) -> Result<Rewrite, String> {
    let (id, asked) =
        variable_at(file, selection).ok_or("Put the cursor on a variable of a function")?;
    let variable = file.names.get(id).ok_or("There is no such variable")?;
    let name = variable.name.as_str();
    if variable.is_a_type {
        return Err(format!("`{name}` is a type and not a variable"));
    }
    if variable.is_global {
        return Err(format!(
            "`{name}` is not a variable of a function, and other files may use it"
        ));
    }
    let declared = file
        .node_over(variable.declared.clone())
        .ok_or("There is no declaration")?;
    let declaration = declaration_of(file, declared, name)?;
    if declaration.statement.has_error() {
        return Err(format!(
            "There is a syntax error where `{name}` is declared"
        ));
    }

    let mut uses = Vec::new();
    for place in &variable.places {
        match file.use_at(id, place) {
            Use::Declared => {}
            Use::Written => {
                return Err(format!(
                    "`{name}` is assigned again on line {}",
                    file.line_of(place.start)
                ));
            }
            Use::Changed => {
                return Err(format!(
                    "`{name}` is changed on line {}",
                    file.line_of(place.start)
                ));
            }
            Use::Read => uses.extend(file.node_over(place.clone())),
        }
    }
    if let Some(place) = variable.in_strings.first() {
        return Err(format!(
            "`{name}` is read inside of the string on line {}",
            file.line_of(place.start)
        ));
    }
    let Some(first) = uses.first() else {
        return Err(format!("`{name}` is used nowhere"));
    };
    if file.language.copies_structures() {
        let changed = uses.iter().find(|place| file.is_changed_at(**place));
        let is_a_pointer = file
            .type_of(id)
            .is_some_and(|written| written.text.starts_with('*') || written.text.ends_with('*'))
            || declaration.value.kind() == "reference_expression";
        if let Some(changed) = changed
            && !is_a_pointer
        {
            return Err(format!(
                "`{name}` is changed on line {}, and it is a copy of its value",
                file.line_of(changed.start_byte())
            ));
        }
    }

    let bare = without_parentheses(declaration.value);
    let is_a_place = is_a_name(bare) || member(bare).is_some() || indexed(bare).is_some();
    let taken = uses.iter().find(|place| {
        // A bare value fits where a function wants a copy, and that is the rule.
        let may_want_a_copy = place
            .parent()
            .is_some_and(|around| around.kind() == "argument_list")
            && file.is_handed_over_by_reference(**place) != Some(true);
        file.may_be_taken_by_reference(**place) && (is_a_place || !may_want_a_copy)
    });
    if let Some(taken) = taken {
        return Err(format!(
            "`{name}` may be taken by reference on line {}, and {} is no variable of its own",
            file.line_of(taken.start_byte()),
            file.quoted(declaration.value)
        ));
    }

    let value = file.value_of(declaration.value);
    let declared_in = declaration
        .statement
        .parent()
        .unwrap_or(declaration.statement);
    let quoted = file.quoted(declaration.value);
    let from = declaration.statement.end_byte();
    let elsewhere = uses
        .iter()
        .find(|place| place.start_byte() < from || !is_inside(**place, declared_in));
    if let Some(place) = elsewhere {
        return Err(format!(
            "`{name}` is used on line {}, which is not always reached through its declaration",
            file.line_of(place.start_byte())
        ));
    }
    if value.acts.is_some() || value.makes_something {
        let again = uses
            .iter()
            .find(|place| is_reached_again(**place, declared_in));
        let how_often = match again {
            Some(place) => Some(format!(
                "the use on line {} may be reached many times",
                file.line_of(place.start_byte())
            )),
            None if uses.len() > 1 => Some(format!("`{name}` is used {} times", uses.len())),
            None => None,
        };
        if let Some(how_often) = how_often {
            return Err(match value.acts.is_some() {
                true => {
                    format!("{quoted} may do something each time it is called, and {how_often}")
                }
                false => format!("{quoted} makes something new each time, and {how_often}"),
            });
        }
        if value.acts.is_some()
            && (is_reached_only_sometimes(file, *first, declared_in)
                || is_left_before(file, *first, from, declared_in))
        {
            return Err(format!(
                "{quoted} would no longer be called every time: the use on line {} is not always reached",
                file.line_of(first.start_byte())
            ));
        }
    }
    let changes = file.changes_of(&value, file.whole_function_around(declared));
    for place in &uses {
        if let Some(cause) = file.changed_before(&changes, from, *place) {
            return Err(format!(
                "{} on line {}, before `{name}` is used on line {}",
                cause.what,
                cause.line,
                file.line_of(place.start_byte())
            ));
        }
        if value.acts.is_some()
            && let Some(read) = file.read_before(*place, from, declaration.value)
        {
            return Err(format!(
                "{} is read on line {}, before `{name}` is used, and {quoted} may change it",
                file.quoted(read),
                file.line_of(read.start_byte())
            ));
        }
        if let Some(other) = means_something_else(file, declaration.value, *place) {
            return Err(format!(
                "`{other}` means something else on line {}",
                file.line_of(place.start_byte())
            ));
        }
    }

    let written_type = file.type_of(id);
    let mut edits = Vec::new();
    let looked_at = uses
        .iter()
        .find(|place| place.byte_range() == asked)
        .unwrap_or(first);
    for place in &uses {
        let (text, start) = written_at(file, &declaration, written_type.as_ref(), *place, name)?;
        edits.push(Edit {
            selected: match place == looked_at {
                true => vec![start..start],
                false => Vec::new(),
            },
            is_looked_at: place == looked_at,
            ..Edit::new(place.byte_range(), text)
        });
    }
    edits.push(without_the_declaration(file, declaration.statement));
    let told = (uses.len() > 1)
        .then(|| format!("The value of `{name}` now stands in {} places", uses.len()));
    Rewrite::new(edits, told)
}

/// Takes the statement away with its line, and leaves a comment that stands beside it.
fn without_the_declaration(file: &SourceFile, statement: Node) -> Edit {
    let (start, mut end) = (statement.start_byte(), statement.end_byte());
    let blanks = |text: &str| text.len() - text.trim_start_matches([' ', '\t']).len();
    let is_a_part_of_a_head = statement
        .parent()
        .is_some_and(|holder| !holds_statements(file.language, holder));
    let after = file.text_in(end..file.text.len());
    if after.trim_start_matches([' ', '\t']).starts_with(';') {
        end += blanks(after) + 1;
    }
    let after = file.text_in(end..file.text.len());
    if is_a_part_of_a_head {
        return Edit::new(start..end + blanks(after), "");
    }
    let rest = file.text_in(end..file.end_of_line(end));
    if file.is_first_on_its_line(start) && rest.trim().is_empty() {
        return Edit::new(file.start_of_line(start)..file.end_of_line(end), "");
    }
    Edit::new(start..end + blanks(after), "")
}
