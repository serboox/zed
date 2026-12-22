use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use gpui::{App, AppContext as _, Entity, Task, WeakEntity, Window};
use language::{Buffer, BufferSnapshot, CodeLabel};
use lsp::CompletionContext;
use project::lsp_store::CompletionDocumentation;
use project::{
    Completion, CompletionIntent, CompletionSource, InProcessCompletions, InProcessProject,
};
use semantic_index::dependencies::{Asker, LookedFor, MemberAbroad};
use semantic_index::receivers::ParsedText;
use text::{PointUtf16, ToOffset as _};
use util::ResultExt as _;

use crate::index_semantics::{LONGEST_TEXT_READ_FOR_ITS_SCOPES, language_of, path_of};
use crate::the_import_line;

/// Offers the names the project itself declares, out of the index, so that a
/// reader with no language server running still completes what the project
/// contains.
pub fn init(cx: &mut App) {
    project::register_in_process_completions(Arc::new(ProjectSymbols), cx);
}

struct ProjectSymbols;

/// Below this a prefix says too little: two letters match thousands of names in
/// a project this size, and a menu of thousands is noise rather than help.
const SHORTEST_PREFIX_WORTH_ANSWERING: usize = 3;

/// How many names the index is asked for. More than a menu shows, so that the
/// ones reaching it are the best matches rather than the first found.
const MOST_THE_INDEX_IS_ASKED_FOR: usize = 100;

impl InProcessCompletions for ProjectSymbols {
    fn completions(
        &self,
        project: &InProcessProject,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        _context: &CompletionContext,
        cx: &mut App,
    ) -> Task<Result<Vec<Completion>>> {
        let nothing = || Task::ready(Ok(Vec::new()));
        let Some(index) = crate::of_project(&project.project, cx) else {
            return nothing();
        };
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (start, prefix) =
            word_before(&snapshot, offset).unwrap_or_else(|| (offset, String::new()));

        // After a selector only a member can be written, and where the type of
        // what it is selected from is known, only one of that type. Where it is
        // not, any name is offered, as anywhere else.
        let selected = members_written_at(index.read(cx), buffer, &snapshot, start, cx);
        if let Some(MembersWritten { here, abroad }) = selected {
            let range = snapshot.anchor_before(start)..snapshot.anchor_after(offset);
            let writing = Writing {
                buffer: buffer.downgrade(),
                root: index.read(cx).root().to_path_buf(),
                // A member is reached through its type and is not imported.
                written_in: None,
            };
            let offered = move |members| {
                let mut offered = completions_for(members, range, &writing);
                for completion in &mut offered {
                    // This is all there is to write here, so the words of the
                    // buffer add nothing to it.
                    completion.source = CompletionSource::Custom;
                }
                offered
            };
            let abroad = abroad.and_then(|(asker, member)| {
                Some((crate::dependencies_for(&index, cx)?, asker, member))
            });
            let Some((dependencies, asker, member)) = abroad else {
                return Task::ready(Ok(offered(here)));
            };
            return cx.spawn(async move |cx| {
                let found = cx
                    .background_spawn(async move {
                        dependencies.find(&asker, &LookedFor::Member(member))
                    })
                    .await;
                let mut members = here;
                members.extend(found.into_iter().map(|one| one.definition));
                Ok(offered(members))
            });
        }

        if prefix.chars().count() < SHORTEST_PREFIX_WORTH_ANSWERING {
            return nothing();
        }

        // A name declared in some other language is not one this file can write.
        let index = index.read(cx);
        let Some(language) = language_of(index, buffer, cx) else {
            return nothing();
        };
        let mut found = index.names_to_write(&language, &prefix, MOST_THE_INDEX_IS_ASKED_FOR);
        // What a class of Python holds has no import line that would bring it.
        if language == "python" && snapshot.reversed_chars_at(start).next() != Some('.') {
            found.retain(|one| one.owner.is_none());
        }
        let root = index.root().to_path_buf();
        let written_in = buffer
            .read(cx)
            .file()
            .map(|file| file.path().to_string().replace('\\', "/"));
        // The prefix itself is replaced, not appended to, so accepting the
        // suggestion leaves the name once rather than twice.
        let range = snapshot.anchor_before(start)..snapshot.anchor_after(offset);
        Task::ready(Ok(completions_for(
            found,
            range,
            &Writing {
                buffer: buffer.downgrade(),
                root,
                written_in,
            },
        )))
    }
}

