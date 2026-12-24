use std::cell::RefCell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{Editor, RenameTarget, SemanticsProvider};
use futures::future::Shared;
use gpui::{App, AppContext as _, Entity, Task, WeakEntity, Window};
use language::{Buffer, BufferId, BufferRow, Capability};
use project::{
    DocumentHighlight, InProcessSemantics, InProcessSemanticsContext, InProcessSpan, InlayHint,
    InvalidationStrategy, LocationLink, Project, ProjectTransaction,
    lsp_store::{BufferSemanticTokens, CacheInlayHints},
};
use semantic_index::candidates::{self, AskedFrom, BroughtIn};
use semantic_index::definitions::{A_WHOLE_FILE, Definition};
use semantic_index::dependencies::{Asker, Dependencies, LookedFor, MOST_ANSWERS};
use semantic_index::meaning::Meant;
use semantic_index::receivers::{MeansTheMember, ParsedText, WhoseMember};
use semantic_index::resolution::{WhatItMeans, WhyNot};
use semantic_index::scopes::{InScope, LocalNames};

use crate::the_argument::{Argument, left_open_by, parameters_in};
use crate::{LookingForImplementations, TellingMembersApart, WhatTheQualifierSays};
use text::ToOffset as _;
use util::ResultExt as _;

/// Answers what a language server would, where the project's own index knows,
/// and hands everything else to the server.
///
/// One question is answered here today: which occurrences of the name under the
/// cursor to underline. It is asked on every cursor move, it needs nothing but
/// the file already open, and the index answers it from rows it worked out when
/// the file was last read -- so a reader who never opens a language server
/// still sees the highlight, and one who does spares the server a request per
/// keystroke.
///
/// A name bound in a scope is answered about from the buffer and never from the
/// index: the project may declare something else under the same name.
///
/// Everything else is the project's, unchanged. A provider that answered half a
/// question would be worse than one that answers none: the editor cannot tell
/// an empty answer from an answer of nothing.
pub struct IndexFirst {
    project: WeakEntity<Project>,
    index: WeakEntity<crate::SymbolIndex>,
    bound_names: RefCell<Option<BoundNames>>,
    parsed: RefCell<Option<Parsed>>,
}

/// One version of one buffer as a file whose members can be asked about, kept
/// for the same reason.
struct Parsed {
    buffer: BufferId,
    version: clock::Global,
    /// `None` for a text that is not worth reading or could not be read.
    text: Option<Rc<ParsedText>>,
}

/// The names one version of one buffer binds in its scopes, kept because the
/// same text is asked about on every move of the cursor.
struct BoundNames {
    buffer: BufferId,
    version: clock::Global,
    names: Rc<LocalNames>,
}

/// The word under the cursor, and what the scopes of its file have to say.
struct AskedWord {
    snapshot: language::BufferSnapshot,
    range: Range<usize>,
    name: String,
    language: String,
    names: Rc<LocalNames>,
}

impl AskedWord {
    fn meaning(&self) -> InScope<'_> {
        self.names.meaning_of(&self.name, self.range.start)
    }
}

impl IndexFirst {
    /// The provider as `init` installs it, for a test that wants to ask it the
    /// questions an editor asks without standing up an editor to do it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn over(project: &Entity<Project>, index: &Entity<crate::SymbolIndex>) -> Self {
        Self {
            project: project.downgrade(),
            index: index.downgrade(),
            bound_names: RefCell::default(),
            parsed: RefCell::default(),
        }
    }
}

