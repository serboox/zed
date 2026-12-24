use std::cmp::Reverse;
use std::ops::Range;
use std::path::Path;

use semantic_index::definitions::{Definition, Signature, Standing};
use semantic_index::go_packages;
use semantic_index::implementing::Change;
use semantic_index::tests_of::{
    Group, ReadFile, Subject, counterparts, is_a_test_file, named_children_of, nearness, words_of,
};
use semantic_index::unknown_names::{Imported, imports_written_in, is_a_script};

use crate::implement_interface::Growing;
use crate::the_import_line::{
    ENDINGS_OF_SCRIPTS, Import, Insertion, directory_of, java_package_said_in, needed_for,
    script_module_of, script_offers,
};

const BODY_STARTS: char = '\u{e000}';
const BODY_ENDS: char = '\u{e001}';

/// How many files of tests are looked at for the way this project writes them.
const MOST_EXAMPLES: usize = 8;

const JUNIT: &str = "org.junit.jupiter.api.Test";
const PACKAGES_WITH_TEST: &[&str] = &[
    "org.junit",
    "org.junit.jupiter.api",
    "org.testng.annotations",
];

/// The project that a test is written in.
pub(crate) struct Among<'a> {
    pub(crate) root: &'a Path,
    pub(crate) files: &'a [String],
    /// The text of a file, as the editor has it.
    pub(crate) read: &'a dyn Fn(&str) -> Option<String>,
}

/// What a test is written for.
pub(crate) struct Tested<'a> {
    pub(crate) path: &'a str,
    pub(crate) code: &'a ReadFile,
    pub(crate) subject: &'a Subject,
    pub(crate) indentation: &'a str,
}

/// A test that is not there yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewTest {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) is_a_new_file: bool,
    pub(crate) changes: Vec<Change>,
    /// Which of the changes holds the body, and where in its text that is.
    pub(crate) body: (usize, Range<usize>),
}

/// The test that can be written for something, in the file where this project would have it.
/// `None` where that is not known.
pub(crate) fn new_test(among: &Among, tested: &Tested) -> Option<NewTest> {
    let path = where_it_goes(among, tested)?;
    let there = (among.read)(&path);
    let is_a_new_file = there.is_none();
    let blank = there.as_ref().map_or(0, String::len);
    let there = match there.filter(|text| !text.trim().is_empty()) {
        Some(text) => Some(ReadFile::of(tested.code.language(), text).ok()?),
        None => None,
    };
    let writing = Writing {
        among,
        tested,
        path: &path,
    };
    let (name, changes, body) = match there {
        Some(file) => {
            let (name, at, text) = writing.added_to(&file)?;
            let mut growing = Growing {
                text: file.text().to_string(),
                put_in: Vec::new(),
            };
            while growing.put_in.len() < 4
                && let Some(import) = writing.lacking_import(&growing.text)
            {
                growing.put(import.at, &import.text);
            }
            let mut changes = growing.put_in;
            changes.retain(|change| change.range.start < at);
            let (text, body) = body_marked_in(&text)?;
            changes.push(Change {
                range: at..at,
                text,
            });
            let last = changes.len() - 1;
            (name, changes, (last, body))
        }
        None => {
            let whole = writing.whole_file()?;
            // The library of Python stands apart from what is of the project.
            let (library, mut head) = match tested.code.language() {
                "python" if !whole.head.is_empty() => (format!("{}\n", whole.head), String::new()),
                _ => (String::new(), whole.head),
            };
            for _ in 0..4 {
                let Some(import) = writing.lacking_import(&head) else {
                    break;
                };
                let line = match whole.style {
                    Some(style) => style.of(&import.text),
                    None => import.text,
                };
                head.insert_str(import.at, &line);
            }
            let head = match head.is_empty() {
                true => {
                    library.trim_end_matches('\n').to_string()
                        + if library.is_empty() { "" } else { "\n" }
                }
                false => library + &head,
            };
            let between = match (head.is_empty(), tested.code.language()) {
                (true, _) => "",
                (false, "python") => "\n\n",
                (false, _) => "\n",
            };
            let (text, body) = body_marked_in(&format!("{head}{between}{}", whole.test))?;
            let change = Change {
                range: 0..blank,
                text,
            };
            (whole.name, vec![change], (0, body))
        }
    };
    Some(NewTest {
        name,
        path,
        is_a_new_file,
        changes,
        body,
    })
}

/// A file that begins with a test: what it imports, and the test with its body marked.
struct WholeFile {
    name: String,
    head: String,
    test: String,
    style: Option<Style>,
}

/// How the lines of a script are written: with which quotes, and with what in the end.
#[derive(Clone, Copy)]
struct Style {
    quote: char,
    ends: &'static str,
}

impl Style {
    fn in_text(text: &str) -> Self {
        let ends = |with: &str| text.lines().filter(|line| line.ends_with(with)).count();
        let has_none = ends(")") + ends("\"") + ends("'") > ends(";");
        Self {
            quote: match text.matches('\'').count() > text.matches('"').count() {
                true => '\'',
                false => '"',
            },
            ends: if has_none { "" } else { ";" },
        }
    }

    fn of(&self, import: &str) -> String {
        let import = import.replace(['"', '\''], &self.quote.to_string());
        match import.strip_suffix('\n') {
            Some(line) => format!("{}{}\n", line.trim_end_matches(';'), self.ends),
            None => import,
        }
    }
}

