use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use collections::HashSet;
use gpui::{App, AppContext as _, Entity, Task, WeakEntity, Window};
use language::{Bias, Buffer, BufferSnapshot, CodeLabel, Language};
use lsp::CompletionContext;
use project::lsp_store::CompletionDocumentation;
use project::{
    Completion, CompletionIntent, CompletionSource, InProcessCompletions, InProcessProject,
};
use semantic_index::dependencies::{Asker, LookedFor, MemberAbroad};
use semantic_index::go_packages;
use semantic_index::receivers::ParsedText;
use text::{PointUtf16, ToOffset as _};
use util::ResultExt as _;

use crate::index_semantics::{LONGEST_TEXT_READ_FOR_ITS_SCOPES, language_of, path_of};
use crate::the_import_line;
use crate::{LookingForGoPackages, kind_in_words};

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

        if is_in_sql(&snapshot, start) {
            return nothing();
        }

        // After a selector only a member can be written, and where the type of
        // what it is selected from is known, only one of that type. Where it is
        // not, any name is offered, as anywhere else.
        let after_a_selector = AfterASelector::at(index.read(cx), buffer, &snapshot, start, cx);
        let selected = after_a_selector
            .as_ref()
            .and_then(|written| members_written_at(index.read(cx), written, start));
        if let Some(MembersWritten { here, abroad }) = selected {
            let range = snapshot.anchor_before(start)..snapshot.anchor_after(offset);
            let writing = Writing {
                buffer: buffer.downgrade(),
                index: index.downgrade(),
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

        let names = NamesOfTheProject {
            index: index.clone(),
            buffer: buffer.clone(),
            snapshot,
            written: start..offset,
            prefix,
        };
        let go_packages = after_a_selector
            .filter(|written| written.language == "go")
            .and_then(|written| {
                let dependencies = crate::dependencies_for(&index, cx);
                index.read(cx).looking_for_go_packages(
                    &written.path,
                    written.text.text(),
                    written.text.qualifier_of(start)?,
                    dependencies,
                )
            });
        match go_packages {
            Some(go_packages) => offered_by_go_packages(go_packages, names, cx),
            None => Task::ready(Ok(names.offered(cx))),
        }
    }

    fn is_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        text: &str,
        cx: &App,
    ) -> bool {
        if !matches!(text, "." | ">" | ":") {
            return false;
        }
        let buffer = buffer.read(cx);
        let is_indexed = buffer.file().is_some_and(|file| {
            semantic_index::languages::claiming(&file.path().to_string()).is_some()
        });
        if !is_indexed {
            return false;
        }
        let snapshot = buffer.snapshot();
        let offset = position.to_offset(&snapshot);
        // Before the character that was typed, for the end of a line that is a comment is
        // no longer in it for whoever asks about that very place.
        let typed_at = offset.saturating_sub(text.len());
        let is_prose = snapshot
            .language_scope_at(typed_at)
            .is_some_and(|scope| matches!(scope.override_name(), Some("string" | "comment")));
        !is_prose && selects_a_member(&snapshot, offset)
    }
}

/// Whether what stands right before `offset` selects a member of something: a `.` that
/// is not the one of a number, a `->` or a `::`.
fn selects_a_member(snapshot: &BufferSnapshot, offset: usize) -> bool {
    let mut before = snapshot.reversed_chars_at(offset);
    match before.next() {
        Some('.') => {
            let word: Vec<char> = before
                .take_while(|character| character.is_alphanumeric() || *character == '_')
                .collect();
            !word.last().is_some_and(char::is_ascii_digit)
        }
        Some('>') => before.next() == Some('-'),
        Some(':') => before.next() == Some(':'),
        _ => false,
    }
}

/// Whether the word at `start` is written in SQL inside a string. The names of the code
/// around it have no place there.
fn is_in_sql(snapshot: &BufferSnapshot, start: usize) -> bool {
    let is_sql = |language: &Arc<Language>| language.name().as_ref() == "SQL";
    // The end of a string is no longer in it for whoever asks about that very place.
    let before = snapshot.clip_offset(start.saturating_sub(1), Bias::Left);
    !snapshot.language().is_some_and(is_sql)
        && [start, before]
            .into_iter()
            .any(|at| snapshot.language_at(at).is_some_and(is_sql))
}

