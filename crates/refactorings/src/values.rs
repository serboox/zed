use std::ops::Range;

use tree_sitter::Node;

use crate::calls::Known;

use crate::syntax::{
    Language, SourceFile, ancestors, called, children, field_of, holds_statements, indexed,
    is_a_comprehension, is_a_function, is_a_loop, is_a_name, is_a_number, is_read_when_written,
    is_worked_out_once, is_written_into, is_written_to, member, operator_of, paths_from,
    pointed_to_by, runs_later, walk, without_parentheses, written_by,
};

/// What the outermost object of `a.b[0].c()` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Root {
    Variable(usize),
    /// `this` and `self`.
    This,
    /// Something bound at the top level of this file or in another one.
    Named(String),
}

/// What an expression reads and does, which decides where else it can be worked out.
#[derive(Debug, Default)]
pub struct Value {
    /// The variables of the function it reads, in the order they are written.
    pub variables: Vec<usize>,
    /// The other names in it: functions, types, packages, globals.
    pub outside_names: Vec<String>,
    /// Those of them that may be variables.
    globals: Vec<String>,
    fields: Vec<String>,
    /// Whose fields, elements and methods it reads.
    looks_into: Vec<Root>,
    /// What it uses as a whole.
    whole: Vec<Root>,
    /// Whether it is nothing but a name, so that it stays the same thing whatever is done to it.
    is_a_name: bool,
    /// Its text without blanks where it is a path like `a.b[0]`.
    path: Option<String>,
    /// Whether a change of its parts, such as `a.b.c = 1` for `a.b`, is no change of it.
    lets_its_parts_change: bool,
    /// Whether it looks at what is in something: an element, what a pointer points to, the length.
    reads_elements: bool,
    /// Whether it reads anything that other code can reach too, as a field behind a pointer is.
    reads_shared: bool,
    /// What has to be there for it to be worked out at all: the `a` of `a.b`, both of `a[i]`, the
    /// `b` of `a / b`.
    needs: Vec<String>,
    /// Its first call that may do more than give an answer.
    pub acts: Option<Range<usize>>,
    /// Whether every time it is worked out gives another object.
    pub makes_something: bool,
}

impl Value {
    pub fn without_what_it_does(self) -> Self {
        Self { acts: None, ..self }
    }

    /// The value for one who looks at the thing itself and not at a copy of it.
    pub fn of_the_thing_itself(self) -> Self {
        Self {
            lets_its_parts_change: true,
            ..self
        }
    }
}

/// One place that may change a value.
#[derive(Debug, Clone)]
struct Change {
    range: Range<usize>,
    /// What is written to, or the call.
    changing: Range<usize>,
    how: &'static str,
}

/// All that may change a value in one part of the text, found in one reading of it.
pub struct Changes {
    /// In the order of the text.
    found: Vec<Change>,
    /// The same by where they end.
    by_end: Vec<usize>,
}

/// What stands between two places and may change a value.
pub struct Cause {
    pub line: usize,
    /// In words, as in "`total` is assigned".
    pub what: String,
}

impl SourceFile {
    pub fn root_of(&self, node: Node) -> Option<Root> {
        let mut node = without_parentheses(node);
        loop {
            node = without_parentheses(node);
            if let Some((object, _)) = member(node) {
                node = object;
            } else if let Some(object) = indexed(node) {
                node = object;
            } else if let Some(object) = pointed_to_by(self, node) {
                node = object;
            } else if let Some(receiver) = called(node).and_then(|called| called.receiver) {
                node = receiver;
            } else if matches!(
                node.kind(),
                "non_null_expression"
                    | "try_expression"
                    | "await_expression"
                    | "await"
                    | "reference_expression"
                    | "unary_expression"
                    | "pointer_expression"
            ) {
                node = node
                    .child_by_field_name("value")
                    .or_else(|| children(node).last().copied())?;
            } else {
                break;
            }
        }
        if matches!(node.kind(), "this" | "self") {
            return Some(Root::This);
        }
        if !is_a_name(node) {
            return None;
        }
        Some(match self.names.at(node.start_byte()) {
            Some(id) => Root::Variable(id),
            None => Root::Named(self.text_of(node).to_string()),
        })
    }

