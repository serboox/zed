use tree_sitter::Node;

use crate::syntax::{
    Called, Language, SourceFile, called, is_a_name, is_a_string, without_parentheses,
};
use crate::types::NUMBERS_OF_GO;
use crate::values::is_looked_into;

/// What is known of a function of the language itself. Whatever else is called may do anything, and
/// no name of its own says that it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// It gives an answer and changes nothing.
    Answers,
    /// The same, but the answer is another object each time, or can be gone through only once.
    Makes,
    /// It writes out what it is given and leaves it as it is.
    Tells,
    Nothing,
}

/// Functions of Python that go through what they are given, which may be something that can be
/// gone through only once.
const GOING_THROUGH: &[&str] = &[
    "all",
    "any",
    "dict",
    "enumerate",
    "filter",
    "frozenset",
    "list",
    "map",
    "reversed",
    "set",
    "sorted",
    "sum",
    "tuple",
    "zip",
];

const OF_A_SCRIPT_STRING: &[&str] = &[
    "at",
    "charAt",
    "charCodeAt",
    "codePointAt",
    "endsWith",
    "includes",
    "indexOf",
    "lastIndexOf",
    "localeCompare",
    "padEnd",
    "padStart",
    "repeat",
    "slice",
    "startsWith",
    "substring",
    "toLowerCase",
    "toString",
    "toUpperCase",
    "trim",
    "trimEnd",
    "trimStart",
];

const OF_A_JAVA_COLLECTION: &[&str] = &[
    "contains",
    "containsKey",
    "containsValue",
    "get",
    "getOrDefault",
    "indexOf",
    "isEmpty",
    "lastIndexOf",
    "size",
];

const OF_A_RUST_VALUE: &[&str] = &[
    "abs",
    "as_bytes",
    "as_ref",
    "as_slice",
    "as_str",
    "clone",
    "contains",
    "contains_key",
    "ends_with",
    "first",
    "get",
    "is_empty",
    "is_err",
    "is_none",
    "is_ok",
    "is_some",
    "last",
    "len",
    "max",
    "min",
    "pow",
    "sqrt",
    "starts_with",
    "to_lowercase",
    "to_owned",
    "to_string",
    "to_uppercase",
    "trim",
    "trim_end",
    "trim_start",
];

const OF_A_CPP_CONTAINER: &[&str] = &[
    "at",
    "back",
    "begin",
    "c_str",
    "cbegin",
    "cend",
    "contains",
    "count",
    "data",
    "empty",
    "end",
    "ends_with",
    "find",
    "front",
    "length",
    "rfind",
    "size",
    "starts_with",
    "substr",
];

impl SourceFile {
    pub fn known(&self, call: Node) -> Known {
        let Some(called) = called(call) else {
            return Known::Nothing;
        };
        match self.language {
            Language::C | Language::Cpp => self.known_to_c(&called),
            Language::Go => self.known_to_go(&called),
            Language::Java => self.known_to_java(&called),
            Language::JavaScript | Language::TypeScript => self.known_to_scripts(&called),
            Language::Python => self.known_to_python(&called),
            Language::Rust => self.known_to_rust(&called),
        }
    }

    /// Whether the call is known to give nothing that a variable could hold.
    pub fn gives_nothing(&self, call: Node) -> bool {
        const OF_A_CPP_CONTAINER: &[&str] = &[
            "assign",
            "clear",
            "pop",
            "pop_back",
            "pop_front",
            "push",
            "push_back",
            "push_front",
            "reserve",
            "resize",
            "shrink_to_fit",
            "swap",
        ];
        if self.known(call) == Known::Tells {
            return true;
        }
        self.language == Language::Cpp
            && called(call).is_some_and(|called| {
                OF_A_CPP_CONTAINER.contains(&self.text_of(called.name))
                    && self
                        .type_called_on(&called)
                        .is_some_and(|owner| is_of_the_cpp_library(&owner))
            })
    }

    /// The name that is called, where it is one that this file has given nothing else.
    fn name_of_the_language(&self, called: &Called) -> Option<&str> {
        let name = self.text_of(called.name);
        let is_its_own = called.receiver.is_none()
            && called.scope.is_none()
            && self.names.at(called.name.start_byte()).is_none()
            && !self.declares_a_function(name);
        is_its_own.then_some(name)
    }

    /// `strings` of `strings.ToLower(name)`, where that is a package or a class and no variable.
    fn module_of(&self, called: &Called) -> Option<&str> {
        let receiver = without_parentheses(called.receiver?);
        let is_a_variable = self
            .names
            .at(receiver.start_byte())
            .and_then(|id| self.names.get(id))
            .is_some_and(|variable| !variable.is_global);
        (!is_a_variable).then(|| self.text_of(receiver))
    }