/// The names of the project that begin like the one being written.
struct NamesOfTheProject {
    index: Entity<crate::SymbolIndex>,
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
    written: std::ops::Range<usize>,
    prefix: String,
}

impl NamesOfTheProject {
    /// The prefix itself is replaced, not appended to, so accepting the suggestion
    /// leaves the name once rather than twice.
    fn range(&self) -> std::ops::Range<text::Anchor> {
        self.snapshot.anchor_before(self.written.start)
            ..self.snapshot.anchor_after(self.written.end)
    }

    fn offered(&self, cx: &App) -> Vec<Completion> {
        if self.prefix.chars().count() < SHORTEST_PREFIX_WORTH_ANSWERING {
            return Vec::new();
        }
        // A name declared in some other language is not one this file can write.
        let index = self.index.read(cx);
        let Some(language) = language_of(index, &self.buffer, cx) else {
            return Vec::new();
        };
        let mut found = index.names_to_write(&language, &self.prefix, MOST_THE_INDEX_IS_ASKED_FOR);
        // What a class of Python holds has no import line that would bring it.
        let is_after_a_dot =
            self.snapshot.reversed_chars_at(self.written.start).next() == Some('.');
        if language == "python" && !is_after_a_dot {
            found.retain(|one| one.owner.is_none());
        }
        let writing = Writing {
            buffer: self.buffer.downgrade(),
            index: self.index.downgrade(),
            root: index.root().to_path_buf(),
            written_in: path_of(&self.buffer, cx),
        };
        completions_for(found, self.range(), &writing)
    }
}

/// What the packages a name may stand for let others use, or where it is the name of no
/// package, whatever `names` have.
fn offered_by_go_packages(
    looking: LookingForGoPackages,
    names: NamesOfTheProject,
    cx: &mut App,
) -> Task<Result<Vec<Completion>>> {
    let range = names.range();
    let writing = Writing {
        buffer: names.buffer.downgrade(),
        index: names.index.downgrade(),
        root: names.index.read(cx).root().to_path_buf(),
        // The name of the package is there already.
        written_in: None,
    };
    let offered = cx.background_spawn(async move {
        let Some(packages) = looking.found()? else {
            return anyhow::Ok(None);
        };
        let mut seen = HashSet::default();
        let mut offered = Vec::new();
        for package in packages {
            let confirm = (!package.is_imported).then(|| {
                bringing_a_go_package(&package.import_path, looking.qualifier(), &writing.buffer)
            });
            for mut completion in completions_for(package.offers, range.clone(), &writing) {
                if !seen.insert(completion.new_text.clone()) {
                    continue;
                }
                // This is all there is to write here, so the words of the buffer add
                // nothing to it.
                completion.source = CompletionSource::Custom;
                if confirm.is_some() {
                    // Which of several packages of one name this one would bring.
                    completion.label = CodeLabel::filtered(
                        format!("{}  {}", completion.new_text, package.import_path),
                        completion.new_text.len(),
                        None,
                        Vec::new(),
                    );
                    completion.confirm = confirm.clone();
                }
                offered.push(completion);
            }
        }
        Ok(Some(offered))
    });
    cx.spawn(async move |cx| {
        Ok(match offered.await? {
            Some(offered) => offered,
            None => cx.update(|cx| names.offered(cx)),
        })
    })
}

/// The import of a package whose name was written before anything imported it.
fn bringing_a_go_package(
    import_path: &str,
    written: &str,
    buffer: &WeakEntity<Buffer>,
) -> OnConfirm {
    // Under the name that is written, where the path does not say it.
    let alias =
        (go_packages::package_name_of(import_path) != Some(written)).then(|| written.to_string());
    let import_path = import_path.to_string();
    let buffer = buffer.clone();
    Arc::new(move |intent, _window, cx| {
        if !intent.is_compose()
            && let Some(buffer) = buffer.upgrade()
        {
            buffer.update(cx, |buffer, cx| {
                let insertion =
                    the_import_line::go_import(&buffer.text(), &import_path, alias.as_deref());
                buffer.edit(
                    insertion.map(|insertion| (insertion.at..insertion.at, insertion.text)),
                    None,
                    cx,
                );
            });
        }
        false
    })
}

