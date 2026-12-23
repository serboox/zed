use std::collections::{HashMap, HashSet};

use anyhow::Result;
use streaming_iterator::StreamingIterator as _;

use crate::languages::{self, Readable};
use crate::per_language;
use crate::written_types;

/// One definition, as the index records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// Relative to the project root, forward slashes.
    pub path: String,
    /// What the definition is called. An `impl` block has two names -- the trait
    /// and the type -- and carries both, in the order the query captured them,
    /// because either is what somebody would search for.
    pub name: String,
    /// The grammar's own name for the node, `function_item` or `struct_item` and
    /// so on. Taken from the grammar rather than worked out from the keywords
    /// beside it: the grammar cannot be wrong about what it parsed.
    pub kind: String,
    /// One-based, as a reader counts lines.
    pub line: u32,
    pub language: String,
    pub standing: Standing,
    /// The type a declaration is a member of, by its last name: `Widget` both
    /// for a method declared inside a C++ class and for the `ns::Widget::draw`
    /// that gives it a body. It is what pairs the two, and what keeps one type's
    /// method apart from another's of the same name. In C++ a namespace is one
    /// as well.
    pub owner: Option<String>,
    pub signature: Signature,
}

/// What a declaration says about itself besides its name, as far as it takes to
/// follow `one.two().three`. Only a store holds it: a
/// [`crate::symbols::Catalogue`] answers without.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signature {
    /// The type a field has, a function returns or an alias stands for, as it
    /// is written there. `None` where there is none, and where it is a type
    /// parameter or left to be inferred.
    pub gives: Option<String>,
    /// What a Go method takes and gives, all of it, which is what tells the
    /// types that satisfy an interface. `None` where the text does not say.
    pub of_a_go_method: Option<String>,
    /// How many arguments a Java or a C++ function takes, which is most of what
    /// tells its overloads apart.
    pub takes: Option<Takes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Takes {
    pub least: u16,
    /// `None` where there is no end to them.
    pub most: Option<u16>,
}

impl Takes {
    pub fn can_be_given(&self, arguments: usize) -> bool {
        usize::from(self.least) <= arguments
            && self.most.is_none_or(|most| arguments <= usize::from(most))
    }
}

/// The kind of a definition that is a whole file, as the module a Rust
/// `mod shelf;` announces is.
pub const A_WHOLE_FILE: &str = "source_file";

/// Whether a declaration is the thing itself, or only speaks of a thing that is
/// declared in full somewhere else.
///
/// The outline of one file wants all of them. The question "how many things of
/// this name does the project hold" does not: counting a prototype beside its
/// body, or `impl Thing` beside `Thing`, makes a name that means one thing look
/// ambiguous.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Standing {
    /// The declaration itself.
    #[default]
    Defines,
    /// Says the thing exists and leaves the body to another declaration. It is
    /// the place to go only where that body is not in the project.
    Announces(Announced),
    /// Adds to a declaration, or is a part of it, under that declaration's own
    /// name: an `impl` block, a constructor.
    Attaches,
}

/// What an announcement announces, which decides what may stand for it: a
/// variable is not the body of a prototype that happens to share its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Announced {
    Type,
    Function,
    /// A function announced inside its class.
    Method,
    /// A static data member, whose storage is written outside the class.
    Value,
}

/// The definitions in one file, found by running the language's outline query
/// over its parse tree.
///
/// The query is the one the editor already ships and already uses to draw the
/// outline of a file, so what the index finds is by construction what the editor
/// shows -- there is no second opinion about what a definition is.
pub fn in_file(
    path: &str,
    contents: &[u8],
    language: &Readable,
    parser: &mut tree_sitter::Parser,
) -> Result<Vec<Definition>> {
    parser.set_language(&language.grammar)?;
    Ok(match languages::parsed(parser, &language.name, contents) {
        Some(tree) => in_tree(path, contents, language, &tree),
        None => Vec::new(),
    })
}

