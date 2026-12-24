use std::collections::HashSet;
use std::ops::Range;

use anyhow::{Context as _, Result};
use tree_sitter::Node;

use crate::languages;
use crate::unknown_names::is_a_script;

/// The languages whose tests are known here.
pub fn are_known_for(language: &str) -> bool {
    is_a_script(language) || matches!(language, "c" | "cpp" | "go" | "java" | "python" | "rust")
}

const SAYS_TEST: &[&str] = &[
    "test",
    "tests",
    "testcase",
    "unittest",
    "unittests",
    "spec",
    "specs",
    "suite",
];
const DIRECTORIES_OF_TESTS: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "spec",
    "unittest",
    "unittests",
];
const DIRECTORIES_OF_A_KIND: &[&str] = &["src", "main", "java", "lib"];

fn says_test(word: &String) -> bool {
    SAYS_TEST.contains(&word.as_str())
}

/// The words a name is made of: `http`, `server` and `start` for `HTTPServer_start`.
pub fn words_of(name: &str) -> Vec<String> {
    let letters: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (at, letter) in letters.iter().enumerate() {
        let before = at.checked_sub(1).and_then(|at| letters.get(at));
        let begins_a_word = before.is_some_and(|before| {
            before.is_numeric() != letter.is_numeric()
                || letter.is_uppercase()
                    && (before.is_lowercase()
                        || letters.get(at + 1).is_some_and(|next| next.is_lowercase()))
        });
        if (begins_a_word || !letter.is_alphanumeric()) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if letter.is_alphanumeric() {
            word.extend(letter.to_lowercase());
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn endings_of(language: &str) -> &'static [&'static str] {
    match language {
        "go" => &[".go"],
        "java" => &[".java"],
        "python" => &[".py"],
        "rust" => &[".rs"],
        "c" | "cpp" => &[
            ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx",
        ],
        _ if is_a_script(language) => {
            &[".tsx", ".ts", ".mts", ".cts", ".jsx", ".js", ".mjs", ".cjs"]
        }
        _ => &[],
    }
}

fn directory_and_file(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn stem_of<'a>(language: &str, file: &'a str) -> Option<&'a str> {
    endings_of(language)
        .iter()
        .find_map(|ending| file.strip_suffix(ending))
}

/// Whether a file is one of tests, by its name and by where it is.
pub fn is_a_test_file(language: &str, path: &str) -> bool {
    let (directory, file) = directory_and_file(path);
    let Some(stem) = stem_of(language, file) else {
        return false;
    };
    let words = words_of(stem);
    let is_named_so = [words.first(), words.last()]
        .into_iter()
        .flatten()
        .any(says_test);
    let is_among_tests = || {
        directory
            .split('/')
            .any(|one| DIRECTORIES_OF_TESTS.contains(&one))
    };
    match language {
        "go" => stem.ends_with("_test"),
        "java" if directory.split('/').any(|one| one == "main") => false,
        "java" => is_named_so || stem.ends_with("IT") || is_among_tests(),
        "python" => is_named_so,
        _ => is_named_so || is_among_tests(),
    }
}

/// What a file is about by its name: `till` for `till.go` and for `till_test.go`. One that
/// stands for its directory is about what that is called as well.
fn is_about(language: &str, path: &str) -> Vec<Vec<String>> {
    let (directory, file) = directory_and_file(path);
    let Some(stem) = stem_of(language, file) else {
        return Vec::new();
    };
    let stem = match language {
        "java" => stem.strip_suffix("IT").unwrap_or(stem),
        _ => stem,
    };
    let words = without_test_words(words_of(stem));
    let stands_for_its_directory =
        words.is_empty() || matches!(stem, "__init__" | "index" | "lib" | "main" | "mod");
    let of_the_directory = directory
        .rsplit('/')
        .find(|one| !DIRECTORIES_OF_TESTS.contains(one))
        .map(words_of)
        .filter(|_| stands_for_its_directory);
    [Some(words), of_the_directory]
        .into_iter()
        .flatten()
        .filter(|words| !words.is_empty())
        .collect()
}

fn without_test_words(words: Vec<String>) -> Vec<String> {
    let mut words = words.as_slice();
    while let Some((first, rest)) = words.split_first()
        && says_test(first)
    {
        words = rest;
    }
    while let Some((last, rest)) = words.split_last()
        && says_test(last)
    {
        words = rest;
    }
    words.to_vec()
}

/// How near two files are among the directories, without those that only say what kind of
/// code is in them.
pub fn nearness(one: &str, other: &str) -> usize {
    let directories = |path: &str| -> Vec<String> {
        directory_and_file(path)
            .0
            .split('/')
            .filter(|one| {
                !one.is_empty()
                    && !DIRECTORIES_OF_TESTS.contains(one)
                    && !DIRECTORIES_OF_A_KIND.contains(one)
            })
            .map(str::to_string)
            .collect()
    };
    let (one, other) = (directories(one), directories(other));
    if one == other {
        return usize::MAX;
    }
    let shared = |pairs: &mut dyn Iterator<Item = (&String, &String)>| {
        pairs.take_while(|(one, other)| one == other).count()
    };
    shared(&mut one.iter().zip(&other)) + shared(&mut one.iter().rev().zip(other.iter().rev()))
}

/// The files of tests that belong to a file of code, or the code that a file of tests is
/// for, by what they are called: those of `files` that are nearest.
pub fn counterparts<'a>(
    language: &str,
    path: &str,
    files: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let is_a_test = is_a_test_file(language, path);
    let about = is_about(language, path);
    let mut found: Vec<(usize, &str)> = files
        .into_iter()
        .filter(|one| {
            *one != path
                && stem_of(language, directory_and_file(one).1).is_some()
                && is_a_test_file(language, one) != is_a_test
                && (language != "go" || directory_and_file(one).0 == directory_and_file(path).0)
                && is_about(language, one)
                    .iter()
                    .any(|one| about.contains(one))
        })
        .map(|one| (nearness(path, one), one))
        .collect();
    let nearest = found.iter().map(|(near, _)| *near).max();
    found.retain(|(near, _)| Some(*near) == nearest);
    let is_a_header = |path: &str| {
        path.rsplit_once('.')
            .is_some_and(|(_, ending)| ending.starts_with('h'))
    };
    found.sort_by_key(|(_, one)| (is_a_header(one), *one));
    found.into_iter().map(|(_, one)| one).collect()
}