impl IndexFirst {
    fn word_asked_about(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<AskedWord> {
        let index = self.index.upgrade()?;
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (range, name) = word_at(&snapshot, offset)?;
        let language = language_of(index.read(cx), buffer, cx)?;
        let names = self.names_bound_in(&language, &snapshot);
        Some(AskedWord {
            snapshot,
            range,
            name,
            language,
            names,
        })
    }

    fn names_bound_in(
        &self,
        language: &str,
        snapshot: &language::BufferSnapshot,
    ) -> Rc<LocalNames> {
        if let Some(kept) = self.bound_names.borrow().as_ref()
            && kept.buffer == snapshot.remote_id()
            && kept.version == *snapshot.version()
        {
            return kept.names.clone();
        }
        let names = Rc::new(names_bound_in(language, snapshot));
        *self.bound_names.borrow_mut() = Some(BoundNames {
            buffer: snapshot.remote_id(),
            version: snapshot.version().clone(),
            names: names.clone(),
        });
        names
    }

    fn parsed(
        &self,
        language: &str,
        snapshot: &language::BufferSnapshot,
    ) -> Option<Rc<ParsedText>> {
        if let Some(kept) = self.parsed.borrow().as_ref()
            && kept.buffer == snapshot.remote_id()
            && kept.version == *snapshot.version()
        {
            return kept.text.clone();
        }
        let text = (snapshot.len() <= LONGEST_TEXT_READ_FOR_ITS_SCOPES)
            .then(|| ParsedText::read(language, snapshot.text()).log_err())
            .flatten()
            .flatten()
            .map(Rc::new);
        *self.parsed.borrow_mut() = Some(Parsed {
            buffer: snapshot.remote_id(),
            version: snapshot.version().clone(),
            text: text.clone(),
        });
        text
    }

    /// Whose member the word that starts at `start` is, by the types written
    /// around it.
    fn whose_member(
        &self,
        index: &crate::SymbolIndex,
        buffer: &Entity<Buffer>,
        snapshot: &language::BufferSnapshot,
        language: &str,
        start: usize,
        cx: &App,
    ) -> WhoseMember {
        let (Some(path), Some(text)) = (path_of(buffer, cx), self.parsed(language, snapshot))
        else {
            return WhoseMember::NotSaid;
        };
        index.whose_member(&path, &text, start)
    }

    /// Every place that means the local under the cursor, its binding among
    /// them, or nothing where the word there is no local.
    fn places_of_a_local(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<Vec<Range<text::Anchor>>> {
        let word = self.word_asked_about(buffer, position, cx)?;
        let InScope::Local(local) = word.meaning() else {
            return None;
        };
        Some(
            local
                .written
                .iter()
                .map(|place| {
                    word.snapshot.anchor_before(place.start)..word.snapshot.anchor_after(place.end)
                })
                .collect(),
        )
    }

    /// The occurrences the index calls this name's, in the file that is open.
    ///
    /// `None` where the index will not say -- an ambiguous name, a member of a
    /// type, an index that has not been built -- and the caller then asks the
    /// server, which is what it did before this existed.
    fn highlights_from_the_index(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Vec<DocumentHighlight>> {
        let index = self.index.upgrade()?;
        // What the store holds is what the file said when it was last read from
        // disk. A buffer with unsaved edits has moved every row below the edit,
        // so answering from the store would underline the wrong words -- and
        // underlining the wrong words is worse than asking the server, which is
        // what happens instead.
        if buffer.read(cx).is_dirty() {
            return None;
        }
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (_, name) = word_at(&snapshot, offset)?;
        let path = buffer
            .read(cx)
            .file()
            .map(|file| file.path().to_string().replace('\\', "/"))?;

        let index = index.read(cx);
        let language = index.language_of(std::path::Path::new(&path))?;
        let answer = index.what_a_symbol_means(&language, Some(&path), &name)?;
        let WhatItMeans::TheseAre(places) = answer else {
            return None;
        };

        // Columns are byte offsets on both sides -- tree-sitter counts them
        // that way and so does the buffer -- so the end is the start plus the
        // name's length in bytes. Counting characters instead cuts a name with
        // any multi-byte letter in it short, and lands the anchor inside a
        // character rather than after it.
        let width = name.len() as u32;
        let mut highlights = Vec::new();
        for place in places {
            if place.path != path {
                continue;
            }
            let (Some(from), Some(to)) = (
                point_of(&snapshot, place.row, place.column),
                point_of(&snapshot, place.row, place.column + width),
            ) else {
                // A place the file no longer has is a store that has fallen
                // behind the file. One such place makes every place suspect, so
                // the answer is withheld rather than half given.
                return None;
            };
            highlights.push(DocumentHighlight {
                range: snapshot.anchor_before(from)..snapshot.anchor_after(to),
                kind: lsp::DocumentHighlightKind::TEXT,
            });
        }
        Some(highlights)
    }

    /// Where the index says the name under the cursor is declared, worked out
    /// while the buffer and the index are both in hand.
    ///
    /// The scopes around the name first, then the index. One place where the
    /// name means one thing, and the nearest few where it may mean several:
    /// those are for the reader to choose from, so nobody else here takes them
    /// for an answer.
    ///
    /// `to_the_constructor` where a type that a value is made of is asked about
    /// for what makes it.
    fn where_the_index_says(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        to_the_constructor: bool,
        cx: &mut App,
    ) -> Option<Declared> {
        let word = self.word_asked_about(buffer, position, cx)?;
        let snapshot = &word.snapshot;
        let anchored = |range: &Range<usize>| {
            snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end)
        };
        let origin = language::Location {
            buffer: buffer.clone(),
            range: anchored(&word.range),
        };
        if let InScope::Local(local) = word.meaning() {
            return Some(Declared {
                origin,
                at: DeclaredAt::ThisBuffer {
                    range: anchored(&local.declared),
                    is_a_type: local.is_a_type,
                },
            });
        }

        let index = self.index.upgrade()?;
        let dependencies = crate::dependencies_for(&index, cx);
        let index = index.read(cx);
        let start = word.range.start;
        let path_and_text = path_of(buffer, cx).zip(self.parsed(&word.language, snapshot));
        let given = path_and_text
            .as_ref()
            .filter(|_| to_the_constructor)
            .and_then(|(path, text)| index.given_to_a_constructor(path, text, start));
        let known =
            self.what_is_known(index, dependencies.clone(), buffer, &word, start, given, cx);
        // Nothing says what it is called on, and most of what a project calls is
        // the library's.
        let of_the_library = path_and_text
            .as_ref()
            .filter(|(path, text)| {
                known.abroad.is_none()
                    && known.by_the_name_alone
                    && index.is_a_rust_method_call(path, text, start)
            })
            .zip(dependencies)
            .map(|((path, _), dependencies)| LookingAbroad {
                dependencies,
                asker: index.asker(path, &word.language),
                looked_for: LookedFor::MethodOfTheRustLibrary(word.name.clone()),
            });
        let mut otherwise = match known.by_the_name_alone {
            false => known.here,
            true => match index.what_a_name_means(&word.language, &word.name)? {
                WhatItMeans::TheseAre(_) => index
                    .where_declared(&word.language, &word.name)
                    .into_iter()
                    .filter(|(_, one)| {
                        path_and_text
                            .as_ref()
                            .is_none_or(|(path, text)| index.can_be_meant(path, text, start, one))
                            && self.is_more_than_a_guess(index, &word, buffer, one, cx)
                    })
                    .collect(),
                WhatItMeans::AskTheServer(WhyNot::NothingIsIndexed) => Vec::new(),
                WhatItMeans::AskTheServer(_) => {
                    self.what_a_name_may_mean(index, &word, buffer, of_the_library.is_some(), cx)
                }
            },
        };
        if let Some(given) = given
            && let [(_, class)] = otherwise.as_slice()
        {
            let made = index.constructors_of(class, given);
            if !made.is_empty() {
                otherwise = made;
            }
        }
        let is_of_either = of_the_library.is_some();
        let at = match known.abroad.or(of_the_library) {
            Some(looking) => DeclaredAt::Abroad {
                looking,
                otherwise,
                is_of_either,
                only_a_type: false,
            },
            None if otherwise.is_empty() => return None,
            None => DeclaredAt::Files(otherwise),
        };
        Some(Declared { origin, at })
    }

    /// What is said of a name by the type it is written on, the package it is
    /// qualified by, and the imports of its file, the first that speaks.
    ///
    /// Each is better informed than the bare name: `models.Symbol` says which
    /// package, and a project where `Symbol` happens to be declared once would
    /// otherwise be sent to that one whatever package the reader named.
    fn what_is_known(
        &self,
        index: &crate::SymbolIndex,
        dependencies: Option<Arc<Dependencies>>,
        buffer: &Entity<Buffer>,
        word: &AskedWord,
        start: usize,
        given_to_a_constructor: Option<usize>,
        cx: &App,
    ) -> Known {
        let AskedWord {
            snapshot,
            name,
            language,
            ..
        } = word;
        let path_and_text = path_of(buffer, cx).zip(self.parsed(language, snapshot));
        let looking = |looked_for: LookedFor| {
            Some(LookingAbroad {
                dependencies: dependencies.clone()?,
                asker: index.asker(&path_of(buffer, cx)?, language),
                looked_for,
            })
        };

        // The type first: a local that hides an imported package is told by it.
        match self.whose_member(index, buffer, snapshot, language, start, cx) {
            WhoseMember::These(members) => {
                return Known {
                    here: members
                        .into_iter()
                        .map(|one| (index.root().join(&one.path), one))
                        .collect(),
                    is_a_member: true,
                    ..Known::default()
                };
            }
            WhoseMember::NotOfTheProject => {
                return Known {
                    abroad: path_and_text
                        .and_then(|(path, text)| index.member_abroad(&path, &text, start, false))
                        .and_then(|member| looking(LookedFor::Member(member))),
                    is_a_member: true,
                    ..Known::default()
                };
            }
            WhoseMember::NotSaid => {}
        }
        let is_of_a_package =
            match self.what_a_qualified_name_says(index, buffer, snapshot, start, name, cx) {
                WhatTheQualifierSays::DeclaredBy(path, declared) => {
                    return Known {
                        here: vec![(path, declared)],
                        ..Known::default()
                    };
                }
                // The name belongs to that package, so nothing else the
                // project declares under it is an answer to this.
                WhatTheQualifierSays::OfAPackageThisCannotPlace => true,
                WhatTheQualifierSays::NotOfAPackage => false,
            };
        let meant = path_and_text.map_or(Meant::CannotTell, |(path, text)| {
            index.what_the_file_says(&path, &text, start)
        });
        match meant {
            Meant::This(one) => Known {
                here: vec![(index.root().join(&one.path), one)],
                ..Known::default()
            },
            Meant::Outside { among, for_certain } => Known {
                abroad: looking(match given_to_a_constructor {
                    Some(given) => LookedFor::Made(among, given),
                    None => LookedFor::Name(among),
                }),
                by_the_name_alone: !for_certain && !is_of_a_package,
                ..Known::default()
            },
            Meant::CannotTell => Known {
                by_the_name_alone: !is_of_a_package,
                ..Known::default()
            },
        }
    }

    /// The declarations worth offering for a name that alone says too little.
    fn what_a_name_may_mean(
        &self,
        index: &crate::SymbolIndex,
        word: &AskedWord,
        buffer: &Entity<Buffer>,
        with_guesses: bool,
        cx: &App,
    ) -> Vec<(PathBuf, Definition)> {
        let snapshot = &word.snapshot;
        let start = word.range.start;
        // What is selected from a value is no local, whatever else the file
        // binds under the name.
        if word.meaning() == InScope::PerhapsLocal && !is_selected(snapshot, start) {
            return Vec::new();
        }
        let Some(path) = path_of(buffer, cx) else {
            return Vec::new();
        };
        let brought_in = what_the_file_brings_in(index, word, &path);
        let asked = asked_from_the_word(word, &path, &brought_in);
        match self.parsed(&word.language, snapshot) {
            Some(text) => index.declarations_a_word_may_mean(
                &text,
                start,
                (word.language.as_str(), word.name.as_str()),
                asked,
                with_guesses,
            ),
            None => index.declarations_a_name_may_mean(&word.language, &word.name, asked),
        }
    }

    /// Whether the only declaration the project has under a name is worth
    /// sending the reader to. See [`candidates::is_told_by_the_file`] for the one
    /// language where that alone is not enough.
    fn is_more_than_a_guess(
        &self,
        index: &crate::SymbolIndex,
        word: &AskedWord,
        buffer: &Entity<Buffer>,
        one: &Definition,
        cx: &App,
    ) -> bool {
        if word.language != "python" {
            return true;
        }
        let Some(path) = path_of(buffer, cx) else {
            return false;
        };
        let brought_in = what_the_file_brings_in(index, word, &path);
        candidates::is_told_by_the_file(one, asked_from_the_word(word, &path, &brought_in))
    }

    /// What the qualifier written before the name under the cursor says.
    ///
    /// Kept behind the one-character test for a selector dot so that the
    /// ordinary word -- which is most words, and is asked about on every
    /// modifier-hover -- costs a character comparison and nothing else.
    fn what_a_qualified_name_says(
        &self,
        index: &crate::SymbolIndex,
        buffer: &Entity<Buffer>,
        snapshot: &language::BufferSnapshot,
        word_starts_at: usize,
        name: &str,
        cx: &App,
    ) -> WhatTheQualifierSays {
        let (Some(qualifier), Some(language)) = (
            qualifier_before(snapshot, word_starts_at),
            language_of(index, buffer, cx),
        ) else {
            return WhatTheQualifierSays::NotOfAPackage;
        };
        index.where_a_qualified_name_is_declared(
            &language,
            &the_head_of(snapshot),
            &qualifier,
            name,
        )
    }

    /// Where the index says a go-to of `kind` should land, or nothing where it
    /// has no honest answer for that kind.
    fn where_the_index_says_for(
        &self,
        kind: editor::GotoDefinitionKind,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Declared> {
        match kind {
            // One answer to both questions. Where C or C++ splits the two, it
            // is the body: the prototype repeats what the body's own first line
            // says, and is what the index falls back to where no body is in the
            // project.
            editor::GotoDefinitionKind::Symbol | editor::GotoDefinitionKind::Declaration => {
                self.where_the_index_says(buffer, position, true, cx)
            }
            // Reached from the type's own name and from nowhere else. What type
            // an expression has needs inference, which nothing here does; but
            // where the name under the cursor is itself declared as a type, the
            // line declaring it is that type's definition.
            editor::GotoDefinitionKind::Type => {
                let mut found = self.where_the_index_says(buffer, position, false, cx)?;
                let is_a_type = match &mut found.at {
                    DeclaredAt::ThisBuffer { is_a_type, .. } => *is_a_type,
                    DeclaredAt::Files(files) => is_one_type(files),
                    DeclaredAt::Abroad { only_a_type, .. } => {
                        *only_a_type = true;
                        true
                    }
                    DeclaredAt::WhereItIsImplemented(_) => false,
                };
                is_a_type.then_some(found)
            }
            editor::GotoDefinitionKind::Implementation => {
                self.where_it_is_implemented(buffer, position, cx)
            }
        }
    }

    /// What implements the trait, the interface or the base class under the
    /// cursor, or the method of one.
    fn where_it_is_implemented(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Declared> {
        let origin = self.asked_from(buffer, position, cx)?;
        let declared = self.declaration_under(buffer, position, cx).or_else(|| {
            match self.where_the_index_says(buffer, position, false, cx)?.at {
                DeclaredAt::Files(files) => match files.as_slice() {
                    [(_, only)] => Some(only.clone()),
                    _ => None,
                },
                DeclaredAt::ThisBuffer { .. }
                | DeclaredAt::Abroad { .. }
                | DeclaredAt::WhereItIsImplemented(_) => None,
            }
        })?;
        let index = self.index.upgrade()?;
        let index = index.read(cx);
        // Asked for anew: what came through the catalogue is without what the
        // declaration says of itself.
        let declared = index.declaration_on(
            &declared.path,
            declared.line.checked_sub(1)?,
            &declared.name,
        )?;
        Some(Declared {
            origin,
            at: DeclaredAt::WhereItIsImplemented(index.looking_for_implementations(declared)?),
        })
    }

    /// The declaration whose own name the cursor is on.
    fn declaration_under(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<Definition> {
        let index = self.index.upgrade()?;
        let snapshot = buffer.read(cx).snapshot();
        let (range, name) = word_at(&snapshot, position.to_offset(&snapshot))?;
        index
            .read(cx)
            .declarations_in(&path_of(buffer, cx)?, &name)
            .into_iter()
            .find(|one| {
                name_from_line(&snapshot, one.line.saturating_sub(1), &name)
                    .is_some_and(|written| written.start == range.start)
            })
    }

    /// What the index can say about the name under the cursor: the line that
    /// declares it, the comment written above that line, and where it lives.
    ///
    /// Not a type -- nothing here infers one, and section 05 of the plan says
    /// why that is not coming for every language. It is the rest of what a
    /// reader hovers a name to find out, and today a reader with no language
    /// server running gets none of it.
    fn declaration_card(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::Hover>>>> {
        let index = self.index.upgrade()?;
        let word = self.word_asked_about(buffer, position, cx)?;
        if matches!(word.meaning(), InScope::Local(_)) {
            return None;
        }
        let dependencies = crate::dependencies_for(&index, cx);
        let (here, abroad) = {
            let index = index.read(cx);
            let known = self.what_is_known(
                index,
                dependencies,
                buffer,
                &word,
                word.range.start,
                None,
                cx,
            );
            // The same gate the underlining and the go-to go through, and for
            // the same reason: the index declines a name it cannot tell from
            // a member of a type or from another declaration. A card for the
            // wrong `run` is a confident wrong answer, which is the only kind
            // worth refusing outright, so the several a go-to offers to choose
            // from are no card either.
            let here = match known.by_the_name_alone {
                true => match index.what_a_name_means(&word.language, &word.name) {
                    Some(WhatItMeans::TheseAre(_)) => index
                        .where_declared(&word.language, &word.name)
                        .filter(|(_, one)| {
                            path_of(buffer, cx)
                                .zip(self.parsed(&word.language, &word.snapshot))
                                .is_none_or(|(path, text)| {
                                    index.can_be_meant(&path, &text, word.range.start, one)
                                })
                                && self.is_more_than_a_guess(index, &word, buffer, one, cx)
                        }),
                    _ => None,
                },
                false => the_only(known.here),
            };
            (here, known.abroad)
        };

        // The store holds what the file said when it was last read from disk.
        // Where the declaration is in the very buffer being edited, its line
        // number has moved and the card would quote the wrong line.
        let is_being_edited = buffer.read(cx).is_dirty();
        let open_path = path_of(buffer, cx);
        let here = here.filter(|(_, declared)| {
            !(is_being_edited && open_path.as_deref() == Some(declared.path.as_str()))
        });
        if here.is_none() && abroad.is_none() {
            return None;
        }

        let AskedWord {
            snapshot, range, ..
        } = word;
        let at = snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end);
        Some(cx.background_spawn(async move {
            let (path, declared) = abroad
                .and_then(|looking| the_only(looking.found()))
                .or(here)?;
            let contents = std::fs::read_to_string(&path).ok()?;
            let card = card_for(&contents, &declared)?;
            Some(vec![project::Hover {
                contents: card,
                range: Some(at),
                language: None,
            }])
        }))
    }

    /// Every place the index calls a reference to the name under the cursor,
    /// worked out while the buffer and the index are both in hand.
    ///
    /// The same refusal the underlining makes, and for the same reason: an
    /// unsaved edit has moved every row below it, and a stale row that lands on
    /// another occurrence of the same name passes the text check in
    /// [`open_every_place`] and is reported as a place the reader never asked
    /// about.
    fn what_the_index_calls_references(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<NamedPlaces> {
        let index = self.index.upgrade()?;
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (_, name) = word_at(&snapshot, offset)?;
        // What the store holds is what each file said when it was last read
        // from disk, so an unsaved edit has moved every row below it in that
        // one file. Its rows are dropped rather than reported -- a stale row
        // that lands on another occurrence of the same name passes the text
        // check later and would be given as a place the reader never asked
        // about -- while the places in every other file are as good as they
        // were. Which file the answer leaves out is said by the caller, which
        // is the one with a window to say it in.
        let being_edited = buffer
            .read(cx)
            .is_dirty()
            .then(|| {
                buffer
                    .read(cx)
                    .file()
                    .map(|file| file.path().to_string().replace('\\', "/"))
            })
            .flatten();

        let index = index.read(cx);
        let language = language_of(index, buffer, cx)?;
        let telling = self
            .members_asked_about(index, buffer, &snapshot, &language, position, cx)
            .and_then(|asked| index.telling_members_apart(asked));
        let (places, narrowed) = match (index.what_a_name_means(&language, &name)?, telling) {
            (WhatItMeans::TheseAre(places), None) => (places, Narrowed::No),
            (WhatItMeans::TheseAre(places), Some(telling)) => {
                (places, Narrowed::ByLeavingOutOthers(telling))
            }
            (WhatItMeans::AskTheServer(WhyNot::NothingIsIndexed), _)
            | (WhatItMeans::AskTheServer(_), None) => return None,
            (WhatItMeans::AskTheServer(_), Some(telling)) => (
                index.every_place_named(&language, &name),
                Narrowed::OnlyIfAllAreTold(telling),
            ),
        };
        let places: Vec<_> = places
            .into_iter()
            .filter(|place| Some(place.path.as_str()) != being_edited.as_deref())
            .collect();
        let most = match narrowed {
            Narrowed::OnlyIfAllAreTold(_) => MOST_PLACES_WORTH_TELLING_APART,
            Narrowed::No | Narrowed::ByLeavingOutOthers(_) => MOST_PLACES_WORTH_OPENING,
        };
        if places.is_empty() || places.len() > most {
            return None;
        }
        Some(NamedPlaces {
            name,
            root: index.root().to_path_buf(),
            places,
            narrowed,
        })
    }

    /// The member under the cursor, where it is one and its type is known:
    /// written on a value, or declared right there.
    fn members_asked_about(
        &self,
        index: &crate::SymbolIndex,
        buffer: &Entity<Buffer>,
        snapshot: &language::BufferSnapshot,
        language: &str,
        position: text::Anchor,
        cx: &App,
    ) -> Option<Vec<Definition>> {
        let (range, _) = word_at(snapshot, position.to_offset(snapshot))?;
        if let WhoseMember::These(found) =
            self.whose_member(index, buffer, snapshot, language, range.start, cx)
        {
            return Some(found);
        }
        let declared = self.declaration_under(buffer, position, cx)?;
        declared.owner.is_some().then(|| vec![declared])
    }

    /// The first thing any registered in-process semantics source says, asked
    /// in the order they were registered.
    ///
    /// Nothing at all where none is registered, which keeps the whole detour
    /// out of the way of the languages no source knows anything about -- the
    /// index serves 28 of them and must not lose a lookup to a layer that was
    /// never going to answer.
    fn from_a_source<Answer: Send + 'static>(
        &self,
        cx: &mut App,
        ask: impl Fn(
            &dyn InProcessSemantics,
            &InProcessSemanticsContext,
            &mut App,
        ) -> Task<Option<Answer>>,
    ) -> Option<Task<Option<Answer>>> {
        let sources = project::in_process_semantics(cx);
        if sources.is_empty() {
            return None;
        }
        let worktree_roots = {
            let project = self.project.upgrade()?;
            project.read(cx).sorted_visible_worktree_roots(cx)
        };
        let context = InProcessSemanticsContext { worktree_roots };
        let asked: Vec<_> = sources
            .iter()
            .map(|source| ask(source.as_ref(), &context, cx))
            .collect();
        Some(cx.background_spawn(async move {
            for task in asked {
                if let Some(answered) = task.await {
                    return Some(answered);
                }
            }
            None
        }))
    }

    /// The word the cursor is in, as a place a lookup can be said to come from.
    fn asked_from(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> Option<language::Location> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (range, _) = word_at(&snapshot, offset)?;
        Some(language::Location {
            buffer: buffer.clone(),
            range: snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end),
        })
    }

    /// The position an in-process source is asked about, in the units its
    /// registry speaks.
    fn position_of(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &App,
    ) -> text::PointUtf16 {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        snapshot.offset_to_point_utf16(offset)
    }
}

/// Opens the files an in-process source named and turns its spans into places
/// in buffers.
///
/// A span whose text the buffer no longer holds is dropped rather than
/// reported: the source and the editor do not always read the same bytes, and
/// a stale range points at a word the reader never asked about. Every span
/// being stale means the source answered about a file that has since changed,
/// and `None` says so, where an empty list would read as "there are none".
async fn places_of(
    project: WeakEntity<Project>,
    spans: Vec<InProcessSpan>,
    cx: &mut gpui::AsyncApp,
) -> Option<Vec<language::Location>> {
    let mut opened: HashMap<std::path::PathBuf, Entity<Buffer>> = HashMap::default();
    let mut found = Vec::new();
    for span in spans {
        let buffer = match opened.get(&span.path) {
            Some(buffer) => buffer.clone(),
            None => {
                let Ok(opening) =
                    project.update(cx, |project, cx| project.open_local_buffer(&span.path, cx))
                else {
                    continue;
                };
                let Ok(buffer) = opening.await else {
                    continue;
                };
                opened.insert(span.path.clone(), buffer.clone());
                buffer
            }
        };
        let range = buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            span.found_in(&snapshot)
                .map(|range| snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end))
        });
        let Some(range) = range else {
            continue;
        };
        found.push(language::Location { buffer, range });
    }
    (!found.is_empty()).then_some(found)
}

/// The blocks a declaration card is made of: the declaration as it is written,
/// the comment above it if there is one, and a last line saying what kind of
/// thing it is and where.
fn card_for(contents: &str, declared: &Definition) -> Option<Vec<project::HoverBlock>> {
    let lines: Vec<&str> = contents.lines().collect();
    // `Definition::line` is one-based, as a reader counts lines.
    let at = declared.line.checked_sub(1)? as usize;
    let declaration = lines.get(at)?.trim();
    if declaration.is_empty() {
        return None;
    }

    // Loaded once: `load_config` parses the language's config file, and the card
    // asks it two questions.
    let config = config_of(&declared.language);
    let mut blocks = vec![project::HoverBlock {
        text: declaration.to_string(),
        kind: match &config {
            // The name the language is registered under, which is what the
            // markdown fence this block becomes has to say for it to be
            // highlighted: `C#`, not `csharp`, and `Visual Basic`, not `vb6`.
            // The index records the directory name, which is neither.
            Some(config) => project::HoverBlockKind::Code {
                language: config.name.to_string(),
            },
            None => project::HoverBlockKind::PlainText,
        },
    }];
    if let Some(comment) = config
        .as_ref()
        .and_then(|config| comment_above(&lines, at, &config.line_comments))
    {
        blocks.push(project::HoverBlock {
            text: comment,
            kind: project::HoverBlockKind::Markdown,
        });
    }
    blocks.push(project::HoverBlock {
        text: format!("{} · {}:{}", declared.kind, declared.path, declared.line),
        kind: project::HoverBlockKind::PlainText,
    });
    Some(blocks)
}

/// The name of the call the cursor is inside, read backwards from it: past the
/// arguments already typed, to the `(` that opened the call, to the word before
/// that.
///
/// `chars` is the file's text ending at the cursor, in reverse -- which is the
/// only direction this can be answered in without parsing, and the only one a
/// buffer gives cheaply.
///
/// Beside the name, how many bytes before the cursor it starts.
fn callee_before(chars: impl Iterator<Item = char>) -> Option<(usize, String)> {
    // Far enough to cross a long argument list written over several lines, and
    // short enough that a cursor outside any call does not walk the whole file
    // on every keystroke.
    const AS_FAR_BACK_AS_A_CALL_IS_WORTH_LOOKING: usize = 2000;

    let mut depth = 0usize;
    let mut walked = 0usize;
    let mut bytes = 0usize;
    let mut chars = chars
        .inspect(|character| bytes += character.len_utf8())
        .peekable();
    let mut backwards: Vec<char> = Vec::new();
    while backwards.is_empty() {
        walked += 1;
        if walked > AS_FAR_BACK_AS_A_CALL_IS_WORTH_LOOKING {
            return None;
        }
        match chars.next()? {
            ')' => depth += 1,
            '(' if depth > 0 => depth -= 1,
            // A bracket with no name in front of it holds a value, as `(1, 2)`,
            // and the call that takes the value is further out.
            '(' => {
                // Whitespace between the name and its `(` is allowed in most languages.
                while chars
                    .next_if(|character| character.is_whitespace())
                    .is_some()
                {}
                while let Some(character) =
                    chars.next_if(|character| character.is_alphanumeric() || *character == '_')
                {
                    backwards.push(character);
                }
            }
            // A statement cannot be half of a call: a `;` or a `}` before any
            // unclosed `(` means the cursor is not inside one at all.
            ';' | '}' | '{' => return None,
            _ => {}
        }
    }

    // The character peeked at past the name was counted and is no part of it.
    let past_the_name = chars.peek().map_or(0, |character| character.len_utf8());
    drop(chars);
    Some((bytes - past_the_name, backwards.into_iter().rev().collect()))
}

/// The label a signature popover shows for a declaration, and the comment
/// above it as its documentation.
fn signature_of(contents: &str, declared: &Definition) -> Option<(String, Option<String>)> {
    let lines: Vec<&str> = contents.lines().collect();
    let at = declared.line.checked_sub(1)? as usize;
    let declaration = lines.get(at)?.trim();
    if declaration.is_empty() {
        return None;
    }
    let documentation = config_of(&declared.language)
        .and_then(|config| comment_above(&lines, at, &config.line_comments));
    Some((
        on_one_line(declaration, lines.get(at + 1..)?, &declared.language),
        documentation,
    ))
}

/// How many lines the parameters of a declaration may take.
const MOST_LINES_OF_PARAMETERS: usize = 40;

/// A declaration with the parameters that are written one below another behind it.
fn on_one_line(declaration: &str, below: &[&str], language: &str) -> String {
    let (mut left_open, first) = left_open_by(declaration, language);
    if left_open <= 0 {
        return declaration.to_string();
    }
    let mut whole = first.to_string();
    for line in below.iter().take(MOST_LINES_OF_PARAMETERS) {
        if left_open <= 0 {
            return whole;
        }
        let (more_open, line) = left_open_by(line.trim(), language);
        left_open += more_open;
        if line.is_empty() {
            continue;
        }
        if line.starts_with(')') {
            whole.truncate(whole.trim_end_matches(',').len());
        } else if !whole.ends_with('(') {
            whole.push(' ');
        }
        whole.push_str(line);
    }
    match left_open > 0 {
        true => declaration.to_string(),
        false => whole,
    }
}

/// A language's own config, or nothing for a name this binary has no directory
/// for -- which is what a row written by an older build of the index can hold,
/// and what would otherwise panic, since `load_config` does.
fn config_of(language: &str) -> Option<language::LanguageConfig> {
    grammars::embedded_languages()
        .iter()
        .any(|known| known.as_str() == language)
        .then(|| grammars::load_config(language))
}

/// The run of comment lines written directly above `at`, with their markers
/// taken off, or nothing where there is no comment there.
///
/// Which markers count comes from the language's own config -- the same one the
/// editor toggles comments with -- rather than from a list written here, so a
/// language whose comments start with `--` or `*>` is read as correctly as one
/// whose comments start with `//`.
fn comment_above(lines: &[&str], at: usize, markers: &[Arc<str>]) -> Option<String> {
    if markers.is_empty() {
        return None;
    }
    // The longest marker that fits, not the first: Rust's markers are `//`,
    // `///` and `//!` in that order, and stripping `///` with `//` leaves a
    // stray slash at the front of every doc comment a card shows.
    let strip = |line: &str| -> Option<String> {
        let trimmed = line.trim_start();
        markers
            .iter()
            .map(|marker| marker.trim_end())
            .filter(|marker| trimmed.starts_with(marker))
            .max_by_key(|marker| marker.len())
            .map(|marker| trimmed[marker.len()..].trim_start().to_string())
    };

    let mut collected: Vec<String> = Vec::new();
    let mut above = at;
    while above > 0 {
        above -= 1;
        match strip(lines.get(above)?) {
            Some(text) => collected.push(text),
            None => break,
        }
    }
    if collected.is_empty() {
        return None;
    }
    collected.reverse();
    let joined = collected.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

/// Where the index says the name under the cursor is declared, and the place
/// the reader asked from, kept together until it is known whether the file has
/// to be opened at all.
struct Declared {
    origin: language::Location,
    at: DeclaredAt,
}

enum DeclaredAt {
    /// Bound in a scope around the name, in the buffer it was asked from.
    ThisBuffer {
        range: Range<text::Anchor>,
        is_a_type: bool,
    },
    /// The one declaration the name means, or the several it may mean.
    Files(Vec<(PathBuf, Definition)>),
    /// Whether anything implements it is only known once somebody has looked.
    WhereItIsImplemented(LookingForImplementations),
    /// By what the file says, outside the project. Whether it is there is only
    /// known once somebody has looked.
    Abroad {
        looking: LookingAbroad,
        /// What of the project the name may mean where it is not.
        otherwise: Vec<(PathBuf, Definition)>,
        /// Neither the project nor what is found outside of it comes first.
        is_of_either: bool,
        only_a_type: bool,
    },
}

/// What is known of a name before the name alone is asked about.
#[derive(Default)]
struct Known {
    here: Vec<(PathBuf, Definition)>,
    abroad: Option<LookingAbroad>,
    is_a_member: bool,
    /// Nothing around the name rules out what the project calls by it.
    by_the_name_alone: bool,
}

/// A question to put to the sources of what the project uses, away from the
/// foreground thread: the first about a package reads all of it.
struct LookingAbroad {
    dependencies: Arc<Dependencies>,
    asker: Asker,
    looked_for: LookedFor,
}

impl LookingAbroad {
    fn found(&self) -> Vec<(PathBuf, Definition)> {
        self.dependencies
            .find(&self.asker, &self.looked_for)
            .into_iter()
            .map(|found| (found.path, found.definition))
            .collect()
    }
}

fn the_only<T>(found: Vec<T>) -> Option<T> {
    <[T; 1]>::try_from(found).ok().map(|[only]| only)
}

/// What a method called on a value of no known type may be, out of what the
/// project declares and what the library does. The only one there is is an
/// answer where both were looked through.
fn of_either(
    of_the_project: Vec<(PathBuf, Definition)>,
    of_the_library: Vec<(PathBuf, Definition)>,
    has_looked: bool,
) -> Vec<(PathBuf, Definition)> {
    let is_a_habit = of_the_library.len() > MOST_ANSWERS;
    if is_a_habit || !has_looked {
        return match of_the_project.len() {
            1 => Vec::new(),
            _ => of_the_project,
        };
    }
    of_the_project.into_iter().chain(of_the_library).collect()
}

fn is_one_type(files: &[(PathBuf, Definition)]) -> bool {
    match files {
        [(_, only)] => semantic_index::per_language::declares_a_type(&only.language, &only.kind),
        _ => false,
    }
}

/// Opens every file the index named, for the editor to go to the one place or
/// to show the several.
async fn open_the_declarations(
    project: WeakEntity<Project>,
    where_it_is: Declared,
    cx: &mut gpui::AsyncApp,
) -> Result<Option<Vec<LocationLink>>> {
    let Declared { origin, at } = where_it_is;
    let (files, is_abroad) = match at {
        DeclaredAt::ThisBuffer { range, .. } => {
            let target = language::Location {
                buffer: origin.buffer.clone(),
                range,
            };
            return Ok(Some(vec![LocationLink {
                origin: Some(origin),
                target,
            }]));
        }
        DeclaredAt::Files(files) => (files, false),
        DeclaredAt::WhereItIsImplemented(looking) => {
            let files = cx.background_spawn(async move { looking.found() }).await?;
            if files.is_empty() {
                return Ok(None);
            }
            (files, false)
        }
        DeclaredAt::Abroad {
            looking,
            otherwise,
            is_of_either,
            only_a_type,
        } => {
            let (found, has_looked) = cx
                .background_spawn(async move {
                    let has_looked = looking.dependencies.has_the_rust_library();
                    (looking.found(), has_looked)
                })
                .await;
            let (files, is_abroad) = match found.is_empty() {
                _ if is_of_either => (of_either(otherwise, found, has_looked), true),
                true => (otherwise, false),
                false => (found, true),
            };
            if files.is_empty() || only_a_type && !is_one_type(&files) {
                return Ok(None);
            }
            (files, is_abroad)
        }
    };
    let is_the_only_one = files.len() == 1;
    let mut links = Vec::with_capacity(files.len());
    for (path, declared) in files {
        let opened = open_the_declaration(&project, &path, &declared, is_the_only_one, cx).await;
        if is_abroad && let Ok(Some(target)) = &opened {
            keep_from_being_edited(&project, &target.buffer, cx)?;
        }
        match opened {
            Ok(target) => links.extend(target.map(|target| LocationLink {
                origin: Some(origin.clone()),
                target,
            })),
            Err(trouble) if is_the_only_one => return Err(trouble),
            // A file the index recorded and the tree no longer has is one
            // choice fewer.
            Err(trouble) => log::warn!("{path:?} could not be offered: {trouble:#}"),
        }
    }
    // What is left of several once the rest have moved is not the answer.
    let is_enough = is_the_only_one || links.len() > 1;
    Ok((is_enough && !links.is_empty()).then_some(links))
}

/// Makes a file of a dependency one to read: other projects build from the same
/// copy. The reader can still switch it back, and one that is also a file of
/// the project is left as it is.
fn keep_from_being_edited(
    project: &WeakEntity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    project.update(cx, |project, cx| {
        let is_of_the_project = buffer
            .read(cx)
            .file()
            .and_then(|file| project.worktree_for_id(file.worktree_id(cx), cx))
            .is_some_and(|worktree| worktree.read(cx).is_visible());
        if !is_of_the_project {
            buffer.update(cx, |buffer, cx| {
                if !buffer.is_dirty() {
                    buffer.set_capability(Capability::Read, cx);
                }
            });
        }
    })
}

/// Opens the file the index named and points at the name on the line it
/// recorded. Where the name is no longer written there, `or_its_line` settles
/// for the start of that line.
async fn open_the_declaration(
    project: &WeakEntity<Project>,
    path: &std::path::Path,
    declared: &Definition,
    or_its_line: bool,
    cx: &mut gpui::AsyncApp,
) -> Result<Option<language::Location>> {
    let opened = project
        .update(cx, |project, cx| project.open_local_buffer(path, cx))?
        .await?;
    // The closure is handed the buffer itself, not the handle to it, so the
    // range is worked out inside and the handle is put beside it out here.
    let at = opened.read_with(cx, |opened, _| {
        let snapshot = opened.snapshot();
        // `Definition::line` is one-based, as a reader counts lines.
        let row = declared.line.saturating_sub(1);
        if declared.kind == A_WHOLE_FILE {
            let start = snapshot.anchor_before(0);
            return Some(start..start);
        }
        let at = name_from_line(&snapshot, row, &declared.name).or_else(|| {
            or_its_line
                .then(|| point_of(&snapshot, row, 0).map(|start| start..start))
                .flatten()
        })?;
        Some(snapshot.anchor_before(at.start)..snapshot.anchor_after(at.end))
    });
    // Nothing where the file has moved under the index and no longer has that
    // line: it sends the reader nowhere, which is the right place.
    Ok(at.map(|range| language::Location {
        buffer: opened,
        range,
    }))
}

/// The places the index named, and the name it named them for.
struct NamedPlaces {
    name: String,
    root: std::path::PathBuf,
    places: Vec<semantic_index::resolution::Where>,
    narrowed: Narrowed,
}

/// What is left to be done about places where the name may be a member of some
/// other type.
enum Narrowed {
    No,
    /// All of them are the answer but those on a type known to be another.
    ByLeavingOutOthers(TellingMembersApart),
    /// The name alone says too little, so there is an answer only where every
    /// place says whose member it writes.
    OnlyIfAllAreTold(TellingMembersApart),
}

impl NamedPlaces {
    /// Leaves out the places that mean a member of another type. Reads every
    /// file among them, so never on the foreground thread.
    fn narrow(self) -> Option<Self> {
        let Self {
            name,
            root,
            places,
            narrowed,
        } = self;
        let (told, all_have_to_be_told) = match narrowed {
            Narrowed::No => {
                return Some(Self {
                    name,
                    root,
                    places,
                    narrowed,
                });
            }
            Narrowed::ByLeavingOutOthers(telling) => (telling.told(places), false),
            Narrowed::OnlyIfAllAreTold(telling) => (telling.told(places), true),
        };
        let told = told.log_err()?;
        if all_have_to_be_told
            && told
                .iter()
                .any(|(_, means)| *means == MeansTheMember::CannotTell)
        {
            return None;
        }
        let places: Vec<_> = told
            .into_iter()
            .filter(|(_, means)| *means != MeansTheMember::No)
            .map(|(place, _)| place)
            .collect();
        (places.len() <= MOST_PLACES_WORTH_OPENING).then_some(Self {
            name,
            root,
            places,
            narrowed: Narrowed::No,
        })
    }
}

/// Opens every file the index named and points at the name on the row it
/// recorded.
async fn open_every_place(
    project: WeakEntity<Project>,
    named: NamedPlaces,
    cx: &mut gpui::AsyncApp,
) -> Result<Option<Vec<language::Location>>> {
    let Some(NamedPlaces {
        name, root, places, ..
    }) = cx.background_spawn(async move { named.narrow() }).await
    else {
        return Ok(None);
    };
    let mut found = Vec::new();
    let mut opened: HashMap<String, Entity<Buffer>> = HashMap::default();
    for place in places {
        let buffer = match opened.get(&place.path) {
            Some(buffer) => buffer.clone(),
            None => {
                let full = root.join(&place.path);
                // A file the index recorded and the tree no longer has is one
                // place lost, not the whole answer: the rest are still where
                // they were said to be.
                let Ok(opening) =
                    project.update(cx, |project, cx| project.open_local_buffer(&full, cx))
                else {
                    continue;
                };
                let Ok(buffer) = opening.await else {
                    continue;
                };
                opened.insert(place.path.clone(), buffer.clone());
                buffer
            }
        };
        let range = buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let from = point_of(&snapshot, place.row, place.column)?;
            let to = point_of(&snapshot, place.row, place.column + name.len() as u32)?;
            // The store holds what the file said when it was last read. A place
            // whose text is no longer the name is a row that has moved, and
            // pointing a reader at it would send them to a word they did not
            // ask about.
            (snapshot.text_for_range(from..to).collect::<String>() == name)
                .then(|| snapshot.anchor_before(from)..snapshot.anchor_after(to))
        });
        let Some(range) = range else {
            continue;
        };
        found.push(language::Location { buffer, range });
    }
    // Every place having moved is a store that has fallen behind the files, and
    // an empty answer reads as "no references" rather than "ask somebody else";
    // `None` is the one that says the latter.
    if found.is_empty() {
        return Ok(None);
    }
    Ok(Some(found))
}