fn body_marked_in(text: &str) -> Option<(String, Range<usize>)> {
    let starts_at = text.find(BODY_STARTS)?;
    let ends_at = text.find(BODY_ENDS)? - BODY_STARTS.len_utf8();
    Some((
        text.replace([BODY_STARTS, BODY_ENDS], ""),
        starts_at..ends_at,
    ))
}

fn joined(directory: &str, path: &str) -> String {
    match (directory.is_empty(), path.is_empty()) {
        (true, _) => path.to_string(),
        (_, true) => directory.to_string(),
        _ => format!("{directory}/{path}"),
    }
}

fn file_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `till` and `.test.ts` of `till.test.ts` apart from each other at the ending of a language.
fn stem_and_ending(path: &str) -> (&str, &str) {
    let file = file_of(path);
    let of_a_script = ENDINGS_OF_SCRIPTS
        .iter()
        .find_map(|ending| Some((file.strip_suffix(ending)?, *ending)));
    of_a_script
        .or_else(|| {
            let (stem, _) = file.rsplit_once('.')?;
            Some((stem, file.get(stem.len()..)?))
        })
        .unwrap_or((file, ""))
}

fn where_it_goes(among: &Among, tested: &Tested) -> Option<String> {
    let language = tested.code.language();
    let path = tested.path;
    let directory = directory_of(path);
    let (stem, ending) = stem_and_ending(path);
    if language == "rust" {
        let announced = tested
            .code
            .module_of_tests()
            .filter(|module| module.child_by_field_name("body").is_none());
        let Some(name) = announced.and_then(|module| module.child_by_field_name("name")) else {
            return Some(path.to_string());
        };
        let directory = match stem {
            "lib" | "main" | "mod" => directory.to_string(),
            _ => joined(directory, stem),
        };
        let file = format!("{}.rs", tested.code.text_of(name));
        return Some(joined(&directory, &file)).filter(|path| (among.read)(path).is_some());
    }

    let files = || among.files.iter().map(String::as_str);
    if let Some(there) = counterparts(language, path, files()).first() {
        return Some(there.to_string());
    }
    let mut tests: Vec<&str> = files()
        .filter(|one| is_a_test_file(language, one))
        .collect();
    tests.sort_by_key(|one| (Reverse(nearness(path, one)), *one));
    match language {
        "go" => Some(joined(directory, &format!("{stem}_test.go"))),
        "java" => {
            let is_called = |is_so: &dyn Fn(&str) -> bool| {
                tests
                    .iter()
                    .filter(|one| is_so(stem_and_ending(one).0))
                    .count()
            };
            let in_the_end = is_called(&|stem| stem.ends_with("Test"));
            let of_several = is_called(&|stem| stem.ends_with("Tests"));
            let in_front = is_called(&|stem| stem.starts_with("Test"));
            let class = match (in_the_end, of_several, in_front) {
                _ if of_several > in_the_end && of_several >= in_front => format!("{stem}Tests"),
                _ if in_front > in_the_end => format!("Test{stem}"),
                _ => format!("{stem}Test"),
            };
            let parts: Vec<&str> = directory.split('/').collect();
            let of_the_code = parts.iter().rposition(|one| *one == "main");
            let directory = match of_the_code {
                Some(at) => {
                    let mut parts = parts;
                    if let Some(part) = parts.get_mut(at) {
                        *part = "test";
                    }
                    parts.join("/")
                }
                None => {
                    directory_of_tests(directory, &tests).unwrap_or_else(|| directory.to_string())
                }
            };
            Some(joined(&directory, &format!("{class}{ending}")))
        }
        "python" => {
            let directory = directory_of_tests(directory, &tests).unwrap_or_else(|| {
                joined(root_of_a_python_project(among.root, directory), "tests")
            });
            let is_in_the_end = tests
                .first()
                .is_some_and(|nearest| stem_and_ending(nearest).0.ends_with("_test"));
            let stem = match stem {
                "__init__" => file_of(directory_of(path)),
                _ => stem,
            };
            let file = match is_in_the_end {
                true => format!("{stem}_test.py"),
                false => format!("test_{stem}.py"),
            };
            Some(joined(&directory, &file))
        }
        _ if is_a_script(language) => {
            let directory =
                directory_of_tests(directory, &tests).unwrap_or_else(|| directory.to_string());
            let nearest = tests
                .iter()
                .find(|one| directory_of(one) == directory)
                .or(tests.first());
            let mark = match nearest {
                Some(nearest) => {
                    let (nearest, _) = stem_and_ending(nearest);
                    let at = nearest.rfind(['.', '-', '_']);
                    at.and_then(|at| nearest.get(at..))
                        .filter(|mark| is_a_test_file(language, &format!("a{mark}.js")))
                        .unwrap_or_default()
                }
                None => ".test",
            };
            Some(joined(&directory, &format!("{stem}{mark}{ending}")))
        }
        // A new file of C++ has to be told to a build that is not known here.
        _ => None,
    }
}

