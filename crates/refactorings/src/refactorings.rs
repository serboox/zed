use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use editor::scroll::Autoscroll;
use editor::{Editor, SelectionEffects};
use fs::Fs;
use gpui::{App, AppContext as _, AsyncWindowContext, Context, Entity, Task, TaskExt as _, Window};
use language::{Buffer, BufferSnapshot, PointUtf16, ToOffset as _};
use project::{
    CodeAction, InProcessCodeActionContext, InProcessCodeActions, LspAction,
    register_in_process_code_actions,
};
use semantic_index::candidates::AskedFrom;
use symbol_index::SymbolIndex;
use util::ResultExt as _;
use workspace::Toast;
use workspace::notifications::NotificationId;
use zed_actions::refactorings::{ExtractFunction, ExtractVariable, InlineVariable};

use crate::rewrite::Rewrite;
use crate::syntax::SourceFile;

mod calls;
mod extract_function;
mod extract_variable;
mod inline_variable;
mod names;
mod naming;
mod postfix;
mod rewrite;
mod syntax;
mod types;
mod values;

#[cfg(test)]
mod tests;

const SERVER_ID: lsp::LanguageServerId = lsp::LanguageServerId(usize::MAX - 1101);

/// A longer text takes too long to read while somebody waits.
const LONGEST_TEXT: usize = 4 * 1024 * 1024;

/// The same for a text that is read again each time the cursor rests.
const LONGEST_TEXT_FOR_OFFERS: usize = 256 * 1024;

/// All that is offered is worked out within one function, so its length bounds the work.
const LONGEST_FUNCTION_FOR_OFFERS: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refactoring {
    ExtractVariable,
    InlineVariable,
    ExtractFunction,
}

impl Refactoring {
    fn title(self) -> &'static str {
        match self {
            Self::ExtractVariable => "Extract Variable",
            Self::InlineVariable => "Inline Variable",
            Self::ExtractFunction => "Extract Function",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::ExtractVariable => "refactorings::ExtractVariable",
            Self::InlineVariable => "refactorings::InlineVariable",
            Self::ExtractFunction => "refactorings::ExtractFunction",
        }
    }

    fn kind(self) -> lsp::CodeActionKind {
        match self {
            Self::ExtractVariable | Self::ExtractFunction => lsp::CodeActionKind::REFACTOR_EXTRACT,
            Self::InlineVariable => lsp::CodeActionKind::REFACTOR_INLINE,
        }
    }

    fn of(
        self,
        file: &SourceFile,
        selection: Range<usize>,
        wider: usize,
    ) -> Result<Rewrite, String> {
        match self {
            Self::ExtractVariable => extract_variable::extract_variable(file, selection, wider),
            Self::InlineVariable => inline_variable::inline_variable(file, selection),
            Self::ExtractFunction => extract_function::extract_function(file, selection),
        }
    }
}

pub fn init(cx: &mut App) {
    postfix::init(cx);
    cx.observe_new(|editor: &mut Editor, _window, cx: &mut Context<Editor>| {
        if !editor.mode().is_full() {
            return;
        }
        let last = Rc::new(RefCell::new(None));
        editor
            .register_action(cx.listener(move |editor, _: &ExtractVariable, window, cx| {
                extract_a_variable(editor, last.clone(), window, cx);
            }))
            .detach();
        editor
            .register_action(cx.listener(|editor, _: &InlineVariable, window, cx| {
                refactor(editor, Refactoring::InlineVariable, window, cx);
            }))
            .detach();
        editor
            .register_action(cx.listener(|editor, _: &ExtractFunction, window, cx| {
                refactor(editor, Refactoring::ExtractFunction, window, cx);
            }))
            .detach();
    })
    .detach();
    register_in_process_code_actions(Arc::new(OfferedForTheSelection), cx);
}

