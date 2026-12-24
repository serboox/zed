use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use editor::Editor;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, Styled as _, Task, TaskExt as _, Window, div,
};
use language::{Buffer, BufferSnapshot, LanguageServerId, PointUtf16, point_to_lsp, text_diff};
use project::{
    CodeAction, InProcessCodeActionContext, InProcessCodeActions, LspAction, WorktreeId,
    register_in_process_code_actions,
};
use semantic_index::definitions::{Announced, Standing};
use semantic_index::dependencies::{Asker, Dependencies, LookedFor};
use semantic_index::go_packages::{self, GoModules};
use semantic_index::includes::{IncludeGraph, Reached};
use semantic_index::meaning::{Abroad, Meaning, Meant};
use semantic_index::modules;
use semantic_index::per_language::declares_a_type;
use semantic_index::receivers::{ParsedText, Surroundings};
use semantic_index::said::said_in_text;
use semantic_index::symbols::Symbols;
use semantic_index::unknown_names::{
    self, Imported, UnknownName, UnknownNames, Use, WrittenImport, imports_written_in, is_a_script,
    is_of_the_page,
};
use util::ResultExt as _;
use workspace::Workspace;
use workspace::notifications::NotificationId;
use workspace::notifications::simple_message_notification::MessageNotification;
use zed_actions::editor::AddMissingImports;

use crate::index_semantics::{LONGEST_TEXT_READ_FOR_ITS_SCOPES, language_of, path_of, word_at};
use crate::the_import_line::{self, Import, Insertion};
use crate::{Definition, GlobalSymbolIndexes, LookingForGoPackages, State, SymbolIndex};

/// How many places one name is offered to be imported from.
const MOST_OFFERED: usize = 8;

/// How many names a selection is told about at once.
const MOST_NAMES_IN_A_SELECTION: usize = 5;

/// A name declared more often than this is a habit of the project, and says nothing about
/// where it is to be imported from.
const MOST_OF_ONE_NAME: usize = 200;

/// How many files that use a name are read for the way they import it.
const MOST_FILES_READ: usize = 40;

/// The id these actions are filed under. There is no server behind it, as with the symbols
/// of the project.
const IMPORTS_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1023);

/// Offers to import a name that a file uses and neither declares nor imports, out of the
/// project's own index and with no language server.
pub fn init(cx: &mut App) {
    register_in_process_code_actions(Arc::new(ImportsOfUnknownNames), cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(add_missing_imports);
    })
    .detach();
}

struct ImportsOfUnknownNames;

impl InProcessCodeActions for ImportsOfUnknownNames {
    fn server_id(&self) -> LanguageServerId {
        IMPORTS_SERVER_ID
    }

    fn code_actions(
        &self,
        _context: &InProcessCodeActionContext,
        buffer: &Entity<Buffer>,
        range: Range<PointUtf16>,
        cx: &mut App,
    ) -> Task<Vec<CodeAction>> {
        let snapshot = buffer.read(cx).snapshot();
        let range =
            snapshot.point_utf16_to_offset(range.start)..snapshot.point_utf16_to_offset(range.end);
        if range.is_empty() && word_at(&snapshot, range.start).is_none() {
            return Task::ready(Vec::new());
        }
        let file = buffer.read(cx).file().and_then(|file| file.as_local());
        let Some(abs_path) = file.map(|file| file.abs_path(cx)) else {
            return Task::ready(Vec::new());
        };
        let Ok(looking) = LookingForImports::for_buffer(buffer, cx) else {
            return Task::ready(Vec::new());
        };
        cx.background_spawn(async move {
            looking
                .offered_at(range, &snapshot, &abs_path)
                .log_err()
                .unwrap_or_default()
        })
    }
}

/// A name that a file lacks, and where it can be imported from, the likeliest first.
#[derive(Debug, Clone)]
struct Missing {
    name: String,
    written: Vec<Range<usize>>,
    candidates: Vec<Import>,
    /// Something this cannot look into may explain the name.
    is_doubtful: bool,
}

/// Everything it takes to find where the names that a file lacks come from, to be done away
/// from the foreground thread: the file is parsed, and others are read.
pub(crate) struct LookingForImports {
    pub(crate) kept_at: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) go_modules: Option<Arc<GoModules>>,
    pub(crate) includes: Option<Arc<IncludeGraph>>,
    /// `None` for a project that is not trusted.
    pub(crate) dependencies: Option<Arc<Dependencies>>,
    pub(crate) asker: Asker,
    /// Relative to the root.
    pub(crate) path: String,
    pub(crate) language: String,
    pub(crate) is_the_index_ready: bool,
}

