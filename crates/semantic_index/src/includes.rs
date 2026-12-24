use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;
use util::ResultExt as _;

use crate::candidates::{self, BroughtIn};
use crate::said::{Said, What};
use crate::symbols::Symbols;

/// How many files one is followed into. A header that reaches further than this
/// is an umbrella over a whole project, and says little about any one name.
const MOST_REACHED: usize = 5000;

/// How long a chain of includes is followed.
const DEEPEST: usize = 64;

/// How many headers of outside the project one file is said to use.
const MOST_OUTSIDE: usize = 64;

const COMPILE_COMMANDS: &[&str] = &["compile_commands.json", "build/compile_commands.json"];
const MOST_COMPILE_COMMANDS: u64 = 128 * 1024 * 1024;

/// Where headers are kept by habit, under the project and under any directory
/// around the including file.
const USUAL_ROOTS: &[&str] = &["include", "src", ""];

/// Which file of a C or C++ project includes which, worked out once per pass so
/// that a question about one name is a walk over numbers in memory.
#[derive(Debug, Default)]
pub struct IncludeGraph {
    files: Vec<IncludingFile>,
    numbered: HashMap<String, usize>,
    /// The files that go by one name, whatever their directory.
    by_file_name: HashMap<String, Vec<usize>>,
    /// Relative to the project, and in the order the compiler is given them.
    roots: Vec<String>,
    /// The include directories the compiler is given outside the project.
    outside_roots: Vec<PathBuf>,
    /// How often the project's own includes are written from each directory of it.
    written_from: HashMap<String, WrittenFrom>,
    /// How many are written from the directory of the including file itself.
    written_from_beside: usize,
}

#[derive(Debug, Default)]
struct WrittenFrom {
    times: usize,
    in_angles: usize,
}

/// A header as an include names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spelled {
    pub path: String,
    pub in_angles: bool,
}

#[derive(Debug, Default)]
struct IncludingFile {
    path: String,
    includes: Vec<usize>,
    outside: Vec<String>,
}

/// The part of one file that says something about which file includes which.
#[derive(Debug)]
pub enum ReadFrom {
    Nothing,
    /// The lines themselves, in order. A file with none of them is still one
    /// that others may include.
    TheIncludes(Vec<Said>),
    /// Not held by the store, so whether they changed is not known.
    TheCompileCommands,
}

impl ReadFrom {
    pub fn is_still(&self, after: &Self) -> bool {
        match (self, after) {
            (Self::Nothing, Self::Nothing) => true,
            (Self::TheIncludes(before), Self::TheIncludes(after)) => before == after,
            _ => false,
        }
    }
}

/// What one file sees through its includes.
#[derive(Debug, Default)]
pub struct Reached {
    files: HashSet<String>,
    /// The headers named on the way that no file of the project is, nearest
    /// first, as they are written.
    pub outside: Vec<String>,
}

impl Reached {
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains(path)
    }
}

impl IncludeGraph {
    /// Reads the includes the store holds, and beside them the include
    /// directories of a `compile_commands.json` where the project has one.
    pub fn read(root: &Path, store: &Symbols) -> Result<Self> {
        let mut graph = Self::default();
        for path in store.files_of_the_family("cpp")? {
            graph.number_of(path);
        }
        if graph.files.is_empty() {
            return Ok(graph);
        }
        graph.read_the_compile_commands(root);
        for (path, said) in store.every_include()? {
            let Some(including) = graph.numbered.get(&path).copied() else {
                continue;
            };
            let included = graph.where_it_is(&path, &said);
            if let Some(included) = included {
                graph.note_where_it_is_written_from(&path, &said, included);
            }
            let Some(file) = graph.files.get_mut(including) else {
                continue;
            };
            match included {
                Some(included) => file.includes.push(included),
                None => file.outside.push(said.means),
            }
        }
        Ok(graph)
    }

