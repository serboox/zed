use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use editor::actions::ImplementInterface;
use editor::{Editor, SelectionEffects};
use gpui::{
    Action as _, App, AppContext as _, Context, Entity, SharedString, Task, WeakEntity, Window,
};
use language::language_settings::LanguageSettings;
use language::{Buffer, BufferSnapshot, Point, PointUtf16, ToOffset as _, ToPoint as _};
use lsp::LanguageServerId;
use project::{
    CodeAction, InProcessCodeActionContext, InProcessCodeActions, LspAction,
    register_in_process_code_actions,
};
use semantic_index::dependencies::{Asker, Dependencies};
use semantic_index::go_packages::GoModules;
use semantic_index::implementing::{Change, GoChoice, Implementing, Lacking, Stubs};
use semantic_index::languages;
use semantic_index::receivers::{ParsedText, Surroundings};
use semantic_index::symbols::Symbols;
use util::ResultExt as _;
use workspace::notifications::{DetachAndPromptErr as _, NotificationId};
use workspace::{Toast, Workspace};

use crate::index_semantics::{LONGEST_TEXT_READ_FOR_ITS_SCOPES, language_of, path_of};
use crate::interface_picker::InterfacePicker;
use crate::{GlobalSymbolIndexes, State, SymbolIndex, the_import_line};

const SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1021);

pub(crate) fn init(cx: &mut App) {
    register_in_process_code_actions(Arc::new(OffersWhatIsMissing), cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(implement);
    })
    .detach();
}

/// The index of the project a buffer is of, found without a look at the project: that may
/// be the one asking.
fn index_of(buffer: &Entity<Buffer>, cx: &App) -> Option<Entity<SymbolIndex>> {
    let worktree_id = buffer.read(cx).file()?.worktree_id(cx);
    cx.try_global::<GlobalSymbolIndexes>()?
        .0
        .values()
        .map(|(index, _)| index)
        .find(|index| index.read(cx).worktree_id == Some(worktree_id))
        .cloned()
}

/// Why nothing can be said about a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotAsked {
    /// It is of no language whose interfaces are known here, or of no project.
    NotOfAKnownLanguage,
    NotReadYet,
    TooLong,
}

/// A question about one place of a file, with all it takes to answer it away from the
/// foreground thread: declarations are looked for in other files.
pub(crate) struct Asked {
    kept_at: PathBuf,
    go_modules: Option<Arc<GoModules>>,
    dependencies: Option<Arc<Dependencies>>,
    asker: Asker,
    snapshot: BufferSnapshot,
    at: usize,
    indentation: String,
}