/// One test of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    /// As a runner tells it: `TestTill_Put`, or `puts a shelf on top` in a script.
    pub name: String,
    /// The classes, the modules or the titles it stands in, outermost first.
    pub within: Vec<String>,
    /// Where the name is written.
    pub at: Range<usize>,
    pub whole: Range<usize>,
}

/// A function, a method or a type, which tests can be about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub name: String,
    /// The type it is a member of.
    pub owner: Option<String>,
    pub is_a_type: bool,
    pub at: Range<usize>,
    pub whole: Range<usize>,
}

impl Subject {
    /// `Till.Put`
    pub fn written(&self) -> String {
        match &self.owner {
            Some(owner) => format!("{owner}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// What tests stand in: a class, a module of Rust or a `describe` of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub whole: Range<usize>,
    /// Behind the last thing in it, or behind the brace that opens it.
    pub ends_at: usize,
    /// What the lines inside of it begin with, where there are any.
    pub indentation: Option<String>,
    /// What the line it begins on begins with.
    pub outer_indentation: String,
    /// What it is built on: `unittest.TestCase`.
    pub extends: Option<String>,
}

/// How a test shows what it is about, the plainest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tells {
    UsesIt,
    HasItInItsName,
    /// Its name begins with that of the subject, for so many words.
    IsNamedAfterIt(usize),
}

impl Test {
    /// How this test tells that it is about `subject`, where `used` are the names it uses.
    pub fn tells(&self, used: &HashSet<&str>, subject: &Subject) -> Option<Tells> {
        let name = words_of(&subject.name);
        if name.is_empty() {
            return None;
        }
        let owner = subject.owner.as_deref().map(words_of).unwrap_or_default();
        let mut own = words_of(&self.name);
        if own
            .first()
            .is_some_and(|first| matches!(first.as_str(), "benchmark" | "example" | "fuzz"))
        {
            own.remove(0);
        }
        let own = without_test_words(own);
        let around: Vec<String> = self
            .within
            .iter()
            .flat_map(|one| without_test_words(words_of(one)))
            .collect();
        let all = [around.clone(), own.clone()].concat();
        let whole = [owner.clone(), name.clone()].concat();
        let is_said_around = |words: &[String]| {
            !words.is_empty() && around.windows(words.len()).any(|part| part == words)
        };

        if all.starts_with(&whole)
            || own.starts_with(&whole)
            || own.starts_with(&name) && is_said_around(&owner)
        {
            return Some(Tells::IsNamedAfterIt(whole.len()));
        }
        if own.starts_with(&name) && around.is_empty() || around.starts_with(&name) {
            return Some(Tells::IsNamedAfterIt(name.len()));
        }
        let is_a_telling_word = name.len() > 1 || subject.name.chars().count() > 2;
        if is_a_telling_word && all.windows(name.len()).any(|part| part == name) {
            return Some(Tells::HasItInItsName);
        }
        used.contains(subject.name.as_str())
            .then_some(Tells::UsesIt)
    }
}

/// A file read for its tests and for what it declares.
pub struct ReadFile {
    language: String,
    text: String,
    tree: tree_sitter::Tree,
}

impl ReadFile {
    pub fn of(language: &str, text: String) -> Result<Self> {
        let grammar = languages::grammar_parsing(language)
            .with_context(|| format!("the editor ships no grammar for {language}"))?;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar)
            .with_context(|| format!("loading the {language} grammar"))?;
        let tree = languages::parsed(&mut parser, language, text.as_bytes())
            .with_context(|| format!("parsing this {language} text"))?;
        Ok(Self {
            language: language.to_string(),
            text,
            tree,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    pub fn text_of(&self, node: Node) -> &str {
        self.text.get(node.byte_range()).unwrap_or_default()
    }

    pub fn tests(&self) -> Vec<Test> {
        let mut found = Vec::new();
        each_node(self.root(), |node| {
            if let Some((name, whole)) = self.test_declared_by(node) {
                found.push(Test {
                    name: self.title(name).to_string(),
                    within: self.what_is_around(node),
                    at: self.range_of_the_title(name),
                    whole,
                });
            }
            true
        });
        found
    }

    /// The test a place of the file is in.
    pub fn test_at(&self, at: usize) -> Option<Test> {
        self.tests()
            .into_iter()
            .filter(|test| test.whole.start <= at && at <= test.whole.end)
            .min_by_key(|test| test.whole.len())
    }

    /// Whether a place of a file of code is in the part of it that only tests see.
    pub fn is_among_tests(&self, at: usize) -> bool {
        if self.language != "rust" {
            return false;
        }
        let mut around = self.root().descendant_for_byte_range(at, at);
        while let Some(node) = around {
            if node.kind() == "mod_item" && self.is_only_for_tests(node)
                || node.kind() == "function_item" && self.has_a_test_attribute(node)
            {
                return true;
            }
            around = node.parent();
        }
        false
    }

    /// What the file declares that a test can be about, in the order of the file.
    pub fn subjects(&self) -> Vec<Subject> {
        let mut found = self.declared();
        if self.language == "rust" {
            let only_for_tests = self.modules_of_tests();
            found.retain(|one| {
                !only_for_tests
                    .iter()
                    .any(|module| module.contains(&one.whole.start))
            });
        }
        found
    }

    fn declared(&self) -> Vec<Subject> {
        let mut found = Vec::new();
        each_node(self.root(), |node| {
            if let Some(subject) = self.subject_declared_by(node) {
                found.push(subject);
            }
            true
        });
        found
    }

    /// The innermost of them that a place of the file is in.
    pub fn subject_at(&self, at: usize) -> Option<Subject> {
        self.subjects()
            .into_iter()
            .filter(|subject| subject.whole.start <= at && at <= subject.whole.end)
            .min_by_key(|subject| subject.whole.len())
    }

    /// What the tests of this file stand in, or could.
    pub fn groups(&self) -> Vec<Group> {
        let mut found = Vec::new();
        each_node(self.root(), |node| {
            found.extend(self.group_declared_by(node));
            true
        });
        found
    }

    fn group_declared_by(&self, node: Node) -> Option<Group> {
        let (name, body) = match (self.language.as_str(), node.kind()) {
            ("java", "class_declaration") | ("python", "class_definition") => (
                node.child_by_field_name("name")?,
                node.child_by_field_name("body")?,
            ),
            ("rust", "mod_item") if self.is_only_for_tests(node) => (
                node.child_by_field_name("name")?,
                node.child_by_field_name("body")?,
            ),
            (language, "call_expression") if is_a_script(language) => {
                let (Called::Group, title) = self.called_with_a_title(node)? else {
                    return None;
                };
                let body = named_children_of(node.child_by_field_name("arguments")?)
                    .into_iter()
                    .find(|argument| is_a_function_of_a_script(*argument))
                    .and_then(|function| function.child_by_field_name("body"))
                    .filter(|body| body.kind() == "statement_block")?;
                (title, body)
            }
            _ => return None,
        };
        let last = named_children_of(body).into_iter().last();
        Some(Group {
            name: self.title(name).to_string(),
            whole: node.byte_range(),
            ends_at: last.map_or(body.start_byte() + 1, |last| last.end_byte()),
            indentation: last.map(|last| self.indentation_at(last.start_byte())),
            outer_indentation: self.indentation_at(node.start_byte()),
            extends: node
                .child_by_field_name("superclasses")
                .or_else(|| node.child_by_field_name("superclass"))
                .map(|above| self.text_of(above).to_string()),
        })
    }

    fn indentation_at(&self, at: usize) -> String {
        let line = self
            .text
            .get(..at)
            .and_then(|before| before.rfind('\n'))
            .map_or(0, |end| end + 1);
        self.text
            .get(line..)
            .unwrap_or_default()
            .chars()
            .take_while(|letter| matches!(letter, ' ' | '\t'))
            .collect()
    }

    /// The names a test uses, with those that the functions beside it use which it calls.
    pub fn names_used_through_helpers(&self, test: &Test) -> HashSet<&str> {
        let mut used = self.names_in(test.whole.clone());
        let tests: HashSet<usize> = self.tests().iter().map(|one| one.at.start).collect();
        let helpers: Vec<Subject> = self
            .declared()
            .into_iter()
            .filter(|one| {
                !one.is_a_type && !tests.contains(&one.at.start) && used.contains(one.name.as_str())
            })
            .collect();
        for helper in helpers {
            used.extend(self.names_in(helper.whole));
        }
        used
    }

    /// Every name that is written in a part of the file.
    pub fn names_in(&self, range: Range<usize>) -> HashSet<&str> {
        let mut names = HashSet::new();
        each_node(self.root(), |node| {
            let is_apart = node.end_byte() <= range.start || range.end <= node.start_byte();
            if !is_apart && node.child_count() == 0 && node.kind().ends_with("identifier") {
                names.insert(self.text_of(node));
            }
            !is_apart
        });
        names
    }

    fn modules_of_tests(&self) -> Vec<Range<usize>> {
        let mut walking = self.root().walk();
        self.root()
            .named_children(&mut walking)
            .filter(|child| child.kind() == "mod_item" && self.is_only_for_tests(*child))
            .map(|child| child.byte_range())
            .collect()
    }

    /// The module of a Rust file that holds its tests, with or without a body here.
    pub fn module_of_tests(&self) -> Option<Node<'_>> {
        let mut walking = self.root().walk();
        self.root()
            .named_children(&mut walking)
            .filter(|child| child.kind() == "mod_item" && self.is_only_for_tests(*child))
            .last()
    }

    fn is_only_for_tests(&self, node: Node) -> bool {
        self.attributes_of(node).iter().any(|attribute| {
            let written: String = attribute.split_whitespace().collect();
            written == "cfg(test)" || written.starts_with("cfg(all(test")
        })
    }

    /// What stands in the attributes above an item of Rust, without the `#[` and the `]`.
    fn attributes_of(&self, node: Node) -> Vec<&str> {
        let mut found = Vec::new();
        let mut above = node.prev_named_sibling();
        while let Some(one) = above {
            match one.kind() {
                "attribute_item" => {
                    let written = self.text_of(one);
                    let written = written.strip_prefix("#[").unwrap_or(written);
                    found.push(written.strip_suffix(']').unwrap_or(written));
                }
                "line_comment" | "block_comment" => {}
                _ => break,
            }
            above = one.prev_named_sibling();
        }
        found
    }

    fn has_a_test_attribute(&self, node: Node) -> bool {
        self.attributes_of(node).iter().any(|attribute| {
            let path = attribute.split(['(', '=', ' ']).next().unwrap_or_default();
            matches!(
                path.rsplit("::").next().unwrap_or_default().trim(),
                "test" | "rstest" | "test_case" | "bench" | "quickcheck"
            )
        })
    }

    /// The name of the test that a node is, and all that belongs to it.
    fn test_declared_by<'a>(&'a self, node: Node<'a>) -> Option<(Node<'a>, Range<usize>)> {
        let name = match self.language.as_str() {
            "go" => {
                let starts: &[&str] = match node.kind() {
                    "function_declaration" => &["Test", "Benchmark", "Example", "Fuzz"],
                    "method_declaration" => &["Test"],
                    _ => return None,
                };
                let name = node.child_by_field_name("name")?;
                let written = self.text_of(name);
                let is_a_test = starts.iter().any(|start| {
                    written
                        .strip_prefix(start)
                        .is_some_and(|rest| !rest.starts_with(char::is_lowercase))
                });
                (is_a_test && written != "TestMain").then_some(name)?
            }
            "rust" => (node.kind() == "function_item" && self.has_a_test_attribute(node))
                .then(|| node.child_by_field_name("name"))??,
            "python" if node.kind() == "function_definition" => {
                let name = node.child_by_field_name("name")?;
                let is_a_test = self.text_of(name).starts_with("test")
                    && !ancestors_of(node).any(|one| one.kind() == "function_definition");
                is_a_test.then_some(name)?
            }
            "python" => return None,
            "java" => (node.kind() == "method_declaration" && self.is_a_java_test(node))
                .then(|| node.child_by_field_name("name"))??,
            "c" | "cpp" => return self.test_of_c(node),
            _ => match self.called_with_a_title(node)? {
                (Called::Test, title) => title,
                (Called::Group, _) => return None,
            },
        };
        Some((name, self.starts_above(node)..node.end_byte()))
    }

    fn is_a_java_test(&self, method: Node) -> bool {
        let mut walking = method.walk();
        let is_annotated = method
            .children(&mut walking)
            .filter(|child| child.kind() == "modifiers")
            .any(|modifiers| {
                let mut walking = modifiers.walk();
                modifiers
                    .named_children(&mut walking)
                    .filter_map(|one| one.child_by_field_name("name"))
                    .any(|name| {
                        matches!(
                            self.text_of(name).rsplit('.').next().unwrap_or_default(),
                            "Test"
                                | "ParameterizedTest"
                                | "RepeatedTest"
                                | "TestFactory"
                                | "TestTemplate"
                                | "Theory"
                        )
                    })
            });
        is_annotated
            || method
                .child_by_field_name("name")
                .is_some_and(|name| self.text_of(name).starts_with("test"))
                && ancestors_of(method)
                    .find(|one| one.kind() == "class_declaration")
                    .and_then(|class| class.child_by_field_name("superclass"))
                    .is_some_and(|above| self.text_of(above).trim_end().ends_with("TestCase"))
    }

    fn test_of_c<'a>(&'a self, node: Node<'a>) -> Option<(Node<'a>, Range<usize>)> {
        match node.kind() {
            "function_definition" => {
                let declarator = node.child_by_field_name("declarator")?;
                let name = match declarator.kind() {
                    // `START_TEST(puts_it) { … } END_TEST`
                    "parenthesized_declarator" => {
                        let macro_name = node.child_by_field_name("type")?;
                        (self.text_of(macro_name) == "START_TEST")
                            .then(|| named_children_of(declarator).into_iter().next())??
                    }
                    "function_declarator" => {
                        let called = declarator.child_by_field_name("declarator")?;
                        let parameters =
                            named_children_of(declarator.child_by_field_name("parameters")?);
                        match self.text_of(called) {
                            "TEST" | "TEST_F" | "TEST_P" | "TYPED_TEST" | "TYPED_TEST_P" => {
                                *parameters.get(1)?
                            }
                            "BOOST_AUTO_TEST_CASE" | "BOOST_FIXTURE_TEST_CASE" => {
                                *parameters.first()?
                            }
                            written => {
                                let words = words_of(written);
                                let is_a_test = self.language == "c"
                                    && [words.first(), words.last()]
                                        .into_iter()
                                        .flatten()
                                        .any(says_test);
                                is_a_test.then_some(called)?
                            }
                        }
                    }
                    _ => return None,
                };
                Some((name, self.starts_above(node)..node.end_byte()))
            }
            // `TEST_CASE("puts it") { … }` is a call with a block behind it.
            "expression_statement" => {
                let call = named_children_of(node)
                    .into_iter()
                    .find(|child| child.kind() == "call_expression")?;
                let called = call.child_by_field_name("function")?;
                let arguments = named_children_of(call.child_by_field_name("arguments")?);
                let title = match self.text_of(called) {
                    "TEST_CASE" | "SCENARIO" => *arguments.first()?,
                    "TEST_CASE_METHOD" | "TEST_CASE_FIXTURE" => *arguments.get(1)?,
                    _ => return None,
                };
                let body = node
                    .next_named_sibling()
                    .filter(|next| next.kind() == "compound_statement")?;
                Some((title, self.starts_above(node)..body.end_byte()))
            }
            _ => None,
        }
    }

    /// What `it("puts a shelf", () => …)` and `describe("Till", () => …)` have in common.
    fn called_with_a_title<'a>(&'a self, node: Node<'a>) -> Option<(Called, Node<'a>)> {
        if node.kind() != "call_expression" {
            return None;
        }
        let mut is_a_group = false;
        let mut function = node.child_by_field_name("function")?;
        let head = loop {
            function = match function.kind() {
                "identifier" => break self.text_of(function),
                "member_expression" => {
                    let property = function.child_by_field_name("property")?;
                    is_a_group |= self.text_of(property) == "describe";
                    function.child_by_field_name("object")?
                }
                "call_expression" => function.child_by_field_name("function")?,
                _ => return None,
            };
        };
        let called = match head {
            "describe" | "suite" | "context" | "fdescribe" | "xdescribe" => Called::Group,
            "it" | "test" | "specify" | "fit" | "xit" if is_a_group => Called::Group,
            "it" | "test" | "specify" | "fit" | "xit" => Called::Test,
            _ => return None,
        };
        let title = named_children_of(node.child_by_field_name("arguments")?)
            .into_iter()
            .find(|child| child.kind() != "comment")?;
        let is_a_title = match title.kind() {
            "string" | "template_string" => true,
            "identifier" | "member_expression" => called == Called::Group,
            _ => false,
        };
        is_a_title.then_some((called, title))
    }

