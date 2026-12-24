use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use anyhow::{Context as _, Result};
use tree_sitter::Node;

use crate::go_packages;
use crate::languages;
use crate::scopes::{InScope, LocalNames};
use crate::unknown_names::{Step, Walk, is_a_script};

/// What is written instead of a part of a text.
pub type Edit = (Range<usize>, String);

/// A name that a text gives to something and never reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusedName {
    pub name: String,
    /// The place to point at: the name of a variable, or all that an import says.
    pub written: Range<usize>,
    pub what: Unused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unused {
    Import {
        /// As the language writes it: `gopkg.in/yaml.v3`, `java.util.List`.
        means: String,
        /// Where the name of the imported thing itself starts, whatever it is called here.
        thing_at: usize,
        doubt: Option<Doubt>,
    },
    Variable {
        /// What takes the variable out and leaves the program doing what it does.
        without_it: Option<Vec<Edit>>,
    },
}

/// What the text alone does not settle about an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Doubt {
    /// The package may be called by one of these names, whatever its path ends with.
    MayBeCalled(Vec<String>),
    /// A trait is used by the methods it brings.
    MayBeATrait,
}

/// Whether the unused names in a file of `language` can be told.
pub fn are_told_for(language: &str) -> bool {
    matches!(language, "go" | "java" | "python" | "rust" | "c" | "cpp") || is_a_script(language)
}

/// The names that a text binds and does not use, in the order they are written in.
///
/// `None` for a text that does not parse, as while a bracket is missing: what was found in
/// it before is the better answer then.
pub fn in_text(language: &str, path: &str, text: &str) -> Result<Option<Vec<UnusedName>>> {
    if !are_told_for(language) {
        return Ok(Some(Vec::new()));
    }
    let tree = parsed(language, text)?;
    // A macro of C reads as an error more often than not. There each function is looked at
    // by itself.
    if tree.root_node().has_error() && !matches!(language, "c" | "cpp") {
        return Ok(None);
    }
    // What a file of declarations says is for others, and some files ask to be left alone.
    let is_left_alone = match language {
        "c" | "cpp" => text.contains("-Wunused"),
        _ if is_a_script(language) => {
            path.ends_with(".d.ts")
                || text.contains("/* eslint-disable")
                || text.contains("/* oxlint-disable")
        }
        _ => false,
    };
    if is_left_alone {
        return Ok(Some(Vec::new()));
    }
    let walk = Walk::over(tree.root_node(), text.as_bytes());
    let locals = LocalNames::in_tree(language, &tree, text.as_bytes());
    let mut unused = unused_imports(language, path, &walk, &locals, text);
    unused.extend(match language {
        "python" => unused_in_python(&walk, text),
        _ if is_a_script(language) => unused_in_a_script(language, &walk, &locals, text),
        _ => unused_in_scopes(language, &walk, &locals, text),
    });
    unused.sort_by_key(|unused| unused.written.start);
    Ok(Some(unused))
}

fn parsed(language: &str, text: &str) -> Result<tree_sitter::Tree> {
    let grammar = languages::grammar_parsing(language)
        .with_context(|| format!("the editor ships no grammar for {language}"))?;
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar)
        .with_context(|| format!("loading the {language} grammar"))?;
    languages::parsed(&mut parser, language, text.as_bytes())
        .with_context(|| format!("parsing this {language} text"))
}

/// One name that an import line binds.
struct Import<'tree> {
    name: String,
    means: String,
    thing_at: usize,
    /// What goes when the import does.
    node: Node<'tree>,
    written: Range<usize>,
    /// The name is written, not worked out of a path.
    is_named: bool,
}

fn unused_imports(
    language: &str,
    path: &str,
    walk: &Walk,
    locals: &LocalNames,
    text: &str,
) -> Vec<UnusedName> {
    let imports = imports_in(language, path, walk, text);
    if imports.is_empty() {
        return Vec::new();
    }
    let mut unexplained = Vec::new();
    let used: HashSet<String> = if language == "go" {
        let used = qualifiers_in(walk, locals);
        let known: HashSet<&str> = imports
            .iter()
            .map(|import| import.name.as_str())
            .chain(declared_by_a_go_file(walk))
            .collect();
        let others: BTreeSet<&str> = used.difference(&known).copied().collect();
        unexplained.extend(others.into_iter().map(str::to_string));
        used.into_iter().map(str::to_string).collect()
    } else {
        let names = imports.iter().map(|import| import.name.as_str()).collect();
        let statements = walk
            .steps
            .iter()
            .filter(|step| is_an_import(language, step.node.kind()))
            .map(|step| step.node.byte_range());
        let mut left_out: Vec<_> = said_beside_the_code(language, walk)
            .chain(statements)
            .collect();
        put_in_order(&mut left_out);
        let mut used: HashSet<String> = words_of(language, text, &names, &left_out)
            .into_keys()
            .map(str::to_string)
            .collect();
        if language == "rust" {
            let read = names.iter().filter(|name| starts_a_path(text, name));
            used.extend(read.map(|name| name.to_string()));
        }
        used
    };
    let is_built_of_elements = is_a_script(language)
        && walk
            .steps
            .iter()
            .any(|step| step.node.kind().starts_with("jsx_"));
    imports
        .into_iter()
        .filter(|import| !used.contains(import.name.as_str()) && is_one_word(&import.name))
        .filter(|import| !import.name.starts_with('_'))
        .filter(|import| !is_to_be_left_alone(language, text, import.written.clone()))
        // Elements are made by calls to it that nobody writes.
        .filter(|import| !(is_built_of_elements && import.name == "React"))
        .map(|import| {
            let doubt = match language {
                "go" if !import.is_named && !unexplained.is_empty() => {
                    Some(Doubt::MayBeCalled(unexplained.clone()))
                }
                "rust" => Some(Doubt::MayBeATrait),
                _ => None,
            };
            UnusedName {
                name: import.name,
                written: import.written,
                what: Unused::Import {
                    means: import.means,
                    thing_at: import.thing_at,
                    doubt,
                },
            }
        })
        .collect()
}

fn is_an_import(language: &str, kind: &str) -> bool {
    match language {
        "go" | "java" => kind == "import_declaration",
        "python" => matches!(kind, "import_statement" | "import_from_statement"),
        "rust" => kind == "use_declaration",
        _ => is_a_script(language) && kind == "import_statement",
    }
}

fn imports_in<'tree>(
    language: &str,
    path: &str,
    walk: &Walk<'tree, '_>,
    text: &str,
) -> Vec<Import<'tree>> {
    // These hand on what they import.
    let hands_on = match language {
        "python" => path.ends_with("__init__.py") || path.ends_with(".pyi"),
        _ => path.ends_with(".d.ts"),
    };
    if hands_on {
        return Vec::new();
    }
    let mut found = Vec::new();
    for step in &walk.steps {
        if !is_an_import(language, step.node.kind()) {
            continue;
        }
        match language {
            "go" => imported_by_go(step.node, walk, &mut found),
            "java" => found.extend(imported_by_java(step.node, walk)),
            "python" => imported_by_python(step, walk, text, &mut found),
            "rust" => imported_by_rust(step.node, walk, &mut found),
            _ => imported_by_a_script(step.node, walk, &mut found),
        }
    }
    found
}

fn imported_by_go<'tree>(
    declaration: Node<'tree>,
    walk: &Walk<'tree, '_>,
    into: &mut Vec<Import<'tree>>,
) {
    let mut waiting = vec![declaration];
    while let Some(node) = waiting.pop() {
        if node.kind() != "import_spec" {
            let mut cursor = node.walk();
            waiting.extend(node.named_children(&mut cursor));
            continue;
        }
        let Some(path) = node.child_by_field_name("path") else {
            continue;
        };
        let path = walk.text_of(path).trim_matches(['"', '`']);
        let given = node
            .child_by_field_name("name")
            .map(|name| walk.text_of(name));
        // `C` stands for the comment above it.
        if path == "C" || matches!(given, Some("." | "_")) {
            continue;
        }
        let Some(name) = given.or_else(|| go_packages::package_name_of(path)) else {
            continue;
        };
        into.push(Import {
            name: name.to_string(),
            means: path.to_string(),
            thing_at: node.start_byte(),
            node,
            written: node.byte_range(),
            is_named: given.is_some(),
        });
    }
}

fn imported_by_java<'tree>(
    declaration: Node<'tree>,
    walk: &Walk<'tree, '_>,
) -> Option<Import<'tree>> {
    let mut cursor = declaration.walk();
    let mut path = None;
    for child in declaration.named_children(&mut cursor) {
        match child.kind() {
            "asterisk" => return None,
            "scoped_identifier" => path = Some(child),
            _ => {}
        }
    }
    let path = path?;
    let name = path.child_by_field_name("name")?;
    Some(Import {
        name: walk.text_of(name).to_string(),
        means: walk.text_of(path).to_string(),
        thing_at: name.start_byte(),
        node: declaration,
        written: path.byte_range(),
        is_named: true,
    })
}