impl Asked {
    pub(crate) fn about(
        buffer: &Entity<Buffer>,
        at: impl language::ToOffset,
        cx: &mut App,
    ) -> Result<Self, NotAsked> {
        let index = index_of(buffer, cx).ok_or(NotAsked::NotOfAKnownLanguage)?;
        let language = language_of(index.read(cx), buffer, cx)
            .filter(|language| matches!(language.as_str(), "go" | "java" | "rust"))
            .ok_or(NotAsked::NotOfAKnownLanguage)?;
        let path = path_of(buffer, cx).ok_or(NotAsked::NotOfAKnownLanguage)?;
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
            return Err(NotAsked::TooLong);
        }
        let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
        let indentation = match settings.hard_tabs {
            true => "\t".to_string(),
            false => " ".repeat(settings.tab_size.get() as usize),
        };
        let dependencies = crate::dependencies_for(&index, cx);
        let index = index.read(cx);
        if index.catalogue.is_none() {
            return Err(match index.state {
                State::NotBuilt | State::Building => NotAsked::NotReadYet,
                State::Ready { .. } | State::Failed { .. } => NotAsked::NotOfAKnownLanguage,
            });
        }
        Ok(Self {
            kept_at: index.kept_at.clone().ok_or(NotAsked::NotReadYet)?,
            go_modules: index.go_modules.clone(),
            dependencies,
            asker: index.asker(&path, &language),
            at: at.to_offset(&snapshot),
            snapshot,
            indentation,
        })
    }

    pub(crate) fn language(&self) -> &str {
        &self.asker.language
    }

    pub(crate) fn answered<Answer>(
        &self,
        question: impl FnOnce(&Implementing, usize) -> Result<Answer>,
    ) -> Result<Answer> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let text = ParsedText::read(&self.asker.language, self.snapshot.text())?
            .context("the members of this language are not known")?;
        store.in_one_reading(|store| {
            let surroundings = Surroundings::new(
                &self.asker.root,
                Some((self.asker.path.as_str(), text.text())),
                self.go_modules.as_deref(),
            );
            let implementing = Implementing::new(
                store,
                &surroundings,
                self.dependencies.as_deref(),
                &self.asker,
                &text,
                &self.indentation,
            );
            question(&implementing, self.at)
        })
    }

    /// Whether the tree the editor has speaks against there being anything to offer. It is
    /// asked wherever the cursor rests, and an answer reads the whole file again.
    fn may_have_an_answer(&self) -> bool {
        let point = self.at.to_point(&self.snapshot);
        let indentation = self.snapshot.indent_size_for_line(point.row).len;
        let at = match point.column < indentation {
            true => Point::new(point.row, indentation).to_offset(&self.snapshot),
            false => self.at,
        };
        let Some(node) = self.snapshot.syntax_ancestor(at..at) else {
            return true;
        };
        let mut around = Some(node);
        while let Some(node) = around {
            if matches!(
                node.kind(),
                "type_spec"
                    | "type_declaration"
                    | "class_declaration"
                    | "enum_declaration"
                    | "record_declaration"
                    | "object_creation_expression"
                    | "impl_item"
            ) {
                return true;
            }
            around = node.parent();
        }
        false
    }

    fn offered(&self) -> Result<Vec<CodeAction>> {
        if self.language() == "go" {
            let named =
                self.answered(|implementing, at| Ok(implementing.go_type_declared_at(at)))?;
            return Ok(named
                .map(|_| self.action("Implement Interface…".to_string(), None))
                .into_iter()
                .collect());
        }
        let Some(lacking) = self.answered(|implementing, at| implementing.lacking_at(at, None))?
        else {
            return Ok(Vec::new());
        };
        let of_each: Vec<(&str, usize)> = lacking
            .built_on
            .iter()
            .filter_map(|one| Some((one.name.as_str(), one.lacks.filter(|lacks| *lacks > 0)?)))
            .collect();
        let mut offered = Vec::new();
        if of_each.len() > 1 {
            let names: Vec<&str> = of_each.iter().map(|(name, _)| *name).collect();
            offered.push(self.action(title(lacking.count, &lacking, &names), None));
        }
        for (name, count) in of_each {
            offered.push(self.action(title(count, &lacking, &[name]), Some(name)));
        }
        Ok(offered)
    }

    fn action(&self, title: String, of: Option<&str>) -> CodeAction {
        let at = self.snapshot.anchor_before(self.at);
        CodeAction {
            server_id: SERVER_ID,
            range: at..at,
            lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                kind: Some(lsp::CodeActionKind::REFACTOR_REWRITE),
                command: Some(lsp::Command {
                    title: title.clone(),
                    command: ImplementInterface::name_for_type().to_string(),
                    arguments: Some(vec![serde_json::json!({ "of": of })]),
                }),
                title,
                ..Default::default()
            })),
            resolved: true,
        }
    }

    /// The members with what has to be imported for them.
    pub(crate) fn whole(&self, stubs: Stubs) -> Written {
        let mut growing = Growing {
            text: self.snapshot.text(),
            put_in: Vec::new(),
        };
        for import in &stubs.imports {
            let line = match self.language() {
                "go" => {
                    the_import_line::go_import(&growing.text, &import.path, import.alias.as_deref())
                        .map(|insertion| (insertion.at, insertion.text))
                }
                "java" => java_import(&growing.text, &import.path),
                _ => None,
            };
            if let Some((at, line)) = line {
                growing.put(at, &line);
            }
        }
        let (holds_it, first_body) = stubs.first_body;
        Written {
            snapshot: self.snapshot.clone(),
            first_body: (growing.put_in.len() + holds_it, first_body),
            changes: growing.put_in.into_iter().chain(stubs.changes).collect(),
        }
    }
}

fn title(count: usize, lacking: &Lacking, names: &[&str]) -> String {
    let what = match (lacking.are_methods, count) {
        (true, 1) => "method",
        (true, _) => "methods",
        (false, 1) => "member",
        (false, _) => "members",
    };
    format!("Implement {count} {what} of {}", listed(names))
}

/// `` `One`, `Two` and `Three` ``
fn listed(names: &[impl AsRef<str>]) -> String {
    let quoted: Vec<String> = names
        .iter()
        .map(|name| format!("`{}`", name.as_ref()))
        .collect();
    match quoted.split_last() {
        Some((last, before)) if !before.is_empty() => format!("{} and {last}", before.join(", ")),
        _ => quoted.concat(),
    }
}

/// A text that lines are put into one after another, each by what the text is by then, and
/// what that comes to for the text it was at first.
pub(crate) struct Growing {
    pub(crate) text: String,
    pub(crate) put_in: Vec<Change>,
}

impl Growing {
    pub(crate) fn put(&mut self, at: usize, line: &str) {
        self.text.insert_str(at, line);
        let mut grown = 0;
        let mut place = self.put_in.len();
        for (index, earlier) in self.put_in.iter_mut().enumerate() {
            let starts_at = earlier.range.start + grown;
            if at < starts_at {
                place = index;
                break;
            }
            if at <= starts_at + earlier.text.len() {
                earlier.text.insert_str(at - starts_at, line);
                return;
            }
            grown += earlier.text.len();
        }
        let at = at - grown;
        self.put_in.insert(
            place,
            Change {
                range: at..at,
                text: line.to_string(),
            },
        );
    }
}