    /// The words of a title, without the quotes.
    fn title(&self, name: Node) -> &str {
        self.text
            .get(self.range_of_the_title(name))
            .unwrap_or_default()
    }

    fn range_of_the_title(&self, name: Node) -> Range<usize> {
        let range = name.byte_range();
        let written = self.text_of(name);
        let is_quoted = written.len() > 1
            && written.starts_with(['"', '\'', '`'])
            && written.ends_with(['"', '\'', '`']);
        match is_quoted {
            true => range.start + 1..range.end - 1,
            false => range,
        }
    }

    fn what_is_around(&self, test: Node) -> Vec<String> {
        let mut around = Vec::new();
        match self.language.as_str() {
            "go" => around.extend(self.receiver_of(test).map(str::to_string)),
            "c" | "cpp" => {
                let of_a_suite = test
                    .child_by_field_name("declarator")
                    .filter(|declarator| {
                        declarator
                            .child_by_field_name("declarator")
                            .is_some_and(|called| {
                                matches!(
                                    self.text_of(called),
                                    "TEST" | "TEST_F" | "TEST_P" | "TYPED_TEST" | "TYPED_TEST_P"
                                )
                            })
                    })
                    .and_then(|declarator| declarator.child_by_field_name("parameters"))
                    .and_then(|parameters| named_children_of(parameters).into_iter().next());
                around.extend(of_a_suite.map(|suite| self.text_of(suite).to_string()));
            }
            _ => {
                for one in ancestors_of(test) {
                    let name = match one.kind() {
                        "class_declaration" | "class_definition" | "mod_item" => {
                            one.child_by_field_name("name")
                        }
                        "call_expression" => match self.called_with_a_title(one) {
                            Some((Called::Group, title)) => Some(title),
                            _ => None,
                        },
                        _ => None,
                    };
                    around.extend(name.map(|name| self.title(name).to_string()));
                }
                around.reverse();
            }
        }
        around
    }

