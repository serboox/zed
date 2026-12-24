use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use editor::Editor;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task};
use language::{
    Anchor, Buffer, BufferEvent, BufferSnapshot, Diagnostic, DiagnosticEntry, DiagnosticSet,
    DiagnosticSeverity, DiagnosticSourceKind, LanguageServerId, PointUtf16, ToPointUtf16 as _,
    text_diff,
};
use lsp::CodeActionKind;
use project::{
    CodeAction, InProcessCodeActionContext, InProcessCodeActions, LspAction,
    register_in_process_code_actions,
};
use semantic_index::dependencies::LookedFor;
use semantic_index::go_packages;
use semantic_index::meaning::{Meaning, Meant};
use semantic_index::receivers::{ParsedText, Surroundings};
use semantic_index::symbols::Symbols;
use semantic_index::unknown_names::is_a_script;
use semantic_index::unused_names::{self, Doubt, Edit, Unused, UnusedName, without_imports};
use util::ResultExt as _;

use crate::missing_imports::{LookingForImports, as_a_workspace_edit, index_over};
use crate::{State, directory_of};

/// The id the marks and the actions are filed under. There is no server behind it.
const UNUSED_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1024);

/// How long a text is left alone before it is looked through.
const QUIET_FOR: Duration = Duration::from_millis(500);

/// Fades the imports and the variables that nothing in their file uses, and offers to take
/// them out, with no language server and before the file is saved.
pub fn init(cx: &mut App) {
    register_in_process_code_actions(Arc::new(WhatIsNotUsed), cx);
    cx.observe_new(|editor: &mut Editor, _, cx| watch(editor, cx))
        .detach();
}

#[derive(Debug, Clone, PartialEq)]
struct Mark {
    place: Range<Anchor>,
    message: String,
}

#[derive(Default)]
struct Marks {
    looking: Option<Task<()>>,
    found: Vec<Mark>,
    shown: Vec<Mark>,
    was_the_index_ready: bool,
}

fn watch(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(buffer) = editor
        .buffer()
        .read(cx)
        .as_singleton()
        .filter(|_| editor.mode().is_full())
    else {
        return;
    };
    let marks = Rc::new(RefCell::new(Marks::default()));
    let look = {
        let buffer = buffer.downgrade();
        let marks = marks.clone();
        move |cx: &mut App| {
            let looking = cx.spawn({
                let (buffer, marks) = (buffer.clone(), Rc::downgrade(&marks));
                async move |cx| {
                    cx.background_executor().timer(QUIET_FOR).await;
                    if let (Some(buffer), Some(marks)) = (buffer.upgrade(), marks.upgrade()) {
                        mark_what_is_not_used(&buffer, &marks, cx).await;
                    }
                }
            });
            marks.borrow_mut().looking = Some(looking);
        }
    };
    look(cx);

    let worktree_id = buffer.read(cx).file().map(|file| file.worktree_id(cx));
    if let Some(index) = worktree_id.and_then(|worktree_id| index_over(worktree_id, cx)) {
        // What the index knows settles some of the doubts, so there is one more look once it
        // is there.
        let (look, marks) = (look.clone(), marks.clone());
        cx.observe(&index, move |_, index, cx| {
            let is_ready = matches!(index.read(cx).state, State::Ready { .. });
            if is_ready && !marks.borrow().was_the_index_ready {
                marks.borrow_mut().was_the_index_ready = true;
                look(cx);
            }
        })
        .detach();
    }
    cx.subscribe(&buffer, move |_, buffer, event, cx| match event {
        BufferEvent::Edited { .. } | BufferEvent::LanguageChanged(_) => look(cx),
        BufferEvent::DiagnosticsUpdated => show(&buffer, &marks, cx),
        _ => {}
    })
    .detach();
}