    /// What the store holds of the file at `path` that a graph is read from.
    /// Where it is the same before a save and after it, so is the graph.
    pub fn is_read_from(root: &Path, path: &Path, store: &Symbols) -> Result<ReadFrom> {
        if path
            .file_name()
            .is_some_and(|name| name == "compile_commands.json")
        {
            return Ok(ReadFrom::TheCompileCommands);
        }
        let named = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let is_a_c_file = store
            .language_of(&named)?
            .is_some_and(|language| matches!(language.as_str(), "c" | "cpp"));
        if !is_a_c_file {
            return Ok(ReadFrom::Nothing);
        }
        let mut said = store.said_by(&named)?;
        said.retain(|one| matches!(one.what, What::IncludesFromHere | What::Includes));
        Ok(ReadFrom::TheIncludes(said))
    }

    pub fn outside_roots(&self) -> &[PathBuf] {
        &self.outside_roots
    }

    fn number_of(&mut self, path: String) -> usize {
        if let Some(number) = self.numbered.get(&path) {
            return *number;
        }
        let number = self.files.len();
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        self.by_file_name.entry(name).or_default().push(number);
        self.numbered.insert(path.clone(), number);
        self.files.push(IncludingFile {
            path,
            ..IncludingFile::default()
        });
        number
    }

    /// The file of the project an include written in the file at `path` names.
    fn where_it_is(&self, path: &str, include: &Said) -> Option<usize> {
        let at = |directory: &str| {
            joined(directory, &include.means).and_then(|whole| self.numbered.get(&whole).copied())
        };
        let own_directory = candidates::directory_of(path);
        if include.what == What::IncludesFromHere
            && let Some(beside) = at(own_directory)
        {
            return Some(beside);
        }
        if let Some(found) = self.roots.iter().find_map(|root| at(root)) {
            return Some(found);
        }
        let mut around = Some(own_directory);
        while let Some(directory) = around {
            for usual in USUAL_ROOTS {
                let root = match directory.is_empty() {
                    true => (*usual).to_string(),
                    false => format!("{directory}/{usual}"),
                };
                // Angles do not mean the file next door while any other root
                // has one of that name.
                if include.what == What::Includes && root.trim_end_matches('/') == own_directory {
                    continue;
                }
                if let Some(found) = at(&root) {
                    return Some(found);
                }
            }
            around = match directory.is_empty() {
                true => None,
                false => Some(candidates::directory_of(directory)),
            };
        }

        if include.what == What::Includes
            && let Some(beside) = at(own_directory)
        {
            return Some(beside);
        }

        // `<string.h>` names the system's one, whoever else has a file called
        // that. A path or quotes name something the project knows about.
        if include.what == What::Includes && !include.means.contains('/') {
            return None;
        }
        let ending: Vec<&str> = include
            .means
            .split('/')
            .filter(|segment| !matches!(*segment, "" | "." | ".."))
            .collect();
        let whole = BroughtIn::File(ending.join("/"));
        let mut matching = self
            .by_file_name
            .get(*ending.last()?)?
            .iter()
            .copied()
            .filter(|number| {
                self.files
                    .get(*number)
                    .is_some_and(|file| whole.is_the_end_of(&file.path))
            });
        match (matching.next(), matching.next()) {
            (only, None) => only,
            _ => None,
        }
    }

    fn note_where_it_is_written_from(&mut self, path: &str, said: &Said, included: usize) {
        let Some(header) = self.files.get(included).map(|file| file.path.as_str()) else {
            return;
        };
        let Some(root) = header
            .strip_suffix(said.means.as_str())
            .filter(|root| root.is_empty() || root.ends_with('/'))
        else {
            return;
        };
        let root = root.trim_end_matches('/');
        if said.what == What::IncludesFromHere && root == candidates::directory_of(path) {
            self.written_from_beside += 1;
            return;
        }
        let written_from = self.written_from.entry(root.to_string()).or_default();
        written_from.times += 1;
        written_from.in_angles += usize::from(said.what == What::Includes);
    }

