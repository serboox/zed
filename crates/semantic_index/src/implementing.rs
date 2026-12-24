use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use tree_sitter::{Node, Tree};
use util::ResultExt as _;

use crate::definitions::Definition;
use crate::dependencies::{Asker, Dependencies, LookedFor};
use crate::languages;
use crate::meaning::Abroad;
use crate::per_language;
use crate::receivers::{ParsedText, Surroundings};
use crate::symbols::Symbols;

mod go;
mod java;
mod rust;

pub use go::{GoChoice, GoMethod};

/// Stand around the body of a member while its text is put together. No source holds
/// them.
const BODY_STARTS: char = '\u{1}';
const BODY_ENDS: char = '\u{2}';

/// More than this is generated and declares nothing anybody implements.
const LONGEST_FILE: u64 = 4 * 1024 * 1024;

/// What is in `range` gives way to `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub range: Range<usize>,
    pub text: String,
}

/// What the written members name and the file does not see yet: a package of Go or a
/// type of Java.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub path: String,
    /// The name of a Go package whose path does not say it.
    pub alias: Option<String>,
}

/// Members to be written into a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stubs {
    /// In the order of the places they are for, none reaching into another.
    pub changes: Vec<Change>,
    /// The change the first body is in, and where in the text of that.
    pub first_body: (usize, Range<usize>),
    pub imports: Vec<Import>,
}

/// An interface, a trait or a class that a type says it is built on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltOn {
    pub name: String,
    /// How many of its members the type lacks. `None` where its declaration is nowhere to
    /// be found.
    pub lacks: Option<usize>,
}

/// What a type lacks of what it says it is built on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lacking {
    pub built_on: Vec<BuiltOn>,
    /// How many members there are to write.
    pub count: usize,
    pub are_methods: bool,
    /// `None` where there is nothing to write.
    pub stubs: Option<Stubs>,
}

/// Finds what a type lacks to implement what it says it does, or what it could.
///
/// The index says where an interface is declared, and its own file says the rest: what
/// the index keeps of a method is not enough to write it again.
pub struct Implementing<'a> {
    store: &'a Symbols,
    surroundings: &'a Surroundings<'a>,
    dependencies: Option<&'a Dependencies>,
    asker: &'a Asker,
    text: &'a ParsedText,
    /// One level of it, for a file that shows none.
    indentation: &'a str,
    read: RefCell<HashMap<PathBuf, Option<Rc<Source>>>>,
}

impl<'a> Implementing<'a> {
    /// `text` is the file of the type as it reads now, and `asker` says which one that is.
    pub fn new(
        store: &'a Symbols,
        surroundings: &'a Surroundings<'a>,
        dependencies: Option<&'a Dependencies>,
        asker: &'a Asker,
        text: &'a ParsedText,
        indentation: &'a str,
    ) -> Self {
        Self {
            store,
            surroundings,
            dependencies,
            asker,
            text,
            indentation,
            read: RefCell::default(),
        }
    }

    /// What the type at byte `at` lacks of all it says it is built on, or of the one that
    /// is called `of`. `None` where no type there says so.
    pub fn lacking_at(&self, at: usize, of: Option<&str>) -> Result<Option<Lacking>> {
        let at = past_the_indentation(self.text.text(), at);
        match self.text.language.as_str() {
            "java" => java::lacking_at(self, at, of),
            "rust" => rust::lacking_at(self, at, of),
            _ => Ok(None),
        }
    }

    fn open_source(&self) -> Rc<Source> {
        let path = self.asker.root.join(&self.asker.path);
        if let Some(Some(known)) = self.read.borrow().get(&path) {
            return known.clone();
        }
        let source = Rc::new(Source {
            path: path.clone(),
            of_the_project: Some(self.asker.path.clone()),
            text: self.text.text().to_string(),
            tree: self.text.tree.clone(),
        });
        self.read.borrow_mut().insert(path, Some(source.clone()));
        source
    }

    /// The file a declaration of the project is in.
    fn source_of(&self, one: &Definition) -> Option<Rc<Source>> {
        if one.path == self.asker.path {
            return Some(self.open_source());
        }
        self.source_at(&self.asker.root.join(&one.path), Some(&one.path))
    }

    fn source_at(&self, path: &Path, of_the_project: Option<&str>) -> Option<Rc<Source>> {
        if let Some(known) = self.read.borrow().get(path) {
            return known.clone();
        }
        let source = Source::read(&self.text.language, path, of_the_project)
            .log_err()
            .flatten()
            .map(Rc::new);
        self.read
            .borrow_mut()
            .insert(path.to_path_buf(), source.clone());
        source
    }

