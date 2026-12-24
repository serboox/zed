use std::collections::HashSet;

use tree_sitter::Node;

use crate::syntax::{
    Language, SourceFile, called, children, indexed, is_a_block, is_a_function, is_a_name,
    is_a_number, is_a_string, is_inside, member, operator_of, pointed_to_by, walk,
    without_parentheses,
};

/// Methods whose answer is what they are called on, only in another shape.
const SHAPES: &[&str] = &[
    "as_bytes",
    "as_mut",
    "as_ref",
    "as_slice",
    "as_str",
    "borrow",
    "clone",
    "cloned",
    "collect",
    "context",
    "copied",
    "expect",
    "into",
    "into_iter",
    "iter",
    "iter_mut",
    "lock",
    "ok",
    "read",
    "to_owned",
    "to_string",
    "to_vec",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "unwrap_or_else",
    "with_context",
];

/// Functions that make something, so that only the type they belong to says what.
const MAKERS: &[&str] = &[
    "create",
    "default",
    "from",
    "make",
    "new",
    "of",
    "open",
    "with_capacity",
];

impl SourceFile {
    /// A name for the value of `expression` that nothing in sight is called by.
    pub fn name_for(&self, expression: Node, inserted_at: usize) -> String {
        let words = self
            .words_for(expression)
            .unwrap_or_else(|| vec!["value".to_string()]);
        let mut name = self.spelled(&words);
        if is_reserved(self.language, &name) || name.is_empty() {
            name = match name.as_str() {
                "string" | "str" => "text",
                "error" => "err",
                "type" | "class" => "kind",
                "list" | "tuple" | "set" | "vec" => "items",
                "len" => "length",
                "sum" => "total",
                "int" | "float" | "double" | "long" => "number",
                "function" | "func" | "lambda" => "callback",
                _ => "value",
            }
            .to_string();
        }
        self.not_taken(name, inserted_at)
    }

    /// `name`, or the first of `name2`, `name3`, … that means nothing yet where it is needed.
    pub fn not_taken(&self, name: String, inserted_at: usize) -> String {
        let taken = self.names_in_sight(inserted_at);
        if !taken.contains(name.as_str()) && !is_reserved(self.language, &name) {
            return name;
        }
        (2..)
            .map(|number| format!("{name}{number}"))
            .find(|numbered| !taken.contains(numbered.as_str()))
            .unwrap_or(name)
    }

    /// Every name written in the function around, and those the rest of the file declares
    /// outside of its functions.
    fn names_in_sight(&self, offset: usize) -> HashSet<&str> {
        let around = self
            .root()
            .named_descendant_for_byte_range(offset, offset)
            .and_then(|node| {
                self.outermost_function_around(node)
                    .or(Some(node).filter(|node| is_a_function(*node)))
            });
        let mut taken = HashSet::new();
        walk(self.root(), &mut |node| {
            let is_ours = around.is_some_and(|around| is_inside(node, around));
            let is_of_another_function = !is_ours
                && is_a_block(node)
                && node.parent().is_some_and(is_a_function)
                && around.is_none_or(|around| !is_inside(around, node));
            if is_of_another_function {
                return false;
            }
            let is_a_member = node
                .parent()
                .and_then(member)
                .is_some_and(|(_, name)| name == node);
            if (is_a_name(node) || node.kind() == "type_identifier") && !is_a_member {
                taken.insert(self.text_of(node));
            }
            true
        });
        taken
    }