/// The line that imports a type of Java and where it goes: among those there are, in their
/// order where they have one.
fn java_import(text: &str, path: &str) -> Option<(usize, String)> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&languages::grammar_parsing("java")?)
        .log_err()?;
    let tree = parser.parse(text, None)?;
    let after_the_line_of = |at: usize| {
        text.get(at..)
            .and_then(|rest| rest.find('\n'))
            .map_or(text.len(), |length| at + length + 1)
    };
    let mut imports: Vec<(Range<usize>, &str)> = Vec::new();
    let mut starts_at = 0;
    let root = tree.root_node();
    let mut cursor = root.walk();
    for part in root.named_children(&mut cursor) {
        match part.kind() {
            "package_declaration" => starts_at = after_the_line_of(part.end_byte()),
            "import_declaration" => {
                let written = text.get(part.byte_range())?;
                let imported = written.strip_prefix("import")?.trim_end_matches(';').trim();
                if !imported.starts_with("static ") {
                    imports.push((part.byte_range(), imported));
                }
            }
            _ => {}
        }
    }
    let line = format!("import {path};\n");
    let Some((last, _)) = imports.last() else {
        let blank = text.get(starts_at..)?;
        let blank = blank.len() - blank.trim_start_matches(['\n', ' ', '\t']).len();
        return Some((starts_at + blank, format!("{line}\n")));
    };
    let are_in_order = imports.is_sorted_by_key(|(_, imported)| *imported);
    let next = imports
        .iter()
        .find(|(_, imported)| are_in_order && *imported > path);
    Some(match next {
        Some((next, _)) => (next.start, line),
        None => (after_the_line_of(last.end), line),
    })
}

/// Members and imports, worked out for one version of a file.
pub(crate) struct Written {
    snapshot: BufferSnapshot,
    changes: Vec<Change>,
    first_body: (usize, Range<usize>),
}

impl Written {
    /// `first_body` is the number of the change that holds it, and where it is in that.
    pub(crate) fn new(
        snapshot: BufferSnapshot,
        changes: Vec<Change>,
        first_body: (usize, Range<usize>),
    ) -> Self {
        Self {
            snapshot,
            changes,
            first_body,
        }
    }

    /// Puts everything into the file as one step to undo, with the first body selected.
    pub(crate) fn put_into(
        &self,
        editor: &mut Editor,
        buffer: &Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        // Something may have been typed meanwhile.
        let now = buffer.read(cx).snapshot();
        let (mut put_in, mut taken_out) = (0, 0);
        let mut first_body = None;
        let mut edits = Vec::with_capacity(self.changes.len());
        for (at, change) in self.changes.iter().enumerate() {
            let start = self.snapshot.anchor_after(change.range.start);
            let end = match change.range.is_empty() {
                true => start,
                false => self.snapshot.anchor_before(change.range.end),
            };
            let range = start.to_offset(&now)..end.to_offset(&now);
            let (holds_it, body) = &self.first_body;
            if *holds_it == at {
                let starts_at = range.start + put_in - taken_out;
                first_body = Some(starts_at + body.start..starts_at + body.end);
            }
            put_in += change.text.len();
            taken_out += range.len();
            edits.push((range, change.text.clone()));
        }

        editor.finalize_last_transaction(cx);
        editor.transact(window, cx, |editor, window, cx| {
            buffer.update(cx, |buffer, cx| buffer.edit(edits, None, cx));
            let written = buffer.read(cx).snapshot();
            let shown = editor.buffer().read(cx).snapshot(cx);
            let selected = first_body.and_then(|body| {
                let start = shown.anchor_in_buffer(written.anchor_after(body.start))?;
                let end = shown.anchor_in_buffer(written.anchor_before(body.end))?;
                Some(start..end)
            });
            if let Some(selected) = selected {
                editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
                    selections.select_anchor_ranges([selected]);
                });
            }
        });
        editor.finalize_last_transaction(cx);
    }
}

/// Offers to write what a class or an `impl` lacks, and a list of interfaces where a type of
/// Go is declared, with no language server anywhere.
struct OffersWhatIsMissing;

impl InProcessCodeActions for OffersWhatIsMissing {
    fn server_id(&self) -> LanguageServerId {
        SERVER_ID
    }

    fn code_actions(
        &self,
        _context: &InProcessCodeActionContext,
        buffer: &Entity<Buffer>,
        range: Range<PointUtf16>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        match Asked::about(buffer, range.start, cx) {
            Ok(asked) if asked.may_have_an_answer() => {
                cx.background_spawn(async move { asked.offered().log_err().unwrap_or_default() })
            }
            _ => Task::ready(Vec::new()),
        }
    }
}

pub(crate) fn say(
    workspace: &mut Workspace,
    message: impl Into<SharedString>,
    cx: &mut Context<Workspace>,
) {
    let message: SharedString = message.into();
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<ImplementInterface>(),
            message.to_string(),
        )
        .autohide(),
        cx,
    );
}

