use tree_sitter::Node;

use crate::go_packages;
use crate::modules;
use crate::written_types::last_of;

/// How a line at the head of a file says what the file is a part of or what it
/// uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum What {
    /// The package the file is of. A Java file that says none is of the one
    /// with no name, and that is said here too.
    Package,
    /// One thing under one name.
    Imports,
    /// Everything a package, a module or a namespace offers.
    ImportsAll,
    /// `import static shop.Shelf.LIMIT;`
    ImportsAMember,
    ImportsAllMembers,
    /// `#include "shelf.h"`, looked for beside the file first.
    IncludesFromHere,
    /// `#include <shelf.h>`
    Includes,
    /// `#include_next <shelf.h>`: the one the headers after this one hide.
    IncludesTheNext,
}

const EVERY_WHAT: [What; 8] = [
    What::Package,
    What::Imports,
    What::ImportsAll,
    What::ImportsAMember,
    What::ImportsAllMembers,
    What::IncludesFromHere,
    What::Includes,
    What::IncludesTheNext,
];

impl What {
    pub(crate) fn number(self) -> i64 {
        EVERY_WHAT
            .iter()
            .position(|one| *one == self)
            .map_or(0, |at| at as i64)
    }

    pub(crate) fn numbered(number: i64) -> Option<Self> {
        EVERY_WHAT.get(usize::try_from(number).ok()?).copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub what: What,
    /// The name it is known by in the file, empty where the line gives none.
    pub name: String,
    /// The path as the language writes it.
    pub means: String,
}

impl Said {
    fn new(what: What, name: &str, means: &str) -> Self {
        Self {
            what,
            name: name.to_string(),
            means: means.to_string(),
        }
    }
}

/// What the lines at the top level of a file say. A line inside a function or
/// an inline Rust module holds only there, and is left out.
pub fn said_in(language: &str, root: Node, contents: &[u8]) -> Vec<Said> {
    match language {
        "java" => said_in_java(root, contents),
        "go" => said_in_go(root, contents),
        "rust" => said_in_rust(root, contents),
        "c" | "cpp" => {
            let mut said = Vec::new();
            said_in_c(root, contents, &mut said);
            said
        }
        _ => Vec::new(),
    }
}

/// The same for text that is not parsed yet.
pub fn said_in_text(language: &str, text: &str) -> Vec<Said> {
    let Some(grammar) = crate::languages::grammar_parsing(language) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return Vec::new();
    }
    crate::languages::parsed(&mut parser, language, text.as_bytes())
        .map(|tree| said_in(language, tree.root_node(), text.as_bytes()))
        .unwrap_or_default()
}

fn path_at(node: Node, contents: &[u8]) -> Option<String> {
    let written: String = node
        .utf8_text(contents)
        .ok()?
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    (!written.is_empty()).then_some(written)
}

fn said_in_java(root: Node, contents: &[u8]) -> Vec<Said> {
    let mut said = Vec::new();
    let mut package = String::new();
    let mut cursor = root.walk();
    for line in root.named_children(&mut cursor) {
        if !matches!(line.kind(), "package_declaration" | "import_declaration") {
            continue;
        }
        let mut cursor = line.walk();
        let mut path = None;
        let mut is_static = false;
        let mut is_everything = false;
        for part in line.children(&mut cursor) {
            match part.kind() {
                "static" => is_static = true,
                "asterisk" => is_everything = true,
                "identifier" | "scoped_identifier" => path = path_at(part, contents),
                _ => {}
            }
        }
        let Some(path) = path else {
            continue;
        };
        if line.kind() == "package_declaration" {
            package = path;
            continue;
        }
        let what = match (is_static, is_everything) {
            (false, false) => What::Imports,
            (false, true) => What::ImportsAll,
            (true, false) => What::ImportsAMember,
            (true, true) => What::ImportsAllMembers,
        };
        let name = match is_everything {
            true => "",
            false => path.rsplit('.').next().unwrap_or_default(),
        };
        said.push(Said::new(what, name, &path));
    }
    said.push(Said::new(What::Package, "", &package));
    said
}