    /// The type a method of Go belongs to.
    fn receiver_of(&self, method: Node) -> Option<&str> {
        let receiver = method.child_by_field_name("receiver")?;
        let mut found = None;
        each_node(receiver, |node| {
            if found.is_none() && node.kind() == "type_identifier" {
                found = Some(self.text_of(node));
            }
            found.is_none()
        });
        found
    }

    fn subject_declared_by(&self, node: Node) -> Option<Subject> {
        let (name, owner, is_a_type) = match self.language.as_str() {
            "go" => match node.kind() {
                "function_declaration" => (node.child_by_field_name("name")?, None, false),
                "method_declaration" => (
                    node.child_by_field_name("name")?,
                    self.receiver_of(node),
                    false,
                ),
                "type_spec" => (node.child_by_field_name("name")?, None, true),
                _ => return None,
            },
            "rust" => match node.kind() {
                "function_item" => {
                    let is_inside_a_function =
                        ancestors_of(node).any(|one| one.kind() == "function_item");
                    if is_inside_a_function || self.has_a_test_attribute(node) {
                        return None;
                    }
                    let owner = ancestors_of(node).find_map(|one| match one.kind() {
                        "impl_item" => self.name_of_a_type(one.child_by_field_name("type")?),
                        "trait_item" => Some(self.text_of(one.child_by_field_name("name")?)),
                        _ => None,
                    });
                    (node.child_by_field_name("name")?, owner, false)
                }
                "struct_item" | "enum_item" | "union_item" | "trait_item" => {
                    (node.child_by_field_name("name")?, None, true)
                }
                "impl_item" => (
                    self.node_of_a_type(node.child_by_field_name("type")?)?,
                    None,
                    true,
                ),
                _ => return None,
            },
            "python" => match node.kind() {
                "function_definition" | "class_definition" => {
                    let around = ancestors_of(node).find(|one| {
                        matches!(one.kind(), "function_definition" | "class_definition")
                    });
                    if around.is_some_and(|one| one.kind() == "function_definition") {
                        return None;
                    }
                    let owner = around
                        .and_then(|class| class.child_by_field_name("name"))
                        .map(|name| self.text_of(name));
                    let is_a_type = node.kind() == "class_definition";
                    (
                        node.child_by_field_name("name")?,
                        owner.filter(|_| !is_a_type),
                        is_a_type,
                    )
                }
                _ => return None,
            },
            "java" => match node.kind() {
                "method_declaration" => {
                    let owner = ancestors_of(node)
                        .find(|one| is_a_java_type(*one))
                        .and_then(|one| one.child_by_field_name("name"))
                        .map(|name| self.text_of(name));
                    (node.child_by_field_name("name")?, owner, false)
                }
                _ if is_a_java_type(node) => (node.child_by_field_name("name")?, None, true),
                _ => return None,
            },
            "c" | "cpp" => return self.subject_of_c(node),
            _ => return self.subject_of_a_script(node),
        };
        Some(self.subject(name, owner, is_a_type, node))
    }