/// How many places the index may be asked to open buffers for. A name written
/// ten thousand times is not a list anybody reads, and opening a buffer per
/// file to build it is the expensive part.
pub const MOST_PLACES_WORTH_OPENING: usize = 1000;

/// The same for places that only have to be told apart, each file of which is
/// read and parsed once and shown to nobody.
const MOST_PLACES_WORTH_TELLING_APART: usize = 5000;

/// The offset a row and column stand for, or nothing where the file has moved
/// under the index and that place is no longer in it.
pub(crate) fn point_of(
    snapshot: &language::BufferSnapshot,
    row: u32,
    column: u32,
) -> Option<usize> {
    let point = language::Point::new(row, column);
    if point > snapshot.max_point() {
        return None;
    }
    Some(snapshot.point_to_offset(point))
}

/// Where `name` sits on `row`, so that going to a definition lands on the name
/// rather than on the indentation in front of it.
///
/// Bounded: a generated file can hold a line of any length, and reading one to
/// find a name that a caller already has another place to put is not worth it.
pub(crate) fn name_on_line(
    snapshot: &language::BufferSnapshot,
    row: u32,
    name: &str,
) -> Option<Range<usize>> {
    const A_LINE_WORTH_SEARCHING: usize = 2000;
    let start = point_of(snapshot, row, 0)?;
    let mut line = String::new();
    for character in snapshot.chars_at(start) {
        if character == '\n' || line.len() >= A_LINE_WORTH_SEARCHING {
            break;
        }
        line.push(character);
    }
    // Not the first substring: on `func (s *Server) Serve() {`, the name
    // `Serve` first appears inside `Server`, and a reader sent there lands in
    // the receiver type rather than on the method.
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let mut from = 0;
    while let Some(at) = line[from..].find(name) {
        let at = from + at;
        let before = line[..at].chars().next_back();
        let after = line[at + name.len()..].chars().next();
        if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
            return Some(start + at..start + at + name.len());
        }
        // Past the whole name: `at + 1` is not always a character boundary,
        // and slicing there panics.
        from = at + name.len();
    }
    None
}