/// The members that can be written at one place.
struct MembersWritten {
    here: Vec<crate::Definition>,
    /// Those of a type from outside the project, to be looked for.
    abroad: Option<(Asker, MemberAbroad)>,
}

/// Every member that can be written at `start`, or `None` where nothing is
/// selected from there or the type it is selected from is not known.
fn members_written_at(
    index: &crate::SymbolIndex,
    buffer: &Entity<Buffer>,
    snapshot: &BufferSnapshot,
    start: usize,
    cx: &App,
) -> Option<MembersWritten> {
    let mut before = snapshot.reversed_chars_at(start);
    let is_after_a_selector = match before.next()? {
        '.' => true,
        '>' => before.next() == Some('-'),
        ':' => before.next() == Some(':'),
        _ => false,
    };
    if !is_after_a_selector || snapshot.len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
        return None;
    }
    let language = language_of(index, buffer, cx)?;
    let text = as_if_a_member_were_written(&snapshot.text(), start)?;
    let text = ParsedText::read(&language, text).log_err()??;
    let path = path_of(buffer, cx)?;
    Some(MembersWritten {
        here: index.members_to_write(&path, &text, start)?,
        abroad: index
            .member_abroad(&path, &text, start, true)
            .map(|member| (index.asker(&path, &language), member)),
    })
}

/// The text with a whole member name at `start`, and with its statement ended
/// where the rest of the line is empty. Half a statement is read together with
/// the line below it, and what the selector follows is then lost.
fn as_if_a_member_were_written(text: &str, start: usize) -> Option<String> {
    const ANY_NAME: &str = "member";
    let (before, from) = text.split_at_checked(start)?;
    let written = from
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(from.len());
    let (_, after) = from.split_at_checked(written)?;
    let ends_the_line = after.lines().next().unwrap_or_default().trim().is_empty();
    let ending = if ends_the_line { ";" } else { "" };
    Some(format!("{before}{ANY_NAME}{ending}{after}"))
}

/// Where a name is being written, which is what decides whether its import can
/// be derived and where the line would go.
struct Writing {
    buffer: WeakEntity<Buffer>,
    /// The directory the index's relative paths are relative to.
    root: PathBuf,
    /// The file being typed into, relative to that root. `None` for a buffer
    /// that is not a file of the project, which no import can be derived for.
    written_in: Option<String>,
}

/// The import line, brought with the name when the name comes from somewhere
/// the file cannot see yet.
///
/// This runs once, on the completion the reader accepted, rather than on every
/// name the menu offers: working it out needs the manifest and the declaring
/// line off the disk, and a hundred candidates re-read on every keystroke is a
/// price the menu must not pay for a line only one of them will insert.
///
/// It runs after the name itself has been inserted, which is what the editor's
/// own order gives it, and is the more useful order: a name the reader was
/// typing into a `use` line, or into a declaration of their own, is already in
/// scope by the time this looks at the buffer.
fn bringing_the_import_line(
    definition: &crate::Definition,
    writing: &Writing,
) -> Option<Arc<dyn Send + Sync + Fn(CompletionIntent, &mut Window, &mut App) -> bool>> {
    let written_in = writing.written_in.clone()?;
    let root = writing.root.clone();
    let buffer = writing.buffer.clone();
    let definition = definition.clone();
    Some(Arc::new(move |intent, _window, cx| {
        // A composing reader has not settled on this name yet, and an import
        // for a name they are about to type past is a line they did not ask
        // for.
        if intent.is_compose() {
            return false;
        }
        let Some(buffer) = buffer.upgrade() else {
            return false;
        };
        buffer.update(cx, |buffer, cx| {
            let text = buffer.text();
            let Some(insertion) =
                the_import_line::needed_for(&root, &definition, &written_in, &text)
            else {
                return;
            };
            buffer.edit([(insertion.at..insertion.at, insertion.text)], None, cx);
        });
        false
    }))
}