fn imported_by_python<'tree>(
    step: &Step<'tree>,
    walk: &Walk<'tree, '_>,
    text: &str,
    into: &mut Vec<Import<'tree>>,
) {
    let statement = step.node;
    // `try: import fast` asks whether the module is there.
    if walk.is_inside(step, |around| around.node.kind() == "try_statement") {
        return;
    }
    if is_to_be_left_alone("python", text, statement.byte_range()) {
        return;
    }
    let from = statement
        .child_by_field_name("module_name")
        .map(|module| format!("{}.", walk.text_of(module)))
        .unwrap_or_default();
    let mut cursor = statement.walk();
    for named in statement.children_by_field_name("name", &mut cursor) {
        let (thing, alias) = match named.kind() {
            "aliased_import" => (
                named.child_by_field_name("name"),
                named.child_by_field_name("alias"),
            ),
            _ => (Some(named), None),
        };
        let Some(thing) = thing.map(|thing| walk.text_of(thing)) else {
            continue;
        };
        let alias = alias.map(|alias| walk.text_of(alias));
        // `import shelf as shelf` says that it is for others.
        if alias == Some(thing) {
            continue;
        }
        let bound = match from.is_empty() {
            true => thing.split('.').next().unwrap_or(thing),
            false => thing,
        };
        into.push(Import {
            name: alias.unwrap_or(bound).to_string(),
            means: format!("{from}{thing}"),
            thing_at: named.start_byte(),
            node: named,
            written: named.byte_range(),
            is_named: true,
        });
    }
}

fn imported_by_a_script<'tree>(
    statement: Node<'tree>,
    walk: &Walk<'tree, '_>,
    into: &mut Vec<Import<'tree>>,
) {
    let mut waiting = vec![statement];
    while let Some(node) = waiting.pop() {
        let name = match node.kind() {
            "identifier" => Some(node),
            "namespace_import" | "import_require_clause" => node.named_child(0),
            "import_specifier" => node
                .child_by_field_name("alias")
                .or_else(|| node.child_by_field_name("name")),
            "import_statement" | "import_clause" | "named_imports" => {
                let mut cursor = node.walk();
                waiting.extend(node.named_children(&mut cursor));
                None
            }
            _ => None,
        };
        if let Some(name) = name {
            into.push(Import {
                name: walk.text_of(name).to_string(),
                means: walk.text_of(node).to_string(),
                thing_at: node.start_byte(),
                node,
                written: node.byte_range(),
                is_named: true,
            });
        }
    }
}

fn imported_by_rust<'tree>(
    declaration: Node<'tree>,
    walk: &Walk<'tree, '_>,
    into: &mut Vec<Import<'tree>>,
) {
    let mut cursor = declaration.walk();
    let is_for_others = declaration
        .named_children(&mut cursor)
        .any(|child| child.kind() == "visibility_modifier");
    let mut before = declaration.prev_named_sibling();
    let mut may_stay = is_for_others;
    while let Some(attribute) = before.filter(|before| before.kind() == "attribute_item") {
        let said = walk.text_of(attribute);
        may_stay |= said.contains("unused") || said.contains("macro_use");
        before = attribute.prev_named_sibling();
    }
    if may_stay {
        return;
    }
    let name_in = |path: Node| {
        path.child_by_field_name("name")
            .map_or(path.start_byte(), |name| name.start_byte())
    };
    let mut waiting: Vec<(Node, String, usize)> = declaration
        .child_by_field_name("argument")
        .map(|argument| (argument, String::new(), argument.start_byte()))
        .into_iter()
        .collect();
    while let Some((node, before, module_at)) = waiting.pop() {
        let below = |path: &str| match before.as_str() {
            "" => path.to_string(),
            before => format!("{before}::{path}"),
        };
        let (name, means, thing_at) = match node.kind() {
            "identifier" => (
                walk.text_of(node),
                below(walk.text_of(node)),
                node.start_byte(),
            ),
            "self" => (
                before.rsplit("::").next().unwrap_or_default(),
                before.clone(),
                module_at,
            ),
            "scoped_identifier" => {
                let Some(name) = node.child_by_field_name("name") else {
                    continue;
                };
                (
                    walk.text_of(name),
                    below(walk.text_of(node)),
                    name.start_byte(),
                )
            }
            "use_as_clause" => {
                let (Some(path), Some(alias)) = (
                    node.child_by_field_name("path"),
                    node.child_by_field_name("alias"),
                ) else {
                    continue;
                };
                (
                    walk.text_of(alias),
                    below(walk.text_of(path)),
                    name_in(path),
                )
            }
            "use_list" => {
                let mut cursor = node.walk();
                waiting.extend(
                    node.named_children(&mut cursor)
                        .map(|child| (child, before.clone(), module_at)),
                );
                continue;
            }
            "scoped_use_list" => {
                let path = node.child_by_field_name("path");
                if let Some(list) = node.child_by_field_name("list") {
                    waiting.push((
                        list,
                        path.map_or_else(|| before.clone(), |path| below(walk.text_of(path))),
                        path.map_or(module_at, name_in),
                    ));
                }
                continue;
            }
            _ => continue,
        };
        if name.is_empty() || name == "_" {
            continue;
        }
        into.push(Import {
            name: name.to_string(),
            means,
            thing_at,
            node,
            written: node.byte_range(),
            is_named: true,
        });
    }
}

/// What stands in front of a dot in a Go file and is no variable of a function.
fn qualifiers_in<'text>(walk: &Walk<'_, 'text>, locals: &LocalNames) -> HashSet<&'text str> {
    walk.steps
        .iter()
        .filter_map(|step| {
            let field = match step.node.kind() {
                "selector_expression" => "operand",
                "qualified_type" => "package",
                _ => return None,
            };
            let qualifier = step.node.child_by_field_name(field)?;
            let text = walk.text_of(qualifier);
            let is_a_name = matches!(qualifier.kind(), "identifier" | "package_identifier");
            (is_a_name && locals.meaning_of(text, qualifier.start_byte()) == InScope::NotLocal)
                .then_some(text)
        })
        .collect()
}

fn declared_by_a_go_file<'text>(walk: &Walk<'_, 'text>) -> Vec<&'text str> {
    walk.steps
        .iter()
        .filter(|step| {
            step.field == Some("name")
                && matches!(
                    walk.kind_around(step),
                    "function_declaration" | "var_spec" | "const_spec" | "type_spec" | "type_alias"
                )
                && !walk.is_inside(step, |around| around.node.kind() == "block")
        })
        .map(|step| walk.text_of(step.node))
        .collect()
}

/// Whether the author has told the linters to leave the lines of a range alone.
fn is_to_be_left_alone(language: &str, text: &str, range: Range<usize>) -> bool {
    let before = text.get(..range.start).unwrap_or_default();
    let line_starts_at = before.rfind('\n').map_or(0, |at| at + 1);
    let behind = text.get(range.end..).unwrap_or_default();
    let line_ends_at = range.end + behind.find('\n').unwrap_or(behind.len());
    let lines = text.get(line_starts_at..line_ends_at).unwrap_or_default();
    match language {
        "python" => lines.to_ascii_lowercase().contains("noqa"),
        _ if is_a_script(language) => {
            let above = text.get(..line_starts_at).unwrap_or_default();
            let above = above.trim_end().rsplit('\n').next().unwrap_or_default();
            above.contains("lint-disable-next-line") || lines.contains("lint-disable-line")
        }
        _ => false,
    }
}

/// Whether some `use` line of Rust starts its path with the name, which reads it.
fn starts_a_path(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = text.get(..at).unwrap_or_default();
        let behind = text.get(at + name.len()..).unwrap_or_default();
        behind.starts_with("::")
            && ["use ", "use {"]
                .iter()
                .any(|start| before.ends_with(start))
    })
}

/// The comments and the strings that cannot use a name.
fn said_beside_the_code(language: &str, walk: &Walk) -> impl Iterator<Item = Range<usize>> {
    walk.steps
        .iter()
        .filter(move |step| {
            let text = walk.text_of(step.node);
            match step.node.kind() {
                "comment" | "line_comment" | "block_comment" => {
                    let may_name = match language {
                        "java" => text.starts_with("/**"),
                        "rust" => ["///", "//!", "/**", "/*!"]
                            .iter()
                            .any(|start| text.starts_with(start)),
                        "python" => text.starts_with("# type:"),
                        _ => is_a_script(language) && text.starts_with("/**"),
                    };
                    !may_name
                }
                // A name in one of Rust or Python is one that a macro or an annotation
                // reads.
                "interpreted_string_literal"
                | "raw_string_literal"
                | "rune_literal"
                | "string_literal"
                | "character_literal"
                | "char_literal"
                | "system_lib_string" => language != "rust",
                "string" | "string_fragment" | "jsx_text" => is_a_script(language),
                _ => false,
            }
        })
        .map(|step| step.node.byte_range())
        .collect::<Vec<_>>()
        .into_iter()
}

fn put_in_order(ranges: &mut Vec<Range<usize>>) {
    ranges.sort_by_key(|range| (range.start, range.end));
    ranges.dedup_by(|next, kept| {
        let is_joined = next.start <= kept.end;
        if is_joined {
            kept.end = kept.end.max(next.end);
        }
        is_joined
    });
}

/// Whether [`words_of`] finds every place of the name.
fn is_one_word(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|letter| letter.is_alphanumeric() || matches!(letter, '_' | '$'))
}