/// The same for a declaration that starts on `row`, whose name may be written
/// below that: `@Override` and the return type of a C function often have a
/// line to themselves.
pub(crate) fn name_from_line(
    snapshot: &language::BufferSnapshot,
    row: u32,
    name: &str,
) -> Option<Range<usize>> {
    const LINES_BEFORE_A_NAME: u32 = 8;
    (row..row.saturating_add(LINES_BEFORE_A_NAME)).find_map(|row| name_on_line(snapshot, row, name))
}

/// The word the cursor is in, and where it starts and ends.
pub(crate) fn word_at(
    snapshot: &language::BufferSnapshot,
    offset: usize,
) -> Option<(Range<usize>, String)> {
    let mut start = offset;
    let mut end = offset;
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    for character in snapshot.reversed_chars_at(start) {
        if !is_word(character) {
            break;
        }
        start -= character.len_utf8();
    }
    for character in snapshot.chars_at(end) {
        if !is_word(character) {
            break;
        }
        end += character.len_utf8();
    }
    if start == end {
        return None;
    }
    let name: String = snapshot.text_for_range(start..end).collect();
    Some((start..end, name))
}

/// The name written immediately before the word under the cursor, where a
/// selector dot joins the two.
///
/// Strict about the dot on purpose: `models.Symbol` has a qualifier and
/// `models . Symbol` does not, as far as this is concerned. Go writes the
/// first; reading the second would mean deciding what an arbitrary run of
/// whitespace between two names meant, which is a question with no answer.
pub(crate) fn qualifier_before(
    snapshot: &language::BufferSnapshot,
    word_starts_at: usize,
) -> Option<String> {
    if snapshot.reversed_chars_at(word_starts_at).next()? != '.' {
        return None;
    }
    let before_the_dot = word_starts_at - 1;
    let (range, qualifier) = word_at(snapshot, before_the_dot)?;
    // `word_at` grows both ways from where it is asked. Asked at the dot it
    // can only grow backwards, so a range ending anywhere else means the
    // character before the dot was not part of a name at all.
    if range.end != before_the_dot {
        return None;
    }
    Some(qualifier)
}

