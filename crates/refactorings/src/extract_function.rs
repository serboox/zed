use std::ops::Range;

use tree_sitter::Node;

use crate::extract_variable::{chosen_expression, is_a_constant, trimmed};
use crate::rewrite::{Edit, Rewrite, Written};
use crate::syntax::{
    Language, SourceFile, ancestors, called, children, field_of, given_to_a_macro_loop,
    has_child_of_kind, holds_statements, indexed, is_a_function, is_a_loop, is_a_name, is_a_string,
    is_a_switch, is_inside, is_worked_out_once, is_written_to, member,
    needs_brackets_around_its_lines, paths_from, pointed_to_by, runs_later, walk,
    without_parentheses,
};
use crate::types::Type;
use crate::values::{Use, is_looked_into, is_what_is_called};

const NAME: &str = "extracted";

/// What becomes the body of the new function.
enum Selected<'tree> {
    Expression(Node<'tree>),
    /// Statements that follow each other.
    Statements(Vec<Node<'tree>>),
}

/// How the new function leaves what it was taken out of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// What comes after the selection goes on.
    GoesOn,
    /// The selection returns on every way through it.
    Returns,
    /// The selection ends with the value of the whole function, as Rust has it.
    GivesTheResult,
    /// The same for a block inside of the function.
    GivesItsValue,
}

struct Parameter {
    /// How it is declared in the new function.
    declared: String,
    /// How it is handed over.
    given: String,
}

struct Extraction<'a> {
    file: &'a SourceFile,
    selected: Selected<'a>,
    range: Range<usize>,
    /// The function that the selection is in, which the new one stands beside.
    home: Node<'a>,
    /// The nearest function around, which is a closure when the selection is inside of one.
    nearest: Node<'a>,
}

/// The range without the blanks and the comments at its ends, which belong to no statement and
/// often not even to the block.
fn without_comments(file: &SourceFile, range: Range<usize>) -> Range<usize> {
    let comment_at = |at: usize| {
        let node = file.root().descendant_for_byte_range(at, at + 1)?;
        std::iter::once(node)
            .chain(ancestors(node))
            .find(|node| node.is_extra() && !node.is_error())
            .map(|comment| comment.byte_range())
    };
    let (mut start, mut end) = (range.start, range.end);
    loop {
        let text = file.text_in(start..end);
        end = start + text.trim_end().len();
        start = end - file.text_in(start..end).trim_start().len();
        if start >= end {
            return end..end;
        }
        if let Some(comment) = comment_at(start).filter(|comment| comment.start == start) {
            start = comment.end.min(end);
        } else if let Some(comment) =
            comment_at(end - 1).filter(|comment| comment.start >= start && comment.end >= end)
        {
            end = comment.start;
        } else {
            return start..end;
        }
    }
}

/// What is selected, and the range of it with the comments around the statements.
fn selected_in<'a>(
    file: &'a SourceFile,
    selection: Range<usize>,
) -> Result<(Selected<'a>, Range<usize>), String> {
    let text = file.text_in(selection.clone());
    let whole_end = selection.start + text.trim_end().len();
    let whole_start = whole_end - file.text_in(selection.start..whole_end).trim_start().len();
    if whole_start >= whole_end {
        return Err("Select the statements or the expression to make a function of".to_string());
    }
    let Range { start, end } = without_comments(file, whole_start..whole_end);
    if start >= end {
        return Err("There is nothing but comments in the selection".to_string());
    }
    let only_a_part = |offset: usize| {
        format!(
            "The selection holds only a part of the statement on line {}",
            file.line_of(offset)
        )
    };
    let covering = file
        .node_over(start..end)
        .ok_or_else(|| only_a_part(start))?;

    let list = std::iter::once(covering)
        .chain(ancestors(covering))
        .take_while(|node| {
            holds_statements(file.language, *node)
                || trimmed(file, node.byte_range()) == trimmed(file, start..end)
        })
        .find(|node| holds_statements(file.language, *node));
    let Some(list) = list else {
        return match chosen_expression(file, start..end, 0) {
            Ok(expression) => Ok((Selected::Expression(expression), expression.byte_range())),
            Err(why) if covering.byte_range() == trimmed(file, start..end) => Err(why),
            Err(_) => Err(only_a_part(start)),
        };
    };
    let mut statements = Vec::new();
    for statement in children(list) {
        if statement.end_byte() <= start || statement.start_byte() >= end {
            continue;
        }
        let is_whole = statement.start_byte() >= start
            && trimmed(file, statement.byte_range()).end <= end
            && field_of(statement) != Some("value")
            && statement.kind() != "switch_label";
        if !is_whole {
            return Err(only_a_part(statement.start_byte().max(start)));
        }
        statements.push(statement);
    }
    let last = statements.last().ok_or_else(|| only_a_part(start))?;
    let range = whole_start..whole_end.max(last.end_byte());
    Ok((Selected::Statements(statements), range))
}

/// The function a new one can stand beside: a method, or a function that is in no other.
fn home_of<'a>(file: &'a SourceFile, node: Node<'a>) -> Option<Node<'a>> {
    let around = ancestors(node).collect::<Vec<_>>();
    match file.language {
        Language::Python => {
            let mut home = None;
            for around in around {
                match around.kind() {
                    "function_definition" => home = Some(around),
                    "class_definition" if home.is_some() => break,
                    _ => {}
                }
            }
            home
        }
        Language::JavaScript | Language::TypeScript => around
            .iter()
            .copied()
            .find(|around| {
                around.kind() == "method_definition"
                    && around
                        .parent()
                        .is_some_and(|holder| holder.kind() == "class_body")
            })
            .or_else(|| around.into_iter().rfind(|around| is_a_function(*around))),
        _ => around.into_iter().find(|around| {
            matches!(
                around.kind(),
                "function_declaration"
                    | "method_declaration"
                    | "constructor_declaration"
                    | "compact_constructor_declaration"
                    | "function_item"
            ) || around.kind() == "function_definition" && is_a_function(*around)
        }),
    }
}

/// Everything of the selection that is not inside of a function of its own.
fn walk_own<'tree>(node: Node<'tree>, visit: &mut dyn FnMut(Node<'tree>)) {
    walk(node, &mut |part| {
        if part.is_extra() {
            return false;
        }
        visit(part);
        !is_a_function(part)
    });
}