/// The directory for the tests of the files in `directory`, going by where others are:
/// beside them, in one of its own there, or in the same place below one further up.
fn directory_of_tests(directory: &str, tests: &[&str]) -> Option<String> {
    let has_tests = |one: &str| tests.iter().any(|path| directory_of(path) == one);
    if has_tests(directory) {
        return Some(directory.to_string());
    }
    let mut above = directory;
    loop {
        for name in ["tests", "test", "__tests__"] {
            let base = joined(above, name);
            let is_there = tests.iter().any(|path| {
                path.strip_prefix(&base)
                    .is_some_and(|rest| rest.starts_with('/'))
            });
            if !is_there {
                continue;
            }
            let below = directory
                .strip_prefix(above)
                .unwrap_or(directory)
                .trim_start_matches('/');
            let mut parts: Vec<&str> = below
                .split('/')
                .enumerate()
                .filter(|(at, part)| {
                    !part.is_empty() && (*at > 0 || !matches!(*part, "src" | "lib"))
                })
                .map(|(_, part)| part)
                .collect();
            loop {
                let there = joined(&base, &parts.join("/"));
                if parts.is_empty() || has_tests(&there) {
                    return Some(there);
                }
                parts.remove(0);
            }
        }
        if above.is_empty() {
            return None;
        }
        above = directory_of(above);
    }
}

fn root_of_a_python_project<'a>(root: &Path, directory: &'a str) -> &'a str {
    let mut above = directory;
    loop {
        let is_the_root = ["pyproject.toml", "setup.py", "setup.cfg"]
            .iter()
            .any(|file| root.join(above).join(file).is_file());
        if is_the_root || above.is_empty() {
            return above;
        }
        above = directory_of(above);
    }
}

struct Writing<'a> {
    among: &'a Among<'a>,
    tested: &'a Tested<'a>,
    path: &'a str,
}