async fn mark_what_is_not_used(buffer: &Entity<Buffer>, marks: &RefCell<Marks>, cx: &mut AsyncApp) {
    let (snapshot, looking) = cx.update(|cx| {
        let looking = LookingForImports::for_buffer(buffer, cx).ok();
        (buffer.read(cx).snapshot(), looking)
    });
    let version = snapshot.version().clone();
    let found = match looking {
        None => Some(Vec::new()),
        Some(looking) => {
            marks.borrow_mut().was_the_index_ready |= looking.is_the_index_ready;
            cx.background_spawn(async move {
                let unused = looking.unused_in(&snapshot.text()).log_err().flatten()?;
                let marks = unused.into_iter().map(|unused| Mark {
                    place: snapshot.anchor_after(unused.written.start)
                        ..snapshot.anchor_before(unused.written.end),
                    message: told_of(&unused),
                });
                Some(marks.collect())
            })
            .await
        }
    };
    // Of a text that does not parse nothing new is known, and one that has changed is
    // looked at again.
    let Some(found) = found else {
        return;
    };
    cx.update(|cx| {
        if buffer.read(cx).version() == version {
            marks.borrow_mut().found = found;
            show(buffer, marks, cx);
        }
    });
}

fn told_of(unused: &UnusedName) -> String {
    match &unused.what {
        Unused::Import { .. } => format!("`{}` is imported and never used", unused.name),
        Unused::Variable { .. } => format!("`{}` is never read", unused.name),
    }
}

/// Shows the marks in the places that no compiler and no linter has said anything about.
fn show(buffer: &Entity<Buffer>, marks: &RefCell<Marks>, cx: &mut App) {
    let snapshot = buffer.read(cx).snapshot();
    let wanted: Vec<Mark> = marks
        .borrow()
        .found
        .iter()
        .filter(|mark| !is_told_of_by_another(&snapshot, mark.place.clone()))
        .cloned()
        .collect();
    if marks.borrow().shown == wanted {
        return;
    }
    let entries: Vec<_> = wanted
        .iter()
        .map(|mark| DiagnosticEntry {
            range: mark.place.start.to_point_utf16(&snapshot)
                ..mark.place.end.to_point_utf16(&snapshot),
            diagnostic: Diagnostic {
                severity: DiagnosticSeverity::HINT,
                message: mark.message.clone().into(),
                is_unnecessary: true,
                source_kind: DiagnosticSourceKind::Other,
                ..Default::default()
            },
            related_information: None,
        })
        .collect();
    marks.borrow_mut().shown = wanted;
    let entries = DiagnosticSet::new(entries, &snapshot);
    buffer.update(cx, |buffer, cx| {
        buffer.update_diagnostics(UNUSED_SERVER_ID, entries, cx);
    });
}

fn is_told_of_by_another<T: Clone + language::ToOffset + 'static>(
    snapshot: &BufferSnapshot,
    place: Range<T>,
) -> bool {
    snapshot
        .diagnostic_entries_in_range_with_server_id(place, false)
        .any(|(server_id, _)| server_id != UNUSED_SERVER_ID)
}

struct WhatIsNotUsed;

impl InProcessCodeActions for WhatIsNotUsed {
    fn server_id(&self) -> LanguageServerId {
        UNUSED_SERVER_ID
    }

    fn code_actions(
        &self,
        _context: &InProcessCodeActionContext,
        buffer: &Entity<Buffer>,
        range: Range<PointUtf16>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        let snapshot = buffer.read(cx).snapshot();
        // Whatever is not used is marked, here or by a compiler.
        let is_marked = snapshot
            .diagnostic_entries_in_range(range.clone(), false)
            .next()
            .is_some();
        if !is_marked {
            return Task::ready(Vec::new());
        }
        let range =
            snapshot.point_utf16_to_offset(range.start)..snapshot.point_utf16_to_offset(range.end);
        asked(buffer, cx, move |looking, snapshot, abs_path| {
            looking.removals_at(range, &snapshot, &abs_path)
        })
    }

    fn code_actions_of_kind(
        &self,
        kind: &CodeActionKind,
        buffer: &Entity<Buffer>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        if *kind != CodeActionKind::SOURCE_ORGANIZE_IMPORTS {
            return Task::ready(Vec::new());
        }
        asked(buffer, cx, |looking, snapshot, abs_path| {
            looking.with_its_imports_in_order(&snapshot, &abs_path)
        })
    }
}