/// The language as the index names it, for the ones there are refactorings for.
fn grammar_of(snapshot: &BufferSnapshot) -> Option<&'static str> {
    Some(match snapshot.language()?.name().as_ref() {
        "C" => "c",
        "C++" => "cpp",
        "Go" => "go",
        "Java" => "java",
        "JavaScript" => "javascript",
        "Python" => "python",
        "Rust" => "rust",
        "TSX" => "tsx",
        "TypeScript" => "typescript",
        _ => return None,
    })
}

/// A text of an editor with the place in it that is asked about.
struct Asked {
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
    grammar: &'static str,
    indentation: String,
    selection: Range<usize>,
}

impl Asked {
    /// The newest selection, or why there is nothing to do with it.
    fn by(editor: &Editor, cx: &App) -> Result<Self, String> {
        let multi_buffer = editor.buffer().read(cx).snapshot(cx);
        let newest = editor.selections.newest_anchor();
        let nowhere = || "The cursor is not in the text of a file".to_string();
        let (start, snapshot) = multi_buffer
            .anchor_to_buffer_anchor(newest.start)
            .ok_or_else(nowhere)?;
        let (end, _) = multi_buffer
            .anchor_to_buffer_anchor(newest.end)
            .filter(|(end, _)| end.buffer_id == start.buffer_id)
            .ok_or("The selection goes over more than one file")?;
        let buffer = editor
            .buffer()
            .read(cx)
            .buffer(start.buffer_id)
            .ok_or_else(nowhere)?;
        if editor.read_only(cx) || buffer.read(cx).read_only() {
            return Err("This text cannot be changed".to_string());
        }
        let grammar = grammar_of(snapshot).ok_or_else(|| match snapshot.language() {
            Some(language) => format!("There are no refactorings for {}", language.name()),
            None => "There are no refactorings for a text of no language".to_string(),
        })?;
        if snapshot.len() > LONGEST_TEXT {
            return Err("This file is too long for refactorings".to_string());
        }
        Ok(Self {
            indentation: indentation_at(snapshot, start.to_offset(snapshot), cx),
            selection: start.to_offset(snapshot)..end.to_offset(snapshot),
            snapshot: snapshot.clone(),
            grammar,
            buffer,
        })
    }
}

fn indentation_at(snapshot: &BufferSnapshot, offset: usize, cx: &App) -> String {
    snapshot
        .language_indent_size_at(offset, cx)
        .chars()
        .collect()
}

fn worked_out(
    refactoring: Refactoring,
    grammar: &str,
    text: String,
    indentation: String,
    selection: Range<usize>,
    wider: usize,
) -> Result<Rewrite, String> {
    refactoring.of(&readable(grammar, text, indentation)?, selection, wider)
}

fn readable(grammar: &str, text: String, indentation: String) -> Result<SourceFile, String> {
    match SourceFile::read(grammar, text, indentation) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err("There are no refactorings for this language".to_string()),
        Err(error) => Err(format!("This file cannot be read: {error:#}")),
    }
}

/// The same with the texts of other files that declare what this one uses, and the names of what
/// is declared in none of them.
fn worked_out_with(
    others: &[Arc<str>],
    refactoring: Refactoring,
    grammar: &str,
    text: String,
    indentation: String,
    selection: Range<usize>,
) -> (Result<Rewrite, String>, Vec<String>) {
    let mut file = match readable(grammar, text, indentation) {
        Ok(file) => file,
        Err(why) => return (Err(why), Vec::new()),
    };
    file.others = others
        .iter()
        .filter_map(|other| {
            SourceFile::read(grammar, other.to_string(), String::new()).log_err()?
        })
        .collect();
    let rewrite = refactoring.of(&file, selection, 0);
    (rewrite, file.missed.take().into_iter().collect())
}

/// Where the project is asked for what a file only uses.
struct RestOfTheProject {
    index: Entity<SymbolIndex>,
    fs: Arc<dyn Fs>,
    grammar: &'static str,
    path: PathBuf,
    looked_for: HashSet<String>,
    read: HashSet<PathBuf>,
}

