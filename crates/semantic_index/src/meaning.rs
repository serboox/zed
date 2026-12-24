use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use tree_sitter::Node;

use crate::candidates::{self, BroughtIn};
use crate::definitions::{A_WHOLE_FILE, Announced, Definition, Standing};
use crate::per_language;
use crate::receivers::{ParsedText, Surroundings, cpp_path, scope_of_a_cpp_body};
use crate::said::{Said, What, said_by_a_use};
use crate::symbols::{Placement, Symbols};
use crate::written_types::{last_of, rust_path, written_type};

/// How many modules one Rust name is looked for in, through every re-export and
/// glob on the way.
const MOST_MODULES: usize = 200;

/// A name declared more often than this is not told apart from its rivals.
const MOST_OF_ONE_NAME: usize = 500;

/// Something declared outside the project.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Abroad {
    /// What declares it, as the language writes it: `net/http`, `java.util`,
    /// `serde::de`, `stdio.h`.
    pub from: String,
    pub name: String,
}

/// What a name means by the text of the file it is written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Meant {
    This(Definition),
    Outside {
        /// The places it may be declared at, of which one is right.
        among: Vec<Abroad>,
        /// Nothing of the project can be meant, however alike it is called.
        for_certain: bool,
    },
    CannotTell,
}

impl Meant {
    fn outside(from: impl Into<String>, name: &str) -> Self {
        Self::Outside {
            among: vec![Abroad {
                from: from.into(),
                name: name.to_string(),
            }],
            for_certain: true,
        }
    }
}

/// Finds which declaration a name that is written on nothing, or on a package
/// or a module, means.
///
/// The file itself has to say so, by a package, an import or an include that
/// leads to the declaration. That a file merely depends on what holds a
/// declaration says nothing: narrowing by that was measured, and nine answers
/// in ten were wrong.
pub struct Meaning<'a> {
    store: &'a Symbols,
    surroundings: &'a Surroundings<'a>,
    path: &'a str,
    text: &'a ParsedText,
}

impl<'a> Meaning<'a> {
    /// `path` is the file the text is of, relative to the project's root.
    pub fn new(
        store: &'a Symbols,
        surroundings: &'a Surroundings<'a>,
        path: &'a str,
        text: &'a ParsedText,
    ) -> Self {
        Self {
            store,
            surroundings,
            path,
            text,
        }
    }

    /// What the word starting at byte `start` means.
    pub fn of(&self, start: usize) -> Result<Meant> {
        let Some(word) = self.text.word_at(start) else {
            return Ok(Meant::CannotTell);
        };
        if names_a_declaration(word) {
            return Ok(Meant::CannotTell);
        }
        match self.text.language.as_str() {
            "rust" => self.in_rust(word),
            "go" => self.in_go(word),
            "java" => self.in_java(word),
            "c" | "cpp" => self.in_c(word),
            _ => Ok(Meant::CannotTell),
        }
    }

    /// How many arguments the word at `start` is given, where it makes a value
    /// of the type it names and so means a constructor of it: `new Shelf(1)`,
    /// `super(1)`, and in C++ also `Shelf(1)`.
    pub fn given_to_a_constructor(&self, start: usize) -> Option<usize> {
        let mut word = self.text.word_at(start)?;
        let mut parent = word.parent()?;
        if parent.kind() == "explicit_constructor_invocation" {
            return Some(arguments_in(parent));
        }
        while matches!(
            parent.kind(),
            "scoped_type_identifier"
                | "generic_type"
                | "template_type"
                | "template_function"
                | "qualified_identifier"
        ) {
            let is_what_the_whole_names = match parent.kind() {
                "scoped_type_identifier" => word.next_named_sibling().is_none(),
                "generic_type" => word.prev_named_sibling().is_none(),
                _ => parent.child_by_field_name("name") == Some(word),
            };
            if !is_what_the_whole_names {
                return None;
            }
            word = parent;
            parent = word.parent()?;
        }
        let fills = |field: &str| parent.child_by_field_name(field) == Some(word);
        let makes_a_value = match (self.text.language.as_str(), parent.kind()) {
            ("java", "object_creation_expression") | ("cpp", "new_expression") => fills("type"),
            ("cpp", "call_expression") => fills("function"),
            _ => false,
        };
        makes_a_value.then(|| arguments_in(parent))
    }

    /// Whether the Rust word at `start` is called, where it is selected from a
    /// value, and `None` where it is not.
    pub fn is_called_on_a_value(&self, start: usize) -> Option<bool> {
        let word = self.text.word_at(start)?;
        let parent = word.parent()?;
        match (self.text.language.as_str(), parent.kind()) {
            ("rust", "field_expression") if parent.child_by_field_name("field") == Some(word) => {
                Some(is_a_called_selection(parent))
            }
            ("rust", "token_tree") if word.prev_sibling()?.kind() == "." => {
                Some(word.next_sibling().is_some_and(|after| {
                    after.kind() == "token_tree" && self.text_of(after).starts_with('(')
                }))
            }
            _ => None,
        }
    }

    /// Leaves out what the word at `start` cannot mean by the way it is written,
    /// however it is called: a method where nothing is selected, a macro that
    /// is not called, a member of a class that is not around.
    pub fn keep_what_can_be_meant(&self, start: usize, found: &mut Vec<Definition>) -> Result<()> {
        let Some(word) = self.text.word_at(start) else {
            return Ok(());
        };
        let Some(parent) = word.parent().filter(|_| !names_a_declaration(word)) else {
            return Ok(());
        };
        match self.text.language.as_str() {
            "rust" => found.retain(|one| self.rust_can_mean(word, parent, one)),
            "java" => {
                let fills = |field: &str| parent.child_by_field_name(field) == Some(word);
                let is_called = parent.kind() == "method_invocation" && fills("name");
                let is_selected = parent.kind() == "field_access" && fills("field");
                let around = self.java_types_around(word);
                let is_of_a_class_around = |one: &Definition| {
                    one.path == self.path
                        && one
                            .owner
                            .as_ref()
                            .is_some_and(|owner| around.contains(owner))
                };
                found.retain(|one| {
                    let is_a_type = per_language::declares_a_type("java", &one.kind);
                    match (is_called, word.kind()) {
                        (true, _) => one.kind == "method_declaration",
                        (false, "type_identifier") => is_a_type,
                        _ => {
                            is_a_type
                                || one.kind != "method_declaration"
                                    && (is_selected || is_of_a_class_around(one))
                        }
                    }
                });
            }
            "c" => {
                let is_a_field = is_a_c_field_name(word, parent);
                found.retain(|one| {
                    is_a_field
                        == matches!(one.kind.as_str(), "field_declaration" | "field_identifier")
                });
                // A typedef of a struct is not among these where the struct is.
                let may_be_a_typedef = word.kind() == "type_identifier"
                    && !found.iter().any(|one| one.kind == "type_definition");
                let is_a_tag = is_written_after_struct(word);
                if !is_a_field && (is_a_tag || !may_be_a_typedef) {
                    keep_what_c_can_mean(found, is_a_tag);
                }
            }
            "cpp" => self.keep_what_cpp_can_mean(word, parent, found)?,
            _ => {}
        }
        Ok(())
    }

    fn rust_can_mean(&self, word: Node<'a>, parent: Node<'a>, one: &Definition) -> bool {
        let fills = |field: &str| parent.child_by_field_name(field) == Some(word);
        let is_a_function = matches!(
            one.kind.as_str(),
            "function_item" | "function_signature_item"
        );
        let is_a_field = one.kind == "field_declaration";
        let is_a_member = one.owner.is_some();
        match parent.kind() {
            "field_expression" if fills("field") => {
                return match is_a_called_selection(parent) {
                    true => is_a_member && is_a_function,
                    false => is_a_field,
                };
            }
            "field_initializer" if fills("field") => return is_a_field,
            "field_pattern" if fills("name") && word.kind() == "field_identifier" => {
                return is_a_field;
            }
            "token_tree" if word.prev_sibling().is_some_and(|dot| dot.kind() == ".") => {
                return is_a_field || is_a_member && is_a_function;
            }
            _ => {}
        }
        let Some(path) = self.rust_path_to(word) else {
            return true;
        };
        let is_a_macro = one.kind == "macro_definition";
        if path.is_a_macro || is_a_macro {
            return path.is_a_macro == is_a_macro;
        }
        if one.kind == "mod_item" {
            return path.starts_a_path || path.is_a_use;
        }
        match path.whole.rsplit_once("::") {
            Some((qualifier, _)) if last_of(qualifier).starts_with(char::is_uppercase) => {
                is_a_member && !is_a_field
            }
            _ => {
                !is_a_member
                    && (word.kind() != "type_identifier"
                        || per_language::declares_a_type("rust", &one.kind))
            }
        }
    }

    fn keep_what_cpp_can_mean(
        &self,
        word: Node<'a>,
        parent: Node<'a>,
        found: &mut Vec<Definition>,
    ) -> Result<()> {
        let mut types: HashMap<String, bool> = HashMap::new();
        for one in found.iter() {
            if let Some(owner) = &one.owner
                && !types.contains_key(owner)
            {
                let is_a_type = !self.store.types_named("cpp", owner, 1)?.is_empty();
                types.insert(owner.clone(), is_a_type);
            }
        }
        let is_a_member = |one: &Definition| {
            matches!(one.kind.as_str(), "field_declaration" | "field_identifier")
                || one
                    .owner
                    .as_ref()
                    .is_some_and(|owner| types.get(owner) == Some(&true))
        };
        if is_a_c_field_name(word, parent) {
            found.retain(is_a_member);
            return Ok(());
        }
        let scopes = self.scopes_written_before(word);
        let Some(scope) = scopes.last().map(|scope| last_of(scope)) else {
            let around = self.cpp_classes_around(word);
            found.retain(|one| {
                !is_a_member(one)
                    || one
                        .owner
                        .as_ref()
                        .is_some_and(|owner| around.contains(owner))
            });
            return Ok(());
        };
        if self
            .text
            .names
            .would_be_a_local_type(scope, word.start_byte())
        {
            found.retain(is_a_member);
            // The one there is may be a member of any argument of the template.
            if found.len() == 1 {
                found.clear();
            }
            return Ok(());
        }
        let is_in_the_scope = |one: &Definition| one.owner.as_deref() == Some(scope);
        match scope == "std" || found.iter().any(is_in_the_scope) {
            true => found.retain(is_in_the_scope),
            // Of an enum, or of a namespace that a macro opens.
            false => found.retain(|one| !is_a_member(one)),
        }
        Ok(())
    }

    /// The classes a C++ word is written inside of, or inside a method of.
    fn cpp_classes_around(&self, word: Node<'a>) -> Vec<String> {
        let mut found = Vec::new();
        let mut current = word;
        while let Some(parent) = current.parent() {
            let named = match parent.kind() {
                "class_specifier" | "struct_specifier" | "union_specifier" => parent
                    .child_by_field_name("name")
                    .and_then(|name| written_type("cpp", name, self.contents()))
                    .map(|written| written.named),
                "function_definition" => scope_of_a_cpp_body(parent, self.contents()),
                _ => None,
            };
            found.extend(
                named
                    .iter()
                    .flat_map(|named| named.split("::"))
                    .map(str::to_string),
            );
            current = parent;
        }
        found
    }