impl<'a> Extraction<'a> {
    fn nodes(&self) -> Vec<Node<'a>> {
        match &self.selected {
            Selected::Expression(node) => vec![*node],
            Selected::Statements(nodes) => nodes.clone(),
        }
    }

    fn last(&self) -> Option<Node<'a>> {
        self.nodes().last().copied()
    }

    fn holds(&self, place: &Range<usize>) -> bool {
        self.range.start <= place.start && place.end <= self.range.end
    }

    fn is_selected(&self, node: Node) -> bool {
        self.holds(&node.byte_range())
    }

    /// Every node of a kind in the selection that is not inside of a function of its own.
    fn found(&self, kinds: &[&str]) -> Vec<Node<'a>> {
        let mut found = Vec::new();
        for node in self.nodes() {
            walk_own(node, &mut |part| {
                if kinds.contains(&part.kind()) {
                    found.push(part);
                }
            });
        }
        found
    }

    fn uses_itself(&self) -> bool {
        let mut found = false;
        for node in self.nodes() {
            walk(node, &mut |part| {
                found |= matches!(part.kind(), "this" | "self" | "super");
                !found
            });
        }
        found
    }

    /// Checks what jumps out of the selection, and says how the selection ends.
    fn end(&self) -> Result<End, String> {
        let file = self.file;
        let line = |node: Node| file.line_of(node.start_byte());
        let refused = |what: &str, node: Node| {
            Err(format!(
                "There is {what} on line {} that would mean something else in a function of its own",
                line(node)
            ))
        };
        let jumps: [(&[&str], &str); 7] = [
            (&["yield", "yield_expression"], "a `yield`"),
            (&["defer_statement"], "a `defer`"),
            (&["goto_statement"], "a `goto`"),
            (&["fallthrough_statement"], "a `fallthrough`"),
            (&["nonlocal_statement"], "a `nonlocal`"),
            (&["global_statement"], "a `global`"),
            (
                &["explicit_constructor_invocation"],
                "a call of another constructor",
            ),
        ];
        for (kinds, what) in jumps {
            if let Some(node) = self.found(kinds).first() {
                return refused(what, *node);
            }
        }
        if file.language.is_c_or_cpp()
            && let Some(label) = self.found(&["labeled_statement"]).first()
        {
            return refused("a label", *label);
        }
        if file.language.is_a_script() {
            for node in self.found(&["super"]) {
                let is_called = node
                    .parent()
                    .is_some_and(|around| around.kind() == "call_expression");
                if is_called {
                    return refused("a call of another constructor", node);
                }
            }
            for name in self.found(&["identifier"]) {
                if file.text_of(name) == "arguments" && file.names.at(name.start_byte()).is_none() {
                    return refused("an `arguments`", name);
                }
            }
        }
        for jump in self.found(&[
            "break_statement",
            "continue_statement",
            "break_expression",
            "continue_expression",
        ]) {
            if !self.lands_inside(jump) {
                let what = match jump.kind().starts_with("break") {
                    true => "a `break`",
                    false => "a `continue`",
                };
                return refused(what, jump);
            }
        }

        let returns = self.found(&["return_statement", "return_expression"]);
        let tries = match file.language {
            Language::Rust => self.found(&["try_expression"]),
            _ => Vec::new(),
        };
        let Selected::Statements(_) = &self.selected else {
            return match (returns.first(), tries.first()) {
                (Some(node), _) => refused("a `return`", *node),
                (None, Some(node)) => refused("a `?`", *node),
                (None, None) => Ok(End::GoesOn),
            };
        };
        let last = self.last().ok_or("There is nothing in the selection")?;
        let gives_its_value = file.language == Language::Rust
            && last.kind() != "expression_statement"
            && last.kind() != "let_declaration"
            && last.next_named_sibling().is_none()
            && last
                .parent()
                .is_some_and(|block| block.kind() == "block" && self.has_a_value(block));
        let is_the_end_of_the_function =
            self.nearest
                .child_by_field_name("body")
                .is_some_and(|body| {
                    let statements = match children(body)[..] {
                        [list] if list.kind() == "statement_list" => children(list),
                        _ => children(body),
                    };
                    statements.last() == Some(&last)
                });
        if gives_its_value && is_the_end_of_the_function && self.nearest == self.home {
            return Ok(End::GivesTheResult);
        }
        if let Some(node) = tries.first() {
            return refused("a `?`", *node);
        }
        let leaves = match last.kind() {
            "return_statement" | "throw_statement" | "raise_statement" => true,
            "expression_statement" => children(last)
                .first()
                .is_some_and(|inner| inner.kind() == "return_expression"),
            _ => false,
        };
        if leaves {
            if self.nearest != self.home && file.language.writes_types() && !returns.is_empty() {
                return Err("The selection returns from a closure of an unwritten type".to_string());
            }
            return Ok(End::Returns);
        }
        let returns_nothing = returns.iter().all(|node| children(*node).is_empty());
        if let Some(node) = returns.first()
            && !(is_the_end_of_the_function && returns_nothing)
        {
            return refused("a `return`", *node);
        }
        Ok(match gives_its_value {
            true => End::GivesItsValue,
            false => End::GoesOn,
        })
    }

    /// Whether the block of a Rust function gives a value that something uses.
    fn has_a_value(&self, block: Node) -> bool {
        let mut block = block;
        while let Some(around) = block.parent() {
            match around.kind() {
                "for_expression" | "while_expression" | "loop_expression" => return false,
                "function_item" => return around.child_by_field_name("return_type").is_some(),
                "expression_statement" => return has_child_of_kind(around, ";"),
                "block" if children(around).last() != Some(&block) => return false,
                "if_expression" | "else_clause" | "match_arm" | "match_block"
                | "match_expression" | "block" | "unsafe_block" => {}
                _ => return true,
            }
            block = around;
        }
        true
    }

    fn lands_inside(&self, jump: Node) -> bool {
        let is_a_break = jump.kind().starts_with("break");
        let label = children(jump)
            .into_iter()
            .find(|part| {
                matches!(
                    part.kind(),
                    "label" | "label_name" | "statement_identifier" | "identifier"
                )
            })
            .map(|label| self.file.text_of(label));
        for around in ancestors(jump) {
            if !self.is_selected(around) {
                return false;
            }
            let is_landed_on = match label {
                Some(label) => children(around)
                    .into_iter()
                    .find(|part| {
                        matches!(
                            part.kind(),
                            "label" | "label_name" | "statement_identifier" | "identifier"
                        )
                    })
                    .is_some_and(|written| {
                        self.file.text_of(written) == label
                            && (around.kind() == "labeled_statement" || is_a_loop(around))
                    }),
                None => is_a_loop(around) || is_a_break && is_a_switch(self.file.language, around),
            };
            if is_landed_on {
                return true;
            }
        }
        false
    }

    /// The loop around the selection that begins its turns after the variable was declared.
    fn loop_around(&self, declared: &Range<usize>) -> Option<Node<'a>> {
        let first = self.nodes().first().copied()?;
        let declaration = self.file.node_over(declared.clone())?;
        ancestors(first)
            .take_while(|around| *around != self.home)
            .filter(|around| {
                // `for (let i = 0; …)` declares it once for all turns.
                let is_of_all_turns = declared.end <= around.start_byte()
                    || is_inside(declaration, *around) && is_worked_out_once(*around, declaration);
                is_a_loop(*around) && is_of_all_turns
            })
            .last()
    }

    /// Whether a variable is needed once the selection is done.
    fn is_needed_after(&self, id: usize) -> bool {
        let Some(variable) = self.file.names.get(id) else {
            return false;
        };
        let turns = self.loop_around(&variable.declared);
        let declared_in = self
            .file
            .node_over(variable.declared.clone())
            .and_then(|declared| self.file.function_around(declared));
        variable
            .places
            .iter()
            .chain(&variable.in_strings)
            .any(|place| {
                let is_inside = self.holds(place);
                let is_after = place.start >= self.range.end;
                let is_in_the_next_turn = turns.is_some_and(|turns| {
                    turns.start_byte() <= place.start && place.end <= turns.end_byte()
                });
                let is_in_a_closure = !is_inside
                    && self
                        .file
                        .node_over(place.clone())
                        .is_some_and(|node| self.file.function_around(node) != declared_in);
                if self.holds(&variable.declared) {
                    return is_after;
                }
                (is_after || is_in_the_next_turn || is_in_a_closure)
                    && *place != variable.declared
                    && self.file.use_at(id, place) != Use::Written
            })
    }

    /// Whether the selection writes into the variable where that changes a copy of its own.
    fn is_changed_through(&self, id: usize) -> bool {
        self.places_inside(id)
            .into_iter()
            .any(|place| self.file.is_changed_at(place))
    }

    /// The statement that sets a variable before the selection does anything else with it.
    fn set_first_by(&self, id: usize) -> Option<Node<'a>> {
        let variable = self.file.names.get(id)?;
        let first = variable.places.iter().find(|place| self.holds(place))?;
        if self.file.use_at(id, first) != Use::Written {
            return None;
        }
        let node = self.file.node_over(first.clone())?;
        let nodes = self.nodes();
        let statement = ancestors(node).find(|around| nodes.contains(around))?;
        // `total = total + 1` reads it first, though it stands behind.
        let is_read_by_the_same = variable.places.iter().any(|place| {
            place != first
                && statement.start_byte() <= place.start
                && place.end <= statement.end_byte()
        });
        let is_a_plain_statement = matches!(
            statement.kind(),
            "assignment_statement" | "expression_statement" | "short_var_declaration"
        );
        (is_a_plain_statement && !is_read_by_the_same).then_some(statement)
    }

    /// Where the selection changes what the method is called on, if the new method would only change
    /// a copy: a structure of Go that is handed over by value, or the name itself.
    fn change_of_the_receiver(&self, id: usize) -> Option<Node<'a>> {
        let file = self.file;
        let is_a_copy = file.language == Language::Go
            && !file
                .type_of(id)
                .is_some_and(|written| written.is_a_reference(Language::Go));
        self.places_inside(id)
            .into_iter()
            .find(|place| is_written_to(file, *place) || is_a_copy && file.is_changed_at(*place))
    }

    /// Where the variable is read if the selection ends with an exception: in a handler or a
    /// `finally` of the `try` around it, or behind that.
    fn read_after_an_exception(&self, id: usize) -> Option<Node<'a>> {
        let file = self.file;
        let variable = file.names.get(id)?;
        let turns = self.loop_around(&variable.declared);
        let mut inner = self.nodes().first().copied()?;
        while inner != self.home
            && let Some(around) = inner.parent()
        {
            let is_tried = matches!(
                around.kind(),
                "try_statement" | "try_with_resources_statement"
            );
            let is_in_a_clause = inner.kind().ends_with("_clause");
            if is_tried && inner.kind() != "finally_clause" {
                let read = variable
                    .places
                    .iter()
                    .chain(&variable.in_strings)
                    .filter(|place| !self.holds(place) && **place != variable.declared)
                    .filter(|place| file.use_at(id, place) != Use::Written)
                    .filter_map(|place| file.node_over(place.clone()))
                    .find(|place| {
                        if is_in_a_clause {
                            // Only the `finally` comes after an exception in a handler.
                            return ancestors(*place)
                                .find(|part| part.parent() == Some(around))
                                .is_some_and(|part| part.kind() == "finally_clause");
                        }
                        let comes_later = place.start_byte() >= inner.end_byte()
                            || turns.is_some_and(|turns| is_inside(*place, turns));
                        comes_later && !is_inside(*place, inner)
                    });
                if read.is_some() {
                    return read;
                }
            }
            inner = around;
        }
        None
    }

    /// Why a function inside of the selection cannot use a parameter instead of the variable: it
    /// sees what is assigned to the variable later, and the parameter would be a copy.
    fn is_kept_by_a_function(&self, id: usize) -> Option<String> {
        let file = self.file;
        let variable = file.names.get(id)?;
        self.function_that_uses(id)?;
        let turns = self.loop_around(&variable.declared);
        let declared_in = file
            .node_over(variable.declared.clone())
            .and_then(|declared| file.function_around(declared));
        let is_a_copy = file.language.copies_structures()
            && !file
                .type_of(id)
                .is_some_and(|written| written.is_a_reference(file.language));
        let changed = variable
            .places
            .iter()
            .filter(|place| !self.holds(place) && **place != variable.declared)
            .filter_map(|place| file.node_over(place.clone()))
            .find(|place| {
                let may_come_later = place.start_byte() >= self.range.end
                    || turns.is_some_and(|turns| is_inside(*place, turns))
                    || file.function_around(*place) != declared_in;
                may_come_later
                    && (is_written_to(file, *place) || is_a_copy && file.is_changed_at(*place))
            });
        if let Some(changed) = changed {
            return Some(format!(
                "`{}` is used by a function in the selection and changed on line {}, which that function would not see",
                variable.name,
                file.line_of(changed.start_byte())
            ));
        }
        let is_handed_over_itself = file.type_of(id).as_ref().is_some_and(is_a_class_of_cpp);
        (!is_handed_over_itself)
            .then(|| self.is_captured_by_reference(id))
            .flatten()
    }

    /// A function in the selection that uses the variable, and is not where that is declared.
    fn function_that_uses(&self, id: usize) -> Option<Node<'a>> {
        let declared = &self.file.names.get(id)?.declared;
        self.places_inside(id).into_iter().find_map(|place| {
            ancestors(place)
                .take_while(|around| self.is_selected(*around))
                .find(|around| {
                    let is_its_own =
                        around.start_byte() <= declared.start && declared.end <= around.end_byte();
                    runs_later(*around) && !is_its_own
                })
        })
    }

    /// Why a function of C++ in the selection may not capture the variable by `&`: when the new
    /// function has returned, what it names is gone.
    fn is_captured_by_reference(&self, id: usize) -> Option<String> {
        let file = self.file;
        if file.language != Language::Cpp {
            return None;
        }
        let function = self.function_that_uses(id)?;
        // `std::sort` calls it right there.
        let is_called_at_once = function
            .parent()
            .filter(|around| around.kind() == "argument_list")
            .and_then(|around| around.parent())
            .and_then(called)
            .is_some_and(|called| {
                let is_of_the_library = called
                    .scope
                    .is_some_and(|scope| file.text_of(scope) == "std");
                is_of_the_library
                    && !matches!(
                        file.text_of(called.name),
                        "async" | "bind" | "function" | "jthread" | "thread"
                    )
            });
        let is_captured = function
            .child_by_field_name("captures")
            .is_some_and(|captures| file.text_of(captures).contains('&'));
        (is_captured && !is_called_at_once).then(|| {
            format!(
                "`{}` is captured by reference in the selection, and would not live long enough in a function of its own",
                file.names.get(id).map_or("", |variable| variable.name.as_str())
            )
        })
    }

    /// Why the new function cannot work on a parameter: something else has a way to the variable
    /// itself, through a pointer or as a function that uses it, and one of the two would not see what
    /// the other one does.
    fn is_shared_with_something_else(&self, id: usize) -> Option<String> {
        let file = self.file;
        let variable = file.names.get(id)?;
        let is_handed_over_itself = file.language == Language::Cpp
            || file.language.copies_structures()
                && file
                    .type_of(id)
                    .is_some_and(|written| written.is_a_reference(file.language));
        if is_handed_over_itself {
            return None;
        }
        // A pointer that is taken in the selection leads to the parameter.
        let is_lent = file.is_lent_at(id, |place| !self.holds(place));
        let declared_in = file
            .node_over(variable.declared.clone())
            .and_then(|declared| file.function_around(declared));
        let is_used_by_a_function = || {
            variable
                .places
                .iter()
                .filter(|place| !self.holds(place))
                .filter_map(|place| file.node_over(place.clone()))
                .any(|place| file.function_around(place) != declared_in)
        };
        let places = self.places_inside(id);
        let is_written_here = places.iter().any(|place| is_written_to(file, *place));
        let mut calls = Vec::new();
        for node in self.nodes() {
            walk(node, &mut |part| {
                if file.calls_something_unknown(part) || file.may_write_by_another_name(part, id) {
                    calls.push(part);
                }
                true
            });
        }
        let first_ends_at = calls.iter().map(|call| call.end_byte()).min();
        let is_seen_after_a_call = || {
            places.iter().any(|place| {
                let is_in_a_loop_with_a_call = ancestors(*place)
                    .take_while(|around| self.is_selected(*around))
                    .filter(|around| is_a_loop(*around))
                    .any(|turns| calls.iter().any(|call| is_inside(*call, turns)));
                is_in_a_loop_with_a_call
                    || first_ends_at.is_some_and(|end| place.start_byte() >= end)
            })
        };
        let is_shared = match is_written_here {
            true => is_lent || !calls.is_empty() && is_used_by_a_function(),
            false => is_lent && is_seen_after_a_call(),
        };
        is_shared.then(|| {
            format!(
                "`{}` can be reached by something else too, through a pointer or a function, and the new function would work on a copy of it",
                variable.name
            )
        })
    }

    /// Whether something of C++ may take the variable by reference and change it, or has a pointer
    /// or a reference to it already.
    fn may_be_handed_over_itself(&self, id: usize) -> bool {
        self.file.language == Language::Cpp
            && (self.file.is_lent(id)
                || self
                    .places_inside(id)
                    .into_iter()
                    .any(|place| self.file.may_be_taken_by_reference(place)))
    }

    /// Whether the selection declares a variable of this name in the block that becomes the body of
    /// the new function, where a parameter of the same name would be.
    fn is_declared_again(&self, name: &str) -> bool {
        let file = self.file;
        if matches!(file.language, Language::Python | Language::Rust) {
            return false;
        }
        let block = self.nodes().first().and_then(|first| first.parent());
        file.names
            .all()
            .filter(|(_, variable)| variable.name == name && self.holds(&variable.declared))
            .filter_map(|(_, variable)| file.node_over(variable.declared.clone()))
            .any(|declared| {
                ancestors(declared).find(|around| holds_statements(file.language, *around)) == block
            })
    }

    /// Go refuses a variable that nothing reads. The new function must read the one it declares,
    /// and the old function the one it has kept.
    fn is_used_as_go_wants(&self, id: usize, is_needed_after: bool) -> bool {
        let Some(variable) = self.file.names.get(id) else {
            return false;
        };
        let is_read = |is_inside: bool| {
            variable.places.iter().any(|place| {
                self.holds(place) == is_inside && self.file.use_at(id, place) == Use::Read
            })
        };
        let is_a_parameter = self
            .file
            .node_over(variable.declared.clone())
            .and_then(|declared| declared.parent())
            .is_some_and(|around| around.kind().ends_with("parameter_declaration"));
        (is_needed_after || is_read(true)) && (is_a_parameter || is_read(false))
    }

    fn has_a_value_before(&self, id: usize) -> bool {
        let Some(variable) = self.file.names.get(id) else {
            return true;
        };
        let Some(declared) = self.file.node_over(variable.declared.clone()) else {
            return true;
        };
        let has_one_from_the_start = match self.file.language {
            Language::Go | Language::JavaScript => true,
            Language::Python => return self.is_surely_set_before(id, declared),
            _ => self.is_declared_with_a_value(id),
        };
        has_one_from_the_start
            || variable.places.iter().any(|place| {
                place.start < self.range.start && self.file.use_at(id, place) == Use::Written
            })
    }

    fn written_type(&self, id: usize, name: &str) -> Result<Option<Type>, String> {
        if !self.file.language.writes_types() {
            return Ok(None);
        }
        self.file.type_of(id).map(Some).ok_or_else(|| {
            format!("No declaration says the type of `{name}`, and the new function has to say it")
        })
    }
}