/// Where the words are written, but for what is left out and for what is selected from
/// something else, as `width` in `shelf.width`.
fn words_of<'text>(
    language: &str,
    text: &'text str,
    words: &HashSet<&str>,
    left_out: &[Range<usize>],
) -> HashMap<&'text str, Vec<usize>> {
    let is_of_a_word = |letter: char| {
        letter.is_alphanumeric() || letter == '_' || (letter == '$' && is_a_script(language))
    };
    let mut found: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut left_out = left_out.iter().peekable();
    let mut starts_at = None;
    for (at, letter) in text.char_indices().chain([(text.len(), '\n')]) {
        if is_of_a_word(letter) {
            starts_at.get_or_insert(at);
            continue;
        }
        let Some(start) = starts_at.take() else {
            continue;
        };
        let Some(word) = text.get(start..at).filter(|word| words.contains(word)) else {
            continue;
        };
        while left_out.next_if(|range| range.end <= start).is_some() {}
        if left_out.peek().is_some_and(|range| range.start <= start) {
            continue;
        }
        let before = text.get(..start).unwrap_or_default();
        let is_selected =
            before.ends_with("->") || (before.ends_with('.') && !before.ends_with(".."));
        if !is_selected {
            found.entry(word).or_default().push(start);
        }
    }
    found
}

/// The variables of the languages whose scopes are known.
fn unused_in_scopes(
    language: &str,
    walk: &Walk,
    locals: &LocalNames,
    text: &str,
) -> Vec<UnusedName> {
    if language == "rust" && (text.contains("allow(unused") || text.contains("expect(unused")) {
        return Vec::new();
    }
    // Under `#[cfg]` stand variants of one variable, and of those only one is there.
    let has_variants: HashSet<&str> = walk
        .steps
        .iter()
        .filter(|step| {
            language == "rust"
                && step.node.kind() == "identifier"
                && variable_declared_at(language, step, walk)
                    .and_then(|declaration| declaration.prev_named_sibling())
                    .is_some_and(|before| before.kind() == "attribute_item")
        })
        .map(|step| walk.text_of(step.node))
        .collect();
    let leaves: HashMap<usize, &Step> = walk
        .steps
        .iter()
        .filter(|step| step.node.named_child_count() == 0)
        .map(|step| (step.node.start_byte(), step))
        .collect();
    let macros_of_c = MacrosOfC::in_file(language, walk);
    let mut candidates = Vec::new();
    for local in locals.all() {
        let name = text.get(local.declared.clone()).unwrap_or_default();
        if local.is_a_type || local.is_a_member || name.starts_with('_') || !is_one_word(name) {
            continue;
        }
        if has_variants.contains(name) || macros_of_c.may_put_together(name) {
            continue;
        }
        let Some(step) = leaves.get(&local.declared.start) else {
            continue;
        };
        let Some(declaration) = variable_declared_at(language, step, walk) else {
            continue;
        };
        if macros_of_c.may_read_all_around(step, walk) {
            continue;
        }
        let is_never_read = local.written.iter().all(|place| {
            leaves.get(&place.start).is_some_and(|step| {
                variable_declared_at(language, step, walk).is_some()
                    || is_only_given_a_value(language, step, walk)
            })
        });
        if is_never_read {
            candidates.push((name, local, *step, declaration));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    // What the scopes do not account for, as a word in the text of a macro, may be a use.
    let names = candidates.iter().map(|(name, ..)| *name).collect();
    let mut left_out: Vec<_> = said_beside_the_code(language, walk).collect();
    put_in_order(&mut left_out);
    let written = words_of(language, text, &names, &left_out);
    // A macro of C takes the names of the place it is used at, and what one of Rust makes of
    // the names it is given is its own affair: `timer` of `_ = timer => {}` is no pattern.
    let ranges_of = |kind: &str| -> Vec<Range<usize>> {
        walk.steps
            .iter()
            .filter(|step| step.node.kind() == kind)
            .map(|step| step.node.byte_range())
            .collect()
    };
    let (macros, given_to_macros) = (ranges_of("preproc_arg"), ranges_of("token_tree"));
    candidates
        .into_iter()
        .filter(|(name, local, ..)| {
            !written.get(name).into_iter().flatten().any(|at| {
                macros.iter().any(|over| over.contains(at))
                    || local.seen_over.contains(at)
                        && (locals.meaning_of(name, *at) == InScope::NotLocal
                            || given_to_macros.iter().any(|over| over.contains(at)))
            })
        })
        .map(|(name, local, step, declaration)| {
            let without_it = (local.written.len() == 1)
                .then(|| without_the_variable(language, step, declaration, walk, locals, text))
                .flatten();
            UnusedName {
                name: name.to_string(),
                written: local.declared.clone(),
                what: Unused::Variable { without_it },
            }
        })
        .collect()
}

/// What the macros of a C or C++ file can do with the names around them.
#[derive(Default)]
struct MacrosOfC {
    /// The functions, by where they start, with a statement that is a macro of another file.
    /// It can read any name of the place it stands at.
    unclear: HashSet<usize>,
    /// The words on both sides of a `##`.
    parts: HashSet<String>,
}

impl MacrosOfC {
    fn in_file(language: &str, walk: &Walk) -> Self {
        let mut found = Self::default();
        if !matches!(language, "c" | "cpp") {
            return found;
        }
        let mut defined = HashSet::new();
        for step in &walk.steps {
            match step.node.kind() {
                "preproc_def" | "preproc_function_def" => {
                    let name = step.node.child_by_field_name("name");
                    defined.extend(name.map(|name| walk.text_of(name)));
                }
                "preproc_arg" => {
                    let is_of_a_word = |letter: char| letter.is_alphanumeric() || letter == '_';
                    let pieces: Vec<&str> = walk.text_of(step.node).split("##").collect();
                    for pair in pieces.windows(2) {
                        let [before, behind] = pair else {
                            continue;
                        };
                        let before = before.trim_end();
                        let kept = before.trim_end_matches(is_of_a_word).len();
                        let behind = behind.trim_start();
                        let rest = behind.trim_start_matches(is_of_a_word).len();
                        found.parts.extend(
                            [before.get(kept..), behind.get(..behind.len() - rest)]
                                .into_iter()
                                .flatten()
                                .filter(|part| !part.is_empty())
                                .map(str::to_string),
                        );
                    }
                }
                _ => {}
            }
        }
        for step in &walk.steps {
            if step.node.kind() != "function_definition" {
                continue;
            }
            let Some(body) = step.node.child_by_field_name("body") else {
                continue;
            };
            let mut has_a_statement = false;
            let mut cursor = body.walk();
            let mut waiting: Vec<Node> = body.named_children(&mut cursor).collect();
            let mut is_unclear = false;
            while let Some(node) = waiting.pop() {
                let called = match node.kind() {
                    "expression_statement" => node
                        .named_child(0)
                        .filter(|child| child.kind() == "call_expression")
                        .and_then(|call| call.child_by_field_name("function")),
                    _ => None,
                };
                let name = called
                    .map(|called| walk.text_of(called))
                    .unwrap_or_default();
                let is_a_macro = !name.is_empty()
                    && name.chars().all(|letter| {
                        letter == '_' || letter.is_numeric() || letter.is_uppercase()
                    });
                is_unclear |= is_a_macro && !defined.contains(name);
                has_a_statement |= node.kind().ends_with("_statement");
                let mut cursor = node.walk();
                waiting.extend(node.named_children(&mut cursor));
            }
            // `STRUCT(shelf) { int width; };` reads as a function that does nothing.
            if is_unclear || !has_a_statement {
                found.unclear.insert(step.node.start_byte());
            }
        }
        found
    }

    fn may_put_together(&self, name: &str) -> bool {
        self.parts
            .iter()
            .any(|part| name.starts_with(part.as_str()) || name.ends_with(part.as_str()))
    }

    fn may_read_all_around(&self, step: &Step, walk: &Walk) -> bool {
        !self.unclear.is_empty()
            && walk.is_inside(step, |around| {
                around.node.kind() == "function_definition"
                    && self.unclear.contains(&around.node.start_byte())
            })
    }
}

/// The statement that declares the variable whose name stands at `step`, where it is one to
/// be told of. A parameter is what others expect of a function, and is not.
fn variable_declared_at<'tree>(
    language: &str,
    step: &Step<'tree>,
    walk: &Walk<'tree, '_>,
) -> Option<Node<'tree>> {
    let around = walk.parent_of(step);
    match language {
        "go" => {
            if around.node.kind() == "var_spec" && step.field == Some("name") {
                return Some(around.node);
            }
            let statement = walk.parent_of(around);
            let is_on_the_left = around.node.kind() == "expression_list"
                && match statement.node.kind() {
                    "short_var_declaration" => around.field == Some("left"),
                    "range_clause" | "receive_statement" => {
                        around.field == Some("left") && has_token(statement.node, ":=")
                    }
                    "type_switch_statement" => around.field == Some("alias"),
                    _ => false,
                };
            is_on_the_left.then_some(statement.node)
        }
        "java" => {
            let statement = walk.parent_of(around);
            let is_declared = around.node.kind() == "variable_declarator"
                && step.field == Some("name")
                && statement.node.kind() == "local_variable_declaration";
            let name = walk.text_of(step.node);
            let is_called_unused = name.starts_with("ignore") || name.starts_with("unused");
            if !is_declared || is_called_unused {
                return None;
            }
            let is_warned_of = |around: &Step| {
                let mut cursor = around.node.walk();
                let modifiers = around
                    .node
                    .named_children(&mut cursor)
                    .find(|child| child.kind() == "modifiers");
                modifiers.is_some_and(|said| walk.text_of(said).contains("\"unused\""))
            };
            let is_left_alone = is_warned_of(statement) || walk.is_inside(statement, is_warned_of);
            (!is_left_alone).then_some(statement.node)
        }
        "rust" => {
            let mut pattern = step;
            loop {
                let around = walk.parent_of(pattern);
                match around.node.kind() {
                    "let_declaration" => {
                        return (pattern.field == Some("pattern")).then_some(around.node);
                    }
                    "mut_pattern" | "tuple_pattern" => pattern = around,
                    _ => return None,
                }
            }
        }
        _ => variable_of_c_declared_at(language, step, walk),
    }
}