    pub fn value_of(&self, expression: Node) -> Value {
        let mut value = Value {
            is_a_name: is_a_name(without_parentheses(expression)),
            path: self.path_of(without_parentheses(expression)),
            ..Value::default()
        };
        walk(expression, &mut |node| {
            if node.is_extra() || is_a_type(node) {
                return false;
            }
            if let Some((object, name)) = member(node) {
                let is_a_callee = is_what_is_called(node);
                if !is_a_callee {
                    value.fields.push(self.text_of(name).to_string());
                    value.looks_into.extend(self.root_of(object));
                    value.reads_shared |= !self.is_out_of_reach(node);
                }
                value.needs.push(self.text_of(object).to_string());
            } else if let Some(object) = indexed(node) {
                value.reads_elements = true;
                value.reads_shared |= !self.is_out_of_reach(node);
                value.looks_into.extend(self.root_of(object));
                for part in children(node) {
                    let text = self.text_of(part).trim_matches(['[', ']']);
                    value.needs.push(text.to_string());
                }
            } else if let Some(object) = pointed_to_by(self, node) {
                value.reads_elements = true;
                value.reads_shared |= !self.is_out_of_reach(node);
                value.looks_into.extend(self.root_of(object));
                value.needs.push(self.text_of(object).to_string());
            } else if let Some(divisor) = node.child_by_field_name("right")
                && matches!(operator_of(self, node).as_str(), "/" | "%" | "//")
            {
                value.needs.push(self.text_of(divisor).to_string());
            }
            // `a + 1` needs an `a` that is no `None` or `null`.
            if matches!(self.language, Language::Java | Language::Python)
                && matches!(
                    node.kind(),
                    "binary_expression"
                        | "binary_operator"
                        | "unary_operator"
                        | "comparison_operator"
                )
            {
                let operands = children(node).into_iter();
                value
                    .needs
                    .extend(operands.map(|operand| self.text_of(operand).to_string()));
            }
            if let Some(container) = gone_through_by(self, node) {
                self.look_into(container, &mut value);
            }
            if makes_an_object(node) {
                value.makes_something = true;
            }
            if self.acts(node) || jumps_away(node) {
                value.acts.get_or_insert(node.byte_range());
            } else if let Some(called) = called(node) {
                // A slice of Go keeps its length in the variable itself.
                let asks_for_a_length = self.language == Language::Go
                    && matches!(self.text_of(called.name), "cap" | "len");
                value.makes_something |= self.known(node) == Known::Makes;
                if let Some(receiver) = called.receiver
                    && !matches!(self.root_of(receiver), None | Some(Root::Named(_)))
                {
                    self.look_into(receiver, &mut value);
                }
                for argument in called.arguments {
                    let is_kept_in_the_variable = asks_for_a_length
                        && self
                            .type_of_value(argument)
                            .is_some_and(|written| written.text.starts_with('['));
                    if is_a_name(argument) && !is_kept_in_the_variable {
                        self.look_into(argument, &mut value);
                    }
                    value.needs.push(self.text_of(argument).to_string());
                }
            }
            if is_a_name(node) {
                match self.names.at(node.start_byte()) {
                    Some(id) => {
                        if !value.variables.contains(&id) {
                            value.variables.push(id);
                        }
                        if !is_looked_into(node) {
                            value.whole.push(Root::Variable(id));
                        }
                    }
                    None if self.names_something_outside(node) => {
                        let name = self.text_of(node).to_string();
                        if !is_what_is_called(node)
                            && !is_looked_into(node)
                            && !self.is_a_constant_of_the_file(&name)
                        {
                            value.globals.push(name.clone());
                        }
                        value.outside_names.push(name);
                    }
                    None => {}
                }
            }
            true
        });
        value.variables.retain(|id| {
            self.names
                .get(*id)
                .is_some_and(|variable| !variable.is_a_type)
        });
        // What it binds itself is nothing that it reads.
        value.variables.retain(|id| {
            self.names.get(*id).is_some_and(|variable| {
                !(expression.start_byte() <= variable.declared.start
                    && variable.declared.end <= expression.end_byte())
            })
        });
        value.reads_shared |= value
            .variables
            .iter()
            .any(|id| self.is_lent(*id) || self.is_another_name(*id));
        value
    }

