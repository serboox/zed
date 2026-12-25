use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs::{Fs, MTime, RemoveOptions};
use gpui::App;

use project::Project;
use util::ResultExt as _;
use util::paths::normalize_lexically;
use worktree::Snapshot;

use crate::report::{Report, Test, Tool};

/// A file as a test tool writes it, which is seldom its whole path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Wanted {
    /// The surest first.
    ways: Vec<PathBuf>,
    /// Where the tool was run.
    directory: Option<PathBuf>,
}

impl Wanted {
    pub(crate) fn of(report: &Report, test: &Test, directory: Option<&Path>) -> Option<Self> {
        let file = &test.place.as_ref()?.file;
        let mut ways = Vec::new();
        if !Path::new(file).is_absolute() {
            let group = test.group.as_str();
            match report.tool {
                // The file is told without its directory, which some end of the package
                // names: `example.com/shop/till` is `till` in the module `example.com/shop`.
                Tool::Go | Tool::Gotestsum if !file.contains('/') => {
                    let mut directory = Some(group);
                    while let Some(from) = directory {
                        ways.push(Path::new(from).join(file));
                        directory = from.split_once('/').map(|(_, rest)| rest);
                    }
                }
                Tool::Gradle | Tool::Maven => {
                    if let Some((package, _)) = group.rsplit_once('.') {
                        ways.push(Path::new(&package.replace('.', "/")).join(file));
                    }
                }
                _ => ways.extend(report.root.iter().map(|root| Path::new(root).join(file))),
            }
        }
        ways.push(PathBuf::from(file));
        Some(Self {
            ways,
            directory: directory.map(Path::to_path_buf),
        })
    }

    /// A source file by its path, as a tool that was run in a directory writes it.
    pub(crate) fn source(path: &str, directory: Option<&Path>) -> Self {
        Self {
            ways: vec![PathBuf::from(path)],
            directory: directory.map(Path::to_path_buf),
        }
    }

    fn file_meant<'a>(&self, roots: &[&Path], files: &'a [PathBuf]) -> Option<&'a PathBuf> {
        let bases = self.directory.as_deref().into_iter();
        let bases: Vec<&Path> = bases.chain(roots.iter().copied()).collect();
        let exactly = |way: &PathBuf| {
            bases.iter().find_map(|base| {
                let path = base.join(way);
                let path = normalize_lexically(&path).unwrap_or(path);
                files.iter().find(|file| **file == path)
            })
        };
        // A mere name is the last to be tried: other directories have files of that name too.
        let (whole, names): (Vec<_>, Vec<_>) = self
            .ways
            .iter()
            .partition(|way| way.components().count() > 1);
        [whole, names].into_iter().find_map(|ways| {
            let exact = ways.iter().find_map(|way| exactly(way));
            // The tool may run in any directory of the project, or in a container where the
            // project lies elsewhere, so what ends in the same way will do if it is the only
            // one.
            exact.or_else(|| {
                ways.iter()
                    .find_map(|way| self.only_one_that_ends_with(way, files))
            })
        })
    }

    fn only_one_that_ends_with<'a>(&self, way: &Path, files: &'a [PathBuf]) -> Option<&'a PathBuf> {
        let is_absolute = way.is_absolute();
        let mut end = way.strip_prefix("/").unwrap_or(way);
        loop {
            let ending: Vec<&PathBuf> = files.iter().filter(|file| file.ends_with(end)).collect();
            let mut shorter = end.components();
            shorter.next();
            let shorter = shorter.as_path();
            // A mere name says too little of a whole path, and with several files a shorter
            // end is of no help.
            if !ending.is_empty() || !is_absolute || shorter.components().count() < 2 {
                return self.only_one_of(&ending);
            }
            end = shorter;
        }
    }

    fn only_one_of<'a>(&self, files: &[&'a PathBuf]) -> Option<&'a PathBuf> {
        if let [file] = files {
            return Some(file);
        }
        let directory = self.directory.as_deref()?;
        let mut near = files.iter().filter(|file| file.starts_with(directory));
        near.next().filter(|_| near.next().is_none()).copied()
    }
}

