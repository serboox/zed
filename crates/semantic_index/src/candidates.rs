use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::definitions::Definition;
use crate::meaning::Meaning;
use crate::per_language;
use crate::symbols::{Placement, Symbols};
use crate::targets::ARRANGED_BY_MODULES;

/// How many declarations of one name are worth offering a reader to choose from.
pub const MOST_CANDIDATES: usize = 20;

/// A name declared more often than this is a habit of the project -- `new`,
/// `run`, a field of generated code -- and which of them are near is not worth
/// reading them all for.
const MOST_WORTH_RANKING: usize = 2000;

/// Where the name being asked about is written.
#[derive(Debug, Clone, Copy)]
pub struct AskedFrom<'a> {
    /// Relative to the project root, as the store spells it.
    pub path: &'a str,
    /// Zero-based.
    pub row: u32,
    /// What the file says it uses, beyond what the store holds of it.
    pub brought_in: &'a [BroughtIn],
    /// The name is selected from a value, so nothing a package declares can be
    /// meant by it.
    pub through_a_value: bool,
}

/// A part of the project one file says it uses. Both are matched by how a path
/// ends, since an import is written from a source root this knows nothing about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroughtIn {
    Directory(String),
    /// Without its extension: a header is included, and the body beside it is
    /// what the reader wants.
    File(String),
}

impl BroughtIn {
    pub(crate) fn holds(&self, path: &str) -> bool {
        match self {
            Self::Directory(directory) => ends_with_the_path(directory_of(path), directory),
            Self::File(file) => ends_with_the_path(without_its_extension(path), file),
        }
    }

    /// Whether `path` ends with the whole of this, its extension and all.
    pub(crate) fn is_the_end_of(&self, path: &str) -> bool {
        ends_with_the_path(path, self.path())
    }

    pub(crate) fn path(&self) -> &str {
        match self {
            Self::Directory(path) | Self::File(path) => path,
        }
    }
}

/// How near a declaration is to the name that may mean it, nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Nearness {
    SameFile,
    SameDirectory,
    BroughtIn,
    Elsewhere,
}

/// The declarations a name may mean where the name alone cannot say which,
/// nearest first and at most [`MOST_CANDIDATES`].
///
/// Never exactly one, but for Python where [`is_told_by_the_file`] says so: a
/// list of one reads as an answer, and what a name means for certain is
/// [`crate::resolution`]'s to say. Nothing at all where there are more than a
/// reader would go through and none is nearer than the rest.
pub fn candidates(
    store: &Symbols,
    language: &str,
    name: &str,
    asked: AskedFrom,
) -> Result<Vec<Definition>> {
    let mut found = store.every_declaration(language, name, MOST_WORTH_RANKING + 1)?;
    if found.len() > MOST_WORTH_RANKING {
        return Ok(Vec::new());
    }
    let is_bound_here = store.locals_in(asked.path)?.iter().any(|local| {
        local.name == name && local.from_row <= asked.row && asked.row <= local.to_row
    });
    if is_bound_here {
        return Ok(Vec::new());
    }
    if language == "python" {
        found.retain(|one| can_be_written_in_python(one, asked.through_a_value));
        if let [only] = found.as_slice()
            && is_told_by_the_file(only, asked)
            && !(only.path == asked.path && only.line == asked.row + 1)
        {
            return Ok(found);
        }
    }
    nearest_first(store, language, asked, found)
}

/// What a class declares is reached through the class or a value of it only.
fn can_be_written_in_python(one: &Definition, through_a_value: bool) -> bool {
    through_a_value || one.owner.is_none()
}

/// Whether the one declaration the project has for a name of Python is more
/// than a guess.
///
/// Such a name is asked about where its types say nothing, and most of what is
/// written so belongs to a library. The project's own is meant where the file
/// declares it or at least uses the file that does.
pub fn is_told_by_the_file(one: &Definition, asked: AskedFrom) -> bool {
    can_be_written_in_python(one, asked.through_a_value)
        && (one.path == asked.path || asked.brought_in.iter().any(|part| part.holds(&one.path)))
}