impl Writing<'_> {
    fn language(&self) -> &str {
        self.tested.code.language()
    }

    /// What is tested, or the type it is a member of: that is what an import can bring.
    fn at_the_top(&self) -> &str {
        let subject = self.tested.subject;
        subject.owner.as_deref().unwrap_or(&subject.name)
    }

    /// The files of tests that show how others are written here, the nearest first.
    fn examples(&self) -> impl Iterator<Item = ReadFile> {
        let language = self.language();
        let mut tests: Vec<&String> = self
            .among
            .files
            .iter()
            .filter(|one| is_a_test_file(language, one))
            .collect();
        tests.sort_by_key(|one| (Reverse(nearness(self.path, one)), *one));
        tests
            .into_iter()
            .take(MOST_EXAMPLES)
            .filter_map(|one| ReadFile::of(language, (self.among.read)(one)?).ok())
            .filter(|one| !one.tests().is_empty())
    }

    /// The next import the text needs for the test in it.
    fn lacking_import(&self, text: &str) -> Option<Insertion> {
        let name = self.at_the_top();
        match self.language() {
            "go" => {
                let imports = go_packages::imports_of(text, go_packages::grammar()?);
                (!imports.iter().any(|one| one.path == "testing"))
                    .then(|| {
                        Import::Go {
                            path: "testing".to_string(),
                            alias: None,
                        }
                        .insertion("go", text)
                    })
                    .flatten()
            }
            "java" => {
                let framework = self.java_framework(text);
                if !has_the_java_import(text, &framework) {
                    return Import::Java(framework).insertion("java", text);
                }
                needed_for(self.among.root, &self.declaration()?, self.path, text)
            }
            "python" => needed_for(self.among.root, &self.declaration()?, self.path, text),
            language if is_a_script(language) => {
                let is_there = imports_written_in(language, text)
                    .iter()
                    .any(|one| one.binds == name);
                if is_there {
                    return None;
                }
                let root = self.among.root;
                let what = script_offers(root, self.tested.path, name)?;
                let module = script_module_of(root, self.tested.path, self.path, text)?;
                Import::Script {
                    module,
                    what,
                    known_as: name.to_string(),
                }
                .insertion(language, text)
            }
            _ => None,
        }
    }

    /// The declaration that is to be imported, as the index would tell it.
    fn declaration(&self) -> Option<Definition> {
        let name = self.at_the_top();
        let declared = self
            .tested
            .code
            .subjects()
            .into_iter()
            .find(|one| one.name == name && one.owner.is_none())?;
        let before = self.tested.code.text().get(..declared.at.start)?;
        Some(Definition {
            path: self.tested.path.to_string(),
            name: name.to_string(),
            kind: String::new(),
            line: before.matches('\n').count() as u32 + 1,
            language: self.language().to_string(),
            standing: Standing::Defines,
            owner: None,
            signature: Signature::default(),
        })
    }

    /// The name of the test, the place it goes to in a file that is there and what is
    /// written, with the body marked.
    fn added_to(&self, file: &ReadFile) -> Option<(String, usize, String)> {
        let taken: Vec<String> = file.tests().into_iter().map(|test| test.name).collect();
        let at_the_end = file.text().trim_end().len();
        let unit = self.tested.indentation;
        match self.language() {
            "go" => {
                let name = unused(self.go_name(), &taken);
                Some((
                    name.clone(),
                    at_the_end,
                    format!("\n\n{}", go_function(&name)),
                ))
            }
            "java" => {
                let groups = file.groups();
                let class = self.group_about_it(&groups).or(groups.first())?;
                let name = unused(self.java_name(Some(file)), &taken);
                let method = java_method(&name, &self.java_framework(file.text()), unit);
                Some((
                    name,
                    class.ends_at,
                    put_into(class, file, &method, unit, "\n\n"),
                ))
            }
            "python" => {
                let groups = file.groups();
                let has_functions = file.tests().iter().any(|test| test.within.is_empty());
                let class = self
                    .group_about_it(&groups)
                    .or_else(|| groups.last().filter(|_| !has_functions));
                if let Some(class) = class {
                    let name = unused(format!("test_{}", snake(&self.tested.subject.name)), &taken);
                    let method = format!(
                        "def {name}(self):\n{unit}{}",
                        marked("raise NotImplementedError")
                    );
                    let text = put_into(class, file, &method, unit, "\n\n");
                    return Some((name, class.ends_at, text));
                }
                let name = unused(self.python_name(), &taken);
                let function = format!(
                    "def {name}():\n{unit}{}",
                    marked("raise NotImplementedError")
                );
                Some((name, at_the_end, format!("\n\n\n{function}")))
            }
            "rust" => {
                let name = unused(self.rust_name(), &taken);
                let function = rust_function(&name, unit);
                if self.path != self.tested.path {
                    return Some((name, at_the_end, format!("\n\n{function}")));
                }
                match file.groups().last() {
                    Some(module) => Some((
                        name,
                        module.ends_at,
                        put_into(module, file, &function, unit, "\n\n"),
                    )),
                    None => {
                        let function = indented(&function, unit);
                        let module = format!(
                            "\n\n#[cfg(test)]\nmod tests {{\n{unit}use super::*;\n\n{function}\n}}"
                        );
                        Some((name, at_the_end, module))
                    }
                }
            }
            "cpp" => self.added_to_a_file_of_cpp(file),
            language if is_a_script(language) => {
                let groups = file.groups();
                let word = word_for_a_test(file).unwrap_or("test");
                let style = Style::in_text(file.text());
                let group = self.group_about_it(&groups);
                let title = match group {
                    Some(_) => self.tested.subject.name.clone(),
                    None => self.tested.subject.written(),
                };
                let name = unused(title, &taken);
                let test = script_test(word, &name, unit, style);
                match group {
                    Some(group) => Some((
                        name,
                        group.ends_at,
                        put_into(group, file, &test, unit, "\n\n"),
                    )),
                    None => Some((name, at_the_end, format!("\n\n{test}"))),
                }
            }
            _ => None,
        }
    }

    /// The class or the `describe` that holds the tests of the same thing.
    fn group_about_it<'g>(&self, groups: &'g [Group]) -> Option<&'g Group> {
        let subject = self.tested.subject;
        let owner = subject.owner.as_ref().unwrap_or(&subject.name);
        let about: Vec<String> = words_of(owner);
        groups.iter().rev().find(|group| {
            let mut words = words_of(&group.name);
            words.retain(|word| !matches!(word.as_str(), "test" | "tests" | "suite" | "spec"));
            words == about
        })
    }

    fn whole_file(&self) -> Option<WholeFile> {
        let unit = self.tested.indentation;
        let style = None;
        match self.language() {
            "go" => {
                let text = self.tested.code.text();
                let package = package_of_go(self.tested.code)?;
                // A file for one system has its tests for that one as well.
                let constraint = text
                    .lines()
                    .take_while(|line| !line.starts_with("package "))
                    .find(|line| line.starts_with("//go:build "))
                    .map(|line| format!("{line}\n\n"))
                    .unwrap_or_default();
                let name = self.go_name();
                Some(WholeFile {
                    test: format!("{}\n", go_function(&name)),
                    head: format!("{constraint}package {package}\n\nimport \"testing\"\n"),
                    name,
                    style,
                })
            }
            "java" => {
                let class = stem_and_ending(self.path).0;
                let framework = self.java_framework("");
                let is_public = match is_of_older_junit(&framework) {
                    true => "public ",
                    false => "",
                };
                let package = java_package_said_in(self.tested.code.text());
                let package = match package.is_empty() {
                    true => String::new(),
                    false => format!("package {package};\n\n"),
                };
                let name = self.java_name(None);
                let method = indented(&java_method(&name, &framework, unit), unit);
                Some(WholeFile {
                    name,
                    head: format!("{package}import {framework};\n"),
                    test: format!("{is_public}class {class} {{\n{method}\n}}\n"),
                    style,
                })
            }
            "python" => {
                let of_a_class = self.examples().next().and_then(|example| {
                    let is_in_classes = example.tests().iter().all(|test| !test.within.is_empty());
                    example.groups().into_iter().find(|group| {
                        is_in_classes
                            && group
                                .extends
                                .as_ref()
                                .is_some_and(|above| above.contains("TestCase"))
                    })
                });
                let Some(example) = of_a_class else {
                    let name = self.python_name();
                    let body = marked("raise NotImplementedError");
                    return Some(WholeFile {
                        test: format!("def {name}():\n{unit}{body}\n"),
                        head: String::new(),
                        name,
                        style,
                    });
                };
                let about = pascal(self.at_the_top());
                let class = match example.name.starts_with("Test") {
                    true => format!("Test{about}"),
                    false => format!("{about}Test"),
                };
                let name = format!("test_{}", snake(&self.tested.subject.name));
                let body = marked("raise NotImplementedError");
                Some(WholeFile {
                    head: "import unittest\n".to_string(),
                    test: format!(
                        "class {class}(unittest.TestCase):\n\
                         {unit}def {name}(self):\n{unit}{unit}{body}\n"
                    ),
                    name,
                    style,
                })
            }
            language if is_a_script(language) => {
                let example = self.examples().next();
                let example = example.as_ref();
                let runner = example.and_then(import_of_a_runner);
                let word = example.and_then(word_for_a_test).unwrap_or("test");
                let like = example.map_or(self.tested.code.text(), |example| example.text());
                let style = Style::in_text(like);
                let Style { quote, ends } = style;
                let head = runner.map(|line| format!("{line}\n")).unwrap_or_default();
                let knows_groups = head.is_empty() || head.contains("describe");
                let subject = self.tested.subject;
                let test = match &subject.owner {
                    Some(owner) if knows_groups => {
                        let test = script_test(word, &subject.name, unit, style);
                        let test = indented(&test, unit);
                        format!("describe({quote}{owner}{quote}, () => {{\n{test}\n}}){ends}")
                    }
                    _ => script_test(word, &subject.written(), unit, style),
                };
                Some(WholeFile {
                    name: subject.written(),
                    head,
                    test: format!("{test}\n"),
                    style: Some(style),
                })
            }
            _ => None,
        }
    }

    fn go_name(&self) -> String {
        let subject = self.tested.subject;
        match &subject.owner {
            Some(owner) => format!("Test{}_{}", capital(owner), capital(&subject.name)),
            None => format!("Test{}", capital(&subject.name)),
        }
    }

    fn python_name(&self) -> String {
        let subject = self.tested.subject;
        match &subject.owner {
            Some(owner) => format!("test_{}_{}", snake(owner), snake(&subject.name)),
            None => format!("test_{}", snake(&subject.name)),
        }
    }

    /// Never the name of what is tested alone: `use super::*` would bring that as well.
    fn rust_name(&self) -> String {
        format!("test_{}", snake(&self.tested.subject.name))
    }

    fn java_name(&self, file: Option<&ReadFile>) -> String {
        let name = &self.tested.subject.name;
        let begin_with_test = |file: &ReadFile| {
            let tests = file.tests();
            let so = tests.iter().filter(|one| one.name.starts_with("test"));
            so.count() * 2 > tests.len()
        };
        let begins_with_test = file
            .filter(|file| !file.tests().is_empty())
            .map(begin_with_test)
            .or_else(|| self.examples().next().as_ref().map(begin_with_test))
            .unwrap_or(false);
        match begins_with_test {
            true => format!("test{}", capital(name)),
            false => small(name),
        }
    }

    /// What `@Test` is imported from here.
    fn java_framework(&self, text: &str) -> String {
        let imported_by = |text: &str| {
            text.lines()
                .filter_map(|line| line.trim().strip_prefix("import ")?.strip_suffix(';'))
                .map(str::trim)
                .find_map(|path| match path.strip_suffix(".*") {
                    Some(package) => PACKAGES_WITH_TEST
                        .contains(&package)
                        .then(|| format!("{package}.Test")),
                    None => path.ends_with(".Test").then(|| path.to_string()),
                })
        };
        imported_by(text)
            .or_else(|| {
                self.examples()
                    .find_map(|example| imported_by(example.text()))
            })
            .unwrap_or_else(|| JUNIT.to_string())
    }

    fn added_to_a_file_of_cpp(&self, file: &ReadFile) -> Option<(String, usize, String)> {
        let subject = self.tested.subject;
        let unit = self.tested.indentation;
        let last = file.tests().into_iter().last()?;
        let last = file.text().get(last.whole)?;
        let called = ["TEST_F(", "TEST(", "TEST_CASE("]
            .iter()
            .filter_map(|called| Some((last.find(called)?, called)))
            .min()
            .map(|(at, called)| (called.trim_end_matches('('), at + called.len()))?;
        let at = file.text().trim_end().len();
        let taken: Vec<String> = file.tests().into_iter().map(|test| test.name).collect();
        let (name, opening, body) = match called {
            ("TEST_CASE", _) => {
                let title = match &subject.owner {
                    Some(owner) => format!("{owner}::{}", subject.name),
                    None => subject.name.clone(),
                };
                let name = unused(title, &taken);
                let opening = format!("TEST_CASE(\"{name}\")");
                (name, opening, marked("FAIL(\"not implemented\");"))
            }
            (called, behind) => {
                let suite = last.get(behind..)?.split(',').next()?.trim();
                let name = unused(pascal(&subject.name), &taken);
                let opening = format!("{called}({suite}, {name})");
                (name, opening, marked("FAIL() << \"not implemented\";"))
            }
        };
        Some((name, at, format!("\n\n{opening} {{\n{unit}{body}\n}}")))
    }
}