impl LookingForImports {
    pub(crate) fn for_buffer(buffer: &Entity<Buffer>, cx: &mut App) -> Result<Self, &'static str> {
        const NOT_OF_THE_PROJECT: &str = "Imports are added to the files of a project alone";
        let worktree_id = buffer.read(cx).file().map(|file| file.worktree_id(cx));
        let index = worktree_id
            .and_then(|worktree_id| index_over(worktree_id, cx))
            .ok_or(NOT_OF_THE_PROJECT)?;
        let path = path_of(buffer, cx).ok_or(NOT_OF_THE_PROJECT)?;
        let language = language_of(index.read(cx), buffer, cx)
            .filter(|language| unknown_names::are_told_for(language))
            .ok_or("Imports are not known for the language of this file")?;
        if buffer.read(cx).len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
            return Err("This file is too long to look for what it lacks");
        }
        let dependencies = crate::dependencies_for(&index, cx);
        let index = index.read(cx);
        Ok(Self {
            kept_at: index.kept_at.clone().ok_or(NOT_OF_THE_PROJECT)?,
            root: index.root.clone(),
            go_modules: index.go_modules.clone(),
            includes: index.includes.clone(),
            dependencies,
            asker: index.asker(&path, &language),
            path,
            language,
            is_the_index_ready: matches!(index.state, State::Ready { .. }),
        })
    }

    fn missing_in(
        &self,
        text: &str,
        is_asked_about: impl Fn(&UnknownName) -> bool,
    ) -> Result<Vec<Missing>> {
        let UnknownNames {
            mut names,
            taken_whole,
        } = UnknownNames::in_text(&self.language, text)?;
        names.retain(is_asked_about);
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let store = Symbols::open_for_reading(&self.kept_at)?;
        store.in_one_reading(|store| {
            let search = Search::new(self, store, text, taken_whole)?;
            let mut missing = Vec::new();
            for name in names {
                missing.extend(search.looked_up(name)?);
            }
            Ok(missing)
        })
    }

    fn offered_at(
        &self,
        range: Range<usize>,
        snapshot: &BufferSnapshot,
        abs_path: &Path,
    ) -> Result<Vec<CodeAction>> {
        let text = snapshot.text();
        let is_touched =
            |written: &Range<usize>| written.start <= range.end && range.start <= written.end;
        let missing = self.missing_in(&text, |name| name.written.iter().any(is_touched))?;
        let mut offered = Vec::new();
        for missing in missing.iter().take(MOST_NAMES_IN_A_SELECTION) {
            let Some(written) = missing.written.iter().find(|written| is_touched(written)) else {
                continue;
            };
            for import in &missing.candidates {
                let Some(insertion) = import.insertion(&self.language, &text) else {
                    continue;
                };
                let Insertion { at, text } = &insertion;
                let edits = [(*at..*at, text.as_str())];
                let Some(edit) = as_a_workspace_edit(edits, snapshot, abs_path) else {
                    continue;
                };
                offered.push(CodeAction {
                    server_id: IMPORTS_SERVER_ID,
                    range: snapshot.anchor_before(written.start)
                        ..snapshot.anchor_after(written.end),
                    lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                        title: title_of(&missing.name, import),
                        kind: Some(lsp::CodeActionKind::QUICKFIX),
                        edit: Some(edit),
                        ..Default::default()
                    })),
                    // The whole edit is in the action, and there is no server to ask for more.
                    resolved: true,
                });
            }
        }
        Ok(offered)
    }

    /// Imports every name with one place to come from, and tells of the others.
    pub(crate) fn all_added_to(&self, text: &str) -> Result<Added> {
        let mut added = Added::default();
        let mut after = text.to_string();
        let mut brought = HashSet::new();
        for missing in self.missing_in(text, |_| true)? {
            match missing.candidates.as_slice() {
                [only] if !missing.is_doubtful => {
                    // One header may declare several of the names.
                    if brought.insert(only.clone()) {
                        let Some(insertion) = only
                            .insertion(&self.language, &after)
                            .filter(|insertion| after.is_char_boundary(insertion.at))
                        else {
                            added.nowhere.insert(missing.name);
                            continue;
                        };
                        after.insert_str(insertion.at, &insertion.text);
                    }
                    added.imported.insert(missing.name);
                }
                [] => {
                    if !missing.is_doubtful {
                        added.nowhere.insert(missing.name);
                    }
                }
                several => {
                    let places: Vec<&str> = several.iter().map(Import::comes_from).collect();
                    added
                        .unclear
                        .insert(format!("{} ({})", missing.name, listed(&places, 3)));
                }
            }
        }
        added.edits = text_diff(text, &after);
        added.after = after;
        Ok(added)
    }
}

pub(crate) fn index_over(worktree_id: WorktreeId, cx: &App) -> Option<Entity<SymbolIndex>> {
    cx.try_global::<GlobalSymbolIndexes>()?
        .0
        .values()
        .map(|(index, _)| index)
        .find(|index| index.read(cx).worktree_id == Some(worktree_id))
        .cloned()
}

fn title_of(name: &str, import: &Import) -> String {
    match import {
        Import::Python {
            module,
            what: Imported::TheModule,
            known_as,
        } => match module.split('.').next() == Some(known_as.as_str()) {
            true => format!("Import `{module}`"),
            false => format!("Import `{module}` as `{known_as}`"),
        },
        Import::Go { path, .. } if path == name => format!("Import `{path}`"),
        _ => format!("Import `{name}` from `{}`", import.comes_from()),
    }
}

pub(crate) fn as_a_workspace_edit<'a>(
    edits: impl IntoIterator<Item = (Range<usize>, &'a str)>,
    snapshot: &BufferSnapshot,
    abs_path: &Path,
) -> Option<lsp::WorkspaceEdit> {
    let place = |at: usize| point_to_lsp(snapshot.offset_to_point_utf16(at));
    let edits = edits
        .into_iter()
        .map(|(range, text)| lsp::TextEdit {
            range: lsp::Range::new(place(range.start), place(range.end)),
            new_text: text.to_string(),
        })
        .collect();
    let uri = lsp::Uri::from_file_path(abs_path).ok()?;
    Some(lsp::WorkspaceEdit {
        changes: Some([(uri, edits)].into_iter().collect()),
        ..Default::default()
    })
}

/// What a file got imported, and the names left for its reader.
#[derive(Debug, Default)]
pub(crate) struct Added {
    edits: Vec<(Range<usize>, Arc<str>)>,
    pub(crate) after: String,
    imported: BTreeSet<String>,
    unclear: BTreeSet<String>,
    nowhere: BTreeSet<String>,
}

impl Added {
    fn told(&self) -> Vec<String> {
        const MOST_NAMES_TOLD: usize = 12;
        let mut lines = Vec::new();
        for (about, names) in [
            ("Imported", &self.imported),
            (
                "Left to choose with the code actions of the name:",
                &self.unclear,
            ),
            ("Nothing to import was found for", &self.nowhere),
        ] {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            if !names.is_empty() {
                lines.push(format!("{about} {}", listed(&names, MOST_NAMES_TOLD)));
            }
        }
        if lines.is_empty() {
            lines.push("Every name in this file is declared or imported".to_string());
        }
        lines
    }
}

fn listed(names: &[&str], most: usize) -> String {
    let shown = names.get(..most).unwrap_or(names).join(", ");
    match names.len().checked_sub(most) {
        None | Some(0) => shown,
        Some(more) => format!("{shown} and {more} more"),
    }
}