fn implement(
    workspace: &mut Workspace,
    action: &ImplementInterface,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return;
    };
    let under_the_cursor = editor.update(cx, |editor, cx| {
        let head = editor.selections.newest_anchor().head();
        editor.buffer().read(cx).text_anchor_for_position(head, cx)
    });
    let Some((buffer, at)) = under_the_cursor else {
        return;
    };
    if editor.read(cx).read_only(cx) {
        return say(workspace, "This file is open only to be read.", cx);
    }
    let asked = match Asked::about(&buffer, at, cx) {
        Ok(asked) => asked,
        Err(why) => {
            let message = match why {
                NotAsked::NotOfAKnownLanguage => {
                    "Interfaces are implemented in files of Go, Java and Rust that belong to a \
                     project."
                }
                NotAsked::NotReadYet => {
                    "The names of the project are still being read. Try again in a moment."
                }
                NotAsked::TooLong => "This file is too long to look for what is missing in it.",
            };
            return say(workspace, message, cx);
        }
    };
    if asked.language() == "go" {
        return InterfacePicker::open(asked, editor, buffer, window, cx);
    }

    let of = action.of.clone();
    let is_rust = asked.language() == "rust";
    let looking = cx.background_spawn(async move {
        let lacking =
            asked.answered(|implementing, at| implementing.lacking_at(at, of.as_deref()))?;
        let Some(mut lacking) = lacking else {
            return Ok((None, None));
        };
        let written = lacking.stubs.take().map(|stubs| asked.whole(stubs));
        anyhow::Ok((Some(lacking), written))
    });
    let editor = editor.downgrade();
    cx.spawn_in(window, async move |workspace, cx| {
        let (lacking, written) = looking.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            let is_written = written.is_some();
            if let Some(written) = written {
                put_into(&editor, &buffer, &written, window, cx);
            }
            let message = match lacking {
                None if is_rust => Some(
                    "Put the cursor on an `impl` of a trait to write what it lacks.".to_string(),
                ),
                None => Some(
                    "Put the cursor on a class that implements or extends something to write \
                     what it lacks."
                        .to_string(),
                ),
                Some(lacking) => what_is_left_to_say(&lacking, is_written),
            };
            if let Some(message) = message {
                say(workspace, message, cx);
            }
        })
    })
    .detach_and_prompt_err("Failed to write what is missing", window, cx, |_, _, _| {
        None
    });
}

/// What the reader does not see from the text that was written, or was not.
fn what_is_left_to_say(lacking: &Lacking, is_written: bool) -> Option<String> {
    let names_where = |is_meant: &dyn Fn(Option<usize>) -> bool| -> Vec<&str> {
        lacking
            .built_on
            .iter()
            .filter(|one| is_meant(one.lacks))
            .map(|one| one.name.as_str())
            .collect()
    };
    let unknown = names_where(&|lacks| lacks.is_none());
    if !unknown.is_empty() {
        return Some(format!(
            "The declaration of {} was found neither in the project nor in the sources of what \
             it uses, so what is missing is not known.",
            listed(&unknown)
        ));
    }
    if is_written {
        return None;
    }
    Some(match lacking.count {
        0 => format!(
            "Nothing is missing: everything {} asks for is there.",
            listed(&names_where(&|_| true))
        ),
        _ => "The braces of the body are not closed yet, so there is no place for what is missing."
            .to_string(),
    })
}

pub(crate) fn put_into(
    editor: &WeakEntity<Editor>,
    buffer: &Entity<Buffer>,
    written: &Written,
    window: &mut Window,
    cx: &mut App,
) {
    editor
        .update(cx, |editor, cx| {
            written.put_into(editor, buffer, window, cx);
        })
        .log_err();
}

