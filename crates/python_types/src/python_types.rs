mod bundled_stubs;
mod edited_system;
mod name_semantics;
mod type_completions;
mod type_errors;

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, LanguageName};
use project::toolchain_store::ToolchainStoreEvent;
use project::worktree_store::WorktreeStoreEvent;
use project::{
    Hover, HoverBlock, HoverBlockKind, InProcessHover, InProcessHoverContext, PathChange, Project,
    UpdatedEntriesSet, WorktreeId,
};
use ruff_db::Db as _;
use ruff_db::files::{File, system_path_to_file, vendored_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_text_size::{Ranged, TextRange, TextSize};
use text::PointUtf16;
use ty_ide::MarkupKind;
use ty_project::metadata::options::{EnvironmentOptions, Options};
use ty_project::metadata::value::RelativePathBuf;
use ty_project::watch::{ChangeEvent, CreatedKind, DeletedKind, ExistingPathKind};
use ty_project::{ProjectDatabase, ProjectMetadata, SemanticDb as _};

use crate::edited_system::{EditedSystem, OpenBuffers};

pub use crate::type_errors::{TypeChecker, type_checker};

/// Answers hover, completion, type errors, go-to-definition, find-references
/// and rename for Python out of `ty`'s own inference and resolution, in this
/// process.
///
/// One source object behind all of them, so they share the project databases
/// they answer out of rather than each building its own -- which would cost
/// the whole of one again per source.
pub fn init(cx: &mut App) {
    let types = Arc::new(TypesFromTy::with_stubs_under(
        paths::temp_dir().join("python_stubs"),
    ));
    cx.observe_new({
        let types = types.clone();
        move |project: &mut Project, _, cx: &mut Context<Project>| {
            cx.subscribe(&project.worktree_store(), {
                let types = types.clone();
                move |project, _, event, cx| {
                    if let WorktreeStoreEvent::WorktreeUpdatedEntries(worktree_id, changes) = event
                    {
                        types.note_what_changed_on_disk(project, *worktree_id, changes, cx);
                    }
                }
            })
            .detach();
            let Some(toolchains) = project.toolchain_store() else {
                return;
            };
            let types = types.clone();
            cx.subscribe(&toolchains, move |project, _, event, cx| match event {
                ToolchainStoreEvent::ToolchainActivated => {
                    types.follow_the_toolchains_of(project, cx)
                }
                ToolchainStoreEvent::CustomToolchainsModified => {}
            })
            .detach();
        }
    })
    .detach();
    project::register_in_process_hover(types.clone(), cx);
    project::register_in_process_completions(types.clone(), cx);
    project::register_in_process_semantics(types.clone(), cx);
    type_errors::register(types, cx);
}

pub(crate) struct TypesFromTy {
    projects: Mutex<HashMap<PathBuf, Arc<PythonProject>>>,
    /// Where the stubs `ty` carries inside the binary are written for a reader
    /// to be sent to.
    stubs: PathBuf,
}

pub(crate) struct PythonProject {
    root: SystemPathBuf,
    stubs: PathBuf,
    /// The interpreter chosen in the editor, or nothing where `ty` is left to
    /// find one.
    interpreter: Mutex<Option<PathBuf>>,
    /// What changed on disk since the last question, for the next one to read.
    changed_on_disk: Mutex<HashSet<PathBuf>>,
    // One lock over the database rather than a handle per query: salsa cancels
    // every outstanding query when an input changes, and every hover changes an
    // input (the text of the buffer being read). Serialising them is what makes
    // the cancellation path unreachable, and hovers are rare enough to afford it.
    //
    // Built by the first question, which is never asked on the foreground
    // thread: finding the environment reads the disk.
    database: Mutex<Option<Built>>,
    open: Arc<OpenBuffers>,
}

struct Built {
    database: ProjectDatabase,
    with_interpreter: Option<PathBuf>,
}

impl TypesFromTy {
    fn with_stubs_under(stubs: PathBuf) -> Self {
        Self {
            projects: Mutex::default(),
            stubs,
        }
    }

    /// Takes over the interpreters chosen in the editor. The databases they are
    /// news to are built anew by the next question, not here.
    fn follow_the_toolchains_of(&self, project: &Project, cx: &App) {
        let Some(toolchains) = project.toolchain_store() else {
            return;
        };
        let language = LanguageName::new_static("Python");
        for worktree in project.visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            let chosen =
                toolchains
                    .read(cx)
                    .toolchain_nearest_the_root(worktree.id(), &language, cx);
            if let Some(chosen) = chosen
                && let Some(project) = self.project_for(&worktree.abs_path())
            {
                project.use_interpreter(PathBuf::from(chosen.path.to_string()));
            }
        }
    }

    /// Keeps the paths only: `ty` never looks at a file again by itself, and
    /// what became of these is read off the foreground thread.
    fn note_what_changed_on_disk(
        &self,
        project: &Project,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &App,
    ) {
        let Some(worktree) = project.worktree_for_id(worktree_id, cx) else {
            return;
        };
        let worktree = worktree.read(cx);
        let known = self
            .projects
            .lock()
            .ok()
            .and_then(|projects| projects.get(&*worktree.abs_path()).cloned());
        let Some(known) = known else {
            return;
        };
        known.note_what_changed_on_disk(
            changes
                .iter()
                .filter(|(path, _, change)| matters_to_python(path.as_std_path(), change))
                .map(|(path, _, _)| worktree.absolutize(path)),
        );
    }

    /// The directory whose project answers about the file at `path`.
    ///
    /// A file outside every worktree is one the reader was led to from inside
    /// one: a library or a stub. The project it was reached from knows it
    /// already, where a project of its own would be a second database.
    fn root_for(&self, worktree_roots: &[PathBuf], path: &Path) -> Option<PathBuf> {
        if let Some(root) = worktree_roots.iter().find(|root| path.starts_with(root)) {
            return Some(root.clone());
        }
        let projects = self.projects.lock().ok()?;
        worktree_roots
            .iter()
            .find(|root| projects.contains_key(root.as_path()))
            .cloned()
            .or_else(|| path.parent().map(Path::to_path_buf))
    }

    fn project_for(&self, root: &Path) -> Option<Arc<PythonProject>> {
        let mut projects = self.projects.lock().ok()?;
        if let Some(project) = projects.get(root) {
            return Some(project.clone());
        }
        let project = Arc::new(PythonProject::at(root, self.stubs.clone())?);
        projects.insert(root.to_path_buf(), project.clone());
        Some(project)
    }
}