fn marked(body: &str) -> String {
    format!("{BODY_STARTS}{body}{BODY_ENDS}")
}

fn go_function(name: &str) -> String {
    let body = marked("t.Fatal(\"not implemented\")");
    format!("func {name}(t *testing.T) {{\n\t{body}\n}}")
}

fn rust_function(name: &str, unit: &str) -> String {
    format!("#[test]\nfn {name}() {{\n{unit}{}\n}}", marked("todo!()"))
}

fn java_method(name: &str, framework: &str, unit: &str) -> String {
    let is_public = match is_of_older_junit(framework) {
        true => "public ",
        false => "",
    };
    let body = marked("throw new UnsupportedOperationException();");
    format!("@Test\n{is_public}void {name}() {{\n{unit}{body}\n}}")
}

fn is_of_older_junit(framework: &str) -> bool {
    !framework.contains(".jupiter.")
}

fn has_the_java_import(text: &str, path: &str) -> bool {
    let package = path.rsplit_once('.').map_or("", |(package, _)| package);
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("import ")?.strip_suffix(';'))
        .any(|one| one.trim() == path || one.trim() == format!("{package}.*"))
}

fn script_test(word: &str, title: &str, unit: &str, Style { quote, ends }: Style) -> String {
    let title = title
        .replace('\\', "\\\\")
        .replace(quote, &format!("\\{quote}"));
    let body = marked(&format!(
        "throw new Error({quote}not implemented{quote}){ends}"
    ));
    format!("{word}({quote}{title}{quote}, () => {{\n{unit}{body}\n}}){ends}")
}