/// The same for a file somebody has already parsed.
pub(crate) fn in_tree(
    path: &str,
    contents: &[u8],
    language: &Readable,
    tree: &tree_sitter::Tree,
) -> Vec<Definition> {
    let item = capture_named(&language.outline, "item");
    let name = capture_named(&language.outline, "name");
    let (Some(item), Some(name)) = (item, name) else {
        // A query with no `item` or no `name` describes something other than
        // definitions; it is not a failure, there is simply nothing to record.
        return Vec::new();
    };

    let mut found = Vec::new();
    let mut python_scopes = Vec::new();
    let mut named_at: HashSet<usize> = HashSet::new();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(&language.outline, tree.root_node(), contents);
    while let Some(matched) = matches.next() {
        let Some(defined) = matched
            .captures()
            .iter()
            .find(|capture| capture.index == item)
            .map(|capture| capture.node)
        else {
            // The outline query also matches comments and attributes so the
            // editor can attach them to what follows. They define nothing.
            continue;
        };
        // Some languages' outline queries also yield captures that are not
        // declarations at all -- an object literal's entries, a `let` nested in
        // a function, a test runner's wrapper -- because the editor wants them
        // in its outline. An index of definitions does not.
        if !per_language::is_declaration(&language.name, defined) {
            continue;
        }
        let named: Vec<&str> = matched
            .captures()
            .iter()
            .filter(|capture| capture.index == name)
            .filter_map(|capture| {
                per_language::the_declared_name(&language.name, capture.node)
                    .utf8_text(contents)
                    .ok()
            })
            .collect();
        let Some(first) = matched
            .captures()
            .iter()
            .find(|capture| capture.index == name)
            .map(|capture| capture.node)
        else {
            continue;
        };
        if named.is_empty() {
            continue;
        }
        named_at.insert(per_language::the_declared_name(&language.name, first).start_byte());
        if language.name == "python" {
            python_scopes.push(per_language::python_scope_of(defined));
        }
        found.push(declared(
            path,
            named.join(" "),
            &language.name,
            defined,
            first,
            contents,
        ));
    }
    attach_what_is_assigned_again(&mut found, &python_scopes);
    for (defined, captured) in
        per_language::declared_beside_the_outline(&language.name, tree.root_node())
    {
        let name = per_language::the_declared_name(&language.name, captured);
        if let Ok(text) = name.utf8_text(contents)
            && !text.is_empty()
            && named_at.insert(name.start_byte())
        {
            found.push(declared(
                path,
                text.to_string(),
                &language.name,
                defined,
                captured,
                contents,
            ));
        }
    }
    for (name, line) in per_language::rust_macros_the_grammar_cannot_read(&language.name, contents)
    {
        found.push(Definition {
            path: path.to_string(),
            name,
            kind: "macro_definition".to_string(),
            line,
            language: language.name.clone(),
            standing: Standing::Defines,
            owner: None,
            signature: Signature::default(),
        });
    }

    // What the query cannot reach. A macro body is opaque to the grammar, so
    // the names a macro declares are invisible to any query over the tree --
    // and on this project they were most of what the index was missing.
    let mut walking = vec![tree.root_node()];
    while let Some(node) = walking.pop() {
        for (name, line) in per_language::names_a_macro_declares(&language.name, node, contents) {
            found.push(Definition {
                path: path.to_string(),
                name,
                // What the macro really writes out. The kind is what the
                // editor draws an icon from, so it has to be the kind of the
                // thing that ends up in the crate, not of the macro that
                // wrote it.
                kind: "struct_item".to_string(),
                line,
                language: language.name.clone(),
                standing: Standing::Defines,
                owner: None,
                signature: Signature::default(),
            });
        }
        for at in 0..node.named_child_count() as u32 {
            if let Some(child) = node.named_child(at) {
                walking.push(child);
            }
        }
    }
    found
}

/// Leaves one declaration to a name a scope of Python binds several times: its
/// `class` or `def` where it has one, and what is assigned first where not.
///
/// `scopes` holds the scope of every one in `found`.
fn attach_what_is_assigned_again(found: &mut [Definition], scopes: &[usize]) {
    let is_assigned =
        |one: &Definition| per_language::is_declared_as_a_local_is(&one.language, &one.kind);
    let mut declares: HashMap<(usize, String), usize> = HashMap::new();
    for (at, (one, scope)) in found.iter().zip(scopes).enumerate() {
        let kept = declares.entry((*scope, one.name.clone())).or_insert(at);
        if !is_assigned(one) && found.get(*kept).is_some_and(is_assigned) {
            *kept = at;
        }
    }
    for (at, (one, scope)) in found.iter_mut().zip(scopes).enumerate() {
        if is_assigned(one) && declares.get(&(*scope, one.name.clone())) != Some(&at) {
            one.standing = Standing::Attaches;
        }
    }
}