/// `example.com/shop`, and where it lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleOfGo {
    pub(crate) name: String,
    pub(crate) directory: PathBuf,
}

fn name_of_a_module(text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim);
    let name = lines.find_map(|line| line.strip_prefix("module "))?;
    let name = name.split("//").next()?.trim();
    Some(name.trim_matches('"').to_string())
}

/// Where a file lies that Go calls `example.com/shop/till/till.go`. A project may have several
/// copies of a module, and the one that is nearest to where the tests were run is meant.
pub(crate) fn file_of_a_module(
    name: &str,
    modules: &[ModuleOfGo],
    directory: Option<&Path>,
) -> Option<PathBuf> {
    let in_common = |other: &Path| {
        let directory = directory.into_iter().flat_map(Path::components);
        let both = other.components().zip(directory);
        both.take_while(|(one, other)| one == other).count()
    };
    let known = modules.iter().filter_map(|module| {
        let rest = name.strip_prefix(&module.name)?.strip_prefix('/')?;
        Some((module, rest))
    });
    let (module, rest) = known.max_by_key(|(module, _)| {
        let depth = module.directory.components().count();
        (
            module.name.len(),
            in_common(&module.directory),
            Reverse(depth),
        )
    })?;
    Some(module.directory.join(rest))
}

/// The files of a project, to be found by what a test tool calls them.
pub(crate) struct Places {
    worktrees: Vec<Snapshot>,
    fs: Arc<dyn Fs>,
    is_local: bool,
}

impl Places {
    pub(crate) fn of(project: &Project, cx: &App) -> Self {
        Self {
            worktrees: project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).snapshot())
                .collect(),
            fs: project.fs().clone(),
            is_local: project.is_local(),
        }
    }

    /// Goes through the project once, however many are looked for.
    pub(crate) async fn find(&self, wanted: HashSet<Wanted>) -> HashMap<Wanted, PathBuf> {
        if wanted.is_empty() {
            return HashMap::new();
        }
        let names: HashSet<&str> = wanted
            .iter()
            .flat_map(|wanted| &wanted.ways)
            .filter_map(|way| way.file_name()?.to_str())
            .collect();
        let mut files: HashMap<&str, Vec<PathBuf>> = HashMap::new();
        for worktree in &self.worktrees {
            for entry in worktree.files(true, 0) {
                let name = entry.path.file_name();
                if let Some(name) = name.and_then(|name| names.get(name)) {
                    let path = worktree.absolutize(&entry.path);
                    files.entry(name).or_default().push(path);
                }
            }
        }
        let roots: Vec<&Path> = self
            .worktrees
            .iter()
            .map(|worktree| worktree.abs_path().as_ref())
            .collect();
        let mut found = HashMap::new();
        for wanted in &wanted {
            // All ways end with the same name.
            let name = wanted.ways.iter().find_map(|way| way.file_name()?.to_str());
            let files = name.and_then(|name| files.get(name));
            let absolute = wanted.ways.iter().find(|way| way.is_absolute());
            let is_exact = |path: &PathBuf| files.is_some_and(|files| files.contains(path));
            let abroad = match absolute.filter(|path| self.is_local && !is_exact(path)) {
                Some(path) => self.fs.is_file(path).await.then(|| path.clone()),
                None => None,
            };
            let path = abroad.or_else(|| {
                wanted
                    .file_meant(&roots, files.map_or(&[], Vec::as_slice))
                    .cloned()
            });
            if let Some(path) = path {
                found.insert(wanted.clone(), path);
            }
        }
        found
    }

    /// Whether a file belongs to the project, so that something can be marked in it.
    pub(crate) fn has(&self, path: &Path) -> bool {
        self.worktrees
            .iter()
            .any(|worktree| path.starts_with(worktree.abs_path()))
    }

    pub(crate) async fn text_of(&self, path: &Path) -> anyhow::Result<String> {
        self.fs.load(path).await
    }

    pub(crate) async fn written(&self, path: &Path) -> Option<MTime> {
        let metadata = self.fs.metadata(path).await.log_err()??;
        Some(metadata.mtime)
    }

    /// What the project calls a directory, which a shell may name by another path: the project
    /// may have been opened by a symbolic link.
    pub(crate) async fn as_in_the_project(&self, directory: &Path) -> Option<PathBuf> {
        if self.has(directory) {
            return Some(directory.to_path_buf());
        }
        for worktree in &self.worktrees {
            let root = worktree.abs_path();
            if let Ok(real) = self.fs.canonicalize(root).await
                && let Ok(rest) = directory.strip_prefix(&real)
            {
                return Some(root.join(rest));
            }
        }
        None
    }

    /// The modules of Go in the project, and the one around a directory, which the project may
    /// ignore.
    pub(crate) async fn modules_of_go(&self, directory: Option<&Path>) -> Vec<ModuleOfGo> {
        let around = directory.into_iter().flat_map(Path::ancestors);
        let mut directories: HashSet<PathBuf> = around.map(Path::to_path_buf).collect();
        for worktree in &self.worktrees {
            for entry in worktree.files(true, 0) {
                if entry.path.file_name() == Some("go.mod") {
                    let path = worktree.absolutize(&entry.path);
                    directories.extend(path.parent().map(Path::to_path_buf));
                }
            }
        }
        let mut modules = Vec::new();
        for directory in directories {
            // Most directories above are not those of a module.
            if let Ok(text) = self.fs.load(&directory.join("go.mod")).await
                && let Some(name) = name_of_a_module(&text)
            {
                modules.push(ModuleOfGo { name, directory });
            }
        }
        modules
    }

    pub(crate) async fn remove(&self, path: &Path) -> anyhow::Result<()> {
        self.fs.remove_file(path, RemoveOptions::default()).await
    }
}

