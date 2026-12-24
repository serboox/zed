use std::collections::HashSet;
use std::path::Path;

use semantic_index::go_packages;
use semantic_index::includes::Spelled;
use semantic_index::languages;
use semantic_index::modules;
use semantic_index::said::{What, said_in_text};
use semantic_index::unknown_names::{
    Imported, UnknownNames, exports_written_in, imports_written_in, is_a_script,
};

use crate::Definition;

/// A line to insert into a buffer, and where it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Insertion {
    /// A byte offset in the buffer, always at the start of a line.
    pub(crate) at: usize,
    /// What goes there, each line ending in a newline of its own.
    pub(crate) text: String,
}

/// What it takes to use a name of another file, module or package in this one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Import {
    Go {
        path: String,
        alias: Option<String>,
    },
    /// The whole path of a class: `shop.stock.Shelf`.
    Java(String),
    Python {
        module: String,
        what: Imported,
        known_as: String,
    },
    Rust {
        /// The whole of it: `crate::stock::Shelf`.
        path: String,
        known_as: String,
        /// The module inside the file that has the use for it.
        within: Vec<String>,
    },
    Script {
        module: String,
        what: Imported,
        known_as: String,
    },
    Include(Spelled),
}

impl Import {
    /// The line that brings it, or what it adds to one that is there already.
    pub(crate) fn insertion(&self, language: &str, text: &str) -> Option<Insertion> {
        match self {
            Self::Go { path, alias } => go_import(text, path, alias.as_deref()),
            Self::Java(path) => java_import(text, path),
            Self::Python {
                module,
                what,
                known_as,
            } => python_import(text, module, what, known_as),
            Self::Rust {
                path,
                known_as,
                within,
            } => rust_use(text, path, known_as, within),
            Self::Script {
                module,
                what,
                known_as,
            } => script_import(language, text, module, what, known_as),
            Self::Include(spelled) => include(language, text, spelled),
        }
    }

    /// The package, the module or the file it comes from.
    pub(crate) fn comes_from(&self) -> &str {
        match self {
            Self::Go { path, .. } => path,
            Self::Java(path) => path.rsplit_once('.').map_or("", |(package, _)| package),
            Self::Rust { path, .. } => path.rsplit_once("::").map_or(path, |(module, _)| module),
            Self::Python { module, .. } | Self::Script { module, .. } => module,
            Self::Include(spelled) => &spelled.path,
        }
    }
}

/// The import line a name needs to resolve where it is being written, or
/// nothing where that cannot be worked out with confidence.
///
/// Nothing is both the common answer and the safe one. A name whose import
/// this cannot derive is left as the bare name the index has always offered,
/// which is a file the reader knows how to finish. A wrong import is a file
/// that fails to compile for a second reason the reader now has to tell apart
/// from the first.
///
/// `buffer_text` is the buffer as it stands *after* the name was inserted,
/// because that is when this is asked: a name the reader has just written into
/// a `use` line, or into a declaration of their own, is already in scope by the
/// time this looks.
pub(crate) fn needed_for(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
) -> Option<Insertion> {
    if declared.path == written_in {
        return None;
    }
    match (suffix_of(&declared.path), suffix_of(written_in)) {
        (Some("java"), Some("java")) => java(root, declared, buffer_text),
        (Some("rs"), Some("rs")) => rust(root, declared, written_in, buffer_text),
        (Some("py"), Some("py")) => python(root, declared, written_in, buffer_text),
        _ => script(root, declared, written_in, buffer_text),
    }
}

/// The line a declaration starts on, where an import can bring what it declares.
fn importable_line(root: &Path, declared: &Definition) -> Option<String> {
    let declaring_line = line_of(root, &declared.path, declared.line)?;
    // The index records where a declaration was when the file was last read.
    // A line that no longer holds the name means the file has moved on, and
    // every judgement below is about a line that is no longer the declaration.
    // A declaration that is not at the left margin is inside something else --
    // a method of a type, a function of a class -- and no import brings it in.
    let is_the_one = declaring_line.contains(&declared.name);
    (is_the_one && !declaring_line.starts_with([' ', '\t'])).then_some(declaring_line)
}

/// The path by which a file reaches what another one declares, in its own crate or in one
/// it depends on.
pub(crate) fn rust_path_of(root: &Path, declared: &Definition, written_in: &str) -> Option<String> {
    let declaring_line = importable_line(root, declared)?;
    let name = declared.name.as_str();
    let there = placed(root, &declared.path)?;
    let here = placed(root, written_in)?;

    if there.crate_name == here.crate_name {
        if there.module == here.module {
            return None;
        }
        // Every module of a crate is inside its root and sees what is private there.
        if !visible_within_its_crate(&declaring_line) && !there.module.is_empty() {
            return None;
        }
        let mut segments = vec!["crate".to_string()];
        segments.extend(there.module.iter().cloned());
        segments.push(name.to_string());
        return Some(segments.join("::"));
    }
    // Adding a dependency is not something accepting a completion may do,
    // so a crate this one does not already depend on is left alone.
    if !visible_outside_its_crate(&declaring_line) || !depends_on(&here.manifest, &there.crate_name)
    {
        return None;
    }
    // Only what the crate root itself offers. The module a name is
    // declared in is private more often than not in a workspace this
    // shape, and a path through a private module does not compile -- so
    // the derived path is only trusted where the root re-exports the name.
    if !there.module.is_empty() {
        let lib = std::fs::read(root.join(&there.lib_root)).ok()?;
        let offered = modules::re_exports_of(&lib, &grammar("rust")?)?;
        if !offered.contains_key(name) {
            return None;
        }
    }
    Some(format!("{}::{name}", there.crate_name))
}

fn rust(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
) -> Option<Insertion> {
    let grammar = grammar("rust")?;
    let name = declared.name.as_str();
    let path = rust_path_of(root, declared, written_in)?;
    let (brought_in, globs) = modules::imports_of(buffer_text.as_bytes(), &grammar)?;
    if brought_in.contains_key(name) {
        return None;
    }
    let (module_path, _) = path.rsplit_once("::")?;
    if globs.iter().any(|glob| glob.as_str() == module_path) {
        return None;
    }
    if declared_at_the_top_of(buffer_text, &grammar, "rust").contains(name) {
        return None;
    }

    rust_use(buffer_text, &path, name, &[])
}

fn rust_use(text: &str, path: &str, known_as: &str, within: &[String]) -> Option<Insertion> {
    let tree = parsed(text, &grammar("rust")?)?;
    let scope = module_inside(tree.root_node(), text, within)?;
    let (module, name) = path.rsplit_once("::").unwrap_or(("", path));
    let written = known_by(name, known_as);
    if let Some(at) = end_of_a_rust_list(scope, text, module) {
        return Some(Insertion {
            at,
            text: format!(", {written}"),
        });
    }
    let line = match module.is_empty() {
        true => format!("use {written};"),
        false => format!("use {module}::{written};"),
    };
    let existing = existing_rust_uses(scope, text);
    let place = place_among_uses(path);
    if within.is_empty() {
        let first_line = first_line_of_rust_code(text);
        return Some(placed_among(
            text,
            &existing,
            &place,
            format!("{line}\n"),
            first_line,
        ));
    }

    let first = existing
        .first()
        .map(|first| first.start)
        .or_else(|| scope.named_child(0).map(|first| first.start_byte()));
    let indent = first
        .and_then(|first| text.get(line_start_of(text, first)..first))
        .filter(|before| before.trim().is_empty())
        .unwrap_or("    ");
    if !existing.is_empty() {
        let line = format!("{indent}{line}\n");
        return Some(placed_among(text, &existing, &place, line, 0));
    }
    let opened_at = scope.start_byte() + 1;
    if !line_at(text, opened_at).trim().is_empty() {
        return Some(Insertion {
            at: opened_at,
            text: format!(" {line}"),
        });
    }
    Some(Insertion {
        at: line_end_after(text, opened_at),
        text: format!("{indent}{line}\n\n"),
    })
}

/// The formatter puts what is near before the other crates.
fn place_among_uses(path: &str) -> String {
    let place = match path.split("::").next() {
        Some("self") => 0,
        Some("super") => 1,
        Some("crate") => 2,
        _ => 3,
    };
    format!("{place}{path}")
}

/// The body of the module that these names lead to inside one file, which is all of it
/// where there are none.
fn module_inside<'tree>(
    root: tree_sitter::Node<'tree>,
    text: &str,
    within: &[String],
) -> Option<tree_sitter::Node<'tree>> {
    let mut scope = root;
    for name in within {
        let mut walking = scope.walk();
        let module = scope.named_children(&mut walking).find(|child| {
            child.kind() == "mod_item"
                && child
                    .child_by_field_name("name")
                    .is_some_and(|named| named.utf8_text(text.as_bytes()) == Ok(name.as_str()))
        })?;
        scope = module.child_by_field_name("body")?;
    }
    Some(scope)
}

/// The end of the last name in `use module::{One, Two};`.
fn end_of_a_rust_list(scope: tree_sitter::Node, text: &str, module: &str) -> Option<usize> {
    let mut walking = scope.walk();
    scope
        .named_children(&mut walking)
        .filter(|child| child.kind() == "use_declaration")
        // One that hands its names on, or that is there for some builds only.
        .filter(|child| {
            child.named_child(0).map(|first| first.kind()) != Some("visibility_modifier")
                && child.prev_named_sibling().map(|before| before.kind()) != Some("attribute_item")
        })
        .find_map(|child| {
            let argument = child
                .child_by_field_name("argument")
                .filter(|argument| argument.kind() == "scoped_use_list")?;
            let path = argument.child_by_field_name("path")?;
            if path.utf8_text(text.as_bytes()) != Ok(module) {
                return None;
            }
            let list = argument.child_by_field_name("list")?;
            let mut names = list.walk();
            list.named_children(&mut names)
                .filter(|name| !name.kind().ends_with("comment"))
                .last()
                .map(|last| last.end_byte())
        })
}