fn declared(
    path: &str,
    name: String,
    language: &str,
    defined: tree_sitter::Node,
    captured: tree_sitter::Node,
    contents: &[u8],
) -> Definition {
    let owner = per_language::owner_of(language, defined, captured, contents);
    Definition {
        path: path.to_string(),
        name,
        kind: defined.kind().to_string(),
        line: defined.start_position().row as u32 + 1,
        language: language.to_string(),
        standing: per_language::standing(language, defined, captured, owner.as_deref(), contents),
        owner,
        signature: written_types::signature_of(language, defined, captured, contents),
    }
}

/// The index of a capture by name, or `None` where the query has no such
/// capture.
fn capture_named(query: &tree_sitter::Query, name: &str) -> Option<u32> {
    query
        .capture_names()
        .iter()
        .position(|capture| *capture == name)
        .map(|at| at as u32)
}

/// The kind of a declaration in the words of its reader. The grammars, whose names the
/// index keeps, say `const_spec`, `function_item` and `class_specifier`.
pub fn kind_in_words(kind: &str) -> String {
    const ENDINGS: &[&str] = &[
        "_item",
        "_spec",
        "_elem",
        "_specifier",
        "_statement",
        "_definition",
        "_declaration",
        "_declarator",
    ];
    let word = ENDINGS
        .iter()
        .find_map(|ending| kind.strip_suffix(ending))
        .unwrap_or(kind);
    match word {
        "const" => "constant".to_string(),
        "var" => "variable".to_string(),
        "mod" => "module".to_string(),
        "preproc_def" | "preproc_function_def" => "macro".to_string(),
        "field_identifier" => "field".to_string(),
        word => word.replace('_', " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages;

    #[test]
    fn a_kind_is_told_in_words() {
        for (kind, words) in [
            ("const_spec", "constant"),
            ("function_item", "function"),
            ("function_declaration", "function"),
            ("class_specifier", "class"),
            ("method_elem", "method"),
            ("abstract_class_declaration", "abstract class"),
            ("type_alias_statement", "type alias"),
            ("mod_item", "module"),
            ("enumerator", "enumerator"),
        ] {
            assert_eq!(kind_in_words(kind), words);
        }
    }

    fn language_named(name: &str) -> Readable {
        let (readable, _) = languages::readable();
        readable
            .into_iter()
            .find(|language| language.name == name)
            .expect("one of the languages the editor ships")
    }

    fn found_in(source: &str) -> Vec<Definition> {
        found_in_language("rust", "src/one.rs", source)
    }

    fn found_in_language(language: &str, path: &str, source: &str) -> Vec<Definition> {
        let mut parser = tree_sitter::Parser::new();
        in_file(
            path,
            source.as_bytes(),
            &language_named(language),
            &mut parser,
        )
        .expect("the file parses")
    }

    /// Every declaration of `name`, by its line, its standing and its owner.
    fn declared_as<'a>(
        found: &'a [Definition],
        name: &str,
    ) -> Vec<(u32, Standing, Option<&'a str>)> {
        found
            .iter()
            .filter(|one| one.name == name)
            .map(|one| (one.line, one.standing, one.owner.as_deref()))
            .collect()
    }

    #[test]
    fn a_definition_is_recorded_with_its_name_its_kind_and_its_line() {
        let found = found_in(
            "// a comment, which defines nothing\n\
             pub struct Thing {\n    field: u32,\n}\n\
             \n\
             pub fn work() {}\n",
        );
        let named: Vec<(&str, &str, u32)> = found
            .iter()
            .map(|one| (one.name.as_str(), one.kind.as_str(), one.line))
            .collect();
        assert!(
            named.contains(&("Thing", "struct_item", 2)),
            "the struct on line two: {named:?}"
        );
        assert!(
            named.contains(&("work", "function_item", 6)),
            "the function on line six: {named:?}"
        );
        assert!(
            !named.iter().any(|(name, _, _)| name.contains("comment")),
            "a comment defines nothing: {named:?}"
        );
    }

    /// The kind comes from the grammar, so it is the grammar's own word for the
    /// node and cannot disagree with what was parsed.
    #[test]
    fn every_kind_the_query_yields_is_a_node_the_grammar_names() {
        let found = found_in(
            "pub struct A;\n\
             pub enum B { One }\n\
             pub trait C {}\n\
             impl C for A {}\n\
             pub fn d() {}\n\
             pub const E: u32 = 1;\n\
             mod f {}\n\
             pub type G = A;\n\
             macro_rules! h { () => {} }\n",
        );
        let kinds: Vec<&str> = found.iter().map(|one| one.kind.as_str()).collect();
        for expected in [
            "struct_item",
            "enum_item",
            "trait_item",
            "impl_item",
            "function_item",
            "const_item",
            "mod_item",
            "type_item",
        ] {
            assert!(
                kinds.contains(&expected),
                "{expected} missing from {kinds:?}"
            );
        }
        assert!(
            found.iter().all(|one| !one.kind.is_empty()),
            "every definition has the grammar's own name for its node"
        );
    }

    #[test]
    fn what_a_python_file_and_its_classes_assign_is_declared_once_a_scope() {
        let found = found_in_language(
            "python",
            "shop/shelves.py",
            "LIMIT = 1\nLIMIT = 2\nname: str\ntype Shelves = list[Shelf]\nsweep = None\n\n\n\
             @cached\ndef sweep():\n    LIMIT = 3\n\n\n\
             class Shelf:\n    LIMIT = 4\n    LIMIT = 5\n\n    def sell(self):\n        count = 6\n\n\n\
             shelf.count = 7\n",
        );
        assert_eq!(
            declared_as(&found, "LIMIT"),
            vec![
                (1, Standing::Defines, None),
                (2, Standing::Attaches, None),
                (14, Standing::Defines, Some("Shelf")),
                (15, Standing::Attaches, Some("Shelf")),
            ]
        );
        assert_eq!(
            declared_as(&found, "sweep"),
            vec![(5, Standing::Attaches, None), (9, Standing::Defines, None),]
        );
        assert_eq!(
            declared_as(&found, "sell"),
            vec![(17, Standing::Defines, Some("Shelf"))]
        );
        assert_eq!(declared_as(&found, "name").len(), 1);
        assert_eq!(declared_as(&found, "Shelves").len(), 1);
        assert_eq!(declared_as(&found, "count"), vec![], "neither is declared");
    }

    /// An `impl` block is captured with two names, the trait and the type, and
    /// somebody searching would type either.
    #[test]
    fn an_impl_block_keeps_both_of_the_names_it_was_captured_with() {
        let found = found_in("pub struct Thing;\ntrait Doable {}\nimpl Doable for Thing {}\n");
        let block = found
            .iter()
            .find(|one| one.kind == "impl_item")
            .expect("the impl block");
        assert!(
            block.name.contains("Doable") && block.name.contains("Thing"),
            "both names, so either finds it: {:?}",
            block.name
        );
    }

    #[test]
    fn a_file_that_defines_nothing_yields_nothing_rather_than_failing() {
        assert!(found_in("").is_empty());
        assert!(found_in("// only a comment\n").is_empty());
    }

    /// A file caught mid-edit yields nothing at all -- not "as much as
    /// survived". Measured, not assumed: an unterminated struct is recovered as
    /// an error node, and the outline query does not match it, so the whole file
    /// contributes no definitions until it parses again.
    ///
    /// That is the right behaviour for an index of what is on disk, and it is a
    /// limitation worth naming: a file left unparseable on disk is a file the
    /// index has nothing about, rather than one it has half of.
    #[test]
    fn a_file_caught_mid_edit_contributes_nothing_until_it_parses_again() {
        let half_typed = found_in("pub struct Half {\npub fn work(");
        assert!(
            half_typed.is_empty(),
            "measured behaviour is nothing at all; found {:?}",
            half_typed
                .iter()
                .map(|one| (one.name.as_str(), one.kind.as_str()))
                .collect::<Vec<_>>()
        );

        // And the moment it parses, everything in it is there.
        let finished = found_in("pub struct Half {}\npub fn work() {}\n");
        assert_eq!(finished.len(), 2, "{finished:?}");
    }

    /// A macro body is opaque to the grammar, so nothing a query does can find
    /// what a macro declares. Measured against rust-analyzer on this project,
    /// that was ninety-five per cent of everything the index missed, and one
    /// macro was nearly half of it -- so that one is expanded by hand.
    #[test]
    fn the_names_an_actions_macro_declares_are_found_though_the_query_cannot_see_them() {
        let found = found_in(
            "actions!(\n\
             \x20   feedback,\n\
             \x20   [\n\
             \x20       /// Opens the repository.\n\
             \x20       OpenRepo,\n\
             \x20       #[action(deprecated)]\n\
             \x20       CopyDiagnostics\n\
             \x20   ]\n\
             );\n",
        );
        let named: Vec<(&str, &str, u32)> = found
            .iter()
            .map(|one| (one.name.as_str(), one.kind.as_str(), one.line))
            .collect();
        assert!(
            named.contains(&("OpenRepo", "struct_item", 5)),
            "the first action, on its own line: {named:?}"
        );
        assert!(
            named.contains(&("CopyDiagnostics", "struct_item", 7)),
            "and the second, past a doc comment and an attribute: {named:?}"
        );
        assert!(
            !named.iter().any(|(name, _, _)| *name == "feedback"),
            "the namespace is not a declaration: {named:?}"
        );
        assert!(
            !named.iter().any(|(name, _, _)| *name == "action"),
            "nor is anything inside an attribute: {named:?}"
        );
    }

    /// The short form, with no namespace, declares the same things.
    #[test]
    fn an_actions_macro_without_a_namespace_declares_its_names_too() {
        let found = found_in("actions!([Save, SaveAll]);\n");
        let named: Vec<&str> = found.iter().map(|one| one.name.as_str()).collect();
        assert!(
            named.contains(&"Save") && named.contains(&"SaveAll"),
            "{named:?}"
        );
    }

    /// Two more of the same kind, whose declared name is an argument rather
    /// than a list. Their first argument is the protocol method, a string, so
    /// the name is the first identifier the call holds -- and the types after
    /// it are not names this declares.
    #[test]
    fn a_request_or_notification_macro_declares_the_name_it_is_given() {
        let found = found_in(
            "request!(\"initialize\", Initialize, InitializeParams, InitializeResponse);\n\
             notification!(\"notifications/progress\", Progress, ProgressParams);\n",
        );
        let named: Vec<(&str, u32)> = found
            .iter()
            .map(|one| (one.name.as_str(), one.line))
            .collect();
        assert!(named.contains(&("Initialize", 1)), "{named:?}");
        assert!(named.contains(&("Progress", 2)), "{named:?}");
        assert!(
            !named.iter().any(|(name, _)| name.ends_with("Params")),
            "a parameter type is named, not declared, here: {named:?}"
        );
    }

    /// A macro this does not know declares nothing, rather than guessing.
    #[test]
    fn a_macro_that_is_not_recognised_contributes_nothing() {
        let found = found_in("write_bindings!(host, [Thing, Other]);\n");
        assert!(
            found.is_empty(),
            "an unrecognised macro is left alone: {:?}",
            found
                .iter()
                .map(|one| one.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_impl_block_attaches_to_the_type_it_names() {
        let found = found_in("pub struct Thing;\nimpl Thing {\n    pub fn work(&self) {}\n}\n");
        assert_eq!(
            declared_as(&found, "Thing"),
            vec![(1, Standing::Defines, None), (2, Standing::Attaches, None)]
        );
    }

    #[test]
    fn a_java_constructor_attaches_to_its_class() {
        let found = found_in_language(
            "java",
            "Shelf.java",
            "class Shelf {\n    Shelf() {}\n    void sweep() {}\n}\n",
        );
        assert_eq!(
            declared_as(&found, "Shelf"),
            vec![
                (1, Standing::Defines, None),
                (2, Standing::Attaches, Some("Shelf")),
            ]
        );
        assert_eq!(
            declared_as(&found, "sweep"),
            vec![(3, Standing::Defines, Some("Shelf"))]
        );
    }

    #[test]
    fn a_c_prototype_announces_and_the_body_defines() {
        let found = found_in_language(
            "c",
            "shelf.c",
            "int sweep(int given);\nint *held(void);\nint sweep(int given) { return given; }\n",
        );
        assert_eq!(
            declared_as(&found, "sweep"),
            vec![
                (1, Standing::Announces(Announced::Function), None),
                (3, Standing::Defines, None),
            ]
        );
        assert_eq!(
            declared_as(&found, "held"),
            vec![(2, Standing::Announces(Announced::Function), None)],
            "a pointer returned does not make it anything but a prototype"
        );
    }

    /// The outline query asks for no body, so every `struct shelf *` in a
    /// signature is a match of it.
    #[test]
    fn a_c_struct_is_declared_where_it_is_written_out_and_not_where_it_is_used() {
        let found = found_in_language(
            "c",
            "shelf.c",
            "struct shelf;\n\
             struct shelf { int depth; };\n\
             int sweep(struct shelf *given) { struct shelf held = *given; return held.depth; }\n\
             typedef struct shelf shelf;\n",
        );
        assert_eq!(
            declared_as(&found, "shelf"),
            vec![
                (1, Standing::Announces(Announced::Type), None),
                (2, Standing::Defines, None),
                (4, Standing::Announces(Announced::Type), None),
            ]
        );
    }

    #[test]
    fn a_cpp_method_written_outside_its_class_is_found_by_its_own_name() {
        let found = found_in_language(
            "cpp",
            "shelf.cpp",
            "namespace shop {\n\
             class Shelf {\n\
             \x20   Shelf(int depth);\n\
             \x20   void sweep();\n\
             \x20   static int counted;\n\
             };\n\
             }\n\
             shop::Shelf::Shelf(int depth) {}\n\
             void shop::Shelf::sweep() {}\n\
             int shop::Shelf::counted = 0;\n\
             template <typename T> void Box<T>::open() {}\n",
        );
        assert_eq!(
            declared_as(&found, "sweep"),
            vec![
                (4, Standing::Announces(Announced::Method), Some("Shelf")),
                (9, Standing::Defines, Some("Shelf")),
            ]
        );
        assert_eq!(
            declared_as(&found, "Shelf"),
            vec![
                (2, Standing::Defines, Some("shop")),
                (3, Standing::Attaches, Some("Shelf")),
                (8, Standing::Attaches, Some("Shelf")),
            ],
            "a constructor is a part of the class it shares its name with"
        );
        assert_eq!(
            declared_as(&found, "counted"),
            vec![
                (5, Standing::Announces(Announced::Value), Some("Shelf")),
                (10, Standing::Defines, Some("Shelf")),
            ]
        );
        assert_eq!(
            declared_as(&found, "open"),
            vec![(11, Standing::Defines, Some("Box"))],
            "the arguments of a template are not a part of its name"
        );
    }

    /// `Widget made(size);` in a function body reads as a prototype to the
    /// grammar, and is a variable like the ones around it.
    #[test]
    fn what_a_cpp_function_body_declares_is_not_a_declaration_of_the_project() {
        let found = found_in_language(
            "cpp",
            "shelf.cpp",
            "int counted = 0;\n\
             void work() {\n\
             \x20   int held = 1;\n\
             \x20   int empty;\n\
             \x20   Widget made(size);\n\
             \x20   for (int step = 0; step < held; step++) {}\n\
             \x20   struct Inner { int depth; };\n\
             }\n",
        );
        for local in ["held", "empty", "made", "step"] {
            assert!(declared_as(&found, local).is_empty(), "{local}");
        }
        assert_eq!(
            declared_as(&found, "counted"),
            vec![(1, Standing::Defines, None)]
        );
        assert_eq!(
            declared_as(&found, "Inner"),
            vec![(7, Standing::Defines, None)]
        );
    }

    #[test]
    fn a_c_prototype_inside_a_function_is_not_a_second_declaration() {
        let found = found_in_language(
            "c",
            "shelf.c",
            "int work(void) {\n    int sweep(int given);\n    return sweep(1);\n}\n",
        );
        assert!(declared_as(&found, "sweep").is_empty());
    }

    #[test]
    fn a_cpp_class_behind_a_macro_is_a_class_with_its_members() {
        let found = found_in_language(
            "cpp",
            "shelf.h",
            "namespace shop {\n\
             class SHOP_API Shelf {\n\
             \x20public:\n\
             \x20   Shelf();\n\
             \x20   virtual void sweep() = 0;\n\
             };\n\
             class SHOP_API Bin;\n\
             }\n",
        );
        assert_eq!(
            declared_as(&found, "Shelf"),
            vec![
                (2, Standing::Defines, Some("shop")),
                (4, Standing::Attaches, Some("Shelf")),
            ]
        );
        assert_eq!(
            declared_as(&found, "sweep"),
            vec![(5, Standing::Announces(Announced::Method), Some("Shelf"))]
        );
        assert!(declared_as(&found, "SHOP_API").is_empty());
    }

    #[test]
    fn the_variables_of_a_c_file_are_declared_and_an_extern_only_announces() {
        let found = found_in_language(
            "c",
            "shelf.c",
            "extern struct shelf held;\n\
             struct shelf held;\n\
             static struct bin *first = 0, *second;\n\
             int many[3];\n\
             void (*swept)(int deep);\n\
             int work(void) { int inner = 1; static int *kept; return inner; }\n",
        );
        assert_eq!(
            declared_as(&found, "held"),
            vec![
                (1, Standing::Announces(Announced::Value), None),
                (2, Standing::Defines, None),
            ]
        );
        for (name, line) in [("first", 3), ("second", 3), ("many", 4), ("swept", 5)] {
            assert_eq!(
                declared_as(&found, name),
                vec![(line, Standing::Defines, None)],
                "{name}"
            );
        }
        for local in ["inner", "kept", "deep"] {
            assert!(declared_as(&found, local).is_empty(), "{local}");
        }
    }

    #[test]
    fn a_c_or_cpp_field_is_found_through_whatever_is_around_its_name() {
        for (language, path) in [("c", "shelf.c"), ("cpp", "shelf.cpp")] {
            let found = found_in_language(
                language,
                path,
                "struct shelf {\n\
                 \x20   int plain, *second;\n\
                 \x20   struct bin *pointer;\n\
                 \x20   int many[3];\n\
                 \x20   void (*swept)(int deep);\n\
                 };\n",
            );
            for (name, line) in [
                ("plain", 2),
                ("second", 2),
                ("pointer", 3),
                ("many", 4),
                ("swept", 5),
            ] {
                let declared = declared_as(&found, name);
                assert_eq!(
                    declared,
                    vec![(line, Standing::Defines, Some("shelf"))],
                    "{language}: {name}"
                );
            }
        }
        let found = found_in_language(
            "cpp",
            "shelf.cpp",
            "struct Shelf {\n    const Bin &held;\n    using kept = Bin;\n};\nusing Other = Shelf;\n",
        );
        assert_eq!(
            declared_as(&found, "held"),
            vec![(2, Standing::Defines, Some("Shelf"))]
        );
        assert_eq!(
            declared_as(&found, "kept"),
            vec![(3, Standing::Defines, Some("Shelf"))]
        );
        assert_eq!(
            declared_as(&found, "Other"),
            vec![(5, Standing::Defines, None)]
        );
    }

    #[test]
    fn a_rust_macro_of_the_form_the_grammar_lacks_is_a_macro_on_its_line() {
        let found = found_in(
            "pub trait Debug {}\n\npub(crate) mod macros {\n    pub macro Debug($item:item) {\n    }\n}\n\
             pub fn macro_free() {}\n// pub macro Other() {}\n",
        );
        let macros: Vec<(&str, u32)> = found
            .iter()
            .filter(|one| one.kind == "macro_definition")
            .map(|one| (one.name.as_str(), one.line))
            .collect();
        assert_eq!(macros, vec![("Debug", 4)]);
    }

    #[test]
    fn what_a_go_function_body_declares_is_not_a_declaration_of_the_project() {
        let found = found_in_language(
            "go",
            "shelf.go",
            "package shop\n\n\
             const limit = 1\n\n\
             type Shelf struct{}\n\n\
             func work() {\n\tconst inner = 2\n\ttype held struct{}\n}\n",
        );
        assert_eq!(declared_as(&found, "limit").len(), 1);
        assert_eq!(declared_as(&found, "Shelf").len(), 1);
        assert!(declared_as(&found, "inner").is_empty());
        assert!(declared_as(&found, "held").is_empty());
    }

    #[test]
    fn the_language_of_a_definition_is_recorded_with_it() {
        let found = found_in("pub fn work() {}\n");
        assert!(found.iter().all(|one| one.language == "rust"));
        assert!(found.iter().all(|one| one.path == "src/one.rs"));
    }
}