fn add_missing_imports(
    workspace: &mut Workspace,
    _: &AddMissingImports,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return;
    };
    if editor.read(cx).read_only(cx) {
        return;
    }
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return say(
            workspace,
            vec!["Open one file to add its missing imports".to_string()],
            cx,
        );
    };
    let looking = match LookingForImports::for_buffer(&buffer, cx) {
        Ok(looking) if looking.is_the_index_ready => looking,
        Ok(_) => {
            let why_not = "The index of the project is still being built, try again in a moment";
            return say(workspace, vec![why_not.to_string()], cx);
        }
        Err(why_not) => return say(workspace, vec![why_not.to_string()], cx),
    };
    let snapshot = buffer.read(cx).snapshot();
    let adding = cx.background_spawn({
        let snapshot = snapshot.clone();
        async move { looking.all_added_to(&snapshot.text()) }
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let added = adding.await;
        workspace.update(cx, |workspace, cx| {
            let added = match added {
                Ok(added) => added,
                Err(error) => {
                    log::error!("adding the missing imports: {error:#}");
                    let told = format!("The missing imports could not be added: {error}");
                    return say(workspace, vec![told], cx);
                }
            };
            if !added.edits.is_empty() {
                buffer.update(cx, |buffer, cx| {
                    // A step of its own to undo, however soon after a paste.
                    buffer.finalize_last_transaction();
                    buffer.start_transaction();
                    let edits = added.edits.iter().map(|(range, text)| {
                        let range =
                            snapshot.anchor_before(range.start)..snapshot.anchor_before(range.end);
                        (range, text.clone())
                    });
                    buffer.edit(edits, None, cx);
                    buffer.end_transaction(cx);
                    buffer.finalize_last_transaction();
                });
            }
            say(workspace, added.told(), cx);
        })
    })
    .detach_and_log_err(cx);
}

fn say(workspace: &mut Workspace, lines: Vec<String>, cx: &mut Context<Workspace>) {
    let id = NotificationId::unique::<AddMissingImports>();
    workspace.dismiss_notification(&id, cx);
    let lines: Vec<SharedString> = lines.into_iter().map(Into::into).collect();
    workspace.show_notification(id, cx, |cx| {
        cx.new(|cx| {
            MessageNotification::new_from_builder(cx, move |_, _| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(lines.iter().map(|line| {
                        let selector = line.to_string();
                        div().debug_selector(move || selector).child(line.clone())
                    }))
                    .into_any_element()
            })
        })
    });
}

/// How likely one place is, less being more: of the same module or package root, near the
/// top of it, and used by other files of the project already.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    is_of_another_root: bool,
    segments: usize,
    used: usize,
    comes_from: String,
}

/// What `Rank::used` is for a place that no other file imports from.
const UNUSED: usize = usize::MAX;

#[derive(Debug, Default)]
struct Offers {
    found: Vec<(Rank, Import)>,
    is_doubtful: bool,
}

impl Offers {
    /// `used` is the place of it among those that other files import the name from.
    fn add(&mut self, import: Import, is_of_this_root: bool, used: Option<usize>) {
        let comes_from = import.comes_from();
        let segments = match &import {
            Import::Rust { .. } => comes_from.split("::").count(),
            Import::Java(_) | Import::Python { .. } => comes_from.split('.').count(),
            Import::Go { .. } | Import::Script { .. } | Import::Include(_) => comes_from
                .split('/')
                .filter(|segment| !matches!(*segment, "" | "."))
                .count(),
        };
        let rank = Rank {
            is_of_another_root: !is_of_this_root,
            segments,
            used: used.unwrap_or(UNUSED),
            comes_from: comes_from.to_string(),
        };
        match self.found.iter_mut().find(|(_, known)| *known == import) {
            Some((known, _)) => *known = known.clone().min(rank),
            None => self.found.push((rank, import)),
        }
    }

    fn has(&self, import: &Import) -> bool {
        self.found.iter().any(|(_, known)| known == import)
    }

    /// Leaves out `shop.stock.shelf` where others take the name from `shop.stock`, which
    /// hands it on.
    fn keep_the_way_it_is_used(&mut self, separator: char) {
        let used: Vec<String> = self
            .found
            .iter()
            .filter(|(rank, _)| rank.used != UNUSED)
            .map(|(rank, _)| format!("{}{separator}", rank.comes_from))
            .collect();
        self.found.retain(|(rank, _)| {
            rank.used != UNUSED
                || !used
                    .iter()
                    .any(|parent| rank.comes_from.starts_with(parent.as_str()))
        });
    }
}

enum Explained {
    Fully,
    /// By something taken in whole that cannot be looked into.
    Perhaps,
    No,
}

/// One search for all the names of one text.
struct Search<'a> {
    asked: &'a LookingForImports,
    store: &'a Symbols,
    text: &'a str,
    taken_whole: Vec<String>,
    surroundings: Surroundings<'a>,
    parsed: Option<ParsedText>,
    own_imports: Vec<WrittenImport>,
    /// The paths of the `use` lines of a Rust file.
    own_uses: HashSet<String>,
    reached: Option<Reached>,
    written_by_others: RefCell<HashMap<String, Rc<Vec<WrittenImport>>>>,
}

impl<'a> Search<'a> {
    fn new(
        asked: &'a LookingForImports,
        store: &'a Symbols,
        text: &'a str,
        taken_whole: Vec<String>,
    ) -> Result<Self> {
        let language = asked.language.as_str();
        let includes = asked.includes.as_deref();
        let open = Some((asked.path.as_str(), text));
        let own_uses = the_import_line::grammar(language)
            .filter(|_| language == "rust")
            .and_then(|grammar| modules::imports_of(text.as_bytes(), &grammar))
            .map(|(named, _)| named.into_values().collect())
            .unwrap_or_default();
        Ok(Self {
            asked,
            store,
            text,
            taken_whole,
            surroundings: Surroundings::new(&asked.root, open, asked.go_modules.as_deref())
                .with_includes(includes),
            parsed: match language {
                "java" | "rust" => ParsedText::read(language, text.to_string())?,
                _ => None,
            },
            own_imports: match language == "python" || is_a_script(language) {
                true => imports_written_in(language, text),
                false => Vec::new(),
            },
            own_uses,
            reached: includes
                .filter(|_| matches!(language, "c" | "cpp"))
                .map(|includes| includes.reached_from(&asked.path, &said_in_text(language, text))),
            written_by_others: RefCell::default(),
        })
    }