fn known_by(name: &str, known_as: &str) -> String {
    match name == known_as {
        true => name.to_string(),
        false => format!("{name} as {known_as}"),
    }
}

fn python(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
) -> Option<Insertion> {
    let grammar = grammar("python")?;
    let name = declared.name.as_str();
    let there = python_module_of(root, declared)?;
    if Some(&there) == python_module(root, written_in).as_ref() {
        return None;
    }

    let brought_in = python_imports(buffer_text, &grammar)?;
    if brought_in.names.contains(name) {
        return None;
    }
    if brought_in.wildcards.iter().any(|module| module == &there) {
        return None;
    }
    if declared_at_the_top_of(buffer_text, &grammar, "python").contains(name) {
        return None;
    }

    python_import(
        buffer_text,
        &there,
        &Imported::Named(name.to_string()),
        name,
    )
}

/// The module that `declared` is imported from.
pub(crate) fn python_module_of(root: &Path, declared: &Definition) -> Option<String> {
    importable_line(root, declared)?;
    python_module(root, &declared.path)
}

fn python_import(text: &str, module: &str, what: &Imported, known_as: &str) -> Option<Insertion> {
    let grammar = grammar("python")?;
    let line = match what {
        Imported::Named(name) => {
            let written = known_by(name, known_as);
            if let Some(at) = end_of_the_names_from(text, module, &grammar) {
                return Some(Insertion {
                    at,
                    text: format!(", {written}"),
                });
            }
            format!("from {module} import {written}\n")
        }
        _ if module.split('.').next() == Some(known_as) => format!("import {module}\n"),
        _ => format!("import {module} as {known_as}\n"),
    };
    let brought_in = python_imports(text, &grammar)?;
    Some(placed_among(
        text,
        &brought_in.existing,
        module,
        line,
        first_line_of_python_code(text, &grammar),
    ))
}

/// The end of the last name in `from module import one, two`.
fn end_of_the_names_from(
    text: &str,
    module: &str,
    grammar: &tree_sitter::Language,
) -> Option<usize> {
    let tree = parsed(text, grammar)?;
    let mut walking = tree.root_node().walk();
    tree.root_node()
        .named_children(&mut walking)
        .filter(|child| child.kind() == "import_from_statement")
        .filter(|child| {
            child
                .child_by_field_name("module_name")
                .is_some_and(|named| named.utf8_text(text.as_bytes()) == Ok(module))
        })
        .find_map(|child| {
            let mut names = child.walk();
            child
                .children_by_field_name("name", &mut names)
                .last()
                .map(|last| last.end_byte())
        })
}

fn java(root: &Path, declared: &Definition, buffer_text: &str) -> Option<Insertion> {
    let grammar = grammar("java")?;
    let name = declared.name.as_str();
    let there = java_package_of(root, declared)?;
    if there == java_package_said_in(buffer_text) {
        return None;
    }
    let is_brought_in = said_in_text("java", buffer_text)
        .iter()
        .any(|said| match said.what {
            What::Imports => said.name == name,
            What::ImportsAll => said.means == there,
            _ => false,
        });
    if is_brought_in || declared_at_the_top_of(buffer_text, &grammar, "java").contains(name) {
        return None;
    }

    java_import(buffer_text, &format!("{there}.{name}"))
}

/// The package that others import `declared` from.
pub(crate) fn java_package_of(root: &Path, declared: &Definition) -> Option<String> {
    if declared.owner.is_some() {
        return None;
    }
    let source = std::fs::read_to_string(root.join(&declared.path)).ok()?;
    if !declares_a_public_java_type(&source, &declared.name, &grammar("java")?) {
        return None;
    }
    // What has no package cannot be imported.
    Some(java_package_said_in(&source)).filter(|package| !package.is_empty())
}

pub(crate) fn java_package_said_in(text: &str) -> String {
    said_in_text("java", text)
        .into_iter()
        .find(|said| said.what == What::Package)
        .map(|said| said.means)
        .unwrap_or_default()
}