fn said_in_go(root: Node, contents: &[u8]) -> Vec<Said> {
    let mut said = Vec::new();
    let mut cursor = root.walk();
    for line in root.named_children(&mut cursor) {
        match line.kind() {
            "package_clause" => said.extend(
                line.named_child(0)
                    .and_then(|name| path_at(name, contents))
                    .map(|name| Said::new(What::Package, "", &name)),
            ),
            "import_declaration" => {
                let mut imports = Vec::new();
                go_packages::collect_imports(line, contents, &mut imports);
                said.extend(
                    imports
                        .iter()
                        .map(|import| Said::new(What::Imports, &import.binds, &import.path)),
                );
            }
            _ => {}
        }
    }
    said
}

fn said_in_rust(root: Node, contents: &[u8]) -> Vec<Said> {
    let mut said = Vec::new();
    let mut cursor = root.walk();
    for line in root.named_children(&mut cursor) {
        if line.kind() == "use_declaration" {
            said.extend(said_by_a_use(line, contents));
        }
    }
    said
}

/// What one Rust `use` brings in, sorted, since a `use` list has no order.
pub(crate) fn said_by_a_use(declaration: Node, contents: &[u8]) -> Vec<Said> {
    let Some((named, globs)) = modules::brought_in_by_a_use(declaration, contents) else {
        return Vec::new();
    };
    let mut said: Vec<Said> = named
        .into_iter()
        .map(|(name, means)| {
            let means = without_spaces(&means);
            // `use shelf::{self}` brings in the module under its own name.
            match means.strip_suffix("::self") {
                Some(module) if name == "self" => Said::new(What::Imports, last_of(module), module),
                Some(module) => Said::new(What::Imports, &name, module),
                None => Said::new(What::Imports, &name, &means),
            }
        })
        .chain(
            globs
                .into_iter()
                .map(|path| Said::new(What::ImportsAll, "", &without_spaces(&path))),
        )
        .collect();
    said.sort_by(|left, right| {
        (left.what.number(), &left.name, &left.means).cmp(&(
            right.what.number(),
            &right.name,
            &right.means,
        ))
    });
    said
}