    /// `None` for a name that is known after all.
    fn looked_up(&self, name: UnknownName) -> Result<Option<Missing>> {
        let offers = match self.asked.language.as_str() {
            "go" => self.in_go(&name)?,
            "java" => self.in_java(&name)?,
            "python" => self.in_python(&name)?,
            "rust" => self.in_rust(&name)?,
            "c" | "cpp" => self.in_c(&name)?,
            _ => self.in_a_script(&name)?,
        };
        let Some(Offers {
            mut found,
            mut is_doubtful,
        }) = offers
        else {
            return Ok(None);
        };
        let all = found.len();
        found.retain(|(_, import)| !self.is_imported_already(import));
        // Imported under another name, or not sure to be lacking in the first place.
        is_doubtful |= found.len() < all || (found.is_empty() && name.may_be_known);
        found.sort_by(|(one, _), (other, _)| one.cmp(other));
        found.truncate(MOST_OFFERED);
        Ok(Some(Missing {
            name: name.name,
            written: name.written,
            candidates: found.into_iter().map(|(_, import)| import).collect(),
            is_doubtful,
        }))
    }

    fn is_imported_already(&self, import: &Import) -> bool {
        match import {
            Import::Python { module, what, .. } => self.own_imports.iter().any(|own| {
                own.what == *what
                    && self
                        .python_module_meant(&self.asked.path, &own.module)
                        .as_ref()
                        == Some(module)
            }),
            Import::Script { module, what, .. } => self
                .own_imports
                .iter()
                .any(|own| own.what == *what && own.module == *module),
            Import::Rust { path, .. } => self.own_uses.contains(path),
            _ => false,
        }
    }

    fn declared(&self, name: &str) -> Result<Vec<Definition>> {
        self.store
            .every_declaration(&self.asked.language, name, MOST_OF_ONE_NAME)
    }

    fn is_declared_abroad(&self, from: &str, name: &str) -> bool {
        let abroad = Abroad {
            from: from.to_string(),
            name: name.to_string(),
        };
        self.asked
            .dependencies
            .as_ref()
            .is_some_and(|dependencies| {
                !dependencies
                    .find(&self.asked.asker, &LookedFor::Name(vec![abroad]))
                    .is_empty()
            })
    }

    /// Whether what the file is of, or what it takes in whole, declares the name.
    fn explained(&self, name: &UnknownName) -> Result<Explained> {
        let (Some(parsed), Some(written)) = (&self.parsed, name.written.first()) else {
            return Ok(Explained::No);
        };
        let meaning = Meaning::new(self.store, &self.surroundings, &self.asked.path, parsed);
        let among = match meaning.of(written.start)? {
            Meant::This(_)
            | Meant::Outside {
                for_certain: true, ..
            } => return Ok(Explained::Fully),
            Meant::CannotTell => return Ok(Explained::No),
            Meant::Outside { among, .. } => among,
        };
        let mut explained = Explained::No;
        // One without a name is a crate that would be called so.
        for abroad in among.iter().filter(|abroad| !abroad.name.is_empty()) {
            if self.is_declared_abroad(&abroad.from, &abroad.name) {
                return Ok(Explained::Fully);
            }
            if !self.can_be_looked_into(&abroad.from) {
                explained = Explained::Perhaps;
            }
        }
        Ok(explained)
    }

    /// Whether the sources of a package of the library are here to be read.
    fn can_be_looked_into(&self, package: &str) -> bool {
        match self.asked.language.as_str() {
            "java" => OF_THE_JAVA_LIBRARY
                .iter()
                .find(|(known, _)| *known == package)
                .is_some_and(|(_, class)| self.is_declared_abroad(package, class)),
            _ => {
                let library = package.split("::").next().unwrap_or(package);
                matches!(library, "std" | "core" | "alloc")
                    && self
                        .asked
                        .dependencies
                        .as_ref()
                        .is_some_and(|dependencies| dependencies.has_the_rust_library())
            }
        }
    }

    fn in_go(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let Some(grammar) = go_packages::grammar() else {
            return Ok(None);
        };
        let looking = LookingForGoPackages {
            kept_at: self.asked.kept_at.clone(),
            go_modules: self.asked.go_modules.clone(),
            dependencies: self.asked.dependencies.clone(),
            asker: self.asked.asker.clone(),
            imports: go_packages::imports_of(self.text, grammar),
            qualifier: name.name.clone(),
        };
        if looking.is_no_package(self.store)? {
            return Ok(None);
        }
        let is_of_the_project = |import_path: &str| {
            self.asked
                .go_modules
                .as_ref()
                .is_some_and(|modules| modules.directory_of(import_path).is_some())
        };
        let used = self.store.imported_as("go", &name.name)?;
        let packages = looking.importable(self.store, MOST_OFFERED, |package| {
            if package.offers.is_empty() {
                // Its sources are not here to be asked, and others import it as this.
                return !is_of_the_project(&package.import_path)
                    && used.contains(&package.import_path);
            }
            name.members
                .iter()
                .all(|member| package.offers.iter().any(|one| one.name == *member))
        })?;
        if packages.iter().any(|package| package.is_imported) {
            return Ok(None);
        }
        let mut offers = Offers {
            is_doubtful: !self.taken_whole.is_empty(),
            ..Offers::default()
        };
        for package in packages {
            let path = package.import_path;
            let says_its_name = go_packages::package_name_of(&path) == Some(name.name.as_str());
            let is_of_this_root = is_of_the_project(&path);
            let used = used.iter().position(|used| *used == path);
            let alias = (!says_its_name).then(|| name.name.clone());
            offers.add(Import::Go { path, alias }, is_of_this_root, used);
        }
        Ok(Some(offers))
    }