fn is_selected(snapshot: &language::BufferSnapshot, word_starts_at: usize) -> bool {
    snapshot.reversed_chars_at(word_starts_at).next() == Some('.')
}

fn what_the_file_brings_in(
    index: &crate::SymbolIndex,
    word: &AskedWord,
    path: &str,
) -> Vec<BroughtIn> {
    let head = the_head_of(&word.snapshot);
    let mut brought_in = index.brought_in_by(&word.language, &head);
    brought_in.extend(index.reached_by_includes(&word.language, path, &head));
    brought_in
}

fn asked_from_the_word<'a>(
    word: &AskedWord,
    path: &'a str,
    brought_in: &'a [BroughtIn],
) -> AskedFrom<'a> {
    AskedFrom {
        path,
        row: word.snapshot.offset_to_point(word.range.start).row,
        brought_in,
        through_a_value: is_selected(&word.snapshot, word.range.start),
    }
}

/// The path of this buffer's file as the store spells it.
pub(crate) fn path_of(buffer: &Entity<Buffer>, cx: &App) -> Option<String> {
    buffer
        .read(cx)
        .file()
        .map(|file| file.path().to_string().replace('\\', "/"))
}

/// The language of this buffer, spelled the way the index spells it.
///
/// Taken from the file rather than from the buffer's configured language: the
/// index records a language per file by the same rule, and two spellings of one
/// language meeting here would be a silent mismatch that reads as a resolution
/// bug. `None` for a buffer that is no file, or a file of no language the
/// editor ships, neither of which the index can say anything about.
pub(crate) fn language_of(
    index: &crate::SymbolIndex,
    buffer: &Entity<Buffer>,
    cx: &App,
) -> Option<String> {
    let path = buffer.read(cx).file()?.path().to_string();
    index.language_of(std::path::Path::new(&path))
}