    fn contents(&self) -> &'a [u8] {
        self.text.text().as_bytes()
    }

    fn text_of(&self, node: Node) -> &'a str {
        node.utf8_text(self.contents()).unwrap_or_default()
    }

    fn is_bound_here(&self, node: Node) -> bool {
        self.text
            .names
            .meaning_of(self.text_of(node), node.start_byte())
            != crate::scopes::InScope::NotLocal
    }

    fn in_rust(&self, word: Node<'a>) -> Result<Meant> {
        if !matches!(word.kind(), "identifier" | "type_identifier") {
            return Ok(Meant::CannotTell);
        }
        let Some(asked) = self.rust_path_to(word) else {
            return Ok(Meant::CannotTell);
        };
        let (first, rest) = match asked.whole.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (asked.whole.as_str(), None),
        };
        let names = &self.text.names;
        let is_bound = || match rest {
            Some(_) => names.would_be_a_local_type(first, word.start_byte()),
            None => names.would_be_local(first, word.start_byte()),
        };
        let is_of_the_macros = asked.is_a_macro || asked.is_a_derive;
        if first == "Self" || !is_of_the_macros && !asked.is_a_use && is_bound() {
            return Ok(Meant::CannotTell);
        }

        // A file no crate root reaches is in a module of its own that nothing
        // else is in, and still names other crates.
        let placed = self.store.placement_of(self.path)?.unwrap_or(Placement {
            unit: String::new(),
            path: "crate".to_string(),
        });
        let here = Placement {
            path: inline_modules_around(word, self.contents())
                .iter()
                .fold(placed.path, |path, module| format!("{path}::{module}")),
            unit: placed.unit,
        };
        if asked.is_a_derive {
            return self.derived_in_rust(word, &here, &asked.whole);
        }
        let paths = RustPaths::over(self.store).for_macros(asked.is_a_macro);
        if asked.is_a_use {
            let meant = paths.path_from(&here, &asked.whole)?;
            return match rest {
                Some(_) => Ok(meant),
                None => paths.or_the_crate(meant, first),
            };
        }
        if matches!(first, "crate" | "self" | "super") {
            return match rest {
                Some(_) => paths.path_from(&here, &asked.whole),
                None => Ok(Meant::CannotTell),
            };
        }

        let around = self.rust_scopes_around(word, first, asked.is_a_macro);
        if around.is_unclear {
            return Ok(Meant::CannotTell);
        }
        if let Some(means) = &around.imported {
            let whole = match rest {
                Some(rest) => format!("{means}::{rest}"),
                None => means.clone(),
            };
            return paths.path_from(&here, &whole);
        }
        if !around.declared_on.is_empty() {
            if rest.is_some() {
                return paths.path_from(&here, &format!("self::{}", asked.whole));
            }
            let mut found = self.store.defined_in_file(self.path, first)?;
            found.retain(|one| paths.can_be_meant(one));
            if found.len() > 1 {
                found.retain(|one| around.declared_on.contains(&one.line));
            }
            return Ok(match <[Definition; 1]>::try_from(found) {
                Ok([only]) => Meant::This(paths.the_file_of_a_module(&here, only)?),
                Err(_) => Meant::CannotTell,
            });
        }
        if rest.is_some() {
            return paths.path_from(&here, &asked.whole);
        }
        let meant = paths.named_in_scope(&here, first, &around.globs)?;
        match asked.starts_a_path {
            true => paths.or_the_crate(meant, first),
            false => Ok(meant),
        }
    }

    /// What `#[derive(..)]` names: the macro, and the trait it implements where
    /// the macro is nowhere to be found. Never a type of the project that is
    /// called the same.
    fn derived_in_rust(&self, word: Node<'a>, here: &Placement, path: &str) -> Result<Meant> {
        let macros = RustPaths::over(self.store).for_macros(true);
        let traits = RustPaths::over(self.store);
        let around = self.rust_scopes_around(word, path, true);
        let whole = match &around.imported {
            Some(means) => Some(means.as_str()),
            None => path.contains("::").then_some(path),
        };
        let mut among = Vec::new();
        if let Some(whole) = whole {
            for paths in [&macros, &traits] {
                match paths.path_from(here, whole)? {
                    Meant::Outside { among: outside, .. } => among.extend(outside),
                    Meant::CannotTell => {}
                    found => return Ok(found),
                }
            }
        } else if let Some(from) = derived_from_the_rust_library(path) {
            among.extend([macros.abroad(from, path), traits.abroad(from, path)]);
        } else {
            match traits.named_in_scope(here, path, &around.globs)? {
                Meant::This(found) if found.kind == "trait_item" => return Ok(Meant::This(found)),
                Meant::Outside { among: outside, .. } => among.extend(outside),
                Meant::This(_) | Meant::CannotTell => {}
            }
        }
        Ok(Meant::Outside {
            among,
            for_certain: true,
        })
    }

    /// The whole path a Rust word ends, or `None` where it is no path at all.
    fn rust_path_to(&self, word: Node<'a>) -> Option<RustPath> {
        let parent = word.parent()?;
        if matches!(parent.kind(), "lifetime" | "label") {
            return None;
        }
        if parent.kind() == "token_tree" {
            return self.rust_path_in_tokens(word);
        }
        let is_a_path = matches!(
            parent.kind(),
            "scoped_identifier" | "scoped_type_identifier"
        );
        let (whole_node, mut whole) =
            match is_a_path && parent.child_by_field_name("name") == Some(word) {
                true => (parent, rust_path(parent, self.contents())?),
                false => (word, self.text_of(word).to_string()),
            };
        let is_a_macro = whole_node.parent().is_some_and(|around| {
            around.kind() == "macro_invocation"
                && around.child_by_field_name("macro") == Some(whole_node)
                || around.kind() == "attribute" && around.named_child(0) == Some(whole_node)
        });

        let starts_a_path = is_a_path && whole_node == word;
        let mut is_a_use = false;
        let mut current = whole_node;
        while let Some(around) = current.parent() {
            match around.kind() {
                "scoped_use_list" if around.child_by_field_name("list") == Some(current) => {
                    if let Some(path) = around.child_by_field_name("path") {
                        whole = format!("{}::{whole}", rust_path(path, self.contents())?);
                    }
                }
                "use_as_clause" if around.child_by_field_name("alias") == Some(current) => {
                    return None;
                }
                "scoped_identifier" | "scoped_use_list" | "use_list" | "use_as_clause"
                | "use_wildcard" => {}
                "use_declaration" => {
                    is_a_use = true;
                    break;
                }
                _ => break,
            }
            current = around;
        }
        Some(RustPath {
            whole,
            is_a_macro,
            is_a_use,
            is_a_derive: false,
            starts_a_path,
        })
    }

    /// The same among the arguments of a macro, which are its tokens and nothing
    /// more.
    fn rust_path_in_tokens(&self, word: Node<'a>) -> Option<RustPath> {
        let after = word.next_sibling().map(|token| self.text_of(token));
        if after == Some(":") {
            return None;
        }
        let mut segments = vec![self.text_of(word)];
        let mut before = word.prev_sibling();
        while let Some(token) = before {
            match self.text_of(token) {
                "::" => {}
                "." => return None,
                _ => break,
            }
            let segment = token.prev_sibling().filter(|segment| {
                matches!(segment.kind(), "identifier" | "crate" | "self" | "super")
            })?;
            segments.push(self.text_of(segment));
            before = segment.prev_sibling();
        }
        segments.reverse();
        Some(RustPath {
            whole: segments.join("::"),
            is_a_macro: after == Some("!"),
            is_a_use: false,
            is_a_derive: self.is_in_a_derive(word),
            starts_a_path: after == Some("::"),
        })
    }

    fn is_in_a_derive(&self, word: Node) -> bool {
        let mut current = word;
        while let Some(parent) = current.parent()
            && parent.kind() == "token_tree"
        {
            current = parent;
        }
        current
            .parent()
            .filter(|parent| parent.kind() == "attribute")
            .and_then(|attribute| attribute.named_child(0))
            .is_some_and(|name| self.text_of(name) == "derive")
    }

    /// What the blocks and the module around a Rust word say of `name`, nearest
    /// first: Rust looks no further than the module.
    fn rust_scopes_around(&self, word: Node<'a>, name: &str, is_a_macro: bool) -> RustScopes {
        let mut found = RustScopes::default();
        let mut current = word;
        while let Some(scope) = current.parent() {
            let is_a_module = scope.kind() == "source_file"
                || scope.kind() == "declaration_list"
                    && scope
                        .parent()
                        .is_some_and(|around| around.kind() == "mod_item");
            current = scope;
            if !is_a_module && scope.kind() != "block" {
                continue;
            }
            let mut imported: HashSet<String> = HashSet::new();
            let mut cursor = scope.walk();
            for item in scope.named_children(&mut cursor) {
                if item.kind() == "use_declaration" {
                    for said in said_by_a_use(item, self.contents()) {
                        match said.what {
                            What::ImportsAll => found.globs.push(said.means),
                            _ if said.name == name => {
                                imported.insert(said.means);
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                let is_named = RUST_ITEMS.contains(&item.kind())
                    && (item.kind() == "macro_definition") == is_a_macro
                    && item
                        .child_by_field_name("name")
                        .is_some_and(|named| self.text_of(named) == name);
                if is_named {
                    found.declared_on.push(item.start_position().row as u32 + 1);
                }
            }
            let mut imported = imported.into_iter();
            found.imported = imported.next();
            found.is_unclear = imported.next().is_some()
                || found.imported.is_some() && !found.declared_on.is_empty();
            if is_a_module || found.imported.is_some() || !found.declared_on.is_empty() {
                break;
            }
        }
        found
    }

    fn in_go(&self, word: Node<'a>) -> Result<Meant> {
        let name = self.text_of(word);
        let Some(parent) = word.parent() else {
            return Ok(Meant::CannotTell);
        };
        let qualifier = match parent.kind() {
            "selector_expression" if parent.child_by_field_name("field") == Some(word) => {
                match parent.child_by_field_name("operand") {
                    Some(operand)
                        if operand.kind() == "identifier" && !self.is_bound_here(operand) =>
                    {
                        Some(operand)
                    }
                    _ => return Ok(Meant::CannotTell),
                }
            }
            "qualified_type" => match parent.child_by_field_name("package") {
                Some(package) if package != word => Some(package),
                _ => return Ok(Meant::CannotTell),
            },
            // The key of a literal is a field wherever its type has some.
            "literal_element" => match parent.parent() {
                Some(keyed)
                    if keyed.kind() == "keyed_element" && keyed.named_child(0) == Some(parent) =>
                {
                    return Ok(Meant::CannotTell);
                }
                _ => None,
            },
            _ => None,
        };
        let package = match qualifier {
            Some(qualifier) => {
                let Some(import) = self
                    .surroundings
                    .go_import(self.path, self.text_of(qualifier))
                else {
                    return Ok(Meant::CannotTell);
                };
                match self
                    .surroundings
                    .go_modules()
                    .and_then(|modules| modules.directory_of(&import.path))
                {
                    Some(directory) => directory,
                    None => return Ok(Meant::outside(import.path, name)),
                }
            }
            None => {
                if !matches!(word.kind(), "identifier" | "type_identifier")
                    || self.is_bound_here(word)
                {
                    return Ok(Meant::CannotTell);
                }
                candidates::directory_of(self.path).to_string()
            }
        };

        let mut found = self.store.every_declaration("go", name, MOST_OF_ONE_NAME)?;
        found.retain(|one| {
            candidates::directory_of(&one.path) == package
                && per_language::declares_at_package_level(&one.language, &one.kind)
        });
        if found.len() > 1 && qualifier.is_none() {
            // A directory holds two packages where its tests are outside the
            // one they test.
            let own = self.package_said_by("go", self.path)?;
            let mut of_the_own = Vec::with_capacity(found.len());
            for one in found {
                if self.package_said_by("go", &one.path)? == own {
                    of_the_own.push(one);
                }
            }
            found = of_the_own;
        }
        Ok(match (<[Definition; 1]>::try_from(found), qualifier) {
            (Ok([only]), _) => Meant::This(only),
            (Err(none), None) if none.is_empty() && DECLARED_BY_GO_ITSELF.contains(&name) => {
                Meant::outside("builtin", name)
            }
            _ => Meant::CannotTell,
        })
    }

    fn package_said_by(&self, language: &str, path: &str) -> Result<Option<String>> {
        Ok(package_in(
            &self.surroundings.said_by(self.store, language, path)?,
        ))
    }

    fn in_java(&self, word: Node<'a>) -> Result<Meant> {
        let types = JavaTypes {
            store: self.store,
            surroundings: self.surroundings,
        };
        let name = self.text_of(word);
        let Some(parent) = word.parent() else {
            return Ok(Meant::CannotTell);
        };
        let written_before = || {
            let before = self
                .contents()
                .get(parent.start_byte()..word.start_byte())?;
            let path: String = std::str::from_utf8(before)
                .ok()?
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            let is_a_path = path
                .chars()
                .all(|character| character.is_alphanumeric() || matches!(character, '_' | '.'));
            let path = path.trim_end_matches('.');
            (is_a_path && !path.is_empty()).then(|| path.to_string())
        };

        let mut around = parent;
        while around.kind() == "scoped_identifier" {
            match around.parent() {
                Some(further) => around = further,
                None => break,
            }
        }
        match around.kind() {
            "package_declaration" => return Ok(Meant::CannotTell),
            "import_declaration" => {
                let Some(qualifier) = written_before().filter(|_| around != parent) else {
                    return Ok(Meant::CannotTell);
                };
                let mut cursor = around.walk();
                let is_static = around
                    .children(&mut cursor)
                    .any(|part| part.kind() == "static");
                let is_the_member = is_static
                    && parent
                        .parent()
                        .is_some_and(|further| further.kind() == "import_declaration")
                    && !around
                        .named_children(&mut around.walk())
                        .any(|part| part.kind() == "asterisk");
                if is_the_member {
                    return types.member_of(&qualifier, name, true);
                }
                return match reads_as_a_java_type(name) {
                    true => types.at_the_path(&format!("{qualifier}.{name}")),
                    false => Ok(Meant::CannotTell),
                };
            }
            _ => {}
        }

        let field = |field: &str| parent.child_by_field_name(field) == Some(word);
        if parent.kind() == "explicit_constructor_invocation" && field("constructor") {
            return self.java_class_constructed_by(&types, word);
        }
        let is_selected = match parent.kind() {
            "scoped_type_identifier" => parent.named_child(0) != Some(word),
            "field_access" => field("field"),
            "method_invocation" if field("name") => {
                if parent.child_by_field_name("object").is_some() || self.is_bound_here(word) {
                    return Ok(Meant::CannotTell);
                }
                return self.imported_java_member(&types, name);
            }
            "scoped_identifier" => field("name"),
            _ => false,
        };
        if is_selected {
            let Some(qualifier) = written_before().filter(|_| reads_as_a_java_type(name)) else {
                return Ok(Meant::CannotTell);
            };
            let meant = types.named(
                self.path,
                &self.java_types_around(word),
                Some(&qualifier),
                name,
            )?;
            // `held.LIMIT` is written as `java.util.List` is, and only the one
            // that names a type of the project is told from the other.
            return Ok(match meant {
                Meant::Outside { .. }
                    if parent.kind() == "field_access"
                        && !qualifier.starts_with(char::is_uppercase) =>
                {
                    Meant::CannotTell
                }
                meant => meant,
            });
        }
        if !matches!(word.kind(), "identifier" | "type_identifier") || self.is_bound_here(word) {
            return Ok(Meant::CannotTell);
        }
        let may_be_a_value = word.kind() == "identifier"
            && !matches!(parent.kind(), "marker_annotation" | "annotation");
        if may_be_a_value {
            let member = self.imported_java_member(&types, name)?;
            if matches!(
                member,
                Meant::This(_)
                    | Meant::Outside {
                        for_certain: true,
                        ..
                    }
            ) {
                return Ok(member);
            }
        }
        match reads_as_a_java_type(name) {
            true => types.named(self.path, &self.java_types_around(word), None, name),
            false => Ok(Meant::CannotTell),
        }
    }

    /// The class `this(..)` or `super(..)` calls a constructor of.
    fn java_class_constructed_by(&self, types: &JavaTypes, word: Node<'a>) -> Result<Meant> {
        let mut current = word;
        while let Some(parent) = current.parent()
            && !per_language::declares_a_type("java", current.kind())
        {
            current = parent;
        }
        let Some(name) = current.child_by_field_name("name") else {
            return Ok(Meant::CannotTell);
        };
        if word.kind() == "this" {
            let mut found = self.store.defined_in_file(self.path, self.text_of(name))?;
            found.retain(|one| per_language::declares_a_type("java", &one.kind));
            return Ok(the_only(found).map_or(Meant::CannotTell, Meant::This));
        }
        let extended = current
            .child_by_field_name("superclass")
            .and_then(|extended| extended.named_child(0))
            .and_then(|extended| written_type("java", extended, self.contents()));
        let Some(extended) = extended else {
            return Ok(Meant::CannotTell);
        };
        let qualifier = extended
            .named
            .rsplit_once("::")
            .map(|(qualifier, _)| qualifier.replace("::", "."));
        types.named(
            self.path,
            &self.java_types_around(word),
            qualifier.as_deref(),
            last_of(&extended.named),
        )
    }

    /// The types a Java word is written inside of, by their names.
    fn java_types_around(&self, word: Node<'a>) -> Vec<String> {
        let mut found = Vec::new();
        let mut current = word;
        while let Some(parent) = current.parent() {
            if per_language::declares_a_type("java", parent.kind())
                && let Some(name) = parent.child_by_field_name("name")
            {
                found.push(self.text_of(name).to_string());
            }
            current = parent;
        }
        found
    }

    /// The member an `import static` brings in under this name.
    fn imported_java_member(&self, types: &JavaTypes, name: &str) -> Result<Meant> {
        let said = self.surroundings.said_by(self.store, "java", self.path)?;
        for one in said.iter() {
            if one.what == What::ImportsAMember
                && one.name == name
                && let Some((class, _)) = one.means.rsplit_once('.')
            {
                return types.member_of(class, name, true);
            }
        }
        let mut among = Vec::new();
        for one in said.iter() {
            if one.what != What::ImportsAllMembers {
                continue;
            }
            match types.member_of(&one.means, name, false)? {
                Meant::Outside { among: outside, .. } => among.extend(outside),
                Meant::CannotTell => {}
                found => return Ok(found),
            }
        }
        Ok(match among.is_empty() {
            true => Meant::CannotTell,
            false => Meant::Outside {
                among,
                for_certain: false,
            },
        })
    }

    fn in_c(&self, word: Node<'a>) -> Result<Meant> {
        let language = self.text.language.as_str();
        if !matches!(word.kind(), "identifier" | "type_identifier") || self.is_bound_here(word) {
            return Ok(Meant::CannotTell);
        }
        let name = self.text_of(word);
        let Some(reached) = self
            .surroundings
            .reached_from(self.store, language, self.path)?
        else {
            return Ok(Meant::CannotTell);
        };
        let mut found = self
            .store
            .declared_or_announced(language, name, MOST_OF_ONE_NAME + 1)?;
        if found.len() > MOST_OF_ONE_NAME {
            return Ok(Meant::CannotTell);
        }
        // Of a struct that has no name to own them by.
        found.retain(|one| !matches!(one.kind.as_str(), "field_declaration" | "field_identifier"));
        if language == "c" {
            keep_what_c_can_mean(&mut found, is_written_after_struct(word));
        }

        let scopes = self.scopes_written_before(word);
        let scopes_to_try: Vec<Vec<Option<String>>> = match scopes.last() {
            Some(scope) => vec![vec![Some(last_of(scope).to_string())]],
            None => {
                let mut everywhere = vec![None];
                for said in self
                    .surroundings
                    .said_by(self.store, language, self.path)?
                    .iter()
                {
                    match said.what {
                        What::ImportsAll => everywhere.push(Some(last_of(&said.means).to_string())),
                        What::Imports if said.name == name => everywhere.extend(
                            said.means
                                .rsplit_once("::")
                                .map(|(scope, _)| Some(last_of(scope).to_string())),
                        ),
                        _ => {}
                    }
                }
                self.namespaces_around(word)
                    .into_iter()
                    .map(|namespace| vec![Some(namespace)])
                    .chain([everywhere])
                    .collect()
            }
        };
        for owners in &scopes_to_try {
            let (seen, unseen): (Vec<Definition>, Vec<Definition>) = found
                .iter()
                .filter(|one| owners.contains(&one.owner))
                .cloned()
                .partition(|one| reached.contains(&one.path));
            if !seen.is_empty() {
                return Ok(self
                    .the_one_seen(seen, unseen)
                    .map_or(Meant::CannotTell, Meant::This));
            }
        }
        if reached.outside.is_empty() {
            return Ok(Meant::CannotTell);
        }
        // C has no namespaces, and the headers of C++ keep a type of one apart
        // from the same name in another.
        let spelled: Vec<String> = match language {
            "cpp" => scopes_to_try
                .iter()
                .flatten()
                .map(|scope| format!("{}::{name}", scope.as_deref().unwrap_or_default()))
                .collect(),
            _ => vec![name.to_string()],
        };
        Ok(Meant::Outside {
            among: spelled
                .iter()
                .flat_map(|spelled| {
                    reached.outside.iter().map(move |header| Abroad {
                        from: header.clone(),
                        name: spelled.clone(),
                    })
                })
                .collect(),
            for_certain: false,
        })
    }

    /// Of the declarations a C file sees under one name, the thing itself: its
    /// body, wherever that is, or the only line that announces it.
    fn the_one_seen(&self, seen: Vec<Definition>, unseen: Vec<Definition>) -> Option<Definition> {
        let defines = |one: &Definition| one.standing == Standing::Defines;
        let (bodies, announced): (Vec<_>, Vec<_>) = seen.into_iter().partition(defines);
        // Two prototypes in one file may be two overloads, of which a body is
        // one.
        let mut announcing: HashMap<&str, usize> = HashMap::new();
        for one in &announced {
            if !matches!(
                one.standing,
                Standing::Announces(Announced::Type | Announced::Value)
            ) {
                *announcing.entry(one.path.as_str()).or_default() += 1;
            }
        }
        // C overloads nothing.
        if self.text.language == "cpp" && announcing.values().any(|times| *times > 1) {
            return None;
        }
        let (own, others): (Vec<_>, Vec<_>) =
            bodies.into_iter().partition(|one| one.path == self.path);
        if !own.is_empty() {
            return the_only(own);
        }
        if !others.is_empty() {
            return the_only(others);
        }
        let includes = self.surroundings.includes()?;
        let bodies: Vec<Definition> = unseen
            .into_iter()
            .filter(defines)
            .filter(|body| {
                announced
                    .iter()
                    .any(|announced| includes.includes(&body.path, &announced.path))
            })
            .collect();
        match bodies.is_empty() {
            true => the_only(announced),
            false => the_only(bodies),
        }
    }

    /// The scopes a C++ name is written with, outermost first.
    fn scopes_written_before(&self, word: Node<'a>) -> Vec<String> {
        let mut whole = word;
        while let Some(parent) = whole.parent()
            && matches!(
                parent.kind(),
                "template_type" | "template_function" | "qualified_identifier"
            )
            && parent.child_by_field_name("name") == Some(whole)
        {
            whole = parent;
        }
        match whole.kind() {
            "qualified_identifier" => cpp_path(whole, self.contents()).0,
            _ => Vec::new(),
        }
    }

    /// The namespaces a C++ word is written inside of, innermost first.
    fn namespaces_around(&self, word: Node<'a>) -> Vec<String> {
        let mut found = Vec::new();
        let mut current = word;
        while let Some(parent) = current.parent() {
            if parent.kind() == "namespace_definition"
                && let Some(name) = parent.child_by_field_name("name")
            {
                found.extend(
                    self.text_of(name)
                        .rsplit("::")
                        .map(|name| name.trim().to_string()),
                );
            }
            current = parent;
        }
        found
    }
}

/// The constructors of a class that can be given this many arguments, or all it
/// has where none can. Empty for a class that writes none.
pub fn constructors_of(
    store: &Symbols,
    class: &Definition,
    given: usize,
) -> Result<Vec<Definition>> {
    let mut found = store.members_of(
        &class.language,
        &class.name,
        Some(&class.name),
        MOST_OF_ONE_NAME,
    )?;
    let stem = candidates::without_its_extension(&class.path);
    found.retain(|one| {
        one.standing == Standing::Attaches && candidates::without_its_extension(&one.path) == stem
    });
    // The body stands for the line in the class that announces it, and only
    // that line says which arguments may be left out.
    let most_of = |one: &Definition| one.signature.takes.map(|takes| takes.most);
    let (announced, mut bodies): (Vec<_>, Vec<_>) =
        found.into_iter().partition(|one| one.kind == "declaration");
    let mut made = Vec::new();
    for one in announced {
        match bodies
            .iter_mut()
            .find(|body| most_of(body) == most_of(&one))
        {
            Some(body) => body.signature.takes = one.signature.takes,
            None => made.push(one),
        }
    }
    made.extend(bodies);
    keep_what_can_be_given(&mut made, given);
    Ok(made)
}

/// Of overloads, those that can be given this many arguments, where any can.
pub(crate) fn keep_what_can_be_given(found: &mut Vec<Definition>, given: usize) {
    let can_be = |one: &Definition| {
        one.signature
            .takes
            .is_none_or(|takes| takes.can_be_given(given))
    };
    if found.iter().any(can_be) {
        found.retain(can_be);
    }
    // One that takes any number of them is the last to be chosen.
    let has_an_end =
        |one: &Definition| one.signature.takes.is_none_or(|takes| takes.most.is_some());
    if found.iter().any(has_an_end) {
        found.retain(has_an_end);
    }
}

pub(crate) fn arguments_in(call: Node) -> usize {
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return 0;
    };
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .filter(|argument| !argument.kind().ends_with("comment"))
        .count()
}

/// Whether the method a Rust `held.sweep` selects is called.
fn is_a_called_selection(selection: Node) -> bool {
    let whole = selection
        .parent()
        .filter(|around| around.kind() == "generic_function")
        .unwrap_or(selection);
    whole.parent().is_some_and(|call| {
        call.kind() == "call_expression" && call.child_by_field_name("function") == Some(whole)
    })
}

fn is_a_c_field_name(word: Node, parent: Node) -> bool {
    word.kind() == "field_identifier"
        || parent.kind() == "field_expression" && parent.child_by_field_name("field") == Some(word)
}

/// Whether a C word is the tag of a struct, a union or an enum, which share no
/// names with anything else.
fn is_written_after_struct(word: Node) -> bool {
    word.parent().is_some_and(|parent| {
        per_language::is_a_c_type_specifier(parent)
            && parent.child_by_field_name("name") == Some(word)
    })
}

fn keep_what_c_can_mean(found: &mut Vec<Definition>, is_a_tag: bool) {
    let declares_a_tag = |one: &Definition| {
        matches!(
            one.kind.as_str(),
            "struct_specifier" | "union_specifier" | "enum_specifier"
        )
    };
    // `typedef struct shelf shelf;` makes the tag a name like any other, and
    // the body of the struct is what a reader wants of it.
    let stands_for_a_tag = !is_a_tag
        && found.iter().any(|one| {
            one.kind == "type_definition" && one.standing == Standing::Announces(Announced::Type)
        });
    found.retain(|one| match declares_a_tag(one) {
        true => is_a_tag || stands_for_a_tag,
        false => !is_a_tag,
    });
}

fn the_only(found: Vec<Definition>) -> Option<Definition> {
    <[Definition; 1]>::try_from(found).ok().map(|[only]| only)
}

/// Where outside the project a type written as `written` in the file `said_in`
/// is declared, by what that file imports.
pub(crate) fn type_abroad(
    store: &Symbols,
    surroundings: &Surroundings,
    language: &str,
    said_in: &str,
    written: &str,
) -> Result<Vec<Abroad>> {
    let name = last_of(written);
    let qualifier = written.rsplit_once("::").map(|(qualifier, _)| qualifier);
    let meant = match language {
        "go" => match qualifier {
            Some(qualifier) => surroundings
                .go_import(said_in, qualifier)
                .map_or(Meant::CannotTell, |import| {
                    Meant::outside(import.path, name)
                }),
            None if DECLARED_BY_GO_ITSELF.contains(&name) => Meant::outside("builtin", name),
            None => Meant::CannotTell,
        },
        "rust" => {
            let Some(module) = store.placement_of(said_in)? else {
                return rust_type_abroad_by_the_imports(store, said_in, written);
            };
            let paths = RustPaths::over(store);
            match qualifier {
                Some(_) => {
                    let (first, rest) = written.split_once("::").unwrap_or((written, ""));
                    let said = store.said_by(said_in)?;
                    let imported = said
                        .iter()
                        .find(|one| one.what == What::Imports && one.name == first);
                    match imported {
                        Some(import) => {
                            paths.path_from(&module, &format!("{}::{rest}", import.means))?
                        }
                        None => paths.path_from(&module, written)?,
                    }
                }
                None => paths.named_in_scope(&module, name, &[])?,
            }
        }
        "java" => JavaTypes {
            store,
            surroundings,
        }
        .named(
            said_in,
            &[],
            qualifier
                .map(|qualifier| qualifier.replace("::", "."))
                .as_deref(),
            name,
        )?,
        _ => {
            let headers = surroundings
                .reached_from(store, language, said_in)?
                .map(|reached| reached.outside.clone())
                .unwrap_or_default();
            Meant::Outside {
                among: headers
                    .into_iter()
                    .map(|header| Abroad {
                        from: header,
                        name: name.to_string(),
                    })
                    .collect(),
                for_certain: false,
            }
        }
    };
    Ok(match meant {
        Meant::Outside { among, .. } => among,
        Meant::This(_) | Meant::CannotTell => Vec::new(),
    })
}

/// The same for a file no crate root reaches, such as a test or an example.
fn rust_type_abroad_by_the_imports(
    store: &Symbols,
    said_in: &str,
    written: &str,
) -> Result<Vec<Abroad>> {
    let (first, rest) = match written.split_once("::") {
        Some((first, rest)) => (first, Some(rest)),
        None => (written, None),
    };
    let said = store.said_by(said_in)?;
    let imported = said
        .iter()
        .find(|one| one.what == What::Imports && one.name == first)
        .map(|import| match rest {
            Some(rest) => format!("{}::{rest}", import.means),
            None => import.means.clone(),
        });
    let whole = imported.unwrap_or_else(|| written.to_string());
    let is_of_this_crate = matches!(
        whole.split("::").next(),
        Some("crate" | "self" | "super" | "Self")
    );
    Ok(match whole.rsplit_once("::") {
        Some((from, name)) if !is_of_this_crate => vec![Abroad {
            from: from.to_string(),
            name: name.to_string(),
        }],
        Some(_) => Vec::new(),
        None => in_the_rust_prelude(&whole, false)
            .map(|from| Abroad {
                from: from.to_string(),
                name: whole.clone(),
            })
            .into_iter()
            .collect(),
    })
}

/// Whether a word is the name of what is declared right there, which nobody has
/// to be told the meaning of.
fn names_a_declaration(word: Node) -> bool {
    let Some(parent) = word.parent() else {
        return false;
    };
    let fields: &[&str] = match parent.kind() {
        // The file it announces is what a reader wants of `mod shelf;`.
        "mod_item" if parent.child_by_field_name("body").is_none() => &[],
        "function_item"
        | "function_signature_item"
        | "struct_item"
        | "enum_item"
        | "union_item"
        | "trait_item"
        | "type_item"
        | "const_item"
        | "static_item"
        | "mod_item"
        | "macro_definition"
        | "associated_type"
        | "enum_variant"
        | "type_parameter"
        | "const_parameter"
        | "type_binding"
        | "function_declaration"
        | "type_spec"
        | "type_alias"
        | "const_spec"
        | "var_spec"
        | "parameter_declaration"
        | "class_declaration"
        | "interface_declaration"
        | "enum_declaration"
        | "record_declaration"
        | "annotation_type_declaration"
        | "annotation_type_element_declaration"
        | "method_declaration"
        | "constructor_declaration"
        | "enum_constant"
        | "variable_declarator"
        | "formal_parameter"
        | "preproc_def"
        | "preproc_function_def"
        | "enumerator"
        | "namespace_definition" => &["name", "declarator"],
        "element_value_pair" => &["key"],
        "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
            match parent.child_by_field_name("body") {
                Some(_) => &["name"],
                None => &[],
            }
        }
        "function_declarator"
        | "init_declarator"
        | "pointer_declarator"
        | "array_declarator"
        | "declaration"
        | "type_definition" => &["declarator"],
        _ => &[],
    };
    fields
        .iter()
        .any(|field| parent.child_by_field_name(field) == Some(word))
}

struct RustPath {
    whole: String,
    is_a_macro: bool,
    is_a_use: bool,
    /// Written in `#[derive(..)]`.
    is_a_derive: bool,
    /// More of the path is written after the word asked about.
    starts_a_path: bool,
}

#[derive(Default)]
struct RustScopes {
    /// The lines the nearest scope to declare the name does so on.
    declared_on: Vec<u32>,
    /// What the name stands for by the nearest `use` of it.
    imported: Option<String>,
    is_unclear: bool,
    /// What is brought in whole on the way out.
    globs: Vec<String>,
}

pub(crate) const RUST_ITEMS: &[&str] = &[
    "function_item",
    "function_signature_item",
    "struct_item",
    "enum_item",
    "union_item",
    "trait_item",
    "type_item",
    "const_item",
    "static_item",
    "mod_item",
    "macro_definition",
];

/// The inline modules a Rust word is written inside of, outermost first.
pub(crate) fn inline_modules_around(word: Node, contents: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut current = word;
    while let Some(parent) = current.parent() {
        if parent.kind() == "mod_item"
            && parent.child_by_field_name("body") == Some(current)
            && let Some(name) = parent.child_by_field_name("name")
            && let Ok(name) = name.utf8_text(contents)
        {
            found.push(name.to_string());
        }
        current = parent;
    }
    found.reverse();
    found
}

/// Follows Rust paths through the modules of the project: down into modules,
/// and on through what they hand out of others.
pub(crate) struct RustPaths<'a> {
    store: &'a Symbols,
    is_a_macro: bool,
    left: Cell<usize>,
    /// Two modules that glob each other lead back to where they started.
    looked_in: RefCell<HashSet<(String, String, String)>>,
}