    fn in_java(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let mut offers = Offers::default();
        match self.explained(name)? {
            Explained::Fully => return Ok(None),
            Explained::Perhaps => offers.is_doubtful = true,
            Explained::No => {}
        }
        let own_package = the_import_line::java_package_said_in(self.text);
        let is_here = |package: &str| {
            package == own_package || self.taken_whole.iter().any(|taken| taken == package)
        };
        let is_a_test = |path: &str| path.contains("src/test/");
        for one in self.declared(&name.name)? {
            if !declares_a_type(&one.language, &one.kind)
                || is_a_test(&one.path) && !is_a_test(&self.asked.path)
            {
                continue;
            }
            let Some(package) = the_import_line::java_package_of(&self.asked.root, &one) else {
                continue;
            };
            if is_here(&package) {
                return Ok(None);
            }
            offers.add(
                Import::Java(format!("{package}.{}", name.name)),
                share_a_root(&own_package, &package),
                None,
            );
        }
        let used = self.store.imported_as("java", &name.name)?;
        for (at, path) in used.into_iter().enumerate() {
            let package = path.rsplit_once('.').map_or("", |(package, _)| package);
            if is_here(package) {
                return Ok(None);
            }
            let is_of_this_root = share_a_root(&own_package, package);
            offers.add(Import::Java(path), is_of_this_root, Some(at));
        }
        if offers.found.is_empty() {
            for (package, _) in OF_THE_JAVA_LIBRARY {
                if self.is_declared_abroad(package, &name.name) {
                    offers.add(
                        Import::Java(format!("{package}.{}", name.name)),
                        false,
                        None,
                    );
                }
            }
        }
        Ok(Some(offers))
    }

    fn in_rust(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let LookingForImports { root, path, .. } = self.asked;
        let known_as = name.name.as_str();
        let import_of = |path: String| Import::Rust {
            path,
            known_as: known_as.to_string(),
            within: name.within.clone(),
        };
        let is_a_test = !name.within.is_empty()
            || ["tests", "benches", "examples"]
                .iter()
                .any(|kind| path.split('/').any(|part| part == *kind));
        if name.uses.contains(&Use::Qualifier)
            && the_import_line::can_name_the_crate(root, path, known_as, true)
        {
            return Ok(None);
        }
        let mut offers = Offers::default();
        let declared = self.declared(known_as)?;
        if name.uses.contains(&Use::Macro) {
            // What `macro_rules!` declares is in scope in ways that no import tells of.
            offers.is_doubtful = declared.iter().any(|one| one.kind == "macro_definition");
        } else if !name.uses.contains(&Use::Derive) {
            match self.explained(name)? {
                Explained::Fully => return Ok(None),
                Explained::Perhaps => offers.is_doubtful = true,
                Explained::No => {}
            }
            for one in &declared {
                if one.owner.is_some() || !can_be_used_as_rust_does(one, &name.uses) {
                    continue;
                }
                let Some(whole) = the_import_line::rust_path_of(root, one, path) else {
                    continue;
                };
                let module = whole.rsplit_once("::").map_or("", |(module, _)| module);
                if self.taken_whole.iter().any(|taken| taken == module) {
                    return Ok(None);
                }
                let is_of_this_crate = whole.starts_with("crate::");
                offers.add(import_of(whole), is_of_this_crate, None);
            }
        }
        let used = self.store.imported_as("rust", known_as)?;
        for (at, means) in used.into_iter().enumerate() {
            let Some((first, _)) = means.split_once("::") else {
                continue;
            };
            // Which crate the `crate` of another file is, its line does not say.
            let is_of_this_crate = first == "crate";
            let means_the_same_here = !matches!(first, "crate" | "self" | "super")
                && the_import_line::can_name_the_crate(root, path, first, is_a_test);
            let import = import_of(means);
            if means_the_same_here || offers.has(&import) {
                offers.add(import, is_of_this_crate, Some(at));
            }
        }
        let may_be_of_the_library = !name.uses.contains(&Use::Macro)
            && !name.uses.contains(&Use::Derive)
            && offers.found.is_empty();
        if may_be_of_the_library {
            let is_a_module = known_as.starts_with(char::is_lowercase);
            for module in OF_THE_RUST_LIBRARY {
                if is_a_module {
                    let is_the_one = module.strip_prefix("std::") == Some(known_as)
                        && name.uses.contains(&Use::Qualifier);
                    if is_the_one {
                        offers.add(import_of(module.to_string()), false, None);
                    }
                } else if self.is_declared_abroad(module, known_as) {
                    offers.add(import_of(format!("{module}::{known_as}")), false, None);
                }
            }
        }
        Ok(Some(offers))
    }