#[cfg(test)]
mod tests {
    use crate::report::{Outcome, Place};

    use super::*;

    fn wanted(tool: Tool, group: &str, file: &str, root: Option<&str>, from: &str) -> Wanted {
        let mut report = Report::new(tool);
        report.root = root.map(str::to_string);
        let test = report.finish(group, "a", Outcome::Failed);
        test.place = Some(Place {
            file: file.to_string(),
            line: 2,
        });
        let test = test.clone();
        let from = Some(from).filter(|from| !from.is_empty());
        Wanted::of(&report, &test, from.map(Path::new)).expect("it has a place")
    }

    fn meant(wanted: &Wanted, files: &[&str]) -> Option<String> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        let file = wanted.file_meant(&[Path::new("/shop")], &files)?;
        Some(file.to_string_lossy().into_owned())
    }

    #[cfg(unix)]
    #[test]
    fn a_file_of_go_is_found_by_its_package() {
        let files = [
            "/shop/till_test.go",
            "/shop/till/till_test.go",
            "/shop/backend/shelf/till_test.go",
        ];
        let of = |package: &str| wanted(Tool::Go, package, "till_test.go", None, "/shop");
        for (package, file) in [
            ("example.com/shop/till", Some("/shop/till/till_test.go")),
            ("example.com/shop", Some("/shop/till_test.go")),
            // The module is in some directory of the project.
            (
                "example.com/shop/shelf",
                Some("/shop/backend/shelf/till_test.go"),
            ),
        ] {
            assert_eq!(meant(&of(package), &files).as_deref(), file, "{package}");
        }
        // What lies where the package is comes before a copy of it.
        let files = [
            "/shop/vendor/example.com/shop/till/a_test.go",
            "/shop/till/a_test.go",
        ];
        let copied = wanted(
            Tool::Go,
            "example.com/shop/till",
            "a_test.go",
            None,
            "/shop/till",
        );
        assert_eq!(meant(&copied, &files).as_deref(), Some(files[1]));
        let files = ["/shop/till_test.go", "/shop/till/till_test.go"];
        // `gotestsum` names the package from the root of the module.
        let short = wanted(Tool::Gotestsum, "till", "till_test.go", None, "/shop/till");
        assert_eq!(
            meant(&short, &files).as_deref(),
            Some("/shop/till/till_test.go")
        );
        let broken = wanted(Tool::Go, "example.com/shop/a", "a/a.go", None, "/shop");
        assert_eq!(
            meant(&broken, &["/shop/a/a.go"]).as_deref(),
            Some("/shop/a/a.go")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_of_go_is_found_by_its_module() {
        let module = |name: &str, directory: &str| ModuleOfGo {
            name: name.to_string(),
            directory: PathBuf::from(directory),
        };
        let modules = [
            module("example.com/shop", "/shop/worktrees/fix"),
            module("example.com/shop", "/shop"),
            module("example.com/shop/tools", "/shop/tools"),
            module("example.com/shop/tools", "/shop/worktrees/fix/tools"),
        ];
        let found = |name: &str, from: &str| {
            let from = Some(from).filter(|from| !from.is_empty());
            let path = file_of_a_module(name, &modules, from.map(Path::new))?;
            Some(path.to_string_lossy().into_owned())
        };
        for (name, from, path) in [
            ("till/till.go", "/shop/till", "/shop/till/till.go"),
            ("main.go", "", "/shop/main.go"),
            // A branch that is checked out inside of the project has a copy of each file.
            (
                "till/till.go",
                "/shop/worktrees/fix/till",
                "/shop/worktrees/fix/till/till.go",
            ),
            ("tools/a.go", "/shop", "/shop/tools/a.go"),
            (
                "tools/a.go",
                "/shop/worktrees/fix",
                "/shop/worktrees/fix/tools/a.go",
            ),
        ] {
            let name = format!("example.com/shop/{name}");
            assert_eq!(found(&name, from).as_deref(), Some(path), "{name}, {from}");
        }
        assert_eq!(found("example.com/shopping/a.go", "/shop"), None);
        assert_eq!(found("example.org/other/a.go", "/shop"), None);

        let text = "// The shop.\nmodule example.com/shop // Deprecated: closed\n\ngo 1.27\n";
        assert_eq!(name_of_a_module(text).as_deref(), Some("example.com/shop"));
        let quoted = name_of_a_module("module \"example.com/shop\"\r\n");
        assert_eq!(quoted.as_deref(), Some("example.com/shop"));
        assert_eq!(name_of_a_module("go 1.27\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_two_files_have_is_not_guessed() {
        let test = wanted(Tool::Gradle, "TillTest", "TillTest.java", None, "/other");
        let (one, two) = ("/shop/a/TillTest.java", "/shop/b/TillTest.java");
        assert_eq!(meant(&test, &[one]).as_deref(), Some(one));
        assert_eq!(meant(&test, &[one, two]), None);
        let near = wanted(Tool::Gradle, "TillTest", "TillTest.java", None, "/shop/b");
        assert_eq!(meant(&near, &[one, two]).as_deref(), Some(two));
        let whole = wanted(Tool::Maven, "b.TillTest", "TillTest.java", None, "/other");
        assert_eq!(meant(&whole, &[one, two]).as_deref(), Some(two));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_is_found_from_the_directory_that_the_tool_names() {
        let files = ["/shop/web/src/a.test.ts", "/shop/api/src/a.test.ts"];
        let of = |root| {
            wanted(
                Tool::Vitest,
                "src/a.test.ts",
                "src/a.test.ts",
                root,
                "/shop",
            )
        };
        assert_eq!(
            meant(&of(Some("/shop/api")), &files).as_deref(),
            Some(files[1])
        );
        assert_eq!(meant(&of(None), &files), None);
        // The same project lies elsewhere in a container.
        assert_eq!(
            meant(&of(Some("/app/api")), &files).as_deref(),
            Some(files[1])
        );
        let up = wanted(Tool::Jest, "a", "../api/src/a.test.ts", None, "/shop/web");
        assert_eq!(meant(&up, &files).as_deref(), Some(files[1]));
    }
}
