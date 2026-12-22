use std::ops::Range;
use std::path::Path;

use gpui::{App, AppContext as _, Entity, Task};
use language::Buffer;
use project::{InProcessSemantics, InProcessSemanticsContext, InProcessSpan};
use ruff_db::files::{File, FilePath};
use ruff_db::source::source_text;
use ruff_text_size::{TextLen as _, TextRange, TextSize};
use text::PointUtf16;
use ty_project::{ProjectDatabase, SemanticDb as _};
use util::ResultExt as _;

use crate::{Asked, PythonProject, TypesFromTy, bundled_stubs};

/// The span a file and a range name, with the text that range held when `ty`
/// read it.
///
/// `stubs` is where a stub `ty` carries inside the binary is written for the
/// reader to be sent to. Without it a range in one is no span: nothing but a
/// jump has any use for a place the project cannot change.
fn span_of(
    database: &ProjectDatabase,
    file: File,
    range: TextRange,
    stubs: Option<&Path>,
) -> Option<InProcessSpan> {
    let range = usize::from(range.start())..usize::from(range.end());
    let source = source_text(database, file);
    let text = source.as_str().get(range.clone())?.to_string();
    let path = match file.path(database) {
        FilePath::System(path) => path.as_std_path().to_path_buf(),
        FilePath::Vendored(stub) => {
            bundled_stubs::written_out(stubs?, stub, source.as_str()).log_err()?
        }
        FilePath::SystemVirtual(_) => return None,
    };
    Some(InProcessSpan { path, range, text })
}

/// Every span `ty` named, or nothing where it named none this editor can open.
fn spans_of(
    database: &ProjectDatabase,
    named: impl IntoIterator<Item = (File, TextRange)>,
    stubs: Option<&Path>,
) -> Option<Vec<InProcessSpan>> {
    let spans: Vec<InProcessSpan> = named
        .into_iter()
        .filter_map(|(file, range)| span_of(database, file, range, stubs))
        .collect();
    (!spans.is_empty()).then_some(spans)
}

/// The module the name stands for. After `import a.b`, `ty` takes the `a` of
/// `a.b.c` to be defined by that import and leads to `b`, and the `b` to `a` or
/// nowhere; the type it gives either name is the right module.
fn module_meant(database: &ProjectDatabase, file: File, offset: TextSize) -> Option<File> {
    let found = ty_ide::goto_type_definition(database, database.program_file(file), offset)?;
    let mut targets = found.value.into_iter();
    let only = targets.next()?;
    let whole_file = TextRange::up_to(source_text(database, only.file()).as_str().text_len());
    (targets.next().is_none() && only.full_range() == whole_file).then(|| only.file())
}

/// What a module is called, which is the same for a stub and for its source.
fn module_name(database: &ProjectDatabase, file: File) -> Option<String> {
    let path = Path::new(file.path(database).as_str());
    let stem = path.file_stem()?;
    let name = match stem == "__init__" {
        true => path.parent()?.file_name()?,
        false => stem,
    };
    Some(name.to_string_lossy().into_owned())
}

/// Where the name is defined. `ty` itself goes on from a stub to the source it
/// describes, where the interpreter has that; what is written in C has none.
pub(crate) fn definitions_of(project: &PythonProject, asked: &Asked) -> Option<Vec<InProcessSpan>> {
    project.ask(&asked.path, &asked.text, |database, file| {
        let found = ty_ide::goto_definition(database, database.program_file(file), asked.offset);
        let mut places: Vec<_> = found
            .into_iter()
            .flat_map(|found| found.value)
            .map(|target| (target.file(), target.focus_range()))
            .collect();
        let named = match places.as_slice() {
            [] => Some(None),
            [(file, range)] if range.is_empty() => Some(Some(*file)),
            _ => None,
        };
        if let Some(named) = named
            && let Some(module) = module_meant(database, file, asked.offset)
            && named
                .is_none_or(|named| module_name(database, module) != module_name(database, named))
        {
            places = vec![(module, TextRange::default())];
        }
        spans_of(database, places, Some(&project.stubs))
    })
}

pub(crate) fn references_of(project: &PythonProject, asked: &Asked) -> Option<Vec<InProcessSpan>> {
    project.ask(&asked.path, &asked.text, |database, file| {
        let found =
            ty_ide::find_references(database, database.program_file(file), asked.offset, true)?;
        spans_of(
            database,
            found
                .into_iter()
                .map(|target| (target.file(), target.range())),
            None,
        )
    })
}