    fn in_python(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let LookingForImports { root, path, .. } = self.asked;
        let known_as = name.name.as_str();
        let own_module = the_import_line::python_module(root, path);
        let import_of = |module: String, what: Imported| Import::Python {
            module,
            what,
            known_as: known_as.to_string(),
        };
        let of_this_root = |module: &str| {
            own_module
                .as_ref()
                .is_some_and(|own| own.split('.').next() == module.split('.').next())
        };
        let taken_whole: Vec<Option<String>> = self
            .taken_whole
            .iter()
            .map(|written| self.python_module_meant(path, written))
            .collect();
        let mut offers = Offers::default();
        let is_private = known_as.starts_with('_');
        for one in self.declared(known_as)? {
            if one.owner.is_some() || is_private || is_a_python_test(&one.path) {
                continue;
            }
            let Some(module) = the_import_line::python_module_of(root, &one) else {
                continue;
            };
            if Some(&module) == own_module.as_ref() {
                continue;
            }
            if taken_whole.iter().flatten().any(|taken| *taken == module) {
                return Ok(None);
            }
            let is_of_this_root = of_this_root(&module);
            let what = Imported::Named(known_as.to_string());
            offers.add(import_of(module, what), is_of_this_root, None);
        }
        if name.uses.contains(&Use::Qualifier) {
            for file in [format!("{known_as}.py"), format!("{known_as}/__init__.py")] {
                for file in self.store.files_called(&file)? {
                    let Some(module) = the_import_line::python_module(root, &file) else {
                        continue;
                    };
                    if Some(&module) == own_module.as_ref()
                        || !self.is_python_module_with(&file, &name.members)?
                    {
                        continue;
                    }
                    let is_of_this_root = of_this_root(&module);
                    let import = match module.rsplit_once('.') {
                        Some((package, _)) => {
                            import_of(package.to_string(), Imported::Named(known_as.to_string()))
                        }
                        None => import_of(module, Imported::TheModule),
                    };
                    offers.add(import, is_of_this_root, None);
                }
            }
        }
        let used = self.imported_by_others(known_as, |file, import| {
            let module = self.python_module_meant(file, &import.module)?;
            // A package that takes a name from below itself hands it on.
            let is_handed_on = file.ends_with("/__init__.py")
                && the_import_line::python_module(root, file)
                    .is_some_and(|package| module.starts_with(&format!("{package}.")));
            let is_of_others = Some(&module) != own_module.as_ref() && !is_handed_on;
            is_of_others.then(|| import_of(module, import.what.clone()))
        })?;
        for (at, import) in used.into_iter().enumerate() {
            let is_of_this_root = of_this_root(import.comes_from());
            offers.add(import, is_of_this_root, Some(at));
        }
        offers.keep_the_way_it_is_used('.');

        if offers.found.is_empty() {
            let is_a_module = name.uses.contains(&Use::Qualifier)
                && MODULES_OF_THE_PYTHON_LIBRARY.contains(&known_as);
            if is_a_module {
                offers.add(
                    import_of(known_as.to_string(), Imported::TheModule),
                    false,
                    None,
                );
            }
            for (module, names) in OF_THE_PYTHON_LIBRARY {
                if names.contains(&known_as) {
                    let what = Imported::Named(known_as.to_string());
                    offers.add(import_of(module.to_string(), what), false, None);
                }
            }
        }
        // What `from module import *` brings is told for a module of the project alone.
        for module in &taken_whole {
            let is_of_the_project = match module {
                Some(module) => self.is_a_python_module_of_the_project(module)?,
                None => false,
            };
            offers.is_doubtful |= !is_of_the_project;
        }
        Ok(Some(offers))
    }

    fn is_a_python_module_of_the_project(&self, module: &str) -> Result<bool> {
        let path = module.replace('.', "/");
        Ok(!self.store.files_called(&format!("{path}.py"))?.is_empty()
            || !self
                .store
                .files_called(&format!("{path}/__init__.py"))?
                .is_empty())
    }

    /// Whether the file at `path` has all of these: declared, imported, or a module below it.
    fn is_python_module_with(&self, path: &str, members: &[String]) -> Result<bool> {
        let mut has: HashSet<String> = self
            .store
            .in_file(path)?
            .into_iter()
            .filter(|one| one.owner.is_none())
            .map(|one| one.name)
            .collect();
        has.extend(
            self.written_in(path)
                .iter()
                .map(|import| import.binds.clone()),
        );
        let below = path.strip_suffix("/__init__.py");
        let is_below = |member: &String| {
            below.is_some_and(|package| {
                let module = self.asked.root.join(package).join(member);
                module.with_extension("py").is_file() || module.is_dir()
            })
        };
        Ok(members
            .iter()
            .all(|member| has.contains(member) || is_below(member)))
    }

    /// The whole module that `written` stands for in the Python file at `path`: `.stock` in
    /// `shop/till.py` is `shop.stock`.
    fn python_module_meant(&self, path: &str, written: &str) -> Option<String> {
        let below = written.trim_start_matches('.');
        let dots = written.len() - below.len();
        if dots == 0 {
            return Some(written.to_string());
        }
        let own = the_import_line::python_module(&self.asked.root, path)?;
        let mut package: Vec<&str> = own.split('.').collect();
        let climbs = match path.ends_with("/__init__.py") {
            true => dots - 1,
            false => dots,
        };
        for _ in 0..climbs {
            package.pop()?;
        }
        package.extend(Some(below).filter(|below| !below.is_empty()));
        (!package.is_empty()).then(|| package.join("."))
    }

    fn in_a_script(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let LookingForImports { root, path, .. } = self.asked;
        let known_as = name.name.as_str();
        let import_of = |module: String, what: Imported| Import::Script {
            module,
            what,
            known_as: known_as.to_string(),
        };
        let mut offers = Offers {
            is_doubtful: is_of_the_page(known_as),
            ..Offers::default()
        };
        let is_used_as_a_value = name.uses.iter().any(|how| *how != Use::Type);
        let mut looked_at = HashSet::new();
        for one in self.declared(known_as)? {
            let is_a_type_alone = matches!(
                one.kind.as_str(),
                "interface_declaration" | "type_alias_declaration"
            );
            if looked_at.len() == MOST_FILES_READ {
                break;
            }
            if one.path == *path
                || is_a_script_test(&one.path)
                || is_a_type_alone && is_used_as_a_value
                || !looked_at.insert(one.path.clone())
            {
                continue;
            }
            let Some(what) = the_import_line::script_offers(root, &one.path, known_as) else {
                // What a `.d.ts` declares and does not export is there for every file.
                if one.path.ends_with(".d.ts") {
                    return Ok(None);
                }
                continue;
            };
            if let Some(module) =
                the_import_line::script_module_of(root, &one.path, path, self.text)
            {
                offers.add(import_of(module, what), true, None);
            }
        }
        let used = self.imported_by_others(known_as, |file, import| {
            let module = match import.module.starts_with('.') {
                true => {
                    let target = self.script_meant(file, &import.module)?;
                    let its_directory = the_import_line::directory_of(file);
                    let is_handed_on = the_import_line::is_an_index_of_scripts(file)
                        && (its_directory.is_empty()
                            || target.starts_with(&format!("{its_directory}/")));
                    if target == *path || is_handed_on {
                        return None;
                    }
                    the_import_line::script_module_of(root, &target, path, self.text)?
                }
                false => import.module.clone(),
            };
            Some(import_of(module, import.what.clone()))
        })?;
        for (at, import) in used.into_iter().enumerate() {
            let is_of_this_root = import.comes_from().starts_with(['.', '~', '#', '/'])
                || import.comes_from().starts_with("@/");
            offers.add(import, is_of_this_root, Some(at));
        }
        offers.keep_the_way_it_is_used('/');
        Ok(Some(offers))
    }