/// What a path of modules ends at.
enum ModuleAt {
    Placed(Placement),
    /// Written inside another module's file.
    InFile(String),
    Outside(String),
    CannotTell,
}

/// What a name leads to.
enum Led {
    To(Definition),
    /// To one of these, unless it is something this did not see.
    Outside(Vec<Abroad>),
    /// By a path of its own, so to that and nothing else.
    OutsideFor(Abroad),
    ToNothing,
    CannotTell,
}

impl Led {
    fn meant(self) -> Meant {
        match self {
            Self::To(found) => Meant::This(found),
            Self::Outside(among) => Meant::Outside {
                among,
                for_certain: false,
            },
            Self::OutsideFor(abroad) => Meant::Outside {
                among: vec![abroad],
                for_certain: true,
            },
            Self::ToNothing | Self::CannotTell => Meant::CannotTell,
        }
    }
}

impl<'a> RustPaths<'a> {
    pub(crate) fn over(store: &'a Symbols) -> Self {
        Self {
            store,
            is_a_macro: false,
            left: Cell::new(MOST_MODULES),
            looked_in: RefCell::default(),
        }
    }

    pub(crate) fn for_macros(mut self, is_a_macro: bool) -> Self {
        self.is_a_macro = is_a_macro;
        self
    }

    /// Macros have names of their own in Rust, and one abroad is asked for the
    /// way it is called.
    fn abroad(&self, from: impl Into<String>, name: &str) -> Abroad {
        Abroad {
            from: from.into(),
            name: match self.is_a_macro {
                true => format!("{name}!"),
                false => name.to_string(),
            },
        }
    }