impl PythonProject {
    fn at(root: &Path, stubs: PathBuf) -> Option<Self> {
        Some(Self {
            root: SystemPathBuf::from_path_buf(root.to_path_buf()).ok()?,
            stubs,
            interpreter: Mutex::default(),
            changed_on_disk: Mutex::default(),
            database: Mutex::default(),
            open: Arc::new(OpenBuffers::default()),
        })
    }

    #[cfg(test)]
    pub(crate) fn discover(root: &Path) -> Option<Self> {
        Self::at(root, root.join("stubs_of_the_test"))
    }

    fn use_interpreter(&self, interpreter: PathBuf) {
        if let Ok(mut chosen) = self.interpreter.lock() {
            *chosen = Some(interpreter);
        }
    }

    fn note_what_changed_on_disk(&self, paths: impl IntoIterator<Item = PathBuf>) {
        if let Ok(mut changed) = self.changed_on_disk.lock() {
            changed.extend(paths);
        }
    }

    fn read_what_changed_on_disk(&self, database: &mut ProjectDatabase) {
        let changed = match self.changed_on_disk.lock() {
            Ok(mut changed) => std::mem::take(&mut *changed),
            Err(_) => return,
        };
        let mut events = Vec::with_capacity(changed.len());
        for path in changed {
            if is_an_environment(&path) {
                events.push(ChangeEvent::Rescan);
            }
            let Ok(path) = SystemPathBuf::from_path_buf(path) else {
                continue;
            };
            self.open.forget(&path);
            events.push(
                match ExistingPathKind::from_system(database.system(), &path) {
                    ExistingPathKind::File => ChangeEvent::Created {
                        path,
                        kind: CreatedKind::File,
                    },
                    ExistingPathKind::Directory => ChangeEvent::Created {
                        path,
                        kind: CreatedKind::Directory,
                    },
                    ExistingPathKind::Any => ChangeEvent::Deleted {
                        path,
                        kind: DeletedKind::Any,
                    },
                },
            );
        }
        if !events.is_empty() {
            database.apply_changes(&events);
        }
    }

