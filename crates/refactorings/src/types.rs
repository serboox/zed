use std::collections::HashMap;
use std::ops::Range;

use tree_sitter::Node;

use crate::syntax::{
    Language, SourceFile, ancestors, called, children, children_called, field_of, indexed,
    is_a_function, member, operator_of, walk, without_parentheses,
};

/// A type as it is written in front of a name. In C a part of it stands behind the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type {
    pub text: String,
    pub after_name: String,
}

impl Type {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            after_name: String::new(),
        }
    }

    /// An array of C is handed over as a pointer to its first element.
    pub fn handed_over(self) -> Self {
        match self.after_name.starts_with('[') {
            true => Self::plain(format!("{} *", self.text)),
            false => self,
        }
    }

    /// The type of what a function gives back, where C has no arrays.
    pub fn given_back(&self) -> Option<String> {
        self.after_name.is_empty().then(|| self.text.clone())
    }

    /// Whether a copy of the value is still the thing itself.
    pub fn is_a_reference(&self, language: Language) -> bool {
        let text = self.text.as_str();
        match language {
            Language::Go => ["*", "[]", "map[", "chan ", "<-chan ", "chan<- ", "func("]
                .iter()
                .any(|start| text.starts_with(start)),
            Language::Rust => text.starts_with('&'),
            Language::C | Language::Cpp => {
                text.ends_with(['*', '&']) || !self.after_name.is_empty()
            }
            _ => true,
        }
    }

    /// Whether its values are ones that nobody can change from elsewhere, as numbers are.
    pub fn is_plain(&self, language: Language) -> bool {
        let text = self.text.as_str();
        match language {
            Language::Go => text == "string" || text == "bool" || NUMBERS_OF_GO.contains(&text),
            Language::Java => matches!(
                text,
                "boolean"
                    | "byte"
                    | "char"
                    | "double"
                    | "float"
                    | "int"
                    | "long"
                    | "short"
                    | "Boolean"
                    | "Byte"
                    | "Character"
                    | "Double"
                    | "Float"
                    | "Integer"
                    | "Long"
                    | "Short"
                    | "String"
            ),
            Language::TypeScript => {
                matches!(text, "bigint" | "boolean" | "number" | "string")
            }
            Language::C | Language::Cpp => !self.is_a_reference(language),
            Language::Rust => true,
            Language::JavaScript | Language::Python => false,
        }
    }

    /// Whether Rust copies it, where it gives other values away.
    pub fn is_copied_in_rust(&self) -> bool {
        const COPIED: &[&str] = &[
            "bool", "char", "f32", "f64", "i128", "i16", "i32", "i64", "i8", "isize", "u128",
            "u16", "u32", "u64", "u8", "usize",
        ];
        let text = self.text.as_str();
        COPIED.contains(&text) || text.starts_with('&') && !text.starts_with("&mut")
    }

    /// Whether it is one of the structures of Go that only work through a pointer to them.
    pub fn is_changed_by_its_methods(&self) -> bool {
        matches!(
            self.text.as_str(),
            "bytes.Buffer"
                | "strings.Builder"
                | "sync.Map"
                | "sync.Mutex"
                | "sync.Once"
                | "sync.RWMutex"
                | "sync.WaitGroup"
        )
    }

    /// `int total`, `char *name`, `int values[3]`.
    pub fn before_the_name(&self, name: &str) -> String {
        let blank = match self.text.ends_with(['*', '&']) {
            true => "",
            false => " ",
        };
        format!("{}{blank}{name}{}", self.text, self.after_name)
    }
}

pub const NUMBERS_OF_GO: &[&str] = &[
    "byte", "float32", "float64", "int", "int16", "int32", "int64", "int8", "rune", "uint",
    "uint16", "uint32", "uint64", "uint8", "uintptr",
];

/// What a few functions of the Go library that are met everywhere give back.
fn given_by_the_go_library(called: &str) -> Option<&'static str> {
    Some(match called {
        "fmt.Sprintf" | "fmt.Sprint" | "fmt.Sprintln" | "strconv.Itoa" | "strconv.Quote"
        | "strings.ToLower" | "strings.ToUpper" | "strings.TrimSpace" | "strings.Trim"
        | "strings.TrimPrefix" | "strings.TrimSuffix" | "strings.Join" | "strings.Replace"
        | "strings.ReplaceAll" | "strings.Repeat" | "filepath.Join" | "filepath.Base"
        | "filepath.Dir" | "filepath.Ext" | "path.Join" | "os.Getenv" => "string",
        "fmt.Errorf" | "errors.New" | "errors.Join" | "errors.Unwrap" | "ctx.Err" => "error",
        "strings.Contains" | "strings.HasPrefix" | "strings.HasSuffix" | "strings.EqualFold"
        | "errors.Is" | "errors.As" => "bool",
        "strings.Index" | "strings.Count" | "strings.LastIndex" => "int",
        "strings.Split" | "strings.Fields" | "strings.SplitN" => "[]string",
        "time.Now" => "time.Time",
        "time.Since" | "time.Until" => "time.Duration",
        "context.Background" | "context.TODO" => "context.Context",
        _ => return None,
    })
}

impl SourceFile {
    /// The type of a variable, as far as the text of this file says it.
    pub fn type_of(&self, id: usize) -> Option<Type> {
        if let Some(known) = self.known_types.borrow().get(&id) {
            return known.clone();
        }
        self.known_types.borrow_mut().insert(id, None);
        let written = self.declared_type(id);
        self.known_types.borrow_mut().insert(id, written.clone());
        written
    }

    fn declared_type(&self, id: usize) -> Option<Type> {
        let name = self.node_over(self.names.get(id)?.declared.clone())?;
        match self.language {
            Language::Go => self.declared_in_go(name).map(Type::plain),
            Language::Java => self.declared_in_java(name).map(Type::plain),
            Language::Rust => self.declared_in_rust(name).map(Type::plain),
            Language::TypeScript => self.declared_in_typescript(name).map(Type::plain),
            Language::C | Language::Cpp => self.declared_in_c(name),
            Language::JavaScript | Language::Python => None,
        }
    }

    pub fn type_of_value(&self, value: Node) -> Option<Type> {
        let value = without_parentheses(value);
        match self.language {
            Language::Go => self.go_value(value).map(Type::plain),
            Language::Java => self.java_value(value).map(Type::plain),
            Language::Rust => self.rust_value(value).map(Type::plain),
            Language::TypeScript => self.typescript_value(value).map(Type::plain),
            Language::C | Language::Cpp => self.c_value(value),
            Language::JavaScript | Language::Python => None,
        }
    }