/// `it` or `test`, whichever this file writes more often.
fn word_for_a_test(file: &ReadFile) -> Option<&'static str> {
    let tests = file.tests();
    let of_it = tests.iter().filter(|test| {
        file.text()
            .get(test.whole.clone())
            .is_some_and(|written| written.starts_with("it"))
    });
    let is_it = of_it.count() * 2 > tests.len();
    (!tests.is_empty()).then_some(if is_it { "it" } else { "test" })
}

/// The line that brings `test` or `it`, where the runner does not bring them by itself.
fn import_of_a_runner(file: &ReadFile) -> Option<String> {
    let runners = [
        "vitest",
        "@jest/globals",
        "node:test",
        "bun:test",
        "@playwright/test",
    ];
    imports_written_in(file.language(), file.text())
        .into_iter()
        .filter(|one| matches!(one.what, Imported::Named(_) | Imported::TheDefault))
        .find(|one| runners.contains(&one.module.as_str()))
        .and_then(|one| {
            file.text()
                .lines()
                .find(|line| line.starts_with("import ") && line.contains(&one.module))
                .map(str::to_string)
        })
}

fn package_of_go(file: &ReadFile) -> Option<&str> {
    let clause = named_children_of(file.root())
        .into_iter()
        .find(|child| child.kind() == "package_clause")?;
    let name = named_children_of(clause).into_iter().next()?;
    Some(file.text_of(name))
}

/// The lines that go behind the last thing of a group.
fn put_into(group: &Group, file: &ReadFile, lines: &str, unit: &str, between: &str) -> String {
    match &group.indentation {
        Some(indentation) => format!("{between}{}", indented(lines, indentation)),
        None => {
            let outer = &group.outer_indentation;
            let lines = indented(lines, &format!("{outer}{unit}"));
            let is_on_one_line = file
                .text()
                .get(group.ends_at..)
                .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with('}'));
            match is_on_one_line {
                true => format!("\n{lines}\n{outer}"),
                false => format!("\n{lines}"),
            }
        }
    }
}

fn indented(lines: &str, by: &str) -> String {
    let lines: Vec<String> = lines
        .split('\n')
        .map(|line| match line.is_empty() {
            true => String::new(),
            false => format!("{by}{line}"),
        })
        .collect();
    lines.join("\n")
}

/// The name, or the first of those with a number that no other test has.
fn unused(name: String, taken: &[String]) -> String {
    if !taken.contains(&name) {
        return name;
    }
    let numbered = (2..).map(|number| format!("{name}{number}"));
    numbered
        .take(taken.len() + 1)
        .find(|one| !taken.contains(one))
        .unwrap_or(name)
}