fn java_import(buffer_text: &str, path: &str) -> Option<Insertion> {
    let tree = parsed(buffer_text, &grammar("java")?)?;
    let mut existing = Vec::new();
    let mut after_the_package = 0;
    let mut walking = tree.root_node().walk();
    for child in tree.root_node().named_children(&mut walking) {
        match child.kind() {
            "package_declaration" => {
                after_the_package = line_end_after(buffer_text, child.end_byte());
            }
            "import_declaration" => {
                let written = child.utf8_text(buffer_text.as_bytes()).ok()?;
                let path = written.trim_start_matches("import").trim();
                if !path.starts_with("static ") {
                    existing.push(Existing {
                        start: child.start_byte(),
                        end: child.end_byte(),
                        key: path.trim_end_matches(';').trim().to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    while after_the_package < buffer_text.len()
        && line_at(buffer_text, after_the_package).trim().is_empty()
    {
        after_the_package = line_end_after(buffer_text, after_the_package);
    }
    Some(placed_among(
        buffer_text,
        &existing,
        path,
        format!("import {path};\n"),
        after_the_package,
    ))
}

fn declares_a_public_java_type(source: &str, name: &str, grammar: &tree_sitter::Language) -> bool {
    let Some(tree) = parsed(source, grammar) else {
        return false;
    };
    let mut walking = tree.root_node().walk();
    tree.root_node().named_children(&mut walking).any(|child| {
        let is_the_one = child
            .child_by_field_name("name")
            .and_then(|named| named.utf8_text(source.as_bytes()).ok())
            == Some(name);
        let mut modifiers = child.walk();
        is_the_one
            && child
                .children(&mut modifiers)
                .filter(|part| part.kind() == "modifiers")
                .any(|part| {
                    let mut each = part.walk();
                    part.children(&mut each).any(|one| one.kind() == "public")
                })
    })
}

/// What a Go name of another package needs where it was written without one: the
/// package in front of it, and the import where the file has none yet.
pub(crate) fn for_a_go_name(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
    name_at: usize,
) -> Vec<Insertion> {
    qualified_in_go(root, declared, written_in, buffer_text, name_at).unwrap_or_default()
}

fn qualified_in_go(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
    name_at: usize,
) -> Option<Vec<Insertion>> {
    if !semantic_index::dependencies::is_offered_by_its_go_package(declared) {
        return None;
    }
    let source = std::fs::read_to_string(root.join(&declared.path)).ok()?;
    let package = go_packages::package_said_in(&source).filter(|package| *package != "main")?;
    let (there, here) = (directory_of(&declared.path), directory_of(written_in));
    if there == here && go_packages::package_said_in(buffer_text) == Some(package) {
        return None;
    }
    let grammar = go_packages::grammar()?;
    if is_being_given_in_go(buffer_text, name_at)
        || !is_a_go_name_of_its_own(buffer_text, name_at, grammar)
    {
        return None;
    }
    let import_path = go_import_path(root, there, here)?;
    if buffer_text.contains(&format!(". \"{import_path}\"")) {
        return None;
    }
    let imports = go_packages::imports_of(buffer_text, grammar);
    let last_of_the_path = go_packages::package_name_of(&import_path);
    let mut insertions = Vec::new();
    let qualifier = match imports.iter().find(|import| import.path == import_path) {
        Some(import) if Some(import.binds.as_str()) != last_of_the_path => import.binds.as_str(),
        Some(_) => package,
        // Another package of this name is imported, and which of the two gives way is
        // not for a completion to say.
        None if go_packages::any_import_binds(&imports, package) => return None,
        None => {
            let alias = (last_of_the_path != Some(package)).then_some(package);
            insertions.extend(go_import(buffer_text, &import_path, alias));
            package
        }
    };
    insertions.push(Insertion {
        at: name_at,
        text: format!("{qualifier}."),
    });
    Some(insertions)
}

/// Whether the name at `at` follows `func`, `type` or the like. The declaration is not
/// whole yet as its name is written, and the grammar makes nothing of it.
fn is_being_given_in_go(text: &str, at: usize) -> bool {
    let before = text
        .get(line_start_of(text, at)..at)
        .unwrap_or_default()
        .trim();
    let is_a_method = before
        .strip_prefix("func")
        .map(str::trim_start)
        .and_then(|receiver| receiver.strip_prefix('(')?.strip_suffix(')'))
        .is_some_and(|receiver| !receiver.contains(['(', ')']));
    is_a_method || matches!(before, "func" | "type" | "var" | "const" | "package")
}

/// Whether the name at `at` stands for something declared elsewhere, and is not a
/// member, the key of a literal or a name being given right there.
fn is_a_go_name_of_its_own(text: &str, at: usize, grammar: &tree_sitter::Language) -> bool {
    let Some(tree) = parsed(text, grammar) else {
        return false;
    };
    let Some(node) = tree.root_node().named_descendant_for_byte_range(at, at + 1) else {
        return false;
    };
    let Some(parent) = node.parent() else {
        return false;
    };
    let is_first_in =
        |inner: tree_sitter::Node, outer: Option<tree_sitter::Node>, kinds: &[&str]| {
            outer.is_some_and(|outer| {
                kinds.contains(&outer.kind()) && outer.named_child(0) == Some(inner)
            })
        };
    match (node.kind(), parent.kind()) {
        ("type_identifier", "qualified_type") => false,
        ("type_identifier", "type_spec" | "type_alias") => {
            parent.child_by_field_name("name") != Some(node)
        }
        ("type_identifier", _) => true,
        (
            "identifier",
            "function_declaration"
            | "parameter_declaration"
            | "variadic_parameter_declaration"
            | "type_parameter_declaration"
            | "var_spec"
            | "const_spec"
            | "package_clause",
        ) => false,
        ("identifier", "selector_expression") => {
            parent.child_by_field_name("operand") == Some(node)
        }
        ("identifier", "literal_element") => {
            !is_first_in(parent, parent.parent(), &["keyed_element"])
        }
        ("identifier", "expression_list") => !is_first_in(
            parent,
            parent.parent(),
            &["short_var_declaration", "range_clause"],
        ),
        ("identifier", _) => true,
        _ => false,
    }
}

/// How a file in the directory `here` imports the package in the directory `there`.
fn go_import_path(root: &Path, there: &str, here: &str) -> Option<String> {
    let (its_module, its_directory, _) = go_module_above(root, there)?;
    let (own_module, own_directory, own_manifest) = go_module_above(root, here)?;
    let is_reachable = its_directory == own_directory
        || own_manifest.contains(&its_module)
        || root.join("go.work").is_file();
    if !is_reachable {
        return None;
    }
    let path_of = |module: &str, module_directory: &str, directory: &str| {
        let below = directory
            .strip_prefix(module_directory)
            .unwrap_or(directory)
            .trim_matches('/');
        match below.is_empty() {
            true => module.to_string(),
            false => format!("{module}/{below}"),
        }
    };
    let import_path = path_of(&its_module, &its_directory, there);
    let asking = path_of(&own_module, &own_directory, here);
    let is_built = !import_path
        .split('/')
        .any(|part| part == "vendor" || part == "testdata");
    (is_built && go_packages::may_import(&asking, &import_path)).then_some(import_path)
}

/// The path, the directory and the text of the `go.mod` a directory belongs to.
fn go_module_above(root: &Path, directory: &str) -> Option<(String, String, String)> {
    let mut directory = directory.to_string();
    loop {
        if let Ok(manifest) = std::fs::read_to_string(root.join(&directory).join("go.mod")) {
            let path = manifest
                .lines()
                .find_map(|line| line.trim().strip_prefix("module "))?
                .split("//")
                .next()?
                .trim()
                .trim_matches('"')
                .to_string();
            return Some((path, directory, manifest));
        }
        if directory.is_empty() {
            return None;
        }
        directory = directory_of(&directory).to_string();
    }
}

struct GoSpec {
    start: usize,
    end: usize,
    path: String,
}

/// The import of a Go package, in the block of imports where the file has one, beside
/// those it is most like and in their order.
pub(crate) fn go_import(text: &str, import_path: &str, alias: Option<&str>) -> Option<Insertion> {
    let spec = match alias {
        Some(alias) => format!("{alias} \"{import_path}\""),
        None => format!("\"{import_path}\""),
    };
    let tree = parsed(text, go_packages::grammar()?)?;
    let mut after_the_package = None;
    let mut last_import = None;
    let mut block = None;
    let mut walking = tree.root_node().walk();
    for child in tree.root_node().named_children(&mut walking) {
        match child.kind() {
            "package_clause" => after_the_package = Some(child.end_byte()),
            "import_declaration" => {
                last_import = Some(child.end_byte());
                if let Some(list) = child
                    .named_child(0)
                    .filter(|list| list.kind() == "import_spec_list")
                {
                    block = Some(list);
                }
            }
            _ => {}
        }
    }
    let Some(block) = block else {
        let (at, before) = match last_import {
            Some(end) => (line_end_after(text, end), ""),
            None => (line_end_after(text, after_the_package?), "\n"),
        };
        let ends_a_line = text.get(..at).is_some_and(|above| above.ends_with('\n'));
        let first = if ends_a_line { "" } else { "\n" };
        return Some(Insertion {
            at,
            text: format!("{first}{before}import {spec}\n"),
        });
    };

    let mut groups: Vec<Vec<GoSpec>> = Vec::new();
    let mut walking = block.walk();
    for child in block.named_children(&mut walking) {
        if child.kind() != "import_spec" {
            continue;
        }
        let path = child
            .child_by_field_name("path")
            .and_then(|path| path.utf8_text(text.as_bytes()).ok())
            .unwrap_or_default()
            .trim_matches(['"', '`'])
            .to_string();
        let one = GoSpec {
            start: child.start_byte(),
            end: child.end_byte(),
            path,
        };
        let is_beside_the_last = groups
            .last()
            .and_then(|group| group.last())
            .and_then(|last| text.get(last.end..one.start))
            .is_some_and(|between| between.matches('\n').count() < 2);
        match groups.last_mut() {
            Some(group) if is_beside_the_last => group.push(one),
            _ => groups.push(vec![one]),
        }
    }
    if !text.get(block.byte_range())?.contains('\n') {
        let last = groups.last().and_then(|group| group.last());
        return Some(match last {
            Some(last) => Insertion {
                at: last.end,
                text: format!("; {spec}"),
            },
            None => Insertion {
                at: block.start_byte() + 1,
                text: spec,
            },
        });
    }

    let has_a_host = |path: &str| {
        path.split('/')
            .next()
            .is_some_and(|first| first.contains('.'))
    };
    let in_common = |path: &str| {
        path.split('/')
            .zip(import_path.split('/'))
            .take_while(|(one, other)| one == other)
            .count()
    };
    let most_alike = groups
        .iter()
        .enumerate()
        .map(|(at, group)| {
            let shared = group.iter().map(|one| in_common(&one.path)).max();
            (shared.unwrap_or(0), at)
        })
        .filter(|(shared, _)| *shared > 0)
        .max_by_key(|(shared, at)| (*shared, std::cmp::Reverse(*at)))
        .map(|(_, at)| at)
        .or_else(|| {
            groups.iter().rposition(|group| {
                group
                    .iter()
                    .all(|one| has_a_host(&one.path) == has_a_host(import_path))
            })
        });
    let Some(group) = most_alike.and_then(|at| groups.get(at)) else {
        return Some(match (groups.first(), groups.last()) {
            (Some(first), _) if !has_a_host(import_path) => Insertion {
                at: line_start_of(text, first.first()?.start),
                text: format!("\t{spec}\n\n"),
            },
            (_, Some(last)) => Insertion {
                at: line_end_after(text, last.last()?.end),
                text: format!("\n\t{spec}\n"),
            },
            _ => Insertion {
                at: line_end_after(text, block.start_byte()),
                text: format!("\t{spec}\n"),
            },
        });
    };
    let is_in_order = group.windows(2).all(|pair| pair[0].path <= pair[1].path);
    let after = group
        .iter()
        .find(|one| is_in_order && one.path.as_str() > import_path);
    let at = match after {
        Some(after) => line_start_of(text, after.start),
        None => line_end_after(text, group.last()?.end),
    };
    Some(Insertion {
        at,
        text: format!("\t{spec}\n"),
    })
}

pub(crate) fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn script(
    root: &Path,
    declared: &Definition,
    written_in: &str,
    buffer_text: &str,
) -> Option<Insertion> {
    let language = languages::claiming(written_in).filter(|language| is_a_script(language))?;
    let name = declared.name.as_str();
    let unknown = UnknownNames::in_text(language, buffer_text).ok()?;
    if !unknown.names.iter().any(|one| one.name == name) {
        return None;
    }
    let what = script_offers(root, &declared.path, name)?;
    let module = script_module_of(root, &declared.path, written_in, buffer_text)?;
    script_import(language, buffer_text, &module, &what, name)
}

/// How the script at `path` lets others import `name`, where it does.
pub(crate) fn script_offers(root: &Path, path: &str, name: &str) -> Option<Imported> {
    let language = languages::claiming(path).filter(|language| is_a_script(language))?;
    let source = std::fs::read_to_string(root.join(path)).ok()?;
    exports_written_in(language, &source)
        .into_iter()
        .find(|(offered, _)| offered == name)
        .map(|(_, what)| what)
}

pub(crate) const ENDINGS_OF_SCRIPTS: &[&str] = &[
    ".d.ts", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs",
];

/// `src/stock/shelf` for `src/stock/shelf.ts`, and `src/stock` for the index of it.
pub(crate) fn without_a_script_ending(path: &str) -> &str {
    let stem = ENDINGS_OF_SCRIPTS
        .iter()
        .find_map(|ending| path.strip_suffix(ending))
        .unwrap_or(path);
    stem.strip_suffix("/index").unwrap_or(stem)
}

/// Whether the script stands for the directory it is in.
pub(crate) fn is_an_index_of_scripts(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|file| file.strip_prefix("index"))
        .is_some_and(|ending| ENDINGS_OF_SCRIPTS.contains(&ending))
}

/// How a script names another one of its own package: `./stock/shelf`. One of another
/// package is reached by the name of that, which its files do not say.
pub(crate) fn script_module_of(
    root: &Path,
    target: &str,
    written_in: &str,
    text: &str,
) -> Option<String> {
    let package_of = |path: &str| {
        let mut directory = directory_of(path);
        loop {
            if root.join(directory).join("package.json").is_file() || directory.is_empty() {
                return directory.to_string();
            }
            directory = directory_of(directory);
        }
    };
    if package_of(target) != package_of(written_in) {
        return None;
    }
    let language = languages::claiming(written_in)?;
    let written_ending = imports_written_in(language, text)
        .into_iter()
        .filter(|import| import.module.starts_with('.'))
        .find_map(|import| {
            ENDINGS_OF_SCRIPTS
                .iter()
                .copied()
                .find(|ending| import.module.ends_with(ending))
        });
    let own_ending = ENDINGS_OF_SCRIPTS
        .iter()
        .copied()
        .find(|ending| target.ends_with(ending))
        .unwrap_or_default();
    let its_directory = directory_of(target);
    let target = match written_ending {
        None if is_an_index_of_scripts(target) => {
            return Some(way_between(directory_of(written_in), its_directory, None));
        }
        None => without_a_script_ending(target).to_string(),
        // A script is named the way it is called once it is built.
        Some(".js" | ".jsx" | ".mjs" | ".cjs")
            if own_ending.ends_with("ts") || own_ending == ".tsx" =>
        {
            let built = match own_ending {
                ".mts" => ".mjs",
                ".cts" => ".cjs",
                _ => ".js",
            };
            format!(
                "{}{built}",
                target.strip_suffix(own_ending).unwrap_or(target)
            )
        }
        Some(_) => target.to_string(),
    };
    let file = target.rsplit('/').next();
    Some(way_between(directory_of(written_in), its_directory, file))
}

/// The way from one directory to another, and to a file in that: `../stock/shelf`.
fn way_between(from: &str, to: &str, file: Option<&str>) -> String {
    let parts_of = |path: &str| -> Vec<String> {
        path.split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (own, its) = (parts_of(from), parts_of(to));
    let shared = own
        .iter()
        .zip(&its)
        .take_while(|(one, other)| one == other)
        .count();
    let mut parts = match own.len() - shared {
        0 => vec!["."],
        climbs => vec![".."; climbs],
    };
    parts.extend(its.iter().skip(shared).map(String::as_str));
    parts.extend(file);
    parts.join("/")
}

fn script_import(
    language: &str,
    text: &str,
    module: &str,
    what: &Imported,
    known_as: &str,
) -> Option<Insertion> {
    let tree = parsed(text, &languages::grammar_parsing(language)?)?;
    let root = tree.root_node();
    let text_of = |node: tree_sitter::Node| node.utf8_text(text.as_bytes()).unwrap_or_default();
    let mut existing = Vec::new();
    let mut quote = None;
    let mut ends_with_a_semicolon = None;
    let mut walking = root.walk();
    for child in root.named_children(&mut walking) {
        let source = child
            .child_by_field_name("source")
            .filter(|_| child.kind() == "import_statement");
        let Some(source) = source.map(text_of) else {
            continue;
        };
        quote = quote.or(source.chars().next());
        ends_with_a_semicolon.get_or_insert(text_of(child).ends_with(';'));
        let imported = source.trim_matches(['"', '\'', '`']);
        let mut parts = child.walk();
        let is_of_types_alone = child.children(&mut parts).any(|part| part.kind() == "type");
        if imported == module
            && !is_of_types_alone
            && let Some(insertion) = added_to_a_script_import(child, what, known_as)
        {
            return Some(insertion);
        }
        existing.push(Existing {
            start: child.start_byte(),
            end: child.end_byte(),
            key: place_among_scripts(imported),
        });
    }
    let quote = quote.unwrap_or_else(|| {
        let prefers_single = text.matches('\'').count() > text.matches('"').count();
        if prefers_single { '\'' } else { '"' }
    });
    let semicolon = match ends_with_a_semicolon
        .unwrap_or_else(|| text.lines().any(|line| line.trim_end().ends_with(';')))
    {
        true => ";",
        false => "",
    };
    let clause = match what {
        Imported::Named(name) => format!("{{ {} }}", known_by(name, known_as)),
        Imported::TheDefault => known_as.to_string(),
        Imported::TheModule => format!("* as {known_as}"),
    };
    Some(placed_among(
        text,
        &existing,
        &place_among_scripts(module),
        format!("import {clause} from {quote}{module}{quote}{semicolon}\n"),
        first_thing_in(text, root, |node| {
            let is_a_directive = node.kind() == "expression_statement"
                && node
                    .named_child(0)
                    .is_some_and(|inside| inside.kind() == "string");
            is_a_directive || node.kind() == "hash_bang_line"
        }),
    ))
}

/// Packages come first, then what is named from the root of the project, and the files
/// around last.
fn place_among_scripts(module: &str) -> String {
    let place = match module {
        near if near.starts_with("./") || near == "." => 3,
        around if around.starts_with('.') => 2,
        own if own.starts_with("@/") || own.starts_with(['~', '#', '/']) => 1,
        _ => 0,
    };
    format!("{place}{module}")
}

/// What a name adds to an import of the same module that is there already.
fn added_to_a_script_import(
    statement: tree_sitter::Node,
    what: &Imported,
    known_as: &str,
) -> Option<Insertion> {
    let mut walking = statement.walk();
    let clause = statement
        .named_children(&mut walking)
        .find(|part| part.kind() == "import_clause")?;
    let mut parts = clause.walk();
    let parts: Vec<tree_sitter::Node> = clause.named_children(&mut parts).collect();
    let of_kind = |kind: &str| parts.iter().find(|part| part.kind() == kind);
    match what {
        Imported::Named(name) => {
            let written = known_by(name, known_as);
            if let Some(names) = of_kind("named_imports") {
                let mut specifiers = names.walk();
                let last = names
                    .named_children(&mut specifiers)
                    .filter(|one| one.kind() == "import_specifier")
                    .last();
                return Some(match last {
                    Some(last) => Insertion {
                        at: last.end_byte(),
                        text: format!(", {written}"),
                    },
                    None => Insertion {
                        at: names.start_byte() + 1,
                        text: format!(" {written} "),
                    },
                });
            }
            if of_kind("namespace_import").is_some() {
                return None;
            }
            Some(Insertion {
                at: of_kind("identifier")?.end_byte(),
                text: format!(", {{ {written} }}"),
            })
        }
        Imported::TheDefault if of_kind("identifier").is_none() => Some(Insertion {
            at: clause.start_byte(),
            text: format!("{known_as}, "),
        }),
        Imported::TheDefault | Imported::TheModule => None,
    }
}

/// Where the first line of a file starts that is no comment and none of the nodes to stay
/// above it, or where the comment about that line does.
fn first_thing_in(
    text: &str,
    around: tree_sitter::Node,
    stays_above: impl Fn(tree_sitter::Node) -> bool,
) -> usize {
    let mut at = 0;
    let mut its_comment = None;
    let mut last_line = None;
    let mut walking = around.walk();
    for child in around.named_children(&mut walking) {
        let first_line = child.start_position().row;
        if child.kind() == "comment" {
            let follows_another = last_line.is_some_and(|last: usize| last + 1 == first_line);
            if its_comment.is_none() || !follows_another {
                its_comment = Some(child.start_byte());
            }
            last_line = Some(child.end_position().row);
            continue;
        }
        if stays_above(child) {
            // Some of the nodes of C hold the end of their line.
            let end = text
                .get(child.byte_range())
                .map_or(child.end_byte(), |written| {
                    child.start_byte() + written.trim_end().len()
                });
            at = line_end_after(text, end);
            its_comment = None;
            continue;
        }
        let is_about_it = last_line.is_some_and(|last| last + 1 == first_line);
        // What stands at the very top is about the whole file, but for a `/** */`.
        let is_of_the_file = |start: usize| start == 0 && !text.starts_with("/**");
        return match its_comment.filter(|start| is_about_it && !is_of_the_file(*start)) {
            Some(comment) => line_start_of(text, comment),
            None => line_start_of(text, child.start_byte()),
        };
    }
    at.max(match its_comment {
        Some(_) => text.len(),
        None => at,
    })
}

/// One include that is there already, and whether it is in angles.
struct Included {
    line: Existing,
    in_angles: bool,
}

fn include(language: &str, text: &str, spelled: &Spelled) -> Option<Insertion> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&languages::grammar_parsing(language)?)
        .ok()?;
    let tree = languages::parsed(&mut parser, language, text.as_bytes())?;
    let written = match spelled.in_angles {
        true => format!("#include <{}>\n", spelled.path),
        false => format!("#include \"{}\"\n", spelled.path),
    };

    // The whole of a header is most often inside one `#ifndef`.
    let guarded = guarded_by_its_own_name(tree.root_node(), text);
    let around = guarded.unwrap_or(tree.root_node());
    let mut included = Vec::new();
    let mut walking = around.walk();
    for child in around.named_children(&mut walking) {
        let Some(path) = child
            .child_by_field_name("path")
            .filter(|_| child.kind() == "preproc_include")
        else {
            continue;
        };
        included.push(Included {
            in_angles: path.kind() == "system_lib_string",
            line: Existing {
                start: child.start_byte(),
                end: path.end_byte(),
                key: path
                    .utf8_text(text.as_bytes())
                    .ok()?
                    .trim_matches(['"', '<', '>'])
                    .to_string(),
            },
        });
    }

    if !included
        .iter()
        .any(|one| one.in_angles == spelled.in_angles)
    {
        if let (Some(first), true) = (included.first(), spelled.in_angles) {
            return Some(Insertion {
                at: line_start_of(text, first.line.start),
                text: format!("{written}\n"),
            });
        }
        if let Some(last) = included.last() {
            return Some(Insertion {
                at: line_end_after(text, last.line.end),
                text: format!("\n{written}"),
            });
        }
        let at = first_thing_in(text, around, |node| {
            let is_the_guard = guarded.is_some()
                && (matches!(node.kind(), "preproc_def" | "identifier")
                    && node
                        .prev_named_sibling()
                        .is_none_or(|before| before.kind() == "identifier"));
            is_the_guard
                || node.kind() == "preproc_call"
                    && node
                        .utf8_text(text.as_bytes())
                        .is_ok_and(|call| call.contains("pragma"))
        });
        let follows_a_line = text
            .get(..at)
            .is_some_and(|above| !above.is_empty() && !above.ends_with("\n\n"));
        let before = if follows_a_line { "\n" } else { "" };
        let is_before_a_line = !line_at(text, at).trim().is_empty();
        let after = if is_before_a_line { "\n" } else { "" };
        return Some(Insertion {
            at,
            text: format!("{before}{written}{after}"),
        });
    }

    // Beside those it is most like, in the lines that stand together.
    let mut groups: Vec<Vec<Existing>> = Vec::new();
    let mut is_beside_the_last = false;
    for one in included {
        if one.in_angles != spelled.in_angles {
            is_beside_the_last = false;
            continue;
        }
        let follows_the_last = is_beside_the_last
            && groups
                .last()
                .and_then(|group| group.last())
                .and_then(|last| text.get(last.end..one.line.start))
                .is_some_and(|between| between.matches('\n').count() < 2);
        match groups.last_mut() {
            Some(group) if follows_the_last => group.push(one.line),
            _ => groups.push(vec![one.line]),
        }
        is_beside_the_last = true;
    }
    let in_common = |path: &str| {
        path.split('/')
            .zip(spelled.path.split('/'))
            .take_while(|(one, other)| one == other)
            .count()
    };
    let group = groups
        .iter()
        .max_by_key(|group| group.iter().map(|one| in_common(&one.key)).max())?;
    Some(placed_among(text, group, &spelled.path, written, 0))
}

/// The `#ifndef SHELF_H` around a header that goes on with `#define SHELF_H`.
fn guarded_by_its_own_name<'tree>(
    root: tree_sitter::Node<'tree>,
    text: &str,
) -> Option<tree_sitter::Node<'tree>> {
    let mut walking = root.walk();
    root.named_children(&mut walking).find(|child| {
        let name_of = |node: tree_sitter::Node| {
            node.child_by_field_name("name")
                .and_then(|name| name.utf8_text(text.as_bytes()).ok())
                .map(str::to_string)
        };
        child.kind() == "preproc_ifdef"
            && child
                .named_child(1)
                .filter(|first| first.kind() == "preproc_def")
                .is_some_and(|first| name_of(first) == name_of(*child))
    })
}

/// Where one Rust file sits: which crate declares it and which module its own
/// top level is, worked out from where the file is rather than from the `mod`
/// declarations that reach it.
struct Placed {
    crate_name: String,
    /// The module path below the crate root, root itself being empty.
    module: Vec<String>,
    manifest: String,
    /// The crate's library root, relative to the project root.
    lib_root: String,
}

/// The names a target other than the library claims, whose files are not
/// modules of it however their paths read.
const NOT_MODULES_OF_THE_LIBRARY: [&str; 5] = ["bin", "tests", "benches", "examples", "main"];

fn placed(root: &Path, path: &str) -> Option<Placed> {
    let (directory, manifest, crate_name) = crate_of(root, path)?;
    // The manifest may name a library root the crate does not have, and the
    // modules of a program without a library are below its `main.rs`.
    let library = modules::library_path(&manifest).unwrap_or_else(|| "src/lib.rs".to_string());
    let lib_root = [library.as_str(), "src/main.rs"]
        .into_iter()
        .map(|path| joined(&directory, path))
        .find(|path| root.join(path).is_file())?;
    let module = match path == lib_root {
        true => Vec::new(),
        false => module_below(&lib_root, path)?,
    };
    Some(Placed {
        crate_name,
        module,
        manifest,
        lib_root,
    })
}

fn module_below(lib_root: &str, path: &str) -> Option<Vec<String>> {
    let base = lib_root
        .rsplit_once('/')
        .map(|(directory, _)| directory)
        .unwrap_or("");
    let below = match base.is_empty() {
        true => path,
        false => path.strip_prefix(base)?.strip_prefix('/')?,
    };
    let mut segments: Vec<String> = below.split('/').map(str::to_string).collect();
    let file = segments.pop()?;
    let stem = file.strip_suffix(".rs")?;
    if stem != "mod" {
        segments.push(stem.to_string());
    }
    if segments.is_empty()
        || segments
            .iter()
            .any(|segment| NOT_MODULES_OF_THE_LIBRARY.contains(&segment.as_str()))
        || !segments.iter().all(|segment| is_a_name(segment))
    {
        return None;
    }
    Some(segments)
}

/// The crate a file belongs to: the nearest manifest above it that names a
/// package, its directory, and its text.
fn crate_of(root: &Path, path: &str) -> Option<(String, String, String)> {
    let mut directory = path
        .rsplit_once('/')
        .map(|(head, _)| head.to_string())
        .unwrap_or_default();
    loop {
        if let Ok(manifest) = std::fs::read_to_string(root.join(&directory).join("Cargo.toml"))
            && let Some(name) = modules::package_name(&manifest)
        {
            return Some((directory, manifest, name));
        }
        match directory.rsplit_once('/') {
            Some((above, _)) => directory = above.to_string(),
            None if directory.is_empty() => return None,
            None => directory = String::new(),
        }
    }
}

/// Whether a manifest already lists a crate among what it depends on.
///
/// `[dependencies]` and nothing else. A development dependency is in scope for
/// a test target rather than for the library, and this only ever writes into a
/// file of the library; a target-conditional table is in scope for some builds
/// and not others, which is not something an import may assume.
fn depends_on(manifest: &str, crate_name: &str) -> bool {
    let mut inside_the_dependencies = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside_the_dependencies = line.starts_with("[dependencies]");
            continue;
        }
        if !inside_the_dependencies {
            continue;
        }
        let named = line
            .split(['=', '.'])
            .next()
            .unwrap_or_default()
            .trim()
            .trim_matches('"');
        if !named.is_empty() && named.replace('-', "_") == crate_name {
            return true;
        }
    }
    false
}