    /// A crate, where nothing nearer is called what a path starts with.
    fn or_the_crate(&self, meant: Meant, name: &str) -> Result<Meant> {
        if name.starts_with(char::is_uppercase) || matches!(name, "crate" | "self" | "super") {
            return Ok(meant);
        }
        // With no name: the crate itself.
        let itself = Abroad {
            from: name.to_string(),
            name: String::new(),
        };
        Ok(match meant {
            Meant::CannotTell => match self.root_of(name)? {
                Some(root) => Meant::This(root),
                None => Meant::Outside {
                    among: vec![itself],
                    for_certain: false,
                },
            },
            Meant::Outside {
                mut among,
                for_certain: false,
            } => {
                among.push(itself);
                Meant::Outside {
                    among,
                    for_certain: false,
                }
            }
            meant => meant,
        })
    }

    /// The file a crate starts at.
    pub(crate) fn root_of(&self, unit: &str) -> Result<Option<Definition>> {
        let files = self.store.files_placed_at(unit, "crate")?;
        Ok(match <[String; 1]>::try_from(files) {
            Ok([only]) => Some(a_whole_file(only, unit)),
            Err(_) => None,
        })
    }

    /// `mod shelf;` only announces the module: the file it names is all of it.
    fn the_file_of_a_module(&self, module: &Placement, declared: Definition) -> Result<Definition> {
        if declared.kind != "mod_item" {
            return Ok(declared);
        }
        let files = self
            .store
            .files_placed_at(&module.unit, &format!("{}::{}", module.path, declared.name))?;
        Ok(match <[String; 1]>::try_from(files) {
            Ok([only]) => a_whole_file(only, &declared.name),
            Err(_) => declared,
        })
    }

    /// What a path means where it is written in the module `from`.
    pub(crate) fn path_from(&self, from: &Placement, path: &str) -> Result<Meant> {
        Ok(self.follow(from, path)?.meant())
    }

    /// What a bare name means in a module, by what the module's own files
    /// declare and bring in.
    pub(crate) fn named_in(&self, module: &Placement, name: &str) -> Result<Meant> {
        Ok(self.look_in(module, name)?.meant())
    }

    /// What a bare name means that no scope around it says anything of, but for
    /// what these globs bring in.
    fn named_in_scope(&self, here: &Placement, name: &str, globs: &[String]) -> Result<Meant> {
        let led = match self.through_globs(here, name, globs)? {
            Led::ToNothing => self.look_in(here, name)?,
            led => led,
        };
        // The prelude is what is left when nothing else brings a name in, and
        // a glob this cannot read may.
        Ok(match (led, in_the_rust_prelude(name, self.is_a_macro)) {
            (Led::ToNothing, Some(from)) => Led::OutsideFor(self.abroad(from, name)).meant(),
            (Led::Outside(mut among), Some(from)) => {
                among.push(self.abroad(from, name));
                Led::Outside(among).meant()
            }
            (led, _) => led.meant(),
        })
    }

    fn can_be_meant(&self, one: &Definition) -> bool {
        one.owner.is_none() && (one.kind == "macro_definition") == self.is_a_macro
    }

    fn spend(&self) -> bool {
        let left = self.left.get();
        self.left.set(left.saturating_sub(1));
        left > 0
    }

    fn follow(&self, from: &Placement, path: &str) -> Result<Led> {
        let segments: Vec<&str> = path
            .split("::")
            .filter(|segment| !segment.is_empty())
            .collect();
        let Some((last, modules)) = segments.split_last() else {
            return Ok(Led::CannotTell);
        };
        if modules.is_empty() {
            return self.look_in(from, last);
        }
        match self.module_at(from, modules)? {
            ModuleAt::Placed(module) => self.look_in(&module, last),
            ModuleAt::InFile(file) => self.declared_by([file], last),
            ModuleAt::Outside(from) => Ok(Led::OutsideFor(self.abroad(from, last))),
            ModuleAt::CannotTell => Ok(
                match self.among_the_variants(from, &modules.join("::"), last)? {
                    Led::ToNothing => Led::CannotTell,
                    led => led,
                },
            ),
        }
    }