    fn subject(&self, name: Node, owner: Option<&str>, is_a_type: bool, whole: Node) -> Subject {
        Subject {
            name: self.title(name).to_string(),
            owner: owner.map(str::to_string),
            is_a_type,
            at: name.byte_range(),
            whole: self.starts_above(whole)..whole.end_byte(),
        }
    }

    fn name_of_a_type(&self, written: Node) -> Option<&str> {
        self.node_of_a_type(written).map(|name| self.text_of(name))
    }

    /// `Till` of `&'a mut shop::Till<T>`.
    fn node_of_a_type<'a>(&self, written: Node<'a>) -> Option<Node<'a>> {
        match written.kind() {
            "type_identifier" | "primitive_type" => Some(written),
            "generic_type" | "reference_type" | "pointer_type" => {
                self.node_of_a_type(written.child_by_field_name("type")?)
            }
            "scoped_type_identifier" => written.child_by_field_name("name"),
            _ => None,
        }
    }

    fn subject_of_c(&self, node: Node) -> Option<Subject> {
        if matches!(node.kind(), "class_specifier" | "struct_specifier") {
            node.child_by_field_name("body")?;
            let name = node.child_by_field_name("name")?;
            return Some(self.subject(name, None, true, node));
        }
        if node.kind() != "function_definition" || self.test_of_c(node).is_some() {
            return None;
        }
        let mut declarator = node.child_by_field_name("declarator")?;
        while declarator.kind() != "function_declarator" {
            declarator = declarator
                .child_by_field_name("declarator")
                .or_else(|| named_children_of(declarator).into_iter().next())?;
        }
        let mut name = declarator.child_by_field_name("declarator")?;
        let mut owner = None;
        while name.kind() == "qualified_identifier" {
            owner = name
                .child_by_field_name("scope")
                .map(|scope| self.text_of(scope));
            name = name.child_by_field_name("name")?;
        }
        let owner = owner.or_else(|| {
            ancestors_of(node)
                .find(|one| matches!(one.kind(), "class_specifier" | "struct_specifier"))
                .and_then(|one| one.child_by_field_name("name"))
                .map(|name| self.text_of(name))
        });
        matches!(name.kind(), "identifier" | "field_identifier")
            .then(|| self.subject(name, owner, false, node))
    }

    fn subject_of_a_script(&self, node: Node) -> Option<Subject> {
        match node.kind() {
            "function_declaration" | "generator_function_declaration" => {
                let is_inside_a_function = ancestors_of(node).any(is_a_function_of_a_script);
                let name = node.child_by_field_name("name")?;
                (!is_inside_a_function).then(|| self.subject(name, None, false, node))
            }
            "class_declaration" | "abstract_class_declaration" => {
                Some(self.subject(node.child_by_field_name("name")?, None, true, node))
            }
            "method_definition" => {
                let name = node.child_by_field_name("name")?;
                let class = ancestors_of(node).find(|one| {
                    matches!(
                        one.kind(),
                        "class_declaration" | "abstract_class_declaration" | "class"
                    )
                })?;
                if self.text_of(name) == "constructor" {
                    return None;
                }
                let owner = class
                    .child_by_field_name("name")
                    .map(|name| self.text_of(name));
                Some(self.subject(name, owner, false, node))
            }
            // `export const total = (prices) => …`
            "variable_declarator" => {
                let value = node.child_by_field_name("value")?;
                let declaration = node.parent()?;
                let is_of_the_file = declaration
                    .parent()
                    .is_some_and(|one| matches!(one.kind(), "program" | "export_statement"));
                (is_a_function_of_a_script(value) && is_of_the_file).then_some(())?;
                Some(self.subject(node.child_by_field_name("name")?, None, false, declaration))
            }
            _ => None,
        }
    }

    /// Where the comments, the attributes and the decorators right above a declaration
    /// begin.
    fn starts_above(&self, node: Node) -> usize {
        let mut starts_at = node;
        if let Some(around) = node.parent().filter(|around| {
            matches!(
                around.kind(),
                "decorated_definition" | "export_statement" | "type_declaration"
            )
        }) {
            starts_at = around;
        }
        while let Some(above) = starts_at.prev_named_sibling() {
            let is_part_of_it = matches!(
                above.kind(),
                "attribute_item" | "comment" | "line_comment" | "block_comment" | "decorator"
            );
            let between = self.text.get(above.end_byte()..starts_at.start_byte());
            let is_next_to_it = between.is_some_and(|between| between.matches('\n').count() <= 1);
            if !is_part_of_it || !is_next_to_it {
                break;
            }
            starts_at = above;
        }
        starts_at.start_byte()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Called {
    Test,
    Group,
}

fn is_a_java_type(node: Node) -> bool {
    matches!(
        node.kind(),
        "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration"
    )
}

fn is_a_function_of_a_script(node: Node) -> bool {
    matches!(
        node.kind(),
        "arrow_function"
            | "function_expression"
            | "generator_function"
            | "function_declaration"
            | "generator_function_declaration"
            | "method_definition"
    )
}

pub fn named_children_of(node: Node<'_>) -> Vec<Node<'_>> {
    let mut walking = node.walk();
    node.named_children(&mut walking).collect()
}

fn ancestors_of<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    std::iter::successors(node.parent(), Node::parent)
}

/// Goes through the nodes from the first to the last, and into those that `visit` says so
/// of.
fn each_node<'a>(root: Node<'a>, mut visit: impl FnMut(Node<'a>) -> bool) {
    let mut cursor = root.walk();
    loop {
        if visit(cursor.node()) && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(language: &str, text: &str) -> ReadFile {
        ReadFile::of(language, text.to_string()).expect("a text that is read")
    }

    #[test]
    fn a_name_comes_apart_into_words() {
        for (name, words) in [
            ("Put", vec!["put"]),
            ("TestTill_Put", vec!["test", "till", "put"]),
            ("HTTPServer", vec!["http", "server"]),
            ("test_put2", vec!["test", "put", "2"]),
            ("puts a shelf, twice", vec!["puts", "a", "shelf", "twice"]),
            ("till.spec", vec!["till", "spec"]),
            ("открытьКассу", vec!["открыть", "кассу"]),
            ("_", vec![]),
        ] {
            assert_eq!(words_of(name), words, "{name}");
        }
    }

    #[test]
    fn a_file_of_tests_is_told_by_its_name_and_its_place() {
        for (language, path, is_one) in [
            ("go", "till/till_test.go", true),
            ("go", "test/till.go", false),
            ("java", "src/test/java/shop/TillTest.java", true),
            ("java", "src/test/java/shop/Prices.java", true),
            ("java", "src/main/java/shop/TestRunner.java", false),
            ("java", "src/shop/TillIT.java", true),
            ("python", "tests/test_till.py", true),
            ("python", "tests/conftest.py", false),
            ("python", "shop/till_test.py", true),
            ("typescript", "src/till.spec.ts", true),
            ("typescript", "src/__tests__/till.ts", true),
            ("typescript", "src/latest.ts", false),
            ("rust", "tests/till.rs", true),
            ("rust", "src/till/tests.rs", true),
            ("rust", "src/till.rs", false),
            ("cpp", "src/till_unittest.cc", true),
            ("cpp", "tests/till.cpp", true),
            ("cpp", "src/TillTests.cpp", true),
            ("cpp", "README.md", false),
        ] {
            assert_eq!(is_a_test_file(language, path), is_one, "{path}");
        }
    }

    #[test]
    fn the_files_that_belong_together_are_found_both_ways() {
        for (language, code, tests, others) in [
            (
                "go",
                "till/till.go",
                "till/till_test.go",
                &["other/till_test.go", "till/shelf_test.go"][..],
            ),
            (
                "java",
                "src/main/java/shop/till/Till.java",
                "src/test/java/shop/till/TillTest.java",
                &["src/test/java/shop/other/TillTest.java"],
            ),
            (
                "python",
                "shop/till.py",
                "tests/shop/test_till.py",
                &["tests/other/test_till.py", "tests/test_shelf.py"],
            ),
            (
                "python",
                "one/till.py",
                "one/tests/test_till.py",
                &["two/tests/test_till.py"],
            ),
            (
                "typescript",
                "src/till/index.ts",
                "src/till/till.test.ts",
                &["src/shelf/shelf.test.ts"],
            ),
            (
                "tsx",
                "src/Till.tsx",
                "src/__tests__/Till.test.jsx",
                &["src/__tests__/Shelf.test.tsx"],
            ),
            (
                "rust",
                "src/till.rs",
                "src/till/tests.rs",
                &["src/shelf/tests.rs"],
            ),
            ("rust", "src/lib.rs", "src/tests.rs", &["tests/till.rs"]),
            (
                "cpp",
                "src/till.cc",
                "tests/till_unittest.cc",
                &["tests/shelf_unittest.cc"],
            ),
        ] {
            let files = || [&[code, tests], others].concat();
            assert_eq!(counterparts(language, code, files()), [tests], "{code}");
            assert_eq!(counterparts(language, tests, files()), [code], "{tests}");
        }
        assert_eq!(
            counterparts(
                "cpp",
                "tests/till_test.cc",
                ["src/till.h", "src/till.cc", "src/till.md"]
            ),
            ["src/till.cc", "src/till.h"]
        );
    }

    /// What is around each test and what it is called, then the whole of the first one.
    fn told(language: &str, text: &str) -> (Vec<String>, String) {
        let file = read(language, text);
        let tests = file.tests();
        let whole = tests
            .first()
            .and_then(|test| text.get(test.whole.clone()))
            .unwrap_or_default();
        let names = tests
            .iter()
            .map(|test| {
                assert_eq!(text.get(test.at.clone()), Some(test.name.as_str()));
                [test.within.clone(), vec![test.name.clone()]]
                    .concat()
                    .join(" > ")
            })
            .collect();
        (names, whole.to_string())
    }

    #[test]
    fn the_tests_of_a_file_are_read() {
        for (language, text, names, whole) in [
            (
                "go",
                "package a\n\n// Of the till.\nfunc TestTill_Put(t *testing.T) {}\n\n\
                 func TestMain(m *testing.M) {}\nfunc Testing() {}\n\
                 func (s *TillSuite) TestLen() {}\nfunc BenchmarkPut(b *testing.B) {}\n",
                &["TestTill_Put", "TillSuite > TestLen", "BenchmarkPut"][..],
                "// Of the till.\nfunc TestTill_Put(t *testing.T) {}",
            ),
            (
                "rust",
                "fn put() {}\n\n#[cfg(test)]\nmod tests {\n    /// Twice.\n    \
                 #[tokio::test(flavor = \"x\")]\n    async fn puts() {}\n    fn helper() {}\n    \
                 #[gpui::test]\n    fn opens() {}\n}\n",
                &["tests > puts", "tests > opens"],
                "/// Twice.\n    #[tokio::test(flavor = \"x\")]\n    async fn puts() {}",
            ),
            (
                "python",
                "def test_put():\n    def test_inner(): pass\n\n\
                 class TestTill:\n    @mark\n    def test_len(self): pass\n    def other(self): pass\n",
                &["test_put", "TestTill > test_len"],
                "def test_put():\n    def test_inner(): pass",
            ),
            (
                "java",
                "class TillTest {\n  @Test\n  void put() {}\n  void helper() {}\n  \
                 @Nested class Empty { @ParameterizedTest @ValueSource(ints = 1) void len(int a) {} }\n}\n",
                &["TillTest > put", "TillTest > Empty > len"],
                "@Test\n  void put() {}",
            ),
            (
                "java",
                "public class TillTest extends TestCase { public void testPut() {} }",
                &["TillTest > testPut"],
                "public void testPut() {}",
            ),
            (
                "typescript",
                "describe(\"Till\", () => {\n  it.only('puts it', async () => {});\n  \
                 test.each([1])(`n %d`, (n) => {});\n  it(name, () => {});\n});\n\
                 test.describe(\"page\", () => { test(\"opens\", () => {}); });\n",
                &["Till > puts it", "Till > n %d", "page > opens"],
                "it.only('puts it', async () => {})",
            ),
            (
                "cpp",
                "TEST(Till, Put) { put(); }\nTEST_F(TillTest, Len) {}\n\
                 TEST_CASE(\"puts it\", \"[till]\") {\n  put();\n}\nvoid test_helper() {}\n",
                &["Till > Put", "TillTest > Len", "puts it"],
                "TEST(Till, Put) { put(); }",
            ),
            (
                "c",
                "static void test_put(void **state) { put(1); }\nSTART_TEST(len_is_one) { len(); }\nEND_TEST\n",
                &["test_put", "len_is_one"],
                "static void test_put(void **state) { put(1); }",
            ),
        ] {
            let (found, first) = told(language, text);
            assert_eq!(found, names, "{language}");
            assert_eq!(first, whole, "{language}");
        }
    }

    #[test]
    fn a_group_says_where_one_more_test_goes() {
        for (language, text, groups) in [
            (
                "java",
                "class TillTest extends Base {\n  @Test\n  void put() {}|\n}\nclass Other {|}\n",
                &[("TillTest", Some("  ")), ("Other", None)][..],
            ),
            (
                "python",
                "class TestTill(TestCase):\n    def test_put(self):\n        pass|\n\nx = 1\n",
                &[("TestTill", Some("    "))],
            ),
            (
                "rust",
                "#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn a() {}|\n}\n",
                &[("tests", Some("    "))],
            ),
            (
                "typescript",
                "describe(\"Till\", () => {\n  it(\"puts\", () => {});|\n});\n",
                &[("Till", Some("  "))],
            ),
        ] {
            let file = read(language, &text.replace('|', ""));
            let places: Vec<usize> = text
                .match_indices('|')
                .enumerate()
                .map(|(marks_before, (at, _))| at - marks_before)
                .collect();
            let found = file.groups();
            let told: Vec<_> = found
                .iter()
                .map(|one| (one.name.as_str(), one.indentation.as_deref()))
                .collect();
            assert_eq!(told, groups, "{language}");
            let ends: Vec<_> = found.iter().map(|one| one.ends_at).collect();
            assert_eq!(ends, places, "{language}");
        }
    }

    #[test]
    fn what_a_place_of_the_code_is_about_is_told() {
        for (language, text, written) in [
            (
                "go",
                "package a\nfunc (t *Till[T]) Put() { a|b() }\n",
                Some("Till.Put"),
            ),
            (
                "go",
                "package a\n// Op|ens.\nfunc open() {}\n",
                Some("open"),
            ),
            ("go", "package a\ntype Till st|ruct{}\n", Some("Till")),
            ("go", "package a\n\n|\n\nfunc open() {}\n", None),
            (
                "rust",
                "impl<T> Shelf<T> for shop::Till<T> {\n    #[in|line]\n    fn put() {}\n}\n",
                Some("Till.put"),
            ),
            (
                "rust",
                "fn total() {\n    fn inner() { o|ne() }\n}\n",
                Some("total"),
            ),
            (
                "rust",
                "#[cfg(test)]\nmod tests { fn he|lper() {} }\n",
                None,
            ),
            (
                "python",
                "class Till:\n    @cached\n    def put(self):\n        def inner():\n            pa|ss\n",
                Some("Till.put"),
            ),
            (
                "java",
                "class Till { Till() { a|b(); } class Drawer { int le|n() { return 1; } } }",
                Some("Till"),
            ),
            (
                "typescript",
                "export const total = (prices: number[]) => pri|ces.length;\n",
                Some("total"),
            ),
            (
                "typescript",
                "class Till { constructor() { th|is; } put() {} }",
                Some("Till"),
            ),
            (
                "tsx",
                "export default class Till { put = 1; get len() { return 1|; } }",
                Some("Till.len"),
            ),
            (
                "cpp",
                "int shop::Till::put(int a) { return a|; }\n",
                Some("Till.put"),
            ),
            (
                "cpp",
                "namespace shop { class Till { int *len() { return 0|; } }; }\n",
                Some("Till.len"),
            ),
            ("c", "static int put(int a) { return a|; }\n", Some("put")),
        ] {
            let at = text.find('|').expect("the cursor");
            let file = read(language, &text.replace('|', ""));
            let found = file.subject_at(at).map(|subject| subject.written());
            assert_eq!(found.as_deref(), written, "{text}");
        }
    }

    #[test]
    fn a_test_tells_what_it_is_about() {
        let subject = |written: &str| {
            let (owner, name) = match written.split_once('.') {
                Some((owner, name)) => (Some(owner.to_string()), name),
                None => (None, written),
            };
            Subject {
                name: name.to_string(),
                owner,
                is_a_type: false,
                at: 0..0,
                whole: 0..0,
            }
        };
        for (within, name, used, about, tells) in [
            (
                "",
                "TestTill_Put",
                "",
                "Till.Put",
                Some(Tells::IsNamedAfterIt(2)),
            ),
            ("", "TestTillPutsNothing", "", "Till.Put", None),
            (
                "",
                "TestPut_Full",
                "",
                "Till.Put",
                Some(Tells::IsNamedAfterIt(1)),
            ),
            (
                "TillTest",
                "put",
                "",
                "Till.put",
                Some(Tells::IsNamedAfterIt(2)),
            ),
            (
                "TillSuite",
                "TestPut",
                "",
                "Till.Put",
                Some(Tells::IsNamedAfterIt(2)),
            ),
            (
                "ShelfTest",
                "put",
                "put",
                "Till.put",
                Some(Tells::HasItInItsName),
            ),
            (
                "PutTests",
                "test_when_full",
                "",
                "Till.put",
                Some(Tells::IsNamedAfterIt(1)),
            ),
            (
                "tests",
                "opens_and_puts",
                "put",
                "Till.put",
                Some(Tells::UsesIt),
            ),
            (
                "tests",
                "test_total_of_nothing",
                "",
                "total",
                Some(Tells::IsNamedAfterIt(1)),
            ),
            (
                "tests",
                "the_total_is_right",
                "",
                "total",
                Some(Tells::HasItInItsName),
            ),
            ("", "test_is_it", "", "it", None),
            (
                "Till",
                "puts a shelf",
                "put",
                "Till.put",
                Some(Tells::UsesIt),
            ),
            ("Till", "puts a shelf", "", "Till.len", None),
            (
                "",
                "ExampleTill_Put",
                "",
                "Till.Put",
                Some(Tells::IsNamedAfterIt(2)),
            ),
        ] {
            let test = Test {
                name: name.to_string(),
                within: [within]
                    .iter()
                    .filter(|one| !one.is_empty())
                    .map(|one| one.to_string())
                    .collect(),
                at: 0..0,
                whole: 0..0,
            };
            let used = used.split(' ').collect();
            assert_eq!(
                test.tells(&used, &subject(about)),
                tells,
                "{within} {name} of {about}"
            );
        }
    }

    #[test]
    fn the_names_of_one_test_are_not_those_of_its_neighbour() {
        let text = "package a\nfunc TestOne(t *T) { put(shelf) }\nfunc TestTwo(t *T) { take() }\n";
        let file = read("go", text);
        let used: Vec<_> = file
            .tests()
            .iter()
            .map(|test| {
                let mut used: Vec<_> = file.names_in(test.whole.clone()).into_iter().collect();
                used.sort_unstable();
                used
            })
            .collect();
        assert_eq!(
            used,
            [
                vec!["T", "TestOne", "put", "shelf", "t"],
                vec!["T", "TestTwo", "t", "take"]
            ]
        );
    }

    #[test]
    fn the_part_of_a_rust_file_with_tests_is_known() {
        let text = "fn put() {}\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n";
        let file = read("rust", text);
        let place_of = |what: &str| text.find(what).expect("it is written");
        assert!(file.is_among_tests(place_of("helper")));
        assert!(!file.is_among_tests(place_of("put")));
        assert!(file.module_of_tests().is_some());
        let other = read(
            "rust",
            "#[cfg(any(test, feature = \"x\"))]\nmod support {}\n",
        );
        assert!(other.module_of_tests().is_none());
    }
}