/// Whether the file at `written_in` can start a path with the name of this crate: one it
/// depends on, for its tests alone where it is a test that asks.
pub(crate) fn can_name_the_crate(
    root: &Path,
    written_in: &str,
    name: &str,
    is_a_test: bool,
) -> bool {
    if matches!(name, "std" | "core" | "alloc") {
        return true;
    }
    let Some((_, manifest, own_name)) = crate_of(root, written_in) else {
        return false;
    };
    if own_name == name {
        // A test or a program beside the library, which knows it as anybody else does.
        return placed(root, written_in).is_none();
    }
    let mut is_a_dependency = false;
    manifest.lines().any(|line| {
        let line = line.trim();
        if let Some(table) = line.strip_prefix('[') {
            let table = table.split(']').next().unwrap_or(table);
            let of_the_crate = table
                .rsplit_once("dependencies")
                .filter(|(before, _)| {
                    let is_of_tests = before.ends_with("dev-");
                    !before.starts_with("workspace")
                        && (!before.ends_with('-') || is_a_test && is_of_tests)
                })
                .map(|(_, below)| below.trim_matches(['.', '"']));
            is_a_dependency = of_the_crate == Some("");
            return of_the_crate.is_some_and(|below| below.replace('-', "_") == name);
        }
        let key = line.split(['=', '.']).next().unwrap_or_default();
        is_a_dependency && key.trim().trim_matches('"').replace('-', "_") == name
    })
}