fn is_a_class_of_cpp(written: &Type) -> bool {
    const PLAIN: &[&str] = &[
        "auto", "bool", "char", "double", "float", "int", "long", "short", "signed", "size_t",
        "unsigned", "wchar_t",
    ];
    let text = written.text.trim_start_matches("const ");
    let first = text.split_whitespace().next().unwrap_or_default();
    !written.is_a_reference(Language::Cpp) && !PLAIN.contains(&first) && !first.ends_with("_t")
}

fn changed_by_a_function(name: &str) -> String {
    format!("`{name}` is changed inside of a function in the selection, which may run later")
}

/// What one variable is to the new function.
struct Carried {
    id: usize,
    name: String,
    written: Option<Type>,
    is_declared_inside: bool,
}

pub fn extract_function(file: &SourceFile, selection: Range<usize>) -> Result<Rewrite, String> {
    let (selected, range) = selected_in(file, selection)?;
    let first = match &selected {
        Selected::Expression(node) => Some(*node),
        Selected::Statements(nodes) => nodes.first().copied(),
    }
    .ok_or("There is nothing in the selection")?;
    let home = home_of(file, first).ok_or("The selection is not inside of a function")?;
    let nearest = file.function_around(first).unwrap_or(home);
    let extraction = Extraction {
        file,
        selected,
        range,
        home,
        nearest,
    };
    if extraction.nodes().iter().any(|node| node.has_error()) {
        return Err("There is a syntax error in the selection".to_string());
    }
    extraction.rewrite()
}