    /// The type declared at one of these places outside the project, and its file.
    fn found_abroad(&self, among: Vec<Abroad>) -> Option<(Rc<Source>, Definition)> {
        let found = self
            .dependencies?
            .find(self.asker, &LookedFor::Name(among))
            .into_iter()
            .find(|found| {
                per_language::declares_a_type(&found.definition.language, &found.definition.kind)
            })?;
        Some((self.source_at(&found.path, None)?, found.definition))
    }
}

/// A file and its parse.
struct Source {
    path: PathBuf,
    /// How the store of the project spells the path, for a file of the project.
    of_the_project: Option<String>,
    text: String,
    tree: Tree,
}

impl Source {
    fn read(language: &str, path: &Path, of_the_project: Option<&str>) -> Result<Option<Self>> {
        let about = std::fs::metadata(path).with_context(|| format!("looking at {path:?}"))?;
        if about.len() > LONGEST_FILE {
            return Ok(None);
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path:?}"))?;
        Ok(Some(Self {
            path: path.to_path_buf(),
            of_the_project: of_the_project.map(str::to_string),
            tree: parsed(language, &text)?,
            text,
        }))
    }

    fn text_of(&self, node: Node) -> &str {
        self.text.get(node.byte_range()).unwrap_or_default()
    }

    /// The declaration of `name` the index has seen on `line`, or the first there is where
    /// the file has moved on since.
    fn declaration(&self, kinds: &[&str], name: &str, line: Option<u32>) -> Option<Node<'_>> {
        let mut first: Option<Node> = None;
        let mut waiting = vec![self.tree.root_node()];
        while let Some(node) = waiting.pop() {
            let is_named_so = kinds.contains(&node.kind())
                && node
                    .child_by_field_name("name")
                    .is_some_and(|named| self.text_of(named) == name);
            if is_named_so {
                if line.is_none_or(|line| node.start_position().row as u32 + 1 == line) {
                    return Some(node);
                }
                if first.is_none_or(|first| node.start_byte() < first.start_byte()) {
                    first = Some(node);
                }
            }
            if node.kind() != "block" {
                waiting.extend(parts_of(node));
            }
        }
        first
    }
}

fn parsed(language: &str, text: &str) -> Result<Tree> {
    let grammar = languages::grammar_parsing(language)
        .with_context(|| format!("the editor ships no grammar for {language}"))?;
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar)
        .with_context(|| format!("loading the {language} grammar"))?;
    languages::parsed(&mut parser, language, text.as_bytes())
        .with_context(|| format!("parsing this {language} text"))
}

fn is_a_comment(node: &Node) -> bool {
    matches!(node.kind(), "comment" | "line_comment" | "block_comment")
}

fn parts_of<'tree>(node: Node<'tree>) -> impl Iterator<Item = Node<'tree>> {
    (0..node.named_child_count() as u32)
        .filter_map(move |at| node.named_child(at))
        .filter(|part| !is_a_comment(part))
}

fn part_of_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    parts_of(node).find(|part| part.kind() == kind)
}

/// Everything right inside a node, brackets and keywords among it.
fn everything_in<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

/// Whether a place is in a node, and not merely beside it.
fn is_inside(node: Node, at: usize) -> bool {
    node.start_byte() < at && at < node.end_byte()
}

/// The same place, or the first word of the line where it is somewhere before that.
fn past_the_indentation(text: &str, at: usize) -> usize {
    let at = at.min(text.len());
    let Some((before, after)) = text.split_at_checked(at) else {
        return at;
    };
    let line = before.rsplit('\n').next().unwrap_or_default();
    let blank = after.len() - after.trim_start_matches([' ', '\t']).len();
    let ends_the_line = after
        .get(blank..)
        .is_none_or(|rest| rest.is_empty() || rest.starts_with('\n'));
    match line.trim().is_empty() && !ends_the_line {
        true => at + blank,
        false => at,
    }
}

fn indentation_at(text: &str, at: usize) -> &str {
    let line = text
        .get(..at)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |end| end + 1);
    let line = text.get(line..).unwrap_or_default();
    let written = line
        .find(|character| character != ' ' && character != '\t')
        .unwrap_or(line.len());
    line.get(..written).unwrap_or_default()
}