fn visible_within_its_crate(declaring_line: &str) -> bool {
    visible_outside_its_crate(declaring_line)
        || declaring_line.starts_with("pub(crate)")
        || declaring_line.starts_with("pub(in crate")
}

fn visible_outside_its_crate(declaring_line: &str) -> bool {
    declaring_line.starts_with("pub ")
}

/// The dotted module a Python file is, honouring the `__init__.py` files that
/// say where the package starts.
pub(crate) fn python_module(root: &Path, path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?;
    let stem = file.strip_suffix(".py")?;
    let mut segments = Vec::new();
    let mut directory = path
        .rsplit_once('/')
        .map(|(head, _)| head.to_string())
        .unwrap_or_default();
    while !directory.is_empty() && root.join(&directory).join("__init__.py").is_file() {
        let (above, last) = match directory.rsplit_once('/') {
            Some((above, last)) => (above.to_string(), last.to_string()),
            None => (String::new(), directory.clone()),
        };
        segments.push(last);
        directory = above;
    }
    segments.reverse();
    if stem != "__init__" {
        segments.push(stem.to_string());
    }
    if segments.is_empty() || !segments.iter().all(|segment| is_a_name(segment)) {
        return None;
    }
    Some(segments.join("."))
}

/// One import already written in a buffer: where it is, and the module it
/// names, which is what decides where a new one sorts among them.
struct Existing {
    start: usize,
    end: usize,
    key: String,
}

/// The module `from __future__ import ...` names, which has to stay the first
/// import in a file whatever else is inserted.
const ALWAYS_THE_FIRST_IMPORT: &str = "__future__";