    fn words_for(&self, expression: Node) -> Option<Vec<String>> {
        let node = without_parentheses(expression);
        let named = |name: &str| Some(vec![name.to_string()]);
        if let Some(called) = called(node) {
            let name = self.text_of(called.name);
            if matches!(name, "static_cast" | "dynamic_cast" | "reinterpret_cast")
                && let [cast] = called.arguments[..]
            {
                return self.words_for(cast);
            }
            if matches!(name, "len" | "length" | "strlen" | "Len") {
                return named("length");
            }
            if self.language == Language::Rust
                && SHAPES.contains(&name)
                && let Some(receiver) = called.receiver
            {
                return self.words_for(receiver);
            }
            let is_a_maker = MAKERS.contains(&name.to_lowercase().as_str());
            if is_a_maker && let Some(owner) = called.scope.or(called.receiver) {
                return Some(words_of(last_name(self.text_of(owner))));
            }
            if name == "get"
                && let Some(receiver) = called.receiver
            {
                return Some(one_of(self.words_for(receiver)?));
            }
            let mut words = words_of(name);
            let is_a_verb_of_no_interest = words.len() > 1
                && words.first().is_some_and(|first| {
                    matches!(
                        first.to_lowercase().as_str(),
                        "get" | "new" | "make" | "create" | "to" | "build"
                    )
                });
            if is_a_verb_of_no_interest {
                words.remove(0);
            }
            return Some(words);
        }
        if let Some((_, name)) = member(node) {
            return match self.text_of(name) {
                "length" | "len" => named("length"),
                name => Some(words_of(name)),
            };
        }
        if let Some(object) = indexed(node) {
            let key = children(node).last().copied();
            if let Some(words) = key
                .filter(|key| is_a_string(*key))
                .and_then(|key| self.words_in_a_string(key))
            {
                return Some(words);
            }
            let words = self.words_for(object)?;
            return Some(match node.kind() {
                "slice_expression" => words,
                _ => one_of(words),
            });
        }
        if let Some(object) = pointed_to_by(self, node) {
            return self.words_for(object);
        }
        if is_a_name(node) {
            return Some(words_of(self.text_of(node)));
        }
        if is_a_number(node) {
            return named("number");
        }
        if is_a_string(node) {
            return Some(
                self.words_in_a_string(node)
                    .unwrap_or_else(|| vec!["text".into()]),
            );
        }
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "await_expression"
            | "await"
            | "try_expression"
            | "non_null_expression"
            | "reference_expression"
            | "co_await_expression" => {
                let inner = field("value").or_else(|| children(node).last().copied())?;
                self.words_for(inner)
            }
            "pointer_expression" => self.words_for(field("argument")?),
            "object_creation_expression"
            | "new_expression"
            | "composite_literal"
            | "struct_expression"
            | "compound_literal_expression" => {
                let made = field("type")
                    .or_else(|| field("constructor"))
                    .or_else(|| field("name"))?;
                let made = match made.kind() {
                    "generic_type" => children(made).first().copied().unwrap_or(made),
                    "slice_type" | "array_type" | "map_type" => return named("items"),
                    _ => made,
                };
                Some(words_of(last_name(self.text_of(made))))
            }
            "cast_expression"
            | "type_cast_expression"
            | "as_expression"
            | "satisfies_expression" => {
                let value = field("value").or_else(|| children(node).first().copied())?;
                self.words_for(value)
            }
            "type_assertion_expression" => Some(words_of(last_name(self.text_of(field("type")?)))),
            "unary_expression" | "unary_operator" | "not_operator" => {
                match operator_of(self, node).as_str() {
                    "!" | "not" => named("condition"),
                    "typeof" => named("kind"),
                    "&" | "-" | "+" | "<-" => {
                        let operand = field("operand")
                            .or_else(|| field("argument"))
                            .or_else(|| children(node).last().copied())?;
                        self.words_for(operand)
                    }
                    _ => None,
                }
            }
            "comparison_operator" | "boolean_operator" | "instanceof_expression" => {
                named("condition")
            }
            "binary_expression" | "binary_operator" => {
                let holds_text = children(node)
                    .into_iter()
                    .any(|side| is_a_string(without_parentheses(side)));
                named(match operator_of(self, node).as_str() {
                    "+" if holds_text => "text",
                    "+" => "sum",
                    "-" => "difference",
                    "*" => "product",
                    "/" | "//" => "quotient",
                    "%" => "remainder",
                    "&" | "|" | "^" | "&^" | "<<" | ">>" | ">>>" => "bits",
                    "**" => "power",
                    "??" => return self.words_for(field("left")?),
                    _ => "condition",
                })
            }
            "true" | "false" | "boolean_literal" => named("flag"),
            "character_literal" | "char_literal" | "rune_literal" => named("character"),
            "list"
            | "array"
            | "set"
            | "tuple"
            | "list_comprehension"
            | "set_comprehension"
            | "generator_expression"
            | "array_expression"
            | "tuple_expression"
            | "array_creation_expression" => named("items"),
            "object" | "dictionary" | "dictionary_comprehension" => named("options"),
            "lambda"
            | "lambda_expression"
            | "arrow_function"
            | "function_expression"
            | "func_literal"
            | "closure_expression" => named("callback"),
            "regex" => named("pattern"),
            "jsx_element" | "jsx_self_closing_element" | "jsx_fragment" => named("element"),
            "range_expression" => named("range"),
            _ => None,
        }
    }

    /// Up to three words of a string that is made of nothing else.
    fn words_in_a_string(&self, node: Node) -> Option<Vec<String>> {
        const LONGEST: usize = 24;
        let text = self
            .text_of(node)
            .trim_start_matches(|character: char| character.is_ascii_alphabetic())
            .trim_matches(['"', '\'', '`']);
        let is_made_of_words = text.len() <= LONGEST
            && text.starts_with(|first: char| first.is_ascii_alphabetic())
            && text.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, ' ' | '-' | '_')
            });
        let words = words_of(text);
        (is_made_of_words && words.len() <= 3).then_some(words)
    }

    /// The words as the language writes the name of a variable.
    fn spelled(&self, words: &[String]) -> String {
        let is_snake = match self.language {
            Language::Python | Language::Rust => true,
            Language::C | Language::Cpp => !self.has_names_with_humps(),
            _ => false,
        };
        let mut name = String::new();
        for (at, word) in words.iter().enumerate() {
            if at == 0 {
                name.push_str(&word.to_lowercase());
            } else if is_snake {
                name.push('_');
                name.push_str(&word.to_lowercase());
            } else {
                let mut letters = word.chars();
                name.extend(letters.next().map(|first| first.to_ascii_uppercase()));
                name.push_str(letters.as_str());
            }
        }
        name
    }

    fn has_names_with_humps(&self) -> bool {
        let (mut humps, mut lines) = (0usize, 0usize);
        for (_, variable) in self.names.all() {
            let starts_small = variable
                .name
                .starts_with(|first: char| first.is_lowercase());
            humps += usize::from(starts_small && variable.name.contains(char::is_uppercase));
            lines += usize::from(starts_small && variable.name.trim_matches('_').contains('_'));
        }
        humps > lines
    }
}