    fn type_called_on(&self, called: &Called) -> Option<String> {
        let written = self.type_of_value(called.receiver?)?;
        Some(written.text)
    }

    fn known_to_go(&self, called: &Called) -> Known {
        let name = self.text_of(called.name);
        if let Some(name) = self.name_of_the_language(called) {
            let is_known = matches!(
                name,
                "bool" | "cap" | "complex" | "imag" | "len" | "max" | "min" | "real" | "string"
            ) || NUMBERS_OF_GO.contains(&name);
            return match name {
                "print" | "println" => Known::Tells,
                _ if is_known => Known::Answers,
                _ => Known::Nothing,
            };
        }
        let Some(package) = self.module_of(called) else {
            return Known::Nothing;
        };
        if !self.is_imported(package) {
            return Known::Nothing;
        }
        match (package, name) {
            ("strings", "Fields" | "Split" | "SplitAfter" | "SplitN") => Known::Makes,
            (
                "strings",
                "Compare" | "Contains" | "ContainsAny" | "ContainsRune" | "Count" | "EqualFold"
                | "HasPrefix" | "HasSuffix" | "Index" | "IndexAny" | "IndexByte" | "IndexRune"
                | "Join" | "LastIndex" | "Repeat" | "Replace" | "ReplaceAll" | "ToLower"
                | "ToTitle" | "ToUpper" | "Trim" | "TrimLeft" | "TrimPrefix" | "TrimRight"
                | "TrimSpace" | "TrimSuffix",
            )
            | (
                "strconv",
                "Atoi" | "FormatBool" | "FormatFloat" | "FormatInt" | "FormatUint" | "Itoa"
                | "ParseBool" | "ParseFloat" | "ParseInt" | "ParseUint" | "Quote",
            )
            | ("fmt", "Sprint" | "Sprintf" | "Sprintln")
            | ("path" | "filepath", "Base" | "Clean" | "Dir" | "Ext" | "IsAbs" | "Join")
            | ("errors", "Is")
            | ("utf8", "RuneCountInString" | "RuneLen" | "ValidString")
            | ("time", "Duration")
            | ("math" | "unicode", _) => Known::Answers,
            ("fmt", "Print" | "Printf" | "Println") | ("log", "Print" | "Printf" | "Println") => {
                Known::Tells
            }
            _ => Known::Nothing,
        }
    }

    /// Whether a file of Go imports the package. Its name is the last part of the path as a rule:
    /// `yaml` of `example.org/yaml.v3`, `router` of `example.org/router/v5`.
    fn is_imported(&self, package: &str) -> bool {
        self.text
            .lines()
            .take_while(|line| !line.starts_with("func "))
            .filter_map(|line| {
                let (before, rest) = line.split_once('"')?;
                let path = rest.split('"').next()?;
                Some((before.trim_start_matches("import ").trim(), path))
            })
            .any(|(alias, path)| {
                alias == package
                    || path.split('/').rev().take(2).any(|part| {
                        let part = part.trim_start_matches("go-").trim_end_matches("-go");
                        part == package || part.split('.').next() == Some(package)
                    })
            })
    }

    /// Whether the name before a `.` is none that a variable could hold.
    pub fn names_a_class_or_a_package(&self, node: Node) -> bool {
        let is_a_variable = self.names.at(node.start_byte()).is_some();
        if !is_a_name(node) || is_a_variable || !is_looked_into(node) {
            return false;
        }
        let name = self.text_of(node);
        match self.language {
            Language::Go => self.is_imported(name),
            Language::Java => {
                name.starts_with(char::is_uppercase) && self.type_of_value(node).is_none()
            }
            _ => false,
        }
    }

    fn known_to_python(&self, called: &Called) -> Known {
        let name = self.text_of(called.name);
        if let Some(name) = self.name_of_the_language(called) {
            return match name {
                "print" => Known::Tells,
                "abs" | "bin" | "bool" | "chr" | "float" | "hash" | "hex" | "int"
                | "isinstance" | "issubclass" | "len" | "oct" | "ord" | "pow" | "range"
                | "repr" | "round" | "str" | "type" => Known::Answers,
                "max" | "min" if called.arguments.len() > 1 => Known::Answers,
                "max" | "min" => Known::Makes,
                _ if GOING_THROUGH.contains(&name) => Known::Makes,
                _ => Known::Nothing,
            };
        }
        if called
            .receiver
            .is_some_and(|receiver| is_a_string(without_parentheses(receiver)))
        {
            return Known::Answers;
        }
        match (self.module_of(called), name) {
            (Some("math"), _) if self.text.contains("import math") => Known::Answers,
            (
                Some("os.path"),
                "basename" | "dirname" | "isabs" | "join" | "normpath" | "splitext",
            ) if self.text.contains("import os") => Known::Answers,
            _ => Known::Nothing,
        }
    }