    fn path_of(&self, node: Node) -> Option<String> {
        let is_a_path = is_a_name(node)
            || member(node).is_some()
            || indexed(node).is_some()
            || pointed_to_by(self, node).is_some();
        is_a_path.then(|| self.text_of(node).split_whitespace().collect())
    }

    /// Whether writing to `target` changes only a part of what the value names, if it is a structure
    /// that the language copies.
    fn is_a_part_of(&self, value: &Value, target: Node) -> bool {
        self.language.copies_structures()
            && value.path.is_some()
            && std::iter::successors(Some(target), |path| {
                member(*path)
                    .map(|(object, _)| object)
                    .or_else(|| indexed(*path))
                    .map(without_parentheses)
            })
            .skip(1)
            .any(|object| self.path_of(object) == value.path)
    }

    /// Adds what is inside of `container` to what the value reads.
    fn look_into(&self, container: Node, value: &mut Value) {
        value.looks_into.extend(self.root_of(container));
        let is_plain = self
            .type_of_value(container)
            .is_some_and(|written| written.is_plain(self.language));
        if !is_plain {
            value.reads_elements = true;
            value.reads_shared |= self.language != Language::Rust;
        }
    }

    /// Whether a name that this file does not declare as a variable is one that nobody changes:
    /// `MAX_SIZE`, or what a `const` says.
    fn is_a_constant_of_the_file(&self, name: &str) -> bool {
        !name.chars().any(char::is_lowercase)
            || self.language == Language::Rust
            || self.constants().contains_key(name)
    }

    /// Whether the path names something that only a write through a variable of this function can
    /// change: the variable, or a field of the structure that it holds itself.
    fn is_out_of_reach(&self, path: Node) -> bool {
        let path = without_parentheses(path);
        if self.language == Language::Rust {
            // Nobody else can write to what is borrowed or owned here.
            return !matches!(self.root_of(path), None | Some(Root::Named(_)));
        }
        if is_a_name(path) {
            return matches!(self.root_of(path), Some(Root::Variable(id)) if !self.is_lent(id));
        }
        if let Some((object, name)) = member(path) {
            let written = self.type_of_value(object);
            let is_a_fixed_length =
                self.language == Language::Java && self.text_of(name) == "length";
            let is_held_itself = written.is_some_and(|written| {
                written.is_plain(self.language)
                    || self.language.copies_structures()
                        && !written.is_a_reference(self.language)
                        && operator_of(self, path) != "->"
            });
            return (is_a_fixed_length || is_held_itself) && self.is_out_of_reach(object);
        }
        // An array of Go is a value like a structure.
        self.language == Language::Go
            && indexed(path).is_some_and(|object| {
                let is_an_array = self.type_of_value(object).is_some_and(|written| {
                    written.text.starts_with('[') && !written.text.starts_with("[]")
                });
                is_an_array && self.is_out_of_reach(object)
            })
    }

    /// Whether other code may have a way to the variable itself: a pointer or a reference to it, or
    /// a function inside of its own that writes it.
    pub fn is_lent(&self, id: usize) -> bool {
        if let Some(known) = self.lent.borrow().get(&id) {
            return *known;
        }
        let is_lent = self.is_lent_at(id, |_| true);
        self.lent.borrow_mut().insert(id, is_lent);
        is_lent
    }

    /// Whether it is a reference of C++, and so another name of something.
    pub fn is_another_name(&self, id: usize) -> bool {
        self.language == Language::Cpp
            && self
                .type_of(id)
                .is_some_and(|written| written.text.ends_with('&'))
    }

    /// The same for what is done at some of its places.
    pub fn is_lent_at(&self, id: usize, is_meant: impl Fn(&Range<usize>) -> bool) -> bool {
        let Some(variable) = self.names.get(id) else {
            return false;
        };
        let home = self
            .node_over(variable.declared.clone())
            .and_then(|declared| self.function_around(declared));
        let has_pointers = matches!(self.language, Language::C | Language::Cpp | Language::Go);
        let is_pointed_to_in = |around: Node| match around.kind() {
            "unary_expression" | "pointer_expression" => operator_of(self, around) == "&",
            "slice_expression" | "for_range_loop" => true,
            "init_declarator" => around
                .child_by_field_name("declarator")
                .is_some_and(|declarator| declarator.kind() == "reference_declarator"),
            _ => false,
        };
        variable
            .places
            .iter()
            .filter(|place| **place != variable.declared && is_meant(place))
            .filter_map(|place| self.node_over(place.clone()))
            .any(|place| {
                let is_written_in_a_closure =
                    self.function_around(place) != home && is_written_to(self, place);
                is_written_in_a_closure
                    || has_pointers
                        && paths_from(place)
                            .filter_map(|path| path.parent())
                            .any(is_pointed_to_in)
            })
    }