fn existing_rust_uses(scope: tree_sitter::Node, text: &str) -> Vec<Existing> {
    let mut walking = scope.walk();
    let mut found = Vec::new();
    for child in scope.named_children(&mut walking) {
        if child.kind() != "use_declaration" {
            continue;
        }
        let key = child
            .child_by_field_name("argument")
            .and_then(|argument| argument.utf8_text(text.as_bytes()).ok())
            .map(place_among_uses)
            .unwrap_or_default();
        // An attribute above a `use` is a part of it.
        let mut first = child;
        while let Some(above) = first
            .prev_named_sibling()
            .filter(|above| above.kind() == "attribute_item")
        {
            first = above;
        }
        found.push(Existing {
            start: first.start_byte(),
            end: child.end_byte(),
            key,
        });
    }
    found
}

#[derive(Default)]
struct PythonImports {
    /// Every local name the file's imports bind.
    names: HashSet<String>,
    /// The modules its `import *` lines cover.
    wildcards: Vec<String>,
    existing: Vec<Existing>,
}

fn python_imports(text: &str, grammar: &tree_sitter::Language) -> Option<PythonImports> {
    let tree = parsed(text, grammar)?;
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut found = PythonImports::default();
    let mut walking = root.walk();
    for child in root.named_children(&mut walking) {
        let module = match child.kind() {
            "import_from_statement" => {
                let module = child
                    .child_by_field_name("module_name")
                    .and_then(|node| node.utf8_text(source).ok())
                    .unwrap_or_default()
                    .to_string();
                let mut naming = child.walk();
                for named in child.children_by_field_name("name", &mut naming) {
                    if let Some(bound) = local_python_name(named, source) {
                        found.names.insert(bound);
                    }
                }
                let mut inner = child.walk();
                if child
                    .named_children(&mut inner)
                    .any(|node| node.kind() == "wildcard_import")
                {
                    found.wildcards.push(module.clone());
                }
                module
            }
            "import_statement" => {
                let mut naming = child.walk();
                let mut first = String::new();
                for named in child.children_by_field_name("name", &mut naming) {
                    if let Some(bound) = local_python_name(named, source) {
                        // `import a.b` binds `a`, not `a.b`.
                        let head = bound
                            .split('.')
                            .next()
                            .unwrap_or(bound.as_str())
                            .to_string();
                        found.names.insert(head);
                        if first.is_empty() {
                            first = bound;
                        }
                    }
                }
                first
            }
            _ => continue,
        };
        found.existing.push(Existing {
            start: child.start_byte(),
            end: child.end_byte(),
            key: module,
        });
    }
    Some(found)
}

fn local_python_name(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    match node.kind() {
        "aliased_import" => node
            .child_by_field_name("alias")
            .and_then(|alias| alias.utf8_text(source).ok())
            .map(str::to_string),
        _ => node.utf8_text(source).ok().map(str::to_string),
    }
}

/// The names a file declares at its own top level, which are in scope in it
/// without any import.
fn declared_at_the_top_of(
    text: &str,
    grammar: &tree_sitter::Language,
    language: &str,
) -> HashSet<String> {
    let mut declared = HashSet::new();
    let Some(tree) = parsed(text, grammar) else {
        return declared;
    };
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut walking = root.walk();
    for child in root.named_children(&mut walking) {
        // A Python definition carrying decorators is wrapped in a node of its
        // own, with the definition itself inside it.
        let child = match language == "python" && child.kind() == "decorated_definition" {
            true => match child.child_by_field_name("definition") {
                Some(inside) => inside,
                None => child,
            },
            false => child,
        };
        if let Some(named) = child
            .child_by_field_name("name")
            .and_then(|name| name.utf8_text(source).ok())
        {
            declared.insert(named.to_string());
        }
        if language == "python" && child.kind() == "expression_statement" {
            let mut inner = child.walk();
            for statement in child.named_children(&mut inner) {
                if statement.kind() != "assignment" {
                    continue;
                }
                if let Some(left) = statement
                    .child_by_field_name("left")
                    .filter(|left| left.kind() == "identifier")
                    .and_then(|left| left.utf8_text(source).ok())
                {
                    declared.insert(left.to_string());
                }
            }
        }
    }
    declared
}

/// Where a new import goes among the ones a file already has.
///
/// Next to them, and in their order where they have one. A file whose imports
/// are in order stays in order; a file whose imports are in some order of its
/// own is appended to rather than rearranged, because reordering somebody
/// else's imports is a change they did not ask for.
fn placed_among(
    text: &str,
    existing: &[Existing],
    key: &str,
    line: String,
    where_the_code_starts: usize,
) -> Insertion {
    let sortable: Vec<&Existing> = existing
        .iter()
        .filter(|one| one.key != ALWAYS_THE_FIRST_IMPORT)
        .collect();
    let Some(last) = existing.last() else {
        // No imports to sit beside, so the line goes above the first thing the
        // file does, with a blank line between it and that.
        let at = where_the_code_starts;
        let text = match line_at(text, at).trim().is_empty() {
            true => line,
            false => format!("{line}\n"),
        };
        return Insertion { at, text };
    };
    let in_order = sortable.windows(2).all(|pair| pair[0].key <= pair[1].key);
    if in_order && let Some(after) = sortable.iter().find(|one| one.key.as_str() > key) {
        return Insertion {
            at: line_start_of(text, after.start),
            text: line,
        };
    }
    Insertion {
        at: line_end_after(text, last.end),
        text: line,
    }
}

/// The first line of a Rust file that is neither blank, a comment, nor an
/// attribute on the file itself.
fn first_line_of_rust_code(text: &str) -> usize {
    let mut at = 0;
    while at < text.len() {
        let line = line_at(text, at);
        let trimmed = line.trim_start();
        if !(trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("#!")) {
            return at;
        }
        at = line_end_after(text, at);
    }
    text.len()
}

/// The same for a Python file, where a leading string is the module's own
/// documentation and belongs above any import.
fn first_line_of_python_code(text: &str, grammar: &tree_sitter::Language) -> usize {
    let mut at = 0;
    if let Some(tree) = parsed(text, grammar) {
        let root = tree.root_node();
        let mut walking = root.walk();
        if let Some(first) = root.named_children(&mut walking).next()
            && first.kind() == "expression_statement"
        {
            let mut inner = first.walk();
            if first
                .named_children(&mut inner)
                .any(|node| node.kind() == "string")
            {
                at = line_end_after(text, first.end_byte());
            }
        }
    }
    while at < text.len() {
        let line = line_at(text, at);
        let trimmed = line.trim_start();
        if !(trimmed.is_empty() || trimmed.starts_with('#')) {
            return at;
        }
        at = line_end_after(text, at);
    }
    at
}

fn parsed(text: &str, grammar: &tree_sitter::Language) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(grammar).ok()?;
    parser.parse(text, None)
}

pub(crate) fn grammar(name: &str) -> Option<tree_sitter::Language> {
    grammars::native_grammars()
        .into_iter()
        .find(|(known, _)| *known == name)
        .map(|(_, grammar)| grammar)
}

/// The line `line` of a file, counting from one the way the index records it.
fn line_of(root: &Path, path: &str, line: u32) -> Option<String> {
    let contents = std::fs::read_to_string(root.join(path)).ok()?;
    contents
        .lines()
        .nth(line.checked_sub(1)? as usize)
        .map(str::to_string)
}

fn suffix_of(path: &str) -> Option<&str> {
    path.rsplit('/')
        .next()?
        .rsplit_once('.')
        .map(|(_, suffix)| suffix)
}

fn joined(directory: &str, path: &str) -> String {
    match directory.is_empty() {
        true => path.to_string(),
        false => format!("{directory}/{path}"),
    }
}

fn is_a_name(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with(|first: char| first.is_ascii_digit())
        && segment
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
}

fn line_start_of(text: &str, at: usize) -> usize {
    text.get(..at)
        .and_then(|before| before.rfind('\n'))
        .map(|newline| newline + 1)
        .unwrap_or(0)
}

fn line_end_after(text: &str, at: usize) -> usize {
    match text.get(at..).and_then(|rest| rest.find('\n')) {
        Some(newline) => at + newline + 1,
        None => text.len(),
    }
}