/// The text around a name that follows a selector, read as if the name were whole.
struct AfterASelector {
    path: String,
    language: String,
    text: ParsedText,
}

impl AfterASelector {
    fn at(
        index: &crate::SymbolIndex,
        buffer: &Entity<Buffer>,
        snapshot: &BufferSnapshot,
        start: usize,
        cx: &App,
    ) -> Option<Self> {
        if !selects_a_member(snapshot, start) || snapshot.len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
            return None;
        }
        let language = language_of(index, buffer, cx)?;
        let text = as_if_a_member_were_written(&snapshot.text(), start)?;
        Some(Self {
            path: path_of(buffer, cx)?,
            text: ParsedText::read(&language, text).log_err()??,
            language,
        })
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
    written: &AfterASelector,
    start: usize,
) -> Option<MembersWritten> {
    let AfterASelector {
        path,
        language,
        text,
    } = written;
    Some(MembersWritten {
        here: index.members_to_write(path, text, start)?,
        abroad: index
            .member_abroad(path, text, start, true)
            .map(|member| (index.asker(path, language), member)),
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

type OnConfirm = Arc<dyn Send + Sync + Fn(CompletionIntent, &mut Window, &mut App) -> bool>;

/// Where a name is being written, which is what decides whether its import can
/// be derived and where the line would go.
struct Writing {
    buffer: WeakEntity<Buffer>,
    index: WeakEntity<crate::SymbolIndex>,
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
    written_at: text::Anchor,
    writing: &Writing,
) -> Option<OnConfirm> {
    let written_in = writing.written_in.clone()?;
    let root = writing.root.clone();
    let buffer = writing.buffer.clone();
    let index = writing.index.clone();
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
        let is_of_c = matches!(definition.language.as_str(), "c" | "cpp");
        let include = index.upgrade().filter(|_| is_of_c).and_then(|index| {
            let text = buffer.read(cx).text();
            index.read(cx).include_of(&definition, &written_in, &text)
        });
        buffer.update(cx, |buffer, cx| {
            let text = buffer.text();
            let insertions = if is_of_c {
                include.into_iter().collect()
            } else if written_in.ends_with(".go") {
                let name_at = written_at.to_offset(&buffer.snapshot());
                the_import_line::for_a_go_name(&root, &definition, &written_in, &text, name_at)
            } else {
                the_import_line::needed_for(&root, &definition, &written_in, &text)
                    .into_iter()
                    .collect()
            };
            buffer.edit(
                insertions
                    .into_iter()
                    .map(|insertion| (insertion.at..insertion.at, insertion.text)),
                None,
                cx,
            );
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
        let kind = kind_in_words(&definition.kind);
        let label = format!("{}  {kind}", definition.name);
        completions.push(Completion {
            replace_range: range.clone(),
            new_text: definition.name.clone(),
            label: CodeLabel::filtered(label, name_len, None, Vec::new()),
            documentation: Some(CompletionDocumentation::MultiLineMarkdown(
                format!("{kind} · {}:{}", definition.path, definition.line).into(),
            )),
            source: CompletionSource::ProjectIndex,
            icon_path: None,
            icon_color: None,
            match_start: Some(range.start),
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: bringing_the_import_line(&definition, range.start, writing),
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
            index: WeakEntity::new_invalid(),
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

    #[gpui::test]
    fn a_member_is_selected_after_a_dot_an_arrow_or_two_colons(cx: &mut gpui::TestAppContext) {
        for (text, selects) in [
            ("held.", true),
            ("held().", true),
            ("x1.", true),
            ("held->", true),
            ("Shelf::", true),
            ("1.", false),
            ("a >", false),
            ("a:", false),
            ("held", false),
            ("", false),
        ] {
            let buffer = cx.new(|cx| Buffer::local(text, cx));
            let found = buffer.read_with(cx, |buffer, _| {
                selects_a_member(&buffer.snapshot(), text.len())
            });
            assert_eq!(found, selects, "{text}");
        }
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
            only.label.text().ends_with("  struct"),
            "what it is is shown beside it in {:?}",
            only.label.text()
        );
    }
}