fn asked(
    buffer: &Entity<Buffer>,
    cx: &mut App,
    answer: impl FnOnce(LookingForImports, BufferSnapshot, PathBuf) -> Result<Vec<CodeAction>>
    + Send
    + 'static,
) -> Task<Vec<CodeAction>> {
    let file = buffer.read(cx).file().and_then(|file| file.as_local());
    let Some(abs_path) = file.map(|file| file.abs_path(cx)) else {
        return Task::ready(Vec::new());
    };
    let Ok(looking) = LookingForImports::for_buffer(buffer, cx) else {
        return Task::ready(Vec::new());
    };
    let snapshot = buffer.read(cx).snapshot();
    cx.background_spawn(async move {
        answer(looking, snapshot, abs_path)
            .log_err()
            .unwrap_or_default()
    })
}

fn an_action<'a>(
    title: String,
    kind: CodeActionKind,
    place: Range<usize>,
    edits: impl IntoIterator<Item = (Range<usize>, &'a str)>,
    snapshot: &BufferSnapshot,
    abs_path: &Path,
) -> Option<CodeAction> {
    Some(CodeAction {
        server_id: UNUSED_SERVER_ID,
        range: snapshot.anchor_before(place.start)..snapshot.anchor_after(place.end),
        lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
            title,
            kind: Some(kind),
            edit: Some(as_a_workspace_edit(edits, snapshot, abs_path)?),
            ..Default::default()
        })),
        resolved: true,
    })
}

fn as_written(edits: &[Edit]) -> impl Iterator<Item = (Range<usize>, &str)> {
    edits
        .iter()
        .map(|(range, instead)| (range.clone(), instead.as_str()))
}

impl LookingForImports {
    /// The names that `text` binds and does not use, but for those that something outside
    /// of it may explain. `None` for a text that does not parse.
    fn unused_in(&self, text: &str) -> Result<Option<Vec<UnusedName>>> {
        let Some(unused) = unused_names::in_text(&self.language, &self.path, text)? else {
            return Ok(None);
        };
        let is_doubtful =
            |unused: &UnusedName| matches!(&unused.what, Unused::Import { doubt: Some(_), .. });
        if !unused.iter().any(is_doubtful) {
            return Ok(Some(unused));
        }
        let surroundings = Surroundings::new(
            &self.root,
            Some((self.path.as_str(), text)),
            self.go_modules.as_deref(),
        );
        let parsed = match self.language.as_str() {
            "rust" => ParsedText::read(&self.language, text.to_string())?,
            _ => None,
        };
        let store = Symbols::open_for_reading(&self.kept_at)?;
        store.in_one_reading(|store| {
            let meaning = parsed
                .as_ref()
                .map(|parsed| Meaning::new(store, &surroundings, &self.path, parsed));
            let mut settled = Vec::with_capacity(unused.len());
            for unused in unused {
                let is_sure = match &unused.what {
                    Unused::Import {
                        means,
                        doubt: Some(Doubt::MayBeCalled(names)),
                        ..
                    } => self.is_called_none_of(names, means, store)?,
                    Unused::Import {
                        thing_at,
                        doubt: Some(Doubt::MayBeATrait),
                        ..
                    } => match &meaning {
                        Some(meaning) => self.is_no_trait(meaning.of(*thing_at)?),
                        None => false,
                    },
                    _ => true,
                };
                if is_sure {
                    settled.push(unused);
                }
            }
            Ok(Some(settled))
        })
    }

    /// Whether the Go package at an import path is none of those a file names.
    fn is_called_none_of(
        &self,
        names: &[String],
        import_path: &str,
        store: &Symbols,
    ) -> Result<bool> {
        let mut others = Vec::new();
        for name in names {
            // A variable of the package is written in front of a dot like a package is.
            if !store.is_declared_in_directory(directory_of(&self.path), name)? {
                others.push(name);
            }
        }
        if others.is_empty() {
            return Ok(true);
        }
        let called = self.name_of_a_go_package(import_path);
        Ok(called.is_some_and(|called| !others.contains(&&called)))
    }