fn rename_range_of(project: &PythonProject, asked: &Asked) -> Option<Range<usize>> {
    project.ask(&asked.path, &asked.text, |database, file| {
        let range = ty_ide::can_rename(database, database.program_file(file), asked.offset)?;
        Some(usize::from(range.start())..usize::from(range.end()))
    })
}

pub(crate) fn rename_of(
    project: &PythonProject,
    asked: &Asked,
    new_name: &str,
) -> Option<Vec<InProcessSpan>> {
    project.ask(&asked.path, &asked.text, |database, file| {
        let found = ty_ide::rename(
            database,
            database.program_file(file),
            asked.offset,
            new_name,
        )?;
        spans_of(
            database,
            found
                .into_iter()
                .map(|target| (target.file(), target.range())),
            None,
        )
    })
}

impl InProcessSemantics for TypesFromTy {
    fn definitions(
        &self,
        context: &InProcessSemanticsContext,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<Option<Vec<InProcessSpan>>> {
        let Some((project, asked)) = self.asked(&context.worktree_roots, buffer, position, cx)
        else {
            return Task::ready(None);
        };
        cx.background_spawn(async move { definitions_of(&project, &asked) })
    }

    fn references(
        &self,
        context: &InProcessSemanticsContext,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<Option<Vec<InProcessSpan>>> {
        let Some((project, asked)) = self.asked(&context.worktree_roots, buffer, position, cx)
        else {
            return Task::ready(None);
        };
        cx.background_spawn(async move { references_of(&project, &asked) })
    }

    fn rename_range(
        &self,
        context: &InProcessSemanticsContext,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<Option<Range<usize>>> {
        let Some((project, asked)) = self.asked(&context.worktree_roots, buffer, position, cx)
        else {
            return Task::ready(None);
        };
        cx.background_spawn(async move { rename_range_of(&project, &asked) })
    }

    fn rename(
        &self,
        context: &InProcessSemanticsContext,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        new_name: String,
        cx: &mut App,
    ) -> Task<Option<Vec<InProcessSpan>>> {
        let Some((project, asked)) = self.asked(&context.worktree_roots, buffer, position, cx)
        else {
            return Task::ready(None);
        };
        cx.background_spawn(async move { rename_of(&project, &asked, &new_name) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language::{LanguageName, Toolchain};
    use project::{Project, ProjectPath};
    use ruff_db::system::SystemPathBuf;
    use settings::SettingsStore;
    use std::path::PathBuf;
    use util::rel_path::RelPath;

    fn asked_at(path: &Path, text: &str, name: &str) -> Asked {
        let at = text.rfind(name).expect("the name is written");
        Asked {
            path: SystemPathBuf::from_path_buf(path.to_path_buf()).expect("a UTF-8 path"),
            text: text.to_string(),
            offset: TextSize::try_from(at + 1).expect("an offset that fits"),
        }
    }

    fn the_only(found: Option<Vec<InProcessSpan>>) -> InProcessSpan {
        let found = found.expect("ty answers");
        let [only] = found.as_slice() else {
            panic!("one place was expected: {found:?}");
        };
        only.clone()
    }

    /// A directory by the name `ty` makes of it.
    fn a_directory() -> (tempfile::TempDir, PathBuf) {
        let held = tempfile::tempdir().expect("a directory");
        let path = std::fs::canonicalize(held.path()).expect("the directory is there");
        (held, path)
    }

    /// `len` is written in C, so the stub is all there is of it, whichever
    /// interpreter the machine has.
    #[test]
    fn a_builtin_leads_to_its_stub_and_the_stub_is_read_as_what_it_is() {
        const ASKING: &str = "shelf = [1]\nheld = len(shelf)\n";
        const THE_FUNCTION: &str = "def len(obj: Sized";
        let (_held, root) = a_directory();
        let path = root.join("asking.py");
        std::fs::write(&path, ASKING).expect("a file to ask about");
        let project = PythonProject::discover(&root).expect("a project");

        let led_to = the_only(definitions_of(&project, &asked_at(&path, ASKING, "len")));
        assert_eq!(led_to.path, project.stubs.join("stdlib/builtins.pyi"));
        let stub = std::fs::read_to_string(&led_to.path).expect("the stub is on disk");
        assert_eq!(stub.get(led_to.range.clone()), Some("len"));

        let at = stub.find(THE_FUNCTION).expect("the function") + THE_FUNCTION.len() - 1;
        let from_the_stub = definitions_of(
            &project,
            &Asked {
                path: SystemPathBuf::from_path_buf(led_to.path).expect("a UTF-8 path"),
                offset: TextSize::try_from(at).expect("an offset that fits"),
                text: stub,
            },
        )
        .expect("the stub is asked about too");
        assert!(
            from_the_stub.iter().all(|span| span.text == "Sized"),
            "{from_the_stub:?}"
        );
    }

    #[test]
    fn each_part_of_a_dotted_module_leads_to_its_own_file() {
        const ASKING: &str = "import shop.till\n\nshop.till.pay()\n";
        let (_held, root) = a_directory();
        let shop = root.join("shop");
        std::fs::create_dir(&shop).expect("a package");
        std::fs::write(shop.join("__init__.py"), "").expect("its own file");
        std::fs::write(shop.join("till.py"), "def pay():\n    pass\n").expect("a module");
        let path = root.join("asking.py");
        std::fs::write(&path, ASKING).expect("a file to ask about");
        let project = PythonProject::discover(&root).expect("a project");

        for (name, file) in [
            ("shop", "__init__.py"),
            ("till", "till.py"),
            ("pay", "till.py"),
        ] {
            let led_to = the_only(definitions_of(&project, &asked_at(&path, ASKING, name)));
            assert_eq!(led_to.path, shop.join(file), "{name}");
        }
    }

    #[test]
    fn neither_references_nor_a_rename_reach_into_a_stub() {
        const ASKING: &str = "shelf = [1]\nheld = len(shelf)\n";
        let (_held, root) = a_directory();
        let path = root.join("asking.py");
        std::fs::write(&path, ASKING).expect("a file to ask about");
        let project = PythonProject::discover(&root).expect("a project");

        let asked = asked_at(&path, ASKING, "len");
        let references = references_of(&project, &asked).unwrap_or_default();
        assert!(
            references.iter().all(|span| span.path == path),
            "{references:?}"
        );
        assert_eq!(rename_range_of(&project, &asked), None);
        assert!(!project.stubs.exists(), "nobody was led to a stub");
    }

    /// The disk changes under the database when a branch is switched: a module
    /// comes, and one that a buffer once held says something else.
    #[test]
    fn what_changed_on_disk_is_read_before_the_next_answer() {
        const ASKING: &str = "from shelves import Shelf\n\nheld = Shelf()\n";
        const BEFORE: &str = "class Shelf:\n    pass\n";
        const AFTER: &str = "import os\n\n\nclass Shelf:\n    pass\n";
        let (_held, root) = a_directory();
        let path = root.join("asking.py");
        std::fs::write(&path, ASKING).expect("a file to ask about");
        let project = PythonProject::discover(&root).expect("a project");
        let asked = asked_at(&path, ASKING, "Shelf");
        let library = root.join("shelves.py");
        let is_in_the_library = |found: Option<Vec<InProcessSpan>>| {
            found.iter().flatten().any(|span| span.path == library)
        };
        assert!(!is_in_the_library(definitions_of(&project, &asked)));

        std::fs::write(&library, BEFORE).expect("the module comes");
        project.note_what_changed_on_disk([library.clone()]);
        assert!(is_in_the_library(definitions_of(&project, &asked)));

        // As though the module had been open.
        definitions_of(&project, &asked_at(&library, BEFORE, "Shelf"));
        std::fs::write(&library, AFTER).expect("the module changes");
        project.note_what_changed_on_disk([library.clone()]);
        assert_eq!(
            the_only(definitions_of(&project, &asked)).range.start,
            AFTER.find("Shelf").expect("the class")
        );

        std::fs::remove_file(&library).expect("the module goes");
        project.note_what_changed_on_disk([library.clone()]);
        assert!(!is_in_the_library(definitions_of(&project, &asked)));
    }

    /// An environment with one library in it, and its interpreter.
    #[cfg(unix)]
    fn an_environment(under: &Path, name: &str) -> (PathBuf, PathBuf) {
        let environment = under.join(name);
        let packages = environment.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(&packages).expect("the packages");
        std::fs::create_dir_all(environment.join("bin")).expect("the programs");
        std::fs::write(
            environment.join("pyvenv.cfg"),
            format!("home = {}\nversion = 3.12.0\n", under.display()),
        )
        .expect("the configuration");
        let interpreter = environment.join("bin/python");
        std::fs::write(&interpreter, "").expect("the interpreter");
        let library = packages.join("shelves.py");
        std::fs::write(&library, "class Shelf:\n    pass\n").expect("the library");
        (interpreter, library)
    }

    #[cfg(unix)]
    const USES_A_LIBRARY: &str = "from shelves import Shelf\n\nheld = Shelf()\n";

    #[cfg(unix)]
    #[test]
    fn a_library_is_looked_for_where_the_chosen_interpreter_keeps_them() {
        let (_held, held) = a_directory();
        let (first, in_the_first) = an_environment(&held, "first");
        let (second, in_the_second) = an_environment(&held, "second");
        let root = held.join("project");
        std::fs::create_dir_all(&root).expect("the project");
        let path = root.join("asking.py");
        std::fs::write(&path, USES_A_LIBRARY).expect("a file to ask about");

        let project = PythonProject::discover(&root).expect("a project");
        let asked = asked_at(&path, USES_A_LIBRARY, "Shelf");
        for (interpreter, library) in [(first, in_the_first), (second, in_the_second)] {
            project.use_interpreter(interpreter);
            assert_eq!(the_only(definitions_of(&project, &asked)).path, library);
        }
    }

    /// Both ways the editor tells of a change: the toolchain it is given, and
    /// the worktree's own events.
    #[cfg(unix)]
    #[gpui::test]
    async fn the_editors_own_events_reach_the_database(cx: &mut TestAppContext) {
        const USES_BOTH: &str = "from shelves import Shelf\nfrom labels import Label\n\nheld = Shelf()\nname = Label()\n";
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            crate::init(cx);
        });
        let (_held, held) = a_directory();
        let (interpreter, library) = an_environment(&held, "chosen");
        let root = held.join("project");
        std::fs::create_dir_all(&root).expect("the project");
        std::fs::write(root.join("asking.py"), USES_BOTH).expect("a file to ask about");

        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(&root, serde_json::json!({ "asking.py": USES_BOTH }))
            .await;
        let project = Project::test(fs.clone(), [root.as_path()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(root.join("asking.py"), cx)
            })
            .await
            .expect("the file opens");
        cx.run_until_parked();

        let ask = |row: u32, cx: &mut TestAppContext| {
            let context = InProcessSemanticsContext {
                worktree_roots: vec![root.clone()],
            };
            cx.update(|cx| {
                let sources = project::in_process_semantics(cx);
                let source = sources.first().expect("ty is registered");
                source.definitions(&context, &buffer, PointUtf16::new(row, 8), cx)
            })
        };
        let leads_to = |found: Option<Vec<InProcessSpan>>, path: &Path| {
            found.iter().flatten().any(|span| span.path == path)
        };
        assert!(!leads_to(ask(3, cx).await, &library), "nothing is chosen");

        project
            .update(cx, |project, cx| {
                let worktree_id = project
                    .visible_worktrees(cx)
                    .next()
                    .expect("the project has a directory")
                    .read(cx)
                    .id();
                let toolchain = Toolchain {
                    name: "chosen".into(),
                    path: interpreter.display().to_string().into(),
                    language_name: LanguageName::new_static("Python"),
                    as_json: serde_json::Value::Null,
                };
                let path = ProjectPath {
                    worktree_id,
                    path: RelPath::empty_arc(),
                };
                project.activate_toolchain(path, toolchain, cx)
            })
            .await
            .expect("the toolchain is chosen");
        cx.run_until_parked();
        assert!(leads_to(ask(3, cx).await, &library));

        let module = root.join("labels.py");
        assert!(!leads_to(ask(4, cx).await, &module), "there is none yet");
        const LABELS: &str = "class Label:\n    pass\n";
        std::fs::write(&module, LABELS).expect("the module on disk");
        fs.insert_file(&module, LABELS.as_bytes().to_vec()).await;
        cx.run_until_parked();
        assert!(leads_to(ask(4, cx).await, &module));
    }

    #[test]
    fn a_file_outside_the_project_is_asked_about_in_the_one_it_was_reached_from() {
        let types = TypesFromTy::with_stubs_under(PathBuf::from("/cache"));
        let roots = [PathBuf::from("/work/shop")];
        let outside = Path::new("/usr/lib/python3/json/decoder.py");
        assert_eq!(
            types.root_for(&roots, outside),
            Some(PathBuf::from("/usr/lib/python3/json")),
            "no question led there"
        );
        types.project_for(&roots[0]).expect("a project");
        assert_eq!(
            types.root_for(&roots, outside),
            Some(PathBuf::from("/work/shop"))
        );
    }
}