impl RestOfTheProject {
    fn around(editor: &Editor, asked: &Asked, cx: &App) -> Option<Self> {
        let project = editor.project()?;
        let path = asked.buffer.read(cx).file()?.as_local()?.abs_path(cx);
        Some(Self {
            index: symbol_index::of_project(project, cx)?,
            fs: project.read(cx).fs().clone(),
            grammar: asked.grammar,
            read: HashSet::from([path.clone()]),
            looked_for: HashSet::new(),
            path,
        })
    }

    /// The texts of the files that declare these names and were not read yet.
    async fn declaring(&mut self, names: Vec<String>, cx: &AsyncWindowContext) -> Vec<Arc<str>> {
        const MOST_NAMES: usize = 32;
        const MOST_FILES: usize = 12;
        const MOST_OF_ONE_NAME: usize = 4;
        const LONGEST: usize = 1024 * 1024;
        let names = names
            .into_iter()
            .filter(|name| self.looked_for.insert(name.clone()))
            .take(MOST_NAMES)
            .collect::<Vec<_>>();
        let (grammar, path) = (self.grammar, self.path.clone());
        let paths = self.index.read_with(cx, |index, _| {
            let relative = path.strip_prefix(index.root()).unwrap_or(&path);
            let asked = AskedFrom {
                path: &relative.to_string_lossy().replace('\\', "/"),
                row: 0,
                brought_in: &[],
                through_a_value: false,
            };
            let mut paths = Vec::new();
            for name in &names {
                match index.where_declared(grammar, name) {
                    Some((path, _)) => paths.push(path),
                    None => paths.extend(
                        index
                            .declarations_a_name_may_mean(grammar, name, asked)
                            .into_iter()
                            .take(MOST_OF_ONE_NAME)
                            .map(|(path, _)| path),
                    ),
                }
            }
            paths
        });
        let mut texts = Vec::new();
        for path in paths {
            // Another package of Go writes its own types without the qualifier they need here.
            let is_out_of_reach = grammar == "go" && path.parent() != self.path.parent();
            if is_out_of_reach || texts.len() >= MOST_FILES || !self.read.insert(path.clone()) {
                continue;
            }
            if let Some(text) = self.fs.load(&path).await.log_err()
                && text.len() <= LONGEST
            {
                texts.push(Arc::from(text));
            }
        }
        texts
    }
}

fn refactor(
    editor: &mut Editor,
    refactoring: Refactoring,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let asked = match Asked::by(editor, cx) {
        Ok(asked) => asked,
        Err(why) => return refuse(editor, refactoring, &why, cx),
    };
    let version = asked.snapshot.version().clone();
    let text = asked.snapshot.text();
    let mut rest = RestOfTheProject::around(editor, &asked, cx);
    cx.spawn_in(window, async move |editor, cx| {
        // A type may name another one that is declared elsewhere again.
        const MOST_ROUNDS: usize = 3;
        let mut others = Vec::new();
        let mut round = 0;
        let rewrite = loop {
            let (rewrite, missed) = cx
                .background_spawn({
                    let others: Vec<Arc<str>> = others.clone();
                    let text = text.clone();
                    let indentation = asked.indentation.clone();
                    let (grammar, selection) = (asked.grammar, asked.selection.clone());
                    async move {
                        worked_out_with(&others, refactoring, grammar, text, indentation, selection)
                    }
                })
                .await;
            round += 1;
            let found = match &mut rest {
                Some(rest) if round < MOST_ROUNDS => rest.declaring(missed, cx).await,
                _ => Vec::new(),
            };
            if found.is_empty() {
                break rewrite;
            }
            others.extend(found);
        };
        editor.update_in(cx, |editor, window, cx| {
            if asked.buffer.read(cx).has_edits_since(&version) {
                return;
            }
            match rewrite {
                Ok(rewrite) => {
                    apply(editor, &asked.buffer, rewrite, window, cx);
                }
                Err(why) => refuse(editor, refactoring, &why, cx),
            }
        })
    })
    .detach_and_log_err(cx);
}