    fn name_of_a_go_package(&self, import_path: &str) -> Option<String> {
        let of_the_project = self
            .go_modules
            .as_ref()
            .and_then(|modules| modules.directory_of(import_path));
        if let Some(directory) = of_the_project {
            return package_said_in_a_directory(&self.root.join(directory));
        }
        // Every package of the library is called what its path ends with.
        if !import_path.split('/').next()?.contains('.') {
            return go_packages::package_name_of(import_path).map(str::to_string);
        }
        let found = self.dependencies.as_ref()?.find(
            &self.asker,
            &LookedFor::AllOfAGoPackage(import_path.to_string()),
        );
        package_said_in_a_directory(found.first()?.path.parent()?)
    }

    fn is_no_trait(&self, meant: Meant) -> bool {
        const A_TRAIT: &str = "trait_item";
        match meant {
            Meant::This(declared) => declared.kind != A_TRAIT,
            Meant::Outside { among, .. } => {
                self.dependencies.as_ref().is_some_and(|dependencies| {
                    let found = dependencies.find(&self.asker, &LookedFor::Name(among));
                    !found.is_empty() && found.iter().all(|one| one.definition.kind != A_TRAIT)
                })
            }
            Meant::CannotTell => false,
        }
    }

    fn removals_at(
        &self,
        range: Range<usize>,
        snapshot: &BufferSnapshot,
        abs_path: &Path,
    ) -> Result<Vec<CodeAction>> {
        let text = snapshot.text();
        let Some(unused) = self.unused_in(&text)? else {
            return Ok(Vec::new());
        };
        let is_an_import = |unused: &&UnusedName| matches!(unused.what, Unused::Import { .. });
        let imports: Vec<Range<usize>> = unused
            .iter()
            .filter(is_an_import)
            .map(|unused| unused.written.clone())
            .collect();
        // The checkers of these come with a way to take out what they tell of.
        let others_offer_it =
            matches!(self.language.as_str(), "python" | "rust") || is_a_script(&self.language);
        let mut offered = Vec::new();
        let mut last_import = None;
        for one in &unused {
            if one.written.start > range.end || range.start > one.written.end {
                continue;
            }
            let (title, edits) = match &one.what {
                Unused::Import { .. } => {
                    last_import = Some(one.written.clone());
                    let edits = without_imports(&self.language, &self.path, &text, |written| {
                        *written == one.written
                    })?;
                    (format!("Remove unused import `{}`", one.name), edits)
                }
                Unused::Variable {
                    without_it: Some(edits),
                } => (title_of(&one.name, edits), edits.clone()),
                Unused::Variable { without_it: None } => continue,
            };
            if others_offer_it && is_told_of_by_another(snapshot, one.written.clone()) {
                continue;
            }
            offered.extend(an_action(
                title,
                CodeActionKind::QUICKFIX,
                one.written.clone(),
                as_written(&edits),
                snapshot,
                abs_path,
            ));
        }
        if let Some(place) = last_import.filter(|_| imports.len() > 1) {
            let edits = without_imports(&self.language, &self.path, &text, |written| {
                imports.contains(written)
            })?;
            offered.extend(an_action(
                format!("Remove all {} unused imports", imports.len()),
                CodeActionKind::QUICKFIX,
                place,
                as_written(&edits),
                snapshot,
                abs_path,
            ));
        }
        Ok(offered)
    }