    /// Whether `condition` looks at something without which `value` could not be worked out, as
    /// `user != nil` does for `user.Name`.
    pub fn makes_sure_of(&self, condition: Node, value: &Value) -> bool {
        let mut is_sure = false;
        walk(condition, &mut |node| {
            let is_a_path = member(node).is_some() && !is_what_is_called(node);
            if is_a_path || is_a_name(node) {
                let text = self.text_of(node);
                is_sure |= value.needs.iter().any(|needed| needed == text);
            }
            !is_sure && !is_a_path
        });
        is_sure
    }

    /// Whether working it out may end in an error, so that it must not be done where it was not done
    /// before.
    pub fn may_fail(&self, expression: Node) -> bool {
        let mut may_fail = false;
        walk(expression, &mut |node| {
            if may_fail || node.is_extra() || is_a_type(node) || runs_later(node) {
                return false;
            }
            may_fail = match node.kind() {
                "type_assertion_expression" | "object_creation_expression" | "new_expression" => {
                    true
                }
                "cast_expression" if self.language == Language::Java => {
                    !node.child_by_field_name("type").is_some_and(|written| {
                        matches!(
                            written.kind(),
                            "integral_type" | "floating_point_type" | "boolean_type"
                        )
                    })
                }
                _ => {
                    called(node).is_some()
                        || indexed(node).is_some()
                        || pointed_to_by(self, node).is_some()
                        || member(node)
                            .is_some_and(|(object, _)| !self.is_surely_there(node, object))
                        || self.divides_by_what_may_be_zero(node)
                }
            };
            !may_fail
        });
        may_fail
    }

    /// Whether the `object` of the path is one that has a field in any case, and no pointer or name
    /// that may lead nowhere.
    fn is_surely_there(&self, path: Node, object: Node) -> bool {
        let object = without_parentheses(object);
        if matches!(object.kind(), "this" | "self") || self.names_a_class_or_a_package(object) {
            return true;
        }
        match self.language {
            Language::Rust => true,
            Language::C | Language::Cpp => operator_of(self, path) != "->",
            Language::Go => self
                .type_of_value(object)
                .is_some_and(|written| !written.is_a_reference(Language::Go)),
            Language::TypeScript => self.type_of_value(object).is_some_and(|written| {
                !written
                    .text
                    .split(|sign: char| !sign.is_alphanumeric())
                    .any(|word| matches!(word, "any" | "null" | "undefined" | "unknown"))
            }),
            Language::Java | Language::JavaScript | Language::Python => false,
        }
    }

    fn divides_by_what_may_be_zero(&self, node: Node) -> bool {
        if self.language.is_a_script()
            || !matches!(operator_of(self, node).as_str(), "/" | "%" | "//")
        {
            return false;
        }
        node.child_by_field_name("right").is_some_and(|divisor| {
            let divisor = without_parentheses(divisor);
            let is_another_number_than_zero = is_a_number(divisor)
                && self
                    .text_of(divisor)
                    .contains(|sign| matches!(sign, '1'..='9'));
            let is_a_fraction = self.language != Language::Python
                && self.type_of_value(divisor).is_some_and(|written| {
                    matches!(
                        written.text.as_str(),
                        "double" | "f32" | "f64" | "float" | "float32" | "float64"
                    )
                });
            !is_another_number_than_zero && !is_a_fraction
        })
    }

    /// Whether a name that is no variable of the function is one of the file or of another one,
    /// and not the key of an argument or of a field.
    pub fn names_something_outside(&self, node: Node) -> bool {
        let Some(around) = node.parent() else {
            return false;
        };
        let field = field_of(node);
        if member(around).is_some_and(|(_, name)| name == node) {
            return false;
        }
        !matches!(
            (around.kind(), field),
            ("keyword_argument", Some("name"))
                | ("method_invocation", Some("name"))
                | ("literal_element", _)
        )
    }