    /// The type that the place of an expression asks for.
    pub fn type_asked_for(&self, value: Node) -> Option<Type> {
        let around = value.parent()?;
        let truth = match self.language {
            Language::Go | Language::Rust | Language::Cpp => Some("bool"),
            Language::Java | Language::TypeScript => Some("boolean"),
            Language::C => Some("int"),
            _ => None,
        };
        let is_a_condition = field_of(value) == Some("condition")
            || matches!(operator_of(self, around).as_str(), "&&" | "||" | "!")
            || (around.kind() == "parenthesized_expression"
                && field_of(around) == Some("condition"));
        if is_a_condition {
            return truth.map(Type::plain);
        }
        match around.kind() {
            "return_statement" => {
                let function = self.function_around(value)?;
                self.type_given_by(function)
            }
            "expression_list" if around.parent()?.kind() == "return_statement" => {
                let position = children(around).iter().position(|one| *one == value)?;
                let results = self.results_of(self.function_around(value)?)?;
                results.get(position).cloned().map(Type::plain)
            }
            "assignment_expression" if field_of(value) == Some("right") => {
                self.type_of_value(around.child_by_field_name("left")?)
            }
            "argument_list" if self.language == Language::Go => {
                let position = children(around).iter().position(|one| *one == value)?;
                let function = self.function_called_by(around.parent()?)?;
                self.type_of_a_parameter(function, position)
            }
            "binary_expression" if self.language == Language::Go => {
                let other = children(around).into_iter().find(|side| *side != value)?;
                match operator_of(self, around).as_str() {
                    "<<" | ">>" => None,
                    _ if !self.is_an_untyped_constant(other) => self.type_of_value(other),
                    "==" | "!=" | "<" | "<=" | ">" | ">=" => None,
                    _ => self.type_asked_for(around),
                }
            }
            "parenthesized_expression" => self.type_asked_for(around),
            "variable_declarator" | "init_declarator" | "let_declaration" => {
                let name = around
                    .child_by_field_name("name")
                    .or_else(|| around.child_by_field_name("pattern"))
                    .or_else(|| around.child_by_field_name("declarator"))?;
                let id = self.names.at(name.start_byte())?;
                self.type_of(id)
            }
            _ => None,
        }
    }

    /// Whether an expression of Go is a constant like `1 << 3` that takes the type its place asks
    /// for. `x := 1` asks for none, and it gets the usual one.
    pub fn takes_the_type_asked_for(&self, value: Node) -> bool {
        let value = without_parentheses(value);
        let holder = value.parent().and_then(|around| match around.kind() {
            "expression_list" => around.parent(),
            _ => Some(around),
        });
        let gets_the_usual_one = holder.is_some_and(|holder| {
            holder.kind() == "short_var_declaration"
                || holder.kind() == "var_spec" && holder.child_by_field_name("type").is_none()
        });
        self.language == Language::Go && !gets_the_usual_one && self.is_an_untyped_constant(value)
    }

    fn is_an_untyped_constant(&self, value: Node) -> bool {
        let value = without_parentheses(value);
        match value.kind() {
            "binary_expression" | "unary_expression" => children(value)
                .into_iter()
                .all(|part| self.is_an_untyped_constant(part)),
            "identifier" => {
                self.names.at(value.start_byte()).is_none()
                    && self.constants().get(self.text_of(value)) == Some(&false)
            }
            "int_literal"
            | "float_literal"
            | "imaginary_literal"
            | "rune_literal"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "true"
            | "false" => true,
            _ => false,
        }
    }

    /// The type that a function of this file wants for the argument at this position.
    fn type_of_a_parameter(&self, function: Node, position: usize) -> Option<Type> {
        let mut types = Vec::new();
        for parameter in children(function.child_by_field_name("parameters")?) {
            let written = self.text_of(parameter.child_by_field_name("type")?);
            let names = children_called(parameter, "name").len().max(1);
            types.extend(std::iter::repeat_n(written, names));
        }
        types.get(position).map(|written| Type::plain(*written))
    }

    /// Whether the function of C++ that is called takes the argument at this position by a reference
    /// that it can write to, where this file or another one that was read declares it.
    pub fn takes_by_reference(&self, call: Node, position: usize) -> Option<bool> {
        let called = called(call)?;
        if called.receiver.is_some() || called.scope.is_some() {
            return None;
        }
        let name = self.text_of(called.name);
        self.asked_everywhere(name, |file| {
            let function = file.function_named(name, None)?;
            let mut declarator = function.child_by_field_name("declarator")?;
            while declarator.kind() != "function_declarator" {
                declarator = declarator.child_by_field_name("declarator")?;
            }
            let parameters = children(declarator.child_by_field_name("parameters")?);
            let written = file.text_of(*parameters.get(position)?);
            Some(written.contains('&') && !written.trim_start().starts_with("const "))
        })
    }

    /// The type a function says it gives back, nothing where it gives back nothing.
    pub fn type_given_by(&self, function: Node) -> Option<Type> {
        match self.language {
            Language::Go => match self.results_of(function)?.as_slice() {
                [one] => Some(Type::plain(one.clone())),
                _ => None,
            },
            Language::Java => {
                let written = function.child_by_field_name("type")?;
                (written.kind() != "void_type").then(|| Type::plain(self.text_of(written)))
            }
            Language::Rust => function
                .child_by_field_name("return_type")
                .map(|written| Type::plain(self.text_of(written))),
            Language::TypeScript => function
                .child_by_field_name("return_type")
                .map(|written| Type::plain(self.annotated(written))),
            Language::C | Language::Cpp => {
                let declarator = function.child_by_field_name("declarator")?;
                let written = self.specifiers(function)?;
                let text = self.text_of(declarator);
                let stars = text
                    .chars()
                    .take_while(|sign| matches!(sign, '*' | '&' | ' '))
                    .filter(|sign| *sign != ' ')
                    .collect::<String>();
                let text = match stars.is_empty() {
                    true => written,
                    false => format!("{written} {stars}"),
                };
                (text != "void").then(|| Type::plain(text))
            }
            Language::JavaScript | Language::Python => None,
        }
    }

    /// What a Go function gives back, one type for every value.
    pub fn results_of(&self, function: Node) -> Option<Vec<String>> {
        let Some(result) = function.child_by_field_name("result") else {
            return Some(Vec::new());
        };
        if result.kind() != "parameter_list" {
            return Some(vec![self.text_of(result).to_string()]);
        }
        let mut results = Vec::new();
        for parameter in children(result) {
            let written = self.text_of(parameter.child_by_field_name("type")?);
            let names = children_called(parameter, "name").len().max(1);
            results.extend(std::iter::repeat_n(written.to_string(), names));
        }
        Some(results)
    }

    /// Asks this file and then the others. What none of them knows is remembered by its name, to be
    /// looked for in the rest of the project.
    fn asked_everywhere<Answer>(
        &self,
        name: &str,
        ask: impl Fn(&Self) -> Option<Answer>,
    ) -> Option<Answer> {
        let answer = ask(self).or_else(|| self.others.iter().find_map(|other| ask(other)));
        if answer.is_none() {
            self.missed.borrow_mut().insert(name.to_string());
        }
        answer
    }

    fn given_by_a_function(&self, name: &str, owner: Option<&str>) -> Option<Type> {
        self.asked_everywhere(name, |file| {
            file.type_given_by(file.function_named(name, owner)?)
        })
    }

    fn results_of_a_function(&self, name: &str, owner: Option<&str>) -> Option<Vec<String>> {
        self.asked_everywhere(name, |file| {
            file.results_of(file.function_named(name, owner)?)
        })
    }

    fn type_of_a_field(&self, owner: &str, name: &str) -> Option<Type> {
        self.remembered(owner, name, || {
            self.asked_everywhere(owner, |file| file.field_of_type(owner, name))
        })
    }

    /// Reads the file only once for each member of a type. The keywords of Go, which name no type,
    /// stand for what is outside of any.
    fn remembered(
        &self,
        owner: &str,
        name: &str,
        work_out: impl FnOnce() -> Option<Type>,
    ) -> Option<Type> {
        let asked = (owner.to_string(), name.to_string());
        if let Some(known) = self.known_members.borrow().get(&asked) {
            return known.clone();
        }
        let written = work_out();
        self.known_members
            .borrow_mut()
            .insert(asked, written.clone());
        written
    }