    /// Adds what a file lacks, where there is one place it can come from, and takes out what
    /// it does not use.
    fn with_its_imports_in_order(
        &self,
        snapshot: &BufferSnapshot,
        abs_path: &Path,
    ) -> Result<Vec<CodeAction>> {
        let before = snapshot.text();
        let mut after = match self.is_the_index_ready {
            true => self.all_added_to(&before)?.after,
            false => before.clone(),
        };
        let unused: Vec<Range<usize>> = self
            .unused_in(&after)?
            .unwrap_or_default()
            .into_iter()
            .filter(|unused| matches!(unused.what, Unused::Import { .. }))
            .map(|unused| unused.written)
            .collect();
        let edits = without_imports(&self.language, &self.path, &after, |written| {
            unused.contains(written)
        })?;
        for (range, instead) in edits.into_iter().rev() {
            after.replace_range(range, &instead);
        }
        let edits = text_diff(&before, &after);
        if edits.is_empty() {
            return Ok(Vec::new());
        }
        let edits = edits
            .iter()
            .map(|(range, instead)| (range.clone(), instead.as_ref()));
        let action = an_action(
            "Organize imports".to_string(),
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            0..0,
            edits,
            snapshot,
            abs_path,
        );
        Ok(action.into_iter().collect())
    }
}

fn title_of(name: &str, edits: &[Edit]) -> String {
    let instead = edits.iter().map(|(_, instead)| instead.as_str());
    match instead.into_iter().find(|instead| instead.starts_with('_')) {
        Some("_") => format!("Write `_` instead of unused `{name}`"),
        Some(kept) => format!("Rename unused `{name}` to `{kept}`"),
        None => format!("Remove unused `{name}`"),
    }
}

fn package_said_in_a_directory(directory: &Path) -> Option<String> {
    let entries = std::fs::read_dir(directory).log_err()?;
    entries
        .filter_map(|entry| Some(entry.log_err()?.path()))
        .filter(|path| {
            let name = path.to_string_lossy();
            name.ends_with(".go") && !name.ends_with("_test.go")
        })
        .find_map(|path| {
            let text = std::fs::read_to_string(path).log_err()?;
            // A program that is run by itself may lie beside the package.
            go_packages::package_said_in(&text)
                .filter(|package| *package != "main")
                .map(str::to_string)
        })
}