    fn declared_by(&self, files: impl IntoIterator<Item = String>, name: &str) -> Result<Led> {
        let mut found = Vec::new();
        for file in files {
            found.extend(self.store.defined_in_file(&file, name)?);
        }
        found.retain(|one| self.can_be_meant(one));
        Ok(match <[Definition; 1]>::try_from(found) {
            Ok([only]) => Led::To(only),
            Err(none) if none.is_empty() => Led::ToNothing,
            Err(_) => Led::CannotTell,
        })
    }

    fn look_in(&self, module: &Placement, name: &str) -> Result<Led> {
        let is_new = self.looked_in.borrow_mut().insert((
            module.unit.clone(),
            module.path.clone(),
            name.to_string(),
        ));
        if !is_new {
            return Ok(Led::ToNothing);
        }
        if !self.spend() {
            return Ok(Led::CannotTell);
        }
        let files = self.store.files_placed_at(&module.unit, &module.path)?;
        match self.declared_by(files.iter().cloned(), name)? {
            Led::ToNothing => {}
            Led::To(found) => return Ok(Led::To(self.the_file_of_a_module(module, found)?)),
            declared => return Ok(declared),
        }

        let mut named: HashSet<String> = HashSet::new();
        let mut globs = Vec::new();
        for file in &files {
            for said in self.store.said_by(file)? {
                match said.what {
                    What::Imports if said.name == name => {
                        named.insert(said.means);
                    }
                    What::ImportsAll => globs.push(said.means),
                    _ => {}
                }
            }
        }
        let mut named = named.into_iter();
        match (named.next(), named.next()) {
            // `use serde;` says no more than that there is such a crate.
            (Some(means), None) if means != name => return self.follow(module, &means),
            (Some(_), _) => return Ok(Led::CannotTell),
            (None, _) => {}
        }
        self.through_globs(module, name, &globs)
    }

    fn through_globs(&self, from: &Placement, name: &str, globs: &[String]) -> Result<Led> {
        let mut found: Option<Definition> = None;
        let mut outside = Vec::new();
        let mut is_unclear = false;
        for glob in globs {
            let segments: Vec<&str> = glob
                .split("::")
                .filter(|segment| !segment.is_empty())
                .collect();
            let led = match self.module_at(from, &segments)? {
                ModuleAt::Placed(module) => self.look_in(&module, name)?,
                ModuleAt::InFile(file) => self.declared_by([file], name)?,
                ModuleAt::Outside(from) => Led::Outside(vec![self.abroad(from, name)]),
                ModuleAt::CannotTell => self.among_the_variants(from, glob, name)?,
            };
            match led {
                Led::To(one) if found.as_ref().is_none_or(|already| *already == one) => {
                    found = Some(one);
                }
                Led::To(_) => return Ok(Led::CannotTell),
                Led::Outside(among) => outside.extend(among),
                Led::OutsideFor(abroad) => return Ok(Led::OutsideFor(abroad)),
                Led::ToNothing => {}
                Led::CannotTell => is_unclear = true,
            }
        }
        Ok(match (found, is_unclear, outside.is_empty()) {
            (Some(found), _, _) => Led::To(found),
            (None, true, _) => Led::CannotTell,
            (None, false, false) => Led::Outside(outside),
            (None, false, true) => Led::ToNothing,
        })
    }

    /// What `use Shelf::*;` brings in under a name, where `Shelf` is an enum.
    fn among_the_variants(&self, from: &Placement, glob: &str, name: &str) -> Result<Led> {
        // As a type, whatever is looked for in it.
        let types = Self::over(self.store);
        types.left.set(self.left.get());
        let Led::To(declared) = types.follow(from, glob)? else {
            return Ok(Led::CannotTell);
        };
        self.left.set(types.left.get());
        if declared.kind != "enum_item" {
            return Ok(Led::CannotTell);
        }
        let mut variants = self.store.defined_in_file(&declared.path, name)?;
        variants.retain(|one| {
            one.kind == "enum_variant" && one.owner.as_deref() == Some(declared.name.as_str())
        });
        Ok(match <[Definition; 1]>::try_from(variants) {
            Ok([only]) if !self.is_a_macro => Led::To(only),
            Ok(_) => Led::ToNothing,
            Err(none) if none.is_empty() => Led::ToNothing,
            Err(_) => Led::CannotTell,
        })
    }

    fn module_at(&self, from: &Placement, segments: &[&str]) -> Result<ModuleAt> {
        if !self.spend() {
            return Ok(ModuleAt::CannotTell);
        }
        let Some((first, mut rest)) = segments.split_first() else {
            return Ok(ModuleAt::Placed(from.clone()));
        };
        let within = |path: &str| {
            ModuleAt::Placed(Placement {
                unit: from.unit.clone(),
                path: path.to_string(),
            })
        };
        let mut at = match *first {
            "crate" | "$crate" => within("crate"),
            "self" => within(&from.path),
            "super" => {
                let mut path = from.path.as_str();
                let Some((above, _)) = path.rsplit_once("::") else {
                    return Ok(ModuleAt::CannotTell);
                };
                path = above;
                while let Some(("super", further)) =
                    rest.split_first().map(|(next, further)| (*next, further))
                {
                    let Some((above, _)) = path.rsplit_once("::") else {
                        return Ok(ModuleAt::CannotTell);
                    };
                    path = above;
                    rest = further;
                }
                within(path)
            }
            first => match self.step_into(from, first)? {
                Some(module) => module,
                None if self.store.holds_the_unit(first)? => ModuleAt::Placed(Placement {
                    unit: first.to_string(),
                    path: "crate".to_string(),
                }),
                None if self.is_something_here(from, first)? => ModuleAt::CannotTell,
                None => ModuleAt::Outside(first.to_string()),
            },
        };
        for segment in rest {
            at = match at {
                ModuleAt::Placed(module) => self
                    .step_into(&module, segment)?
                    .unwrap_or(ModuleAt::CannotTell),
                ModuleAt::InFile(file) => match self.declares_a_module([file.clone()], segment)? {
                    Some(_) => ModuleAt::InFile(file),
                    None => ModuleAt::CannotTell,
                },
                ModuleAt::Outside(path) => ModuleAt::Outside(format!("{path}::{segment}")),
                ModuleAt::CannotTell => ModuleAt::CannotTell,
            };
        }
        Ok(at)
    }

    /// The module `name` is inside `module`: a file of its own, a body written
    /// there, or one brought in from elsewhere.
    fn step_into(&self, module: &Placement, name: &str) -> Result<Option<ModuleAt>> {
        let below = Placement {
            unit: module.unit.clone(),
            path: format!("{}::{name}", module.path),
        };
        if !self
            .store
            .files_placed_at(&below.unit, &below.path)?
            .is_empty()
        {
            return Ok(Some(ModuleAt::Placed(below)));
        }
        let files = self.store.files_placed_at(&module.unit, &module.path)?;
        if let Some(file) = self.declares_a_module(files.iter().cloned(), name)? {
            return Ok(Some(ModuleAt::InFile(file)));
        }
        let mut brought_in: HashSet<String> = HashSet::new();
        for file in &files {
            for said in self.store.said_by(file)? {
                if said.what == What::Imports && said.name == name && said.means != name {
                    brought_in.insert(said.means);
                }
            }
        }
        let mut brought_in = brought_in.into_iter();
        Ok(match (brought_in.next(), brought_in.next()) {
            (Some(means), None) => {
                let segments: Vec<&str> = means
                    .split("::")
                    .filter(|segment| !segment.is_empty())
                    .collect();
                // `use self::name` would be looked up right here again.
                match segments.as_slice() {
                    ["self", only] if *only == name => Some(ModuleAt::CannotTell),
                    _ => Some(self.module_at(module, &segments)?),
                }
            }
            (Some(_), Some(_)) => Some(ModuleAt::CannotTell),
            (None, _) => None,
        })
    }