impl<'a> Extraction<'a> {
    fn rewrite(&self) -> Result<Rewrite, String> {
        let file = self.file;
        let language = file.language;
        let end = self.end()?;
        let something_follows = matches!(end, End::GoesOn | End::GivesItsValue);
        self.refuse_what_only_the_function_knows()?;

        let receiver = self.receiver();
        let mut parameters = Vec::new();
        let mut set_inside = Vec::new();
        let mut results: Vec<Carried> = Vec::new();
        for (id, variable) in file.names.all() {
            let is_used_inside = variable
                .places
                .iter()
                .chain(&variable.in_strings)
                .any(|place| self.holds(place));
            if !is_used_inside || variable.is_a_type || variable.is_global {
                continue;
            }
            let name = variable.name.as_str();
            let is_declared_inside = self.holds(&variable.declared);
            // What belongs to a function further out lives on when this one has returned.
            let is_of_a_function_further_out = file
                .node_over(variable.declared.clone())
                .is_some_and(|declared| !is_inside(declared, self.nearest));
            let is_needed_after =
                is_of_a_function_further_out || something_follows && self.is_needed_after(id);
            if Some(id) == receiver {
                if is_needed_after && let Some(changed) = self.change_of_the_receiver(id) {
                    return Err(format!(
                        "`{name}` is changed on line {}, and the new method would change a copy of its own",
                        file.line_of(changed.start_byte())
                    ));
                }
                continue;
            }
            let written_places = variable
                .places
                .iter()
                .filter(|place| {
                    self.holds(place)
                        && matches!(file.use_at(id, place), Use::Written | Use::Changed)
                })
                .collect::<Vec<_>>();
            let changes_in_a_closure = written_places.iter().any(|place| {
                file.node_over((*place).clone())
                    .and_then(|node| file.function_around(node))
                    .is_some_and(|function| self.is_selected(function))
            });
            // C++ hands over the variable itself, so that nothing has to come back.
            if language != Language::Cpp
                && (is_declared_inside || !written_places.is_empty())
                && let Some(read) = self.read_after_an_exception(id)
            {
                return Err(format!(
                    "`{name}` is changed in the selection and read on line {}, where an exception may lead before the new function has given it back",
                    file.line_of(read.start_byte())
                ));
            }
            if is_declared_inside {
                if let Some(why) = self.is_captured_by_reference(id) {
                    return Err(why);
                }
                if is_needed_after {
                    if changes_in_a_closure {
                        return Err(changed_by_a_function(name));
                    }
                    if let Some(why) = self.is_kept_by_a_function(id) {
                        return Err(why);
                    }
                    if !self.is_set_on_every_way(id) || !self.is_given_a_value(id) {
                        return Err(format!(
                            "`{name}` is used after the selection, and not every way through the selection gives it a value"
                        ));
                    }
                    results.push(Carried {
                        id,
                        name: name.to_string(),
                        written: match language {
                            Language::TypeScript => None,
                            _ => self.written_type(id, name)?,
                        },
                        is_declared_inside,
                    });
                }
                continue;
            }

            if changes_in_a_closure {
                return Err(changed_by_a_function(name));
            }
            if let Some(why) = self.is_kept_by_a_function(id) {
                return Err(why);
            }
            if let Some(why) = self.is_shared_with_something_else(id) {
                return Err(why);
            }
            if self.is_declared_again(name) {
                return Err(format!(
                    "`{name}` is declared again in the selection, and the new function would have it twice"
                ));
            }
            let written = self.written_type(id, name)?;
            let is_a_reference = written
                .as_ref()
                .is_none_or(|written| written.is_a_reference(language));
            let is_changed_through = !is_a_reference && self.is_changed_through(id);
            let is_changed = !written_places.is_empty()
                || is_changed_through && matches!(language, Language::Go | Language::C)
                || self.may_be_handed_over_itself(id);

            let set_by = self
                .set_first_by(id)
                .filter(|_| {
                    let is_seen_elsewhere = is_needed_after
                        || file.is_lent(id)
                        || file.is_another_name(id)
                        || self.read_after_an_exception(id).is_some();
                    !(language == Language::Cpp && is_seen_elsewhere)
                })
                .filter(|_| {
                    language != Language::Go || self.is_used_as_go_wants(id, is_needed_after)
                });
            if let Some(statement) = set_by {
                // `:=` declares it in the new function without any help.
                if statement.kind() != "short_var_declaration" {
                    set_inside.push((name.to_string(), written.clone()));
                }
            } else if !self.is_only_set_inside(id, is_needed_after) {
                if language != Language::Cpp && !self.has_a_value_before(id) {
                    return Err(format!(
                        "`{name}` may have no value yet where the selection starts"
                    ));
                }
                parameters.push((
                    variable
                        .places
                        .iter()
                        .chain(&variable.in_strings)
                        .find(|place| self.holds(place))
                        .map_or(0, |place| place.start),
                    self.parameter(
                        id,
                        name,
                        written.as_ref(),
                        is_changed,
                        is_changed_through,
                        is_needed_after,
                    )?,
                ));
            }
            let is_changed_by_reference = language == Language::Cpp
                || language == Language::Rust
                    && written
                        .as_ref()
                        .is_some_and(|written| !written.is_copied_in_rust());
            if is_changed && is_needed_after && !is_changed_by_reference {
                results.push(Carried {
                    id,
                    name: name.to_string(),
                    written,
                    is_declared_inside,
                });
            }
        }
        if let Selected::Expression(expression) = &self.selected
            && let Some(changed) = results.first()
        {
            return Err(format!(
                "{} changes `{}`, which is used after it",
                file.quoted(*expression),
                changed.name
            ));
        }
        if !something_follows && let Some(changed) = results.first() {
            return Err(format!(
                "`{}` is changed in the selection and belongs to a function further out, which goes on using it",
                changed.name
            ));
        }
        if end == End::GivesItsValue
            && let Some(changed) = results.first()
        {
            return Err(format!(
                "The selection gives a value and also changes `{}`, which is used after it",
                changed.name
            ));
        }
        parameters.sort_by_key(|(first_used, _)| *first_used);
        let parameters = parameters
            .into_iter()
            .map(|(_, parameter)| parameter)
            .collect::<Vec<_>>();
        results.sort_by_key(|result| {
            let is_an_error = language == Language::Go
                && result
                    .written
                    .as_ref()
                    .is_some_and(|written| written.text == "error");
            let declared = file
                .names
                .get(result.id)
                .map(|variable| variable.declared.start);
            (is_an_error, declared)
        });
        self.refuse_too_many(&results)?;

        let gives = self.given_type(end, &results)?;
        self.refuse_type_parameters(&parameters, gives.as_deref())?;
        let name = self.name();
        let call = self.call(&name, &parameters, end, &results)?;
        let function = self.function(
            &name,
            &parameters,
            gives.as_deref(),
            end,
            &results,
            &set_inside,
        )?;
        let mut call = call.in_place_of(self.range.clone());
        call.is_looked_at = true;
        Rewrite::new(vec![call, function], None)
    }

    /// The variable that a method is called on, where it is one that has a name of its own.
    fn receiver(&self) -> Option<usize> {
        let parameters = match self.file.language {
            Language::Go => self.home.child_by_field_name("receiver")?,
            Language::Python if self.is_a_method_of_python() => {
                self.home.child_by_field_name("parameters")?
            }
            _ => return None,
        };
        let first = children(parameters).first().copied()?;
        let name = first.child_by_field_name("name").unwrap_or(first);
        self.file.names.at(name.start_byte())
    }