#[cfg(test)]
mod tests {
    use collections::HashSet;
    use editor::MultiBufferOffset;
    use editor::actions::OrganizeImports;
    use fs::FakeFs;
    use gpui::{Focusable as _, TestAppContext, VisualTestContext};
    use project::Project;
    use semantic_index::dependencies::{
        Dependencies, GoSources, JavaSources, RustSources, Toolchains,
    };
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, OpenOptions};

    use super::*;

    /// A file of a project in the window of an editor, on the disk that the index reads and
    /// on the one that the editor does.
    async fn opened(
        files: &[(&str, &str)],
        path: &str,
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Editor>, VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            super::init(cx);
        });
        let held = tempfile::tempdir().expect("a directory to put a project in");
        let root = held.path().join("work");
        for (path, contents) in files {
            let at = root.join(path);
            let directory = at.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("a directory for a project file");
            std::fs::write(&at, contents).expect("a project file on disk");
        }
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(&root, &root).await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        let nothing = Toolchains::at(
            GoSources::default(),
            RustSources::default(),
            JavaSources::default(),
            Vec::new(),
        );
        let kept_at = held.path().join("dependencies");
        index.update(cx, |index, _| {
            index.use_dependencies(Arc::new(Dependencies::new(kept_at, nothing)));
        });
        cx.run_until_parked();
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(root.join(path), OpenOptions::default(), window, cx)
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        after_a_while(&mut cx);
        (held, editor, cx)
    }

    fn after_a_while(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(QUIET_FOR * 2);
        cx.run_until_parked();
    }

    /// What is faded in the text of the editor, with what is told of it.
    fn faded(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Vec<(String, String)> {
        editor.update(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).as_singleton().expect("one file");
            let snapshot = buffer.read(cx).snapshot();
            snapshot
                .diagnostic_entries_in_range_with_server_id(0..snapshot.len(), false)
                .filter(|(server_id, _)| *server_id == UNUSED_SERVER_ID)
                .map(|(_, entry)| {
                    assert!(entry.diagnostic.is_unnecessary);
                    let text = snapshot.text_for_range(entry.range.clone()).collect();
                    (text, entry.diagnostic.message.to_string())
                })
                .collect()
        })
    }

    fn places(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Vec<String> {
        faded(editor, cx)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    fn put_the_cursor_behind(editor: &Entity<Editor>, text: &str, cx: &mut VisualTestContext) {
        editor.update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let at = editor.text(cx).find(text).expect("the text") + text.len();
            editor.change_selections(Default::default(), window, cx, |chosen| {
                chosen.select_ranges([MultiBufferOffset(at)..MultiBufferOffset(at)]);
            });
        });
        cx.run_until_parked();
    }

    async fn offered(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Vec<CodeAction> {
        let offering = editor.update(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).as_singleton().expect("one file");
            let snapshot = editor.display_snapshot(cx);
            let at = editor
                .selections
                .newest::<MultiBufferOffset>(&snapshot)
                .head()
                .0;
            editor
                .project()
                .expect("a project")
                .clone()
                .update(cx, |project, cx| {
                    project.code_actions(&buffer, at..at, None, cx)
                })
        });
        offering.await.expect("an answer").unwrap_or_default()
    }

    fn titles(offered: &[CodeAction]) -> HashSet<&str> {
        offered.iter().map(|one| one.lsp_action.title()).collect()
    }

    const GO: &[(&str, &str)] = &[
        ("go.mod", "module example.com/shop\n\ngo 1.24\n"),
        ("odd/directory/named.go", "package named\n\nfunc New() {}\n"),
        ("other/other.go", "package other\n\nfunc New() {}\n"),
        ("till/state.go", "package till\n\nvar drawer = 1\n"),
        (
            "till/till.go",
            "package till\n\nimport (\n\t\"os\"\n\t\"example.com/shop/odd/directory\"\n\t\"example.com/shop/other\"\n\t\"example.com/away/kept\"\n)\n\nfunc open() {\n\twidth := 1\n\tnamed.New(drawer.at)\n}\n",
        ),
        (
            "till/sure.go",
            "package till\n\nimport \"example.com/away/kept\"\n\nfunc shut() { drawer.shut() }\n",
        ),
    ];

    #[gpui::test]
    async fn what_a_go_file_does_not_use_is_faded(cx: &mut TestAppContext) {
        let (_held, editor, mut cx) = opened(GO, "till/till.go", cx).await;
        let cx = &mut cx;
        // The package at `odd/directory` calls itself `named`. What the one away from here is
        // called nobody can tell, and `named` could be it.
        assert_eq!(
            faded(&editor, cx),
            [
                (
                    "\"os\"".to_string(),
                    "`os` is imported and never used".to_string()
                ),
                (
                    "\"example.com/shop/other\"".to_string(),
                    "`other` is imported and never used".to_string()
                ),
                ("width".to_string(), "`width` is never read".to_string()),
            ]
        );

        put_the_cursor_behind(&editor, "width := 1", cx);
        cx.simulate_input("\n\tuse(width");
        after_a_while(cx);
        // The bracket is missing, so nothing new is known.
        assert_eq!(places(&editor, cx).len(), 3);
        cx.simulate_input(")");
        after_a_while(cx);
        assert_eq!(
            places(&editor, cx),
            ["\"os\"", "\"example.com/shop/other\""]
        );
    }

    #[gpui::test]
    async fn a_variable_of_the_package_is_not_an_import(cx: &mut TestAppContext) {
        let (_held, editor, mut cx) = opened(GO, "till/sure.go", cx).await;
        assert_eq!(places(&editor, &mut cx), ["\"example.com/away/kept\""]);
    }

    #[gpui::test]
    async fn a_trait_is_not_taken_for_unused(cx: &mut TestAppContext) {
        let files = [
            ("Cargo.toml", "[package]\nname = \"shop\"\n"),
            ("src/lib.rs", "pub mod shelf;\npub mod till;\n"),
            (
                "src/shelf.rs",
                "pub trait Sweeps {\n    fn sweep(&self) {}\n}\npub struct Shelf;\nimpl Sweeps for Shelf {}\npub fn open() -> Shelf { Shelf }\n",
            ),
            (
                "src/till.rs",
                "use crate::shelf::{Shelf, Sweeps, open};\nuse away::Kept;\n\npub fn run() {\n    open().sweep();\n}\n",
            ),
        ];
        let (_held, editor, mut cx) = opened(&files, "src/till.rs", cx).await;
        assert_eq!(places(&editor, &mut cx), ["Shelf"]);
    }

    #[gpui::test]
    async fn what_is_not_used_is_taken_out(cx: &mut TestAppContext) {
        let (_held, editor, mut cx) = opened(GO, "till/till.go", cx).await;
        let cx = &mut cx;
        put_the_cursor_behind(&editor, "\"o", cx);
        let actions = offered(&editor, cx).await;
        assert_eq!(
            titles(&actions),
            HashSet::from_iter(["Remove unused import `os`", "Remove all 2 unused imports"])
        );
        put_the_cursor_behind(&editor, "wid", cx);
        assert_eq!(
            titles(&offered(&editor, cx).await),
            HashSet::from_iter(["Remove unused `width`"])
        );
        put_the_cursor_behind(&editor, "named", cx);
        assert!(offered(&editor, cx).await.is_empty());

        let all = actions
            .into_iter()
            .find(|one| one.lsp_action.title().starts_with("Remove all"))
            .expect("it is offered");
        let applying = editor.update(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).as_singleton().expect("one file");
            editor
                .project()
                .expect("a project")
                .clone()
                .update(cx, |project, cx| {
                    project.apply_code_action(buffer, all, true, cx)
                })
        });
        applying.await.expect("it is applied");
        assert_eq!(
            editor.update(cx, |editor, cx| editor.text(cx)),
            "package till\n\nimport (\n\t\"example.com/shop/odd/directory\"\n\t\"example.com/away/kept\"\n)\n\nfunc open() {\n\twidth := 1\n\tnamed.New(drawer.at)\n}\n"
        );
    }

    #[gpui::test]
    async fn the_imports_are_organized_by_the_key_for_it(cx: &mut TestAppContext) {
        let files = [
            GO,
            &[(
                "till/new.go",
                "package till\n\nimport \"os\"\n\nfunc run() { other.New() }\n",
            )],
        ]
        .concat();
        let (_held, editor, mut cx) = opened(&files, "till/new.go", cx).await;
        let cx = &mut cx;
        put_the_cursor_behind(&editor, "func", cx);
        cx.dispatch_action(OrganizeImports);
        after_a_while(cx);
        assert_eq!(
            editor.update(cx, |editor, cx| editor.text(cx)),
            "package till\n\nimport \"example.com/shop/other\"\n\nfunc run() { other.New() }\n"
        );
        assert!(faded(&editor, cx).is_empty());
    }

    #[gpui::test]
    async fn a_place_that_a_compiler_tells_of_is_left_to_it(cx: &mut TestAppContext) {
        let (_held, editor, mut cx) = opened(GO, "till/till.go", cx).await;
        let cx = &mut cx;
        let compiler = LanguageServerId(7);
        let mut tell = |told: bool, cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).as_singleton().expect("one file");
                buffer.update(cx, |buffer, cx| {
                    let snapshot = buffer.snapshot();
                    let at = snapshot.text().find("width").expect("the variable");
                    let entries = told.then(|| DiagnosticEntry {
                        range: at.to_point_utf16(&snapshot)..(at + 5).to_point_utf16(&snapshot),
                        diagnostic: Diagnostic {
                            message: "declared and not used: width".into(),
                            ..Default::default()
                        },
                        related_information: None,
                    });
                    let entries = DiagnosticSet::new(entries, &snapshot);
                    buffer.update_diagnostics(compiler, entries, cx);
                });
            });
            cx.run_until_parked();
        };
        tell(true, cx);
        assert_eq!(
            places(&editor, cx),
            ["\"os\"", "\"example.com/shop/other\""]
        );
        // It says what is wrong, and this how to put it right.
        put_the_cursor_behind(&editor, "wid", cx);
        assert_eq!(
            titles(&offered(&editor, cx).await),
            HashSet::from_iter(["Remove unused `width`"])
        );
        tell(false, cx);
        assert_eq!(places(&editor, cx).len(), 3);
    }
}