fn last_name(path: &str) -> &str {
    let path = path.trim_start_matches(['*', '&', ' ']);
    let end = path.find(['<', '[', '(', '{']).unwrap_or(path.len());
    path.get(..end)
        .unwrap_or(path)
        .rsplit(['.', ':'])
        .next()
        .unwrap_or(path)
        .trim()
}

/// `HTTPClient`, `http_client` and `http-client` are the same two words.
fn words_of(name: &str) -> Vec<String> {
    let letters = name.chars().collect::<Vec<_>>();
    let mut words: Vec<String> = Vec::new();
    let mut is_a_new_word = true;
    for (at, letter) in letters.iter().copied().enumerate() {
        if !letter.is_alphanumeric() {
            is_a_new_word = true;
            continue;
        }
        let before = at.checked_sub(1).and_then(|at| letters.get(at)).copied();
        let after = letters.get(at + 1).copied();
        let is_a_hump = letter.is_uppercase()
            && (before.is_some_and(|before| before.is_lowercase() || before.is_numeric())
                || before.is_some_and(char::is_uppercase) && after.is_some_and(char::is_lowercase));
        if is_a_new_word || is_a_hump {
            words.push(String::new());
        }
        is_a_new_word = false;
        if let Some(word) = words.last_mut() {
            word.push(letter);
        }
    }
    words
}

/// What one element of something called this is called.
fn one_of(mut words: Vec<String>) -> Vec<String> {
    let Some(last) = words.last_mut() else {
        return words;
    };
    let one = match last.as_str() {
        "children" => Some("child".to_string()),
        "args" => Some("arg".to_string()),
        _ if last.ends_with("ies") && last.len() > 4 => {
            last.strip_suffix("ies").map(|stem| format!("{stem}y"))
        }
        _ if last.ends_with("sses") || last.ends_with("xes") || last.ends_with("ches") => {
            last.strip_suffix("es").map(str::to_string)
        }
        _ if last.ends_with("ss") || last.len() < 3 => None,
        _ => last.strip_suffix('s').map(str::to_string),
    };
    match one {
        Some(one) => *last = one,
        None => words.push("item".to_string()),
    }
    words
}