    /// Whether working out this very node, without its parts, may do something.
    fn acts(&self, node: Node) -> bool {
        match node.kind() {
            "assignment_expression"
            | "augmented_assignment_expression"
            | "compound_assignment_expr"
            | "update_expression"
            | "named_expression"
            | "yield"
            | "yield_expression"
            | "await"
            | "await_expression"
            | "co_await_expression"
            | "try_expression"
            | "delete_expression"
            | "macro_invocation" => true,
            "unary_expression" => self.text_of(node).starts_with("<-"),
            "call_expression" | "call" | "method_invocation" => {
                !matches!(self.known(node), Known::Answers | Known::Makes)
            }
            _ => false,
        }
    }

    /// Whether the node writes through a pointer or a reference that may lead to the variable.
    pub fn may_write_by_another_name(&self, node: Node, id: usize) -> bool {
        matches!(self.language, Language::C | Language::Cpp | Language::Go)
            && written_by(self, node).into_iter().any(|target| {
                let target = without_parentheses(target);
                match self.root_of(target) {
                    Some(Root::Variable(written)) if written == id => false,
                    Some(Root::Variable(written)) if is_a_name(target) => {
                        self.is_another_name(written)
                    }
                    _ => !self.is_out_of_reach(target),
                }
            })
    }

    /// Whether the node is a call that may do anything.
    pub fn calls_something_unknown(&self, node: Node) -> bool {
        called(node).is_some() && self.known(node) == Known::Nothing
    }

    /// Reads what is in `within` once and collects all that may change `value`.
    pub fn changes_of(&self, value: &Value, within: Node) -> Changes {
        let mut found = Vec::new();
        walk(within, &mut |node| {
            found.extend(self.change_by(node, value));
            true
        });
        let mut by_end = (0..found.len()).collect::<Vec<_>>();
        by_end.sort_by_key(|at| found.get(*at).map(|change: &Change| change.range.end));
        Changes { found, by_end }
    }

    /// What of `changes` may happen between the byte `from` and the moment `place` is worked out.
    pub fn changed_before(&self, changes: &Changes, from: usize, place: Node) -> Option<Cause> {
        let until = self.worked_out_until(place);
        let ends_at = |at: &usize| changes.found.get(*at).map_or(0, |change| change.range.end);
        let first = changes.by_end.partition_point(|at| ends_at(at) <= from);
        let before = changes
            .by_end
            .iter()
            .skip(first)
            .take_while(|at| ends_at(at) <= until)
            .filter_map(|at| changes.found.get(*at))
            .find(|change| {
                let holds_the_place = change.range.start <= place.start_byte()
                    && place.end_byte() <= change.range.end;
                change.range.start >= from && !holds_the_place
            });
        let again = || {
            let again = self.worked_out_again_in(place, from)?;
            let first = changes
                .found
                .partition_point(|change| change.range.start < again.start);
            changes
                .found
                .iter()
                .skip(first)
                .take_while(|change| change.range.start < again.end)
                .find(|change| change.range.end <= again.end)
        };
        before.or_else(again).map(|change| Cause {
            line: self.line_of(change.changing.start),
            what: format!("{} {}", self.quoted_in(change.changing.clone()), change.how),
        })
    }

    /// The part of the text behind `from` that may run before `place` though it stands behind it: a
    /// turn of a loop sees what the turns before it did, and a function what was done before it was
    /// called.
    fn worked_out_again_in(&self, place: Node, from: usize) -> Option<Range<usize>> {
        let mut again: Option<Range<usize>> = None;
        for around in ancestors(place).take_while(|around| around.start_byte() >= from) {
            let is_repeated = is_a_loop(around) && !is_worked_out_once(around, place)
                || is_a_comprehension(around);
            let end = if runs_later(around) {
                self.function_around(around)
                    .map_or(self.text.len(), |function| function.end_byte())
            } else if is_repeated {
                around.end_byte()
            } else {
                continue;
            };
            again = Some(match again {
                Some(again) => around.start_byte().min(again.start)..end.max(again.end),
                None => around.start_byte()..end,
            });
        }
        again
    }