    fn build(&self, interpreter: Option<&Path>) -> Option<ProjectDatabase> {
        let root = &self.root;
        let system = EditedSystem::new(root, self.open.clone());
        let mut metadata = match ProjectMetadata::discover(root, &system) {
            Ok(metadata) => metadata,
            Err(error) => {
                log::warn!("no Python project at {root}: {error}");
                return None;
            }
        };
        // An interpreter that is gone would leave the project without any
        // environment, where `ty` may still find one by itself.
        if let Some(interpreter) = interpreter
            .filter(|interpreter| interpreter.exists())
            .and_then(SystemPath::from_std_path)
        {
            // Below what the project's own configuration says, which is also
            // how `ty` ranks the interpreter another editor hands it.
            metadata.apply_fallback_options(Options {
                environment: Some(EnvironmentOptions {
                    python: Some(RelativePathBuf::python_extension(interpreter)),
                    ..EnvironmentOptions::default()
                }),
                ..Options::default()
            });
        }
        Some(ProjectDatabase::use_defaults(metadata, system))
    }

    /// Runs one query about the file at `path`, whose text in the editor is
    /// `text`, and returns nothing rather than propagating a panic.
    ///
    /// A query that falls over is one lookup that has no answer, and must not be
    /// the end of the editor the reader is working in.
    ///
    /// Blocking: it waits for the query before it, and the first one builds the
    /// database.
    pub(crate) fn ask<Answer>(
        &self,
        path: &SystemPath,
        text: &str,
        question: impl FnOnce(&ProjectDatabase, File) -> Option<Answer>,
    ) -> Option<Answer> {
        let mut built = self.database.lock().ok()?;
        let interpreter = self.interpreter.lock().ok()?.clone();
        if built
            .as_ref()
            .is_none_or(|built| built.with_interpreter != interpreter)
        {
            // Dropped before the next is built, so that there are never two.
            *built = None;
            *built = Some(Built {
                database: self.build(interpreter.as_deref())?,
                with_interpreter: interpreter,
            });
        }
        let database = &mut built.as_mut()?.database;
        self.read_what_changed_on_disk(database);

        // `ty` knows a stub by its place in the binary. The copy a reader was
        // sent to would be a second module of the same name.
        let stub = bundled_stubs::stub_at(&self.stubs, path.as_std_path());
        if stub.is_none() && self.open.record(path, text.to_string()) {
            File::sync_path(&mut *database, path);
        }
        let database = &*database;

        std::panic::catch_unwind(AssertUnwindSafe(|| {
            let file = match &stub {
                Some(stub) => vendored_path_to_file(database, stub),
                None => system_path_to_file(database, path),
            }
            .ok()?;
            question(database, file)
        }))
        .ok()
        .flatten()
    }
}

/// Whether a change at `path` can change an answer about Python: a module, what
/// configures the project, or a directory that came or went as a whole.
fn matters_to_python(path: &Path, change: &PathChange) -> bool {
    if matches!(change, PathChange::Loaded) {
        return false;
    }
    if is_an_environment(path)
        || matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("pyproject.toml" | "ty.toml")
        )
    {
        return true;
    }
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) => matches!(extension, "py" | "pyi"),
        None => matches!(change, PathChange::Added | PathChange::Removed),
    }
}

fn is_an_environment(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".venv" | "pyvenv.cfg")
    )
}

impl InProcessHover for TypesFromTy {
    fn hover(
        &self,
        context: &InProcessHoverContext,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<Option<Vec<Hover>>> {
        let Some((project, asked)) = self.asked(&context.worktree_roots, buffer, position, cx)
        else {
            return Task::ready(None);
        };
        let snapshot = buffer.read(cx).snapshot();

        cx.background_spawn(async move {
            let said = answer(&project, &asked)?;
            let at = snapshot.anchor_before(usize::from(said.about.start()))
                ..snapshot.anchor_after(usize::from(said.about.end()));
            Some(vec![Hover {
                contents: vec![HoverBlock {
                    text: said.markdown,
                    kind: HoverBlockKind::Markdown,
                }],
                range: Some(at),
                language: None,
            }])
        })
    }
}

/// Everything an answer needs that can only be read on the foreground thread.
pub(crate) struct Asked {
    pub(crate) path: SystemPathBuf,
    pub(crate) text: String,
    pub(crate) offset: TextSize,
}

/// What `ty` said, and the span of source it said it about.
struct Said {
    markdown: String,
    about: TextRange,
}

impl TypesFromTy {
    /// The project that answers about that buffer, and everything about the
    /// question that can only be read on the foreground thread.
    pub(crate) fn asked(
        &self,
        worktree_roots: &[PathBuf],
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &App,
    ) -> Option<(Arc<PythonProject>, Asked)> {
        let buffer = buffer.read(cx);
        let path = buffer.file()?.as_local()?.abs_path(cx);
        if !matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("py" | "pyi")
        ) {
            return None;
        }
        let project = self.project_for(&self.root_for(worktree_roots, &path)?)?;