/// Writes the methods a type of Go lacks to be what was chosen.
pub(crate) fn implement_the_choice(
    named: String,
    choice: Arc<GoChoice>,
    (editor, buffer): (WeakEntity<Editor>, Entity<Buffer>),
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let name = match &choice.package {
        Some(package) => format!("{package}.{}", choice.name),
        None => choice.name.clone(),
    };
    let left_over = {
        let mut left_over = Vec::new();
        if !choice.taken.is_empty() {
            left_over.push(format!(
                "`{named}` has {} with other parameters or results than `{name}` asks for.",
                listed(&choice.taken)
            ));
        }
        if !choice.unknown.is_empty() {
            left_over.push(format!(
                "The declaration of {} was not found, so what more `{name}` asks for is not known.",
                listed(&choice.unknown)
            ));
        }
        left_over.join(" ")
    };
    if choice.missing.is_empty() {
        let message = match left_over.is_empty() {
            true => format!("Nothing is missing: `{named}` has every method of `{name}`."),
            false => left_over,
        };
        return say(workspace, message, cx);
    }
    let Ok(asked) = Asked::about(&buffer, 0, cx) else {
        return;
    };
    let writing = cx.background_spawn(async move {
        let stubs =
            asked.answered(|implementing, _| implementing.go_stubs(&named, &choice.missing))?;
        let stubs = stubs.with_context(|| format!("{named} is no longer declared in this file"))?;
        anyhow::Ok(asked.whole(stubs))
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let written = writing.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            put_into(&editor, &buffer, &written, window, cx);
            if !left_over.is_empty() {
                say(workspace, left_over, cx);
            }
        })
    })
    .detach_and_prompt_err(
        "Failed to implement the interface",
        window,
        cx,
        |_, _, _| None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use collections::HashSet;
    use editor::actions::{
        ConfirmCodeAction, ContextMenuNext, OpenContextMenu, ToggleCodeActions, Undo,
    };
    use editor::code_context_menus::CodeContextMenu;
    use editor::{CODE_ACTIONS_DEBOUNCE_TIMEOUT, MultiBufferOffset};
    use fs::{FakeFs, Fs as _};
    use gpui::{Focusable as _, KeyBinding, Modifiers, TestAppContext, VisualTestContext};
    use project::Project;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use semantic_index::dependencies::{GoSources, JavaSources, RustSources, Toolchains};
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, OpenOptions};

    struct Opened {
        _held: tempfile::TempDir,
        workspace: Entity<Workspace>,
        editor: Entity<Editor>,
    }

    fn language(name: &str) -> Arc<language::Language> {
        let (_, grammar) = grammars::native_grammars()
            .into_iter()
            .find(|(listed, _)| *listed == name)
            .expect("a grammar the editor ships");
        ::languages::language(name, grammar)
    }

    /// The file `opened` of a project in an editor of a window, with `text` in it and the
    /// cursor at the `|`. `files` are in `project`, and the library of Go in `goroot`.
    async fn an_editor_of(
        files: &[(&str, &str)],
        opened: &str,
        text: &str,
        is_trusted: bool,
        cx: &mut TestAppContext,
    ) -> (Opened, VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            trusted_worktrees::init(Default::default(), cx);
            editor::init(cx);
            super::init(cx);
            let in_the_menu = Some("Editor && showing_code_actions");
            cx.bind_keys([
                KeyBinding::new("ctrl-.", ToggleCodeActions::default(), Some("Editor")),
                KeyBinding::new("ctrl-i", ImplementInterface::default(), Some("Editor")),
                KeyBinding::new("ctrl-z", Undo, Some("Editor")),
                KeyBinding::new("enter", ConfirmCodeAction::default(), in_the_menu),
                KeyBinding::new("down", ContextMenuNext, in_the_menu),
                KeyBinding::new("enter", menu::Confirm, Some("Picker")),
            ]);
        });
        let held = tempfile::tempdir().expect("a directory");
        let fs = FakeFs::new(cx.executor());
        let saved = text.replacen('|', "", 1);
        let opened = format!("project/{opened}");
        for (name, contents) in files.iter().copied().chain([(&*opened, &*saved)]) {
            let path = held.path().join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(&path, contents).expect("a file on disk");
            fs.create_dir(directory).await.expect("the same directory");
            fs.insert_file(&path, contents.as_bytes().to_vec()).await;
        }
        let project = Project::test(fs, [held.path().join("project").as_path()], cx).await;
        project.read_with(cx, |project, _| {
            for name in ["go", "java", "rust"] {
                project.languages().add(language(name));
            }
        });
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        let toolchains = Toolchains::at(
            GoSources {
                root: Some(held.path().join("goroot")),
                module_cache: None,
            },
            RustSources::default(),
            JavaSources::default(),
            Vec::new(),
        );
        let dependencies = Dependencies::new(held.path().join("dependencies"), toolchains);
        index.update(cx, |index, _| {
            index.use_dependencies(Arc::new(dependencies));
        });
        cx.run_until_parked();
        if is_trusted {
            let worktree_id = index
                .read_with(cx, |index, _| index.worktree_id())
                .expect("the project has a directory");
            let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
            cx.update(|cx| {
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust is kept")
                    .update(cx, |trusted_worktrees, cx| {
                        trusted_worktrees.trust(
                            &worktree_store,
                            HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                            cx,
                        );
                    });
            });
        }

        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    held.path().join(&opened),
                    OpenOptions::default(),
                    window,
                    cx,
                )
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        cx.run_until_parked();
        let opened = Opened {
            _held: held,
            workspace,
            editor,
        };
        opened.go_to(text.find('|').expect("the cursor"), &mut cx);
        (opened, cx)
    }

    impl Opened {
        /// Puts the cursor somewhere and lets it rest there.
        fn go_to(&self, at: usize, cx: &mut VisualTestContext) {
            let at = MultiBufferOffset(at);
            self.editor.update_in(cx, |editor, window, cx| {
                window.focus(&editor.focus_handle(cx), cx);
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([at..at]);
                });
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
            cx.run_until_parked();
        }

        fn press(&self, keys: &str, cx: &mut VisualTestContext) {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
        }

        fn text(&self, cx: &VisualTestContext) -> String {
            self.editor.read_with(cx, |editor, cx| editor.text(cx))
        }

        fn selected(&self, cx: &mut VisualTestContext) -> String {
            self.editor.update(cx, |editor, cx| {
                let shown = editor.buffer().read(cx).snapshot(cx);
                let selected = editor.selections.newest_anchor().range();
                shown.text_for_range(selected).collect()
            })
        }

        /// What the menu of code actions has.
        fn offered(&self, cx: &VisualTestContext) -> Vec<String> {
            self.editor.read_with(cx, |editor, _| {
                let menu = editor.context_menu().borrow();
                let Some(CodeContextMenu::CodeActions(menu)) = menu.as_ref() else {
                    return Vec::new();
                };
                (0..)
                    .map_while(|at| menu.actions.get(at))
                    .map(|item| item.label())
                    .collect()
            })
        }

        fn is_choosing(&self, cx: &VisualTestContext) -> bool {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<InterfacePicker>(cx).is_some()
            })
        }

        /// The rows of the list: the name of each and what is told beside it.
        fn rows(&self, cx: &VisualTestContext) -> Vec<(String, String)> {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<InterfacePicker>(cx)
                    .expect("the list is open")
                    .read(cx)
                    .rows(cx)
            })
        }

        fn has_said_something(&self, cx: &VisualTestContext) -> bool {
            self.workspace.read_with(cx, |workspace, _| {
                workspace
                    .notification_ids()
                    .contains(&NotificationId::unique::<ImplementInterface>())
            })
        }
    }

    const JAVA: &[(&str, &str)] = &[
        (
            "project/src/shop/stock/Shelf.java",
            "package shop.stock;\n\nimport shop.books.Book;\n\n\
             public interface Shelf<T> extends Named {\n    T put(T one, Book book);\n\n    \
             default boolean isEmpty() {\n        return true;\n    }\n}\n",
        ),
        (
            "project/src/shop/stock/Named.java",
            "package shop.stock;\n\npublic interface Named {\n    String name();\n}\n",
        ),
        (
            "project/src/shop/books/Book.java",
            "package shop.books;\n\npublic class Book {}\n",
        ),
        (
            "project/src/shop/till/Sweeps.java",
            "package shop.till;\n\ninterface Sweeps {\n    void sweep();\n}\n",
        ),
    ];

    const TILL_IN_JAVA: &str = "\
package shop.till;