/// What one level of indentation is in a text, by the first line that has one more than
/// the brace it is in.
fn level_in(text: &str) -> Option<&str> {
    let mut opened: Option<&str> = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let indentation = indentation_at(line, 0);
        if let Some(outer) = opened
            && let Some(level) = indentation.strip_prefix(outer)
            && !level.is_empty()
        {
            return Some(level);
        }
        opened = line.trim_end().ends_with('{').then_some(indentation);
    }
    None
}

/// One member to write, without its indentation: a tab stands for every level below its
/// own.
struct Member {
    text: String,
    /// It takes one line and stands right under another of the kind.
    is_a_line: bool,
}

/// Where new members go and what goes around them.
struct Place {
    range: Range<usize>,
    before: String,
    after: String,
    indentation: String,
    level: String,
}

impl Place {
    /// Before the brace that closes `body`, where the last thing in it ends at `follows`.
    /// `None` where it is not closed yet.
    fn at_the_end_of(
        body: Node,
        follows: Option<usize>,
        declaration: Node,
        text: &str,
        level: &str,
    ) -> Option<Self> {
        let closes_at = body.end_byte().checked_sub(1)?;
        if text.get(closes_at..body.end_byte()) != Some("}") {
            return None;
        }
        let starts_at = follows.unwrap_or(body.start_byte() + 1);
        let between = text.get(starts_at..closes_at)?;
        let level = level_in(text).unwrap_or(level);
        let outer = match between.rsplit_once('\n') {
            Some((_, indentation)) if indentation.trim().is_empty() => indentation,
            _ => indentation_at(text, declaration.start_byte()),
        };
        let of_the_others = parts_of(body)
            .next()
            .map(|first| indentation_at(text, first.start_byte()))
            .filter(|indentation| indentation.len() > outer.len());
        Some(Self {
            range: match between.trim().is_empty() {
                true => starts_at..closes_at,
                false => closes_at..closes_at,
            },
            before: match follows {
                Some(_) => "\n\n".to_string(),
                None => "\n".to_string(),
            },
            after: format!("\n{outer}"),
            indentation: of_the_others.map_or_else(|| format!("{outer}{level}"), str::to_string),
            level: level.to_string(),
        })
    }

    /// How many columns a line of a member may take.
    fn room(&self) -> usize {
        const WIDTH: usize = 100;
        const OF_A_TAB: usize = 4;
        let tabs = self.indentation.matches('\t').count();
        WIDTH.saturating_sub(self.indentation.len() + tabs * (OF_A_TAB - 1))
    }

    /// The members one after another. `None` where there is none.
    fn filled_with(self, members: &[Member]) -> Option<(Change, Range<usize>)> {
        let mut marked = self.before;
        let mut above: Option<&Member> = None;
        for member in members {
            if let Some(above) = above {
                marked.push_str(match above.is_a_line && member.is_a_line {
                    true => "\n",
                    false => "\n\n",
                });
            }
            above = Some(member);
            for (row, line) in member.text.lines().enumerate() {
                if row > 0 {
                    marked.push('\n');
                }
                let written = line.trim_start_matches('\t');
                if !written.is_empty() {
                    marked.push_str(&self.indentation);
                    marked.push_str(&self.level.repeat(line.len() - written.len()));
                    marked.push_str(written);
                }
            }
        }
        marked.push_str(&self.after);
        let (text, first_body) = without_marks(&marked);
        let change = Change {
            range: self.range,
            text,
        };
        Some((change, first_body?))
    }
}

/// The text without the marks of the bodies, and where the first of those is in it.
fn without_marks(marked: &str) -> (String, Option<Range<usize>>) {
    let mut text = String::with_capacity(marked.len());
    let mut starts_at = None;
    let mut first = None;
    for character in marked.chars() {
        match character {
            BODY_STARTS => starts_at = Some(text.len()),
            BODY_ENDS => {
                if let Some(start) = starts_at
                    && first.is_none()
                {
                    first = Some(start..text.len());
                }
            }
            character => text.push(character),
        }
    }
    (text, first)
}