/// The word being typed, ending at the cursor, and where it starts.
///
/// Only what is behind the cursor: a completion replaces what has been typed,
/// and taking the rest of the word as well would swallow the name a reader is
/// editing the front of.
fn word_before(snapshot: &BufferSnapshot, offset: usize) -> Option<(usize, String)> {
    let mut start = offset;
    for character in snapshot.reversed_chars_at(offset) {
        if !(character.is_alphanumeric() || character == '_') {
            break;
        }
        start -= character.len_utf8();
    }
    if start == offset {
        return None;
    }
    Some((start, snapshot.text_for_range(start..offset).collect()))
}

/// One entry per name rather than one per declaration: the menu is a list of
/// names to type, and the same name declared in four files is one thing to
/// type, not four lines that look identical.
fn completions_for(
    found: Vec<crate::Definition>,
    range: std::ops::Range<text::Anchor>,
    writing: &Writing,
) -> Vec<Completion> {
    let mut seen: collections::HashSet<String> = collections::HashSet::default();
    let mut completions = Vec::new();
    for definition in found {
        if !seen.insert(definition.name.clone()) {
            continue;
        }
        let name_len = definition.name.len();
        let label = format!("{}  {}", definition.name, definition.kind);
        completions.push(Completion {
            replace_range: range.clone(),
            new_text: definition.name.clone(),
            label: CodeLabel::filtered(label, name_len, None, Vec::new()),
            documentation: Some(CompletionDocumentation::MultiLineMarkdown(
                format!(
                    "`{}` · {}:{}",
                    definition.kind, definition.path, definition.line
                )
                .into(),
            )),
            source: CompletionSource::ProjectIndex,
            icon_path: None,
            icon_color: None,
            match_start: Some(range.start),
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: bringing_the_import_line(&definition, writing),
            group: None,
        });
    }
    completions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Definition;

    fn declared(name: &str, kind: &str, path: &str) -> Definition {
        Definition {
            path: path.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            line: 7,
            language: "rust".to_string(),
            standing: Default::default(),
            owner: None,
            signature: Default::default(),
        }
    }

    fn anywhere() -> std::ops::Range<text::Anchor> {
        let buffer = text::BufferId::new(1).expect("a buffer id");
        text::Anchor::min_for_buffer(buffer)..text::Anchor::max_for_buffer(buffer)
    }

    /// A buffer that is no file of any project, so that no import line is
    /// derived and these tests are about the menu alone.
    fn nowhere() -> Writing {
        Writing {
            buffer: WeakEntity::new_invalid(),
            root: PathBuf::new(),
            written_in: None,
        }
    }

    #[test]
    fn half_a_statement_is_read_as_a_whole_one() {
        for (written, read) in [
            ("held.\nnext()", "held.member;\nnext()"),
            ("held.sw  \nnext()", "held.member;  \nnext()"),
            ("held.sw(1)", "held.member(1)"),
            ("held.", "held.member;"),
        ] {
            assert_eq!(
                as_if_a_member_were_written(written, "held.".len()).as_deref(),
                Some(read)
            );
        }
        assert_eq!(as_if_a_member_were_written("held", 9), None);
    }

    #[test]
    fn a_name_declared_in_several_files_is_one_thing_to_type() {
        let completions = completions_for(
            vec![
                declared("read_one", "function_item", "src/one.rs"),
                declared("read_one", "function_item", "src/two.rs"),
                declared("read_two", "function_item", "src/two.rs"),
            ],
            anywhere(),
            &nowhere(),
        );
        let typed: Vec<&str> = completions
            .iter()
            .map(|completion| completion.new_text.as_str())
            .collect();
        assert_eq!(typed, vec!["read_one", "read_two"]);
    }

    #[test]
    fn what_is_typed_is_the_name_and_what_is_shown_says_what_it_is() {
        let completions = completions_for(
            vec![declared("Thing", "struct_item", "src/one.rs")],
            anywhere(),
            &nowhere(),
        );
        let only = completions.first().expect("one completion");
        assert_eq!(only.new_text, "Thing");
        assert!(
            only.label.text().starts_with("Thing"),
            "the name comes first in {:?}",
            only.label.text()
        );
        assert!(
            only.label.text().contains("struct_item"),
            "what it is is shown beside it in {:?}",
            only.label.text()
        );
    }
}