    /// How the file at `path` includes the one at `header`: from the directory the
    /// project's own includes are written from most, or from its own.
    pub fn spelled_from(&self, path: &str, header: &str) -> Spelled {
        let below = |root: &str| match root.is_empty() {
            true => Some(header.to_string()),
            false => Some(header.strip_prefix(root)?.strip_prefix('/')?.to_string()),
        };
        let in_quotes = |path: String| Spelled {
            path,
            in_angles: false,
        };
        let own_directory = candidates::directory_of(path);
        let beside = below(own_directory);
        let from_a_root = self
            .written_from
            .iter()
            .filter_map(|(root, written_from)| Some((written_from, root, below(root)?)))
            .max_by_key(|(written_from, root, _)| (written_from.times, root.len(), *root));
        if let Some((written_from, _, spelled)) = from_a_root
            && (beside.is_none() || written_from.times > self.written_from_beside)
        {
            return Spelled {
                path: spelled,
                in_angles: written_from.in_angles * 2 > written_from.times,
            };
        }
        if let Some(beside) = beside {
            return in_quotes(beside);
        }
        let from_the_compiler = self
            .roots
            .iter()
            .filter_map(|root| Some((root.len(), below(root.trim_matches('/'))?)))
            .max_by_key(|(length, _)| *length);
        if let Some((_, spelled)) = from_the_compiler {
            return in_quotes(spelled);
        }
        let own: Vec<&str> = own_directory.split('/').collect();
        let its: Vec<&str> = header.split('/').collect();
        let shared = own.iter().zip(&its).take_while(|(one, other)| one == other);
        let shared = shared.count();
        let climbs = own.len() - shared;
        let below = its.get(shared..).unwrap_or_default();
        in_quotes(format!("{}{}", "../".repeat(climbs), below.join("/")))
    }

    /// What the file at `path` sees. `said` is what its text says now, which may
    /// not be saved.
    pub fn reached_from(&self, path: &str, said: &[Said]) -> Reached {
        let mut reached = Reached::default();
        let mut waiting: VecDeque<(usize, usize)> = VecDeque::new();
        for include in said {
            if !matches!(include.what, What::IncludesFromHere | What::Includes) {
                continue;
            }
            match self.where_it_is(path, include) {
                Some(number) => waiting.push_back((number, 1)),
                None => reached.outside.push(include.means.clone()),
            }
        }
        let own = self.numbered.get(path).copied();
        let mut looked_at: HashSet<usize> = own.into_iter().collect();
        if let Some(file) = own.and_then(|own| self.files.get(own)) {
            reached.files.insert(file.path.clone());
        }
        while let Some((number, depth)) = waiting.pop_front() {
            if looked_at.len() >= MOST_REACHED || !looked_at.insert(number) {
                continue;
            }
            let Some(file) = self.files.get(number) else {
                continue;
            };
            reached.files.insert(file.path.clone());
            for outside in &file.outside {
                if reached.outside.len() < MOST_OUTSIDE && !reached.outside.contains(outside) {
                    reached.outside.push(outside.clone());
                }
            }
            if depth < DEEPEST {
                waiting.extend(file.includes.iter().map(|included| (*included, depth + 1)));
            }
        }
        reached
    }

    /// The same as parts of the project, to rank declarations by.
    pub fn brought_in_by(&self, path: &str, said: &[Said]) -> Vec<BroughtIn> {
        let mut stems: Vec<BroughtIn> = self
            .reached_from(path, said)
            .files
            .into_iter()
            .map(|reached| BroughtIn::File(candidates::without_its_extension(&reached).to_string()))
            .collect();
        stems.sort_by(|left, right| left.path().cmp(right.path()));
        stems.dedup();
        stems
    }