    fn known_to_java(&self, called: &Called) -> Known {
        const NUMBERS: &[&str] = &[
            "Boolean",
            "Byte",
            "Character",
            "Double",
            "Float",
            "Integer",
            "Long",
            "Short",
        ];
        const COLLECTIONS: &[&str] = &[
            "ArrayDeque",
            "ArrayList",
            "Collection",
            "Deque",
            "HashMap",
            "HashSet",
            "LinkedList",
            "List",
            "Map",
            "Queue",
            "Set",
            "TreeMap",
            "TreeSet",
        ];
        let name = self.text_of(called.name);
        match (self.module_of(called), name) {
            (Some("Math"), "random") => return Known::Nothing,
            (Some("Math"), _)
            | (Some("String"), "format" | "join" | "valueOf")
            | (Some("Objects"), "equals" | "hash" | "isNull" | "nonNull") => {
                return Known::Answers;
            }
            (Some(class), _) if NUMBERS.contains(&class) => return Known::Answers,
            (Some("System.out" | "System.err"), "print" | "printf" | "println") => {
                return Known::Tells;
            }
            _ => {}
        }
        let Some(owner) = self.type_called_on(called) else {
            return Known::Nothing;
        };
        let class = owner.split('<').next().unwrap_or(&owner);
        match class {
            "String" if matches!(name, "split" | "toCharArray" | "getBytes") => Known::Makes,
            "String" => Known::Answers,
            _ if COLLECTIONS.contains(&class) && OF_A_JAVA_COLLECTION.contains(&name) => {
                Known::Answers
            }
            _ => Known::Nothing,
        }
    }

    fn known_to_scripts(&self, called: &Called) -> Known {
        let name = self.text_of(called.name);
        if let Some(name) = self.name_of_the_language(called) {
            return match name {
                "Boolean" | "Number" | "String" | "encodeURIComponent" | "isFinite" | "isNaN"
                | "parseFloat" | "parseInt" => Known::Answers,
                _ => Known::Nothing,
            };
        }
        match (self.module_of(called), name) {
            (Some("Math"), "random") => return Known::Nothing,
            (Some("Math" | "Number"), _)
            | (Some("Array"), "isArray")
            | (Some("JSON"), "stringify") => return Known::Answers,
            (Some("Object"), "entries" | "keys" | "values") | (Some("JSON"), "parse") => {
                return Known::Makes;
            }
            (Some("console"), _) => return Known::Tells,
            _ => {}
        }
        let is_text = called.receiver.is_some_and(|receiver| {
            is_a_string(without_parentheses(receiver))
                || self
                    .type_of_value(receiver)
                    .is_some_and(|written| written.text == "string")
        });
        let is_a_list = || {
            self.type_called_on(called)
                .is_some_and(|owner| owner.ends_with("[]") || owner.starts_with("Array<"))
        };
        match name {
            "split" if is_text => Known::Makes,
            _ if is_text && OF_A_SCRIPT_STRING.contains(&name) => Known::Answers,
            "at" | "includes" | "indexOf" | "join" | "lastIndexOf" if is_a_list() => Known::Answers,
            "concat" | "slice" if is_a_list() => Known::Makes,
            _ => Known::Nothing,
        }
    }

    fn known_to_rust(&self, called: &Called) -> Known {
        const HOLDERS: &[&str] = &[
            "BTreeMap", "BTreeSet", "HashMap", "HashSet", "Option", "Path", "PathBuf", "Result",
            "String", "Vec", "VecDeque", "bool", "char", "f32", "f64", "i128", "i16", "i32", "i64",
            "i8", "isize", "str", "u128", "u16", "u32", "u64", "u8", "usize",
        ];
        let name = self.text_of(called.name);
        let is_a_macro = self
            .text_in(called.name.end_byte()..self.text.len())
            .starts_with('!');
        if is_a_macro {
            return match name {
                "format" => Known::Answers,
                "assert" | "assert_eq" | "assert_ne" | "debug" | "debug_assert"
                | "debug_assert_eq" | "debug_assert_ne" | "eprint" | "eprintln" | "error"
                | "info" | "print" | "println" | "trace" | "warn" => Known::Tells,
                _ => Known::Nothing,
            };
        }
        if let Some(name) = self.name_of_the_language(called) {
            return match name {
                "Err" | "Ok" | "Some" => Known::Answers,
                _ => Known::Nothing,
            };
        }
        if let Some(scope) = called.scope {
            return match (self.text_of(scope), name) {
                ("String", "from" | "new") => Known::Answers,
                _ => Known::Nothing,
            };
        }
        let Some(owner) = self.type_called_on(called) else {
            return Known::Nothing;
        };
        let owner = owner.trim_start_matches('&').trim_start_matches("mut ");
        let holder = owner.split('<').next().unwrap_or(owner);
        let is_known = HOLDERS.contains(&holder) || holder.starts_with('[');
        match is_known && OF_A_RUST_VALUE.contains(&name) {
            true => Known::Answers,
            false => Known::Nothing,
        }
    }