/// What the last extraction of a variable by a mere cursor did. Asking again right away means a
/// larger expression.
struct LastExtraction {
    version: clock::Global,
    cursor: usize,
    wider: usize,
    /// The edits that bring back the text from before.
    way_back: Vec<(Range<usize>, String)>,
}

fn extract_a_variable(
    editor: &mut Editor,
    last: Rc<RefCell<Option<LastExtraction>>>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    const REFACTORING: Refactoring = Refactoring::ExtractVariable;
    let asked = match Asked::by(editor, cx) {
        Ok(asked) => asked,
        Err(why) => return refuse(editor, REFACTORING, &why, cx),
    };
    let version = asked.snapshot.version().clone();
    let mut text = asked.snapshot.text();
    let mut selection = asked.selection.clone();
    let mut wider = 0;
    let before = last
        .borrow_mut()
        .take()
        .filter(|last| last.version == version);
    if let Some(before) = &before {
        for (range, old) in before.way_back.iter().rev() {
            if text.is_char_boundary(range.start) && text.is_char_boundary(range.end) {
                text.replace_range(range.clone(), old);
            }
        }
        selection = before.cursor..before.cursor;
        wider = before.wider + 1;
    }
    let cursor = selection.is_empty().then_some(selection.start);
    let (grammar, indentation) = (asked.grammar, asked.indentation.clone());
    let rewrite = cx.background_spawn(async move {
        let rewrite = worked_out(
            REFACTORING,
            grammar,
            text.clone(),
            indentation,
            selection,
            wider,
        )?;
        let way_back = rewrite.way_back(&text);
        Ok::<_, String>((rewrite, way_back))
    });
    cx.spawn_in(window, async move |editor, cx| {
        let rewrite = rewrite.await;
        editor.update_in(cx, |editor, window, cx| {
            if asked.buffer.read(cx).has_edits_since(&version) {
                return;
            }
            let (rewrite, way_back) = match rewrite {
                Ok(rewrite) => rewrite,
                Err(why) => {
                    *last.borrow_mut() = before;
                    return refuse(editor, REFACTORING, &why, cx);
                }
            };
            if before.is_some() {
                editor.undo(&editor::actions::Undo, window, cx);
            }
            apply(editor, &asked.buffer, rewrite, window, cx);
            *last.borrow_mut() = cursor.map(|cursor| LastExtraction {
                version: asked.buffer.read(cx).version(),
                cursor,
                wider,
                way_back,
            });
        })
    })
    .detach_and_log_err(cx);
}

/// Makes the edits as one step to undo and selects the new name everywhere it stands.
fn apply(
    editor: &mut Editor,
    buffer: &Entity<Buffer>,
    rewrite: Rewrite,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let selections = rewrite.selections();
    let told = rewrite.told;
    // Neither what was typed before nor the new name typed after belongs to this step.
    editor.finalize_last_transaction(cx);
    editor.transact(window, cx, |editor, window, cx| {
        buffer.update(cx, |buffer, cx| {
            let edits = rewrite
                .edits
                .into_iter()
                .map(|edit| (edit.range, edit.text));
            buffer.edit(edits, None, cx);
        });
        let multi_buffer = editor.buffer().read(cx).snapshot(cx);
        let snapshot = buffer.read(cx).snapshot();
        let ranges = selections
            .into_iter()
            .filter_map(|range| {
                let start = snapshot.anchor_after(range.start);
                let end = match range.is_empty() {
                    true => start,
                    false => snapshot.anchor_before(range.end),
                };
                multi_buffer.buffer_anchor_range_to_anchor_range(start..end)
            })
            .collect::<Vec<_>>();
        if !ranges.is_empty() {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::newest()),
                window,
                cx,
                // The last one becomes the newest. Ranges of anchors would have to be in order.
                |selections| selections.select_ranges(ranges),
            );
        }
    });
    editor.finalize_last_transaction(cx);
    tell(editor, told, true, cx);
}