/// The longest text parsed while a reader waits for the answer. A longer one is
/// answered about from the index alone, as though it bound nothing.
pub(crate) const LONGEST_TEXT_READ_FOR_ITS_SCOPES: usize = 1024 * 1024;

pub(crate) fn names_bound_in(language: &str, snapshot: &language::BufferSnapshot) -> LocalNames {
    if snapshot.len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
        return LocalNames::default();
    }
    LocalNames::in_text(language, snapshot.text().as_bytes())
        .log_err()
        .unwrap_or_default()
}

/// How much of a file's head is read to find its import lines.
///
/// Every import in a Go file comes before the first declaration, and the block
/// itself is a few dozen lines even in a file of thousands. Copying the whole
/// buffer per modifier-hover to read it would be paying for the file to say
/// the same thing.
const HOW_MUCH_OF_A_FILE_HOLDS_ITS_IMPORTS: usize = 32 * 1024;

fn the_head_of(snapshot: &language::BufferSnapshot) -> String {
    let whole = snapshot.len();
    let end = snapshot.clip_offset(
        HOW_MUCH_OF_A_FILE_HOLDS_ITS_IMPORTS.min(whole),
        text::Bias::Left,
    );
    let mut head: String = snapshot.text_for_range(0..end).collect();
    // A line cut in half could be an import cut in half, and half an import
    // path names a directory that is not the one written. Where the file goes
    // on past what was read, the last line read is dropped.
    if end < whole
        && let Some(last) = head.rfind('\n')
    {
        head.truncate(last + 1);
    }
    head
}

impl SemanticsProvider for IndexFirst {
    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Result<Vec<DocumentHighlight>>>> {
        if let Some(places) = self.places_of_a_local(buffer, position, cx) {
            let highlights = places
                .into_iter()
                .map(|range| DocumentHighlight {
                    range,
                    kind: lsp::DocumentHighlightKind::TEXT,
                })
                .collect();
            return Some(Task::ready(Ok(highlights)));
        }
        if let Some(found) = self.highlights_from_the_index(buffer, position, cx) {
            return Some(Task::ready(Ok(found)));
        }
        self.project.document_highlights(buffer, position, cx)
    }

    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::Hover>>>> {
        let from_the_server = self.project.hover(buffer, position, cx);
        let Some(card) = self.declaration_card(buffer, position, cx) else {
            return from_the_server;
        };
        let Some(from_the_server) = from_the_server else {
            return Some(card);
        };
        // The server first, always: it knows the type, and the index does not.
        // The card is what fills the silence where no server was started, which
        // in this fork is the ordinary case rather than the exception.
        Some(cx.background_spawn(async move {
            match from_the_server.await {
                Some(answered) if !answered.iter().all(project::Hover::is_empty) => Some(answered),
                _ => card.await,
            }
        }))
    }