fn variable_of_c_declared_at<'tree>(
    language: &str,
    step: &Step<'tree>,
    walk: &Walk<'tree, '_>,
) -> Option<Node<'tree>> {
    let mut declarator = step;
    let mut is_a_pointer = false;
    let statement = loop {
        let around = walk.parent_of(declarator);
        match around.node.kind() {
            "declaration" => break around,
            "init_declarator"
            | "pointer_declarator"
            | "array_declarator"
            | "parenthesized_declarator"
                if declarator.field != Some("value") && declarator.field != Some("size") =>
            {
                is_a_pointer |= around.node.kind() == "pointer_declarator";
                declarator = around;
            }
            _ => return None,
        }
    };
    let said = walk.text_of(statement.node);
    // The attribute says that it is there for its own sake, or for what runs at its end.
    if said.contains("__attribute__") || said.contains("[[") {
        return None;
    }
    let mut cursor = statement.node.walk();
    let has_another_purpose = statement
        .node
        .named_children(&mut cursor)
        .any(|child| matches!(walk.text_of(child), "extern" | "volatile"));
    if has_another_purpose {
        return None;
    }
    if language == "cpp" && !is_a_pointer {
        // An object of any other type may do its work where it is made and where it ends.
        let kind = statement.node.child_by_field_name("type")?.kind();
        if !matches!(kind, "primitive_type" | "sized_type_specifier") {
            return None;
        }
    }
    let mut function = None;
    let mut around = statement;
    while around.parent != 0 {
        around = walk.parent_of(around);
        match around.node.kind() {
            "function_definition" => function = Some(around.node),
            // Of `#if` and `#else` only one is there, and so is what reads the variable.
            kind if kind.starts_with("preproc_") && function.is_none() => return None,
            _ => {}
        }
    }
    function
        .is_some_and(|function| !function.has_error())
        .then_some(statement.node)
}

/// `x` of `x = 1`, where nothing is made of the value besides.
fn is_only_given_a_value(language: &str, step: &Step, walk: &Walk) -> bool {
    if language == "go" {
        let around = walk.parent_of(step);
        let statement = walk.parent_of(around);
        return around.node.kind() == "expression_list"
            && around.field == Some("left")
            && match statement.node.kind() {
                "assignment_statement" => has_token(statement.node, "="),
                "range_clause" | "receive_statement" => true,
                _ => false,
            };
    }
    let around = walk.parent_of(step);
    around.node.kind() == "assignment_expression"
        && step.field == Some("left")
        && has_token(around.node, "=")
        && walk.kind_around(around) == "expression_statement"
}

fn has_token(node: Node, token: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| !child.is_named() && child.kind() == token)
}

/// The variables that the functions of a Python file assign to and never read.
fn unused_in_python(walk: &Walk, text: &str) -> Vec<UnusedName> {
    let mut given: HashMap<(usize, &str), Vec<&Step>> = HashMap::new();
    for step in &walk.steps {
        if step.node.kind() != "identifier" {
            continue;
        }
        let around = walk.parent_of(step);
        let is_given = match around.node.kind() {
            "assignment" => {
                step.field == Some("left")
                    && walk.kind_around(around) == "expression_statement"
                    && around.node.child_by_field_name("right").is_some()
            }
            "as_pattern_target" => true,
            _ => false,
        };
        let name = walk.text_of(step.node);
        if !is_given || name.starts_with('_') || !is_one_word(name) {
            continue;
        }
        let mut function = around;
        while function.parent != 0
            && !matches!(
                function.node.kind(),
                "function_definition" | "class_definition" | "lambda"
            )
        {
            function = walk.parent_of(function);
        }
        if function.node.kind() == "function_definition" {
            given
                .entry((function.node.id(), name))
                .or_default()
                .push(step);
        }
    }
    if given.is_empty() {
        return Vec::new();
    }
    let functions: HashMap<usize, Range<usize>> = walk
        .steps
        .iter()
        .filter(|step| step.node.kind() == "function_definition")
        .map(|step| (step.node.id(), step.node.byte_range()))
        .collect();
    // These read a variable without its name.
    const READ_ANY: [&str; 4] = ["locals", "vars", "eval", "exec"];
    let words = given
        .keys()
        .map(|(_, name)| *name)
        .chain(READ_ANY)
        .collect();
    let mut left_out: Vec<_> = said_beside_the_code("python", walk).collect();
    put_in_order(&mut left_out);
    let written = words_of("python", text, &words, &left_out);
    let mut unused = Vec::new();
    for ((function, name), steps) in given {
        let Some(over) = functions.get(&function) else {
            continue;
        };
        let written_in = |word: &str| {
            let places = written.get(word).into_iter().flatten();
            places.filter(|at| over.contains(at)).count()
        };
        if written_in(name) != steps.len() || READ_ANY.iter().any(|word| written_in(word) > 0) {
            continue;
        }
        for step in &steps {
            let statement = walk.parent_of(walk.parent_of(step)).node;
            let said_at = match statement.kind() {
                "expression_statement" => statement.byte_range(),
                _ => step.node.byte_range(),
            };
            if is_to_be_left_alone("python", text, said_at) {
                continue;
            }
            unused.push(UnusedName {
                name: name.to_string(),
                written: step.node.byte_range(),
                what: Unused::Variable {
                    without_it: without_the_name_in_python(step, walk, text),
                },
            });
        }
    }
    unused
}

fn without_the_name_in_python(step: &Step, walk: &Walk, text: &str) -> Option<Vec<Edit>> {
    let around = walk.parent_of(step);
    if around.node.kind() == "as_pattern_target" {
        let pattern = walk.parent_of(around).node;
        let thing = pattern.named_child(0)?;
        return Some(vec![(thing.end_byte()..pattern.end_byte(), String::new())]);
    }
    let statement = walk.parent_of(around);
    let value = around.node.child_by_field_name("right")?;
    let block = walk.parent_of(statement).node;
    if is_harmless("python", value, walk) && block.kind() == "block" {
        let mut cursor = block.walk();
        let statements = block
            .named_children(&mut cursor)
            .filter(|child| child.kind() != "comment")
            .count();
        if statements == 1 {
            return Some(vec![(statement.node.byte_range(), "pass".to_string())]);
        }
    }
    without_the_statement("python", statement.node, value, walk, text)
}

/// The variables of a script that are not read in the block they are declared in.
fn unused_in_a_script(
    language: &str,
    walk: &Walk,
    locals: &LocalNames,
    text: &str,
) -> Vec<UnusedName> {
    let is_a_module = walk
        .steps
        .iter()
        .any(|step| matches!(step.node.kind(), "import_statement" | "export_statement"));
    let mut declared = Vec::new();
    for step in &walk.steps {
        let declarator = walk.parent_of(step);
        let is_a_name = step.node.kind() == "identifier"
            && declarator.node.kind() == "variable_declarator"
            && step.field == Some("name");
        let name = walk.text_of(step.node);
        if !is_a_name || name.starts_with('_') || !is_one_word(name) {
            continue;
        }
        let statement = walk.parent_of(declarator);
        let is_seen_in_its_block = statement.node.kind() == "lexical_declaration";
        let outside = walk.kind_around(statement);
        if matches!(outside, "export_statement" | "ambient_declaration") {
            continue;
        }
        let mut scope = walk.parent_of(statement);
        let is_of_the_file = loop {
            let ends = match scope.node.kind() {
                "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "generator_function"
                | "generator_function_declaration" => true,
                "statement_block" | "for_statement" | "for_in_statement" | "switch_body" => {
                    is_seen_in_its_block
                }
                _ => false,
            };
            let is_the_root = scope.node.parent().is_none();
            if ends || is_the_root {
                break is_the_root;
            }
            scope = walk.parent_of(scope);
        };
        if is_of_the_file && !is_a_module {
            continue;
        }
        declared.push((step, statement, scope.node.byte_range()));
    }
    if declared.is_empty() {
        return Vec::new();
    }
    // It reads a variable without its name.
    const EVAL: &str = "eval";
    let words = declared
        .iter()
        .map(|(step, ..)| walk.text_of(step.node))
        .chain([EVAL])
        .collect();
    let mut left_out: Vec<_> = said_beside_the_code(language, walk).collect();
    put_in_order(&mut left_out);
    let written = words_of(language, text, &words, &left_out);
    let only_given: HashSet<usize> = walk
        .steps
        .iter()
        .filter(|step| {
            step.node.kind() == "identifier" && is_only_given_a_value(language, step, walk)
        })
        .map(|step| step.node.start_byte())
        .collect();
    declared
        .into_iter()
        .filter_map(|(step, statement, scope)| {
            let name = walk.text_of(step.node);
            let at = step.node.start_byte();
            let places: Vec<usize> = written
                .get(name)?
                .iter()
                .copied()
                .filter(|place| scope.contains(place))
                .collect();
            let is_never_read = places
                .iter()
                .all(|place| *place == at || only_given.contains(place));
            let may_be_read = written
                .get(EVAL)
                .is_some_and(|places| places.iter().any(|place| scope.contains(place)));
            let is_left_alone = || is_to_be_left_alone(language, text, statement.node.byte_range());
            if !is_never_read || may_be_read || is_left_alone() {
                return None;
            }
            let without_it = (places.len() == 1)
                .then(|| without_the_variable(language, step, statement.node, walk, locals, text))
                .flatten();
            Some(UnusedName {
                name: name.to_string(),
                written: step.node.byte_range(),
                what: Unused::Variable { without_it },
            })
        })
        .collect()
}