fn refuse(editor: &Editor, refactoring: Refactoring, why: &str, cx: &mut Context<Editor>) {
    let told = format!("{}: {why}", refactoring.title());
    tell(editor, Some(told), false, cx);
}

/// Shows a message, or takes away the last one that nobody needs any more.
fn tell(editor: &Editor, message: Option<String>, passes: bool, cx: &mut Context<Editor>) {
    struct AboutARefactoring;

    let Some(workspace) = editor.workspace() else {
        return;
    };
    let id = NotificationId::unique::<AboutARefactoring>();
    workspace.update(cx, |workspace, cx| match message {
        Some(message) => {
            let toast = Toast::new(id, message);
            workspace.show_toast(if passes { toast.autohide() } else { toast }, cx);
        }
        None => workspace.dismiss_toast(&id, cx),
    });
}

/// Offers what can be done with the selection among the code actions. Without a selection only
/// a variable under the cursor is worth a light, or every line would have one.
struct OfferedForTheSelection;

impl InProcessCodeActions for OfferedForTheSelection {
    fn server_id(&self) -> lsp::LanguageServerId {
        SERVER_ID
    }

    fn code_actions(
        &self,
        _context: &InProcessCodeActionContext,
        buffer: &Entity<Buffer>,
        range: Range<PointUtf16>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        let snapshot = buffer.read(cx).snapshot();
        let selection = range.start.to_offset(&snapshot)..range.end.to_offset(&snapshot);
        let is_in_a_word = |letter: Option<char>| {
            letter.is_some_and(|letter| letter.is_alphanumeric() || letter == '_')
        };
        let is_on_something = !selection.is_empty()
            || is_in_a_word(snapshot.chars_at(selection.start).next())
            || is_in_a_word(snapshot.reversed_chars_at(selection.start).next());
        let grammar = grammar_of(&snapshot)
            .filter(|_| is_on_something && snapshot.len() <= LONGEST_TEXT_FOR_OFFERS);
        let Some(grammar) = grammar else {
            return Task::ready(Vec::new());
        };
        let indentation = indentation_at(&snapshot, selection.start, cx);
        cx.background_spawn(async move {
            offered(grammar, &snapshot, indentation, selection)
                .log_err()
                .unwrap_or_default()
        })
    }
}

fn offered(
    grammar: &str,
    snapshot: &BufferSnapshot,
    indentation: String,
    selection: Range<usize>,
) -> Result<Vec<CodeAction>> {
    let file = SourceFile::read(grammar, snapshot.text(), indentation)?
        .context("a language without refactorings")?;
    let is_too_long = file.node_over(selection.clone()).is_some_and(|node| {
        file.whole_function_around(node).byte_range().len() > LONGEST_FUNCTION_FOR_OFFERS
    });
    if is_too_long {
        return Ok(Vec::new());
    }
    let asked = match selection.is_empty() {
        true => &[Refactoring::InlineVariable][..],
        false => &[
            Refactoring::ExtractVariable,
            Refactoring::ExtractFunction,
            Refactoring::InlineVariable,
        ][..],
    };
    Ok(asked
        .iter()
        .filter(|refactoring| refactoring.of(&file, selection.clone(), 0).is_ok())
        .map(|refactoring| CodeAction {
            server_id: SERVER_ID,
            range: snapshot.anchor_before(selection.start)..snapshot.anchor_after(selection.end),
            lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                title: refactoring.title().to_string(),
                kind: Some(refactoring.kind()),
                // The editor does it, and not the edits of the action: they would leave the new
                // name without its selections.
                command: Some(lsp::Command {
                    title: refactoring.title().to_string(),
                    command: refactoring.action().to_string(),
                    arguments: None,
                }),
                ..Default::default()
            })),
            resolved: true,
        })
        .collect())
}