    /// Where all that may be worked out before `place` ends. C and Go take the parts of an
    /// expression in any order, so that a call behind the place may come first.
    fn worked_out_until(&self, place: Node) -> usize {
        if !matches!(self.language, Language::C | Language::Cpp | Language::Go) {
            return place.start_byte();
        }
        let is_more_than_an_expression = |node: Node| {
            [
                "_statement",
                "declaration",
                "_spec",
                "_declarator",
                "_clause",
            ]
            .iter()
            .any(|end| node.kind().ends_with(end))
                || holds_statements(self.language, node)
                || is_a_loop(node)
                || is_a_function(node)
        };
        std::iter::once(place)
            .chain(ancestors(place))
            .take_while(|node| !is_more_than_an_expression(*node))
            .last()
            .map_or(place.start_byte(), |whole| whole.end_byte())
    }

    /// What is read between the byte `from` and `place`, and what the calls in `acting` may change.
    pub fn read_before<'tree>(
        &self,
        place: Node<'tree>,
        from: usize,
        acting: Node,
    ) -> Option<Node<'tree>> {
        let may_change = |part: Node| {
            let value = self.value_of(part).without_what_it_does();
            let mut is_changed = false;
            walk(acting, &mut |node| {
                is_changed |= self.change_by(node, &value).is_some();
                !is_changed
            });
            is_changed
        };
        let mut inner = place;
        while let Some(around) = inner.parent() {
            let read = children(around)
                .into_iter()
                .take_while(|part| part.end_byte() <= inner.start_byte())
                .filter(|part| part.start_byte() >= from)
                .filter(|part| !is_written_to(self, *part) || is_read_when_written(self, *part))
                .find(|part| may_change(*part));
            if read.is_some() || around.start_byte() < from {
                return read;
            }
            inner = around;
        }
        None
    }

    fn change_by(&self, node: Node, value: &Value) -> Option<Change> {
        for target in written_by(self, node) {
            if self.is_hit_by(value, target) {
                return Some(Change {
                    range: node.byte_range(),
                    changing: target.byte_range(),
                    how: match node.kind() {
                        "unary_expression" | "pointer_expression" | "reference_expression" => {
                            "can be changed through a reference"
                        }
                        _ => "is assigned",
                    },
                });
            }
        }
        self.may_change_by_a_call(node, value).then(|| Change {
            range: node.byte_range(),
            changing: node.byte_range(),
            how: "is called",
        })
    }

    fn is_hit_by(&self, value: &Value, target: Node) -> bool {
        let target = without_parentheses(target);
        if is_a_name(target) {
            return match self.names.at(target.start_byte()) {
                Some(id) => {
                    let has_other_names =
                        matches!(self.language, Language::C | Language::Cpp | Language::Go)
                            && (self.is_lent(id) || self.is_another_name(id));
                    value.variables.contains(&id) || value.reads_shared && has_other_names
                }
                None => value
                    .outside_names
                    .iter()
                    .any(|name| name == self.text_of(target)),
            };
        }
        if self.is_a_part_of(value, target) {
            return !value.lets_its_parts_change;
        }
        let root = self.root_of(target);
        let is_a_part_of_it = root.as_ref().is_some_and(|root| {
            value.whole.contains(root) && !self.stays_the_same_thing(value, root)
        });
        if is_a_part_of_it {
            return true;
        }
        if self.is_out_of_reach(target) {
            // Nothing but this one variable is changed.
            return root.is_some_and(|root| value.looks_into.contains(&root))
                && match member(target) {
                    Some((_, name)) => value.fields.iter().any(|field| field == self.text_of(name)),
                    None => true,
                };
        }
        let writes_a_structure = || {
            self.language.copies_structures()
                && !self.type_of_value(target).is_some_and(|written| {
                    written.is_plain(self.language) || written.is_a_reference(self.language)
                })
        };
        match member(target) {
            Some((_, name)) => {
                let name = self.text_of(name);
                value.fields.iter().any(|field| field == name)
                    || value.globals.iter().any(|global| global == name)
                    || value.reads_shared && writes_a_structure()
            }
            None => match self.language {
                Language::Java | Language::Python => value.reads_elements,
                _ => value.reads_shared || value.reads_elements,
            },
        }
    }

    fn may_change_by_a_call(&self, node: Node, value: &Value) -> bool {
        if !self.acts(node) {
            return false;
        }
        if value.acts.is_some() {
            return true;
        }
        let Some(called) = called(node) else {
            return match node.kind() {
                // Whoever is waited for may change whatever it can reach.
                "await"
                | "await_expression"
                | "co_await_expression"
                | "yield"
                | "yield_expression"
                | "unary_expression" => value.reads_shared,
                "macro_invocation" => {
                    let written = self.text_of(node);
                    value
                        .variables
                        .iter()
                        .filter_map(|id| self.names.get(*id))
                        .any(|variable| written.contains(&variable.name))
                }
                _ => false,
            };
        };
        if self.known(node) == Known::Tells {
            return false;
        }
        if value.reads_shared || !value.globals.is_empty() {
            return true;
        }
        let is_touched = |object: Node| {
            let Some(root) = self.root_of(object) else {
                return false;
            };
            let is_a_part_of_it =
                value.whole.contains(&root) && !self.stays_the_same_thing(value, &root);
            is_a_part_of_it || value.looks_into.contains(&root)
        };
        if called.receiver.is_some_and(is_touched) {
            return true;
        }
        called.arguments.into_iter().any(|argument| {
            let argument = match argument.kind() {
                "unary_expression" | "pointer_expression" | "reference_expression" => {
                    children(argument).last().copied().unwrap_or(argument)
                }
                _ => argument,
            };
            // C++ does not show where it hands over a variable itself.
            let is_a_copy = self.language != Language::Cpp
                && self
                    .type_of_value(argument)
                    .is_some_and(|written| written.is_plain(self.language));
            let is_the_thing_itself = is_a_name(argument)
                || matches!(argument.kind(), "this" | "self")
                || self.language == Language::Cpp && self.path_of(argument).is_some();
            is_the_thing_itself && !is_a_copy && is_touched(argument)
        })
    }

    /// Whether a value that is nothing but a name still names the same thing, and no copy of it,
    /// when something is done to that.
    fn stays_the_same_thing(&self, value: &Value, root: &Root) -> bool {
        value.is_a_name
            && match root {
                Root::Variable(id) if self.language.copies_structures() => self
                    .type_of(*id)
                    .is_some_and(|written| written.is_a_reference(self.language)),
                _ => !self.language.copies_structures(),
            }
    }

    /// Whether C++ may take the thing itself at this place, or a part of it, and not its value: as
    /// what a reference names, or as an argument of a function that does not say it wants a copy.
    pub fn may_be_taken_by_reference(&self, place: Node) -> bool {
        if self.language != Language::Cpp {
            return false;
        }
        let whole = paths_from(place).last().unwrap_or(place);
        let Some(around) = whole.parent() else {
            return false;
        };
        match around.kind() {
            "init_declarator" => around
                .child_by_field_name("declarator")
                .is_some_and(|declarator| declarator.kind() == "reference_declarator"),
            "for_range_loop" => field_of(whole) == Some("right"),
            "argument_list" => self.is_handed_over_by_reference(whole) != Some(false),
            _ => false,
        }
    }

    /// The same for an argument, and nothing where it is not known how the function takes it.
    pub fn is_handed_over_by_reference(&self, argument: Node) -> Option<bool> {
        let around = argument
            .parent()
            .filter(|around| around.kind() == "argument_list")?;
        let position = children(around).iter().position(|one| *one == argument)?;
        let call = around.parent()?;
        if matches!(self.known(call), Known::Answers | Known::Makes) {
            return Some(false);
        }
        self.takes_by_reference(call, position)
    }

    /// Whether the thing that stands at this place is changed there, or a part of it.
    pub fn is_changed_at(&self, place: Node) -> bool {
        is_written_into(self, place)
            || paths_from(place).any(|path| self.is_changed_by_a_method(path))
    }

    fn is_changed_by_a_method(&self, object: Node) -> bool {
        let Some(callee) = object.parent().filter(|around| is_what_is_called(*around)) else {
            return false;
        };
        let Some(method) = member(callee)
            .filter(|(receiver, _)| *receiver == object)
            .map(|(_, name)| self.text_of(name))
        else {
            return false;
        };
        match self.language {
            Language::Rust => CHANGING_METHODS.contains(&method),
            Language::Go => self
                .type_of_value(object)
                .is_some_and(|owner| self.is_called_by_pointer(&owner, method)),
            Language::Cpp => callee
                .parent()
                .is_none_or(|call| !matches!(self.known(call), Known::Answers | Known::Makes)),
            _ => false,
        }
    }

    /// How a place of a variable uses it.
    pub fn use_at(&self, id: usize, place: &Range<usize>) -> Use {
        let Some(variable) = self.names.get(id) else {
            return Use::Read;
        };
        if *place == variable.declared {
            return Use::Declared;
        }
        let Some(node) = self.node_over(place.clone()) else {
            return Use::Read;
        };
        if !is_written_to(self, node) {
            return Use::Read;
        }
        match is_read_when_written(self, node) {
            true => Use::Changed,
            false => Use::Written,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Declared,
    Read,
    Written,
    /// Read and written: `+=`, `++`, `&mut`.
    Changed,
}

/// Whether the node is the `f` of `f(x)` or the `a.f` of `a.f(x)`.
pub fn is_what_is_called(node: Node) -> bool {
    let mut node = node;
    while let Some(around) = node.parent() {
        match (around.kind(), field_of(node)) {
            ("call_expression" | "call", Some("function")) => return true,
            ("new_expression", Some("constructor")) => return true,
            ("generic_function", Some("function"))
            | ("template_function" | "scoped_identifier" | "qualified_identifier", _) => {
                node = around;
            }
            _ => return false,
        }
    }
    false
}

/// Whether only a part of what the node names is used: the `a` of `a.b`, `a[0]` and `*a`.
pub fn is_looked_into(node: Node) -> bool {
    let Some(around) = node.parent() else {
        return false;
    };
    member(around).is_some_and(|(object, _)| object == node)
        || indexed(around).is_some_and(|object| object == node)
        || (around.kind() == "method_invocation"
            && around.child_by_field_name("object") == Some(node))
}

/// The `list` of `for entry in list`, `entry in list` and `*list`: all that is in it is looked at.
fn gone_through_by<'tree>(file: &SourceFile, node: Node<'tree>) -> Option<Node<'tree>> {
    let goes_through = match node.kind() {
        "for_in_clause" | "list_splat" | "dictionary_splat" | "spread_element" => true,
        "comparison_operator" | "binary_expression" => {
            matches!(operator_of(file, node).as_str(), "in" | "not in" | "not")
        }
        _ => false,
    };
    goes_through
        .then(|| children(node).last().copied())
        .flatten()
}