fn capital(name: &str) -> String {
    let mut letters = name.trim_start_matches('_').chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

fn small(name: &str) -> String {
    let mut letters = name.chars();
    letters
        .next()
        .map(|first| first.to_lowercase().chain(letters).collect())
        .unwrap_or_default()
}

fn pascal(name: &str) -> String {
    match name.contains('_') || name.starts_with(char::is_lowercase) {
        true => words_of(name).iter().map(|word| capital(word)).collect(),
        false => name.to_string(),
    }
}

fn snake(name: &str) -> String {
    match name.contains(char::is_uppercase) {
        true => words_of(name).join("_"),
        false => name.trim_matches('_').to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file a new test goes to and what it reads by then, with the body in `«»`, for
    /// what the `|` is on.
    fn written(
        language: &str,
        files: &[(&str, &str)],
        path: &str,
        text: &str,
    ) -> Option<(String, String)> {
        let held = tempfile::tempdir().expect("a directory");
        let at = text.find('|').expect("the cursor");
        let code = text.replacen('|', "", 1);
        let mut paths = Vec::new();
        for (path, text) in files.iter().copied().chain([(path, code.as_str())]) {
            let there = held.path().join(path);
            let directory = there.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("its directory");
            std::fs::write(&there, text).expect("a file");
            paths.push(path.to_string());
        }
        let file = ReadFile::of(language, code).expect("the code is read");
        let subject = file.subject_at(at).expect("something to test");
        let among = Among {
            root: held.path(),
            files: &paths,
            read: &|path| std::fs::read_to_string(held.path().join(path)).ok(),
        };
        let tested = Tested {
            path,
            code: &file,
            subject: &subject,
            indentation: if language == "go" { "\t" } else { "    " },
        };
        let test = new_test(&among, &tested)?;
        let before = (among.read)(&test.path);
        assert_eq!(test.is_a_new_file, before.is_none());
        let mut after = before.unwrap_or_default();
        let (holds_it, body) = test.body;
        for (at, change) in test.changes.iter().enumerate().rev() {
            let mut put_in = change.text.clone();
            if at == holds_it {
                put_in.insert(body.end, '»');
                put_in.insert(body.start, '«');
            }
            after.replace_range(change.range.clone(), &put_in);
        }
        Some((test.path, after))
    }

    #[test]
    fn a_test_goes_where_the_project_has_its_others() {
        for (language, files, path, there) in [
            ("go", &[][..], "till/till.go", "till/till_test.go"),
            (
                "java",
                &["src/test/java/shop/other/ShelfTests.java"][..],
                "src/main/java/shop/till/Till.java",
                "src/test/java/shop/till/TillTests.java",
            ),
            ("java", &[], "src/shop/Till.java", "src/shop/TillTest.java"),
            (
                "java",
                &["test/shop/TestShelf.java"],
                "src/shop/Till.java",
                "test/shop/TestTill.java",
            ),
            ("python", &[], "shop/till.py", "tests/test_till.py"),
            (
                "python",
                &["one/pyproject.toml"],
                "one/shop/till.py",
                "one/tests/test_till.py",
            ),
            (
                "python",
                &["tests/shop/test_shelf.py"],
                "src/shop/till.py",
                "tests/shop/test_till.py",
            ),
            (
                "python",
                &["tests/test_shelf.py"],
                "shop/till.py",
                "tests/test_till.py",
            ),
            (
                "python",
                &["shop/shelf_test.py"],
                "shop/till.py",
                "shop/till_test.py",
            ),
            ("typescript", &[], "src/till.ts", "src/till.test.ts"),
            (
                "typescript",
                &["src/shelf.spec.ts"],
                "src/till.ts",
                "src/till.spec.ts",
            ),
            (
                "tsx",
                &["src/__tests__/Shelf.tsx"],
                "src/Till.tsx",
                "src/__tests__/Till.tsx",
            ),
            (
                "typescript",
                &["test/stock/shelf.test.ts"],
                "src/stock/till.ts",
                "test/stock/till.test.ts",
            ),
        ] {
            let text = match language {
                "go" => "package till\n\nfunc |open() {}\n",
                "java" => "package shop;\n\nclass Till { void |put() {} }\n",
                "python" => "def |put():\n    pass\n",
                _ => "export function |put() {}\n",
            };
            let files: Vec<(&str, &str)> = files.iter().map(|path| (*path, "")).collect();
            let found = written(language, &files, path, text).map(|(path, _)| path);
            assert_eq!(found.as_deref(), Some(there), "{path}");
        }
        assert_eq!(
            written("cpp", &[], "src/till.cc", "int |put() { return 1; }\n"),
            None
        );
    }

    #[test]
    fn a_new_file_is_whole() {
        for (language, files, path, text, whole) in [
            (
                "go",
                &[][..],
                "till/till_linux.go",
                "// Copyright\n\n//go:build linux\n\npackage till\n\nfunc (t *Till) |put() {}\n",
                "//go:build linux\n\npackage till\n\nimport \"testing\"\n\n\
                 func TestTill_Put(t *testing.T) {\n\t«t.Fatal(\"not implemented\")»\n}\n",
            ),
            (
                "java",
                &[],
                "src/main/java/shop/till/Till.java",
                "package shop.till;\n\npublic class Till {\n    int |len() { return 1; }\n}\n",
                "package shop.till;\n\nimport org.junit.jupiter.api.Test;\n\nclass TillTest {\n    \
                 @Test\n    void len() {\n        «throw new UnsupportedOperationException();»\n    \
                 }\n}\n",
            ),
            (
                "java",
                &[(
                    "src/test/java/shop/ShelfTest.java",
                    "package shop;\n\nimport org.junit.Test;\n\npublic class ShelfTest {\n    \
                     @Test public void testLen() {}\n}\n",
                )],
                "src/main/java/shop/till/Till.java",
                "package shop.till;\n\npublic class Till {\n    int |len() { return 1; }\n}\n",
                "package shop.till;\n\nimport org.junit.Test;\n\npublic class TillTest {\n    \
                 @Test\n    public void testLen() {\n        \
                 «throw new UnsupportedOperationException();»\n    }\n}\n",
            ),
            (
                "python",
                &[("shop/__init__.py", "")],
                "shop/till.py",
                "class Till:\n    def |put(self):\n        pass\n",
                "from shop.till import Till\n\n\ndef test_till_put():\n    \
                 «raise NotImplementedError»\n",
            ),
            (
                "python",
                &[(
                    "test_shelf.py",
                    "import unittest\n\n\nclass ShelfTest(unittest.TestCase):\n    \
                     def test_len(self):\n        pass\n",
                )],
                "till.py",
                "def |openTill():\n    pass\n",
                "import unittest\n\nfrom till import openTill\n\n\n\
                 class OpenTillTest(unittest.TestCase):\n    def test_open_till(self):\n        \
                 «raise NotImplementedError»\n",
            ),
            (
                "typescript",
                &[],
                "src/till.ts",
                "export function |total() {}\n",
                "import { total } from \"./till\";\n\ntest(\"total\", () => {\n    \
                 «throw new Error(\"not implemented\");»\n});\n",
            ),
            (
                "typescript",
                &[(
                    "src/shelf.test.ts",
                    "import { describe, expect, it } from 'vitest'\n\nit('is one', () => {\n  \
                     expect(1).toBe(1)\n})\n",
                )],
                "src/till.ts",
                "export class Till { |put() {} }\n",
                "import { describe, expect, it } from 'vitest'\nimport { Till } from './till'\n\n\
                 describe('Till', () => {\n    it('put', () => {\n        \
                 «throw new Error('not implemented')»\n    })\n})\n",
            ),
        ] {
            let found = written(language, files, path, text).map(|(_, text)| text);
            assert_eq!(found.as_deref(), Some(whole), "{path}");
        }
    }

    #[test]
    fn one_more_test_goes_to_the_others() {
        for (language, files, path, text, after) in [
            (
                "go",
                &[(
                    "till_test.go",
                    "package till\n\nfunc TestOpen(t *testing.T) {}\n",
                )][..],
                "till.go",
                "package till\n\nfunc |open() {}\n",
                "package till\n\nimport \"testing\"\n\nfunc TestOpen(t *testing.T) {}\n\n\
                 func TestOpen2(t *testing.T) {\n\t«t.Fatal(\"not implemented\")»\n}\n",
            ),
            (
                "java",
                &[(
                    "TillTest.java",
                    "import org.junit.jupiter.api.*;\n\nclass TillTest {\n  @Test\n  \
                     void len() {}\n}\n",
                )],
                "Till.java",
                "class Till { void |Put() {} }\n",
                "import org.junit.jupiter.api.*;\n\nclass TillTest {\n  @Test\n  void len() {}\n\n  \
                 @Test\n  void put() {\n      «throw new UnsupportedOperationException();»\n  }\n}\n",
            ),
            (
                "java",
                &[(
                    "TillTest.java",
                    "import org.junit.*;\n\npublic class TillTest {\n    \
                     @Test public void len() {}\n}\n",
                )],
                "Till.java",
                "class Till { void |put() {} }\n",
                "import org.junit.*;\n\npublic class TillTest {\n    \
                 @Test public void len() {}\n\n    @Test\n    public void put() {\n        \
                 «throw new UnsupportedOperationException();»\n    }\n}\n",
            ),
            (
                "python",
                &[("test_till.py", "\n")],
                "till.py",
                "def |put():\n    pass\n",
                "from till import put\n\n\ndef test_put():\n    «raise NotImplementedError»\n",
            ),
            (
                "typescript",
                &[(
                    "till.test.ts",
                    "import { Till } from \"./till\";\n\ntest(\"opens\", () => {});\n",
                )],
                "till.ts",
                "export class Till { \"it's \\\"so\\\"\"|() {} }\n",
                "import { Till } from \"./till\";\n\ntest(\"opens\", () => {});\n\n\
                 test(\"Till.it's \\\\\\\"so\\\\\\\"\", () => {\n    \
                 «throw new Error(\"not implemented\");»\n});\n",
            ),
            (
                "python",
                &[(
                    "test_till.py",
                    "from till import one\n\n\nclass TestTill:\n    def test_len(self):\n        \
                     pass\n\n\nclass TestShelf:\n    def test_len(self):\n        pass\n",
                )],
                "till.py",
                "class Till:\n    def |put(self):\n        pass\n",
                "from till import one, Till\n\n\nclass TestTill:\n    def test_len(self):\n        \
                 pass\n\n    def test_put(self):\n        «raise NotImplementedError»\n\n\n\
                 class TestShelf:\n    def test_len(self):\n        pass\n",
            ),
            (
                "python",
                &[(
                    "test_till.py",
                    "import till\n\n\ndef test_len():\n    pass\n",
                )],
                "till.py",
                "def |put():\n    pass\n",
                "import till\nfrom till import put\n\n\ndef test_len():\n    pass\n\n\n\
                 def test_put():\n    «raise NotImplementedError»\n",
            ),
            (
                "rust",
                &[],
                "src/till.rs",
                "pub fn |total() {}\n",
                "pub fn total() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    \
                 #[test]\n    fn test_total() {\n        «todo!()»\n    }\n}\n",
            ),
            (
                "rust",
                &[],
                "src/till.rs",
                "impl Till { fn |put(&self) {} }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n}\n",
                "impl Till { fn put(&self) {} }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    \
                 #[test]\n    fn test_put() {\n        «todo!()»\n    }\n}\n",
            ),
            (
                "rust",
                &[("src/till/tests.rs", "use super::*;\n")],
                "src/till.rs",
                "fn |put() {}\n\n#[cfg(test)]\nmod tests;\n",
                "use super::*;\n\n#[test]\nfn test_put() {\n    «todo!()»\n}\n",
            ),
            (
                "typescript",
                &[(
                    "till.test.ts",
                    "import { one } from './till';\n\ndescribe('Till', () => {\n  \
                     it('opens', () => {});\n});\n",
                )],
                "till.ts",
                "export class Till { |put() {} }\n",
                "import { one, Till } from './till';\n\ndescribe('Till', () => {\n  \
                 it('opens', () => {});\n\n  it('put', () => {\n      \
                 «throw new Error('not implemented');»\n  });\n});\n",
            ),
            (
                "cpp",
                &[(
                    "tests/till_test.cc",
                    "#include <gtest/gtest.h>\n\nTEST_F(TillTest, Len) {}\n",
                )],
                "src/till.cc",
                "int Till::|put_it(int a) { return a; }\n",
                "#include <gtest/gtest.h>\n\nTEST_F(TillTest, Len) {}\n\n\
                 TEST_F(TillTest, PutIt) {\n    «FAIL() << \"not implemented\";»\n}\n",
            ),
            (
                "cpp",
                &[(
                    "tests/till_test.cc",
                    "#include <catch2/catch_all.hpp>\n\nTEST_CASE(\"opens\", \"[till]\") {\n}\n",
                )],
                "src/till.cc",
                "int Till::|put(int a) { return a; }\n",
                "#include <catch2/catch_all.hpp>\n\nTEST_CASE(\"opens\", \"[till]\") {\n}\n\n\
                 TEST_CASE(\"Till::put\") {\n    «FAIL(\"not implemented\");»\n}\n",
            ),
        ] {
            let found = written(language, files, path, text).map(|(_, text)| text);
            assert_eq!(found.as_deref(), Some(after), "{path}");
        }
    }
}