/// The same for the word at byte `start` of a text that is parsed, which has
/// told already that it is no local, and rules out what cannot be written so.
///
/// One declaration left of several is an answer, but for a method of Rust: most
/// of those a project calls are not its own. `with_guesses` for whoever makes
/// sure of that one.
pub fn declarations_a_word_may_mean(
    store: &Symbols,
    meaning: &Meaning,
    start: usize,
    (language, name): (&str, &str),
    asked: AskedFrom,
    with_guesses: bool,
) -> Result<Vec<Definition>> {
    let mut found = store.every_declaration(language, name, MOST_WORTH_RANKING + 1)?;
    if found.len() > MOST_WORTH_RANKING {
        return Ok(Vec::new());
    }
    meaning.keep_what_can_be_meant(start, &mut found)?;
    let is_a_guess = language == ARRANGED_BY_MODULES && asked.through_a_value;
    if let [only] = found.as_slice()
        && (with_guesses || !is_a_guess)
        && !(only.path == asked.path && only.line == asked.row + 1)
    {
        return Ok(found);
    }
    nearest_first(store, language, asked, found)
}

fn nearest_first(
    store: &Symbols,
    language: &str,
    asked: AskedFrom,
    mut found: Vec<Definition>,
) -> Result<Vec<Definition>> {
    // Whoever is on one of the declarations is not asking which of them it is.
    if found
        .iter()
        .any(|one| one.path == asked.path && one.line == asked.row + 1)
    {
        return Ok(Vec::new());
    }
    if asked.through_a_value {
        found.retain(|one| !per_language::declares_at_package_level(&one.language, &one.kind));
    }

    let modules = modules_brought_in(store, language, asked.path)?;
    let mut brings_in: HashMap<String, bool> = HashMap::new();
    let mut ranked = Vec::with_capacity(found.len());
    for one in found {
        let nearness = if one.path == asked.path {
            Nearness::SameFile
        } else if directory_of(&one.path) == directory_of(asked.path) {
            Nearness::SameDirectory
        } else {
            let is_brought_in = match brings_in.get(&one.path) {
                Some(known) => *known,
                None => {
                    let known = asked.brought_in.iter().any(|part| part.holds(&one.path))
                        || (!modules.is_empty()
                            && store.placement_of(&one.path)?.is_some_and(|placed| {
                                modules.contains(&(placed.unit, placed.path))
                            }));
                    brings_in.insert(one.path.clone(), known);
                    known
                }
            };
            match is_brought_in {
                true => Nearness::BroughtIn,
                false => Nearness::Elsewhere,
            }
        };
        ranked.push((nearness, one));
    }

    if ranked.len() > MOST_CANDIDATES {
        ranked.retain(|(nearness, _)| *nearness != Nearness::Elsewhere);
    }
    ranked.sort_by(|(left_nearness, left), (right_nearness, right)| {
        left_nearness
            .cmp(right_nearness)
            .then_with(|| left.path.cmp(&right.path))
            .then(left.line.cmp(&right.line))
    });
    ranked.dedup_by(|(_, left), (_, right)| left.path == right.path && left.line == right.line);
    ranked.truncate(MOST_CANDIDATES);
    if ranked.len() < 2 {
        return Ok(Vec::new());
    }
    Ok(ranked.into_iter().map(|(_, one)| one).collect())
}

/// The modules a Rust file's `use` lines lead to, as a crate and a path in it:
/// both the module a name is taken from and the name itself, which may be one.
fn modules_brought_in(
    store: &Symbols,
    language: &str,
    path: &str,
) -> Result<HashSet<(String, String)>> {
    let mut modules = HashSet::new();
    if language != ARRANGED_BY_MODULES {
        return Ok(modules);
    }
    let Some(placed) = store.placement_of(path)? else {
        return Ok(modules);
    };
    for import in store.imports_in(path)? {
        let Some((unit, whole)) = where_a_use_leads(&placed, &import.means) else {
            continue;
        };
        if let Some((module, _)) = whole.rsplit_once("::") {
            modules.insert((unit.clone(), module.to_string()));
        }
        modules.insert((unit, whole));
    }
    Ok(modules)
}

pub(crate) fn where_a_use_leads(placed: &Placement, means: &str) -> Option<(String, String)> {
    let (first, rest) = means.split_once("::")?;
    let (unit, module) = match first {
        "crate" => (placed.unit.clone(), "crate"),
        "self" => (placed.unit.clone(), placed.path.as_str()),
        "super" => (placed.unit.clone(), placed.path.rsplit_once("::")?.0),
        other => (other.to_string(), "crate"),
    };
    Some((unit, format!("{module}::{rest}")))
}

/// What the head of a file says it includes or imports, for the languages whose
/// import lines the store does not hold and which name a path outright.
pub fn brought_in_by(language: &str, head: &str) -> Vec<BroughtIn> {
    let lines = head.lines().map(str::trim);
    match language {
        "c" | "cpp" => lines.filter_map(what_an_include_names).collect(),
        "java" => lines.flat_map(what_a_java_import_names).collect(),
        "python" => lines.flat_map(what_a_python_import_names).collect(),
        _ => Vec::new(),
    }
}