fn without_the_variable(
    language: &str,
    step: &Step,
    statement: Node,
    walk: &Walk,
    locals: &LocalNames,
    text: &str,
) -> Option<Vec<Edit>> {
    if language == "go" {
        return without_the_go_variable(step, statement, walk, locals, text);
    }
    if language == "rust" {
        let mut pattern = step;
        while walk.kind_around(pattern) == "mut_pattern" {
            pattern = walk.parent_of(pattern);
        }
        let mut renamed = pattern.node.byte_range();
        let mut cursor = statement.walk();
        let mutable = statement
            .named_children(&mut cursor)
            .find(|child| child.kind() == "mutable_specifier");
        if let Some(mutable) = mutable.filter(|_| pattern.field == Some("pattern")) {
            renamed.start = mutable.start_byte();
        }
        let is_all_of_it = pattern.field == Some("pattern");
        let value = statement.child_by_field_name("value");
        if is_all_of_it && value.is_none_or(|value| is_harmless(language, value, walk)) {
            return Some(vec![(
                whole_lines(text, statement.byte_range()),
                String::new(),
            )]);
        }
        // What a value does when it is dropped goes on being done at the end of the block.
        let name = format!("_{}", walk.text_of(step.node));
        let is_free = !text.contains(name.as_str());
        return is_free.then(|| vec![(renamed, name)]);
    }
    let block = statement.parent()?;
    if !matches!(
        block.kind(),
        "block"
            | "constructor_body"
            | "switch_block_statement_group"
            | "compound_statement"
            | "statement_block"
            | "program"
    ) {
        return None;
    }
    let mut cursor = statement.walk();
    let mut declarators = statement
        .named_children(&mut cursor)
        .filter(|child| child.kind().ends_with("declarator") || child.kind() == "identifier");
    let declarator = declarators.next()?;
    if declarators.next().is_some() {
        return None;
    }
    match declarator.child_by_field_name("value") {
        None => Some(vec![(
            whole_lines(text, statement.byte_range()),
            String::new(),
        )]),
        Some(value) => without_the_statement(language, statement, value, walk, text),
    }
}

fn without_the_go_variable(
    step: &Step,
    statement: Node,
    walk: &Walk,
    locals: &LocalNames,
    text: &str,
) -> Option<Vec<Edit>> {
    let blank = || (step.node.byte_range(), "_".to_string());
    let gone = |range: Range<usize>| {
        let lines = whole_lines(text, range.clone());
        match lines == range {
            true => vec![(with_its_separator(text, range), String::new())],
            false => vec![(lines, String::new())],
        }
    };
    if statement.kind() == "var_spec" {
        let mut cursor = statement.walk();
        let names = statement
            .children_by_field_name("name", &mut cursor)
            .count();
        let value = statement.child_by_field_name("value");
        let group = statement.parent()?;
        let is_harmless = value.is_none_or(|value| is_harmless("go", value, walk));
        return Some(match names == 1 && is_harmless {
            true if group.kind() == "var_declaration" && !has_token(group, "(") => {
                gone(group.byte_range())
            }
            true if group.named_child_count() > 1 => gone(statement.byte_range()),
            _ => vec![blank()],
        });
    }
    if statement.kind() == "type_switch_statement" {
        let alias = statement.child_by_field_name("alias")?;
        let value = statement.child_by_field_name("value")?;
        return Some(vec![(
            alias.start_byte()..value.start_byte(),
            String::new(),
        )]);
    }
    let left = statement.child_by_field_name("left")?;
    let right = statement.child_by_field_name("right")?;
    let between = text.get(left.end_byte()..right.start_byte())?;
    let mut cursor = left.walk();
    let names: Vec<Node> = left.named_children(&mut cursor).collect();
    match statement.kind() {
        "receive_statement" if names.len() == 1 => {
            Some(vec![(left.start_byte()..right.start_byte(), String::new())])
        }
        "range_clause" if names.len() == 1 => {
            // `for range shelves` counts without a name.
            let from = left.end_byte() + between.find("range")?;
            Some(vec![(left.start_byte()..from, String::new())])
        }
        "range_clause" if names.last() == Some(&step.node) => {
            let before = names.get(names.len().checked_sub(2)?)?;
            Some(vec![(
                before.end_byte()..step.node.end_byte(),
                String::new(),
            )])
        }
        "short_var_declaration" => {
            // `for i := 0; ; {}` has no place for anything else.
            if statement.parent()?.kind() == "for_clause" {
                return None;
            }
            if names.len() == 1 && is_harmless("go", right, walk) {
                return Some(gone(statement.byte_range()));
            }
            let is_new = |name: &Node| {
                let meant = locals.meaning_of(walk.text_of(*name), name.start_byte());
                matches!(meant, InScope::Local(local) if local.declared.start == name.start_byte())
            };
            let mut others = names.iter().filter(|name| **name != step.node);
            let mut edits = vec![blank()];
            if !others.any(is_new) {
                let sign = left.end_byte() + between.find(":=")?;
                edits.push((sign..sign + 2, "=".to_string()));
            }
            Some(edits)
        }
        _ => Some(vec![blank()]),
    }
}

/// Takes `x = ` from in front of a value that does something, and the whole statement
/// around one that does not.
fn without_the_statement(
    language: &str,
    statement: Node,
    value: Node,
    walk: &Walk,
    text: &str,
) -> Option<Vec<Edit>> {
    if is_harmless(language, value, walk) {
        let range = statement.byte_range();
        let lines = whole_lines(text, range.clone());
        let range = match lines == range && language == "python" {
            true => with_its_separator(text, range),
            false => lines,
        };
        return Some(vec![(range, String::new())]);
    }
    let called = match value.kind() {
        "await" | "await_expression" => value.named_child(0)?,
        _ => value,
    };
    let can_stand_alone = matches!(
        called.kind(),
        "call"
            | "call_expression"
            | "method_invocation"
            | "object_creation_expression"
            | "new_expression"
    ) && walk.text_of(value).starts_with(char::is_alphabetic);
    can_stand_alone.then(|| vec![(statement.start_byte()..value.start_byte(), String::new())])
}

/// One of the statements that share a line, with the semicolon that parts it from the next
/// or from the last.
fn with_its_separator(text: &str, range: Range<usize>) -> Range<usize> {
    let before = text.get(..range.start).unwrap_or_default();
    let behind = text.get(range.end..).unwrap_or_default();
    let is_blank = |letter: char| matches!(letter, ' ' | '\t');
    if let Some(rest) = behind.trim_start_matches(is_blank).strip_prefix(';') {
        return range.start..text.len() - rest.trim_start_matches(is_blank).len();
    }
    match before.trim_end_matches(is_blank).strip_suffix(';') {
        Some(rest) => rest.len()..range.end,
        None => range,
    }
}