fn line_at(text: &str, at: usize) -> &str {
    let rest = text.get(at..).unwrap_or_default();
    match rest.find('\n') {
        Some(newline) => &rest[..newline],
        None => rest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let held = tempfile::tempdir().expect("a directory to put a project in");
        for (path, contents) in files {
            let at = held.path().join(path);
            if let Some(directory) = at.parent() {
                std::fs::create_dir_all(directory).expect("a directory for a project file");
            }
            std::fs::write(&at, contents).expect("a project file on disk");
        }
        held
    }

    fn declared(name: &str, path: &str, line: u32, language: &str) -> Definition {
        Definition {
            path: path.to_string(),
            name: name.to_string(),
            kind: "function_item".to_string(),
            line,
            language: language.to_string(),
            standing: Default::default(),
            owner: None,
            signature: Default::default(),
        }
    }

    /// A crate whose library root is named after the crate rather than called
    /// `lib.rs`, which is what this workspace's own guidelines ask for and what
    /// the mapping has to be right about.
    fn a_workspace_of_one_crate(files: &[(&str, &str)]) -> tempfile::TempDir {
        let mut all = vec![
            (
                "crates/holding/Cargo.toml",
                "[package]\nname = \"holding\"\n\n[lib]\npath = \"src/holding.rs\"\n",
            ),
            ("crates/holding/src/holding.rs", "pub mod window;\n"),
        ];
        all.extend_from_slice(files);
        a_project(&all)
    }

    #[test]
    fn a_named_library_root_gives_the_module_below_it_the_right_path() {
        let held = a_workspace_of_one_crate(&[
            ("crates/holding/src/window.rs", "pub fn open_it() {}\n"),
            (
                "crates/holding/src/other.rs",
                "fn writes() {\n    open_it\n}\n",
            ),
        ]);
        let insertion = needed_for(
            held.path(),
            &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
            "crates/holding/src/other.rs",
            "fn writes() {\n    open_it\n}\n",
        )
        .expect("the import is derivable");
        assert_eq!(insertion.text, "use crate::window::open_it;\n\n");
        assert_eq!(insertion.at, 0);
    }

    #[test]
    fn a_declaration_that_is_not_public_is_left_alone() {
        let held = a_workspace_of_one_crate(&[
            ("crates/holding/src/window.rs", "fn open_it() {}\n"),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
                "crates/holding/src/other.rs",
                "fn writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_method_of_a_type_is_not_a_name_an_import_brings_in() {
        let held = a_workspace_of_one_crate(&[
            (
                "crates/holding/src/window.rs",
                "pub struct Held;\nimpl Held {\n    pub fn open_it() {}\n}\n",
            ),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/holding/src/window.rs", 3, "rust"),
                "crates/holding/src/other.rs",
                "fn writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_new_use_sorts_in_among_the_ones_already_there() {
        let held = a_workspace_of_one_crate(&[
            ("crates/holding/src/window.rs", "pub fn open_it() {}\n"),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        let written = "use crate::alpha::One;\nuse crate::zulu::Two;\n\nfn writes() {}\n";
        let insertion = needed_for(
            held.path(),
            &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
            "crates/holding/src/other.rs",
            written,
        )
        .expect("the import is derivable");
        let mut after = written.to_string();
        after.insert_str(insertion.at, &insertion.text);
        assert_eq!(
            after,
            "use crate::alpha::One;\nuse crate::window::open_it;\nuse crate::zulu::Two;\n\nfn writes() {}\n"
        );
    }

    #[test]
    fn imports_in_an_order_of_their_own_are_appended_to_rather_than_rearranged() {
        let held = a_workspace_of_one_crate(&[
            ("crates/holding/src/window.rs", "pub fn open_it() {}\n"),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        let written = "use crate::zulu::Two;\nuse crate::alpha::One;\n\nfn writes() {}\n";
        let insertion = needed_for(
            held.path(),
            &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
            "crates/holding/src/other.rs",
            written,
        )
        .expect("the import is derivable");
        let mut after = written.to_string();
        after.insert_str(insertion.at, &insertion.text);
        assert_eq!(
            after,
            "use crate::zulu::Two;\nuse crate::alpha::One;\nuse crate::window::open_it;\n\nfn writes() {}\n"
        );
    }

    #[test]
    fn a_glob_over_the_module_is_already_the_import() {
        let held = a_workspace_of_one_crate(&[
            ("crates/holding/src/window.rs", "pub fn open_it() {}\n"),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
                "crates/holding/src/other.rs",
                "use crate::window::*;\n\nfn writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_crate_the_manifest_does_not_depend_on_is_refused() {
        let held = a_project(&[
            (
                "crates/one/Cargo.toml",
                "[package]\nname = \"one\"\n\n[lib]\npath = \"src/one.rs\"\n",
            ),
            ("crates/one/src/one.rs", "pub fn open_it() {}\n"),
            (
                "crates/two/Cargo.toml",
                "[package]\nname = \"two\"\n\n[lib]\npath = \"src/two.rs\"\n\n[dependencies]\n",
            ),
            ("crates/two/src/two.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/one/src/one.rs", 1, "rust"),
                "crates/two/src/two.rs",
                "fn writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_crate_the_manifest_does_depend_on_is_named_by_its_root() {
        let held = a_project(&[
            (
                "crates/one/Cargo.toml",
                "[package]\nname = \"one\"\n\n[lib]\npath = \"src/one.rs\"\n",
            ),
            ("crates/one/src/one.rs", "pub fn open_it() {}\n"),
            (
                "crates/two/Cargo.toml",
                "[package]\nname = \"two\"\n\n[lib]\npath = \"src/two.rs\"\n\n[dependencies]\none.workspace = true\n",
            ),
            ("crates/two/src/two.rs", "fn writes() {}\n"),
        ]);
        let insertion = needed_for(
            held.path(),
            &declared("open_it", "crates/one/src/one.rs", 1, "rust"),
            "crates/two/src/two.rs",
            "fn writes() {}\n",
        )
        .expect("the import is derivable");
        assert_eq!(insertion.text, "use one::open_it;\n\n");
    }

    #[test]
    fn a_name_another_crate_does_not_re_export_is_refused() {
        let held = a_project(&[
            (
                "crates/one/Cargo.toml",
                "[package]\nname = \"one\"\n\n[lib]\npath = \"src/one.rs\"\n",
            ),
            ("crates/one/src/one.rs", "mod window;\n"),
            ("crates/one/src/window.rs", "pub fn open_it() {}\n"),
            (
                "crates/two/Cargo.toml",
                "[package]\nname = \"two\"\n\n[lib]\npath = \"src/two.rs\"\n\n[dependencies]\none.workspace = true\n",
            ),
            ("crates/two/src/two.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/one/src/window.rs", 1, "rust"),
                "crates/two/src/two.rs",
                "fn writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_name_another_crate_does_re_export_is_named_by_the_root() {
        let held = a_project(&[
            (
                "crates/one/Cargo.toml",
                "[package]\nname = \"one\"\n\n[lib]\npath = \"src/one.rs\"\n",
            ),
            (
                "crates/one/src/one.rs",
                "mod window;\npub use window::open_it;\n",
            ),
            ("crates/one/src/window.rs", "pub fn open_it() {}\n"),
            (
                "crates/two/Cargo.toml",
                "[package]\nname = \"two\"\n\n[lib]\npath = \"src/two.rs\"\n\n[dependencies]\none.workspace = true\n",
            ),
            ("crates/two/src/two.rs", "fn writes() {}\n"),
        ]);
        let insertion = needed_for(
            held.path(),
            &declared("open_it", "crates/one/src/window.rs", 1, "rust"),
            "crates/two/src/two.rs",
            "fn writes() {}\n",
        )
        .expect("the import is derivable");
        assert_eq!(insertion.text, "use one::open_it;\n\n");
    }

    #[test]
    fn a_python_package_is_named_by_the_init_files_above_it() {
        let held = a_project(&[
            ("pkg/__init__.py", ""),
            ("pkg/inner/__init__.py", ""),
            ("pkg/inner/shapes.py", "def area():\n    return 1\n"),
            ("main.py", "print(1)\n"),
        ]);
        let insertion = needed_for(
            held.path(),
            &declared("area", "pkg/inner/shapes.py", 1, "python"),
            "main.py",
            "print(1)\n",
        )
        .expect("the import is derivable");
        assert_eq!(insertion.text, "from pkg.inner.shapes import area\n\n");
        assert_eq!(insertion.at, 0);
    }

    #[test]
    fn a_directory_with_no_init_file_is_where_the_package_starts() {
        let held = a_project(&[
            ("src/pkg/__init__.py", ""),
            ("src/pkg/shapes.py", "def area():\n    return 1\n"),
            ("src/main.py", "print(1)\n"),
        ]);
        let insertion = needed_for(
            held.path(),
            &declared("area", "src/pkg/shapes.py", 1, "python"),
            "src/main.py",
            "print(1)\n",
        )
        .expect("the import is derivable");
        assert_eq!(insertion.text, "from pkg.shapes import area\n\n");
    }

    #[test]
    fn a_python_import_goes_below_the_module_docstring_and_beside_the_others() {
        let held = a_project(&[
            ("pkg/__init__.py", ""),
            ("pkg/shapes.py", "def area():\n    return 1\n"),
            ("main.py", ""),
        ]);
        let written = "\"\"\"What this does.\"\"\"\n\nfrom __future__ import annotations\n\nimport os\nimport zoneinfo\n\nprint(1)\n";
        let insertion = needed_for(
            held.path(),
            &declared("area", "pkg/shapes.py", 1, "python"),
            "main.py",
            written,
        )
        .expect("the import is derivable");
        let mut after = written.to_string();
        after.insert_str(insertion.at, &insertion.text);
        assert_eq!(
            after,
            "\"\"\"What this does.\"\"\"\n\nfrom __future__ import annotations\n\nimport os\nfrom pkg.shapes import area\nimport zoneinfo\n\nprint(1)\n"
        );
    }

    #[test]
    fn a_python_name_already_imported_is_not_imported_twice() {
        let held = a_project(&[
            ("pkg/__init__.py", ""),
            ("pkg/shapes.py", "def area():\n    return 1\n"),
            ("main.py", ""),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("area", "pkg/shapes.py", 1, "python"),
                "main.py",
                "from pkg.shapes import area\n\nprint(area())\n",
            ),
            None
        );
    }

    #[test]
    fn a_language_outside_the_two_is_left_as_it_was() {
        let held = a_project(&[
            ("one.go", "func OpenIt() {}\n"),
            ("two.go", "func writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("OpenIt", "one.go", 1, "go"),
                "two.go",
                "func writes() {}\n",
            ),
            None
        );
    }

    #[test]
    fn a_stale_line_number_is_refused_rather_than_read_as_a_declaration() {
        let held = a_workspace_of_one_crate(&[
            (
                "crates/holding/src/window.rs",
                "pub fn something_else() {}\n",
            ),
            ("crates/holding/src/other.rs", "fn writes() {}\n"),
        ]);
        assert_eq!(
            needed_for(
                held.path(),
                &declared("open_it", "crates/holding/src/window.rs", 1, "rust"),
                "crates/holding/src/other.rs",
                "fn writes() {}\n",
            ),
            None
        );
    }

    fn with_it(language: &str, text: &str, import: Import) -> String {
        let insertion = import
            .insertion(language, text)
            .expect("there is a place for it");
        let mut text = text.to_string();
        text.insert_str(insertion.at, &insertion.text);
        text
    }

    #[test]
    fn a_name_that_a_module_inside_a_file_uses_is_imported_there() {
        for (before, after) in [
            (
                "fn go() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use tempfile::TempDir;\n\n    fn a() {}\n}\n",
                "fn go() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use crate::stock::Shelf;\n    use tempfile::TempDir;\n\n    fn a() {}\n}\n",
            ),
            (
                "mod tests {\n    use crate::stock::{Bin};\n}\n",
                "mod tests {\n    use crate::stock::{Bin, Shelf};\n}\n",
            ),
            (
                "mod tests {\n  fn a() {}\n}\n",
                "mod tests {\n  use crate::stock::Shelf;\n\n  fn a() {}\n}\n",
            ),
            (
                "mod tests { fn a() {} }\n",
                "mod tests { use crate::stock::Shelf; fn a() {} }\n",
            ),
        ] {
            let import = Import::Rust {
                path: "crate::stock::Shelf".to_string(),
                known_as: "Shelf".to_string(),
                within: vec!["tests".to_string()],
            };
            assert_eq!(with_it("rust", before, import), after, "{before}");
        }
    }

    #[test]
    fn a_crate_that_only_tests_depend_on_is_named_by_tests_alone() {
        let held = a_project(&[(
            "Cargo.toml",
            "[package]\nname = \"shop\"\n\n[dependencies]\nserde_json.workspace = true\n\n[dev-dependencies]\ntempfile = \"3\"\n\n[target.'cfg(unix)'.dependencies.lib-c]\nversion = \"1\"\n",
        )]);
        for (name, by_the_library, by_its_tests) in [
            ("std", true, true),
            ("serde_json", true, true),
            ("lib_c", true, true),
            ("tempfile", false, true),
            ("version", false, false),
            ("serde", false, false),
        ] {
            let can_name =
                |is_a_test| can_name_the_crate(held.path(), "src/till.rs", name, is_a_test);
            assert_eq!(can_name(false), by_the_library, "{name}");
            assert_eq!(can_name(true), by_its_tests, "{name}");
        }
    }

    #[test]
    fn a_script_names_another_by_the_way_between_them() {
        let held = a_project(&[
            ("package.json", "{}\n"),
            ("packages/ui/package.json", "{}\n"),
        ]);
        for (target, written_in, text, expected) in [
            (
                "src/stock/shelf.ts",
                "src/till/till.ts",
                "",
                Some("../stock/shelf"),
            ),
            ("src/till/bin.tsx", "src/till/till.ts", "", Some("./bin")),
            ("src/till.ts", "src/till/till.ts", "", Some("../till")),
            ("src/till/till.ts", "src/till.ts", "", Some("./till/till")),
            (
                "src/stock/index.ts",
                "src/till/till.ts",
                "",
                Some("../stock"),
            ),
            ("src/till/index.ts", "src/till/till.ts", "", Some(".")),
            ("shelf.ts", "till.ts", "", Some("./shelf")),
            ("packages/ui/shelf.ts", "src/till.ts", "", None),
            (
                "src/stock/shelf.ts",
                "src/till.ts",
                "import one from \"./one.js\";\n",
                Some("./stock/shelf.js"),
            ),
            (
                "src/stock/index.ts",
                "src/till.ts",
                "import one from \"./one.js\";\n",
                Some("./stock/index.js"),
            ),
        ] {
            assert_eq!(
                script_module_of(held.path(), target, written_in, text).as_deref(),
                expected,
                "{target} in {written_in}"
            );
        }
    }

    #[test]
    fn a_script_import_goes_beside_those_it_is_like() {
        let shelf = || Imported::Named("Shelf".to_string());
        for (before, module, what, after) in [
            (
                "// Kept.\n\n/** Opens. */\nexport function open() {}\n",
                "./shelf",
                shelf(),
                "// Kept.\n\nimport { Shelf } from \"./shelf\"\n\n/** Opens. */\nexport function open() {}\n",
            ),
            (
                "'use client'\n\nopen()\n",
                "./shelf",
                Imported::TheDefault,
                "'use client'\n\nimport Shelf from './shelf'\n\nopen()\n",
            ),
            (
                "import one from \"one\";\nimport two from \"../two\";\n\nopen();\n",
                "@/shelf",
                Imported::TheModule,
                "import one from \"one\";\nimport * as Shelf from \"@/shelf\";\nimport two from \"../two\";\n\nopen();\n",
            ),
            (
                "import one from \"./shelf\";\n",
                "./shelf",
                shelf(),
                "import one, { Shelf } from \"./shelf\";\n",
            ),
            (
                "import { one } from \"./shelf\";\n",
                "./shelf",
                Imported::TheDefault,
                "import Shelf, { one } from \"./shelf\";\n",
            ),
            (
                "import type { One } from \"./shelf\";\n",
                "./shelf",
                shelf(),
                "import type { One } from \"./shelf\";\nimport { Shelf } from \"./shelf\";\n",
            ),
            (
                "import {\n  one,\n} from \"./shelf\";\n",
                "./shelf",
                shelf(),
                "import {\n  one, Shelf,\n} from \"./shelf\";\n",
            ),
        ] {
            let import = Import::Script {
                module: module.to_string(),
                what,
                known_as: "Shelf".to_string(),
            };
            assert_eq!(with_it("typescript", before, import), after, "{before}");
        }
    }

    #[test]
    fn an_include_goes_beside_those_it_is_like() {
        for (before, path, in_angles, after) in [
            (
                "#pragma once\n\nstruct till;\n",
                "stock/shelf.h",
                false,
                "#pragma once\n\n#include \"stock/shelf.h\"\n\nstruct till;\n",
            ),
            (
                "#ifndef TILL_H\n#define TILL_H\nstruct till;\n#endif\n",
                "stock/shelf.h",
                false,
                "#ifndef TILL_H\n#define TILL_H\n\n#include \"stock/shelf.h\"\n\nstruct till;\n#endif\n",
            ),
            (
                "// Kept.\n\n// Opens.\nint open(void);\n",
                "stock/shelf.h",
                false,
                "// Kept.\n\n#include \"stock/shelf.h\"\n\n// Opens.\nint open(void);\n",
            ),
            (
                "#include <stdio.h>\n\n#include \"bins/bin.h\"\n#include \"till.h\" // kept\n\nint one;\n",
                "stock/shelf.h",
                false,
                "#include <stdio.h>\n\n#include \"bins/bin.h\"\n#include \"stock/shelf.h\"\n#include \"till.h\" // kept\n\nint one;\n",
            ),
            (
                "#include \"till.h\"\n#include \"bins/bin.h\" // kept\n\nint one;\n",
                "stock/shelf.h",
                false,
                "#include \"till.h\"\n#include \"bins/bin.h\" // kept\n#include \"stock/shelf.h\"\n\nint one;\n",
            ),
            (
                "#include \"till.h\"\n",
                "shop/bin.hpp",
                true,
                "#include <shop/bin.hpp>\n\n#include \"till.h\"\n",
            ),
        ] {
            let import = Import::Include(Spelled {
                path: path.to_string(),
                in_angles,
            });
            assert_eq!(with_it("cpp", before, import), after, "{before}");
        }
    }

    /// `text` with what `go_import` adds to it.
    fn with_the_import(text: &str, import_path: &str) -> String {
        let insertion = go_import(text, import_path, None).expect("there is a place for it");
        let mut text = text.to_string();
        text.insert_str(insertion.at, &insertion.text);
        text
    }

    #[test]
    fn a_go_import_goes_beside_those_it_is_like() {
        for (before, import_path, after) in [
            (
                "package a\n\nfunc b() {}\n",
                "fmt",
                "package a\n\nimport \"fmt\"\n\nfunc b() {}\n",
            ),
            ("package a", "fmt", "package a\n\nimport \"fmt\"\n"),
            (
                "package a\n\nimport \"fmt\"\n\nfunc b() {}\n",
                "os",
                "package a\n\nimport \"fmt\"\nimport \"os\"\n\nfunc b() {}\n",
            ),
            (
                "package a\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n",
                "io",
                "package a\n\nimport (\n\t\"fmt\"\n\t\"io\"\n\t\"os\"\n)\n",
            ),
            (
                "package a\n\nimport (\n\t\"fmt\"\n)\n",
                "example.com/b",
                "package a\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/b\"\n)\n",
            ),
            (
                "package a\n\nimport (\n\t\"example.com/b\"\n)\n",
                "fmt",
                "package a\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/b\"\n)\n",
            ),
            (
                "package a\n\nimport (\n\t\"fmt\"\n\n\t\"go.uber.org/zap\"\n\n\t\"example.com/shop/b\" // kept\n)\n",
                "example.com/shop/c",
                "package a\n\nimport (\n\t\"fmt\"\n\n\t\"go.uber.org/zap\"\n\n\t\"example.com/shop/b\" // kept\n\t\"example.com/shop/c\"\n)\n",
            ),
            (
                "package a\n\nimport (\"fmt\")\n",
                "os",
                "package a\n\nimport (\"fmt\"; \"os\")\n",
            ),
        ] {
            assert_eq!(with_the_import(before, import_path), after, "{before}");
        }
    }
}