    /// Whether the file at `path` includes the one at `header`, however far
    /// down.
    pub fn includes(&self, path: &str, header: &str) -> bool {
        let (Some(from), Some(header)) = (self.numbered.get(path), self.numbered.get(header))
        else {
            return false;
        };
        let mut waiting = VecDeque::from([*from]);
        let mut looked_at = HashSet::new();
        while let Some(number) = waiting.pop_front() {
            if number == *header {
                return true;
            }
            if looked_at.len() >= MOST_REACHED || !looked_at.insert(number) {
                continue;
            }
            if let Some(file) = self.files.get(number) {
                waiting.extend(file.includes.iter().copied());
            }
        }
        false
    }

    fn read_the_compile_commands(&mut self, root: &Path) {
        for name in COMPILE_COMMANDS {
            let path = root.join(name);
            let is_worth_reading = std::fs::metadata(&path)
                .is_ok_and(|about| about.is_file() && about.len() <= MOST_COMPILE_COMMANDS);
            if !is_worth_reading {
                continue;
            }
            let Some(contents) = std::fs::read(&path).log_err() else {
                continue;
            };
            let Some(commands) = serde_json::from_slice::<Vec<CompileCommand>>(&contents).log_err()
            else {
                continue;
            };
            let mut looked_at = HashSet::new();
            let mut outside = BTreeSet::new();
            for command in commands {
                let base = root.join(&command.directory);
                for directory in command.include_directories() {
                    let directory = without_dots(&base.join(directory));
                    if !looked_at.insert(directory.clone()) {
                        continue;
                    }
                    match directory.strip_prefix(root) {
                        Ok(inside) => self.roots.push(inside.to_string_lossy().replace('\\', "/")),
                        Err(_) => {
                            outside.insert(directory);
                        }
                    }
                }
            }
            self.outside_roots = outside.into_iter().collect();
            return;
        }
    }
}

#[derive(Deserialize)]
struct CompileCommand {
    #[serde(default)]
    directory: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    arguments: Vec<String>,
}

impl CompileCommand {
    fn include_directories(&self) -> Vec<String> {
        let arguments = match self.arguments.is_empty() {
            true => words_of_a_command(&self.command),
            false => self.arguments.clone(),
        };
        let mut found = Vec::new();
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            for flag in ["-iquote", "-isystem", "-idirafter", "-I"] {
                let Some(directory) = argument.strip_prefix(flag) else {
                    continue;
                };
                match directory.is_empty() {
                    true => found.extend(arguments.next()),
                    false => found.push(directory.to_string()),
                }
                break;
            }
        }
        found
    }
}

/// The words a shell would read a command as, quotes and backslashes taken off.
fn words_of_a_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted_by = None;
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        match (character, quoted_by) {
            ('\\', None | Some('"')) => {
                word.get_or_insert_default().extend(characters.next());
            }
            (_, Some(quote)) if character == quote => quoted_by = None,
            ('"' | '\'', None) => {
                quoted_by = Some(character);
                word.get_or_insert_default();
            }
            (_, None) if character.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    words
}

/// `directory/written` with its dots folded, or `None` where it climbs out of
/// the project.
fn joined(directory: &str, written: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for segment in directory.split('/').chain(written.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            named => parts.push(named),
        }
    }
    (!written.starts_with('/')).then(|| parts.join("/"))
}