fn without_spaces(path: &str) -> String {
    path.chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn said_in_c(node: Node, contents: &[u8], said: &mut Vec<Said>) {
    let mut cursor = node.walk();
    for line in node.named_children(&mut cursor) {
        match line.kind() {
            "preproc_include" => said.extend(said_by_an_include(line, contents)),
            "preproc_call" => said.extend(said_by_an_include_next(line, contents)),
            "using_declaration" => said.extend(said_by_a_using(line, contents)),
            // Most headers are one `#ifndef`, and many hold an `extern "C"`.
            "preproc_ifdef"
            | "preproc_if"
            | "preproc_else"
            | "preproc_elif"
            | "preproc_elifdef"
            | "linkage_specification"
            | "declaration_list" => said_in_c(line, contents, said),
            _ => {}
        }
    }
}

fn said_by_an_include(line: Node, contents: &[u8]) -> Option<Said> {
    let path = line.child_by_field_name("path")?;
    let what = match path.kind() {
        "string_literal" => What::IncludesFromHere,
        "system_lib_string" => What::Includes,
        _ => return None,
    };
    let written = path
        .utf8_text(contents)
        .ok()?
        .trim_matches(['"', '<', '>'])
        .trim();
    (!written.is_empty()).then(|| Said::new(what, "", written))
}

fn said_by_an_include_next(line: Node, contents: &[u8]) -> Option<Said> {
    let directive = line
        .child_by_field_name("directive")?
        .utf8_text(contents)
        .ok()?;
    let written = line
        .child_by_field_name("argument")?
        .utf8_text(contents)
        .ok()?;
    let is_the_next = directive
        .trim_start_matches('#')
        .trim_start()
        .starts_with("include_next");
    let path = written.trim().trim_matches(['"', '<', '>']).trim();
    (is_the_next && !path.is_empty()).then(|| Said::new(What::IncludesTheNext, "", path))
}

fn said_by_a_using(line: Node, contents: &[u8]) -> Option<Said> {
    let mut cursor = line.walk();
    let mut is_a_namespace = false;
    let mut path = None;
    for part in line.children(&mut cursor) {
        match part.kind() {
            "namespace" => is_a_namespace = true,
            "enum" => return None,
            "identifier" | "qualified_identifier" => path = path_at(part, contents),
            _ => {}
        }
    }
    let path = path?;
    let path = path.trim_start_matches("::");
    Some(match is_a_namespace {
        true => Said::new(What::ImportsAll, "", path),
        false => Said::new(What::Imports, last_of(path), path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(language: &str, text: &str) -> Vec<(What, String, String)> {
        said_in_text(language, text)
            .into_iter()
            .map(|one| (one.what, one.name, one.means))
            .collect()
    }

    fn line(what: What, name: &str, means: &str) -> (What, String, String) {
        (what, name.to_string(), means.to_string())
    }

    #[test]
    fn an_include_of_the_next_header_is_told_from_an_include() {
        assert_eq!(
            said_in_text(
                "cpp",
                "#include <shelf.h>\n# include_next <bin.h>\n#pragma once\n"
            ),
            vec![
                Said::new(What::Includes, "", "shelf.h"),
                Said::new(What::IncludesTheNext, "", "bin.h"),
            ]
        );
    }

    #[test]
    fn every_what_is_read_back_as_it_was_written() {
        for what in EVERY_WHAT {
            assert_eq!(What::numbered(what.number()), Some(what));
        }
        assert_eq!(What::numbered(-1), None);
        assert_eq!(What::numbered(EVERY_WHAT.len() as i64), None);
    }

    #[test]
    fn a_java_file_says_its_package_and_all_four_kinds_of_import() {
        assert_eq!(
            read(
                "java",
                "package shop.stock;\n\
                 import shop.dust.Broom;\n\
                 import shop.bins.*;\n\
                 import static shop.Limits.MOST;\n\
                 import static shop.Limits.*;\n\
                 class Shelf { String text = \"import a.B;\"; }\n"
            ),
            vec![
                line(What::Imports, "Broom", "shop.dust.Broom"),
                line(What::ImportsAll, "", "shop.bins"),
                line(What::ImportsAMember, "MOST", "shop.Limits.MOST"),
                line(What::ImportsAllMembers, "", "shop.Limits"),
                line(What::Package, "", "shop.stock"),
            ]
        );
        assert_eq!(
            read("java", "class Shelf {}\n"),
            vec![line(What::Package, "", "")],
            "a file that says no package is of the one with no name"
        );
    }

    #[test]
    fn a_rust_file_says_what_its_own_top_level_brings_in() {
        assert_eq!(
            read(
                "rust",
                "pub use bins::{self, near::Bin as Box, far::*};\n\
                 mod tests { use super::*; }\n\
                 fn f() { use dust::Broom; }\n"
            ),
            vec![
                line(What::Imports, "Box", "bins::near::Bin"),
                line(What::Imports, "bins", "bins"),
                line(What::ImportsAll, "", "bins::far"),
            ]
        );
    }

    #[test]
    fn a_header_says_what_it_includes_from_inside_its_guard() {
        assert_eq!(
            read(
                "cpp",
                "#ifndef SHELF\n#include \"bin.h\"\n#include <stock/dust.h>\n#include OTHER\n\
                 #endif\nusing namespace shop::stock;\nusing shop::Broom;\n\
                 void f() { using namespace hidden; }\n"
            ),
            vec![
                line(What::IncludesFromHere, "", "bin.h"),
                line(What::Includes, "", "stock/dust.h"),
                line(What::ImportsAll, "", "shop::stock"),
                line(What::Imports, "Broom", "shop::Broom"),
            ]
        );
    }

    #[test]
    fn a_go_file_says_its_package_and_what_it_imports_under_which_name() {
        assert_eq!(
            read(
                "go",
                "// package other\npackage shelf\n\nimport \"fmt\"\n\nimport (\n\t\"math/rand/v2\"\n\t\
                 kept \"example.com/stock\"\n\t_ \"example.com/driver\"\n)\n"
            ),
            vec![
                line(What::Package, "", "shelf"),
                line(What::Imports, "fmt", "fmt"),
                line(What::Imports, "rand", "math/rand/v2"),
                line(What::Imports, "kept", "example.com/stock"),
            ]
        );
    }
}