    /// The file that a relative import in the script at `path` is of.
    fn script_meant(&self, path: &str, module: &str) -> Option<String> {
        let mut parts: Vec<&str> = the_import_line::directory_of(path)
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        for part in module.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                named => parts.push(named),
            }
        }
        let target = parts.join("/");
        // `./shelf.js` is how a built `shelf.ts` is named.
        let stem = the_import_line::without_a_script_ending(&target);
        [target.as_str(), stem]
            .into_iter()
            .flat_map(|stem| {
                the_import_line::ENDINGS_OF_SCRIPTS
                    .iter()
                    .flat_map(move |ending| {
                        [format!("{stem}{ending}"), format!("{stem}/index{ending}")]
                    })
            })
            .find(|path| self.asked.root.join(path).is_file())
    }

    /// What other files of the project give this name to, the most usual first. `resolved`
    /// says what an import of the file at a path is in this one.
    fn imported_by_others(
        &self,
        name: &str,
        resolved: impl Fn(&str, &WrittenImport) -> Option<Import>,
    ) -> Result<Vec<Import>> {
        let mut paths: Vec<String> = Vec::new();
        for (path, _) in self.store.occurrences_named(&self.asked.language, name)? {
            if path != self.asked.path && paths.last() != Some(&path) {
                paths.push(path);
            }
        }
        paths.truncate(MOST_FILES_READ);
        let mut counted: Vec<(usize, Import)> = Vec::new();
        for path in paths {
            for import in self.written_in(&path).iter() {
                if import.binds != name {
                    continue;
                }
                let Some(import) = resolved(&path, import) else {
                    continue;
                };
                match counted.iter_mut().find(|(_, known)| *known == import) {
                    Some((times, _)) => *times += 1,
                    None => counted.push((1, import)),
                }
            }
        }
        counted.sort_by_key(|(times, _)| Reverse(*times));
        Ok(counted.into_iter().map(|(_, import)| import).collect())
    }

    /// The imports of another file, which is read once for all the names.
    fn written_in(&self, path: &str) -> Rc<Vec<WrittenImport>> {
        if let Some(known) = self.written_by_others.borrow().get(path) {
            return known.clone();
        }
        let language =
            semantic_index::languages::claiming(path).unwrap_or(self.asked.language.as_str());
        let written = std::fs::read_to_string(self.asked.root.join(path))
            .ok()
            .filter(|text| text.len() <= LONGEST_TEXT_READ_FOR_ITS_SCOPES)
            .map(|text| imports_written_in(language, &text))
            .unwrap_or_default();
        let written = Rc::new(written);
        self.written_by_others
            .borrow_mut()
            .insert(path.to_string(), written.clone());
        written
    }

    fn in_c(&self, name: &UnknownName) -> Result<Option<Offers>> {
        let (Some(includes), Some(reached)) = (&self.asked.includes, &self.reached) else {
            return Ok(None);
        };
        let mut declared =
            self.store
                .declared_or_announced(&self.asked.language, &name.name, MOST_OF_ONE_NAME)?;
        let is_seen = |one: &Definition| one.path == self.asked.path || reached.contains(&one.path);
        if declared.iter().any(is_seen) {
            return Ok(None);
        }
        if name.uses.contains(&Use::Qualifier) {
            declared.retain(|one| declares_a_type(&one.language, &one.kind));
            // A namespace, and no header is the one that declares it.
            if declared.is_empty() {
                return Ok(None);
            }
        } else {
            let opened = namespaces_opened_in(self.text);
            declared.retain(|one| match (&name.scope, &one.owner) {
                (Some(scope), Some(owner)) => scope == owner,
                (Some(_), None) => false,
                (None, Some(owner)) => opened.contains(owner.as_str()),
                (None, None) => true,
            });
        }
        let own_root = self.asked.path.split('/').next();
        let mut offers = Offers::default();
        for header in headers_declaring(self.store, declared)? {
            let spelled = includes.spelled_from(&self.asked.path, &header);
            let is_of_this_root = header.split('/').next() == own_root;
            offers.add(Import::Include(spelled), is_of_this_root, None);
        }
        // The headers of others declare more than anybody has read, and a name inside
        // another one is known with that.
        offers.is_doubtful =
            offers.found.is_empty() && (name.scope.is_some() || !reached.outside.is_empty());
        Ok(Some(offers))
    }
}

impl SymbolIndex {
    /// The include for a C or C++ name that was written in the file at `written_in`, where
    /// it has none of it yet and one header declares the name.
    pub(crate) fn include_of(
        &self,
        declared: &Definition,
        written_in: &str,
        text: &str,
    ) -> Option<Insertion> {
        let includes = self.includes.as_ref()?;
        let language = self
            .language_of(Path::new(written_in))
            .filter(|language| matches!(language.as_str(), "c" | "cpp"))?;
        let reached = includes.reached_from(written_in, &said_in_text(&language, text));
        let headers = self.asked(|store| {
            let mut all =
                store.declared_or_announced(&language, &declared.name, MOST_OF_ONE_NAME)?;
            all.retain(|one| one.owner == declared.owner);
            let is_seen = |one: &Definition| one.path == written_in || reached.contains(&one.path);
            match all.iter().any(is_seen) {
                true => Ok(Vec::new()),
                false => headers_declaring(store, all),
            }
        })?;
        let header = match headers.as_slice() {
            [only] => only,
            several => several.iter().find(|header| **header == declared.path)?,
        };
        Import::Include(includes.spelled_from(written_in, header)).insertion(&language, text)
    }
}

/// The headers among the files that declare a name of C or C++, but for those that only say
/// that there is such a type.
fn headers_declaring(store: &Symbols, declared: Vec<Definition>) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for one in declared {
        if is_a_header(&one.path) && !is_a_member(store, &one)? {
            found.push(one);
        }
    }
    let only_announces = |one: &Definition| one.standing == Standing::Announces(Announced::Type);
    if !found.iter().all(only_announces) {
        found.retain(|one| !only_announces(one));
    }
    let mut headers: Vec<String> = found.into_iter().map(|one| one.path).collect();
    headers.sort();
    headers.dedup();
    Ok(headers)
}