pub(crate) fn without_dots(path: &Path) -> PathBuf {
    let mut whole = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                whole.pop();
            }
            other => whole.push(other),
        }
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::said::said_in_text;
    use crate::symbols;

    fn a_graph_of(files: &[(&str, &str)]) -> (tempfile::TempDir, IncludeGraph) {
        let project = tempfile::tempdir().expect("a directory");
        for (name, contents) in files {
            let path = project.path().join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            let contents = contents.replace("ROOT", &project.path().to_string_lossy());
            std::fs::write(path, contents).expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(project.path(), 2, &store).expect("the build");
        let graph = IncludeGraph::read(project.path(), &store).expect("the graph");
        (project, graph)
    }

    fn seen_from(graph: &IncludeGraph, path: &str, text: &str) -> (Vec<String>, Vec<String>) {
        let reached = graph.reached_from(path, &said_in_text("cpp", text));
        let mut files: Vec<String> = reached.files.iter().cloned().collect();
        files.sort();
        (files, reached.outside)
    }

    #[test]
    fn a_header_is_spelled_the_way_the_project_spells_its_others() {
        let from_a_root = [
            (
                "src/one/one.c",
                "#include \"stock/shelf.h\"\n#include \"one.h\"\n",
            ),
            ("src/one/two.c", "#include \"stock/shelf.h\"\n"),
            ("src/one/one.h", "\n"),
            ("src/stock/shelf.h", "\n"),
            ("src/stock/bin.h", "\n"),
        ];
        let in_angles = [
            ("src/one.cpp", "#include <shop/shelf.hpp>\n"),
            ("include/shop/shelf.hpp", "\n"),
            ("include/shop/bin.hpp", "\n"),
        ];
        let beside = [
            ("app/one.c", "#include \"one.h\"\n"),
            ("app/one.h", "\n"),
            ("app/two.h", "\n"),
            ("lib/shelf.h", "\n"),
        ];
        for (files, path, header, expected) in [
            (
                from_a_root.as_slice(),
                "src/till.c",
                "src/stock/bin.h",
                "stock/bin.h",
            ),
            (
                from_a_root.as_slice(),
                "src/one/three.c",
                "src/stock/bin.h",
                "stock/bin.h",
            ),
            (
                from_a_root.as_slice(),
                "src/stock/bin.c",
                "src/stock/bin.h",
                "stock/bin.h",
            ),
            (
                in_angles.as_slice(),
                "src/two.cpp",
                "include/shop/bin.hpp",
                "<shop/bin.hpp>",
            ),
            (beside.as_slice(), "app/three.c", "app/two.h", "two.h"),
            (
                beside.as_slice(),
                "app/three.c",
                "lib/shelf.h",
                "../lib/shelf.h",
            ),
            (beside.as_slice(), "main.c", "lib/shelf.h", "lib/shelf.h"),
        ] {
            let (_project, graph) = a_graph_of(files);
            let spelled = graph.spelled_from(path, header);
            let told = match spelled.in_angles {
                true => format!("<{}>", spelled.path),
                false => spelled.path,
            };
            assert_eq!(told, expected, "{header} in {path}");
        }
    }

    #[test]
    fn headers_are_reached_through_headers_and_a_circle_ends() {
        let uses = "#include \"near.h\"\n";
        let (_project, graph) = a_graph_of(&[
            ("src/uses.cpp", uses),
            ("src/near.h", "#include <stock/far.h>\n#include <vector>\n"),
            ("include/stock/far.h", "#include \"../../src/near.h\"\n"),
            ("src/other.h", "\n"),
        ]);
        assert_eq!(
            seen_from(&graph, "src/uses.cpp", uses),
            (
                vec![
                    "include/stock/far.h".to_string(),
                    "src/near.h".to_string(),
                    "src/uses.cpp".to_string(),
                ],
                vec!["vector".to_string()]
            )
        );
        assert!(graph.includes("src/uses.cpp", "include/stock/far.h"));
        assert!(!graph.includes("src/uses.cpp", "src/other.h"));
    }

    #[test]
    fn quotes_look_beside_the_file_first_and_angles_do_not() {
        let (_project, graph) = a_graph_of(&[
            ("src/uses.cpp", "\n"),
            ("src/shelf.h", "\n"),
            ("include/shelf.h", "\n"),
        ]);
        let (quoted, _) = seen_from(&graph, "src/uses.cpp", "#include \"shelf.h\"\n");
        assert!(quoted.contains(&"src/shelf.h".to_string()), "{quoted:?}");
        let (angled, _) = seen_from(&graph, "src/uses.cpp", "#include <shelf.h>\n");
        assert!(
            angled.contains(&"include/shelf.h".to_string()),
            "{angled:?}"
        );
    }

    #[test]
    fn the_compile_commands_say_where_headers_are() {
        let (_project, graph) = a_graph_of(&[
            (
                "compile_commands.json",
                r#"[
                    {"directory": "ROOT/build", "file": "a.cpp",
                     "command": "c++ -I../odd\\ place/api -isystem /opt/vendor/include -c a.cpp"},
                    {"directory": "ROOT", "file": "b.cpp",
                     "arguments": ["c++", "-I", "second", "b.cpp"]}
                ]"#,
            ),
            ("odd place/api/shelf.h", "\n"),
            ("second/bin.h", "\n"),
            ("other/bin.h", "\n"),
            ("uses.cpp", "\n"),
        ]);
        let (files, _) = seen_from(&graph, "uses.cpp", "#include <shelf.h>\n#include <bin.h>\n");
        assert_eq!(
            files,
            vec![
                "odd place/api/shelf.h".to_string(),
                "second/bin.h".to_string(),
                "uses.cpp".to_string(),
            ]
        );
        assert_eq!(
            graph.outside_roots(),
            [PathBuf::from("/opt/vendor/include")]
        );
    }

    #[test]
    fn a_system_header_is_not_a_file_of_the_project_that_shares_its_name() {
        let (_project, graph) = a_graph_of(&[
            ("deep/inside/string.h", "\n"),
            ("one/twice.h", "\n"),
            ("two/twice.h", "\n"),
            ("deep/api/stock/shelf.h", "\n"),
            ("src/uses.cpp", "\n"),
        ]);
        assert_eq!(
            seen_from(
                &graph,
                "src/uses.cpp",
                "#include <string.h>\n#include \"twice.h\"\n#include <stock/shelf.h>\n"
            ),
            (
                vec![
                    "deep/api/stock/shelf.h".to_string(),
                    "src/uses.cpp".to_string()
                ],
                vec!["string.h".to_string(), "twice.h".to_string()]
            ),
            "one of two is not picked, and a path only one file ends with is that file"
        );
    }

    #[test]
    fn only_what_a_file_includes_and_that_it_is_there_changes_the_graph() {
        let project = tempfile::tempdir().expect("a directory");
        let root = project.path();
        let store = Symbols::open_in_memory().expect("a store");
        let after_a_save = |name: &str, contents: &str| {
            let path = root.join(name);
            let before = IncludeGraph::is_read_from(root, &path, &store).expect("before");
            std::fs::write(&path, contents).expect("the save");
            crate::refresh::refresh_one_file(root, &path, &store).expect("the refresh");
            let after = IncludeGraph::is_read_from(root, &path, &store).expect("after");
            !before.is_still(&after)
        };
        for (name, contents, expected) in [
            ("shelf.h", "int one;\n", true),
            ("shelf.h", "int one;\nint two;\n", false),
            ("uses.cpp", "#include \"shelf.h\"\nint three;\n", true),
            ("uses.cpp", "int four;\n#include \"shelf.h\"\n", false),
            ("uses.cpp", "#include <shelf.h>\n", true),
            ("uses.cpp", "int four;\n", true),
            ("compile_commands.json", "[]\n", true),
            ("notes.rs", "fn one() {}\n", false),
        ] {
            assert_eq!(after_a_save(name, contents), expected, "{name}: {contents}");
        }
    }

    #[test]
    fn a_command_is_read_into_words_as_a_shell_reads_it() {
        assert_eq!(
            words_of_a_command(r#"cc  "-Ia b" '-I"c"' -I\ d "" e"#),
            vec!["cc", "-Ia b", "-I\"c\"", "-I d", "", "e"]
        );
    }
}