    fn known_to_c(&self, called: &Called) -> Known {
        let name = self.text_of(called.name);
        if matches!(
            name,
            "static_cast" | "const_cast" | "reinterpret_cast" | "dynamic_cast"
        ) {
            return Known::Answers;
        }
        if let Some(name) = self.name_of_the_language(called) {
            return match name {
                "abs" | "atof" | "atoi" | "atol" | "ceil" | "cos" | "fabs" | "floor" | "fmod"
                | "isalnum" | "isalpha" | "isdigit" | "islower" | "isspace" | "isupper"
                | "labs" | "memcmp" | "pow" | "sin" | "sqrt" | "strcasecmp" | "strchr"
                | "strcmp" | "strlen" | "strncmp" | "strrchr" | "strstr" | "tan" | "tolower"
                | "toupper" => Known::Answers,
                "perror" | "printf" | "putchar" | "puts" => Known::Tells,
                _ => Known::Nothing,
            };
        }
        if called
            .scope
            .is_some_and(|scope| self.text_of(scope) == "std")
        {
            return match name {
                "abs" | "ceil" | "clamp" | "empty" | "floor" | "max" | "min" | "pow" | "round"
                | "size" | "sqrt" | "string" | "string_view" | "to_string" => Known::Answers,
                _ => Known::Nothing,
            };
        }
        let is_a_container = self
            .type_called_on(called)
            .is_some_and(|owner| is_of_the_cpp_library(&owner));
        match is_a_container && OF_A_CPP_CONTAINER.contains(&name) {
            true => Known::Answers,
            false => Known::Nothing,
        }
    }
}

fn is_of_the_cpp_library(written: &str) -> bool {
    let written = written.trim_start_matches("const ");
    written.starts_with("std::") || written == "string"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::walk;

    #[track_caller]
    fn check(grammar: &str, text: &str, expected: &[Known]) {
        let file = SourceFile::read(grammar, text.to_string(), String::new())
            .expect("the text is read")
            .expect("the language is there");
        let mut found = Vec::new();
        walk(file.root(), &mut |node| {
            if called(node).is_some() {
                found.push(file.known(node));
            }
            true
        });
        assert_eq!(found, expected, "{text}");
    }

    #[test]
    fn a_function_is_known_only_as_one_of_the_language() {
        use Known::{Answers, Makes, Nothing, Tells};
        check(
            "python",
            "def f(xs):\n    len(xs)\n    sorted(xs)\n    print(xs)\n    xs.get_total()\n    is_ready(xs)\n",
            &[Answers, Makes, Tells, Nothing, Nothing],
        );
        check(
            "python",
            "def len(xs):\n    return 1\n\ndef f(xs):\n    len(xs)\n",
            &[Nothing],
        );
        check(
            "go",
            "package a\n\nimport \"strings\"\n\nfunc f(s string) {\n\tlen(s)\n\tstrings.TrimSpace(s)\n\tfilepath.Base(s)\n\ts.GetName()\n}\n",
            &[Answers, Answers, Nothing, Nothing],
        );
        check(
            "java",
            "class A {\n    void f(String s, List<String> all, Order o) {\n        s.trim();\n        all.size();\n        o.size();\n        Math.max(1, 2);\n        Math.random();\n        size();\n    }\n}\n",
            &[Answers, Answers, Nothing, Answers, Nothing, Nothing],
        );
        check(
            "typescript",
            "function f(s: string, o: Order) {\n  s.trim();\n  o.trim();\n  Math.max(1, 2);\n  console.log(s);\n  isReady(s);\n}\n",
            &[Answers, Nothing, Answers, Tells, Nothing],
        );
        check(
            "rust",
            "fn f(s: &str, o: &Order) {\n    s.len();\n    o.len();\n    println!(\"{}\", s);\n    is_ready(s);\n}\n",
            &[Answers, Nothing, Tells, Nothing],
        );
        check(
            "cpp",
            "void f(std::vector<int> &xs, Order &o) {\n    xs.size();\n    o.size();\n    std::max(1, 2);\n    max(1, 2);\n}\n",
            &[Answers, Nothing, Answers, Nothing],
        );
        check(
            "c",
            "void f(const char *s) {\n    strlen(s);\n    is_ready(s);\n}\n",
            &[Answers, Nothing],
        );
    }
}