/// `return` and the like are expressions in Rust.
fn jumps_away(node: Node) -> bool {
    matches!(
        node.kind(),
        "return_statement"
            | "return_expression"
            | "break_expression"
            | "continue_expression"
            | "break_statement"
            | "continue_statement"
            | "throw_statement"
            | "raise_statement"
    )
}

fn is_a_type(node: Node) -> bool {
    matches!(
        node.kind(),
        "type_identifier"
            | "type_annotation"
            | "type_arguments"
            | "type_descriptor"
            | "generic_type"
            | "scoped_type_identifier"
            | "template_argument_list"
            | "type"
    )
}

fn makes_an_object(node: Node) -> bool {
    matches!(
        node.kind(),
        "composite_literal"
            | "func_literal"
            | "array_creation_expression"
            | "array_initializer"
            | "object_creation_expression"
            | "lambda_expression"
            | "lambda"
            | "list"
            | "set"
            | "dictionary"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
            | "array"
            | "object"
            | "regex"
            | "arrow_function"
            | "function_expression"
            | "new_expression"
            | "jsx_element"
            | "jsx_self_closing_element"
            | "jsx_fragment"
            | "closure_expression"
            | "async_block"
    )
}

/// Methods of the containers of Rust that take them by `&mut`.
const CHANGING_METHODS: &[&str] = &[
    "append",
    "as_mut",
    "clear",
    "dedup",
    "drain",
    "entry",
    "extend",
    "get_mut",
    "insert",
    "iter_mut",
    "pop",
    "pop_back",
    "pop_front",
    "push",
    "push_back",
    "push_front",
    "push_str",
    "remove",
    "replace",
    "resize",
    "retain",
    "reverse",
    "sort",
    "sort_by",
    "sort_by_key",
    "swap",
    "take",
    "truncate",
];