import shop.stock.Shelf;

public class Till| implements Shelf<String>, Sweeps {
  private int opened;
}
";

    #[gpui::test]
    async fn a_java_class_gets_the_methods_it_lacks_and_their_imports(cx: &mut TestAppContext) {
        let (opened, mut cx) =
            an_editor_of(JAVA, "src/shop/till/Till.java", TILL_IN_JAVA, true, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-.", cx);
        assert_eq!(
            opened.offered(cx),
            [
                "Implement 3 methods of `Shelf` and `Sweeps`",
                "Implement 2 methods of `Shelf`",
                "Implement 1 method of `Sweeps`",
            ]
        );
        opened.press("enter", cx);
        assert_eq!(
            opened.text(cx),
            "\
package shop.till;

import shop.books.Book;
import shop.stock.Shelf;

public class Till implements Shelf<String>, Sweeps {
  private int opened;

  @Override
  public String name() {
    throw new UnsupportedOperationException();
  }

  @Override
  public String put(String one, Book book) {
    throw new UnsupportedOperationException();
  }

  @Override
  public void sweep() {
    throw new UnsupportedOperationException();
  }
}
"
        );
        assert_eq!(
            opened.selected(cx),
            "throw new UnsupportedOperationException();"
        );
        assert!(!opened.has_said_something(cx));

        opened.press("ctrl-z", cx);
        assert_eq!(opened.text(cx), TILL_IN_JAVA.replacen('|', "", 1));
    }

    #[gpui::test]
    async fn one_interface_of_several_is_written_alone(cx: &mut TestAppContext) {
        let (opened, mut cx) =
            an_editor_of(JAVA, "src/shop/till/Till.java", TILL_IN_JAVA, true, cx).await;
        let cx = &mut cx;
        for key in ["ctrl-.", "down", "down", "enter"] {
            opened.press(key, cx);
        }
        assert_eq!(
            opened.text(cx),
            "\
package shop.till;

import shop.stock.Shelf;

public class Till implements Shelf<String>, Sweeps {
  private int opened;

  @Override
  public void sweep() {
    throw new UnsupportedOperationException();
  }
}
"
        );
    }

    #[gpui::test]
    async fn what_cannot_be_written_is_told(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(
            JAVA,
            "src/shop/till/Till.java",
            "package shop.till;\n\nclass Till| implements Sweeps {\n    \
             public void sweep() {}\n}\n\nclass Other implements Unknown {}\n",
            true,
            cx,
        )
        .await;
        let cx = &mut cx;
        let before = opened.text(cx);
        opened.press("ctrl-.", cx);
        assert_eq!(opened.offered(cx), Vec::<String>::new());

        let place_of = |on: &str| before.find(on).expect("it is written");
        for at in [
            place_of("Till"),
            place_of("Other"),
            place_of("\n\nclass Other") + 1,
        ] {
            opened.workspace.update(cx, |workspace, cx| {
                workspace.clear_all_notifications(cx);
            });
            opened.go_to(at, cx);
            opened.press("ctrl-i", cx);
            assert!(opened.has_said_something(cx), "at {at}");
            assert_eq!(opened.text(cx), before, "at {at}");
        }
    }

    #[test]
    fn a_message_names_what_it_is_about() {
        let lacking = |built_on: &[(&str, Option<usize>)], count: usize| Lacking {
            built_on: built_on
                .iter()
                .map(|(name, lacks)| semantic_index::implementing::BuiltOn {
                    name: name.to_string(),
                    lacks: *lacks,
                })
                .collect(),
            count,
            are_methods: count != 2,
            stubs: None,
        };
        for (built_on, is_written, expected) in [
            (vec![("Shelf", Some(1))], true, None),
            (
                vec![("Shelf", Some(0)), ("Named", Some(0))],
                false,
                Some("Nothing is missing: everything `Shelf` and `Named` asks for is there."),
            ),
            (
                vec![("Shelf", Some(1)), ("Named", None)],
                true,
                Some(
                    "The declaration of `Named` was found neither in the project nor in the \
                     sources of what it uses, so what is missing is not known.",
                ),
            ),
        ] {
            assert_eq!(
                what_is_left_to_say(&lacking(&built_on, 0), is_written).as_deref(),
                expected
            );
        }
        assert_eq!(
            title(1, &lacking(&[], 1), &["Shelf"]),
            "Implement 1 method of `Shelf`"
        );
        assert_eq!(
            title(2, &lacking(&[], 2), &["One", "Two", "Three"]),
            "Implement 2 members of `One`, `Two` and `Three`"
        );
    }

    #[gpui::test]
    async fn an_impl_of_a_trait_gets_the_members_it_lacks(cx: &mut TestAppContext) {
        const TILL: &str = "\
use crate::stock::Shelf;

pub struct Till;

impl| Shelf<u8> for Till {
    fn len(&self) -> usize {
        0
    }
}
";
        let (opened, mut cx) = an_editor_of(
            &[
                ("project/Cargo.toml", "[package]\nname = \"shop\"\n"),
                ("project/src/lib.rs", "pub mod stock;\npub mod till;\n"),
                (
                    "project/src/stock.rs",
                    "pub struct Book;\n\npub trait Shelf<T> {\n    type Slot;\n\n    \
                     fn put(&mut self, one: T, book: Book) -> Self::Slot;\n\n    \
                     fn len(&self) -> usize;\n\n    fn is_empty(&self) -> bool {\n        \
                     self.len() == 0\n    }\n}\n",
                ),
            ],
            "src/till.rs",
            TILL,
            true,
            cx,
        )
        .await;
        let cx = &mut cx;
        opened.press("ctrl-.", cx);
        assert_eq!(opened.offered(cx), ["Implement 2 members of `Shelf`"]);
        opened.press("enter", cx);
        assert_eq!(
            opened.text(cx),
            "\
use crate::stock::Shelf;

pub struct Till;

impl Shelf<u8> for Till {
    fn len(&self) -> usize {
        0
    }

    type Slot = ();

    fn put(&mut self, one: u8, book: crate::stock::Book) -> Self::Slot {
        todo!()
    }
}
"
        );
        assert_eq!(opened.selected(cx), "()");
        opened.press("ctrl-z", cx);
        assert_eq!(opened.text(cx), TILL.replacen('|', "", 1));
    }

    const GO: &[(&str, &str)] = &[
        ("project/go.mod", "module example.com/shop\n\ngo 1.24\n"),
        (
            "project/stock/shelf.go",
            "package stock\n\nimport \"time\"\n\ntype Book struct{}\n\ntype Slot struct{}\n\n\
             type Shelf interface {\n\tNamed\n\tPut(book Book, at time.Time) (*Slot, error)\n}\n\n\
             type Named interface{ Name() string }\n",
        ),
        (
            "goroot/src/io/io.go",
            "package io\n\ntype Closer interface{ Close() error }\n",
        ),
    ];

    const TILL_IN_GO: &str = "\
package till

import \"fmt\"

type Till struct{|}

func (till Till) Name() string { return fmt.Sprint(1) }

func other() {}
";

    #[gpui::test]
    async fn a_go_type_gets_the_methods_of_the_interface_that_is_chosen(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, true, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-i", cx);
        assert!(opened.is_choosing(cx));
        cx.simulate_input("shelf");
        opened.press("enter", cx);
        assert_eq!(
            opened.text(cx),
            "\
package till

import \"fmt\"
import \"example.com/shop/stock\"
import \"time\"

type Till struct{}

func (till Till) Name() string { return fmt.Sprint(1) }

func (till Till) Put(book stock.Book, at time.Time) (*stock.Slot, error) {
	panic(\"not implemented\")
}

func other() {}
"
        );
        assert_eq!(opened.selected(cx), "panic(\"not implemented\")");
        assert!(!opened.is_choosing(cx));
        opened.press("ctrl-z", cx);
        assert_eq!(opened.text(cx), TILL_IN_GO.replacen('|', "", 1));
    }

    fn rows(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(name, told)| (name.to_string(), told.to_string()))
            .collect()
    }

    #[gpui::test]
    async fn the_list_tells_what_is_missing_and_begins_with_the_project(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, true, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-i", cx);
        assert_eq!(
            opened.rows(cx),
            rows(&[
                ("stock.Shelf", "1 method missing"),
                ("stock.Named", "nothing missing"),
                ("io.Closer", "1 method missing"),
            ])
        );
        cx.simulate_input("NAMED");
        cx.run_until_parked();
        assert_eq!(opened.rows(cx), rows(&[("stock.Named", "nothing missing")]));
        opened.press("enter", cx);
        assert!(opened.has_said_something(cx), "there is nothing to write");
        assert_eq!(opened.text(cx), TILL_IN_GO.replacen('|', "", 1));
    }

    #[gpui::test]
    async fn a_click_on_an_interface_of_the_library_writes_it(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, true, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-i", cx);
        let row = cx
            .debug_bounds("IMPLEMENT-INTERFACE-2")
            .expect("the interface of the library is shown");
        cx.simulate_click(row.center(), Modifiers::none());
        cx.run_until_parked();
        let text = opened.text(cx);
        assert!(
            text.contains(
                "\n\nfunc (till Till) Close() error {\n\tpanic(\"not implemented\")\n}\n"
            ),
            "{text}"
        );
        assert!(!text.contains("\"io\""), "nothing of the package is named");
    }

    #[gpui::test]
    async fn only_the_project_is_read_until_it_is_trusted(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, false, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-i", cx);
        assert_eq!(
            opened.rows(cx),
            rows(&[
                ("stock.Shelf", "1 method missing"),
                ("stock.Named", "nothing missing"),
            ])
        );
    }

    #[gpui::test]
    async fn the_line_of_a_go_type_offers_the_list(cx: &mut TestAppContext) {
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, true, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-.", cx);
        assert_eq!(opened.offered(cx), ["Implement Interface…"]);
        opened.press("enter", cx);
        assert!(opened.is_choosing(cx));
    }

    #[gpui::test]
    async fn the_menu_on_the_name_of_a_go_type_opens_the_list(cx: &mut TestAppContext) {
        const ITEM: &str = "MENU_ITEM-Implement Interface…";
        let (opened, mut cx) = an_editor_of(GO, "till/till.go", TILL_IN_GO, true, cx).await;
        let cx = &mut cx;
        let text = opened.text(cx);
        let item_at = |on: &str, cx: &mut VisualTestContext| {
            opened.go_to(text.find(on).expect("it is written") + 1, cx);
            cx.dispatch_action(OpenContextMenu);
            cx.run_until_parked();
            cx.debug_bounds(ITEM)
        };
        assert!(item_at("other", cx).is_none());
        let item = item_at("Till struct", cx).expect("the item is in the menu");
        cx.simulate_click(item.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(opened.is_choosing(cx));
    }

    #[test]
    fn a_java_import_goes_where_the_others_are() {
        for (before, after) in [
            ("class A {}\n", "import b.C;\n\nclass A {}\n"),
            (
                "package a;\n\nclass A {}\n",
                "package a;\n\nimport b.C;\n\nclass A {}\n",
            ),
            (
                "package a;\n\nimport a.A;\nimport c.C;\nimport static d.D.d;\n\nclass A {}\n",
                "package a;\n\nimport a.A;\nimport b.C;\nimport c.C;\nimport static d.D.d;\n\n\
                 class A {}\n",
            ),
            (
                "import c.C;\nimport a.A;\n\nclass A {}\n",
                "import c.C;\nimport a.A;\nimport b.C;\n\nclass A {}\n",
            ),
        ] {
            let (at, line) = java_import(before, "b.C").expect("a place for it");
            let mut text = before.to_string();
            text.insert_str(at, &line);
            assert_eq!(text, after);
        }
    }

    #[test]
    fn lines_put_in_one_after_another_are_told_for_the_text_there_was() {
        let mut growing = Growing {
            text: "one\ntwo\nthree\n".to_string(),
            put_in: Vec::new(),
        };
        growing.put(4, "b\n");
        growing.put(6, "c\n");
        growing.put(4, "a\n");
        growing.put(14, "last\n");
        growing.put(0, "first\n");
        assert_eq!(growing.text, "first\none\na\nb\nc\ntwo\nlast\nthree\n");
        let told: Vec<(usize, &str)> = growing
            .put_in
            .iter()
            .map(|change| (change.range.start, change.text.as_str()))
            .collect();
        assert_eq!(told, [(0, "first\n"), (4, "a\nb\nc\n"), (8, "last\n")]);
    }
}