    /// The names that a `const` of this file gives to values, and whether it says their type.
    pub fn constants(&self) -> &HashMap<String, bool> {
        self.constants.get_or_init(|| {
            let mut constants = HashMap::new();
            walk(self.root(), &mut |node| {
                if node.kind() == "const_spec" {
                    let says_a_type = node.child_by_field_name("type").is_some();
                    constants.extend(
                        children_called(node, "name")
                            .into_iter()
                            .map(|name| (self.text_of(name).to_string(), says_a_type)),
                    );
                }
                true
            });
            constants
        })
    }

    pub fn declares_a_function(&self, name: &str) -> bool {
        self.functions().contains_key(name)
    }

    /// Where the functions of this file are, by their names.
    fn functions(&self) -> &HashMap<String, Vec<Range<usize>>> {
        self.functions.get_or_init(|| {
            let mut functions: HashMap<String, Vec<Range<usize>>> = HashMap::new();
            walk(self.root(), &mut |node| {
                if is_a_function(node)
                    && let Some(name) = self.name_of_a_function(node)
                {
                    functions
                        .entry(self.text_of(name).to_string())
                        .or_default()
                        .push(node.byte_range());
                }
                true
            });
            functions
        })
    }

    fn name_of_a_function<'tree>(&self, function: Node<'tree>) -> Option<Node<'tree>> {
        if !self.language.is_c_or_cpp() {
            return function.child_by_field_name("name");
        }
        let mut declarator = function.child_by_field_name("declarator")?;
        while declarator.kind() != "identifier" {
            declarator = declarator
                .child_by_field_name("declarator")
                .or_else(|| children(declarator).first().copied())?;
        }
        Some(declarator)
    }

    /// The function of this file that is called, where the text says which one that is.
    pub fn function_called_by(&self, node: Node) -> Option<Node<'_>> {
        let called = called(node)?;
        let owner = match (called.receiver, called.scope) {
            (Some(receiver), None) => Some(self.type_of_value(receiver)?.text),
            (None, None) if self.language == Language::Java => self.owner_of(node),
            (None, None) => None,
            _ => return None,
        };
        self.function_named(
            self.text_of(called.name),
            owner.as_deref().map(name_of_type),
        )
    }

    /// The function or method of this file with this name, on this type.
    fn function_named(&self, name: &str, owner: Option<&str>) -> Option<Node<'_>> {
        let mut found = self
            .functions()
            .get(name)?
            .iter()
            .filter_map(|function| self.node_over(function.clone()))
            .filter(|function| self.owner_of(*function).as_deref() == owner);
        let only = found.next()?;
        found.next().is_none().then_some(only)
    }

    /// Whether a method of Go is declared for a pointer, as `func (c *Counter) Add()` is, and so
    /// may change the structure it is called on.
    pub fn is_called_by_pointer(&self, owner: &Type, method: &str) -> bool {
        if owner.is_a_reference(Language::Go) {
            return false;
        }
        self.asked_everywhere(method, |file| {
            let declared = file.function_named(method, Some(name_of_type(&owner.text)))?;
            let receiver = declared.child_by_field_name("receiver")?;
            Some(file.text_of(receiver).contains('*'))
        })
        .unwrap_or(false)
    }

    /// The name of the type a method belongs to.
    fn owner_of(&self, function: Node) -> Option<String> {
        match self.language {
            Language::Go => {
                let receiver = function.child_by_field_name("receiver")?;
                let written = children(receiver).first()?.child_by_field_name("type")?;
                Some(name_of_type(self.text_of(written)).to_string())
            }
            Language::Rust => {
                let block = ancestors(function).find(|around| around.kind() == "impl_item")?;
                let written = block.child_by_field_name("type")?;
                Some(name_of_type(self.text_of(written)).to_string())
            }
            _ => {
                let class = self.class_around(function)?;
                Some(self.text_of(class.child_by_field_name("name")?).to_string())
            }
        }
    }

    pub fn class_around<'tree>(&self, node: Node<'tree>) -> Option<Node<'tree>> {
        ancestors(node).find(|around| {
            matches!(
                around.kind(),
                "class_declaration"
                    | "class_definition"
                    | "class_specifier"
                    | "struct_specifier"
                    | "class"
                    | "enum_declaration"
                    | "record_declaration"
                    | "interface_declaration"
                    | "abstract_class_declaration"
            )
        })
    }

    /// The type of the field `name` of the type called `owner`, where this file declares it.
    fn field_of_type(&self, owner: &str, name: &str) -> Option<Type> {
        let mut found = None;
        walk(self.root(), &mut |node| {
            if found.is_some() {
                return false;
            }
            let is_a_field = matches!(
                node.kind(),
                "field_declaration" | "public_field_definition" | "required_parameter"
            );
            if !is_a_field {
                return true;
            }
            if self.type_declared_around(node).as_deref() != Some(owner) {
                return false;
            }
            found = self.type_of_field(node, name);
            false
        });
        found
    }

    fn type_declared_around(&self, field: Node) -> Option<String> {
        let declared = ancestors(field).find(|around| {
            matches!(
                around.kind(),
                "type_spec"
                    | "struct_item"
                    | "class_declaration"
                    | "class_specifier"
                    | "struct_specifier"
                    | "class"
                    | "abstract_class_declaration"
            )
        })?;
        match declared.child_by_field_name("name") {
            Some(name) => Some(self.text_of(name).to_string()),
            // `typedef struct { … } Item;`
            None => declared
                .parent()
                .filter(|around| around.kind() == "type_definition")
                .and_then(|around| around.child_by_field_name("declarator"))
                .map(|name| self.text_of(name).to_string()),
        }
    }

    fn type_of_field(&self, field: Node, name: &str) -> Option<Type> {
        match self.language {
            Language::Go | Language::Rust => {
                let is_named_so = children_called(field, "name")
                    .into_iter()
                    .any(|written| self.text_of(written) == name);
                is_named_so
                    .then(|| field.child_by_field_name("type"))
                    .flatten()
                    .map(|written| Type::plain(self.text_of(written)))
            }
            Language::Java => {
                let declarator = children_called(field, "declarator")
                    .into_iter()
                    .find(|one| {
                        one.child_by_field_name("name")
                            .is_some_and(|written| self.text_of(written) == name)
                    })?;
                Some(Type::plain(self.java_type(field, declarator)?))
            }
            Language::TypeScript => {
                let written = field
                    .child_by_field_name("name")
                    .or_else(|| field.child_by_field_name("pattern"))?;
                let is_a_member = field.kind() != "required_parameter"
                    || children(field)
                        .iter()
                        .any(|part| part.kind() == "accessibility_modifier");
                (is_a_member && self.text_of(written) == name)
                    .then(|| field.child_by_field_name("type"))
                    .flatten()
                    .map(|written| Type::plain(self.annotated(written)))
            }
            Language::C | Language::Cpp => {
                for declarator in children_called(field, "declarator") {
                    let mut written = declarator;
                    while let Some(inner) = written
                        .child_by_field_name("declarator")
                        .or_else(|| children(written).first().copied())
                    {
                        written = inner;
                    }
                    if self.text_of(written) == name {
                        return self.c_type(field, declarator, written);
                    }
                }
                None
            }
            Language::JavaScript | Language::Python => None,
        }
    }

    fn declared_in_go(&self, name: Node) -> Option<String> {
        let around = name.parent()?;
        let written = |node: Node| {
            node.child_by_field_name("type")
                .map(|written| self.text_of(written).to_string())
        };
        let by_its_name = || {
            Some(
                match self.text_of(name) {
                    "err" => "error",
                    "ok" => "bool",
                    "ctx" => "context.Context",
                    _ => return None,
                }
                .to_string(),
            )
        };
        match around.kind() {
            "parameter_declaration" => written(around),
            "variadic_parameter_declaration" => Some(format!("[]{}", written(around)?)),
            "var_spec" | "const_spec" => written(around).or_else(|| {
                let names = children_called(around, "name");
                let values = children(around.child_by_field_name("value")?);
                self.go_value_at(
                    names.iter().position(|one| *one == name)?,
                    names.len(),
                    &values,
                )
            }),
            "expression_list" => {
                let holder = around.parent()?;
                let names = children(around);
                let position = names.iter().position(|one| *one == name)?;
                let right = holder.child_by_field_name("right")?;
                match holder.kind() {
                    "short_var_declaration" | "assignment_statement" => {
                        self.go_value_at(position, names.len(), &children(right))
                    }
                    "range_clause" => {
                        let ranged = self.underlying_go(&self.go_value(right)?);
                        self.ranged_over_in_go(&ranged, position)
                    }
                    "receive_statement" => match position {
                        0 => self.go_value(right),
                        _ => Some("bool".to_string()),
                    },
                    _ => None,
                }
                .or_else(by_its_name)
            }
            _ => by_its_name(),
        }
    }

    fn go_value_at(&self, position: usize, names: usize, values: &[Node]) -> Option<String> {
        if values.len() == names {
            return self.go_value(without_parentheses(*values.get(position)?));
        }
        let [value] = values else {
            return None;
        };
        let value = without_parentheses(*value);
        match value.kind() {
            "call_expression" => self.go_results_of_a_call(value)?.get(position).cloned(),
            _ if position == 1 => Some("bool".to_string()),
            _ => self.go_value(value),
        }
    }

    fn go_results_of_a_call(&self, call: Node) -> Option<Vec<String>> {
        let called = called(call)?;
        let name = self.text_of(called.name);
        match called.receiver {
            None => self.results_of_a_function(name, None),
            Some(receiver) => {
                let is_a_package = self.names.at(receiver.start_byte()).is_none()
                    && receiver.kind() == "identifier";
                if is_a_package {
                    let whole = format!("{}.{name}", self.text_of(receiver));
                    if let Some(given) = given_by_the_go_library(&whole) {
                        return Some(vec![given.to_string()]);
                    }
                }
                let owner = self.go_value(receiver)?;
                self.results_of_a_function(name, Some(name_of_type(&owner)))
            }
        }
    }

    /// `type Items []Item` ranges as `[]Item` does.
    fn underlying_go(&self, written: &str) -> String {
        let is_a_name = written
            .chars()
            .all(|letter| letter.is_alphanumeric() || letter == '_');
        let is_of_the_language = NUMBERS_OF_GO.contains(&written) || written == "string";
        if !is_a_name || is_of_the_language {
            return written.to_string();
        }
        self.remembered("type", written, || {
            self.asked_everywhere(written, |file| file.go_type_meant_by(written))
                .map(Type::plain)
        })
        .map_or_else(|| written.to_string(), |meant| meant.text)
    }

    fn go_type_meant_by(&self, written: &str) -> Option<String> {
        let mut found = None;
        walk(self.root(), &mut |node| {
            if node.kind() == "type_spec"
                && let (Some(name), Some(meant)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("type"),
                )
                && self.text_of(name) == written
            {
                found = Some(self.text_of(meant).to_string());
            }
            found.is_none()
        });
        found
    }

    fn ranged_over_in_go(&self, ranged: &str, position: usize) -> Option<String> {
        let ranged = ranged.strip_prefix('*').unwrap_or(ranged);
        let (key, element) = if let Some((key, element)) = go_map(ranged) {
            (key, element)
        } else if let Some(element) = go_element(ranged) {
            ("int", element)
        } else if ranged == "string" {
            ("int", "rune")
        } else if let Some(element) = ranged
            .strip_prefix("<-chan ")
            .or_else(|| ranged.strip_prefix("chan "))
        {
            (element, element)
        } else if NUMBERS_OF_GO.contains(&ranged) {
            (ranged, ranged)
        } else {
            return None;
        };
        Some(if position == 0 { key } else { element }.to_string())
    }

    fn go_value(&self, value: Node) -> Option<String> {
        let value = without_parentheses(value);
        let field = |name: &str| value.child_by_field_name(name);
        let text = |node: Node| self.text_of(node).to_string();
        match value.kind() {
            "int_literal" => Some("int".into()),
            "float_literal" => Some("float64".into()),
            "rune_literal" => Some("rune".into()),
            "interpreted_string_literal" | "raw_string_literal" => Some("string".into()),
            "true" | "false" => Some("bool".into()),
            "identifier" => match self.names.at(value.start_byte()) {
                Some(id) => self.type_of(id).map(|written| written.text),
                None => {
                    let name = self.text_of(value);
                    self.remembered("var", name, || {
                        self.asked_everywhere(name, |file| file.go_global(name))
                            .map(Type::plain)
                    })
                    .map(|written| written.text)
                }
            },
            "composite_literal" => field("type").map(text),
            "type_conversion_expression" | "type_assertion_expression" => field("type").map(text),
            "func_literal" => {
                let body = field("body")?;
                let head = self.text_in(value.start_byte()..body.start_byte()).trim();
                Some(head.to_string())
            }
            "selector_expression" => {
                let (object, name) = member(value)?;
                let owner = self.go_value(object)?;
                self.type_of_a_field(name_of_type(&owner), self.text_of(name))
                    .map(|written| written.text)
            }
            "index_expression" => {
                let owner = self.underlying_go(&self.go_value(indexed(value)?)?);
                if let Some((_, element)) = go_map(&owner) {
                    return Some(element.to_string());
                }
                match owner.as_str() {
                    "string" => Some("byte".into()),
                    owner => go_element(owner.trim_start_matches('*')).map(str::to_string),
                }
            }
            "slice_expression" => {
                let owner = self.go_value(indexed(value)?)?;
                match go_element(&owner) {
                    Some(element) => Some(format!("[]{element}")),
                    None => Some(owner),
                }
            }
            "unary_expression" => {
                let operand = field("operand")?;
                match operator_of(self, value).as_str() {
                    "!" => Some("bool".into()),
                    "&" => Some(format!("*{}", self.go_value(operand)?)),
                    "*" => self
                        .go_value(operand)?
                        .strip_prefix('*')
                        .map(str::to_string),
                    "<-" => {
                        let channel = self.go_value(operand)?;
                        channel
                            .strip_prefix("<-chan ")
                            .or_else(|| channel.strip_prefix("chan "))
                            .map(str::to_string)
                    }
                    _ => self.go_value(operand),
                }
            }
            "binary_expression" => match operator_of(self, value).as_str() {
                "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" => Some("bool".into()),
                "<<" | ">>" => self.go_value(field("left")?),
                _ => {
                    let (left, right) = (field("left")?, field("right")?);
                    let of_left = self.go_value(left);
                    // A bare number takes the type of what stands beside it.
                    if is_an_untyped_number(left) {
                        return self.go_value(right);
                    }
                    if is_an_untyped_number(right) {
                        return of_left;
                    }
                    of_left.filter(|of_left| Some(of_left) == self.go_value(right).as_ref())
                }
            },
            "call_expression" => {
                let called = called(value);
                let name = called.as_ref().map(|called| self.text_of(called.name));
                let is_plain = called
                    .as_ref()
                    .is_some_and(|called| called.receiver.is_none());
                if is_plain && let Some(name) = name {
                    match name {
                        "len" | "cap" | "copy" => return Some("int".into()),
                        "string" | "bool" | "error" => return Some(name.to_string()),
                        "append" | "max" | "min" => {
                            let first = called.and_then(|called| called.arguments.first().copied());
                            return self.go_value(first?);
                        }
                        "make" | "new" => {
                            let made = children(field("arguments")?).first().copied()?;
                            let made = self.text_of(made);
                            return Some(match name {
                                "new" => format!("*{made}"),
                                _ => made.to_string(),
                            });
                        }
                        name if NUMBERS_OF_GO.contains(&name) => return Some(name.to_string()),
                        _ => {}
                    }
                }
                match self.go_results_of_a_call(value)?.as_slice() {
                    [one] => Some(one.clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn go_global(&self, name: &str) -> Option<String> {
        for declaration in children(self.root()) {
            let mut specs = Vec::new();
            walk(declaration, &mut |node| {
                if matches!(node.kind(), "var_spec" | "const_spec") {
                    specs.push(node);
                }
                matches!(
                    node.kind(),
                    "var_declaration" | "const_declaration" | "var_spec_list"
                )
            });
            for spec in specs {
                let names = children_called(spec, "name");
                let Some(position) = names.iter().position(|one| self.text_of(*one) == name) else {
                    continue;
                };
                if let Some(written) = spec.child_by_field_name("type") {
                    return Some(self.text_of(written).to_string());
                }
                let values = children(spec.child_by_field_name("value")?);
                return self.go_value_at(position, names.len(), &values);
            }
        }
        None
    }

    /// The type written in a declaration, with the brackets that stand behind the name.
    fn java_type(&self, declaration: Node, declarator: Node) -> Option<String> {
        let written = declaration.child_by_field_name("type")?;
        let brackets = declarator
            .child_by_field_name("dimensions")
            .map(|brackets| self.text_of(brackets))
            .unwrap_or_default();
        Some(format!("{}{brackets}", self.text_of(written)))
    }

    fn declared_in_java(&self, name: Node) -> Option<String> {
        let around = name.parent()?;
        match around.kind() {
            "variable_declarator" => {
                let declaration = around.parent()?;
                if declaration.kind() == "spread_parameter" {
                    let written = children(declaration)
                        .into_iter()
                        .find(|part| !matches!(part.kind(), "modifiers" | "variable_declarator"))?;
                    return Some(format!("{}[]", self.text_of(written)));
                }
                let written = self.java_type(declaration, around)?;
                match written.as_str() {
                    "var" => self.java_value(around.child_by_field_name("value")?),
                    _ => Some(written),
                }
            }
            "formal_parameter" | "resource" => match self.java_type(around, around)?.as_str() {
                "var" => self.java_value(around.child_by_field_name("value")?),
                written => Some(written.to_string()),
            },
            "enhanced_for_statement" => match self.java_type(around, around)?.as_str() {
                "var" => {
                    let ranged = self.java_value(around.child_by_field_name("value")?)?;
                    ranged
                        .strip_suffix("[]")
                        .or_else(|| only_argument_of(&ranged))
                        .map(str::to_string)
                }
                written => Some(written.to_string()),
            },
            "catch_formal_parameter" => {
                let caught = children(around)
                    .into_iter()
                    .find(|part| part.kind() == "catch_type")?;
                match children(caught)[..] {
                    [one] => Some(self.text_of(one).to_string()),
                    _ => Some("Exception".to_string()),
                }
            }
            "instanceof_expression" => around
                .child_by_field_name("right")
                .map(|written| self.text_of(written).to_string()),
            _ => None,
        }
    }

    fn java_value(&self, value: Node) -> Option<String> {
        const NUMBERS: &[&str] = &["byte", "short", "char", "int", "long", "float", "double"];
        let value = without_parentheses(value);
        let field = |name: &str| value.child_by_field_name(name);
        let text = |node: Node| self.text_of(node).to_string();
        match value.kind() {
            "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal" => Some(
                match self.text_of(value).ends_with(['l', 'L']) {
                    true => "long",
                    false => "int",
                }
                .into(),
            ),
            "decimal_floating_point_literal" | "hex_floating_point_literal" => Some(
                match self.text_of(value).ends_with(['f', 'F']) {
                    true => "float",
                    false => "double",
                }
                .into(),
            ),
            "string_literal" => Some("String".into()),
            "character_literal" => Some("char".into()),
            "true" | "false" | "instanceof_expression" => Some("boolean".into()),
            "this" => self.owner_of(value),
            "object_creation_expression" => {
                field("type").map(text).filter(|made| !made.contains("<>"))
            }
            "array_creation_expression" => {
                let made = text(field("type")?);
                let brackets = children(value)
                    .into_iter()
                    .filter(|part| matches!(part.kind(), "dimensions" | "dimensions_expr"))
                    .map(|part| self.text_of(part).matches('[').count())
                    .sum::<usize>();
                Some(made + &"[]".repeat(brackets))
            }
            "cast_expression" => field("type").map(text),
            "identifier" => match self.names.at(value.start_byte()) {
                Some(id) => self.type_of(id).map(|written| written.text),
                None => {
                    let owner = self.owner_of(value)?;
                    self.type_of_a_field(&owner, self.text_of(value))
                        .map(|written| written.text)
                }
            },
            "field_access" => {
                let (object, name) = member(value)?;
                let owner = self.java_value(object)?;
                if self.text_of(name) == "length" && owner.ends_with("[]") {
                    return Some("int".into());
                }
                self.type_of_a_field(name_of_type(&owner), self.text_of(name))
                    .map(|written| written.text)
            }
            "array_access" => {
                let owner = self.java_value(indexed(value)?)?;
                owner.strip_suffix("[]").map(str::to_string)
            }
            "method_invocation" => {
                let called = called(value)?;
                let name = self.text_of(called.name);
                let owner = match called.receiver {
                    Some(receiver) => self.java_value(receiver),
                    None => self.owner_of(value),
                };
                if let Some(owner) = &owner
                    && let Some(written) = self.given_by_a_function(name, Some(name_of_type(owner)))
                {
                    return Some(written.text);
                }
                let given = match (name, called.arguments.len()) {
                    ("size" | "length" | "indexOf" | "hashCode" | "compareTo" | "intValue", _) => {
                        "int"
                    }
                    (
                        "isEmpty" | "equals" | "contains" | "startsWith" | "endsWith"
                        | "containsKey" | "equalsIgnoreCase" | "isBlank" | "hasNext",
                        _,
                    ) => "boolean",
                    ("toString" | "name", 0) => "String",
                    (
                        "trim" | "substring" | "toLowerCase" | "toUpperCase" | "strip" | "replace"
                        | "replaceAll" | "concat" | "repeat",
                        _,
                    ) if owner.as_deref() == Some("String") => "String",
                    ("format" | "valueOf" | "join", _)
                        if called
                            .receiver
                            .is_some_and(|receiver| self.text_of(receiver) == "String") =>
                    {
                        "String"
                    }
                    _ => return None,
                };
                Some(given.to_string())
            }
            "unary_expression" => match operator_of(self, value).as_str() {
                "!" => Some("boolean".into()),
                _ => self.java_value(field("operand")?),
            },
            "ternary_expression" => {
                let given = self.java_value(field("consequence")?)?;
                (self.java_value(field("alternative")?)? == given).then_some(given)
            }
            "assignment_expression" => self.java_value(field("left")?),
            "binary_expression" => match operator_of(self, value).as_str() {
                "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" => Some("boolean".into()),
                operator => {
                    let left = self.java_value(field("left")?);
                    let right = self.java_value(field("right")?);
                    let is_text = |side: &Option<String>| side.as_deref() == Some("String");
                    if operator == "+" && (is_text(&left) || is_text(&right)) {
                        return Some("String".into());
                    }
                    let rank = |side: Option<String>| {
                        NUMBERS
                            .iter()
                            .position(|number| Some(*number) == side.as_deref())
                    };
                    let widest = rank(left)?.max(rank(right)?);
                    let of_int = NUMBERS.iter().position(|number| *number == "int")?;
                    NUMBERS.get(widest.max(of_int)).map(ToString::to_string)
                }
            },
            _ => None,
        }
    }

    fn declared_in_rust(&self, name: Node) -> Option<String> {
        let around = name.parent()?;
        let written = around
            .child_by_field_name("type")
            .map(|written| self.text_of(written).to_string());
        match around.kind() {
            "parameter" => written,
            "let_declaration" => {
                written.or_else(|| self.rust_value(around.child_by_field_name("value")?))
            }
            "mut_pattern" => self.declared_in_rust(around),
            "for_expression" => {
                let ranged = without_parentheses(around.child_by_field_name("value")?);
                match ranged.kind() {
                    "range_expression" => children(ranged)
                        .into_iter()
                        .find_map(|bound| self.rust_value(bound)),
                    "reference_expression" => {
                        let ranged = self.rust_value(ranged.child_by_field_name("value")?)?;
                        rust_element(&ranged).map(|element| format!("&{element}"))
                    }
                    "call_expression" => {
                        let called = called(ranged)?;
                        let ranged = self.rust_value(called.receiver?)?;
                        (self.text_of(called.name) == "iter")
                            .then(|| rust_element(&ranged))
                            .flatten()
                            .map(|element| format!("&{element}"))
                    }
                    _ => {
                        let ranged = self.rust_value(ranged)?;
                        let element = rust_element(&ranged)?;
                        Some(match ranged.starts_with('&') {
                            true => format!("&{element}"),
                            false => element.to_string(),
                        })
                    }
                }
            }
            _ => None,
        }
    }

    fn rust_value(&self, value: Node) -> Option<String> {
        const NUMBERS: &[&str] = &[
            "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
            "f32", "f64",
        ];
        let value = without_parentheses(value);
        let field = |name: &str| value.child_by_field_name(name);
        let text = |node: Node| self.text_of(node).to_string();
        match value.kind() {
            "integer_literal" | "float_literal" => NUMBERS
                .iter()
                .find(|number| self.text_of(value).ends_with(**number))
                .map(ToString::to_string),
            "boolean_literal" => Some("bool".into()),
            "char_literal" => Some("char".into()),
            "string_literal" | "raw_string_literal" => Some("&str".into()),
            "identifier" => self
                .names
                .at(value.start_byte())
                .and_then(|id| self.type_of(id))
                .map(|written| written.text),
            "self" => {
                let owner = self.owner_of(value)?;
                Some(format!("&{owner}"))
            }
            "struct_expression" => field("name").map(text),
            "type_cast_expression" => field("type").map(text),
            "reference_expression" => {
                let held = self.rust_value(field("value")?)?;
                let is_mutable = children(value)
                    .iter()
                    .any(|part| part.kind() == "mutable_specifier");
                Some(format!("&{}{held}", if is_mutable { "mut " } else { "" }))
            }
            "field_expression" => {
                let (object, name) = member(value)?;
                let owner = self.rust_value(object)?;
                self.type_of_a_field(name_of_type(&owner), self.text_of(name))
                    .map(|written| written.text)
            }
            "index_expression" => rust_element(&self.rust_value(indexed(value)?)?).map(Into::into),
            "unary_expression" => {
                let operand = children(value).last().copied()?;
                let of_operand = self.rust_value(operand)?;
                match operator_of(self, value).as_str() {
                    "*" => of_operand
                        .strip_prefix("&mut ")
                        .or_else(|| of_operand.strip_prefix('&'))
                        .map(str::to_string),
                    _ => Some(of_operand),
                }
            }
            "binary_expression" => match operator_of(self, value).as_str() {
                "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" => Some("bool".into()),
                _ => {
                    let bare = |side: Option<String>| {
                        side.map(|side| side.trim_start_matches('&').to_string())
                            .filter(|side| NUMBERS.contains(&side.as_str()))
                    };
                    bare(self.rust_value(field("left")?))
                        .or_else(|| bare(self.rust_value(field("right")?)))
                }
            },
            "call_expression" => {
                let called = called(value)?;
                let name = self.text_of(called.name);
                if let Some(scope) = called.scope {
                    let owner = name_of_type(self.text_of(scope));
                    let owner = match owner {
                        "Self" => self.owner_of(value)?,
                        owner => owner.to_string(),
                    };
                    if let Some(given) = self.given_by_a_function(name, Some(&owner)) {
                        return Some(match given.text.as_str() {
                            "Self" => owner,
                            _ => given.text,
                        });
                    }
                    let is_text = owner == "String"
                        && matches!(name, "new" | "from" | "with_capacity" | "default");
                    return is_text.then_some(owner);
                }
                let Some(receiver) = called.receiver else {
                    if name == "format" {
                        return Some("String".into());
                    }
                    return self
                        .given_by_a_function(name, None)
                        .map(|written| written.text);
                };
                match name {
                    "len" | "count" | "capacity" => return Some("usize".into()),
                    "is_empty" | "contains" | "starts_with" | "ends_with" | "is_some"
                    | "is_none" | "is_ok" | "is_err" | "contains_key" => {
                        return Some("bool".into());
                    }
                    "to_string" | "to_lowercase" | "to_uppercase" => return Some("String".into()),
                    _ => {}
                }
                let owner = self.rust_value(receiver)?;
                match name {
                    "clone" | "to_owned" => {
                        let held = owner.trim_start_matches('&').trim_start_matches("mut ");
                        return Some(match held {
                            "str" => "String".to_string(),
                            held => held.to_string(),
                        });
                    }
                    "as_str" | "trim" => return Some("&str".into()),
                    _ => {}
                }
                let given = self
                    .given_by_a_function(name, Some(name_of_type(&owner)))?
                    .text;
                Some(match given.as_str() {
                    "Self" => name_of_type(&owner).to_string(),
                    _ => given,
                })
            }
            _ => None,
        }
    }

    /// `: number` without the colon.
    fn annotated(&self, annotation: Node) -> String {
        self.text_of(annotation)
            .trim_start_matches(':')
            .trim()
            .to_string()
    }

    fn declared_in_typescript(&self, name: Node) -> Option<String> {
        let around = name.parent()?;
        let annotation = |node: Node| {
            node.child_by_field_name("type")
                .map(|written| self.annotated(written))
        };
        match around.kind() {
            "variable_declarator" => {
                if let Some(written) = annotation(around) {
                    return Some(written);
                }
                self.typescript_value(around.child_by_field_name("value")?)
            }
            "required_parameter" => match annotation(around) {
                Some(written) => Some(written),
                None => self.typescript_value(around.child_by_field_name("value")?),
            },
            "optional_parameter" => Some(format!("{} | undefined", annotation(around)?)),
            "rest_pattern" => annotation(around.parent()?),
            "object_pattern" => {
                let holder = around.parent()?;
                let whole = annotation(holder)?;
                Some(format!("{whole}[\"{}\"]", self.text_of(name)))
            }
            "for_in_statement" => {
                let ranged = self.typescript_value(around.child_by_field_name("right")?)?;
                let operator = around.child_by_field_name("operator")?;
                match self.text_of(operator) {
                    "of" => ranged
                        .strip_suffix("[]")
                        .or_else(|| {
                            ranged
                                .strip_prefix("Array<")
                                .and_then(|held| held.strip_suffix('>'))
                        })
                        .map(str::to_string),
                    _ => Some("string".to_string()),
                }
            }
            "catch_clause" => Some("unknown".to_string()),
            _ => None,
        }
    }

    fn typescript_value(&self, value: Node) -> Option<String> {
        let value = without_parentheses(value);
        let field = |name: &str| value.child_by_field_name(name);
        let text = |node: Node| self.text_of(node).to_string();
        match value.kind() {
            "number" => Some("number".into()),
            "string" | "template_string" => Some("string".into()),
            "true" | "false" => Some("boolean".into()),
            "regex" => Some("RegExp".into()),
            "identifier" => match self.names.at(value.start_byte()) {
                Some(id) => {
                    let variable = self.names.get(id)?;
                    match self.type_of(id) {
                        Some(written) => Some(written.text),
                        None if variable.is_global => Some(format!("typeof {}", variable.name)),
                        None => None,
                    }
                }
                None => None,
            },
            "this" => self.owner_of(value),
            "new_expression" => {
                let made = text(field("constructor")?);
                let arguments = field("type_arguments").map(text).unwrap_or_default();
                let is_a_container = matches!(made.as_str(), "Map" | "Set" | "Array" | "WeakMap");
                (!is_a_container || !arguments.is_empty()).then(|| made + &arguments)
            }
            "as_expression" | "satisfies_expression" => {
                let written = children(value).last().copied()?;
                (self.text_of(written) != "const").then(|| text(written))
            }
            "non_null_expression" => self.typescript_value(children(value).first().copied()?),
            "array" => {
                let kinds = children(value)
                    .into_iter()
                    .map(|element| self.typescript_value(element))
                    .collect::<Option<Vec<_>>>()?;
                let first = kinds.first()?;
                kinds
                    .iter()
                    .all(|kind| kind == first)
                    .then(|| format!("{first}[]"))
            }
            "member_expression" => {
                let (object, name) = member(value)?;
                let owner = self.typescript_value(object);
                if self.text_of(name) == "length" {
                    return Some("number".into());
                }
                let owner = owner?;
                self.type_of_a_field(name_of_type(&owner), self.text_of(name))
                    .map(|written| written.text)
            }
            "subscript_expression" => {
                let owner = self.typescript_value(indexed(value)?)?;
                owner.strip_suffix("[]").map(str::to_string)
            }
            "unary_expression" => match operator_of(self, value).as_str() {
                "!" | "delete" => Some("boolean".into()),
                "typeof" => Some("string".into()),
                "-" | "+" | "~" => Some("number".into()),
                _ => None,
            },
            "ternary_expression" => {
                let given = self.typescript_value(field("consequence")?)?;
                (self.typescript_value(field("alternative")?)? == given).then_some(given)
            }
            "binary_expression" => match operator_of(self, value).as_str() {
                "==" | "!=" | "===" | "!==" | "<" | "<=" | ">" | ">=" | "in" | "instanceof" => {
                    Some("boolean".into())
                }
                "-" | "*" | "/" | "%" | "**" | "&" | "|" | "^" | "<<" | ">>" | ">>>" => {
                    Some("number".into())
                }
                operator => {
                    let left = self.typescript_value(field("left")?);
                    let right = self.typescript_value(field("right")?);
                    let is_text = |side: &Option<String>| side.as_deref() == Some("string");
                    if operator == "+" && (is_text(&left) || is_text(&right)) {
                        return Some("string".into());
                    }
                    left.filter(|left| Some(left) == right.as_ref())
                }
            },
            "await_expression" => {
                let awaited = children(value).last().copied()?;
                let promised = self.typescript_value(awaited)?;
                Some(
                    match promised
                        .strip_prefix("Promise<")
                        .and_then(|held| held.strip_suffix('>'))
                    {
                        Some(held) => held.to_string(),
                        None => format!("Awaited<{promised}>"),
                    },
                )
            }
            "call_expression" => {
                let called = called(value)?;
                let name = self.text_of(called.name);
                let Some(receiver) = called.receiver else {
                    if let Some(function) = self.function_named(name, None)
                        && let Some(written) = self.type_given_by(function)
                    {
                        return Some(written.text);
                    }
                    let is_known_everywhere = match self.names.at(called.name.start_byte()) {
                        Some(id) => self.names.get(id)?.is_global,
                        None => false,
                    };
                    return is_known_everywhere.then(|| format!("ReturnType<typeof {name}>"));
                };
                let owner = self.typescript_value(receiver)?;
                self.given_by_a_function(name, Some(name_of_type(&owner)))
                    .map(|written| written.text)
            }
            _ => None,
        }
    }

    /// The words in front of the declarators: `const char`, without `static` and the like.
    fn specifiers(&self, declaration: Node) -> Option<String> {
        let mut words = Vec::new();
        let mut cursor = declaration.walk();
        if !cursor.goto_first_child() {
            return None;
        }
        while cursor.field_name() != Some("declarator") {
            let part = cursor.node();
            let is_a_word_of_the_type = part.is_named()
                && !part.is_extra()
                && !matches!(
                    part.kind(),
                    "storage_class_specifier"
                        | "attribute_specifier"
                        | "attribute_declaration"
                        | "virtual"
                        | "explicit_function_specifier"
                );
            if is_a_word_of_the_type {
                words.push(self.text_of(part));
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        words.retain(|word| !matches!(*word, "constexpr" | "constinit" | "inline"));
        (!words.is_empty()).then(|| words.join(" "))
    }

    fn c_type(&self, declaration: Node, declarator: Node, name: Node) -> Option<Type> {
        let specifiers = self.specifiers(declaration)?;
        let before = self
            .text_in(declarator.start_byte()..name.start_byte())
            .trim();
        let after = self.text_in(name.end_byte()..declarator.end_byte());
        Some(Type {
            text: match before.is_empty() {
                true => specifiers,
                false => format!("{specifiers} {before}"),
            },
            after_name: after.to_string(),
        })
    }

    fn declared_in_c(&self, name: Node) -> Option<Type> {
        let mut declarator = name;
        let mut value = None;
        let declaration = loop {
            let around = declarator.parent()?;
            match around.kind() {
                "init_declarator" => {
                    value = around.child_by_field_name("value");
                    break around.parent()?;
                }
                "declaration"
                | "parameter_declaration"
                | "optional_parameter_declaration"
                | "for_range_loop"
                | "field_declaration" => break around,
                "pointer_declarator"
                | "reference_declarator"
                | "array_declarator"
                | "parenthesized_declarator"
                | "function_declarator"
                | "attributed_declarator" => declarator = around,
                _ => return None,
            }
        };
        let written = self.c_type(declaration, declarator, name)?;
        let without_const = written.text.strip_prefix("const ").unwrap_or(&written.text);
        let rest = without_const
            .strip_prefix("auto")
            .or_else(|| without_const.strip_prefix("__auto_type"));
        let Some(rest) = rest else {
            return Some(written);
        };
        let of_value = self.c_value(without_parentheses(value?))?;
        match rest.trim() {
            "" | "*" => Some(of_value),
            sign => Some(Type::plain(format!("{} {sign}", of_value.given_back()?))),
        }
    }

    fn c_value(&self, value: Node) -> Option<Type> {
        let value = without_parentheses(value);
        let field = |name: &str| value.child_by_field_name(name);
        let is_cpp = self.language == Language::Cpp;
        let truth = if is_cpp { "bool" } else { "int" };
        match value.kind() {
            "number_literal" => {
                let text = self.text_of(value).to_lowercase();
                let is_hex = text.starts_with("0x");
                let is_whole = is_hex || !text.contains(['.', 'e']);
                Some(Type::plain(match (is_whole, text.as_str()) {
                    (true, text) if text.ends_with("ull") => "unsigned long long",
                    (true, text) if text.ends_with("ul") => "unsigned long",
                    (true, text) if text.ends_with("ll") => "long long",
                    (true, text) if text.ends_with('l') => "long",
                    (true, text) if text.ends_with('u') => "unsigned int",
                    (true, _) => "int",
                    (false, text) if text.ends_with('f') => "float",
                    (false, _) => "double",
                }))
            }
            "string_literal" | "concatenated_string" => Some(Type::plain("const char *")),
            "char_literal" => Some(Type::plain(if is_cpp { "char" } else { "int" })),
            "true" | "false" => Some(Type::plain("bool")),
            "sizeof_expression" => Some(Type::plain("size_t")),
            "cast_expression" => {
                let written = field("type")?;
                Some(Type::plain(self.text_of(written)))
            }
            "identifier" => match self.names.at(value.start_byte()) {
                Some(id) => {
                    let written = self.type_of(id)?;
                    Some(match written.text.strip_suffix('&') {
                        Some(referred) if written.after_name.is_empty() => {
                            Type::plain(referred.trim_end().trim_start_matches("const "))
                        }
                        _ => written,
                    })
                }
                None => None,
            },
            "field_expression" => {
                let (object, name) = member(value)?;
                let owner = self.c_value(object)?;
                self.type_of_a_field(name_of_type(&owner.text), self.text_of(name))
            }
            "subscript_expression" => {
                let owner = self.c_value(indexed(value)?)?;
                if owner.after_name.starts_with('[') {
                    let rest = owner.after_name.split_once(']')?.1.to_string();
                    return Some(Type {
                        text: owner.text,
                        after_name: rest,
                    });
                }
                let element = match owner.text.strip_suffix('*') {
                    Some(element) => element.trim_end(),
                    None if owner.text.contains("vector<") => only_argument_of(&owner.text)?,
                    None => return None,
                };
                Some(Type::plain(element))
            }
            "pointer_expression" => {
                let of_operand = self.c_value(field("argument")?)?;
                match operator_of(self, value).as_str() {
                    "&" => Some(Type::plain(match of_operand.given_back()? {
                        written if written.ends_with('*') => format!("{written}*"),
                        written => format!("{written} *"),
                    })),
                    _ => {
                        let pointed = of_operand.text.strip_suffix('*')?;
                        Some(Type::plain(pointed.trim_end()))
                    }
                }
            }
            "unary_expression" => match operator_of(self, value).as_str() {
                "!" => Some(Type::plain(truth)),
                _ => self.c_value(field("argument")?),
            },
            "conditional_expression" => {
                let given = self.c_value(field("consequence")?)?;
                (self.c_value(field("alternative")?)? == given).then_some(given)
            }
            "assignment_expression" => self.c_value(field("left")?),
            "new_expression" => {
                let made = self.text_of(field("type")?);
                Some(Type::plain(format!("{made} *")))
            }
            "binary_expression" => match operator_of(self, value).as_str() {
                "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||" => Some(Type::plain(truth)),
                _ => {
                    const NUMBERS: &[&str] = &["int", "long", "long long", "float", "double"];
                    let left = self.c_value(field("left")?)?;
                    let right = self.c_value(field("right")?)?;
                    if left == right && left.after_name.is_empty() {
                        return match left.text.as_str() {
                            "char" | "short" | "unsigned char" | "bool" => Some(Type::plain("int")),
                            _ => Some(left),
                        };
                    }
                    let rank = |side: &Type| {
                        NUMBERS
                            .iter()
                            .position(|number| *number == side.text.trim_start_matches("const "))
                    };
                    let widest = rank(&left)?.max(rank(&right)?);
                    NUMBERS.get(widest).map(|number| Type::plain(*number))
                }
            },
            "call_expression" => {
                let called = called(value)?;
                let name = self.text_of(called.name);
                if matches!(
                    name,
                    "static_cast" | "reinterpret_cast" | "const_cast" | "dynamic_cast"
                ) {
                    let function = field("function")?;
                    return only_argument_of(self.text_of(function)).map(Type::plain);
                }
                if called.receiver.is_some() || called.scope.is_some() {
                    return None;
                }
                let is_a_member = self.class_around(value).is_some();
                let owner = if is_a_member {
                    self.owner_of(value)
                } else {
                    None
                };
                self.asked_everywhere(name, |file| {
                    let function = file
                        .function_named(name, owner.as_deref())
                        .or_else(|| file.function_named(name, None));
                    match function {
                        Some(function) => file.type_given_by(function),
                        None => file.c_prototype(name),
                    }
                })
            }
            _ => None,
        }
    }

    /// What `int length(const char *text);` says that the function gives back.
    fn c_prototype(&self, name: &str) -> Option<Type> {
        let mut found = None;
        walk(self.root(), &mut |node| {
            if found.is_some() || is_a_function(node) {
                return false;
            }
            if node.kind() == "declaration"
                && let Some(declarator) = node.child_by_field_name("declarator")
            {
                let mut function = declarator;
                while function.kind() == "pointer_declarator"
                    && let Some(inner) = function.child_by_field_name("declarator")
                {
                    function = inner;
                }
                let is_called_so = function.kind() == "function_declarator"
                    && function
                        .child_by_field_name("declarator")
                        .is_some_and(|written| self.text_of(written) == name);
                if is_called_so {
                    found = self.type_given_by(node);
                }
            }
            true
        });
        found
    }
}

/// The name of a type without what is around it: `*orders.Order[T]` is `Order`.
fn name_of_type(written: &str) -> &str {
    let mut written = written.trim();
    for before in ["&mut ", "&", "*", "const ", "struct ", "mut "] {
        written = written.trim_start_matches(before).trim_start();
    }
    let end = written
        .find(['<', '[', '*', '&', ' ', '('])
        .unwrap_or(written.len());
    let written = written.get(..end).unwrap_or(written);
    written.rsplit(['.', ':']).next().unwrap_or(written)
}

fn is_an_untyped_number(node: Node) -> bool {
    matches!(
        without_parentheses(node).kind(),
        "int_literal" | "float_literal" | "rune_literal"
    )
}

/// `map[string][]int` as the types of its keys and values.
fn go_map(written: &str) -> Option<(&str, &str)> {
    let rest = written.strip_prefix("map[")?;
    let mut depth = 1usize;
    for (at, sign) in rest.char_indices() {
        match sign {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some((rest.get(..at)?, rest.get(at + 1..)?));
        }
    }
    None
}

/// The element of `[]T`, `[3]T` and `...T`.
fn go_element(written: &str) -> Option<&str> {
    if let Some(element) = written.strip_prefix("...") {
        return Some(element);
    }
    let (_, element) = written.strip_prefix('[')?.split_once(']')?;
    Some(element)
}

/// The element of `&[T]`, `[T; 3]` and `Vec<T>`.
fn rust_element(written: &str) -> Option<&str> {
    let written = written.trim_start_matches('&').trim_start_matches("mut ");
    if let Some(held) = written.strip_prefix('[') {
        let held = held.strip_suffix(']')?;
        return Some(held.rsplit_once(';').map_or(held, |(element, _)| element));
    }
    written
        .starts_with("Vec<")
        .then(|| only_argument_of(written))?
}

/// The `T` of `List<T>`, unless there are several.
fn only_argument_of(written: &str) -> Option<&str> {
    let (_, held) = written.split_once('<')?;
    let held = held.trim_end().strip_suffix('>')?;
    let mut depth = 0usize;
    for sign in held.chars() {
        match sign {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return None,
            _ => {}
        }
    }
    Some(held)
}