    fn references(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<language::Location>>>>> {
        if let Some(places) = self.places_of_a_local(buffer, position, cx) {
            let found = places
                .into_iter()
                .map(|range| language::Location {
                    buffer: buffer.clone(),
                    range,
                })
                .collect();
            return Some(Task::ready(Ok(Some(found))));
        }
        let point = self.position_of(buffer, position, cx);
        let from_a_source = self.from_a_source(cx, |source, context, cx| {
            source.references(context, buffer, point, cx)
        });
        let from_the_index = self.what_the_index_calls_references(buffer, position, cx);
        if from_a_source.is_none() && from_the_index.is_none() {
            return None;
        }
        let project = self.project.clone();
        Some(cx.spawn(async move |cx| {
            // `ty` before the index: it knows which occurrences of a Python
            // name are the same symbol, where the index knows only which are
            // the same word.
            if let Some(from_a_source) = from_a_source
                && let Some(spans) = from_a_source.await
            {
                if let Some(places) = places_of(project.clone(), spans, cx).await {
                    return Ok(Some(places));
                }
            }
            match from_the_index {
                Some(named) => open_every_place(project, named, cx).await,
                None => Ok(None),
            }
        }))
    }

    fn signature_help(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::lsp_command::SignatureHelp>>>> {
        let index = self.index.upgrade()?;
        let project = self.project.upgrade()?;
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let (back, name) = callee_before(snapshot.reversed_chars_at(offset))?;
        let start = offset.checked_sub(back)?;
        let language = language_of(index.read(cx), buffer, cx)?;
        let argument = {
            let before = snapshot.clip_offset(start.saturating_sub(2), text::Bias::Left);
            let before: String = snapshot.text_for_range(before..start).collect();
            let written: String = snapshot
                .text_for_range(start + name.len()..offset)
                .collect();
            Argument::at_the_end_of(&before, &written, &language)
        };

        let dependencies = crate::dependencies_for(&index, cx);
        let (here, abroad) = {
            let index = index.read(cx);
            let names = self.names_bound_in(&language, &snapshot);
            let word = AskedWord {
                range: start..start + name.len(),
                snapshot,
                name,
                language,
                names,
            };
            let known = self.what_is_known(index, dependencies, buffer, &word, start, None, cx);
            if !known.is_a_member && word.names.would_be_local(&word.name, offset) {
                return None;
            }
            let here = match known.by_the_name_alone {
                true => match index.what_a_name_means(&word.language, &word.name) {
                    Some(WhatItMeans::TheseAre(_)) => index
                        .where_declared(&word.language, &word.name)
                        .into_iter()
                        .collect(),
                    _ => Vec::new(),
                },
                false => known.here,
            };
            (here, known.abroad)
        };
        if here.is_empty() && abroad.is_none() {
            return None;
        }
        let languages = project.read(cx).languages().clone();

        Some(cx.spawn(async move |cx| {
            let signatures: Vec<lsp::SignatureInformation> = cx
                .background_spawn(async move {
                    let found = abroad
                        .map(|looking| looking.found())
                        .filter(|found| !found.is_empty())
                        .unwrap_or(here);
                    found
                        .iter()
                        .filter_map(|(path, declared): &(PathBuf, Definition)| {
                            let contents = std::fs::read_to_string(path).ok()?;
                            let (label, documentation) = signature_of(&contents, declared)?;
                            let parameters =
                                parameters_in(&label, &declared.name, &declared.language);
                            let active_parameter = argument
                                .as_ref()
                                .map(|argument| argument.among(&label, &parameters) as u32);
                            let utf16 = |at: usize| {
                                let before = label.get(..at).unwrap_or_default();
                                before.encode_utf16().count() as u32
                            };
                            let parameters = parameters
                                .ranges
                                .iter()
                                .map(|range| lsp::ParameterInformation {
                                    label: lsp::ParameterLabel::LabelOffsets([
                                        utf16(range.start),
                                        utf16(range.end),
                                    ]),
                                    documentation: None,
                                })
                                .collect();
                            Some(lsp::SignatureInformation {
                                documentation: documentation.map(lsp::Documentation::String),
                                parameters: Some(parameters),
                                active_parameter,
                                label,
                            })
                        })
                        .collect()
                })
                .await;
            if signatures.is_empty() {
                return None;
            }
            cx.update(|cx| {
                project::lsp_command::SignatureHelp::new(
                    lsp::SignatureHelp {
                        signatures,
                        active_signature: Some(0),
                        active_parameter: None,
                    },
                    Some(languages),
                    None,
                    cx,
                )
                .map(|help| vec![help])
            })
        }))
    }

    fn inline_values(
        &self,
        buffer_handle: Entity<Buffer>,
        range: Range<text::Anchor>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<InlayHint>>>> {
        self.project.inline_values(buffer_handle, range, cx)
    }

    fn applicable_inlay_chunks(
        &self,
        buffer: &Entity<Buffer>,
        ranges: &[Range<text::Anchor>],
        cx: &mut App,
    ) -> Vec<Range<BufferRow>> {
        self.project.applicable_inlay_chunks(buffer, ranges, cx)
    }

    fn invalidate_inlay_hints(&self, for_buffers: &HashSet<BufferId>, cx: &mut App) {
        self.project.invalidate_inlay_hints(for_buffers, cx)
    }

    fn inlay_hints(
        &self,
        invalidate: InvalidationStrategy,
        buffer: Entity<Buffer>,
        ranges: Vec<Range<text::Anchor>>,
        known_chunks: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        cx: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        self.project
            .inlay_hints(invalidate, buffer, ranges, known_chunks, cx)
    }

    fn semantic_tokens(
        &self,
        buffer: Entity<Buffer>,
        cx: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        self.project.semantic_tokens(buffer, cx)
    }

    fn supports_inlay_hints(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.project.supports_inlay_hints(buffer, cx)
    }

    fn supports_semantic_tokens(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.project.supports_semantic_tokens(buffer, cx)
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        kind: editor::GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        let from_the_server = self.project.definitions(buffer, position, kind, cx);
        let point = self.position_of(buffer, position, cx);
        let from_a_source = self.from_a_source(cx, |source, context, cx| {
            source.definitions(context, buffer, point, cx)
        });
        let asked_from = self.asked_from(buffer, position, cx);
        // Worked out now, while the buffer and the index are both in hand, but
        // the file it names is opened only if nothing ahead of it answered:
        // opening a buffer per lookup in a project that has a server is work
        // started and thrown away.
        let from_the_index = self.where_the_index_says_for(kind, buffer, position, cx);
        if from_a_source.is_none() && from_the_index.is_none() {
            // Nothing of our own to say, and dropping the task here would drop
            // the server's answer with it.
            return from_the_server;
        }
        let project = self.project.clone();
        Some(cx.spawn(async move |cx| {
            // The server first, always. Then `ty`, which follows a Python name
            // through the imports and aliases it was reached by, where the
            // index has only the name to go by.
            if let Some(from_the_server) = from_the_server
                && let Ok(Some(found)) = from_the_server.await
                && !found.is_empty()
            {
                return Ok(Some(found));
            }
            if let Some(from_a_source) = from_a_source
                && let Some(spans) = from_a_source.await
            {
                if let Some(places) = places_of(project.clone(), spans, cx).await {
                    for place in &places {
                        keep_from_being_edited(&project, &place.buffer, cx)?;
                    }
                    return Ok(Some(
                        places
                            .into_iter()
                            .map(|target| LocationLink {
                                origin: asked_from.clone(),
                                target,
                            })
                            .collect(),
                    ));
                }
            }
            match from_the_index {
                Some(where_it_is) => open_the_declarations(project, where_it_is, cx).await,
                None => Ok(None),
            }
        }))
    }

    fn link_candidate_range(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Range<text::Anchor>> {
        // The same gate the go-to goes through, so that a name is underlined
        // exactly when clicking it would show the reader something: a name
        // nothing is offered for reads as non-navigable, which is what it is.
        let found = self.where_the_index_says_for(
            editor::GotoDefinitionKind::Symbol,
            buffer,
            position,
            cx,
        )?;
        // Whether a dependency has the name is only known once it was looked
        // for, which the go-to itself does and underlines by.
        let shows_something = match &found.at {
            DeclaredAt::Abroad { otherwise, .. } => !otherwise.is_empty(),
            DeclaredAt::ThisBuffer { .. }
            | DeclaredAt::Files(_)
            | DeclaredAt::WhereItIsImplemented(_) => true,
        };
        shows_something.then_some(found.origin.range)
    }

    fn why_a_goto_finds_nothing(
        &self,
        kind: editor::GotoDefinitionKind,
        _buffer: &Entity<Buffer>,
        _position: text::Anchor,
        _cx: &mut App,
    ) -> Option<gpui::SharedString> {
        self.index.upgrade()?;
        let said = match kind {
            // Both are the index's own question, so silence here means the
            // name itself was not answerable and not that the kind never is.
            editor::GotoDefinitionKind::Symbol | editor::GotoDefinitionKind::Declaration => {
                return None;
            }
            editor::GotoDefinitionKind::Type => {
                "No type definition here. The project index records where names are declared, \
                 not what type an expression has, so it reaches a type only from the type's own \
                 name; anything further needs a language server."
            }
            editor::GotoDefinitionKind::Implementation => {
                "No implementation here. The project index knows what is built on the traits, \
                 interfaces and base classes this project declares, and on their methods; \
                 anything further needs a language server."
            }
        };
        Some(said.into())
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        let from_the_server = self.project.range_for_rename(buffer, position, cx);
        let point = self.position_of(buffer, position, cx);
        let Some(from_a_source) = self.from_a_source(cx, |source, context, cx| {
            source.rename_range(context, buffer, point, cx)
        }) else {
            return from_the_server;
        };
        let buffer = buffer.clone();
        cx.spawn(async move |cx| {
            let answered = from_the_server.await;
            if let Ok(Some(_)) = &answered {
                return answered;
            }
            let Some(range) = from_a_source.await else {
                // Whatever the server said, including its error: a source with
                // nothing to say must not turn a failure into a silence.
                return answered;
            };
            Ok(buffer.read_with(cx, |buffer, _| {
                let snapshot = buffer.snapshot();
                if range.start > range.end || range.end > snapshot.len() {
                    return None;
                }
                Some(RenameTarget::new(
                    snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end),
                    None,
                ))
            }))
        })
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        new_name: String,
        language_server_id: Option<lsp::LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        let from_the_server =
            self.project
                .perform_rename(buffer, position, new_name.clone(), language_server_id, cx);
        let point = self.position_of(buffer, position, cx);
        let renaming = new_name.clone();
        let Some(from_a_source) = self.from_a_source(cx, move |source, context, cx| {
            source.rename(context, buffer, point, renaming.clone(), cx)
        }) else {
            return from_the_server;
        };
        let project = self.project.clone();
        Some(cx.spawn(async move |cx| {
            // The server first, always. An empty transaction is what a project
            // with no server running answers with, and it is not a rename.
            if let Some(from_the_server) = from_the_server
                && let Ok(edited) = from_the_server.await
                && !edited.0.is_empty()
            {
                return Ok(edited);
            }
            let Some(spans) = from_a_source.await else {
                return Ok(ProjectTransaction::default());
            };
            project
                .update(cx, |project, cx| {
                    project.apply_in_process_rename(spans, new_name, cx)
                })?
                .await
        }))
    }
}

/// Puts the index in front of the server for the questions it can answer.
///
/// Wired where every editor passes rather than at each place an editor is made:
/// there are many of those, and one of them forgetting would be a difference
/// nobody could see.
pub fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, _window: Option<&mut Window>, cx| {
        let Some(project) = editor.project().cloned() else {
            return;
        };
        let Some(index) = crate::of_project(&project, cx) else {
            return;
        };
        editor.set_semantics_provider(Some(Rc::new(IndexFirst {
            project: project.downgrade(),
            index: index.downgrade(),
            bound_names: RefCell::default(),
            parsed: RefCell::default(),
        })));
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(line: u32, language: &str) -> Definition {
        Definition {
            path: "src/one.rs".to_string(),
            name: "work".to_string(),
            kind: "function_item".to_string(),
            line,
            language: language.to_string(),
            standing: Default::default(),
            owner: None,
            signature: Default::default(),
        }
    }

    #[gpui::test]
    fn the_name_on_a_line_is_found_where_it_actually_sits(cx: &mut gpui::TestAppContext) {
        let buffer = cx.new(|cx| language::Buffer::local("mod one;\n\n    pub fn work() {}\n", cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

        let at = name_on_line(&snapshot, 2, "work").expect("the name is on that line");
        assert_eq!(
            snapshot.text_for_range(at.clone()).collect::<String>(),
            "work"
        );
        // The name's own column, not the start of the line it is indented on --
        // which is what a reader would be sent to otherwise.
        let line_starts_at = point_of(&snapshot, 2, 0).expect("the row is in the file");
        assert!(at.start > line_starts_at, "{at:?} against {line_starts_at}");

        assert!(
            name_on_line(&snapshot, 99, "work").is_none(),
            "a row the file no longer has"
        );
        assert!(
            name_on_line(&snapshot, 0, "work").is_none(),
            "a name that is not on that line"
        );
    }

    #[gpui::test]
    fn a_name_inside_a_longer_word_is_not_the_name(cx: &mut gpui::TestAppContext) {
        // The receiver type holds `Serve` inside `Server`, before the method
        // of that name -- a reader sent to the first substring lands in the
        // wrong token on the right line.
        let buffer = cx.new(|cx| language::Buffer::local("func (s *Server) Serve() {\n", cx));
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

        let at = name_on_line(&snapshot, 0, "Serve").expect("the method is on that line");
        assert_eq!(
            snapshot.text_for_range(at.clone()).collect::<String>(),
            "Serve"
        );
        let text = snapshot.text();
        assert_eq!(
            at.start,
            text.rfind("Serve").expect("the method"),
            "the method, not the receiver type it is spelled inside"
        );
    }

    #[test]
    fn a_card_quotes_the_declaration_its_comment_and_where_it_lives() {
        let file = "\
use std::io;

/// Does the work.
/// Twice, if asked.
pub fn work(times: u32) -> io::Result<()> {
    Ok(())
}
";
        let card = card_for(file, &declared(5, "rust")).expect("a card");
        assert_eq!(card[0].text, "pub fn work(times: u32) -> io::Result<()> {");
        assert_eq!(
            card[0].kind,
            project::HoverBlockKind::Code {
                language: "Rust".to_string()
            }
        );
        assert_eq!(card[1].text, "Does the work.\nTwice, if asked.");
        assert_eq!(card[1].kind, project::HoverBlockKind::Markdown);
        assert_eq!(card[2].text, "function_item · src/one.rs:5");
    }

    #[test]
    fn a_declaration_with_no_comment_above_it_is_still_a_card() {
        let file = "pub fn work() {}\n";
        let card = card_for(file, &declared(1, "rust")).expect("a card");
        assert_eq!(
            card.len(),
            2,
            "the declaration and where it lives: {card:?}"
        );
        assert_eq!(card[0].text, "pub fn work() {}");
    }

    #[test]
    fn a_line_the_file_no_longer_has_is_no_card_rather_than_a_panic() {
        let file = "pub fn work() {}\n";
        assert!(card_for(file, &declared(9, "rust")).is_none());
        assert!(card_for(file, &declared(0, "rust")).is_none());
    }

    fn markers_of(language: &str) -> Vec<Arc<str>> {
        config_of(language)
            .expect("a language this binary ships")
            .line_comments
    }

    #[test]
    fn the_comment_marker_comes_from_the_language_and_not_from_a_list_here() {
        // Two languages whose comments start with neither `//` nor `#`.
        let sql = vec!["-- Every customer we bill.", "CREATE TABLE customers ("];
        assert_eq!(
            comment_above(&sql, 1, &markers_of("sql")).as_deref(),
            Some("Every customer we bill.")
        );
        let bash = vec!["# Prepares the tree.", "prepare() {"];
        assert_eq!(
            comment_above(&bash, 1, &markers_of("bash")).as_deref(),
            Some("Prepares the tree.")
        );
        // The same lines read as a language whose comments start with `//`.
        assert_eq!(comment_above(&sql, 1, &markers_of("rust")), None);
    }

    #[test]
    fn only_the_run_directly_above_the_declaration_counts() {
        let lines = vec![
            "// About something else entirely.",
            "",
            "// The one that belongs to it.",
            "pub fn work() {}",
        ];
        assert_eq!(
            comment_above(&lines, 3, &markers_of("rust")).as_deref(),
            Some("The one that belongs to it.")
        );
    }

    #[test]
    fn a_language_this_binary_no_longer_ships_is_a_plain_card_rather_than_a_panic() {
        assert!(config_of("a-language-that-was-removed").is_none());
        let card = card_for(
            "pub fn work() {}\n",
            &declared(1, "a-language-that-was-removed"),
        )
        .expect("a card");
        assert_eq!(card[0].kind, project::HoverBlockKind::PlainText);
    }

    fn callee_in(text: &str) -> Option<String> {
        callee_before(text.chars().rev()).map(|(back, name)| {
            let start = text.len() - back;
            assert!(text[start..].starts_with(&name), "{name} starts at {start}");
            name
        })
    }

    #[test]
    fn the_call_the_cursor_is_inside_is_named_by_reading_backwards() {
        assert_eq!(callee_in("let x = work(").as_deref(), Some("work"));
        assert_eq!(callee_in("let x = work(1, ").as_deref(), Some("work"));
        // Whitespace between the name and its bracket, and a call written over
        // several lines.
        assert_eq!(
            callee_in("let x = work (\n    1,\n    ").as_deref(),
            Some("work")
        );
        // An argument that is itself a finished call does not become the answer.
        assert_eq!(
            callee_in("let x = work(other(1), ").as_deref(),
            Some("work")
        );
        // The innermost unclosed call wins.
        assert_eq!(callee_in("let x = work(other(").as_deref(), Some("other"));
        assert_eq!(callee_in("let x = work(1, (2, ").as_deref(), Some("work"));
        assert_eq!(callee_in("let x = work(\"(\", ").as_deref(), Some("work"));
    }

    #[test]
    fn a_cursor_that_is_not_inside_a_call_names_nothing() {
        assert_eq!(callee_in("let x = 1 + 2"), None);
        // A finished statement before any unclosed bracket.
        assert_eq!(callee_in("work(1);\nlet x = "), None);
        // A bracket with no name in front of it is not a call.
        assert_eq!(callee_in("let x = ("), None);
    }

    #[test]
    fn a_signature_is_the_declaration_and_the_comment_above_it() {
        let file = "\
/// Does the work.
pub fn work(times: u32) {}
";
        let (label, documentation) = signature_of(file, &declared(2, "rust")).expect("a signature");
        assert_eq!(label, "pub fn work(times: u32) {}");
        assert_eq!(documentation.as_deref(), Some("Does the work."));
    }
}