/// Whether nothing is lost with a value that nobody reads.
fn is_harmless(language: &str, value: Node, walk: &Walk) -> bool {
    let mut waiting = vec![value];
    while let Some(node) = waiting.pop() {
        match node.kind() {
            // Rust drops what is moved into a variable at the end of the block.
            "identifier" | "field_expression" | "closure_expression" | "scoped_identifier"
                if language == "rust" =>
            {
                return false;
            }
            // What is read from an object may be worked out there and then.
            "attribute" | "member_expression" => return false,
            // One of a type that does something when it is dropped.
            "struct_expression" => return false,
            // What is written inside of these runs when they are called, but for what
            // Python gives a parameter that is left out.
            "lambda" => {
                waiting.extend(node.child_by_field_name("parameters"));
                continue;
            }
            "func_literal" | "lambda_expression" | "arrow_function" | "function_expression" => {
                continue;
            }
            "unary_expression" | "pointer_expression" => {
                if walk.text_of(node).starts_with(['*', '<', '+', '-'])
                    && !walk.text_of(node).get(1..).is_some_and(|rest| {
                        rest.trim_start()
                            .starts_with(|letter: char| letter.is_ascii_digit())
                    })
                {
                    return false;
                }
            }
            kind if [
                "call",
                "invocation",
                "creation",
                "new_expression",
                "await",
                "yield",
                "assignment",
                "update",
                "named_expression",
                "try_expression",
                "index",
                "subscript",
                "array_access",
                "comprehension",
                "generator",
                "type_assertion",
                "statement_expression",
                "block",
                "substitution",
                "interpolation",
            ]
            .iter()
            .any(|acts| kind.contains(acts)) =>
            {
                return false;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        waiting.extend(node.named_children(&mut cursor));
    }
    true
}

/// The lines of a range with the break behind them, where nothing else stands on them. Of
/// two blank lines that would meet, one goes as well.
fn whole_lines(text: &str, range: Range<usize>) -> Range<usize> {
    let lines = full_lines(text, range.clone());
    match lines == range {
        true => range,
        false => without_a_second_blank_line(text, lines),
    }
}

fn without_a_second_blank_line(text: &str, lines: Range<usize>) -> Range<usize> {
    let above = text.get(..lines.start).unwrap_or_default();
    let below = text.get(lines.end..).unwrap_or_default();
    let next = below.split_inclusive('\n').next().unwrap_or_default();
    let is_next_blank = next.ends_with('\n') && next.trim().is_empty();
    let is_last_blank = above.strip_suffix('\n').is_some_and(|above| {
        above
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .trim()
            .is_empty()
    });
    if is_next_blank && (is_last_blank || above.is_empty()) {
        return lines.start..lines.end + next.len();
    }
    lines
}

/// What takes imports out of a text: those written where `is_out` says so.
pub fn without_imports(
    language: &str,
    path: &str,
    text: &str,
    is_out: impl Fn(&Range<usize>) -> bool,
) -> Result<Vec<Edit>> {
    let tree = parsed(language, text)?;
    let walk = Walk::over(tree.root_node(), text.as_bytes());
    let out: HashSet<usize> = imports_in(language, path, &walk, text)
        .into_iter()
        .filter(|import| is_out(&import.written))
        .map(|import| import.node.id())
        .collect();
    let mut edits = Vec::new();
    let mut lines: Vec<(Range<usize>, Node)> = Vec::new();
    for step in &walk.steps {
        if is_an_import(language, step.node.kind()) && take_out(step.node, &out, text, &mut edits) {
            // Whatever is said of a line of Rust above it goes with it.
            let mut from = step.node;
            while let Some(attribute) = from
                .prev_named_sibling()
                .filter(|before| before.kind() == "attribute_item")
            {
                from = attribute;
            }
            let whole = from.start_byte()..step.node.end_byte();
            lines.push((whole, walk.parent_of(step).node));
        }
    }
    // Python has no block without a statement in it.
    let mut kept_open = HashSet::new();
    lines.retain(|(statement, block)| {
        let is_emptied = block.kind() == "block" && {
            let mut cursor = block.walk();
            let mut statements = block
                .named_children(&mut cursor)
                .filter(|child| child.kind() != "comment");
            statements.all(|statement| {
                is_an_import(language, statement.kind())
                    && take_out(statement, &out, text, &mut Vec::new())
            })
        };
        if is_emptied && kept_open.insert(block.id()) {
            edits.push((statement.clone(), "pass".to_string()));
            return false;
        }
        true
    });
    let mut whole: Vec<Range<usize>> = lines
        .into_iter()
        .map(|(statement, _)| {
            let lines = full_lines(text, statement.clone());
            match lines == statement {
                true => with_its_separator(text, statement),
                false => lines,
            }
        })
        .collect();
    whole.sort_by_key(|range| range.start);
    whole.dedup_by(|next, kept| {
        let is_joined = next.start <= kept.end;
        if is_joined {
            kept.end = kept.end.max(next.end);
        }
        is_joined
    });
    edits.extend(
        whole
            .into_iter()
            .map(|lines| (without_a_second_blank_line(text, lines), String::new())),
    );
    edits.sort_by_key(|(range, _)| range.start);
    Ok(edits)
}

fn full_lines(text: &str, range: Range<usize>) -> Range<usize> {
    let before = text.get(..range.start).unwrap_or_default();
    let behind = text.get(range.end..).unwrap_or_default();
    let starts_at = before.rfind('\n').map_or(0, |at| at + 1);
    let ends_at = behind
        .find('\n')
        .map_or(text.len(), |at| range.end + at + 1);
    let is_blank = |part: Option<&str>| part.is_none_or(|part| part.trim().is_empty());
    match is_blank(text.get(starts_at..range.start)) && is_blank(text.get(range.end..ends_at)) {
        true => starts_at..ends_at,
        false => range,
    }
}

/// The edits that take what is out from inside of an import, or nothing but the word that
/// all of it is.
fn take_out(node: Node, out: &HashSet<usize>, text: &str, edits: &mut Vec<Edit>) -> bool {
    if out.contains(&node.id()) {
        return true;
    }
    let mut cursor = node.walk();
    let parts: Vec<Node> = match node.kind() {
        "import_spec_list" | "named_imports" | "import_clause" | "use_list" => node
            .named_children(&mut cursor)
            .filter(|child| !child.kind().contains("comment"))
            .collect(),
        "scoped_use_list" => node.child_by_field_name("list").into_iter().collect(),
        "use_declaration" => node.child_by_field_name("argument").into_iter().collect(),
        "import_from_statement" => node.children_by_field_name("name", &mut cursor).collect(),
        "import_statement" | "import_declaration" => node
            .children(&mut cursor)
            .filter(|child| {
                matches!(
                    child.kind(),
                    "import_spec"
                        | "import_spec_list"
                        | "import_clause"
                        | "import_require_clause"
                        | "dotted_name"
                        | "aliased_import"
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut inside = Vec::new();
    let gone: Vec<bool> = parts
        .iter()
        .map(|part| take_out(*part, out, text, &mut inside))
        .collect();
    if !parts.is_empty() && gone.iter().all(|gone| *gone) {
        return true;
    }
    edits.extend(inside);
    let is_by_lines = node.kind() == "import_spec_list";
    let mut at = 0;
    while at < parts.len() {
        if !gone.get(at).copied().unwrap_or_default() {
            at += 1;
            continue;
        }
        let first = at;
        while gone.get(at).copied().unwrap_or_default() {
            at += 1;
        }
        let (Some(from), Some(last)) = (parts.get(first), parts.get(at - 1)) else {
            break;
        };
        let range = if is_by_lines {
            let lines = full_lines(text, from.start_byte()..last.end_byte());
            let lines = without_a_second_blank_line(text, lines);
            with_the_blank_line_above_the_end(text, lines)
        } else if let Some(next) = parts.get(at) {
            from.start_byte()..next.start_byte()
        } else if let Some(before) = first.checked_sub(1).and_then(|at| parts.get(at)) {
            before.end_byte()..last.end_byte()
        } else {
            from.start_byte()..last.end_byte()
        };
        edits.push((range, String::new()));
    }
    false
}

/// A group of Go imports that is gone leaves no blank line in front of the bracket.
fn with_the_blank_line_above_the_end(text: &str, lines: Range<usize>) -> Range<usize> {
    let above = text.get(..lines.start).unwrap_or_default();
    let below = text.get(lines.end..).unwrap_or_default();
    match above.ends_with("\n\n") && below.starts_with(')') {
        true => lines.start - 1..lines.end,
        false => lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text without its marks, and what stands between them.
    fn unmarked(marked: &str) -> (String, Vec<(usize, String)>) {
        let mut text = String::new();
        let mut found = Vec::new();
        let mut opened = None;
        for letter in marked.chars() {
            match letter {
                '«' => opened = Some(text.len()),
                '»' => {
                    let from = opened.take().expect("an opened mark");
                    found.push((from, text[from..].to_string()));
                }
                _ => text.push(letter),
            }
        }
        (text, found)
    }

    fn found_in(language: &str, path: &str, text: &str) -> Vec<UnusedName> {
        in_text(language, path, text)
            .expect("the grammar is there")
            .expect("the text parses")
    }

    fn with(text: &str, edits: &[Edit]) -> String {
        let mut text = text.to_string();
        for (range, instead) in edits.iter().rev() {
            text.replace_range(range.clone(), instead);
        }
        text
    }

    #[track_caller]
    fn check(language: &str, path: &str, marked: &str) {
        let (text, expected) = unmarked(marked);
        let found: Vec<(usize, String)> = found_in(language, path, &text)
            .into_iter()
            .map(|unused| (unused.written.start, text[unused.written].to_string()))
            .collect();
        assert_eq!(found, expected, "{language}: {text}");
    }

    #[test]
    fn imports_that_nothing_uses_are_found() {
        for (language, path, marked) in [
            (
                "go",
                "till.go",
                "package till\n\nimport (\n\t\"fmt\"\n\t«\"os\"»\n\t«str \"strings\"»\n\t_ \"embed\"\n\t. \"math\"\n\t\"gopkg.in/yaml.v3\"\n)\n\n// os.Exit\nfunc open(url string) { fmt.Println(url.x, \"os.Args\", yaml.Node{os: 1}) }\n",
            ),
            (
                // A variable hides the package.
                "go",
                "till.go",
                "package till\n\nimport «\"net/url\"»\n\nfunc open(url Link) string { return url.Host }\n",
            ),
            (
                "go",
                "till.go",
                "package till\n\nimport \"net/url\"\n\nfunc open() { url := url.Parse(1); use(url) }\n",
            ),
            (
                "java",
                "Till.java",
                "package shop;\n\nimport java.util.List;\nimport «java.util.Map»;\nimport java.util.Set;\nimport java.io.*;\nimport static shop.Shelf.LIMIT;\nimport static «shop.Shelf.WIDE»;\n\n/** See {@link Set}. */\nclass Till {\n    // Map\n    List<String> all = of(LIMIT, \"Map\", one.WIDE);\n}\n",
            ),
            (
                "python",
                "till.py",
                "from __future__ import annotations\nimport «os.path»\nimport sys, «json as js»\nfrom shop import «Shelf», Till, Row as Row\nfrom shop import Bin  # noqa: F401\nfrom shop import Lamp\nfrom shop import *\n\ntry:\n    import fast\nexcept ImportError:\n    pass\n\n\ndef open(till: \"Lamp\"):\n    # os.path\n    sys.exit(Till.Shelf)\n",
            ),
            ("python", "shop/__init__.py", "from shop.till import Till\n"),
            (
                "python",
                "till.py",
                "from shop import (  # NOQA\n    Shelf,\n    Row,\n)\nfrom shop import Till as _Till\n",
            ),
            (
                "typescript",
                "till.d.ts",
                "import { a } from './a';\nlet b: number;\n",
            ),
            (
                "tsx",
                "till.tsx",
                "import React, { useState, «useMemo», type Props } from 'react';\nimport «* as path» from 'path';\nimport './till.css';\nimport { a as b, «c as d» } from './shelf';\n\nexport function Till(props: Props) {\n    const [open] = useState(b);\n    return <div>{open} useMemo</div>;\n}\n",
            ),
            (
                "typescript",
                "till.ts",
                "import «Shelf» from './shelf';\nimport { Row } from './row';\n\n/** @see Row */\nexport const till = { 'Shelf': one.Shelf };\n",
            ),
            (
                "rust",
                "till.rs",
                "use std::collections::{HashMap, «HashSet», hash_map::{«self», Entry}};\nuse std::fmt::Write as _;\nuse «std::io::Read»;\nuse shelf::row;\nuse row::Lamp;\npub use shelf::Bin;\nuse shelf::*;\n#[allow(unused_imports)]\nuse shelf::Kept;\n\nfn open(all: HashMap<Entry, Lamp>) {}\n",
            ),
        ] {
            check(language, path, marked);
        }
    }

    #[test]
    fn what_the_text_does_not_settle_is_said() {
        let doubts = |language: &str, text: &str| -> Vec<Option<Doubt>> {
            found_in(language, "a", text)
                .into_iter()
                .map(|unused| match unused.what {
                    Unused::Import { doubt, .. } => doubt,
                    Unused::Variable { .. } => panic!("no variable is there"),
                })
                .collect()
        };
        // Nothing in the file could be the package, whatever it is called.
        assert_eq!(
            doubts(
                "go",
                "package a\n\nimport \"example.com/odd\"\n\nvar one = two\n\nfunc f() { one.Go() }\n"
            ),
            [None]
        );
        assert_eq!(
            doubts(
                "go",
                "package a\n\nimport \"example.com/odd\"\n\nfunc f() { even.Go(); odds.Go() }\n"
            ),
            [Some(Doubt::MayBeCalled(vec![
                "even".to_string(),
                "odds".to_string()
            ]))]
        );
        assert_eq!(
            doubts("rust", "use shelf::Sweep;\n"),
            [Some(Doubt::MayBeATrait)]
        );
    }

    #[test]
    fn variables_that_nothing_reads_are_found() {
        for (language, marked) in [
            (
                "go",
                "package a\n\nvar kept = 1\n\nfunc f(unread int) (result int) {\n\t«a» := 1\n\t«b», err := g()\n\tuse(err)\n\tfor «i», row := range rows {\n\t\tuse(row)\n\t\tb = 2\n\t}\n\tvar «c» int\n\tc = 3\n\tconst d = 4\n\t_ = 5\n\te := 6\n\te++\n\tselect {\n\tcase «got» := <-ch:\n\t}\n\tswitch «v» := x.(type) {\n\tcase int:\n\t}\n\treturn\n}\n",
            ),
            (
                // One name of two variables, and a word that is not a use.
                "go",
                "package a\n\nfunc f() {\n\t«x» := 1\n\tfunc() {\n\t\tx := 2\n\t\tuse(x, s.x)\n\t}()\n}\n",
            ),
            (
                "java",
                "class Till {\n    int field;\n    void open(int unread) {\n        int «a» = 1;\n        int b = 2, «c» = 3;\n        use(b);\n        for (int i = 0; i < 3; i++) {}\n        for (String one : all) {}\n        try (Shelf shelf = open()) {} catch (Error e) {}\n        String «d»;\n        d = \"d\";\n        int e; use(e = 1);\n        Runnable run = () -> { int «f» = 1; };\n        run.run();\n    }\n}\n",
            ),
            (
                "c",
                "#define SHOW() printf(\"%d\", shown)\nint f(int unread) {\n    int «a» = 1;\n    struct shelf *«b» = open();\n    int c; (void)c;\n    int shown = 2;\n    char «list»[10];\n    volatile int e = 3;\n    __attribute__((unused)) int g = 4;\n    int h(int);\n    list2[0] = 1;\n    SHOW();\n    return 0;\n}\n",
            ),
            (
                "cpp",
                "void f() {\n    int «a» = 1;\n    std::lock_guard<std::mutex> lock(m);\n    Shelf *«b» = open();\n    auto c = open();\n    Shelf shelf;\n    [[maybe_unused]] int d = 1;\n    int e = 2;\n    [&] { use(e); }();\n}\n",
            ),
            (
                "rust",
                "fn f(unread: u8) {\n    let «a» = 1;\n    let _b = 2;\n    let mut «c» = 3;\n    c = 4;\n    let shown = 5;\n    println!(\"{shown}\");\n    let (d, «e») = g();\n    let k = 6;\n    vec![k; 0..d];\n    if let Some(x) = h() {}\n    let i = 7;\n    drop(|| i);\n}\n",
            ),
            (
                "c",
                "#define JOIN(i) row_##i\nSTRUCT(shelf) { int width; };\nint f(void) {\n    int row_1 = 1;\n    JOIN(1) = 2;\n#if WIDE\n    int loop = 1;\n#endif\n    int «a» = 1;\n    return 0;\n}\nint g(void) {\n    int next = 1;\n    READ_NEXT();\n    return 0;\n}\n",
            ),
            (
                "java",
                "class Till {\n    void open() {\n        boolean ignored = file.delete();\n        @SuppressWarnings(\"unused\") int a = 1;\n    }\n    @SuppressWarnings({\"unused\"})\n    void shut() { int b = 1; }\n    void run() { int «c» = 1; }\n}\n",
            ),
            (
                "python",
                "def f():\n    a = 1  # NOQA\n    b = \"\".join(  # noqa: F841\n        [\"x\"]\n    )\n    «c» = 1\n",
            ),
            (
                "typescript",
                "export function f() {\n    // eslint-disable-next-line no-unused-vars\n    const a = 1;\n    const b = 1; // eslint-disable-line\n    const «c» = 1;\n}\n",
            ),
            (
                "rust",
                "#![allow(unused_variables)]\nfn f() { let a = 1; }\n",
            ),
            (
                "rust",
                "fn f() {\n    let is_wide = false;\n    #[cfg(windows)]\n    let is_wide = true;\n    g(is_wide);\n    let mut timer = h();\n    select_biased! {\n        _ = timer => {}\n    }\n}\n",
            ),
            (
                "python",
                "top = 1\n\n\ndef f(unread):\n    «a» = 1\n    b = 2\n    print(b)\n    c, d = g()\n    with open(1) as «file»:\n        pass\n    try:\n        pass\n    except Error as «error»:\n        pass\n    for i in g():\n        pass\n    global top\n    top = 2\n    e = 3\n    print(f\"{e}\")\n    h = 4\n\n    def inner():\n        return h\n\n    «i2»: int = 5\n    self.a = 6\n    _g = 7\n",
            ),
            (
                "python",
                "def f():\n    a = 1\n    return \"{a}\".format(**locals())\n",
            ),
            (
                "typescript",
                "import { g } from './g';\n\nconst «top» = 1;\nexport const kept = 2;\n\nexport function f(unread: number) {\n    const «a» = 1;\n    let «b» = 2;\n    b = 3;\n    const c = 4;\n    g({ c });\n    const { d, e } = g();\n    const rest = [1];\n    g(...rest);\n    if (d) {\n        const «c» = 5;\n    }\n    const text = `a`;\n    g(`${text}`);\n}\n",
            ),
            (
                "javascript",
                "var shown = 1;\nfunction f() { var «a» = 1; }\n",
            ),
        ] {
            check(language, "a", marked);
        }
    }

    #[test]
    fn a_text_that_does_not_parse_is_not_told_of() {
        for (language, text) in [
            (
                "go",
                "package a\n\nimport \"fmt\"\n\nfunc f() { a := (1 }\n",
            ),
            ("python", "import os\n\ndef f(:\n"),
        ] {
            assert_eq!(in_text(language, "a", text).expect("the grammar"), None);
        }
        // Of C, only the function that does not is left out.
        check(
            "c",
            "a.c",
            "int f(void) { int a = ; }\nint g(void) { int «b» = 1; return 0; }\n",
        );
    }

    #[test]
    fn a_variable_is_taken_out_with_what_it_does_kept() {
        for (language, before, after) in [
            ("go", "\ta := 1\n\tuse()\n", "\tuse()\n"),
            ("go", "\ta := open()\n", "\t_ = open()\n"),
            (
                "go",
                "\ta, err := open()\n\tuse(err)\n",
                "\t_, err := open()\n\tuse(err)\n",
            ),
            (
                "go",
                "\tfor i, a := range all {\n\t\tuse(i)\n\t}\n",
                "\tfor i := range all {\n\t\tuse(i)\n\t}\n",
            ),
            (
                "go",
                "\tfor a, i := range all {\n\t\tuse(i)\n\t}\n",
                "\tfor _, i := range all {\n\t\tuse(i)\n\t}\n",
            ),
            (
                "go",
                "\tfor a := range all {\n\t}\n",
                "\tfor range all {\n\t}\n",
            ),
            ("go", "\tvar a int\n\tuse()\n", "\tuse()\n"),
            ("go", "\tvar a = open()\n", "\tvar _ = open()\n"),
            (
                "go",
                "\tvar (\n\t\ta = 1\n\t\tb = 2\n\t)\n\tuse(b)\n",
                "\tvar (\n\t\tb = 2\n\t)\n\tuse(b)\n",
            ),
            (
                "go",
                "\tb := 1\n\ta, b := 1, 2\n\tuse(b)\n",
                "\tb := 1\n\t_, b = 1, 2\n\tuse(b)\n",
            ),
            ("go", "\ta := 1; use()\n", "\tuse()\n"),
            ("go", "\tif a := 1; use() {\n\t}\n", "\tif use() {\n\t}\n"),
            ("go", "\tfor a := 0; ; {\n\t}\n", ""),
            (
                "go",
                "\tswitch a := one.(type) {\n\t}\n",
                "\tswitch one.(type) {\n\t}\n",
            ),
            (
                "go",
                "\tselect {\n\tcase a := <-ch:\n\t}\n",
                "\tselect {\n\tcase <-ch:\n\t}\n",
            ),
            (
                "java",
                "        int a = 1;\n        use();\n",
                "        use();\n",
            ),
            ("java", "        int a = open();\n", "        open();\n"),
            (
                "java",
                "        Shelf a = new Shelf();\n",
                "        new Shelf();\n",
            ),
            ("java", "        int a = 1 + open();\n", ""),
            ("java", "        int a = 1, b = 2;\n        use(b);\n", ""),
            ("c", "    int a = 1;\n    use();\n", "    use();\n"),
            ("c", "    int *a = open();\n", "    open();\n"),
            ("cpp", "    int a = all[0];\n", ""),
            ("rust", "    let a = 1;\n    open();\n", "    open();\n"),
            (
                "rust",
                "    let mut a = lock();\n",
                "    let _a = lock();\n",
            ),
            (
                "rust",
                "    let (a, b) = both();\n    open(b);\n",
                "    let (_a, b) = both();\n    open(b);\n",
            ),
            ("python", "    a = 1\n    use()\n", "    use()\n"),
            ("python", "    a = 1\n", "    pass\n"),
            ("python", "    a = open()\n", "    open()\n"),
            ("python", "    a = await open()\n", "    await open()\n"),
            ("python", "    a = 1 + open()\n", ""),
            ("python", "    a = one.two\n", ""),
            ("python", "    a = lambda one=open(): one\n", ""),
            (
                "python",
                "    a = lambda one=1: open()\n    use()\n",
                "    use()\n",
            ),
            (
                "rust",
                "    let a = Guard { at: 1 };\n",
                "    let _a = Guard { at: 1 };\n",
            ),
            ("python", "    a = 1; use()\n", "    use()\n"),
            ("python", "    # why\n    a = 1\n", "    # why\n    pass\n"),
            (
                "python",
                "    with open() as a:\n        pass\n",
                "    with open():\n        pass\n",
            ),
            (
                "typescript",
                "    const a = 1;\n    use();\n",
                "    use();\n",
            ),
            (
                "typescript",
                "    const a = await open();\n",
                "    await open();\n",
            ),
            (
                "typescript",
                "    const a = () => open();\n    use();\n",
                "    use();\n",
            ),
        ] {
            let (head, tail) = match language {
                "go" => ("package p\n\nfunc f() {\n", "}\n"),
                "java" => ("class P {\n    void f() {\n", "    }\n}\n"),
                "c" | "cpp" => ("void f(void) {\n", "    done();\n}\n"),
                "rust" => ("fn f() {\n", "}\n"),
                "python" => ("async def f():\n", ""),
                _ => ("async function f() {\n", "}\n"),
            };
            let text = format!("{head}{before}{tail}");
            let found = found_in(language, "a", &text);
            let [unused] = found.as_slice() else {
                panic!("{language}: {found:?} in {text}");
            };
            let Unused::Variable { without_it } = &unused.what else {
                panic!("{language}: an import in {text}");
            };
            let written = without_it
                .as_ref()
                .map(|edits| with(&text, edits))
                .unwrap_or_default();
            let expected = match after {
                "" => String::new(),
                after => format!("{head}{after}{tail}"),
            };
            assert_eq!(written, expected, "{language}: {text}");
        }
    }

    #[test]
    fn imports_are_taken_out() {
        for (language, before, after) in [
            (
                "go",
                "package a\n\nimport \"os\"\n\nfunc f() {}\n",
                "package a\n\nfunc f() {}\n",
            ),
            (
                "go",
                "package a\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\n\t\"example.com/b\"\n)\n\nfunc f() { fmt.Println() }\n",
                "package a\n\nimport (\n\t\"fmt\"\n)\n\nfunc f() { fmt.Println() }\n",
            ),
            (
                "go",
                "package a\n\nimport (\n\t\"os\"\n\t_ \"embed\"\n)\n",
                "package a\n\nimport (\n\t_ \"embed\"\n)\n",
            ),
            (
                "java",
                "package a;\n\nimport b.One;\nimport b.Two;\nimport b.Three;\n\nclass A { Two two; }\n",
                "package a;\n\nimport b.Two;\n\nclass A { Two two; }\n",
            ),
            (
                "java",
                "package a;\n\nimport b.One;\nimport b.Two;\n\nclass A {}\n",
                "package a;\n\nclass A {}\n",
            ),
            (
                "python",
                "import os, sys\nfrom a import (\n    One,\n    Two,\n    Three,\n)\n\nsys.exit(Two)\n",
                "import sys\nfrom a import (\n    Two,\n)\n\nsys.exit(Two)\n",
            ),
            (
                "python",
                "if checking:\n    import os\n    from a import One, Two\n\nprint(1)\n",
                "if checking:\n    pass\n\nprint(1)\n",
            ),
            (
                "typescript",
                "import A, { b, c } from './a';\nimport D, { e } from './d';\nimport { g } from './g';\n\nf(c, D);\n",
                "import { c } from './a';\nimport D from './d';\n\nf(c, D);\n",
            ),
            (
                "rust",
                "use a::{b, c::{d, e}, f};\nuse g::h;\n\nfn i() { f(e) }\n",
                "use a::{c::{e}, f};\n\nfn i() { f(e) }\n",
            ),
        ] {
            let unused = found_in(language, "a", before);
            let edits = without_imports(language, "a", before, |written| {
                unused.iter().any(|unused| unused.written == *written)
            })
            .expect("the grammar is there");
            assert_eq!(with(before, &edits), after, "{language}");
        }
    }

    /// Code that compiles has none in Go, and next to none elsewhere. Run with
    /// `UNUSED_NAMES_IN` set to directories, separated by colons.
    #[test]
    #[ignore = "reads the directories it is given"]
    fn nothing_is_found_in_code_that_compiles() {
        let directories = std::env::var("UNUSED_NAMES_IN").expect("the directories to read");
        let by_suffix = languages::by_suffix();
        let mut waiting: Vec<std::path::PathBuf> = directories.split(':').map(Into::into).collect();
        let mut told: HashMap<String, [usize; 4]> = HashMap::new();
        while let Some(path) = waiting.pop() {
            if path.is_dir() {
                let entries = std::fs::read_dir(&path).into_iter().flatten().flatten();
                waiting.extend(entries.map(|entry| entry.path()));
                continue;
            }
            let name = path.to_string_lossy().into_owned();
            let Some(language) =
                languages::of_file(&name, &by_suffix).filter(|language| are_told_for(language))
            else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let counted = told.entry(language.to_string()).or_default();
            counted[0] += 1;
            let Some(found) = in_text(language, &name, &text).expect("the grammar is there") else {
                counted[1] += 1;
                continue;
            };
            for unused in found {
                let line = text[..unused.written.start].matches('\n').count() + 1;
                match &unused.what {
                    Unused::Import { doubt: Some(_), .. } => continue,
                    Unused::Import { means, .. } => {
                        counted[2] += 1;
                        println!("import {name}:{line} {means}");
                    }
                    Unused::Variable { .. } => {
                        counted[3] += 1;
                        println!("variable {name}:{line} {}", unused.name);
                    }
                }
            }
        }
        for (language, [files, broken, imports, variables]) in told {
            println!(
                "{language}: {files} files, {broken} do not parse, {imports} imports, {variables} variables"
            );
        }
    }
}