    fn declares_a_module(
        &self,
        files: impl IntoIterator<Item = String>,
        name: &str,
    ) -> Result<Option<String>> {
        for file in files {
            if self
                .store
                .defined_in_file(&file, name)?
                .iter()
                .any(|one| one.kind == "mod_item")
            {
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    /// Whether the first segment of a path may be something of the project that
    /// is no module this knows the place of.
    fn is_something_here(&self, module: &Placement, name: &str) -> Result<bool> {
        if matches!(name, "std" | "core" | "alloc") {
            return Ok(false);
        }
        for file in self.store.files_placed_at(&module.unit, &module.path)? {
            if !self.store.defined_in_file(&file, name)?.is_empty() {
                return Ok(true);
            }
        }
        // A type's own name leads to its members, and which type is not said.
        Ok(name.starts_with(char::is_uppercase) || self.store.declares_a_module(name)?)
    }
}

fn a_whole_file(path: String, name: &str) -> Definition {
    Definition {
        path,
        name: name.to_string(),
        kind: A_WHOLE_FILE.to_string(),
        line: 1,
        language: "rust".to_string(),
        standing: Standing::Defines,
        owner: None,
        signature: Default::default(),
    }
}

/// Where the standard library keeps what `#[derive(..)]` can name without an
/// import, the macro beside the trait.
pub(crate) fn derived_from_the_rust_library(name: &str) -> Option<&'static str> {
    Some(match name {
        "Clone" => "std::clone",
        "Copy" => "std::marker",
        "Debug" => "std::fmt",
        "Default" => "std::default",
        "Eq" | "Ord" | "PartialEq" | "PartialOrd" => "std::cmp",
        "Hash" => "std::hash",
        _ => return None,
    })
}

/// Where the standard library declares what every Rust file has without
/// importing it.
pub(crate) fn in_the_rust_prelude(name: &str, is_a_macro: bool) -> Option<&'static str> {
    if is_a_macro {
        return matches!(
            name,
            "assert"
                | "assert_eq"
                | "assert_ne"
                | "cfg"
                | "column"
                | "compile_error"
                | "concat"
                | "dbg"
                | "debug_assert"
                | "debug_assert_eq"
                | "debug_assert_ne"
                | "derive"
                | "env"
                | "eprint"
                | "eprintln"
                | "file"
                | "format"
                | "format_args"
                | "include"
                | "include_bytes"
                | "include_str"
                | "line"
                | "matches"
                | "module_path"
                | "option_env"
                | "panic"
                | "print"
                | "println"
                | "stringify"
                | "test"
                | "thread_local"
                | "todo"
                | "unimplemented"
                | "unreachable"
                | "vec"
                | "write"
                | "writeln"
        )
        .then_some("std");
    }
    Some(match name {
        "Option" => "std::option",
        "Some" | "None" => "std::option::Option",
        "Result" => "std::result",
        "Ok" | "Err" => "std::result::Result",
        "Box" => "std::boxed",
        "String" | "ToString" => "std::string",
        "Vec" => "std::vec",
        "Clone" => "std::clone",
        "Copy" | "Send" | "Sync" | "Sized" | "Unpin" => "std::marker",
        "Drop" | "Fn" | "FnMut" | "FnOnce" => "std::ops",
        "Iterator"
        | "IntoIterator"
        | "FromIterator"
        | "Extend"
        | "DoubleEndedIterator"
        | "ExactSizeIterator" => "std::iter",
        "AsRef" | "AsMut" | "Into" | "From" | "TryFrom" | "TryInto" => "std::convert",
        "Default" => "std::default",
        "PartialEq" | "PartialOrd" | "Eq" | "Ord" => "std::cmp",
        "ToOwned" => "std::borrow",
        "drop" => "std::mem",
        _ => return None,
    })
}

const DECLARED_BY_GO_ITSELF: &[&str] = &[
    "any",
    "append",
    "bool",
    "byte",
    "cap",
    "clear",
    "close",
    "comparable",
    "complex",
    "complex128",
    "complex64",
    "copy",
    "delete",
    "error",
    "false",
    "float32",
    "float64",
    "imag",
    "int",
    "int16",
    "int32",
    "int64",
    "int8",
    "iota",
    "len",
    "make",
    "max",
    "min",
    "new",
    "nil",
    "panic",
    "print",
    "println",
    "real",
    "recover",
    "rune",
    "string",
    "true",
    "uint",
    "uint16",
    "uint32",
    "uint64",
    "uint8",
    "uintptr",
];

fn package_in(said: &[Said]) -> Option<String> {
    said.iter()
        .find(|one| one.what == What::Package)
        .map(|one| one.means.clone())
}

/// By the spelling alone, which everybody who writes Java keeps to.
fn reads_as_a_java_type(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

/// Finds the type a Java name means by the packages and the imports the files
/// say.
pub(crate) struct JavaTypes<'a> {
    pub(crate) store: &'a Symbols,
    pub(crate) surroundings: &'a Surroundings<'a>,
}

impl JavaTypes<'_> {
    /// What `name` means as a type in the file `said_in`, inside the bodies of
    /// the types `around`.
    pub(crate) fn named(
        &self,
        said_in: &str,
        around: &[String],
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Meant> {
        if let Some(qualifier) = qualifier {
            let (before, last) = match qualifier.rsplit_once('.') {
                Some((before, last)) => (Some(before), last),
                None => (None, qualifier),
            };
            if !reads_as_a_java_type(last) {
                return self.at_the_path(&format!("{qualifier}.{name}"));
            }
            return Ok(match self.named(said_in, around, before, last)? {
                Meant::This(outer) => {
                    let mut inside = self.store.defined_in_file(&outer.path, name)?;
                    inside.retain(|one| {
                        per_language::declares_a_type("java", &one.kind)
                            && one.owner.as_deref() == Some(last)
                    });
                    the_only(inside).map_or(Meant::CannotTell, Meant::This)
                }
                Meant::Outside { among, for_certain } => Meant::Outside {
                    among: among
                        .into_iter()
                        .map(|outer| Abroad {
                            from: format!("{}.{}", outer.from, outer.name),
                            name: name.to_string(),
                        })
                        .collect(),
                    for_certain,
                },
                Meant::CannotTell => Meant::CannotTell,
            });
        }

        let types = self.types_named(name)?;
        let Some(types) = types else {
            return Ok(Meant::CannotTell);
        };
        let (here, elsewhere): (Vec<Definition>, Vec<Definition>) =
            types.into_iter().partition(|one| one.path == said_in);
        if !here.is_empty() {
            let (seen, hidden): (Vec<Definition>, Vec<Definition>) =
                here.into_iter().partition(|one| {
                    one.owner
                        .as_ref()
                        .is_none_or(|owner| around.contains(owner))
                });
            // A class may still have it from one it extends.
            return Ok(match hidden.is_empty() {
                true => the_only(seen).map_or(Meant::CannotTell, Meant::This),
                false => Meant::CannotTell,
            });
        }

        let said = self.surroundings.said_by(self.store, "java", said_in)?;
        if let Some(import) = said
            .iter()
            .find(|one| one.what == What::Imports && one.name == name)
        {
            return self.at_the_path(&import.means);
        }

        let own = package_in(&said);
        let mut beside = Vec::new();
        for one in &elsewhere {
            let package = self.package_of(&one.path)?;
            // Files that say no package share one only with those they lie
            // beside.
            let is_the_same = package.is_some()
                && package == own
                && (own.as_deref() != Some("")
                    || candidates::directory_of(&one.path) == candidates::directory_of(said_in));
            if one.owner.is_none() && is_the_same {
                beside.push(one.clone());
            }
        }
        if !beside.is_empty() {
            return Ok(the_only(beside).map_or(Meant::CannotTell, Meant::This));
        }

        let mut found: Option<Definition> = None;
        let mut among = Vec::new();
        for import in said.iter().filter(|one| one.what == What::ImportsAll) {
            match self.at_the_path_among(&elsewhere, &format!("{}.{name}", import.means))? {
                Meant::This(one) if found.as_ref().is_none_or(|already| *already == one) => {
                    found = Some(one);
                }
                Meant::This(_) | Meant::CannotTell => return Ok(Meant::CannotTell),
                Meant::Outside { among: outside, .. } => {
                    if !self.store.holds_the_package(&import.means)? {
                        among.extend(outside);
                    }
                }
            }
        }
        if let Some(found) = found {
            return Ok(Meant::This(found));
        }
        if OF_JAVA_LANG.contains(&name) {
            return Ok(Meant::outside("java.lang", name));
        }
        Ok(match among.is_empty() {
            true => Meant::CannotTell,
            false => Meant::Outside {
                among,
                for_certain: false,
            },
        })
    }

    /// The type a whole path names: a package, and the types one inside the
    /// other.
    pub(crate) fn at_the_path(&self, path: &str) -> Result<Meant> {
        let name = path.rsplit('.').next().unwrap_or_default();
        match self.types_named(name)? {
            Some(types) => self.at_the_path_among(&types, path),
            None => Ok(Meant::CannotTell),
        }
    }

    fn at_the_path_among(&self, types: &[Definition], path: &str) -> Result<Meant> {
        let mut found = Vec::new();
        let as_a_file = BroughtIn::File(path.replace('.', "/"));
        let mut may_be_said_otherwise = false;
        for one in types {
            match self.package_of(&one.path)? {
                Some(package) if is_at_the_java_path(&package, one, path) => {
                    found.push(one.clone());
                }
                // Where the directories say what the package line does not.
                Some(package) if !package.is_empty() => {}
                _ => may_be_said_otherwise |= as_a_file.holds(&one.path),
            }
        }
        if found.is_empty() && !may_be_said_otherwise {
            let (from, name) = path.rsplit_once('.').unwrap_or(("", path));
            return Ok(Meant::outside(from, name));
        }
        Ok(the_only(found).map_or(Meant::CannotTell, Meant::This))
    }

    /// The member `name` of the class at `path`. One name of several overloads
    /// is not told apart.
    fn member_of(&self, path: &str, name: &str, for_certain: bool) -> Result<Meant> {
        let class = match self.at_the_path(path)? {
            Meant::This(class) => class,
            Meant::Outside { .. } => {
                return Ok(Meant::Outside {
                    among: vec![Abroad {
                        from: path.to_string(),
                        name: name.to_string(),
                    }],
                    for_certain,
                });
            }
            Meant::CannotTell => return Ok(Meant::CannotTell),
        };
        let mut found = self.store.defined_in_file(&class.path, name)?;
        found.retain(|one| one.owner.as_ref() == Some(&class.name));
        Ok(the_only(found).map_or(Meant::CannotTell, Meant::This))
    }

    /// `None` where there are too many to tell apart.
    fn types_named(&self, name: &str) -> Result<Option<Vec<Definition>>> {
        let types = self.store.types_named("java", name, MOST_OF_ONE_NAME + 1)?;
        Ok((types.len() <= MOST_OF_ONE_NAME).then_some(types))
    }

    fn package_of(&self, path: &str) -> Result<Option<String>> {
        Ok(package_in(
            &self.surroundings.said_by(self.store, "java", path)?,
        ))
    }
}

/// Only the innermost of the types around a nested one is known, so the rest of
/// the path is taken at its word.
fn is_at_the_java_path(package: &str, one: &Definition, path: &str) -> bool {
    let below = match package.is_empty() {
        true => Some(path),
        false => path
            .strip_prefix(package)
            .and_then(|rest| rest.strip_prefix('.')),
    };
    let Some(below) = below else {
        return false;
    };
    match &one.owner {
        None => below == one.name,
        Some(owner) => {
            let inside = format!("{owner}.{}", one.name);
            let starts_with_a_type = below.starts_with(char::is_uppercase);
            starts_with_a_type && (below == inside || below.ends_with(&format!(".{inside}")))
        }
    }
}

pub(crate) const OF_JAVA_LANG: &[&str] = &[
    "AbstractMethodError",
    "Appendable",
    "ArithmeticException",
    "ArrayIndexOutOfBoundsException",
    "ArrayStoreException",
    "AssertionError",
    "AutoCloseable",
    "Boolean",
    "Byte",
    "CharSequence",
    "Character",
    "Class",
    "ClassCastException",
    "ClassLoader",
    "ClassNotFoundException",
    "CloneNotSupportedException",
    "Cloneable",
    "Comparable",
    "Deprecated",
    "Double",
    "Enum",
    "Error",
    "Exception",
    "Float",
    "FunctionalInterface",
    "IllegalArgumentException",
    "IllegalStateException",
    "IndexOutOfBoundsException",
    "InheritableThreadLocal",
    "Integer",
    "InterruptedException",
    "Iterable",
    "LinkageError",
    "Long",
    "Math",
    "Module",
    "NegativeArraySizeException",
    "NoClassDefFoundError",
    "NoSuchFieldException",
    "NoSuchMethodException",
    "NullPointerException",
    "Number",
    "NumberFormatException",
    "Object",
    "OutOfMemoryError",
    "Override",
    "Package",
    "Process",
    "ProcessBuilder",
    "Readable",
    "Record",
    "ReflectiveOperationException",
    "Runnable",
    "Runtime",
    "RuntimeException",
    "SafeVarargs",
    "SecurityException",
    "Short",
    "StackOverflowError",
    "StackTraceElement",
    "StrictMath",
    "String",
    "StringBuffer",
    "StringBuilder",
    "StringIndexOutOfBoundsException",
    "SuppressWarnings",
    "System",
    "Thread",
    "ThreadGroup",
    "ThreadLocal",
    "Throwable",
    "UnsupportedOperationException",
    "Void",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_packages::GoModules;
    use crate::includes::IncludeGraph;
    use crate::{languages, symbols};

    /// What the word right after `^` in one of the files means: the place it is
    /// declared at, or where outside the project it is looked for.
    fn meant(files: &[(&str, &str)]) -> String {
        let project = tempfile::tempdir().expect("a directory");
        for (name, contents) in files {
            let path = project.path().join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(path, contents.replacen('^', "", 1)).expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(project.path(), 2, &store).expect("the build");

        let (path, marked) = *files
            .iter()
            .find(|(_, contents)| contents.contains('^'))
            .expect("one of the files is asked from");
        let start = marked.find('^').expect("the mark");
        let text = marked.replacen('^', "", 1);
        let language = store
            .language_of(path)
            .expect("the store answers")
            .or_else(|| languages::claiming(path).map(str::to_string))
            .expect("a language");
        let modules = GoModules::read(project.path());
        let includes = IncludeGraph::read(project.path(), &store).expect("the includes");
        let surroundings =
            Surroundings::new(project.path(), Some((path, text.as_str())), Some(&modules))
                .with_includes(Some(&includes));
        let parsed = ParsedText::read(&language, text.clone())
            .expect("the text parses")
            .expect("a language whose names are followed");
        let meaning = Meaning::new(&store, &surroundings, path, &parsed);
        match meaning.of(start).expect("an answer") {
            Meant::This(found) => format!("{}:{}", found.path, found.line),
            Meant::Outside { among, for_certain } => {
                let among: Vec<String> = among
                    .iter()
                    .map(|one| format!("{} in {}", one.name, one.from))
                    .collect();
                let how = match for_certain {
                    true => "outside",
                    false => "perhaps",
                };
                format!("{how}: {}", among.join(", "))
            }
            Meant::CannotTell => "cannot tell".to_string(),
        }
    }

    const CANNOT_TELL: &str = "cannot tell";

    const TWO_JAVA_SHELVES: &[(&str, &str)] = &[
        (
            "a/src/near/Shelf.java",
            "package near;\npublic class Shelf {\n    public static class Bin {}\n    \
             public static int MOST = 1;\n}\n",
        ),
        (
            "a/src/far/Shelf.java",
            "package far;\npublic class Shelf {\n    public static class Bin {}\n    \
             public static int MOST = 2;\n}\n",
        ),
    ];

    fn in_java(path: &str, uses: &str) -> String {
        let mut files = TWO_JAVA_SHELVES.to_vec();
        files.push((path, uses));
        meant(&files)
    }

    #[test]
    fn a_java_type_is_the_one_the_imports_name() {
        for (uses, expected) in [
            (
                "import far.Shelf;\nclass Uses { ^Shelf held; }\n",
                "a/src/far/Shelf.java:2",
            ),
            (
                "import near.*;\nclass Uses { ^Shelf held; }\n",
                "a/src/near/Shelf.java:2",
            ),
            (
                "import far.^Shelf;\nclass Uses {}\n",
                "a/src/far/Shelf.java:2",
            ),
            (
                "class Uses { near.^Shelf held; }\n",
                "a/src/near/Shelf.java:2",
            ),
            (
                "import far.Shelf;\nclass Uses { Shelf.^Bin held; }\n",
                "a/src/far/Shelf.java:3",
            ),
            (
                "import far.Shelf.Bin;\nclass Uses { ^Bin held; }\n",
                "a/src/far/Shelf.java:3",
            ),
            (
                "import far.Shelf;\nclass Uses { void f() { ^Shelf.made(); } }\n",
                "a/src/far/Shelf.java:2",
            ),
            (
                "import static far.Shelf.MOST;\nclass Uses { int f() { return ^MOST; } }\n",
                "a/src/far/Shelf.java:4",
            ),
            (
                "import static near.Shelf.*;\nclass Uses { int f() { return ^MOST; } }\n",
                "a/src/near/Shelf.java:4",
            ),
        ] {
            let uses = format!("package shop;\n{uses}");
            assert_eq!(in_java("a/src/shop/Uses.java", &uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_java_type_of_the_same_package_needs_no_import_in_any_source_root() {
        assert_eq!(
            in_java(
                "a/test/near/ShelfTest.java",
                "package near;\nimport far.*;\nclass ShelfTest { ^Shelf held; }\n"
            ),
            "a/src/near/Shelf.java:2",
            "the package comes before what is imported whole"
        );
    }

    #[test]
    fn a_java_type_no_import_leads_to_is_not_picked() {
        for (uses, expected) in [
            ("class Uses { ^Shelf held; }\n", CANNOT_TELL),
            (
                "import near.*;\nimport far.*;\nclass Uses { ^Shelf held; }\n",
                CANNOT_TELL,
            ),
            (
                "import other.Shelf;\nclass Uses { ^Shelf held; }\n",
                "outside: Shelf in other",
            ),
            (
                "import other.*;\nclass Uses { ^Shelf held; }\n",
                "perhaps: Shelf in other",
            ),
            (
                "import far.Shelf;\nclass Uses<Shelf> { ^Shelf held; }\n",
                CANNOT_TELL,
            ),
            (
                "import far.Shelf;\nclass Uses { void f(Held held) { use(held.^Shelf); } }\n",
                CANNOT_TELL,
            ),
        ] {
            let uses = format!("package shop;\n{uses}");
            assert_eq!(in_java("a/src/shop/Uses.java", &uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_name_of_java_lang_is_not_the_projects_unless_the_file_says_so() {
        let own = (
            "src/odd/String.java",
            "package odd;\npublic class String {}\n",
        );
        for (uses, expected) in [
            (
                "package shop;\nclass Uses { ^String held; }\n",
                "outside: String in java.lang",
            ),
            (
                "package shop;\nimport odd.String;\nclass Uses { ^String held; }\n",
                "src/odd/String.java:2",
            ),
            (
                "package odd;\nclass Uses { ^String held; }\n",
                "src/odd/String.java:2",
            ),
        ] {
            assert_eq!(meant(&[own, ("src/Uses.java", uses)]), expected, "{uses}");
        }
    }

    #[test]
    fn a_c_name_is_the_one_an_include_leads_to() {
        let files = |uses: &str| {
            meant(&[
                ("near/shelf.h", "#include \"bin.h\"\nint sweep(int deep);\n"),
                (
                    "near/bin.h",
                    "#ifndef BIN\n#define BIN\nstruct bin { int size; };\n#endif\n",
                ),
                (
                    "near/shelf.c",
                    "#include \"shelf.h\"\nint sweep(int deep) { return deep; }\n",
                ),
                ("far/shelf.h", "struct bin { long size; };\n"),
                ("far/other.c", "int sweep(int deep) { return 1; }\n"),
                ("shop/uses.c", uses),
            ])
        };
        for (uses, expected) in [
            (
                "#include \"../near/shelf.h\"\nint f(void) { return ^sweep(1); }\n",
                "near/shelf.c:2",
            ),
            (
                "#include \"../near/shelf.h\"\nvoid f(struct ^bin *held);\n",
                "near/bin.h:3",
            ),
            (
                "#include \"../far/shelf.h\"\nvoid f(struct ^bin *held);\n",
                "far/shelf.h:1",
            ),
            ("int f(void) { return ^sweep(1); }\n", CANNOT_TELL),
            (
                "#include <stdio.h>\nint f(void) { return ^sweep(1); }\n",
                "perhaps: sweep in stdio.h",
            ),
            (
                "#include \"../near/shelf.h\"\nint f(int sweep) { return ^sweep; }\n",
                CANNOT_TELL,
            ),
            (
                "#include \"../near/shelf.h\"\nstatic int sweep(int deep) { return 2; }\n\
                 int f(void) { return ^sweep(1); }\n",
                "shop/uses.c:2",
            ),
        ] {
            assert_eq!(files(uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_c_prototype_nothing_in_the_project_gives_a_body_is_the_answer_itself() {
        assert_eq!(
            meant(&[
                ("api.h", "int sweep(int deep);\n"),
                ("one.c", "static int sweep(int deep) { return 1; }\n"),
                ("two.c", "static int sweep(int deep) { return 2; }\n"),
                (
                    "uses.c",
                    "#include \"api.h\"\nint f(void) { return ^sweep(1); }\n"
                ),
            ]),
            "api.h:1"
        );
    }

    #[test]
    fn a_cpp_name_is_the_one_of_the_namespace_the_file_uses() {
        let files = |uses: &str| {
            meant(&[
                (
                    "shelf.hpp",
                    "namespace near {\nclass Shelf {};\nvoid trim(int);\nvoid trim(long);\n}\n\
                     namespace far {\nclass Shelf {};\n}\n",
                ),
                ("uses.cpp", uses),
            ])
        };
        for (uses, expected) in [
            ("using namespace far;\n^Shelf held;\n", "shelf.hpp:7"),
            ("using near::Shelf;\n^Shelf held;\n", "shelf.hpp:2"),
            ("near::^Shelf held;\n", "shelf.hpp:2"),
            ("namespace far {\n^Shelf held;\n}\n", "shelf.hpp:7"),
            ("^Shelf held;\n", CANNOT_TELL),
            (
                "using namespace near;\nusing namespace far;\n^Shelf held;\n",
                CANNOT_TELL,
            ),
            (
                "using namespace near;\nvoid f() { ^trim(1); }\n",
                CANNOT_TELL,
            ),
        ] {
            let whole = format!("#include \"shelf.hpp\"\n{uses}");
            assert_eq!(files(&whole), expected, "{uses}");
        }
    }

    #[test]
    fn a_c_variable_is_the_one_that_is_defined_and_not_an_extern_of_it() {
        let files = |uses: &str| {
            meant(&[
                (
                    "shelf.h",
                    "struct shelf { int limit; };\nextern struct shelf held;\nextern int swept;\n",
                ),
                (
                    "shelf.c",
                    "#include \"shelf.h\"\nstruct shelf held;\nint swept(void);\n",
                ),
                ("uses.c", uses),
            ])
        };
        for (uses, expected) in [
            ("int f(void) { return use(&^held); }\n", "shelf.c:2"),
            (
                "static struct shelf *held = 0;\nint f(void) { return use(^held); }\n",
                "uses.c:2",
            ),
            ("int f(int held) { return use(^held); }\n", CANNOT_TELL),
        ] {
            let whole = format!("#include \"shelf.h\"\n{uses}");
            assert_eq!(files(&whole), expected, "{uses}");
        }
    }

    #[test]
    fn a_c_tag_and_a_c_name_spelled_alike_are_two_things() {
        let files = |uses: &str| {
            meant(&[(
                "uses.c",
                &format!("static struct config {{ int deep; }} config;\n{uses}"),
            )])
        };
        assert_eq!(
            files("\nint f(void) { return use(^config); }\n"),
            "uses.c:1"
        );
        let apart = "struct shelf { int deep; };\nint shelf;\n";
        for (uses, expected) in [
            ("int f(void) { return use(^shelf); }\n", "uses.c:2"),
            ("int f(struct ^shelf *given);\n", "uses.c:1"),
        ] {
            assert_eq!(
                meant(&[("uses.c", &format!("{apart}{uses}"))]),
                expected,
                "{uses}"
            );
        }
        assert_eq!(
            meant(&[
                ("api.h", "typedef struct shelf shelf;\n"),
                (
                    "shelf.c",
                    "#include \"api.h\"\nstruct shelf { int deep; };\n"
                ),
                ("uses.c", "#include \"api.h\"\nint f(^shelf *given);\n"),
            ]),
            "shelf.c:2",
            "what a typedef gives a name to is the struct, where the project has its body"
        );
        assert_eq!(
            meant(&[
                ("api.h", "typedef struct shelf shelf;\n"),
                ("uses.c", "#include \"api.h\"\nint f(^shelf *given);\n"),
            ]),
            "api.h:1"
        );
    }

    #[test]
    fn a_cpp_name_abroad_is_looked_for_in_the_namespaces_it_can_be_of() {
        for (uses, expected) in [
            ("void f() { ^sweep(); }\n", "perhaps: ::sweep in shelf"),
            (
                "void f() { std::^sweep(); }\n",
                "perhaps: std::sweep in shelf",
            ),
            (
                "void f() { std::chrono::^sweep(); }\n",
                "perhaps: chrono::sweep in shelf",
            ),
            (
                "using namespace std;\nvoid f() { ^sweep(); }\n",
                "perhaps: ::sweep in shelf, std::sweep in shelf",
            ),
        ] {
            let whole = format!("#include <shelf>\n{uses}");
            assert_eq!(meant(&[("uses.cpp", &whole)]), expected, "{uses}");
        }
    }

    /// What is left of the declarations called `name` for the marked word, by
    /// their files and lines.
    fn left_for(files: &[(&str, &str)], asked_in: &str, name: &str) -> Vec<String> {
        let project = tempfile::tempdir().expect("a directory");
        for (path, contents) in files {
            std::fs::write(project.path().join(path), contents.replacen('^', "", 1))
                .expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(project.path(), 2, &store).expect("the build");
        let (_, marked) = files
            .iter()
            .find(|(path, _)| *path == asked_in)
            .expect("the file asked from");
        let start = marked.find('^').expect("the mark");
        let text = marked.replacen('^', "", 1);
        let language = languages::claiming(asked_in).expect("a language");
        let surroundings = Surroundings::new(project.path(), Some((asked_in, text.as_str())), None);
        let parsed = ParsedText::read(language, text.clone())
            .expect("the text parses")
            .expect("a language whose names are followed");
        let mut found = store
            .every_declaration(language, name, MOST_OF_ONE_NAME)
            .expect("the declarations");
        Meaning::new(&store, &surroundings, asked_in, &parsed)
            .keep_what_can_be_meant(start, &mut found)
            .expect("an answer");
        let mut left: Vec<String> = found
            .into_iter()
            .map(|one| format!("{}:{}", one.path, one.line))
            .collect();
        left.sort();
        left
    }

    #[test]
    fn a_rust_name_means_nothing_that_is_not_written_that_way() {
        let shelf = "pub fn sweep() {}\npub struct Shelf { pub sweep: u8 }\nimpl Shelf {\n    \
                     pub fn sweep(&self) {}\n}\nmacro_rules! sweep { () => {} }\n";
        for (uses, expected) in [
            ("fn f() { ^sweep(); }\n", vec!["shelf.rs:1"]),
            ("fn f() { shelf::^sweep(); }\n", vec!["shelf.rs:1"]),
            ("fn f() { held().^sweep(); }\n", vec!["shelf.rs:4"]),
            ("fn f() { read(held().^sweep); }\n", vec!["shelf.rs:2"]),
            ("fn f() { Shelf::^sweep(1); }\n", vec!["shelf.rs:4"]),
            ("fn f() { ^sweep!(); }\n", vec!["shelf.rs:6"]),
            (
                "fn f() { check!(held().^sweep()); }\n",
                vec!["shelf.rs:2", "shelf.rs:4"],
            ),
            ("fn f(x: ^sweep) {}\n", vec![]),
        ] {
            assert_eq!(
                left_for(
                    &[("shelf.rs", shelf), ("uses.rs", uses)],
                    "uses.rs",
                    "sweep"
                ),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn a_c_name_is_told_from_a_tag_and_from_a_field() {
        let shelf = "struct held { int deep; };\nint held;\nstruct bin { int held; };\n\
                     typedef struct tray tray;\nstruct tray { int deep; };\n";
        for (uses, name, expected) in [
            (
                "int f(void) { return use(^held); }\n",
                "held",
                vec!["shelf.c:2"],
            ),
            ("int f(struct ^held *given);\n", "held", vec!["shelf.c:1"]),
            (
                "int f(void) { return use(other()->^held); }\n",
                "held",
                vec!["shelf.c:3"],
            ),
            ("int f(^tray *given);\n", "tray", vec!["shelf.c:5"]),
        ] {
            assert_eq!(
                left_for(&[("shelf.c", shelf), ("uses.c", uses)], "uses.c", name),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn a_cpp_name_is_no_member_of_a_class_that_is_not_around() {
        let shelf = "struct Shelf {\n    int held;\n    void sweep();\n};\n\
                     struct Bin {\n    int held;\n};\nnamespace shop {\nint held;\n}\n";
        for (uses, expected) in [
            ("void f() { use(^held); }\n", vec!["shelf.h:9"]),
            (
                "void Shelf::sweep() { use(^held); }\n",
                vec!["shelf.h:2", "shelf.h:9"],
            ),
            (
                "void f() { use(other().^held); }\n",
                vec!["shelf.h:2", "shelf.h:6"],
            ),
            ("void f() { use(Bin::^held); }\n", vec!["shelf.h:6"]),
            ("void f() { use(std::^held); }\n", vec![]),
            (
                "template <typename T> void f() { use(T::^held); }\n",
                vec!["shelf.h:2", "shelf.h:6"],
            ),
        ] {
            assert_eq!(
                left_for(
                    &[("shelf.h", shelf), ("uses.cpp", uses)],
                    "uses.cpp",
                    "held"
                ),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn a_value_that_is_made_means_the_constructor_that_can_be_given_as_much() {
        let made = |language: &str, declares: &str, uses: &str| -> Vec<u32> {
            let path = match language {
                "java" => "Shelf.java",
                _ => "shelf.cpp",
            };
            let project = tempfile::tempdir().expect("a directory");
            std::fs::write(project.path().join(path), declares).expect("a file");
            let store = Symbols::open_in_memory().expect("a store");
            symbols::build(project.path(), 2, &store).expect("the build");
            let start = uses.find('^').expect("the mark");
            let surroundings = Surroundings::new(project.path(), None, None);
            let parsed = ParsedText::read(language, uses.replacen('^', "", 1))
                .expect("the text parses")
                .expect("a language whose names are followed");
            let meaning = Meaning::new(&store, &surroundings, "uses", &parsed);
            let Some(given) = meaning.given_to_a_constructor(start) else {
                return Vec::new();
            };
            let class = store
                .types_named(language, "Shelf", 2)
                .expect("the types")
                .pop()
                .expect("the class");
            let mut lines: Vec<u32> = constructors_of(&store, &class, given)
                .expect("an answer")
                .into_iter()
                .map(|one| one.line)
                .collect();
            lines.sort_unstable();
            lines
        };
        let java = "class Shelf {\n    Shelf() {}\n    Shelf(int one) {}\n    \
                    Shelf(String one) {}\n    Shelf(int one, int two) {}\n    \
                    Shelf(int... many) {}\n}\n";
        for (body, expected) in [
            ("new ^Shelf();", vec![2]),
            ("new ^Shelf(1);", vec![3, 4]),
            ("new ^Shelf(1, 2);", vec![5]),
            ("new ^Shelf(1, 2, 3);", vec![6]),
            ("^Shelf held;", vec![]),
        ] {
            let uses = format!("class Uses {{ void f() {{ {body} }} }}\n");
            assert_eq!(made("java", java, &uses), expected, "{body}");
        }
        let cpp = "class Shelf {\n public:\n    Shelf();\n    Shelf(int one, int two = 2);\n};\n\
                   Shelf::Shelf(int one, int two) {}\n";
        for (body, expected) in [
            ("use(^Shelf());", vec![3]),
            ("use(^Shelf(1));", vec![6]),
            ("use(new ^Shelf(1, 2));", vec![6]),
            ("^Shelf held(1);", vec![]),
        ] {
            let uses = format!("void f() {{ {body} }}\n");
            assert_eq!(made("cpp", cpp, &uses), expected, "{body}");
        }
    }

    #[test]
    fn what_a_java_constructor_calls_is_one_of_its_own_class_or_of_the_one_it_extends() {
        for (body, expected) in [
            ("^this(1);", "a/src/shop/Uses.java:3"),
            ("^super(1);", "a/src/far/Shelf.java:2"),
        ] {
            let uses = format!(
                "package shop;\nimport far.Shelf;\nclass Uses extends Shelf {{ Uses() {{ {body} }} }}\n"
            );
            assert_eq!(in_java("a/src/shop/Uses.java", &uses), expected, "{body}");
        }
    }

    const RUST_CRATES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\n    \"near\",\n    \"far\",\n    \"shop\",\n]\n",
        ),
        ("near/Cargo.toml", "[package]\nname = \"near\"\n"),
        (
            "near/src/lib.rs",
            "mod shelf;\npub mod bins;\npub use shelf::Shelf;\npub use shelf::sweep as swept;\n\
             pub mod prelude {\n    pub use crate::bins::Bin;\n}\n",
        ),
        (
            "near/src/shelf.rs",
            "pub struct Shelf;\npub fn sweep() {}\n",
        ),
        (
            "near/src/bins.rs",
            "pub use super::shelf::*;\npub struct Bin;\n",
        ),
        ("far/Cargo.toml", "[package]\nname = \"far\"\n"),
        (
            "far/src/lib.rs",
            "pub struct Shelf;\npub struct Bin;\npub fn sweep() {}\npub type Result = u8;\n\
             pub use near::bins as handed_on;\n",
        ),
        ("shop/Cargo.toml", "[package]\nname = \"shop\"\n"),
    ];

    fn in_rust(uses: &str) -> String {
        let mut files = RUST_CRATES.to_vec();
        files.push(("shop/src/lib.rs", uses));
        meant(&files)
    }

    #[test]
    fn a_rust_name_is_followed_through_what_hands_it_on() {
        for (uses, expected) in [
            (
                "use near::Shelf;\nfn f(x: ^Shelf) {}\n",
                "near/src/shelf.rs:1",
            ),
            ("use far::Shelf;\nfn f(x: ^Shelf) {}\n", "far/src/lib.rs:1"),
            ("fn f(x: near::^Shelf) {}\n", "near/src/shelf.rs:1"),
            ("use near::^Shelf;\n", "near/src/shelf.rs:1"),
            (
                "use near::{bins::{^Shelf as Other}};\n",
                "near/src/shelf.rs:1",
            ),
            (
                "use near::swept as other;\nfn f() { ^other(); }\n",
                "near/src/shelf.rs:2",
            ),
            (
                "use near::bins::*;\nfn f(x: ^Shelf) {}\n",
                "near/src/shelf.rs:1",
            ),
            (
                "use far::handed_on::Bin;\nfn f(x: ^Bin) {}\n",
                "near/src/bins.rs:2",
            ),
            (
                "use near::bins;\nfn f(x: bins::^Bin) {}\n",
                "near/src/bins.rs:2",
            ),
            (
                "fn f() { use far::Bin; let held: ^Bin; }\n",
                "far/src/lib.rs:2",
            ),
            (
                "use far::Bin;\nstruct Shelf;\nmod tests {\n    use super::*;\n    \
                 fn f(x: ^Shelf) {}\n}\n",
                "shop/src/lib.rs:2",
            ),
            (
                "use far::sweep;\nfn f() { call!(held, ^sweep()); }\n",
                "far/src/lib.rs:3",
            ),
        ] {
            assert_eq!(in_rust(uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_rust_name_the_file_does_not_account_for_is_not_picked() {
        for (uses, expected) in [
            ("fn f(x: ^Shelf) {}\n", CANNOT_TELL),
            ("use near::Shelf;\nfn f<Shelf>(x: ^Shelf) {}\n", CANNOT_TELL),
            (
                "use far::sweep;\nfn f(sweep: u8) { g(^sweep); }\n",
                CANNOT_TELL,
            ),
            (
                "use near::Shelf;\nmod inner {\n    fn f(x: ^Shelf) {}\n}\n",
                CANNOT_TELL,
            ),
            (
                "use far::*;\nuse near::*;\nfn f(x: ^Shelf) {}\n",
                CANNOT_TELL,
            ),
            (
                "use far::sweep;\nstruct Held;\nimpl Held { fn ^sweep(&self) {} }\n",
                CANNOT_TELL,
            ),
            (
                "use serde::Shelf;\nfn f(x: ^Shelf) {}\n",
                "outside: Shelf in serde",
            ),
            (
                "use serde::de::*;\nfn f(x: ^Shelf) {}\n",
                "perhaps: Shelf in serde::de",
            ),
            ("fn f(x: ^Result) {}\n", "outside: Result in std::result"),
            ("fn f() { ^println!(); }\n", "outside: println! in std"),
        ] {
            assert_eq!(in_rust(uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_rust_module_is_the_file_it_is_written_in() {
        for (uses, expected) in [
            ("use near::^bins;\n", "near/src/bins.rs:1"),
            ("use near::^bins::Bin;\n", "near/src/bins.rs:1"),
            ("fn f(x: near::^bins::Bin) {}\n", "near/src/bins.rs:1"),
            ("use near::^prelude;\n", "near/src/lib.rs:5"),
            ("use ^near::Shelf;\n", "near/src/lib.rs:1"),
            ("fn f() { ^near::made(); }\n", "near/src/lib.rs:1"),
            ("use ^serde::Shelf;\n", "perhaps:  in serde"),
            ("fn f() { ^near(); }\n", CANNOT_TELL),
        ] {
            assert_eq!(in_rust(uses), expected, "{uses}");
        }
        assert_eq!(
            meant(&[
                ("Cargo.toml", "[package]\nname = \"shop\"\n"),
                ("src/lib.rs", "mod ^shelf;\n"),
                ("src/shelf.rs", "pub fn sweep() {}\n"),
            ]),
            "src/shelf.rs:1"
        );
    }

    #[test]
    fn a_rust_variant_brought_in_by_its_enum_is_the_one_of_that_enum() {
        let kinds = "pub enum Kind { One, Some(u8) }\npub enum Other { Two, Some(u8) }\n";
        for (uses, expected) in [
            (
                "use self::Kind::*;\nfn f() { ^Some(1); }\n",
                "shop/src/lib.rs:1",
            ),
            (
                "use self::Kind::*;\nfn f() { ^One; }\n",
                "shop/src/lib.rs:1",
            ),
            (
                "use self::Kind::*;\nfn f() { ^None; }\n",
                "outside: None in std::option::Option",
            ),
            (
                "use self::Other::Two;\nfn f() { ^Two; }\n",
                "shop/src/lib.rs:2",
            ),
            (
                "fn f() { ^Some(1); }\n",
                "outside: Some in std::option::Option",
            ),
            (
                "fn f(x: u8) { match x { Some(1) if x == ^Some(2) => {} } }\n",
                "outside: Some in std::option::Option",
            ),
        ] {
            assert_eq!(in_rust(&format!("{kinds}{uses}")), expected, "{uses}");
        }
    }

    #[test]
    fn a_rust_derive_is_a_macro_and_never_a_type_called_the_same() {
        for (uses, expected) in [
            (
                "#[derive(Clone, ^Debug)]\nstruct Debug;\n",
                "outside: Debug! in std::fmt, Debug in std::fmt",
            ),
            (
                "use serde::Shelf;\n#[derive(^Shelf)]\nstruct Held;\n",
                "outside: Shelf! in serde, Shelf in serde",
            ),
            (
                "#[derive(serde::^Shelf)]\nstruct Shelf;\n",
                "outside: Shelf! in serde, Shelf in serde",
            ),
            ("#[derive(^Shelf)]\nstruct Shelf;\n", "outside: "),
            (
                "fn f() { let vec = 1; ^vec![vec]; }\n",
                "outside: vec! in std",
            ),
        ] {
            assert_eq!(in_rust(uses), expected, "{uses}");
        }
    }

    #[test]
    fn rust_modules_that_glob_each_other_end() {
        assert_eq!(
            meant(&[
                ("Cargo.toml", "[package]\nname = \"shop\"\n"),
                (
                    "src/lib.rs",
                    "mod one;\nmod two;\nuse one::*;\nfn f(x: ^Shelf) {}\n"
                ),
                ("src/one.rs", "pub use crate::two::*;\n"),
                ("src/two.rs", "pub use crate::one::*;\npub struct Shelf;\n"),
            ]),
            "src/two.rs:2"
        );
    }

    #[test]
    fn a_bare_go_name_is_the_one_of_its_own_package() {
        let files = |path: &str, uses: &str| {
            meant(&[
                ("go.mod", "module example.com/shop\n"),
                (
                    "near/shelf.go",
                    "package near\n\ntype Shelf struct{ Size int }\n",
                ),
                ("far/shelf.go", "package far\n\ntype Shelf struct{}\n"),
                (
                    "near/shelf_test.go",
                    "package near_test\n\ntype Shelf struct{}\n",
                ),
                (path, uses),
            ])
        };
        for (path, uses, expected) in [
            (
                "near/uses.go",
                "package near\n\nfunc f(x ^Shelf) {}\n",
                "near/shelf.go:3",
            ),
            (
                "far/uses.go",
                "package far\n\nfunc f(x ^Shelf) {}\n",
                "far/shelf.go:3",
            ),
            (
                "other/uses.go",
                "package other\n\nfunc f(x ^Shelf) {}\n",
                CANNOT_TELL,
            ),
            (
                "near/uses.go",
                "package near\n\nfunc f(Shelf int) { g(^Shelf) }\n",
                CANNOT_TELL,
            ),
            (
                "near/uses.go",
                "package near\n\nfunc f() { g(T{^Shelf: 1}) }\n",
                CANNOT_TELL,
            ),
            (
                "near/uses.go",
                "package near\n\nimport \"example.com/shop/far\"\n\nfunc f(x far.^Shelf) {}\n",
                "far/shelf.go:3",
            ),
            (
                "near/uses.go",
                "package near\n\nimport \"net/http\"\n\nfunc f() { http.^Get(\"\") }\n",
                "outside: Get in net/http",
            ),
            (
                "near/uses.go",
                "package near\n\nfunc f() { ^append(nil) }\n",
                "outside: append in builtin",
            ),
        ] {
            assert_eq!(files(path, uses), expected, "{path}: {uses}");
        }
    }
}