fn what_an_include_names(line: &str) -> Option<BroughtIn> {
    let named = line
        .strip_prefix('#')?
        .trim_start()
        .strip_prefix("include")?
        .trim_start();
    let closing = match named.chars().next()? {
        '"' => '"',
        '<' => '>',
        _ => return None,
    };
    let (path, _) = named.get(1..)?.split_once(closing)?;
    let below: Vec<&str> = path
        .split('/')
        .filter(|segment| !matches!(*segment, "" | "." | ".."))
        .collect();
    let file = without_its_extension(&below.join("/")).to_string();
    (!file.is_empty()).then_some(BroughtIn::File(file))
}

fn what_a_java_import_names(line: &str) -> Vec<BroughtIn> {
    // The same package is often written under a second root, as tests are.
    if let Some((package, _)) = line
        .strip_prefix("package ")
        .and_then(|rest| rest.split_once(';'))
    {
        return vec![BroughtIn::Directory(package.trim().replace('.', "/"))];
    }
    let Some(named) = line
        .strip_prefix("import ")
        .and_then(|rest| rest.split_once(';'))
        .map(|(named, _)| named.trim())
    else {
        return Vec::new();
    };
    let (is_static, named) = match named.strip_prefix("static ") {
        Some(member) => (true, member.trim_start()),
        None => (false, named),
    };
    let path = named.replace('.', "/");
    // `import static shop.Shelf.LIMIT;` and `import shop.Shelf.Builder;` name a
    // member of `Shelf.java`.
    let around = path
        .rsplit_once('/')
        .map(|(around, _)| BroughtIn::File(around.to_string()));
    match path.strip_suffix("/*") {
        Some(_) if is_static => around.into_iter().collect(),
        Some(directory) => vec![BroughtIn::Directory(directory.to_string())],
        None => std::iter::once(BroughtIn::File(path.clone()))
            .chain(around)
            .collect(),
    }
}

/// The dots of a relative import are left out: how far up it starts is not told
/// by the line alone, and the rest of the path is matched by its end anyway.
fn what_a_python_import_names(line: &str) -> Vec<BroughtIn> {
    let as_a_path = |dotted: &str| dotted.trim().trim_start_matches('.').replace('.', "/");
    // Without its `as shelves`, the brackets around several, or a comment.
    let named = |written: &str| {
        written
            .trim_matches(|letter: char| letter.is_whitespace() || "()\\".contains(letter))
            .split_whitespace()
            .next()
            .filter(|name| !matches!(*name, "*" | "#"))
            .map(as_a_path)
    };
    let mut paths = Vec::new();
    if let Some((module, names)) = line
        .strip_prefix("from ")
        .and_then(|rest| rest.split_once(" import "))
    {
        let module = as_a_path(module);
        // `from shop import shelves` may name a module as well as a class.
        paths.extend(
            names
                .split(',')
                .filter_map(named)
                .map(|name| match module.is_empty() {
                    true => name,
                    false => format!("{module}/{name}"),
                }),
        );
        paths.push(module);
    } else if let Some(names) = line.strip_prefix("import ") {
        paths.extend(names.split(',').filter_map(named));
    }
    paths
        .into_iter()
        .filter(|path| !path.is_empty())
        .flat_map(|path| {
            let package = format!("{path}/__init__");
            [BroughtIn::File(path), BroughtIn::File(package)]
        })
        .collect()
}

pub(crate) fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

pub(crate) fn without_its_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, extension)) if !extension.contains('/') => stem,
        _ => path,
    }
}