    fn decorators(&self) -> Vec<String> {
        self.home
            .parent()
            .filter(|around| around.kind() == "decorated_definition")
            .map(|around| {
                children(around)
                    .into_iter()
                    .filter(|part| part.kind() == "decorator")
                    .map(|decorator| self.file.text_of(decorator).trim().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn is_in_a_class_of_python(&self) -> bool {
        ancestors(self.home)
            .find(|around| !matches!(around.kind(), "decorated_definition" | "block"))
            .is_some_and(|around| around.kind() == "class_definition")
    }

    fn is_a_method_of_python(&self) -> bool {
        self.is_in_a_class_of_python()
            && !self.decorators().iter().any(|one| one == "@staticmethod")
    }

    fn is_a_method_of_a_script(&self) -> bool {
        self.home.kind() == "method_definition"
            && self
                .home
                .parent()
                .is_some_and(|around| around.kind() == "class_body")
    }

    /// Whether the selection gives a variable of Python new values and never reads an old one.
    fn is_only_set_inside(&self, id: usize, is_needed_after: bool) -> bool {
        self.file.language == Language::Python
            && self
                .places_inside(id)
                .into_iter()
                .all(|place| self.file.use_at(id, &place.byte_range()) == Use::Written)
            && (!is_needed_after || self.is_set_on_every_way(id))
    }

    /// Whether a variable of Python has a value on every way to the selection.
    fn is_surely_set_before(&self, id: usize, declared: Node) -> bool {
        let is_a_parameter = ancestors(declared)
            .take_while(|around| !holds_statements(self.file.language, *around))
            .any(|around| matches!(around.kind(), "parameters" | "lambda_parameters"));
        if is_a_parameter {
            return true;
        }
        let Some(first) = self.nodes().first().copied() else {
            return false;
        };
        let mut inner = first;
        while let Some(around) = inner.parent()
            && inner != self.home
        {
            // The statements above, or the head of the statement whose body this is.
            let before = children(around)
                .into_iter()
                .take_while(|part| *part != inner)
                .filter(|part| part.kind() != "block")
                .collect::<Vec<_>>();
            let is_a_head = field_of(inner) == Some("body");
            if (is_a_head || holds_statements(self.file.language, around))
                && self.surely_set(id, &before)
            {
                return true;
            }
            inner = around;
        }
        false
    }

    /// Whether the variable, bound in the selection, has a value wherever the selection ends. The
    /// other languages see to that themselves.
    fn is_set_on_every_way(&self, id: usize) -> bool {
        self.file.language != Language::Python || self.surely_set(id, &self.nodes())
    }

    /// Whether a variable that the selection declares without a value, as `int y;` does, gets one
    /// there in any case.
    fn is_given_a_value(&self, id: usize) -> bool {
        let file = self.file;
        let needs_one = match file.language {
            Language::C | Language::Java | Language::Rust => true,
            Language::Cpp => !file.type_of(id).as_ref().is_some_and(is_a_class_of_cpp),
            _ => false,
        };
        if !needs_one {
            return true;
        }
        let nodes = self.nodes();
        self.is_declared_with_a_value(id)
            || self.places_inside(id).into_iter().any(|place| {
                file.use_at(id, &place.byte_range()) == Use::Written
                    && ancestors(place)
                        .find(|around| nodes.contains(around))
                        .is_some_and(|statement| statement.kind() == "expression_statement")
            })
    }

    fn is_declared_with_a_value(&self, id: usize) -> bool {
        let declared = self
            .file
            .names
            .get(id)
            .and_then(|variable| self.file.node_over(variable.declared.clone()))
            .and_then(|declared| declared.parent());
        !declared.is_some_and(|around| {
            matches!(
                around.kind(),
                "variable_declarator" | "let_declaration" | "declaration"
            ) && around.child_by_field_name("value").is_none()
                && !around
                    .parent()
                    .is_some_and(|holder| holder.kind() == "spread_parameter")
        })
    }

    fn surely_set(&self, id: usize, statements: &[Node]) -> bool {
        let in_the_blocks_of = |clause: Node| {
            children(clause)
                .into_iter()
                .filter(|part| part.kind() == "block")
                .any(|block| self.surely_set(id, &children(block)))
        };
        statements.iter().any(|statement| match statement.kind() {
            "return_statement" | "raise_statement" => true,
            "if_statement" => {
                let clauses = children(*statement)
                    .into_iter()
                    .filter(|part| matches!(part.kind(), "elif_clause" | "else_clause"))
                    .collect::<Vec<_>>();
                clauses
                    .last()
                    .is_some_and(|last| last.kind() == "else_clause")
                    && in_the_blocks_of(*statement)
                    && clauses.into_iter().all(in_the_blocks_of)
            }
            "with_statement" if in_the_blocks_of(*statement) => true,
            "try_statement" => {
                let clauses = children(*statement)
                    .into_iter()
                    .filter(|part| part.kind() != "block")
                    .collect::<Vec<_>>();
                let (finally, others): (Vec<_>, Vec<_>) = clauses
                    .into_iter()
                    .partition(|clause| clause.kind() == "finally_clause");
                finally.into_iter().any(in_the_blocks_of)
                    || in_the_blocks_of(*statement) && others.into_iter().all(in_the_blocks_of)
            }
            "for_statement" | "while_statement" | "match_statement" => false,
            _ => {
                let mut is_set = false;
                walk(*statement, &mut |part| {
                    is_set |= self.file.names.at(part.start_byte()) == Some(id)
                        && part.child_count() == 0
                        && (is_written_to(self.file, part) || field_of(part) == Some("name"));
                    !is_set && part.kind() != "block"
                });
                is_set
            }
        })
    }

    fn refuse_what_only_the_function_knows(&self) -> Result<(), String> {
        let file = self.file;
        for (_, variable) in file.names.all() {
            let is_used_inside = variable.places.iter().any(|place| self.holds(place));
            let is_of_the_function = self.home.start_byte() <= variable.declared.start
                && variable.declared.end <= self.home.end_byte();
            if variable.is_a_type
                && is_used_inside
                && is_of_the_function
                && !self.holds(&variable.declared)
            {
                return Err(format!(
                    "`{}` is a type that only this function knows",
                    variable.name
                ));
            }
        }
        if let Some(why) = self.assigns_what_is_bound_outside() {
            return Err(why);
        }
        if let Selected::Expression(expression) = &self.selected
            && let Some(why) = self.is_more_than_a_value(*expression)
        {
            return Err(why);
        }
        if let Selected::Expression(expression) = &self.selected {
            // The call of the new function has its turn before the calls behind it, where the
            // expression itself might have come after them.
            let value = file.value_of(*expression).without_what_it_does();
            let changes = file.changes_of(&value, file.whole_function_around(*expression));
            if let Some(cause) = file.changed_before(&changes, expression.end_byte(), *expression) {
                return Err(format!(
                    "{} on line {}, and nothing says whether that comes before {}",
                    cause.what,
                    cause.line,
                    file.quoted(*expression)
                ));
            }
        }
        if let Some(name) = self.declared_by_a_macro() {
            return Err(format!(
                "`{name}` is declared by the macro around the selection, which says no type"
            ));
        }
        let is_of_a_class = match file.language {
            Language::Cpp => {
                let is_in_a_class = file.class_around(self.home).is_some();
                let names_its_class =
                    self.home
                        .child_by_field_name("declarator")
                        .is_some_and(|declarator| {
                            file.text_of(declarator)
                                .split('(')
                                .next()
                                .is_some_and(|head| head.contains("::"))
                        });
                if names_its_class && !is_in_a_class {
                    return Err(
                        "The new method would have to be declared in the class too, which is written elsewhere"
                            .to_string(),
                    );
                }
                is_in_a_class
            }
            Language::JavaScript | Language::TypeScript => {
                let binds_its_own = ancestors(self.nodes().first().copied().unwrap_or(self.home))
                    .take_while(|around| *around != self.home)
                    .any(|around| {
                        matches!(
                            around.kind(),
                            "function_expression" | "function_declaration" | "method_definition"
                        )
                    });
                self.is_a_method_of_a_script() && !binds_its_own
            }
            _ => true,
        };
        if self.uses_itself() && !is_of_a_class {
            return Err("`this` would mean something else in a function of its own".to_string());
        }
        let is_a_constructor = self.home.kind() == "constructor_declaration"
            || file.language == Language::TypeScript
                && self
                    .home
                    .child_by_field_name("name")
                    .is_some_and(|name| file.text_of(name) == "constructor");
        if is_a_constructor {
            let sets_a_field = self
                .found(&["assignment_expression"])
                .into_iter()
                .any(|node| {
                    node.child_by_field_name("left").is_some_and(|target| {
                        file.text_of(target).starts_with("this.")
                            || target.kind() == "identifier"
                                && file.names.at(target.start_byte()).is_none()
                    })
                });
            if sets_a_field {
                return Err(
                    "The selection sets fields, and some can only be set in the constructor"
                        .to_string(),
                );
            }
        }
        Ok(())
    }

    /// Why an assignment of Python in the selection would no longer reach its variable: the `global`
    /// or `nonlocal` that says which one it is stays behind.
    fn assigns_what_is_bound_outside(&self) -> Option<String> {
        let file = self.file;
        if file.language != Language::Python {
            return None;
        }
        let mut bound_outside = Vec::new();
        walk(self.nearest, &mut |node| {
            let word = match node.kind() {
                "global_statement" => "global",
                "nonlocal_statement" => "nonlocal",
                _ => return node == self.nearest || !is_a_function(node),
            };
            bound_outside.extend(
                children(node)
                    .into_iter()
                    .map(|name| (file.text_of(name), word)),
            );
            false
        });
        self.found(&["identifier"]).into_iter().find_map(|name| {
            let (_, word) = bound_outside
                .iter()
                .find(|(bound, _)| *bound == file.text_of(name))?;
            let is_bound_here = is_written_to(file, name)
                || field_of(name) == Some("name")
                    && name.parent().is_some_and(|around| {
                        matches!(around.kind(), "function_definition" | "class_definition")
                    })
                || ancestors(name)
                    .take(3)
                    .any(|around| around.kind().starts_with("import"));
            is_bound_here.then(|| {
                format!(
                    "{} is `{word}` here, and the new function would assign a variable of its own",
                    file.quoted(name)
                )
            })
        })
    }

    /// Why the thing that the expression names cannot be what a function gives back.
    fn is_more_than_a_value(&self, expression: Node) -> Option<String> {
        let file = self.file;
        let is_a_place = is_a_name(expression)
            || member(expression).is_some()
            || indexed(expression).is_some()
            || pointed_to_by(file, expression).is_some();
        if !is_a_place || !file.language.copies_structures() {
            return None;
        }
        let quoted = file.quoted(expression);
        let written = file.type_of_value(expression);
        if file.language == Language::Rust {
            return written
                .is_none_or(|written| !written.is_copied_in_rust())
                .then(|| format!("A function cannot give {quoted} away"));
        }
        let is_the_thing_itself =
            written.is_some_and(|written| written.is_a_reference(file.language));
        if !is_the_thing_itself && file.is_changed_at(expression) {
            return Some(format!(
                "{quoted} is changed here, and a function would give back a copy of it"
            ));
        }
        file.may_be_taken_by_reference(expression).then(|| {
            format!("{quoted} may be taken by reference here, and a function would give back a copy of it")
        })
    }

    /// A name of the selection that only a macro like `for_each(entry, list)` can have declared.
    fn declared_by_a_macro(&self) -> Option<&'a str> {
        let first = self.nodes().first().copied()?;
        let mut given = Vec::new();
        for around in ancestors(first).take_while(|around| *around != self.home) {
            let Some(arguments) = given_to_a_macro_loop(around) else {
                continue;
            };
            walk(arguments, &mut |part| {
                if matches!(part.kind(), "identifier" | "type_identifier") {
                    given.push(self.file.text_of(part));
                }
                true
            });
        }
        self.found(&["identifier"])
            .into_iter()
            .filter(|name| self.file.names.at(name.start_byte()).is_none())
            .map(|name| self.file.text_of(name))
            .find(|name| given.contains(name))
    }

    fn refuse_too_many(&self, results: &[Carried]) -> Result<(), String> {
        if results.len() < 2 {
            return Ok(());
        }
        let names = results
            .iter()
            .map(|result| format!("`{}`", result.name))
            .collect::<Vec<_>>()
            .join(" and ");
        let gives_one = matches!(
            self.file.language,
            Language::Java | Language::C | Language::Cpp
        );
        if gives_one {
            return Err(format!(
                "{names} are needed after the selection, and a function gives back only one value"
            ));
        }
        Ok(())
    }

    /// A type parameter of the function around is unknown to the new one.
    fn refuse_type_parameters(
        &self,
        parameters: &[Parameter],
        gives: Option<&str>,
    ) -> Result<(), String> {
        let file = self.file;
        let declared = self
            .home
            .child_by_field_name("type_parameters")
            .or_else(|| {
                self.home
                    .parent()
                    .filter(|around| around.kind() == "template_declaration")
                    .and_then(|around| around.child_by_field_name("parameters"))
            });
        let Some(declared) = declared else {
            return Ok(());
        };
        let has_word = |text: &str, word: &str| {
            text.split(|sign: char| !(sign.is_alphanumeric() || sign == '_' || sign == '\''))
                .any(|part| part == word)
        };
        let mut names = Vec::new();
        walk(declared, &mut |node| {
            let is_declared_here = field_of(node) == Some("name")
                || node.parent().is_some_and(|around| {
                    matches!(
                        around.kind(),
                        "type_parameter"
                            | "type_parameter_declaration"
                            | "variadic_type_parameter_declaration"
                    )
                });
            let is_a_name = is_declared_here
                && matches!(node.kind(), "identifier" | "type_identifier" | "lifetime");
            if is_a_name {
                names.push(file.text_of(node));
            }
            node.kind() != "lifetime" && !is_a_name
        });
        for name in names {
            let is_mentioned = parameters
                .iter()
                .any(|parameter| has_word(&parameter.declared, name))
                || gives.is_some_and(|gives| has_word(gives, name))
                || has_word(file.text_in(self.range.clone()), name);
            if is_mentioned {
                return Err(format!(
                    "`{name}` is a type parameter that only this function knows"
                ));
            }
        }
        Ok(())
    }

    fn parameter(
        &self,
        id: usize,
        name: &str,
        written: Option<&Type>,
        is_changed: bool,
        is_changed_through: bool,
        is_needed_after: bool,
    ) -> Result<Parameter, String> {
        let plain = |declared: String| Parameter {
            declared,
            given: name.to_string(),
        };
        let Some(written) = written else {
            return Ok(plain(name.to_string()));
        };
        let text = written.text.as_str();
        Ok(match self.file.language {
            Language::Go => {
                if written.is_changed_by_its_methods() {
                    if !self.is_only_looked_into(id) {
                        return Err(format!(
                            "`{name}` is a `{text}`, which must not be copied into another function"
                        ));
                    }
                    return Ok(Parameter {
                        declared: format!("{name} *{text}"),
                        given: format!("&{name}"),
                    });
                }
                plain(format!("{name} {text}"))
            }
            Language::TypeScript => plain(format!("{name}: {text}")),
            Language::Java | Language::C => plain(written.before_the_name(name)),
            Language::Cpp => {
                // A reference and an array hand over the thing itself as they are.
                let becomes_a_reference = !text.ends_with('&')
                    && written.after_name.is_empty()
                    && (is_a_class_of_cpp(written) || is_changed);
                plain(match becomes_a_reference {
                    true => format!("{text} &{name}"),
                    false => written.before_the_name(name),
                })
            }
            Language::Rust => {
                if written.is_copied_in_rust() || text.starts_with("&mut") {
                    let mutable = if is_changed { "mut " } else { "" };
                    return Ok(plain(format!("{mutable}{name}: {text}")));
                }
                let is_declared_mutable = self
                    .file
                    .names
                    .get(id)
                    .and_then(|variable| self.file.node_over(variable.declared.clone()))
                    .and_then(|declared| declared.parent())
                    .is_some_and(|around| {
                        has_child_of_kind(around, "mutable_specifier")
                            || around.kind() == "mut_pattern"
                    });
                let may_change = is_declared_mutable
                    && (is_changed || is_changed_through || self.is_called_on(id));
                if !is_needed_after {
                    let mutable = if may_change { "mut " } else { "" };
                    return Ok(plain(format!("{mutable}{name}: {text}")));
                }
                if is_changed {
                    return Err(format!(
                        "`{name}` is set as a whole here and needed after the selection, which a `{text}` behind a reference cannot be"
                    ));
                }
                let borrowed = if may_change { "&mut " } else { "&" };
                Parameter {
                    declared: format!("{name}: {borrowed}{text}"),
                    given: format!("{borrowed}{name}"),
                }
            }
            Language::JavaScript | Language::Python => plain(name.to_string()),
        })
    }

    fn places_inside(&self, id: usize) -> Vec<Node<'a>> {
        let Some(variable) = self.file.names.get(id) else {
            return Vec::new();
        };
        variable
            .places
            .iter()
            .filter(|place| self.holds(place))
            .filter_map(|place| self.file.node_over(place.clone()))
            .collect()
    }

    fn is_only_looked_into(&self, id: usize) -> bool {
        self.places_inside(id).into_iter().all(is_looked_into)
    }

    fn is_called_on(&self, id: usize) -> bool {
        self.places_inside(id).into_iter().any(|place| {
            place
                .parent()
                .filter(|around| member(*around).is_some())
                .is_some_and(is_what_is_called)
        })
    }

    /// The type that the new function says it gives back.
    fn given_type(&self, end: End, results: &[Carried]) -> Result<Option<String>, String> {
        let file = self.file;
        if !file.language.writes_types() {
            return Ok(None);
        }
        if let Selected::Expression(expression) = &self.selected {
            if file.language == Language::TypeScript {
                return Ok(None);
            }
            let asked = file.type_asked_for(*expression);
            let is_a_constant_of_java =
                file.language == Language::Java && is_a_constant(without_parentheses(*expression));
            let written = if file.takes_the_type_asked_for(*expression) {
                asked
            } else if is_a_constant_of_java {
                // A `byte` takes an `int` from a constant and not from a function.
                asked.or_else(|| file.type_of_value(*expression))
            } else {
                file.type_of_value(*expression).or(asked)
            }
            .and_then(|written| written.given_back());
            return written.map(Some).ok_or_else(|| {
                format!(
                    "No declaration says the type of {}, and the new function has to say it",
                    file.quoted(*expression)
                )
            });
        }
        if end == End::GivesItsValue {
            let last = self.last().ok_or("There is nothing in the selection")?;
            return file
                .type_of_value(last)
                .map(|written| Some(written.text))
                .ok_or_else(|| {
                    "No declaration says the type of what the selection gives".to_string()
                });
        }
        if matches!(end, End::Returns | End::GivesTheResult) {
            // All that leaves the closure around the selection is what it throws.
            if self.nearest != self.home {
                return Ok(None);
            }
            if file.language == Language::Go {
                let given = file
                    .results_of(self.home)
                    .ok_or("The results of this function cannot be read")?;
                let returns_by_name = !given.is_empty()
                    && self
                        .found(&["return_statement"])
                        .iter()
                        .any(|node| children(*node).is_empty());
                if returns_by_name {
                    return Err(
                        "The selection returns the named results of this function".to_string()
                    );
                }
                return Ok(match given.as_slice() {
                    [] => None,
                    [one] => Some(one.clone()),
                    many => Some(format!("({})", many.join(", "))),
                });
            }
            return Ok(file.type_given_by(self.home).map(|written| written.text));
        }
        if file.language == Language::TypeScript {
            return Ok(None);
        }
        let mut types = Vec::new();
        for result in results {
            let written = result
                .written
                .as_ref()
                .and_then(Type::given_back)
                .ok_or_else(|| format!("`{}` cannot be given back", result.name))?;
            types.push(written);
        }
        if file.language == Language::Rust && types.iter().any(|written| written.starts_with('&')) {
            return Err(
                "The selection gives back a reference, and how long it lives is not written"
                    .to_string(),
            );
        }
        Ok(match types.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            many => Some(format!("({})", many.join(", "))),
        })
    }

    fn name(&self) -> String {
        let is_taken = |name: &str| self.file.text.contains(name);
        if !is_taken(NAME) {
            return NAME.to_string();
        }
        (2..)
            .map(|number| format!("{NAME}{number}"))
            .find(|name| !is_taken(name))
            .unwrap_or_else(|| NAME.to_string())
    }

    fn is_asynchronous(&self) -> bool {
        !self
            .found(&["await", "await_expression", "co_await_expression"])
            .is_empty()
    }

    /// What stands in the place of the selection.
    fn call(
        &self,
        name: &str,
        parameters: &[Parameter],
        end: End,
        results: &[Carried],
    ) -> Result<Written, String> {
        let file = self.file;
        let language = file.language;
        let given = parameters
            .iter()
            .map(|parameter| parameter.given.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let is_a_method = self.is_a_method();
        let before = match language {
            Language::Go | Language::Python if is_a_method => {
                let receiver = self
                    .receiver()
                    .and_then(|id| file.names.get(id))
                    .ok_or("The receiver of this method has no name")?;
                format!("{}.", receiver.name)
            }
            Language::Python if self.is_in_a_class_of_python() => {
                let class = file.class_around(self.home);
                let name = class.and_then(|class| class.child_by_field_name("name"));
                format!(
                    "{}.",
                    name.map(|name| file.text_of(name)).unwrap_or_default()
                )
            }
            Language::Rust => match (is_a_method, self.is_in_an_impl()) {
                (true, _) => "self.".to_string(),
                (false, true) => "Self::".to_string(),
                (false, false) => String::new(),
            },
            Language::JavaScript | Language::TypeScript if is_a_method => "this.".to_string(),
            _ => String::new(),
        };
        let awaited = self.is_asynchronous();
        let waits_in_front = awaited && language != Language::Rust;
        let behind = match awaited && language == Language::Rust {
            true => ".await",
            false => "",
        };
        let mut call = Written::default();
        if waits_in_front {
            call = call.text("await ");
        }
        let call = call
            .text(&before)
            .name(name)
            .text(&format!("({given}){behind}"));
        if let Selected::Expression(expression) = &self.selected {
            let needs_parentheses = waits_in_front && is_looked_into(*expression);
            return Ok(match needs_parentheses {
                true => Written::default().text("(").then(call).text(")"),
                false => call,
            });
        }
        let stop = match file.ends_statements_with_semicolons() {
            true => ";",
            false => "",
        };
        let indentation = file.indentation_at(self.range.start).to_string();
        if matches!(end, End::GivesItsValue | End::GivesTheResult) {
            return Ok(call);
        }
        if end == End::Returns {
            let gives_something = match language {
                Language::JavaScript | Language::TypeScript | Language::Python => self
                    .found(&["return_statement"])
                    .iter()
                    .any(|node| !children(*node).is_empty()),
                _ => self.given_type(end, results)?.is_some(),
            };
            return Ok(match gives_something {
                true => Written::default().text("return ").then(call).text(stop),
                false => call.text(&format!("{stop}\n{indentation}return{stop}")),
            });
        }
        let names = results
            .iter()
            .map(|result| result.name.as_str())
            .collect::<Vec<_>>();
        let are_new = results.iter().all(|result| result.is_declared_inside);
        let is_set_later = results
            .iter()
            .any(|result| self.is_changed_later(result.id));
        let head = match (language, names.as_slice()) {
            (_, []) => String::new(),
            (Language::Go, _) => self.assignment_in_go(results, &indentation)?,
            (Language::Python, _) => format!("{} = ", names.join(", ")),
            (Language::JavaScript | Language::TypeScript, names) => {
                let keyword = if is_set_later { "let" } else { "const" };
                match (names, are_new) {
                    ([one], true) => format!("{keyword} {one} = "),
                    ([one], false) => format!("{one} = "),
                    (many, true) => format!("{keyword} {{ {} }} = ", many.join(", ")),
                    (many, false) => {
                        let mut head = String::new();
                        for new in results.iter().filter(|result| result.is_declared_inside) {
                            head.push_str(&format!("let {}{stop}\n{indentation}", new.name));
                        }
                        // Without it a line that starts with a bracket goes on with the one above.
                        let apart = if stop.is_empty() { ";" } else { "" };
                        let many = many.join(", ");
                        return Ok(Written::default()
                            .text(&format!("{head}{apart}({{ {many} }} = "))
                            .then(call)
                            .text(&format!("){stop}")));
                    }
                }
            }
            (Language::Rust, _) => {
                let spelled = |result: &Carried, is_declared: bool| {
                    let is_mutable = is_declared && self.is_changed_later(result.id);
                    format!("{}{}", if is_mutable { "mut " } else { "" }, result.name)
                };
                let all = results
                    .iter()
                    .map(|result| spelled(result, are_new))
                    .collect::<Vec<_>>();
                let all = match all.as_slice() {
                    [one] => one.clone(),
                    many => format!("({})", many.join(", ")),
                };
                let mut head = String::new();
                if !are_new {
                    for new in results.iter().filter(|result| result.is_declared_inside) {
                        head.push_str(&format!("let {};\n{indentation}", spelled(new, true)));
                    }
                }
                format!("{head}{}{all} = ", if are_new { "let " } else { "" })
            }
            (Language::Java | Language::C | Language::Cpp, names) => {
                let [one] = names else {
                    return Err("A function gives back only one value".to_string());
                };
                let written = results.first().and_then(|result| result.written.as_ref());
                match (are_new, written) {
                    (true, Some(written)) => format!("{} = ", written.before_the_name(one)),
                    _ => format!("{one} = "),
                }
            }
        };
        Ok(Written::default().text(&head).then(call).text(stop))
    }

    /// `:=` where something new is among the results. It would hide a variable of a block
    /// further out, so there the new ones are declared in front.
    fn assignment_in_go(&self, results: &[Carried], indentation: &str) -> Result<String, String> {
        let names = results
            .iter()
            .map(|result| result.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let block = self.nodes().first().and_then(|first| first.parent());
        let is_of_this_block = |id: usize| {
            self.file
                .names
                .get(id)
                .and_then(|variable| self.file.node_over(variable.declared.clone()))
                .and_then(|declared| {
                    ancestors(declared)
                        .find(|around| around.kind() == "statement_list")
                        .filter(|list| Some(*list) == block)
                })
                .is_some()
        };
        let old = results
            .iter()
            .filter(|result| !result.is_declared_inside)
            .collect::<Vec<_>>();
        if old.len() == results.len() {
            return Ok(format!("{names} = "));
        }
        if old.iter().all(|result| is_of_this_block(result.id)) {
            return Ok(format!("{names} := "));
        }
        let mut head = String::new();
        for result in results.iter().filter(|result| result.is_declared_inside) {
            let written = result.written.as_ref().ok_or("A type is missing")?;
            head.push_str(&format!(
                "var {} {}\n{indentation}",
                result.name, written.text
            ));
        }
        Ok(format!("{head}{names} = "))
    }

    fn is_changed_later(&self, id: usize) -> bool {
        self.file.names.get(id).is_some_and(|variable| {
            variable
                .places
                .iter()
                .filter(|place| place.start >= self.range.end)
                .any(|place| {
                    let is_written =
                        matches!(self.file.use_at(id, place), Use::Written | Use::Changed);
                    let is_called_on = self.file.language == Language::Rust
                        && self.file.node_over(place.clone()).is_some_and(|node| {
                            let was_mutable = self
                                .file
                                .node_over(variable.declared.clone())
                                .and_then(|declared| declared.parent())
                                .is_some_and(|around| {
                                    has_child_of_kind(around, "mutable_specifier")
                                });
                            was_mutable && is_looked_into(node)
                        });
                    is_written || is_called_on
                })
        })
    }

    fn is_in_an_impl(&self) -> bool {
        self.home
            .parent()
            .and_then(|around| around.parent())
            .is_some_and(|around| matches!(around.kind(), "impl_item" | "trait_item"))
    }

    /// Whether the new function needs what a method is called on.
    fn is_a_method(&self) -> bool {
        match self.file.language {
            Language::Go => self
                .receiver()
                .is_some_and(|id| !self.places_inside(id).is_empty()),
            Language::Python => self.is_a_method_of_python(),
            Language::Rust => self.uses_itself() && self.is_in_an_impl(),
            Language::JavaScript | Language::TypeScript => self.is_a_method_of_a_script(),
            _ => false,
        }
    }

    fn function(
        &self,
        name: &str,
        parameters: &[Parameter],
        gives: Option<&str>,
        end: End,
        results: &[Carried],
        set_inside: &[(String, Option<Type>)],
    ) -> Result<Edit, String> {
        let file = self.file;
        let language = file.language;
        let anchor = self.anchor();
        let outer = file.indentation_at(anchor.start_byte()).to_string();
        let level = file.level_of(self.home);
        let inner = format!("{outer}{}", level.unwrap_or(&file.indentation));
        let takes = parameters
            .iter()
            .map(|parameter| parameter.declared.as_str())
            .collect::<Vec<_>>();
        let list = takes.join(", ");
        let (before, after) = self.head(&list, gives)?;

        let mut body = Vec::new();
        for (name, written) in set_inside {
            let declared = match (language, written) {
                (Language::Go, Some(written)) => format!("var {name} {}", written.text),
                (Language::Java | Language::C | Language::Cpp, Some(written)) => {
                    format!("{};", written.before_the_name(name))
                }
                (Language::Rust, _) => format!("let {name};"),
                (Language::TypeScript, Some(written)) => format!("let {name}: {};", written.text),
                (Language::JavaScript, _) => format!("let {name};"),
                _ => continue,
            };
            body.push(format!("{inner}{declared}"));
        }
        let mut text = self.moved_to(&inner);
        let stop = match file.ends_statements_with_semicolons() {
            true => ";",
            false => "",
        };
        let names = results
            .iter()
            .map(|result| result.name.as_str())
            .collect::<Vec<_>>();
        let last = match (&self.selected, names.as_slice()) {
            (Selected::Expression(expression), _) => {
                text = match language {
                    Language::Rust => text,
                    _ if needs_brackets_around_its_lines(file, *expression) => {
                        format!("return ({text})")
                    }
                    _ => format!("return {text}{stop}"),
                };
                None
            }
            (_, []) => None,
            (_, names) => {
                let ends_open = language == Language::Rust
                    && self.last().is_some_and(|last| {
                        !matches!(last.kind(), "expression_statement" | "let_declaration")
                    })
                    && end == End::GoesOn;
                if ends_open {
                    text.push(';');
                }
                let many = names.join(", ");
                Some(match (language, names.len()) {
                    (Language::Rust, 1) => many,
                    (Language::Rust, _) => format!("({many})"),
                    (_, 1) => format!("return {many}{stop}"),
                    (Language::JavaScript | Language::TypeScript, _) => {
                        format!("return {{ {many} }}{stop}")
                    }
                    _ => format!("return {many}{stop}"),
                })
            }
        };
        body.push(format!("{inner}{text}"));
        body.extend(last.map(|last| format!("{inner}{last}")));

        let closing = match language {
            Language::Python => String::new(),
            _ => format!("\n{outer}}}"),
        };
        let new = Written::default()
            .text(&before)
            .name(name)
            .text(&format!("{after}\n{}{closing}", body.join("\n")));

        let stands_before = language.is_c_or_cpp() && file.class_around(self.home).is_none();
        if stands_before {
            // C knows a function only from its declaration on.
            let start = self.start_with_comments(anchor);
            return Ok(new.text(&format!("\n\n{outer}")).in_place_of(start..start));
        }
        let at = self.end_with_a_comment(anchor);
        let gap = match language == Language::Python && !self.is_in_a_class_of_python() {
            true => "\n\n\n",
            false => "\n\n",
        };
        Ok(Written::default()
            .text(&format!("{gap}{outer}"))
            .then(new)
            .in_place_of(at..at))
    }

    /// Everything of the new function up to its name, and from there to its body.
    fn head(&self, list: &str, gives: Option<&str>) -> Result<(String, String), String> {
        let file = self.file;
        let is_a_method = self.is_a_method();
        let is_asynchronous = self.is_asynchronous();
        let outer = file.indentation_at(self.anchor().start_byte()).to_string();
        let modifiers = children(self.home)
            .into_iter()
            .find(|part| matches!(part.kind(), "modifiers" | "function_modifiers"))
            .map(|part| file.text_of(part))
            .unwrap_or_default();
        let is_static = modifiers.split_whitespace().any(|word| word == "static");
        let with_first = |first: &str| match list.is_empty() {
            true => first.to_string(),
            false => format!("{first}, {list}"),
        };
        Ok(match file.language {
            Language::Go => {
                let receiver = self
                    .home
                    .child_by_field_name("receiver")
                    .filter(|_| is_a_method)
                    .map(|receiver| format!("{} ", file.text_of(receiver)))
                    .unwrap_or_default();
                let gives = gives.map(|gives| format!(" {gives}")).unwrap_or_default();
                (format!("func {receiver}"), format!("({list}){gives} {{"))
            }
            Language::Java => {
                let mut thrown = self
                    .home
                    .child_by_field_name("throws")
                    .or_else(|| {
                        children(self.home)
                            .into_iter()
                            .find(|part| part.kind() == "throws")
                    })
                    .map(|throws| {
                        children(throws)
                            .into_iter()
                            .map(|one| file.text_of(one).to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                thrown.extend(self.caught_around());
                let mut seen = Vec::new();
                thrown.retain(|one| {
                    let is_new = !seen.contains(one);
                    seen.push(one.clone());
                    is_new
                });
                let thrown = match thrown.is_empty() {
                    true => String::new(),
                    false => format!(" throws {}", thrown.join(", ")),
                };
                let is_static = if is_static { "static " } else { "" };
                (
                    format!("private {is_static}{} ", gives.unwrap_or("void")),
                    format!("({list}){thrown} {{"),
                )
            }
            Language::Python => {
                let mut before = String::new();
                for decorator in self.decorators() {
                    if matches!(decorator.as_str(), "@staticmethod" | "@classmethod") {
                        before.push_str(&format!("{decorator}\n{outer}"));
                    }
                }
                before.push_str(if is_asynchronous {
                    "async def "
                } else {
                    "def "
                });
                let receiver = self.receiver().and_then(|id| file.names.get(id));
                let list = match receiver {
                    Some(receiver) => with_first(&receiver.name),
                    None => list.to_string(),
                };
                (before, format!("({list}):"))
            }
            Language::Rust => {
                let is_unsafe = modifiers.split_whitespace().any(|word| word == "unsafe")
                    || self.nodes().first().is_some_and(|first| {
                        ancestors(*first)
                            .take_while(|around| *around != self.home)
                            .any(|around| around.kind() == "unsafe_block")
                    });
                let list = match is_a_method {
                    true => with_first(self.itself_in_rust()?),
                    false => list.to_string(),
                };
                let gives = gives
                    .filter(|gives| *gives != "()")
                    .map(|gives| format!(" -> {gives}"))
                    .unwrap_or_default();
                let is_asynchronous = if is_asynchronous { "async " } else { "" };
                let is_unsafe = if is_unsafe { "unsafe " } else { "" };
                (
                    format!("{is_asynchronous}{is_unsafe}fn "),
                    format!("({list}){gives} {{"),
                )
            }
            Language::JavaScript | Language::TypeScript => {
                let is_static = has_child_of_kind(self.home, "static");
                let mut before = String::new();
                if is_a_method {
                    if file.language == Language::TypeScript {
                        before.push_str("private ");
                    }
                    before.push_str(if is_static { "static " } else { "" });
                    before.push_str(if is_asynchronous { "async " } else { "" });
                } else {
                    before.push_str(if is_asynchronous { "async " } else { "" });
                    before.push_str("function ");
                }
                (before, format!("({list}) {{"))
            }
            Language::C | Language::Cpp => {
                let is_in_a_class = file.class_around(self.home).is_some();
                let keeps_the_object = is_in_a_class
                    && self
                        .home
                        .child_by_field_name("declarator")
                        .is_some_and(|declarator| has_child_of_kind(declarator, "type_qualifier"));
                let is_static = !is_in_a_class
                    || children(self.home)
                        .iter()
                        .any(|part| file.text_of(*part) == "static");
                let gives = gives.unwrap_or("void");
                let blank = if gives.ends_with(['*', '&']) { "" } else { " " };
                let list = match list.is_empty() && file.language == Language::C {
                    true => "void",
                    false => list,
                };
                (
                    format!("{}{gives}{blank}", if is_static { "static " } else { "" }),
                    format!(
                        "({list}){} {{",
                        if keeps_the_object { " const" } else { "" }
                    ),
                )
            }
        })
    }

    /// `&self` or `&mut self`, whichever the selection needs.
    fn itself_in_rust(&self) -> Result<&'static str, String> {
        let taken = self
            .home
            .child_by_field_name("parameters")
            .and_then(|parameters| {
                children(parameters)
                    .into_iter()
                    .find(|part| part.kind() == "self_parameter")
            })
            .map(|part| self.file.text_of(part))
            .ok_or("This function takes no `self`")?;
        if !taken.starts_with('&') {
            return Err("This method takes `self` by value, so another one cannot".to_string());
        }
        if !taken.contains("mut") {
            return Ok("&self");
        }
        let mut may_change = false;
        for node in self.nodes() {
            walk(node, &mut |part| {
                if part.kind() == "self" {
                    let path = paths_from(part).last().unwrap_or(part);
                    let is_lent = path.parent().is_some_and(|around| {
                        around.kind() == "arguments"
                            || around.kind() == "reference_expression"
                                && has_child_of_kind(around, "mutable_specifier")
                    });
                    may_change |=
                        is_written_to(self.file, path) || is_what_is_called(path) || is_lent;
                }
                true
            });
        }
        Ok(if may_change { "&mut self" } else { "&self" })
    }

    /// What the `catch` blocks around the selection wait for.
    fn caught_around(&self) -> Vec<String> {
        let Some(first) = self.nodes().first().copied() else {
            return Vec::new();
        };
        let mut caught = Vec::new();
        for around in ancestors(first).take_while(|around| *around != self.home) {
            let is_tried = matches!(
                around.kind(),
                "try_statement" | "try_with_resources_statement"
            ) && around
                .child_by_field_name("body")
                .is_some_and(|body| is_inside(first, body));
            if !is_tried {
                continue;
            }
            for clause in children(around) {
                walk(clause, &mut |part| {
                    if part.kind() == "catch_type" {
                        caught.extend(
                            children(part)
                                .into_iter()
                                .map(|one| self.file.text_of(one).to_string()),
                        );
                    }
                    clause.kind() == "catch_clause"
                        && !matches!(part.kind(), "block" | "catch_type")
                });
            }
        }
        caught
    }

    /// What the new function stands behind.
    fn anchor(&self) -> Node<'a> {
        let is_a_method_of_a_script = self.is_a_method_of_a_script();
        let mut anchor = self.home;
        while let Some(around) = anchor.parent() {
            let is_a_part_of_the_declaration = match self.file.language {
                Language::Python => around.kind() == "decorated_definition",
                Language::Cpp => around.kind() == "template_declaration",
                Language::JavaScript | Language::TypeScript => {
                    !is_a_method_of_a_script && around.kind() != "program"
                }
                _ => false,
            };
            if !is_a_part_of_the_declaration {
                break;
            }
            anchor = around;
        }
        anchor
    }

    /// Where a declaration ends, with the `;` and the comment behind it on its line.
    fn end_with_a_comment(&self, node: Node) -> usize {
        let end = node.end_byte();
        let rest = self
            .file
            .text_in(end..self.file.end_of_line(end))
            .trim_end();
        let behind = rest
            .trim_start()
            .trim_start_matches([';', ','])
            .trim_start();
        let is_a_comment = ["//", "/*", "#"]
            .iter()
            .any(|sign| behind.starts_with(sign))
            && behind.find("*/").is_none_or(|at| at + 2 == behind.len());
        match behind.is_empty() || is_a_comment {
            true => end + rest.len(),
            false => end,
        }
    }

    /// Where the comment right above a declaration starts.
    fn start_with_comments(&self, node: Node) -> usize {
        let mut start = node.start_byte();
        let mut before = node.prev_named_sibling();
        while let Some(comment) = before
            && comment.kind() == "comment"
            && self.file.is_first_on_its_line(comment.start_byte())
            && self
                .file
                .text_in(comment.end_byte()..start)
                .matches('\n')
                .count()
                < 2
        {
            start = comment.start_byte();
            before = comment.prev_named_sibling();
        }
        start
    }

    /// The selected text with its lines moved to another indentation. The lines of a string stay
    /// as they are.
    fn moved_to(&self, inner: &str) -> String {
        let file = self.file;
        let old = file.indentation_at(self.range.start);
        let mut strings = Vec::new();
        for node in self.nodes() {
            walk(node, &mut |part| {
                if is_a_string(part) {
                    strings.push(part.byte_range());
                }
                !is_a_string(part)
            });
        }
        let mut moved = String::new();
        let mut at = self.range.start;
        for line in file.text_in(self.range.clone()).split_inclusive('\n') {
            let is_in_a_string = strings
                .iter()
                .any(|string| string.start < at && at < string.end);
            if at == self.range.start || is_in_a_string || line.trim().is_empty() {
                moved.push_str(line);
            } else {
                moved.push_str(inner);
                moved.push_str(line.strip_prefix(old).unwrap_or_else(|| line.trim_start()));
            }
            at += line.len();
        }
        moved
    }
}