fn is_reserved(language: Language, name: &str) -> bool {
    let words: &[&str] = match language {
        Language::Go => &[
            "any",
            "append",
            "bool",
            "break",
            "byte",
            "cap",
            "case",
            "chan",
            "clear",
            "close",
            "comparable",
            "complex",
            "const",
            "continue",
            "copy",
            "default",
            "defer",
            "delete",
            "else",
            "error",
            "fallthrough",
            "false",
            "float32",
            "float64",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "imag",
            "import",
            "int",
            "int16",
            "int32",
            "int64",
            "int8",
            "interface",
            "iota",
            "len",
            "make",
            "map",
            "max",
            "min",
            "new",
            "nil",
            "package",
            "panic",
            "print",
            "println",
            "range",
            "real",
            "recover",
            "return",
            "rune",
            "select",
            "string",
            "struct",
            "switch",
            "true",
            "type",
            "uint",
            "uint16",
            "uint32",
            "uint64",
            "uint8",
            "uintptr",
            "var",
        ],
        Language::Java => &[
            "abstract",
            "assert",
            "boolean",
            "break",
            "byte",
            "case",
            "catch",
            "char",
            "class",
            "const",
            "continue",
            "default",
            "do",
            "double",
            "else",
            "enum",
            "extends",
            "false",
            "final",
            "finally",
            "float",
            "for",
            "goto",
            "if",
            "implements",
            "import",
            "instanceof",
            "int",
            "interface",
            "long",
            "native",
            "new",
            "null",
            "package",
            "private",
            "protected",
            "public",
            "record",
            "return",
            "short",
            "static",
            "strictfp",
            "super",
            "switch",
            "synchronized",
            "this",
            "throw",
            "throws",
            "transient",
            "true",
            "try",
            "var",
            "void",
            "volatile",
            "while",
            "yield",
        ],
        Language::JavaScript | Language::TypeScript => &[
            "any",
            "arguments",
            "async",
            "await",
            "boolean",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "debugger",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "eval",
            "export",
            "extends",
            "false",
            "finally",
            "for",
            "function",
            "if",
            "implements",
            "import",
            "in",
            "instanceof",
            "interface",
            "let",
            "new",
            "null",
            "number",
            "object",
            "of",
            "package",
            "private",
            "protected",
            "public",
            "return",
            "static",
            "string",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "type",
            "typeof",
            "undefined",
            "var",
            "void",
            "while",
            "with",
            "yield",
        ],
        Language::Python => &[
            "False",
            "None",
            "True",
            "abs",
            "all",
            "and",
            "any",
            "as",
            "assert",
            "async",
            "await",
            "bool",
            "break",
            "bytes",
            "class",
            "continue",
            "def",
            "del",
            "dict",
            "dir",
            "elif",
            "else",
            "enumerate",
            "except",
            "filter",
            "finally",
            "float",
            "for",
            "format",
            "from",
            "global",
            "hash",
            "id",
            "if",
            "import",
            "in",
            "input",
            "int",
            "is",
            "iter",
            "lambda",
            "len",
            "list",
            "map",
            "match",
            "max",
            "min",
            "next",
            "nonlocal",
            "not",
            "object",
            "open",
            "or",
            "pass",
            "print",
            "property",
            "raise",
            "range",
            "repr",
            "return",
            "reversed",
            "round",
            "set",
            "slice",
            "sorted",
            "str",
            "sum",
            "super",
            "try",
            "tuple",
            "type",
            "vars",
            "while",
            "with",
            "yield",
            "zip",
        ],
        Language::Rust => &[
            "abstract", "as", "async", "await", "become", "bool", "box", "break", "char", "const",
            "continue", "crate", "do", "dyn", "else", "enum", "extern", "f32", "f64", "false",
            "final", "fn", "for", "gen", "i128", "i16", "i32", "i64", "i8", "if", "impl", "in",
            "isize", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv",
            "pub", "ref", "return", "self", "static", "str", "struct", "super", "trait", "true",
            "try", "type", "typeof", "u128", "u16", "u32", "u64", "u8", "union", "unsafe",
            "unsized", "use", "usize", "virtual", "where", "while", "yield",
        ],
        Language::C | Language::Cpp => &[
            "alignas",
            "alignof",
            "and",
            "asm",
            "auto",
            "bool",
            "break",
            "case",
            "catch",
            "char",
            "class",
            "concept",
            "const",
            "constexpr",
            "continue",
            "decltype",
            "default",
            "delete",
            "do",
            "double",
            "else",
            "enum",
            "explicit",
            "export",
            "extern",
            "false",
            "float",
            "for",
            "friend",
            "goto",
            "if",
            "inline",
            "int",
            "long",
            "mutable",
            "namespace",
            "new",
            "noexcept",
            "not",
            "nullptr",
            "operator",
            "or",
            "private",
            "protected",
            "public",
            "register",
            "requires",
            "restrict",
            "return",
            "short",
            "signed",
            "sizeof",
            "static",
            "strlen",
            "struct",
            "switch",
            "template",
            "this",
            "throw",
            "true",
            "try",
            "typedef",
            "typeid",
            "typename",
            "union",
            "unsigned",
            "using",
            "virtual",
            "void",
            "volatile",
            "while",
            "xor",
        ],
    };
    words.binary_search(&name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_taken_apart_and_put_together() {
        for (name, words) in [
            ("HTTPClient", vec!["HTTP", "Client"]),
            ("user_id", vec!["user", "id"]),
            ("userID", vec!["user", "ID"]),
            ("Content-Type", vec!["Content", "Type"]),
            ("sha256Sum", vec!["sha256", "Sum"]),
        ] {
            assert_eq!(words_of(name), words, "{name}");
        }
        for (many, one) in [
            ("items", "item"),
            ("entries", "entry"),
            ("boxes", "box"),
            ("children", "child"),
            ("address", "address item"),
        ] {
            assert_eq!(one_of(words_of(many)).join(" "), one, "{many}");
        }
    }

    #[test]
    fn a_reserved_word_is_found_in_every_language() {
        for (language, word) in [
            (Language::Go, "range"),
            (Language::Java, "class"),
            (Language::TypeScript, "new"),
            (Language::Python, "len"),
            (Language::Rust, "type"),
            (Language::Cpp, "int"),
        ] {
            assert!(is_reserved(language, word), "{word}");
            assert!(!is_reserved(language, "total"));
        }
    }
}