/// Whole segments only: `workshelf` does not end with the path `shelf`.
fn ends_with_the_path(path: &str, ending: &str) -> bool {
    path == ending
        || path
            .strip_suffix(ending)
            .is_some_and(|before| !ending.is_empty() && before.ends_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definitions::{Announced, Standing};
    use crate::symbols::{FileFacts, Import, Local};

    fn declared(path: &str, line: u32, language: &str) -> Definition {
        Definition {
            path: path.to_string(),
            name: "sweep".to_string(),
            kind: "function_item".to_string(),
            line,
            language: language.to_string(),
            standing: Standing::Defines,
            owner: None,
            signature: Default::default(),
        }
    }

    fn a_store_of(language: &str, places: &[(&str, u32)]) -> Symbols {
        let store = Symbols::open_in_memory().expect("a store");
        let mut by_path: HashMap<&str, Vec<Definition>> = HashMap::new();
        for (path, line) in places {
            by_path
                .entry(*path)
                .or_default()
                .push(declared(path, *line, language));
        }
        for (path, found) in by_path {
            store.record(path, &found).expect("recording a file");
        }
        store
    }

    fn asked_from<'a>(path: &'a str, brought_in: &'a [BroughtIn]) -> AskedFrom<'a> {
        AskedFrom {
            path,
            row: 99,
            brought_in,
            through_a_value: false,
        }
    }

    fn offered(store: &Symbols, language: &str, asked: AskedFrom) -> Vec<(String, u32)> {
        candidates(store, language, "sweep", asked)
            .expect("an answer")
            .into_iter()
            .map(|one| (one.path, one.line))
            .collect()
    }

    #[test]
    fn the_nearest_declaration_is_offered_first() {
        let store = a_store_of(
            "c",
            &[
                ("a/far.c", 1),
                ("lib/shelf.c", 2),
                ("src/beside.c", 3),
                ("src/uses.c", 4),
            ],
        );
        let brought_in = brought_in_by("c", "#include \"shelf.h\"\n");
        assert_eq!(
            offered(&store, "c", asked_from("src/uses.c", &brought_in)),
            vec![
                ("src/uses.c".to_string(), 4),
                ("src/beside.c".to_string(), 3),
                ("lib/shelf.c".to_string(), 2),
                ("a/far.c".to_string(), 1),
            ]
        );
    }

    #[test]
    fn a_rust_use_line_brings_the_module_it_names_nearer() {
        let store = a_store_of("rust", &[("a/far.rs", 1), ("b/src/shelf.rs", 2)]);
        for (path, unit, module) in [
            ("a/far.rs", "far", "crate"),
            ("b/src/shelf.rs", "stock", "crate::shelf"),
            ("c/src/uses.rs", "uses", "crate"),
        ] {
            if path == "c/src/uses.rs" {
                store
                    .record_facts(
                        path,
                        &FileFacts {
                            imports: vec![Import {
                                name: "sweep".to_string(),
                                means: "stock::shelf::sweep".to_string(),
                                row: 0,
                                column: 0,
                                binds: true,
                            }],
                            ..Default::default()
                        },
                    )
                    .expect("recording an import");
            }
            store
                .record_placement(
                    path,
                    Some(&Placement {
                        unit: unit.to_string(),
                        path: module.to_string(),
                    }),
                )
                .expect("recording where a file sits");
        }
        assert_eq!(
            offered(&store, "rust", asked_from("c/src/uses.rs", &[])),
            vec![
                ("b/src/shelf.rs".to_string(), 2),
                ("a/far.rs".to_string(), 1)
            ]
        );
    }

    #[test]
    fn more_than_a_reader_would_go_through_are_offered_only_where_some_are_near() {
        let paths: Vec<String> = (0..=MOST_CANDIDATES)
            .map(|at| format!("far{at}/one.rs"))
            .collect();
        let mut places: Vec<(&str, u32)> = paths.iter().map(|path| (path.as_str(), 1)).collect();
        let store = a_store_of("rust", &places);
        assert!(offered(&store, "rust", asked_from("src/uses.rs", &[])).is_empty());

        places.extend([("src/uses.rs", 7), ("src/beside.rs", 3)]);
        let store = a_store_of("rust", &places);
        assert_eq!(
            offered(&store, "rust", asked_from("src/uses.rs", &[])),
            vec![
                ("src/uses.rs".to_string(), 7),
                ("src/beside.rs".to_string(), 3)
            ],
            "and those far from it are left out"
        );
    }

    #[test]
    fn never_more_than_the_most_and_never_one_alone() {
        let places: Vec<(&str, u32)> = (1..=MOST_CANDIDATES as u32 + 5)
            .map(|line| ("src/uses.rs", line))
            .collect();
        let store = a_store_of("rust", &places);
        assert_eq!(
            offered(&store, "rust", asked_from("src/uses.rs", &[])).len(),
            MOST_CANDIDATES
        );

        let store = a_store_of("rust", &[("one.rs", 1)]);
        assert!(
            offered(&store, "rust", asked_from("src/uses.rs", &[])).is_empty(),
            "one declaration is the strict rule's to answer or to refuse"
        );
    }

    #[test]
    fn a_name_that_is_a_local_or_a_declaration_where_it_is_asked_about_offers_nothing() {
        let store = a_store_of("rust", &[("one.rs", 1), ("two.rs", 1)]);
        store
            .record_facts(
                "uses.rs",
                &FileFacts {
                    locals: vec![Local {
                        name: "sweep".to_string(),
                        from_row: 4,
                        to_row: 9,
                    }],
                    ..Default::default()
                },
            )
            .expect("recording a local");
        let on = |path, row| AskedFrom {
            row,
            ..asked_from(path, &[])
        };
        assert!(offered(&store, "rust", on("uses.rs", 5)).is_empty());
        assert_eq!(offered(&store, "rust", on("uses.rs", 12)).len(), 2);
        assert!(offered(&store, "rust", on("one.rs", 0)).is_empty());
    }

    #[test]
    fn a_prototype_is_offered_only_where_no_body_answers_for_it() {
        let store = Symbols::open_in_memory().expect("a store");
        let announced = |path: &str, owner: Option<&str>| Definition {
            standing: Standing::Announces(Announced::Method),
            owner: owner.map(str::to_string),
            ..declared(path, 1, "cpp")
        };
        for (path, found) in [
            ("one.cpp", declared("one.cpp", 1, "cpp")),
            ("two.cpp", declared("two.cpp", 1, "cpp")),
            ("one.h", announced("one.h", None)),
            ("three.h", announced("three.h", Some("Shelf"))),
        ] {
            store.record(path, &[found]).expect("recording a file");
        }
        assert_eq!(
            offered(&store, "cpp", asked_from("src/uses.cpp", &[])),
            vec![
                ("one.cpp".to_string(), 1),
                ("three.h".to_string(), 1),
                ("two.cpp".to_string(), 1),
            ]
        );
    }

    #[test]
    fn a_python_import_names_the_modules_it_may_bring_in() {
        let imports = brought_in_by(
            "python",
            "import os, shop.stock as stock\nfrom .shelves import (Shelf, Label as Tag)\n\
             from . import dust  # swept later\nfrom shop.tills import *\nfromage = 1\n",
        );
        for (path, is_brought_in) in [
            ("src/shop/stock.py", true),
            ("src/shop/stock/__init__.py", true),
            ("src/shop/shelves.py", true),
            ("src/shop/dust.py", true),
            ("src/shop/tills.py", true),
            ("src/shop/bookshelves.py", false),
            ("src/shop/other.py", false),
        ] {
            assert_eq!(
                imports.iter().any(|part| part.holds(path)),
                is_brought_in,
                "{path}"
            );
        }
    }

    #[test]
    fn one_python_declaration_is_offered_only_where_the_file_knows_of_it() {
        let store = Symbols::open_in_memory().expect("a store");
        let of_a_class = Definition {
            owner: Some("Shelf".to_string()),
            ..declared("shop/shelves.py", 2, "python")
        };
        store
            .record("shop/shelves.py", &[of_a_class])
            .expect("recording a file");
        let brought_in = brought_in_by("python", "from shop.shelves import Shelf\n");
        let asked = |brought_in: &[BroughtIn], through_a_value| {
            let asked = AskedFrom {
                through_a_value,
                ..asked_from("main.py", brought_in)
            };
            offered(&store, "python", asked)
        };
        assert_eq!(
            asked(&brought_in, true),
            vec![("shop/shelves.py".to_string(), 2)]
        );
        assert_eq!(asked(&[], true), vec![], "a guess");
        assert_eq!(asked(&brought_in, false), vec![], "no name by itself");
    }

    #[test]
    fn an_include_and_an_import_name_the_files_they_bring_in() {
        assert_eq!(
            brought_in_by(
                "cpp",
                "# include <stock/shelf.hpp>\n#include \"../dust.h\"\n#define include\n"
            ),
            vec![
                BroughtIn::File("stock/shelf".to_string()),
                BroughtIn::File("dust".to_string()),
            ]
        );
        let imports = brought_in_by(
            "java",
            "package shop;\nimport shop.stock.Shelf;\nimport shop.dust.*;\n",
        );
        for (path, is_brought_in) in [
            ("src/main/java/shop/stock/Shelf.java", true),
            ("src/main/java/shop/stock/Other.java", false),
            ("src/main/java/shop/Beside.java", true),
            ("src/main/java/shop/dust/Any.java", true),
            ("src/main/java/workshop/dust/Any.java", false),
        ] {
            assert_eq!(
                imports.iter().any(|part| part.holds(path)),
                is_brought_in,
                "{path}"
            );
        }
    }
}