/// The text of a node on one line, and with one space wherever it has some.
fn on_one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::dependencies::{GoSources, JavaSources, RustSources, Toolchains};
    use crate::go_packages::GoModules;
    use crate::symbols;

    /// A project in `project`, and beside it in `goroot`, `modules`, `library` and `jdk`
    /// what it uses.
    pub(super) struct World {
        held: tempfile::TempDir,
        store: Symbols,
        modules: GoModules,
        dependencies: Dependencies,
    }

    pub(super) fn a_world(files: &[(&str, &str)]) -> World {
        let held = tempfile::tempdir().expect("a directory");
        let at = held.path();
        let platform = at.join("src.zip");
        let mut archive =
            zip::ZipWriter::new(std::fs::File::create(&platform).expect("creating the archive"));
        for (name, contents) in files {
            if let Some(name) = name.strip_prefix("jdk/") {
                archive
                    .start_file(name, zip::write::FileOptions::default())
                    .expect("starting a file");
                archive
                    .write_all(contents.as_bytes())
                    .expect("writing a file");
                continue;
            }
            let path = at.join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(path, contents).expect("a file");
        }
        archive.finish().expect("finishing the archive");
        std::fs::create_dir_all(at.join("project")).expect("the project's directory");

        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(&at.join("project"), 2, &store).expect("the build");
        let toolchains = Toolchains::at(
            GoSources {
                root: Some(at.join("goroot")),
                module_cache: Some(at.join("modules")),
            },
            RustSources {
                cargo_home: Some(at.join("cargo")),
                library: Some(at.join("library")),
            },
            JavaSources {
                platform: Some(platform),
                maven: None,
                gradle: None,
            },
            Vec::new(),
        );
        World {
            modules: GoModules::read(&at.join("project")),
            dependencies: Dependencies::new(at.join("kept"), toolchains),
            store,
            held,
        }
    }

    impl World {
        /// Asks about the place of the `|` in a file that reads as `text` now.
        pub(super) fn asked<Answer>(
            &self,
            path: &str,
            text: &str,
            question: impl FnOnce(&Implementing, usize) -> Answer,
        ) -> Answer {
            let at = text.find('|').expect("the cursor");
            let root = self.held.path().join("project");
            let asker = Asker {
                root: root.clone(),
                path: path.to_string(),
                language: languages::claiming(path).expect("a language").to_string(),
                include_roots: Vec::new(),
            };
            let text = ParsedText::read(&asker.language, text.replacen('|', "", 1))
                .expect("the text parses")
                .expect("its members are known");
            let surroundings =
                Surroundings::new(&root, Some((path, text.text())), Some(&self.modules));
            question(
                &Implementing::new(
                    &self.store,
                    &surroundings,
                    Some(&self.dependencies),
                    &asker,
                    &text,
                    "    ",
                ),
                at,
            )
        }

        /// The file with everything written that is missing where the `|` is, the first
        /// body marked, and what has to be imported.
        pub(super) fn written(&self, path: &str, text: &str) -> (String, Vec<String>) {
            let lacking = self
                .asked(path, text, |asked, at| asked.lacking_at(at, None))
                .expect("an answer")
                .expect("a type that is built on something");
            let stubs = lacking.stubs.expect("something to write");
            with_the_first_body_marked(&text.replacen('|', "", 1), &stubs)
        }
    }

    pub(super) fn with_the_first_body_marked(text: &str, stubs: &Stubs) -> (String, Vec<String>) {
        let mut written = String::new();
        let mut from = 0;
        for (at, change) in stubs.changes.iter().enumerate() {
            written.push_str(&text[from..change.range.start]);
            let (holds_it, body) = &stubs.first_body;
            if *holds_it == at {
                written.push_str(&change.text[..body.start]);
                written.push('«');
                written.push_str(&change.text[body.clone()]);
                written.push('»');
                written.push_str(&change.text[body.end..]);
            } else {
                written.push_str(&change.text);
            }
            from = change.range.end;
        }
        written.push_str(&text[from..]);
        let imports = stubs
            .imports
            .iter()
            .map(|import| match &import.alias {
                Some(alias) => format!("{alias} {}", import.path),
                None => import.path.clone(),
            })
            .collect();
        (written, imports)
    }

    #[test]
    fn a_cursor_in_the_indentation_is_about_what_follows_it() {
        for (text, at, expected) in [
            ("a\n    b", 2, 6),
            ("a\n    b", 4, 6),
            ("a\n    b", 6, 6),
            ("a\n    b c", 7, 7),
            ("a\n    \nb", 4, 4),
            ("a", 9, 1),
        ] {
            assert_eq!(past_the_indentation(text, at), expected, "{text:?} at {at}");
        }
    }

    #[test]
    fn a_level_is_what_the_text_shows() {
        for (text, expected) in [
            ("class A {\n  int a;\n}\n", Some("  ")),
            ("class A {\n\n\tint a;\n}\n", Some("\t")),
            ("  impl A {\n      fn a();\n", Some("    ")),
            ("class A {\n}\n", None),
        ] {
            assert_eq!(level_in(text), expected, "{text:?}");
        }
    }
}