        let snapshot = buffer.snapshot();
        let offset = snapshot.point_utf16_to_offset(position);
        let asked = Asked {
            path: SystemPathBuf::from_path_buf(path).ok()?,
            text: snapshot.text(),
            offset: TextSize::try_from(offset).ok()?,
        };
        Some((project, asked))
    }
}

/// Asks `ty` what the name under the cursor is, as Markdown.
fn answer(project: &PythonProject, asked: &Asked) -> Option<Said> {
    project.ask(&asked.path, &asked.text, |database, file| {
        let found = ty_ide::hover(database, database.program_file(file), asked.offset)?;
        // A hover whose range lands in another file cannot be turned into an
        // anchor in this buffer, and its offsets would silently point at the
        // wrong text if it were tried.
        if found.file_range().file() != file {
            return None;
        }
        let about = found.file_range().range();
        let markdown = found.display(database, MarkupKind::Markdown).to_string();
        (!markdown.trim().is_empty()).then_some(Said { markdown, about })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str =
        "def double(value: int) -> int:\n    return value * 2\n\n\nanswer = double(21)\n";

    /// Drives the same path a hover takes, without an editor in front of it.
    fn what_ty_says(source: &str, offset: usize) -> Option<Said> {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("asked.py");
        std::fs::write(&path, source).expect("a file to ask about");
        let project = PythonProject::discover(directory.path())?;
        answer(
            &project,
            &Asked {
                path: SystemPathBuf::from_path_buf(path).expect("a UTF-8 path"),
                text: source.to_string(),
                offset: TextSize::try_from(offset).expect("an offset that fits"),
            },
        )
    }

    /// Breaks loudly when the pinned `ty` stops answering the way this crate
    /// reads it -- whether by changing the signatures used above, which stops
    /// this compiling, or by changing what an answer says, which stops these
    /// assertions. A rev bump that survives both is safe to take.
    #[test]
    fn ty_says_what_a_name_is() {
        let at = SOURCE.rfind("answer").expect("the assignment");
        let said = what_ty_says(SOURCE, at).expect("ty knows the type of `answer`");
        assert!(
            said.markdown.contains("int"),
            "`answer` should be an int, ty said: {}",
            said.markdown
        );
        assert_eq!(
            &SOURCE[usize::from(said.about.start())..usize::from(said.about.end())],
            "answer",
            "the answer should be about the name that was asked about"
        );

        let at = SOURCE.rfind("double").expect("the call");
        let said = what_ty_says(SOURCE, at).expect("ty knows what `double` is");
        assert!(
            said.markdown.contains("double") && said.markdown.contains("int"),
            "`double` should show its signature, ty said: {}",
            said.markdown
        );
    }

    /// The type has to follow the text of the buffer rather than what is on
    /// disk, which is what the overlay system exists for.
    #[test]
    fn ty_reads_the_buffer_rather_than_the_file() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("asked.py");
        std::fs::write(&path, "answer = 1\n").expect("a file to ask about");
        let project = PythonProject::discover(directory.path()).expect("a project");
        let said = answer(
            &project,
            &Asked {
                path: SystemPathBuf::from_path_buf(path).expect("a UTF-8 path"),
                text: "answer = 'one'\n".to_string(),
                offset: TextSize::new(0),
            },
        )
        .expect("ty knows the type of `answer`");
        assert!(
            said.markdown.contains("one"),
            "the unsaved text says `answer` is the string `one`, ty said: {}",
            said.markdown
        );
    }

    /// A place `ty` has nothing to say about must produce no card at all, so
    /// the index's own answer is what the reader gets instead of an empty one.
    #[test]
    fn silence_where_ty_knows_nothing() {
        assert!(what_ty_says("# just a comment\n", 4).is_none());
    }

    /// Reports what one project's database costs after answering hovers and
    /// completions across several modules that pull the standard library in,
    /// against the 293 MB a `pyright` server holds for the same job. Printed
    /// rather than asserted: the number is for a person to read, and a
    /// threshold here would fail on an unrelated allocator change.
    #[test]
    fn resident_memory_after_reading_a_project() {
        let modules = [
            (
                "shapes.py",
                "import dataclasses\n\n\n@dataclasses.dataclass\nclass Point:\n    x: int\n    y: float\n",
            ),
            (
                "loading.py",
                "import json\nimport pathlib\n\n\ndef read(path: pathlib.Path) -> dict:\n    return json.loads(path.read_text())\n",
            ),
            (
                "waiting.py",
                "import asyncio\nimport typing\n\n\nasync def gather(items: typing.Sequence[int]) -> list[int]:\n    await asyncio.sleep(0)\n    return sorted(items)\n",
            ),
            (
                "main.py",
                "import loading\nimport pathlib\nimport shapes\n\n\nplace = shapes.Point(1, 2.0)\nsettings = loading.read(pathlib.Path(\"settings.json\"))\n",
            ),
        ];
        let directory = tempfile::tempdir().expect("a temporary directory");
        for (name, source) in modules {
            std::fs::write(directory.path().join(name), source).expect("a module");
        }
        let before = resident_bytes();
        let project = PythonProject::discover(directory.path()).expect("a project");
        let asked_about = |name: &str, source: &str, offset: usize| Asked {
            path: SystemPathBuf::from_path_buf(directory.path().join(name)).expect("a UTF-8 path"),
            text: source.to_string(),
            offset: TextSize::try_from(offset).expect("an offset that fits"),
        };
        let mut answered = 0;
        for (name, source) in modules {
            for (offset, _) in source.char_indices() {
                if answer(&project, &asked_about(name, source, offset)).is_some() {
                    answered += 1;
                }
            }
        }
        let after_hovers = resident_bytes();

        // The completion side asks the same database for the members of every
        // expression a `.` follows, which is where a menu is actually offered:
        // once with nothing typed after the dot, and once with the whole
        // member name typed, which is the two ends of what a reader does.
        let mut offered = 0;
        for (name, source) in modules {
            for (dot, _) in source.match_indices('.') {
                let typed = source[dot + 1..]
                    .find(|character: char| !(character.is_alphanumeric() || character == '_'))
                    .unwrap_or(source.len() - dot - 1);
                for offset in [dot + 1, dot + 1 + typed] {
                    offered += crate::type_completions::offer(
                        &project,
                        &asked_about(name, source, offset),
                    )
                    .len();
                }
            }
        }
        let after_completions = resident_bytes();

        // The same database is then asked the three questions that resolve a
        // name rather than infer a type, at every offset inside a name -- which
        // is every place a reader could ask one of them from.
        let mut resolved = 0;
        for (name, source) in modules {
            for (offset, character) in source.char_indices() {
                if !(character.is_alphanumeric() || character == '_') {
                    continue;
                }
                let asked = asked_about(name, source, offset);
                for found in [
                    crate::name_semantics::definitions_of(&project, &asked),
                    crate::name_semantics::references_of(&project, &asked),
                    crate::name_semantics::rename_of(&project, &asked, "renamed"),
                ] {
                    resolved += found.map_or(0, |spans| spans.len());
                }
            }
        }
        let after = resident_bytes();
        assert!(answered > 0, "the measurement needs real answers");
        assert!(offered > 0, "the measurement needs real suggestions");
        assert!(resolved > 0, "the measurement needs real resolutions");
        println!(
            "resident memory over {} modules, {answered} hovers, {offered} suggestions and {resolved} resolved spans: {:.1} MB before, {:.1} MB after hovers, {:.1} MB after completions, {:.1} MB after definitions, references and renames, {:.1} MB for the database",
            modules.len(),
            before as f64 / 1e6,
            after_hovers as f64 / 1e6,
            after_completions as f64 / 1e6,
            after as f64 / 1e6,
            after.saturating_sub(before) as f64 / 1e6
        );
    }

    fn resident_bytes() -> u64 {
        let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
        let pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .and_then(|pages| pages.parse().ok())
            .unwrap_or_default();
        pages * 4096
    }
}