fn is_a_member(store: &Symbols, one: &Definition) -> Result<bool> {
    if matches!(one.kind.as_str(), "field_declaration" | "field_identifier") {
        return Ok(true);
    }
    let Some(owner) = &one.owner else {
        return Ok(false);
    };
    Ok(store
        .every_declaration(&one.language, owner, MOST_OF_ONE_NAME)?
        .iter()
        .any(|owner| declares_a_type(&owner.language, &owner.kind)))
}

fn is_a_header(path: &str) -> bool {
    [".h", ".hh", ".hpp", ".hxx", ".h++"]
        .iter()
        .any(|ending| path.ends_with(ending))
}

/// The namespaces a C++ text is in or uses, by their last names.
fn namespaces_opened_in(text: &str) -> HashSet<&str> {
    text.split("namespace")
        .skip(1)
        .filter_map(|after| {
            let named = after.trim_start();
            let end = named
                .find(|letter: char| !(letter.is_alphanumeric() || matches!(letter, '_' | ':')))
                .unwrap_or(named.len());
            named.get(..end)
        })
        .flat_map(|named| named.split("::"))
        .filter(|named| !named.is_empty())
        .collect()
}

fn can_be_used_as_rust_does(one: &Definition, uses: &BTreeSet<Use>) -> bool {
    let is_a_type = declares_a_type("rust", &one.kind);
    uses.iter().all(|how| match how {
        Use::Type => is_a_type,
        Use::Qualifier => is_a_type || one.kind == "mod_item",
        Use::Value => matches!(
            one.kind.as_str(),
            "function_item" | "const_item" | "static_item" | "struct_item"
        ),
        Use::Macro | Use::Derive => false,
    })
}

/// Whether two Java packages are of one owner: `com.example.till` and `com.example.stock`.
fn share_a_root(one: &str, other: &str) -> bool {
    const OF_EVERYBODY: &[&str] = &["app", "com", "dev", "edu", "gov", "net", "org"];
    let shared = one
        .split('.')
        .zip(other.split('.'))
        .take_while(|(one, other)| one == other && !one.is_empty())
        .count();
    let first = one.split('.').next().unwrap_or_default();
    match first.len() == 2 || OF_EVERYBODY.contains(&first) {
        true => shared > 1,
        false => shared > 0,
    }
}

fn is_a_python_test(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.starts_with("test_") || file.ends_with("_test.py") || file == "conftest.py"
}

fn is_a_script_test(path: &str) -> bool {
    path.contains(".test.") || path.contains(".spec.") || path.contains("__tests__/")
}

/// The packages of the Java library that most is imported from, each with a class it is
/// known to have: where that is not found, the sources of the package are not here.
const OF_THE_JAVA_LIBRARY: &[(&str, &str)] = &[
    ("java.io", "File"),
    ("java.math", "BigDecimal"),
    ("java.net", "URI"),
    ("java.nio.charset", "Charset"),
    ("java.nio.file", "Path"),
    ("java.sql", "Connection"),
    ("java.text", "DateFormat"),
    ("java.time", "Instant"),
    ("java.util", "List"),
    ("java.util.concurrent", "Executor"),
    ("java.util.concurrent.atomic", "AtomicInteger"),
    ("java.util.function", "Function"),
    ("java.util.regex", "Pattern"),
    ("java.util.stream", "Stream"),
];

const OF_THE_RUST_LIBRARY: &[&str] = &[
    "std::any",
    "std::borrow",
    "std::cell",
    "std::cmp",
    "std::collections",
    "std::env",
    "std::error",
    "std::ffi",
    "std::fmt",
    "std::fs",
    "std::future",
    "std::hash",
    "std::io",
    "std::iter",
    "std::marker",
    "std::mem",
    "std::net",
    "std::ops",
    "std::path",
    "std::pin",
    "std::process",
    "std::rc",
    "std::str",
    "std::sync",
    "std::sync::atomic",
    "std::thread",
    "std::time",
];

/// Python alone has no sources here to be asked what its library declares.
const MODULES_OF_THE_PYTHON_LIBRARY: &[&str] = &[
    "abc",
    "argparse",
    "ast",
    "asyncio",
    "base64",
    "bisect",
    "calendar",
    "collections",
    "concurrent",
    "configparser",
    "contextlib",
    "copy",
    "csv",
    "ctypes",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "email",
    "enum",
    "errno",
    "fnmatch",
    "fractions",
    "functools",
    "gc",
    "getpass",
    "glob",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "locale",
    "logging",
    "math",
    "mimetypes",
    "multiprocessing",
    "operator",
    "os",
    "pathlib",
    "pickle",
    "platform",
    "pprint",
    "queue",
    "random",
    "re",
    "secrets",
    "shlex",
    "shutil",
    "signal",
    "socket",
    "sqlite3",
    "ssl",
    "statistics",
    "string",
    "struct",
    "subprocess",
    "sys",
    "tempfile",
    "textwrap",
    "threading",
    "time",
    "timeit",
    "traceback",
    "types",
    "typing",
    "unittest",
    "urllib",
    "uuid",
    "warnings",
    "weakref",
    "xml",
    "zipfile",
    "zoneinfo",
];

const OF_THE_PYTHON_LIBRARY: &[(&str, &[&str])] = &[
    ("abc", &["ABC", "abstractmethod"]),
    (
        "collections",
        &[
            "Counter",
            "OrderedDict",
            "defaultdict",
            "deque",
            "namedtuple",
        ],
    ),
    ("contextlib", &["contextmanager", "suppress"]),
    ("dataclasses", &["dataclass"]),
    ("datetime", &["timedelta", "timezone"]),
    ("decimal", &["Decimal"]),
    ("enum", &["Enum", "IntEnum", "StrEnum"]),
    (
        "functools",
        &["cached_property", "lru_cache", "partial", "wraps"],
    ),
    ("pathlib", &["Path"]),
    (
        "typing",
        &[
            "Any",
            "ClassVar",
            "Dict",
            "Final",
            "Generic",
            "List",
            "Literal",
            "NamedTuple",
            "Optional",
            "Protocol",
            "TYPE_CHECKING",
            "Tuple",
            "TypeVar",
            "TypedDict",
            "Union",
        ],
    ),
];
