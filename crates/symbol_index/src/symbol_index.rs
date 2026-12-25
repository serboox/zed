use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Priority, Subscription, Task};
use project::running_work::RunningWorkRegistry;
use project::trusted_worktrees::TrustedWorktrees;
use project::worktree_store::WorktreeStore;
use project::{Event as ProjectEvent, PathChange, Project, WorktreeId};
use semantic_index::candidates::{self, AskedFrom, BroughtIn};
pub use semantic_index::definitions::{Definition, kind_in_words};
use semantic_index::dependencies::{
    Asker, Dependencies, LookedFor, MemberAbroad, Toolchains, is_offered_by_its_go_package,
};
use semantic_index::go_packages::{self, GoImport, GoModules};
use semantic_index::implementations::Hierarchy;
use semantic_index::includes::IncludeGraph;
use semantic_index::meaning::{Meaning, Meant, constructors_of};
use semantic_index::receivers::{
    self, MeansTheMember, Members, ParsedText, Surroundings, WhoseMember,
};
use semantic_index::refresh::{self, Refreshed};
use semantic_index::resolution::{WhatItMeans, Where};
use semantic_index::said::said_in_text;
use semantic_index::symbols::{Catalogue, CatalogueChanges, HowDeclared, Symbols};
use semantic_index::walk;
use util::ResultExt as _;
use workspace::Workspace;

pub mod call_hierarchy;
pub mod go_to_test;
mod implement_interface;
pub mod index_semantics;
mod interface_picker;
pub mod missing_imports;
pub mod routes_of_the_project;
pub mod symbol_completions;
pub mod symbols_of_the_project;
mod the_argument;
mod the_import_line;
pub mod unused_names;
mod writing_a_test;

#[cfg(test)]
mod against_a_real_server;
#[cfg(test)]
mod answering_without_a_server;
#[cfg(test)]
mod bringing_the_import_line;
#[cfg(test)]
mod going_to_a_qualified_name;
#[cfg(test)]
mod how_long_the_index_takes;
#[cfg(test)]
mod importing_unknown_names;
#[cfg(test)]
mod names_from_outside_the_project;
#[cfg(test)]
mod python_names_from_ty;

/// Which of four states the index is in, so a caller can tell "nothing
/// matched" from "there is nothing to search yet" apart.
#[derive(Debug, Clone)]
pub enum State {
    /// The project has no local worktree to index, or opening the on-disk
    /// store itself failed before a build could even start.
    NotBuilt,
    /// The first build, or a later whole-project refresh, is running in the
    /// background right now. The catalogue answered from, if any, is the one
    /// left over from before this pass started.
    Building,
    /// Answers are current as of the last pass that finished.
    Ready {
        /// How many symbols the catalogue holds right now.
        symbols: usize,
        /// How many files the *last* pass parsed -- the honest number for
        /// telling a cheap save-triggered refresh from an expensive one.
        files_parsed_last_pass: usize,
    },
    /// The index could not be built at all, and never has been. `reason` is
    /// the error, rendered for a person to read.
    Failed { reason: Arc<str> },
}

/// How long the project has to be quiet before what changed in it is read. A
/// branch switch, a build and a formatter all report their files in several
/// goes.
const QUIET_FOR: Duration = Duration::from_millis(300);

/// How many times in a row that is waited for, so that a project something keeps
/// writing to is read all the same.
const MOST_WAITS: usize = 5;

/// How many named files are looked at one by one. With more of them a look at
/// the whole project is the shorter way.
const MOST_NAMED: usize = 1000;

/// How many files' worth of declarations are put into the catalogue in the
/// foreground, rather than the whole of it being read again in the background.
const MOST_PUT_IN_PLACE: usize = 300;

/// What one background pass over the project is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pass {
    /// The pass a project is opened with. It compares the files with what the
    /// store remembers of them, and reads all of them only where it remembers
    /// nothing worth believing.
    InitialBuild,
    /// Files the project named as changed, added or removed.
    These(Vec<PathBuf>),
    /// Something changed that names no file it is about.
    WholeProject,
}

/// What has changed since the last pass started.
#[derive(Debug, Default)]
struct Waiting {
    paths: HashSet<PathBuf>,
    everything: bool,
}

impl Waiting {
    fn add(&mut self, pass: Pass) {
        match pass {
            Pass::These(paths) => self.paths.extend(paths),
            Pass::InitialBuild | Pass::WholeProject => self.everything = true,
        }
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty() && !self.everything
    }

    fn taken(&mut self) -> Option<Pass> {
        if self.is_empty() {
            return None;
        }
        let Self { paths, everything } = std::mem::take(self);
        Some(match everything || paths.len() > MOST_NAMED {
            true => Pass::WholeProject,
            false => Pass::These(paths.into_iter().collect()),
        })
    }
}

/// One project's symbol index: builds itself once, keeps itself in line with
/// what is saved to disk, and answers name queries from what it has built,
/// without needing a language server running at all.
///
/// This is the wiring the plan's M2 gate is stated against -- that symbol
/// search works with the language server switched off -- not a search
/// surface of its own. A caller reads [`State::state`] to know what an empty
/// answer from [`Self::candidates`] means, and calls [`Self::candidates`] to
/// get one.
pub struct SymbolIndex {
    root: PathBuf,
    worktree_id: Option<WorktreeId>,
    cores: usize,
    state: State,
    catalogue: Option<Catalogue>,
    /// Owned by whichever background pass is presently touching it, and by
    /// nothing else at any other time -- taken out when a pass starts, and
    /// always handed back when it finishes, so two passes can never both hold
    /// a handle to the same file at once.
    writer: Option<Symbols>,
    /// The same store, opened a second time and never written through. Every
    /// question is asked of this one, so that a pass holding `writer` -- which
    /// on a large project is a minute of holding them -- leaves the reader the
    /// answers the last finished pass gave rather than none.
    reader: Option<Symbols>,
    /// Where that store is kept, for a question too long to ask while a reader
    /// waits: it opens the store once more, off the foreground thread.
    kept_at: Option<PathBuf>,
    /// Which import path each directory of the project answers for, read from
    /// the `go.mod` files in the tree. Kept beside the catalogue rather than
    /// worked out per question: it takes a walk of the project, and the
    /// question it answers is asked while a reader holds a modifier key down.
    go_modules: Option<Arc<GoModules>>,
    /// Which C and C++ file includes which, kept for the same reason.
    includes: Option<Arc<IncludeGraph>>,
    /// What the packages this project uses declare. `None` where nobody said
    /// the index may read outside the project at all.
    dependencies: Option<Arc<Dependencies>>,
    /// Taken in the constructor, for asking whether the project is trusted
    /// while the project itself is being updated.
    worktree_store: Entity<WorktreeStore>,
    /// What no pass has looked at yet.
    waiting: Waiting,
    /// Whether anything was added to that since the wait for quiet began.
    is_still_changing: bool,
    /// The wait for quiet, where there is one.
    _quiet: Option<Task<()>>,
    /// The task presently running a pass, held so that dropping this entity
    /// (the project closing) drops it too, rather than a finished background
    /// pass trying to write its result into an entity that is gone.
    _task: Option<Task<()>>,
    _subscription: Subscription,
}

impl SymbolIndex {
    /// Opens (or creates) `project`'s symbol index and starts the first
    /// build in the background. `project` must already have its worktrees;
    /// this reads them once, here, and never again -- see the doc on
    /// [`Self::handle_project_event`] for why a subscription callback must
    /// not do the same.
    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        Self::new_with_index_dir(project, index_directory(), cx)
    }

    fn new_with_index_dir(
        project: Entity<Project>,
        index_dir: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let primary = project
            .read(cx)
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).is_local())
            .map(|worktree| {
                let worktree = worktree.read(cx);
                (worktree.abs_path().to_path_buf(), worktree.id())
            });

        // Nobody waits for a pass, and the machine is somebody's.
        let cores = (cx.background_executor().num_cpus() / 2).max(1);
        let subscription = cx.subscribe(&project, Self::handle_project_event);
        let worktree_store = project.read(cx).worktree_store();

        let mut this = Self {
            root: PathBuf::new(),
            worktree_id: None,
            cores,
            state: State::NotBuilt,
            catalogue: None,
            writer: None,
            reader: None,
            kept_at: None,
            go_modules: None,
            includes: None,
            dependencies: None,
            worktree_store,
            waiting: Waiting::default(),
            is_still_changing: false,
            _quiet: None,
            _task: None,
            _subscription: subscription,
        };

        let Some((root, worktree_id)) = primary else {
            // Nothing local to index: not an error, just nothing to do. A
            // remote-only or worktree-less project stays `NotBuilt` forever.
            return this;
        };
        this.root = root;
        this.worktree_id = Some(worktree_id);

        match open_stores(&index_dir, &this.root) {
            Ok(opened) => {
                mark_as_opened(&opened.kept_at).log_err();
                this.writer = Some(opened.symbols);
                this.reader = Some(opened.reader);
                this.kept_at = Some(opened.kept_at);
                this.start_pass(Pass::InitialBuild, cx);
            }
            Err(error) => {
                this.state = State::Failed {
                    reason: format!("{error:#}").into(),
                };
            }
        }
        this
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// The worktree every [`Definition::path`] this index answers with is
    /// relative to. `None` for a project with nothing local to index --
    /// which is also the only case [`Self::state`] never leaves `NotBuilt`
    /// for, so a caller with a `Definition` in hand already knows this is
    /// `Some`.
    pub fn worktree_id(&self) -> Option<WorktreeId> {
        self.worktree_id
    }

    /// At most `most` definitions whose name contains `query`'s letters in
    /// order, read from whatever the catalogue already holds in memory.
    /// Empty both while there is nothing built yet and when nothing matches;
    /// call [`Self::state`] to tell the two apart.
    pub fn candidates(&self, query: &str, most: usize) -> Vec<Definition> {
        self.catalogue
            .as_ref()
            .map(|catalogue| catalogue.candidates(query, most))
            .unwrap_or_default()
    }

    /// The names a file of `language` could mean by `prefix`, at most `most` of
    /// them, for a menu of names to write there.
    pub fn names_to_write(&self, language: &str, prefix: &str, most: usize) -> Vec<Definition> {
        self.catalogue
            .as_ref()
            .map(|catalogue| catalogue.names_to_write(language, prefix, most))
            .unwrap_or_default()
    }

    /// The language of the file at `path`, spelled the way the index spells it:
    /// the one it read the file as, or -- for a file it has not read -- the one
    /// the file's name claims. `path` is absolute or relative to
    /// [`Self::root`].
    ///
    /// Every question about a name takes one, because a name means what the
    /// file it is written in can mean by it.
    pub fn language_of(&self, path: &Path) -> Option<String> {
        let relative = path
            .strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        self.asked(|store| store.language_of(&relative))
            .flatten()
            .or_else(|| semantic_index::languages::claiming(&relative).map(str::to_string))
    }

    /// Puts `question` to the store as the last finished pass left it.
    fn asked<Answer>(&self, question: impl FnOnce(&Symbols) -> Result<Answer>) -> Option<Answer> {
        self.reader.as_ref()?.in_one_reading(question).log_err()
    }

    /// The directory the index was built over, which is what the relative
    /// paths its rows hold are relative to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the project declares what a file of `language` means by `name`,
    /// when it declares it in exactly one place, as an absolute path and the
    /// definition itself.
    ///
    /// One place or none, on purpose. A name the project declares twice cannot
    /// be resolved by the name alone, and showing a reader the wrong one of the
    /// two is worse than showing nothing -- the same rule the rest of this
    /// index answers by.
    pub fn where_declared(&self, language: &str, name: &str) -> Option<(PathBuf, Definition)> {
        match self.asked(|store| store.how_declared(language, name))? {
            HowDeclared::Once(only) => Some((self.root.join(&only.path), only)),
            HowDeclared::Nowhere | HowDeclared::Several => None,
        }
    }

    /// The declarations a name may mean where [`Self::where_declared`] has no
    /// answer, nearest first: several to choose from, or none.
    ///
    /// For showing to a reader and for nothing else. Whatever acts on an answer
    /// by itself has to ask for the one place.
    pub fn declarations_a_name_may_mean(
        &self,
        language: &str,
        name: &str,
        asked: AskedFrom,
    ) -> Vec<(PathBuf, Definition)> {
        self.asked(|store| candidates::candidates(store, language, name, asked))
            .unwrap_or_default()
            .into_iter()
            .map(|one| (self.root.join(&one.path), one))
            .collect()
    }

    /// The same for the word starting at byte `start` of `text`, without what
    /// cannot be written the way it is. One is left where nothing else can.
    pub(crate) fn declarations_a_word_may_mean(
        &self,
        text: &ParsedText,
        start: usize,
        (language, name): (&str, &str),
        asked: AskedFrom,
        with_guesses: bool,
    ) -> Vec<(PathBuf, Definition)> {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((asked.path, text.text())));
            let meaning = Meaning::new(store, &surroundings, asked.path, text);
            candidates::declarations_a_word_may_mean(
                store,
                &meaning,
                start,
                (language, name),
                asked,
                with_guesses,
            )
        })
        .unwrap_or_default()
        .into_iter()
        .map(|one| (self.root.join(&one.path), one))
        .collect()
    }

    /// Whether the word starting at byte `start` of `text` can mean this
    /// declaration by the way it is written.
    pub(crate) fn can_be_meant(
        &self,
        path: &str,
        text: &ParsedText,
        start: usize,
        one: &Definition,
    ) -> bool {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            let mut found = vec![one.clone()];
            Meaning::new(store, &surroundings, path, text)
                .keep_what_can_be_meant(start, &mut found)?;
            Ok(!found.is_empty())
        })
        .unwrap_or(true)
    }

    /// Whether the word starting at byte `start` of `text` is a method called on
    /// a value of Rust.
    pub(crate) fn is_a_rust_method_call(
        &self,
        path: &str,
        text: &ParsedText,
        start: usize,
    ) -> bool {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            Ok(Meaning::new(store, &surroundings, path, text).is_called_on_a_value(start))
        })
        .flatten()
            == Some(true)
    }

    /// The number of arguments the word starting at byte `start` of `text` is
    /// given, where it means a constructor.
    pub(crate) fn given_to_a_constructor(
        &self,
        path: &str,
        text: &ParsedText,
        start: usize,
    ) -> Option<usize> {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            Ok(Meaning::new(store, &surroundings, path, text).given_to_a_constructor(start))
        })
        .flatten()
    }

    /// The constructors of a class of the project that can be given this many
    /// arguments, or none where `class` is something else or writes none.
    pub(crate) fn constructors_of(
        &self,
        class: &Definition,
        given: usize,
    ) -> Vec<(PathBuf, Definition)> {
        if !semantic_index::per_language::declares_a_type(&class.language, &class.kind) {
            return Vec::new();
        }
        self.asked(|store| constructors_of(store, class, given))
            .unwrap_or_default()
            .into_iter()
            .map(|one| (self.root.join(&one.path), one))
            .collect()
    }

    /// Whose member the word starting at byte `start` of `text` is, by the types
    /// written around it. `path` is the file the text is of, relative to
    /// [`Self::root`].
    pub fn whose_member(&self, path: &str, text: &ParsedText, start: usize) -> WhoseMember {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            Members::new(store, &surroundings, path, text).whose(start)
        })
        .unwrap_or(WhoseMember::NotSaid)
    }

    /// Every member that could be written at byte `start` of `text`, or `None`
    /// where the type it would be a member of is not known.
    pub fn members_to_write(
        &self,
        path: &str,
        text: &ParsedText,
        start: usize,
    ) -> Option<Vec<Definition>> {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            Members::new(store, &surroundings, path, text).all_at(start)
        })
        .flatten()
    }

    /// Everything it takes to find what may be written after `qualifier.` in the Go file
    /// at `path`, to be done away from the foreground thread: the sources of a package,
    /// and the Go library itself, may have to be looked for first.
    ///
    /// `dependencies` as [`dependencies_for`] gives them, so that nothing outside of a
    /// project is asked on behalf of one that is not trusted.
    pub(crate) fn looking_for_go_packages(
        &self,
        path: &str,
        text: &str,
        qualifier: &str,
        dependencies: Option<Arc<Dependencies>>,
    ) -> Option<LookingForGoPackages> {
        Some(LookingForGoPackages {
            kept_at: self.kept_at.clone()?,
            go_modules: self.go_modules.clone(),
            dependencies,
            asker: self.asker(path, "go"),
            imports: go_packages::imports_of(text, go_packages::grammar()?),
            qualifier: qualifier.to_string(),
        })
    }

    fn surroundings<'a>(&'a self, open: Option<(&'a str, &'a str)>) -> Surroundings<'a> {
        Surroundings::new(&self.root, open, self.go_modules.as_deref())
            .with_includes(self.includes.as_deref())
    }

    /// What the word starting at byte `start` of `text` means by what the file
    /// says of its package and of what it uses. `path` is the file the text is
    /// of, relative to [`Self::root`].
    pub fn what_the_file_says(&self, path: &str, text: &ParsedText, start: usize) -> Meant {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            Meaning::new(store, &surroundings, path, text).of(start)
        })
        .unwrap_or(Meant::CannotTell)
    }

    /// The member written at byte `start` where it is one of a type from outside
    /// the project -- or, with `all`, every member that could be written there.
    pub fn member_abroad(
        &self,
        path: &str,
        text: &ParsedText,
        start: usize,
        all: bool,
    ) -> Option<MemberAbroad> {
        self.asked(|store| {
            let surroundings = self.surroundings(Some((path, text.text())));
            let members = Members::new(store, &surroundings, path, text);
            match all {
                true => members.all_abroad(start),
                false => members.abroad(start),
            }
        })
        .flatten()
    }

    /// Lets the index answer about what the project uses from outside itself.
    pub fn use_dependencies(&mut self, dependencies: Arc<Dependencies>) {
        self.dependencies = Some(dependencies);
    }

    /// Who asks [`Dependencies`] about a name written in the file at `path`.
    pub(crate) fn asker(&self, path: &str, language: &str) -> Asker {
        Asker {
            root: self.root.clone(),
            path: path.to_string(),
            language: language.to_string(),
            include_roots: self
                .includes
                .as_ref()
                .map(|includes| includes.outside_roots().to_vec())
                .unwrap_or_default(),
        }
    }

    /// The files a C or C++ file with this head sees through its includes.
    pub(crate) fn reached_by_includes(
        &self,
        language: &str,
        path: &str,
        head: &str,
    ) -> Vec<BroughtIn> {
        if !matches!(language, "c" | "cpp") {
            return Vec::new();
        }
        self.includes
            .as_ref()
            .map(|includes| includes.brought_in_by(path, &said_in_text(language, head)))
            .unwrap_or_default()
    }

    /// The declarations of `name` in one file.
    pub fn declarations_in(&self, path: &str, name: &str) -> Vec<Definition> {
        let mut found = self.asked(|store| store.in_file(path)).unwrap_or_default();
        found.retain(|one| one.name == name);
        found
    }

    /// The declaration of `name` that starts on this zero-based row of a file.
    pub fn declaration_on(&self, path: &str, row: u32, name: &str) -> Option<Definition> {
        self.declarations_in(path, name)
            .into_iter()
            .find(|one| one.line == row + 1)
    }

    fn relative(&self, path: &Path) -> Option<String> {
        let path = path.strip_prefix(&self.root).ok()?;
        Some(path.to_string_lossy().replace('\\', "/"))
    }

    /// Everything it takes to find what implements a trait, an interface, a
    /// base class or a method of one, to be done away from the foreground
    /// thread: how much there is to go through is up to the project.
    pub fn looking_for_implementations(
        &self,
        declared: Definition,
    ) -> Option<LookingForImplementations> {
        Some(LookingForImplementations {
            kept_at: self.kept_at.clone()?,
            root: self.root.clone(),
            go_modules: self.go_modules.clone(),
            includes: self.includes.clone(),
            declared,
        })
    }

    /// Everything it takes to find the types one step up or down from the one a
    /// row of a hierarchy stands for, to be done away from the foreground
    /// thread: a Go interface is compared with every type of the project.
    pub(crate) fn looking_for_related_types(
        &self,
        called: &call_hierarchy::Called,
        related: Related,
    ) -> Option<LookingForRelatedTypes> {
        Some(LookingForRelatedTypes {
            kept_at: self.kept_at.clone()?,
            root: self.root.clone(),
            go_modules: self.go_modules.clone(),
            includes: self.includes.clone(),
            path: self.relative(&called.path)?,
            line: called.row + 1,
            name: called.name.clone(),
            related,
        })
    }

    /// Everything it takes to tell which places mean one member, to be done
    /// away from the foreground thread: every file among them is read.
    pub fn telling_members_apart(&self, asked: Vec<Definition>) -> Option<TellingMembersApart> {
        Some(TellingMembersApart {
            kept_at: self.kept_at.clone()?,
            root: self.root.clone(),
            go_modules: self.go_modules.clone(),
            asked,
        })
    }

    /// Every place a name is written in files of `language`, whatever it means
    /// there.
    pub fn every_place_named(&self, language: &str, name: &str) -> Vec<Where> {
        self.asked(|store| store.occurrences_named(language, name))
            .unwrap_or_default()
            .into_iter()
            .map(|(path, occurrence)| Where {
                path,
                row: occurrence.row,
                column: occurrence.column,
            })
            .collect()
    }

    /// The parts of the project a file of `language` with this head says it
    /// uses, beyond what the store already holds of its imports.
    pub fn brought_in_by(&self, language: &str, head: &str) -> Vec<BroughtIn> {
        if language != "go" {
            return candidates::brought_in_by(language, head);
        }
        let (Some(modules), Some(grammar)) = (self.go_modules.as_ref(), go_packages::grammar())
        else {
            return Vec::new();
        };
        go_packages::imports_of(head, grammar)
            .iter()
            .filter_map(|import| modules.directory_of(&import.path))
            .map(BroughtIn::Directory)
            .collect()
    }

    /// Where the project declares `name` as a name of the package that
    /// `qualifier` stands for in the file whose head is `text`.
    ///
    /// This is what a bare name cannot answer. `Symbol` is written in this one
    /// project as a type, as a field of two other structs and as a method, so
    /// the name alone is declined -- correctly, because nothing without types
    /// can tell those apart. `models.Symbol` is not ambiguous at all: Go has
    /// exactly one thing that spelling can name, a package-level declaration
    /// of the package `models` names here, and the import line at the top of
    /// the file says which directory that is.
    ///
    /// Read from `text` rather than from the store on purpose: a reader
    /// editing the import block has not saved it, and the store holds what was
    /// last saved. The imports the reader can see are the ones that count.
    ///
    /// Still one place or none, like every other answer here. Two declarations
    /// of one name in one package do not compile, but a project halfway
    /// through an edit can hold them, and picking one would be a confident
    /// wrong answer.
    ///
    /// The three-way answer is what keeps a caller from falling back wrongly.
    /// `zap.Logger` names a package outside this project, so the name after it
    /// is that package's `Logger` and not the `Logger` this project happens to
    /// declare once -- landing a reader on the latter is exactly the confident
    /// wrong answer the rest of this refuses to give.
    pub fn where_a_qualified_name_is_declared(
        &self,
        language: &str,
        text: &str,
        qualifier: &str,
        name: &str,
    ) -> WhatTheQualifierSays {
        // Go alone so far. The shape generalises -- a qualifier that names an
        // import, resolved to the files that import brings in -- but what a
        // qualifier may be differs per language, and a language answered by
        // guesswork would be worse than one not answered.
        if language != "go" {
            return WhatTheQualifierSays::NotOfAPackage;
        }
        let (Some(modules), Some(catalogue), Some(grammar)) = (
            self.go_modules.as_ref(),
            self.catalogue.as_ref(),
            go_packages::grammar(),
        ) else {
            return WhatTheQualifierSays::NotOfAPackage;
        };
        let imports = go_packages::imports_of(text, grammar);
        let Some(import) = go_packages::what_a_qualifier_means(&imports, qualifier) else {
            // Two imports binding one name is still a package -- a file
            // halfway through an edit -- and only a qualifier nothing imports
            // is a value.
            return if go_packages::any_import_binds(&imports, qualifier) {
                WhatTheQualifierSays::OfAPackageThisCannotPlace
            } else {
                WhatTheQualifierSays::NotOfAPackage
            };
        };
        let Some(directory) = modules.directory_of(&import.path) else {
            return WhatTheQualifierSays::OfAPackageThisCannotPlace;
        };

        let mut inside = catalogue
            .exactly_named(name)
            .into_iter()
            .filter(|found| found.language == language)
            .filter(|found| directory_holding(&found.path) == directory)
            .filter(|found| {
                semantic_index::per_language::declares_at_package_level(
                    &found.language,
                    &found.kind,
                )
            });
        let (Some(only), None) = (inside.next(), inside.next()) else {
            return WhatTheQualifierSays::OfAPackageThisCannotPlace;
        };
        WhatTheQualifierSays::DeclaredBy(self.root.join(&only.path), only)
    }

    /// What the index says a name written in a file of `language` means, with
    /// no language server asked.
    ///
    /// `None` where there is no store to ask. A caller that cannot be told is
    /// in the same position as one asking about a name the index declines -- it
    /// asks the server -- so the two are not worth telling apart here.
    pub fn what_a_name_means(&self, language: &str, name: &str) -> Option<WhatItMeans> {
        self.what_a_symbol_means(language, None, name)
    }

    /// The same, for a caller that knows which declaration it means -- which is
    /// what makes a name declared more than once answerable at all.
    pub fn what_a_symbol_means(
        &self,
        language: &str,
        declared_in: Option<&str>,
        name: &str,
    ) -> Option<WhatItMeans> {
        self.asked(|store| {
            semantic_index::resolution::what_a_symbol_means(store, language, declared_in, name)
        })
    }

    /// What the index can say about one file's place in the project: which
    /// files bring in a name it declares, what it declares at its top level,
    /// and what became of each of those.
    ///
    /// `path` is relative to [`Self::root`], with forward slashes, which is how
    /// every row in the store is keyed. `None` where there is no store to ask.
    pub fn relations_of(&self, path: &str) -> Option<semantic_index::relations::Relations> {
        self.asked(|store| semantic_index::relations::relations_of(store, path))
    }

    /// Reacts to what the project already emits, rather than polling.
    ///
    /// `WorktreeUpdatedEntries` is the event that actually fires when a
    /// buffer is saved to disk: the worktree's own file watcher notices the
    /// write and reports it here, together with everything else that can
    /// change a file's contents without the editor being told directly (a
    /// branch switch, an external tool). It names every file it is about, the
    /// files of a directory that came or went among them, so those are all
    /// that is looked at.
    ///
    /// This function must never read or update `project` itself: it runs
    /// while `project` is in the middle of emitting the very event this
    /// receives, and touching it again here -- even just reading it -- would
    /// hit the "updating an entity that is already being updated" panic the
    /// task's own warning is about. Everything this needs (`self.root`,
    /// `self.worktree_id`) was captured once, in the constructor, instead.
    fn handle_project_event(
        &mut self,
        _project: Entity<Project>,
        event: &ProjectEvent,
        cx: &mut Context<Self>,
    ) {
        let ProjectEvent::WorktreeUpdatedEntries(worktree_id, changes) = event else {
            return;
        };
        if Some(*worktree_id) != self.worktree_id {
            return;
        }

        for (path, _, change) in changes.iter() {
            match change {
                // Reported only during the worktree's own initial scan, which
                // this entity's own initial build already accounts for.
                PathChange::Loaded => continue,
                PathChange::Removed
                | PathChange::Added
                | PathChange::Updated
                | PathChange::AddedOrUpdated => {}
            }
            let path = self.root.join(path.as_std_path());
            // What an ignore file takes out of the project or lets into it is
            // named by nobody.
            self.waiting.everything |= path
                .file_name()
                .is_some_and(|name| name == ".gitignore" || name == ".ignore");
            self.waiting.paths.insert(path);
        }
        if !self.waiting.is_empty() {
            self.is_still_changing = true;
            self.wait_for_quiet(cx);
        }
    }

    /// Starts a pass over what is waiting once nothing more has come for a
    /// while. Whoever is running a pass comes here when it is done.
    fn wait_for_quiet(&mut self, cx: &mut Context<Self>) {
        if self._task.is_some() || self._quiet.is_some() {
            return;
        }
        self.is_still_changing = false;
        self._quiet = Some(cx.spawn(async move |this, cx| {
            // Counted and not timed: the clock of a test does not move while
            // the test does not move it.
            for _ in 0..MOST_WAITS {
                cx.background_executor().timer(QUIET_FOR).await;
                let is_still_changing =
                    this.update(cx, |this, _| std::mem::take(&mut this.is_still_changing));
                match is_still_changing {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => return,
                }
            }
            this.update(cx, |this, cx| {
                this._quiet = None;
                if let Some(pass) = this.waiting.taken() {
                    this.start_pass(pass, cx);
                }
            })
            .log_err();
        }));
    }

    /// Starts `pass` in the background, or -- if a pass is already running --
    /// leaves what it is about to be looked at once that one finishes.
    ///
    /// A pass that is genuinely superseded is not raced against the one
    /// already running: `semantic_index`'s build and refresh passes are
    /// plain blocking calls with no point inside them a cooperative cancel
    /// could land on, so dropping a `Task` that wraps one would not actually
    /// stop the database write already in flight -- only the bookkeeping
    /// that was waiting to hear about it. Queuing instead of racing is what
    /// keeps two passes from ever touching the same store at once, which is
    /// the actual hazard the task's own warning about deadlocking the
    /// database is about.
    fn start_pass(&mut self, pass: Pass, cx: &mut Context<Self>) {
        if self._task.is_some() {
            self.waiting.add(pass);
            return;
        }
        let Some(mut symbols) = self.writer.take() else {
            // Should not happen: `writer` is `None` only while `_task` is
            // `Some`, and that was just ruled out above. Recorded rather than
            // silently dropped, and retried once something else changes.
            log::error!("symbol index: no store was available to start a pass with");
            self.waiting.add(pass);
            return;
        };
        if matches!(pass, Pass::InitialBuild) {
            self.state = State::Building;
        }

        let project = self.root.file_name().unwrap_or_default();
        let name = format!("Reading the names of {}", project.to_string_lossy());
        let listed = RunningWorkRegistry::add(cx, name, None);
        symbols.tell_how_far = Some(Arc::new({
            let progress = listed.progress();
            move |how_far| progress.set(how_far)
        }));

        let root = self.root.clone();
        let cores = self.cores;
        let task = cx.spawn(async move |this, cx| {
            let (pass, symbols, result) = cx
                .background_executor()
                .spawn_with_priority(Priority::Low, async move {
                    let result = run_pass(&pass, &root, cores, &symbols);
                    if matches!(&result, Ok(passed) if passed.files_parsed > 0) {
                        symbols.fold_the_log().log_err();
                    }
                    // Handed back rather than copied beforehand: which pass this
                    // was decides what a failure means, and only one of them can
                    // own it.
                    (pass, symbols, result)
                })
                .await;
            drop(listed);

            this.update(cx, |this, cx| {
                this.writer = Some(symbols);
                this._task = None;
                match result {
                    Ok(passed) => this.take_in(passed),
                    Err(error) => {
                        // Only the very first build failing leaves the index
                        // with nothing to answer from at all; a later
                        // refresh failing keeps whatever the index already
                        // had, which is still a usable answer.
                        if pass == Pass::InitialBuild {
                            this.state = State::Failed {
                                reason: format!("{error:#}").into(),
                            };
                        } else {
                            log::error!("symbol index: {pass:?} failed -- {error:#}");
                        }
                        // Whatever it was about is found by the next pass, which
                        // there is no reason to start before something changes.
                        this.waiting.everything = true;
                        cx.notify();
                        return;
                    }
                }
                if !this.waiting.is_empty() {
                    this.is_still_changing = true;
                    this.wait_for_quiet(cx);
                }
                cx.notify();
            })
            .log_err();
        });
        self._task = Some(task);
    }

    fn take_in(&mut self, passed: Passed) {
        let Passed {
            files_parsed,
            catalogue,
            go_modules,
            includes,
        } = passed;
        match catalogue {
            PassedCatalogue::Anew(catalogue) => self.catalogue = Some(catalogue),
            PassedCatalogue::Changes(changes) => match &mut self.catalogue {
                Some(catalogue) => catalogue.bring_in_line(changes),
                // The first pass failed before it could read one, which left
                // everything to be looked at again.
                None => self.waiting.everything = true,
            },
        }
        if let Some(go_modules) = go_modules {
            self.go_modules = Some(Arc::new(go_modules));
        }
        if let Some(includes) = includes {
            self.includes = Some(Arc::new(includes));
        }
        self.state = State::Ready {
            symbols: self.catalogue.as_ref().map_or(0, Catalogue::len),
            files_parsed_last_pass: files_parsed,
        };
    }
}

/// A question about the places one member is written at, with what it is asked
/// of. See [`SymbolIndex::telling_members_apart`].
pub struct TellingMembersApart {
    kept_at: PathBuf,
    root: PathBuf,
    go_modules: Option<Arc<GoModules>>,
    asked: Vec<Definition>,
}

impl TellingMembersApart {
    /// Tells of each of `places` whether the member asked about is meant there.
    pub fn told(&self, places: Vec<Where>) -> Result<Vec<(Where, MeansTheMember)>> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        store.in_one_reading(|store| {
            receivers::which_mean(
                store,
                &self.root,
                self.go_modules.as_deref(),
                &self.asked,
                places,
            )
        })
    }
}

/// A package that a name in a Go file may stand for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoPackage {
    pub(crate) import_path: String,
    pub(crate) is_imported: bool,
    /// What it lets others use.
    pub(crate) offers: Vec<Definition>,
}

/// A question about the packages one name in a Go file may stand for, with what it is
/// asked of. See [`SymbolIndex::looking_for_go_packages`].
pub(crate) struct LookingForGoPackages {
    kept_at: PathBuf,
    go_modules: Option<Arc<GoModules>>,
    dependencies: Option<Arc<Dependencies>>,
    asker: Asker,
    imports: Vec<GoImport>,
    qualifier: String,
}

impl LookingForGoPackages {
    pub(crate) fn qualifier(&self) -> &str {
        &self.qualifier
    }

    /// The package the file imports under the name, or where it imports none, those it
    /// could, the likeliest first. `None` where the name is that of no package.
    pub(crate) fn found(&self) -> Result<Option<Vec<GoPackage>>> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        store.in_one_reading(|store| {
            if go_packages::any_import_binds(&self.imports, &self.qualifier) {
                let meant = go_packages::what_a_qualifier_means(&self.imports, &self.qualifier)
                    .map(|import| self.package(store, &import.path, true))
                    .transpose()?;
                return Ok(Some(meant.into_iter().collect()));
            }
            self.could_be_imported(store)
        })
    }

    fn could_be_imported(&self, store: &Symbols) -> Result<Option<Vec<GoPackage>>> {
        const MOST_TO_CHOOSE_FROM: usize = 3;
        if self.is_no_package(store)? {
            return Ok(None);
        }
        let found = self.importable(store, MOST_TO_CHOOSE_FROM, |package| {
            !package.offers.is_empty()
        })?;
        Ok((!found.is_empty()).then_some(found))
    }

    /// Whether the package of the file itself declares the name.
    fn is_no_package(&self, store: &Symbols) -> Result<bool> {
        let here = directory_of(&self.asker.path);
        Ok(self.qualifier == "main" || store.is_declared_in_directory(here, &self.qualifier)?)
    }

    fn importable(
        &self,
        store: &Symbols,
        most: usize,
        is_wanted: impl Fn(&GoPackage) -> bool,
    ) -> Result<Vec<GoPackage>> {
        let here = directory_of(&self.asker.path);
        let import_path_of = |directory: &str| self.go_modules.as_ref()?.import_path_of(directory);
        let asking = import_path_of(here).unwrap_or_default();
        let called_so_here: Vec<String> = store
            .files_of_the_package("go", &self.qualifier)?
            .iter()
            .filter(|file| !file.ends_with("_test.go"))
            .map(|file| directory_of(file))
            .filter(|directory| {
                !directory
                    .split('/')
                    .any(|part| part == "vendor" || part == "testdata")
            })
            .filter_map(import_path_of)
            .collect();
        let of_the_library = self
            .dependencies
            .as_ref()
            .map(|dependencies| dependencies.of_the_go_library(&self.qualifier))
            .unwrap_or_default();

        let mut looked_at = HashSet::new();
        let mut found = Vec::new();
        for import_path in store
            .imported_as("go", &self.qualifier)?
            .iter()
            .chain(&of_the_library)
            .chain(&called_so_here)
        {
            if *import_path == asking
                || !go_packages::may_import(&asking, import_path)
                || !looked_at.insert(import_path)
            {
                continue;
            }
            let is_imported = match self
                .imports
                .iter()
                .find(|import| import.path == *import_path)
            {
                None => false,
                // Under no name of its own, and the package says it is called this,
                // whatever its path does.
                Some(import)
                    if called_so_here.contains(import_path)
                        && go_packages::package_name_of(import_path)
                            == Some(import.binds.as_str()) =>
                {
                    true
                }
                Some(_) => continue,
            };
            let package = self.package(store, import_path, is_imported)?;
            if is_wanted(&package) {
                found.push(package);
            }
            if found.len() == most {
                break;
            }
        }
        Ok(found)
    }

    fn package(&self, store: &Symbols, import_path: &str, is_imported: bool) -> Result<GoPackage> {
        let directory = self
            .go_modules
            .as_ref()
            .and_then(|modules| modules.directory_of(import_path));
        let mut offers = match (directory, &self.dependencies) {
            (Some(directory), _) => store.declared_in_directory(&directory)?,
            (None, Some(dependencies)) => dependencies
                .find(
                    &self.asker,
                    &LookedFor::AllOfAGoPackage(import_path.to_string()),
                )
                .into_iter()
                .map(|one| one.definition)
                .collect(),
            (None, None) => Vec::new(),
        };
        offers.retain(is_offered_by_its_go_package);
        Ok(GoPackage {
            import_path: import_path.to_string(),
            is_imported,
            offers,
        })
    }
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// A question about what implements one declaration, with what it is asked of.
/// See [`SymbolIndex::looking_for_implementations`].
pub struct LookingForImplementations {
    kept_at: PathBuf,
    root: PathBuf,
    go_modules: Option<Arc<GoModules>>,
    includes: Option<Arc<IncludeGraph>>,
    declared: Definition,
}

impl LookingForImplementations {
    pub fn found(&self) -> Result<Vec<(PathBuf, Definition)>> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let found = store.in_one_reading(|store| {
            let surroundings = Surroundings::new(&self.root, None, self.go_modules.as_deref())
                .with_includes(self.includes.as_deref());
            Hierarchy::new(store, &self.declared.language, &surroundings)
                .implementations_of(&self.declared)
        })?;
        Ok(found
            .into_iter()
            .map(|one| (self.root.join(&one.path), one))
            .collect())
    }
}

/// Which way from a type its related ones are looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Related {
    /// What it says it is built on.
    Supertypes,
    /// What is built on it, one step down.
    Subtypes,
}

/// A question about the types around one, with what it is asked of. See
/// [`SymbolIndex::looking_for_related_types`].
pub(crate) struct LookingForRelatedTypes {
    kept_at: PathBuf,
    root: PathBuf,
    go_modules: Option<Arc<GoModules>>,
    includes: Option<Arc<IncludeGraph>>,
    path: String,
    line: u32,
    name: String,
    related: Related,
}

impl LookingForRelatedTypes {
    /// `None` where the type is no longer declared where it was.
    pub(crate) fn found(&self) -> Result<Option<Vec<(PathBuf, Definition)>>> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let found = store.in_one_reading(|store| {
            let Some(declared) = store
                .in_file(&self.path)?
                .into_iter()
                .find(|one| one.line == self.line && one.name == self.name)
            else {
                return Ok(None);
            };
            let surroundings = Surroundings::new(&self.root, None, self.go_modules.as_deref())
                .with_includes(self.includes.as_deref());
            let hierarchy = Hierarchy::new(store, &declared.language, &surroundings);
            match self.related {
                Related::Supertypes => hierarchy.supertypes_of(&declared),
                Related::Subtypes => hierarchy.subtypes_of(&declared),
            }
            .map(Some)
        })?;
        Ok(found.map(|found| {
            found
                .into_iter()
                .map(|one| (self.root.join(&one.path), one))
                .collect()
        }))
    }
}

/// What the qualifier written before a name says about that name.
///
/// Three answers and not two, because "this qualifier names a package and I
/// cannot say where" is a different thing from "there is no qualifier here":
/// the first forbids the caller from answering about the bare name, and the
/// second leaves the bare name the only question there ever was.
pub enum WhatTheQualifierSays {
    /// No qualifier, or one that names no import of this file -- which in Go
    /// means a value, whose members nothing here can resolve.
    NotOfAPackage,
    /// The qualifier names a package, and the package declares this name in
    /// exactly one place.
    DeclaredBy(PathBuf, Definition),
    /// The qualifier names a package, and where that package declares the name
    /// is not something this can say: the package is outside the project, or
    /// declares the name more than once, or not at all.
    OfAPackageThisCannotPlace,
}

/// The directory a path relative to the project root sits in, forward slashes
/// and no trailing one, which is the empty string for a file at the root. The
/// shape every path in the store is written in, so the two compare directly.
fn directory_holding(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((directory, _)) => directory,
        None => "",
    }
}

/// One [`SymbolIndex`] per project, so two windows open on the same project
/// share the one build rather than each starting their own. Keyed by the
/// project entity's own id rather than by root path: two `Entity<Project>`
/// handles for the same directory are still two different projects as far as
/// anything else in the editor is concerned, and keying by id keeps this
/// consistent with that rather than inventing a second notion of identity.
///
/// The `Subscription` kept alongside each index is what drops the entry --
/// index and subscription together -- the moment the project itself has no
/// more strong references left; without it this map would hold every
/// project's index for the life of the process; a leak, not a cache.
#[derive(Default)]
struct GlobalSymbolIndexes(HashMap<EntityId, (Entity<SymbolIndex>, Subscription)>);

impl Global for GlobalSymbolIndexes {}

/// Starts owning a [`SymbolIndex`] for every project as it appears.
///
/// `cx.observe_new` on [`Workspace`] is the pattern this fork already uses
/// for exactly this shape of problem -- see `project_symbols::init` -- and it
/// is used the same way here: run once per workspace, as soon as one exists,
/// rather than waiting for a search surface to ask for one lazily. A second
/// window opening on a project already indexed finds
/// [`ensure_index`] a no-op, which is what makes two windows share one
/// index rather than racing to build two.
pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, cx: &mut Context<Workspace>| {
            let project = workspace.project().clone();
            ensure_index(project, cx);
        },
    )
    .detach();
    implement_interface::init(cx);

    // After the projects of this session have opened theirs.
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        executor.timer(Duration::from_secs(5 * 60)).await;
        match remove_unopened(&index_directory(), SystemTime::now()) {
            Ok(0) => {}
            Ok(freed) => log::info!(
                "removed the symbol indexes of projects not opened for long: {} MiB",
                freed / (1024 * 1024)
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("looking for old symbol indexes: {error}"),
        }
    })
    .detach();
}

/// The index for `project`, building one first if this is the first time
/// anything has asked. Returns the same entity on every call for the same
/// project, which is the whole of what makes two windows over one project
/// share one index.
fn ensure_index(project: Entity<Project>, cx: &mut App) -> Entity<SymbolIndex> {
    let index = ensure_index_at(project, index_directory(), cx);
    index.update(cx, |index, _| index.use_dependencies(shared_dependencies()));
    index
}

/// The one store of what dependencies declare, for every project there is.
fn shared_dependencies() -> Arc<Dependencies> {
    static SHARED: OnceLock<Arc<Dependencies>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            Arc::new(Dependencies::new(
                index_directory().join("dependencies"),
                Toolchains::of_this_machine(),
            ))
        })
        .clone()
}

/// What answers about the packages this project uses, where the reader trusts
/// the project: its manifests say which directories of this machine are read.
///
/// Never touches the project itself, which may be the one asking.
pub(crate) fn dependencies_for(
    index: &Entity<SymbolIndex>,
    cx: &mut App,
) -> Option<Arc<Dependencies>> {
    let (dependencies, worktree_store, worktree_id) = {
        let index = index.read(cx);
        (
            index.dependencies.clone()?,
            index.worktree_store.clone(),
            index.worktree_id?,
        )
    };
    TrustedWorktrees::try_get_global(cx)?
        .update(cx, |trusted_worktrees, cx| {
            trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
        })
        .then_some(dependencies)
}

/// [`ensure_index`], with the index's own directory taken as a parameter
/// rather than always `index_directory()` -- what production calls through
/// [`ensure_index`], and what a test (in this crate, or in a consumer such
/// as `search_everywhere` that needs a project indexed without touching the
/// real, shared `paths::database_dir()`) calls directly with a scratch
/// directory instead of going through [`init`]'s `cx.observe_new`. The same
/// deduplication [`ensure_index`] is responsible for still applies: calling
/// this twice for the same project, even from two different windows, still
/// shares one index.
pub fn ensure_index_at(
    project: Entity<Project>,
    index_dir: PathBuf,
    cx: &mut App,
) -> Entity<SymbolIndex> {
    let id = project.entity_id();
    if let Some((index, _)) = cx.default_global::<GlobalSymbolIndexes>().0.get(&id) {
        return index.clone();
    }

    let index = cx.new(|cx| SymbolIndex::new_with_index_dir(project.clone(), index_dir, cx));
    let release = cx.observe_release(&project, move |_project, cx| {
        cx.default_global::<GlobalSymbolIndexes>().0.remove(&id);
    });
    cx.default_global::<GlobalSymbolIndexes>()
        .0
        .insert(id, (index.clone(), release));
    index
}

/// The index already owned for `project`, if any. Never builds one and never
/// touches `project` itself -- a plain read of a global, so a caller can
/// reach the index for a project from inside a callback the project itself
/// invoked (a subscription, an event handler) without the re-entrancy panic
/// that updating or even reading `project` again in that position would
/// risk. `None` before [`init`] has had a chance to run for this project, or
/// if it never will (a project with no window at all).
pub fn of_project(project: &Entity<Project>, cx: &App) -> Option<Entity<SymbolIndex>> {
    cx.try_global::<GlobalSymbolIndexes>()?
        .0
        .get(&project.entity_id())
        .map(|(index, _)| index.clone())
}

/// The directory every project's symbol index file lives under in
/// production: alongside `db.sqlite`, the editor's own shared database, and
/// for the same reason -- both are sqlite-backed state this process owns,
/// not a project's own file. `paths::database_dir()` already keeps the
/// editor's other per-machine databases (see `crates/db/src/db.rs`), and this
/// is one more of those, not a new kind of directory the editor needs to
/// remember to clean up.
fn index_directory() -> PathBuf {
    paths::database_dir().join("symbol_index")
}

/// Where one project's index lives inside `index_dir`: one file, named by a
/// hash of the project's own root path, so two projects can never collide
/// and the same project always finds its own file again. Not a
/// cryptographic hash -- nothing here needs to resist being forged, only to
/// be stable and to not collide in practice -- so the standard library's own
/// hasher is enough, the same one `dev_container` already uses for the same
/// kind of naming problem.
fn index_file_path(index_dir: &Path, root: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    index_dir.join(format!("{:016x}.db", hasher.finish()))
}

/// How long the index of a project is kept after the project was last opened. It is
/// built again when it is needed, so nothing is lost but the time that takes.
const KEPT_UNOPENED_FOR: Duration = Duration::from_secs(45 * 24 * 60 * 60);

/// Notes that the store at `kept_at` is in use, by the time on its file: opening a
/// project in which nothing has changed writes nothing to the store itself.
fn mark_as_opened(kept_at: &Path) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(kept_at)?
        .set_modified(SystemTime::now())
}

/// Removes the indexes of projects nobody has opened for long, with the files SQLite
/// keeps beside them. Returns how much room that freed.
fn remove_unopened(index_dir: &Path, now: SystemTime) -> std::io::Result<u64> {
    let mut freed = 0;
    let files: Vec<(String, std::fs::Metadata)> = std::fs::read_dir(index_dir)?
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.file_name().into_string().ok()?,
                entry.metadata().ok()?,
            ))
        })
        .collect();
    let is_old = |about: &std::fs::Metadata| {
        about
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|unopened| unopened > KEPT_UNOPENED_FOR)
    };
    for (name, about) in &files {
        let Some(store) = name.strip_suffix(".db") else {
            continue;
        };
        if store.len() != 16 || !store.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let beside: Vec<&(String, std::fs::Metadata)> = files
            .iter()
            .filter(|(other, _)| {
                other
                    .strip_prefix(name.as_str())
                    .is_some_and(|ending| matches!(ending, "" | "-wal" | "-shm" | "-journal"))
            })
            .collect();
        if !is_old(about) || !beside.iter().all(|(_, about)| is_old(about)) {
            continue;
        }
        for (name, about) in beside {
            std::fs::remove_file(index_dir.join(name))?;
            freed += about.len();
        }
    }
    Ok(freed)
}

/// Opens the symbol store for `root` inside `index_dir`, creating the
/// directory first: `Symbols::open` (through `sqlez::Connection::open_file`)
/// falls back to an in-memory database silently if its parent directory does
/// not exist, which would make the index look persistent while quietly not
/// being -- creating the directory first is what keeps it honestly on disk.
fn open_stores(index_dir: &Path, root: &Path) -> Result<Opened> {
    std::fs::create_dir_all(index_dir).context("creating the symbol index's directory")?;
    let kept_at = index_file_path(index_dir, root);
    let symbols = Symbols::open(&kept_at).context("opening the symbol index")?;
    let reader =
        Symbols::open_for_reading(&kept_at).context("opening the symbol index for reading")?;
    Ok(Opened {
        symbols,
        reader,
        kept_at,
    })
}

struct Opened {
    symbols: Symbols,
    reader: Symbols,
    kept_at: PathBuf,
}

/// What one pass leaves behind. What it had no reason to work out again is
/// `None`.
struct Passed {
    files_parsed: usize,
    catalogue: PassedCatalogue,
    go_modules: Option<GoModules>,
    includes: Option<IncludeGraph>,
}

enum PassedCatalogue {
    Anew(Catalogue),
    Changes(CatalogueChanges),
}

/// Runs one pass and works out what it changes in the catalogue, entirely off
/// the foreground thread.
fn run_pass(pass: &Pass, root: &Path, cores: usize, symbols: &Symbols) -> Result<Passed> {
    // Asked before anything is read, so that what others write meanwhile is met
    // by the next pass.
    let was_written_by_others = symbols
        .was_written_by_others()
        .context("asking who wrote the store")?;
    match pass {
        Pass::InitialBuild | Pass::WholeProject => {
            let files = walk::files_under(root);
            let refreshed = refresh::refresh_from(root, cores, symbols, &files)
                .context("refreshing the whole project")?;
            Ok(Passed {
                files_parsed: refreshed.files_parsed,
                // Whatever the catalogue in hand may have missed, such as the
                // end of a pass that failed, a look at everything makes good.
                catalogue: catalogue_after(&refreshed, true, symbols)?,
                go_modules: Some(GoModules::among(root, &files)),
                includes: Some(includes_of(root, symbols)?),
            })
        }
        Pass::These(paths) => {
            let read_from = || {
                paths
                    .iter()
                    .map(|path| IncludeGraph::is_read_from(root, path, symbols))
                    .collect::<Result<Vec<_>>>()
            };
            let includes_were_read_from =
                read_from().context("reading what the changed files included")?;
            let refreshed = refresh::refresh_these(root, cores, paths, symbols)
                .context("refreshing the changed files")?;
            let includes_are_read_from =
                read_from().context("reading what the changed files include")?;
            let includes_are_as_they_were = !was_written_by_others
                && !refreshed.was_built
                && includes_were_read_from
                    .iter()
                    .zip(&includes_are_read_from)
                    .all(|(before, after)| before.is_still(after));
            // A walk of the project, so a save leaves the map alone unless it is
            // of a file the map is read from.
            let is_a_go_module =
                |path: &PathBuf| path.file_name().is_some_and(|name| name == "go.mod");
            Ok(Passed {
                files_parsed: refreshed.files_parsed,
                catalogue: catalogue_after(&refreshed, was_written_by_others, symbols)?,
                go_modules: paths
                    .iter()
                    .any(is_a_go_module)
                    .then(|| GoModules::read(root)),
                includes: match includes_are_as_they_were {
                    true => None,
                    false => Some(includes_of(root, symbols)?),
                },
            })
        }
    }
}

fn catalogue_after(
    refreshed: &Refreshed,
    is_anew: bool,
    symbols: &Symbols,
) -> Result<PassedCatalogue> {
    if is_anew || refreshed.was_built || refreshed.changed.len() > MOST_PUT_IN_PLACE {
        return Catalogue::read_from(symbols)
            .map(PassedCatalogue::Anew)
            .context("reading the catalogue back");
    }
    CatalogueChanges::read_from(symbols, &refreshed.changed)
        .map(PassedCatalogue::Changes)
        .context("reading what changed in the catalogue")
}

fn includes_of(root: &Path, symbols: &Symbols) -> Result<IncludeGraph> {
    IncludeGraph::read(root, symbols).context("reading which file includes which")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    /// A project that exists twice over, at one and the same path.
    ///
    /// The editor's own side of it is the deterministic in-memory filesystem
    /// every other test in this repository uses -- a real one spawns threads
    /// and file watchers of its own, which the test scheduler rejects outright
    /// as non-deterministic. The index's side of it is a real directory,
    /// because the index walks and reads the disk with the standard library
    /// rather than through the editor's filesystem abstraction; that is
    /// deliberate, since it has to read a whole project as fast as the
    /// editor's own scanner does.
    ///
    /// Giving both the same absolute path is what lets one test cover the
    /// whole chain: the project reports what changed, and the index reads the
    /// file that really changed.
    async fn a_project(
        files: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Project>) {
        let held = tempfile::tempdir().expect("a directory to put a project in");
        let mut tree = serde_json::Map::new();
        for (name, contents) in files {
            std::fs::write(held.path().join(name), contents).expect("a project file on disk");
            tree.insert(
                (*name).to_string(),
                serde_json::Value::String((*contents).to_string()),
            );
        }
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(held.path(), serde_json::Value::Object(tree))
            .await;
        let project = Project::test(fs, [held.path()], cx).await;
        (held, project)
    }

    /// A fresh, empty directory to point the index's own files at, so tests
    /// never touch the real, shared `paths::database_dir()` on the machine
    /// running them.
    fn a_scratch_index_dir() -> (tempfile::TempDir, PathBuf) {
        let held = tempfile::tempdir().expect("a directory for the index's own files");
        let dir = held.path().join("symbol_index");
        (held, dir)
    }

    #[test]
    fn an_index_nobody_opened_for_long_is_removed_with_what_lies_beside_it() {
        let (_held, dir) = a_scratch_index_dir();
        std::fs::create_dir_all(&dir).expect("the directory");
        let now = SystemTime::now();
        let long_ago = now - KEPT_UNOPENED_FOR - Duration::from_secs(60);
        let write = |name: &str, modified: SystemTime| {
            let file = std::fs::File::create(dir.join(name)).expect("a file");
            file.set_len(1000).expect("its size");
            file.set_modified(modified).expect("its time");
        };
        for name in ["00000000000000aa.db", "00000000000000aa.db-wal"] {
            write(name, long_ago);
        }
        write("00000000000000bb.db", now);
        write("00000000000000cc.db", long_ago);
        write("00000000000000cc.db-wal", now);
        write("somebody_elses.db", long_ago);

        assert_eq!(remove_unopened(&dir, now).expect("it is looked at"), 2000);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("the directory")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "00000000000000bb.db",
                "00000000000000cc.db",
                "00000000000000cc.db-wal",
                "somebody_elses.db"
            ]
        );

        write("00000000000000dd.db", long_ago);
        mark_as_opened(&dir.join("00000000000000dd.db")).expect("it is marked");
        assert_eq!(remove_unopened(&dir, now).expect("it is looked at"), 0);
    }

    fn open_index(
        project: Entity<Project>,
        index_dir: PathBuf,
        cx: &mut TestAppContext,
    ) -> Entity<SymbolIndex> {
        cx.new(|cx| SymbolIndex::new_with_index_dir(project, index_dir, cx))
    }

    fn the_project_goes_quiet(cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(QUIET_FOR * MOST_WAITS as u32);
        cx.run_until_parked();
    }

    /// Writes a file where the index reads it and where the project watches it.
    async fn write(project: &Entity<Project>, path: &Path, contents: &str, cx: &TestAppContext) {
        std::fs::write(path, contents).expect("the file on disk");
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.atomic_write(path.to_path_buf(), contents.to_string())
            .await
            .expect("the file the project has");
    }

    fn parsed_last(index: &Entity<SymbolIndex>, cx: &TestAppContext) -> usize {
        match index.read_with(cx, |index, _| index.state().clone()) {
            State::Ready {
                files_parsed_last_pass,
                ..
            } => files_parsed_last_pass,
            other => panic!("expected the index to be ready, found {other:?}"),
        }
    }

    fn holds(index: &Entity<SymbolIndex>, name: &str, cx: &TestAppContext) -> bool {
        index.read_with(cx, |index, _| {
            let in_the_catalogue = index
                .candidates(name, 10)
                .iter()
                .any(|found| found.name == name);
            assert_eq!(
                in_the_catalogue,
                index.where_declared("rust", name).is_some(),
                "the catalogue and the store say the same of {name}"
            );
            in_the_catalogue
        })
    }

    #[gpui::test]
    async fn what_changes_together_is_read_in_one_pass_and_nothing_else_is(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (held, project) = a_project(
            &[
                ("one.rs", "pub fn first() {}\n"),
                ("two.rs", "pub fn second() {}\n"),
                ("three.rs", "pub fn third() {}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project.clone(), index_dir, cx);
        cx.run_until_parked();

        // Nobody says so, and a look at the whole project would find it.
        std::fs::write(held.path().join("three.rs"), "pub fn unnamed() {}\n")
            .expect("the file on disk");
        write(
            &project,
            &held.path().join("one.rs"),
            "pub fn changed() {}\n",
            cx,
        )
        .await;
        cx.run_until_parked();
        write(
            &project,
            &held.path().join("four.rs"),
            "pub fn added() {}\n",
            cx,
        )
        .await;
        std::fs::remove_file(held.path().join("two.rs")).expect("the file on disk");
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.remove_file(&held.path().join("two.rs"), Default::default())
            .await
            .expect("the file the project has");
        cx.run_until_parked();
        assert!(
            holds(&index, "first", cx) && holds(&index, "second", cx),
            "nothing is read while the project is still changing"
        );

        the_project_goes_quiet(cx);
        assert_eq!(parsed_last(&index, cx), 2, "all of it in one pass");
        for (name, is_held) in [
            ("first", false),
            ("changed", true),
            ("second", false),
            ("added", true),
            ("third", true),
            ("unnamed", false),
        ] {
            assert_eq!(holds(&index, name, cx), is_held, "{name}");
        }
    }

    #[gpui::test]
    async fn a_project_that_never_goes_quiet_is_read_all_the_same(cx: &mut TestAppContext) {
        init_test(cx);
        let (held, project) = a_project(&[("one.rs", "pub fn first() {}\n")], cx).await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project.clone(), index_dir, cx);
        cx.run_until_parked();

        let half = QUIET_FOR / 2;
        for at in 0..=2 * MOST_WAITS {
            write(
                &project,
                &held.path().join("one.rs"),
                &format!("pub fn version_{at}() {{}}\n"),
                cx,
            )
            .await;
            cx.run_until_parked();
            cx.executor().advance_clock(half);
        }
        cx.run_until_parked();
        assert!(!holds(&index, "first", cx));
    }

    #[gpui::test]
    async fn what_an_ignore_file_takes_out_leaves_the_index(cx: &mut TestAppContext) {
        init_test(cx);
        let (held, project) = a_project(
            &[
                ("one.rs", "pub fn first() {}\n"),
                ("two.rs", "pub fn second() {}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project.clone(), index_dir, cx);
        cx.run_until_parked();

        write(&project, &held.path().join(".gitignore"), "two.rs\n", cx).await;
        the_project_goes_quiet(cx);
        assert!(holds(&index, "first", cx));
        assert!(!holds(&index, "second", cx));
    }

    #[gpui::test]
    async fn a_project_opened_again_is_not_read_again(cx: &mut TestAppContext) {
        init_test(cx);
        let (held, project) = a_project(
            &[
                ("one.rs", "pub fn first() {}\n"),
                ("two.rs", "pub fn second() {}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        for (changed, parsed) in [(None, 2), (None, 0), (Some("pub fn later() {}\n"), 1)] {
            if let Some(contents) = changed {
                std::fs::write(held.path().join("two.rs"), contents).expect("the file on disk");
            }
            let index = open_index(project.clone(), index_dir.clone(), cx);
            cx.run_until_parked();
            assert_eq!(parsed_last(&index, cx), parsed);
            assert!(holds(&index, "first", cx));
            assert_eq!(holds(&index, "second", cx), changed.is_none());
            assert_eq!(holds(&index, "later", cx), changed.is_some());
        }
    }

    /// Whichever of them looks first leaves nothing for the other to find
    /// different.
    #[gpui::test]
    async fn two_indexes_over_one_store_both_learn_of_a_change(cx: &mut TestAppContext) {
        init_test(cx);
        let (held, project) = a_project(&[("one.rs", "pub fn first() {}\n")], cx).await;
        let (_held, index_dir) = a_scratch_index_dir();
        let one = open_index(project.clone(), index_dir.clone(), cx);
        cx.run_until_parked();
        let other = open_index(project.clone(), index_dir, cx);
        cx.run_until_parked();

        write(
            &project,
            &held.path().join("one.rs"),
            "pub fn changed() {}\n",
            cx,
        )
        .await;
        the_project_goes_quiet(cx);
        for index in [&one, &other] {
            assert!(!holds(index, "first", cx));
            assert!(holds(index, "changed", cx));
        }
    }

    #[gpui::test]
    async fn the_types_around_one_are_looked_for_in_the_background(cx: &mut TestAppContext) {
        init_test(cx);
        let (held, project) = a_project(
            &[(
                "one.rs",
                "pub trait Sweeps {}\npub struct Shelf;\nimpl Sweeps for Shelf {}\n",
            )],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project, index_dir, cx);
        cx.run_until_parked();

        let called = |name: &str, row: u32| call_hierarchy::Called {
            name: name.to_string(),
            kind: String::new(),
            path: held.path().join("one.rs"),
            row,
        };
        let asked = cx.update(|cx| call_hierarchy::supertypes(&index, &called("Shelf", 1), cx));
        assert!(
            !asked.is_ready(),
            "the answer is not worked out by whoever asks"
        );
        let named = |found: Option<Vec<call_hierarchy::Called>>| {
            found.map(|found| found.into_iter().map(|one| one.name).collect::<Vec<_>>())
        };
        assert_eq!(named(asked.await), Some(vec!["Sweeps".to_string()]));

        let asked = cx.update(|cx| call_hierarchy::subtypes(&index, &called("Sweeps", 0), cx));
        assert_eq!(named(asked.await), Some(vec!["Shelf".to_string()]));
        let asked = cx.update(|cx| call_hierarchy::subtypes(&index, &called("Sweeps", 7), cx));
        assert_eq!(named(asked.await), None, "it is not declared there");
    }

    #[gpui::test]
    async fn a_freshly_opened_project_builds_and_answers_a_query(cx: &mut TestAppContext) {
        init_test(cx);
        let (_held, project) = a_project(
            &[
                ("one.rs", "pub fn take_stock() {}\n"),
                ("two.rs", "pub fn read_one() {}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();

        let index = open_index(project, index_dir, cx);
        cx.run_until_parked();

        let state = index.read_with(cx, |index, _| index.state().clone());
        match state {
            State::Ready { symbols, .. } => {
                assert_eq!(symbols, 2, "one function defined in each of two files")
            }
            other => panic!("expected the index to be ready, found {other:?}"),
        }

        let found = index.read_with(cx, |index, _| index.candidates("takestock", 10));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "take_stock");
    }

    #[gpui::test]
    async fn saving_a_file_finds_its_new_definition_without_reparsing_the_rest(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (held, project) = a_project(
            &[
                ("one.rs", "pub fn first() {}\n"),
                ("two.rs", "pub fn second() {}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project.clone(), index_dir, cx);
        cx.run_until_parked();

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(held.path().join("one.rs"), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit([(end..end, "\npub fn added_later() {}\n")], None, cx);
        });
        // The real file has to carry the new text too: saving writes to the
        // project's own filesystem, and the index reads the disk. Written
        // before the save, so the change is already there when the event the
        // save emits sends the index to look.
        std::fs::write(
            held.path().join("one.rs"),
            "pub fn first() {}\n\npub fn added_later() {}\n",
        )
        .expect("the file on disk");
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .unwrap();
        the_project_goes_quiet(cx);

        let state = index.read_with(cx, |index, _| index.state().clone());
        let files_parsed = match state {
            State::Ready {
                files_parsed_last_pass,
                ..
            } => files_parsed_last_pass,
            other => panic!("expected the index to be ready, found {other:?}"),
        };
        assert_eq!(
            files_parsed, 1,
            "only the saved file should have been reparsed"
        );

        let found = index.read_with(cx, |index, _| index.candidates("addedlater", 10));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "added_later");
    }

    /// Reading the graph takes every include of the project, so a save pays for
    /// it only where it can come out different.
    #[test]
    fn a_save_reads_the_include_graph_again_only_where_the_includes_changed() {
        let project = tempfile::tempdir().expect("a directory");
        let root = project.path();
        for (name, contents) in [
            ("shelf.h", "int one(void);\n"),
            ("uses.c", "#include \"shelf.h\"\n"),
        ] {
            std::fs::write(root.join(name), contents).expect("a file");
        }
        let symbols = Symbols::open_in_memory().expect("a store");
        let is_read = |pass: &Pass| {
            run_pass(pass, root, 1, &symbols)
                .expect("the pass")
                .includes
                .is_some()
        };
        assert!(is_read(&Pass::InitialBuild));
        for (name, contents, expected) in [
            ("shelf.h", "int one(void);\nint two(void);\n", false),
            ("uses.c", "#include \"shelf.h\"\nint three;\n", false),
            ("uses.c", "int three;\n", true),
            ("new.h", "int four;\n", true),
            ("compile_commands.json", "[]\n", true),
        ] {
            let path = root.join(name);
            std::fs::write(&path, contents).expect("the save");
            assert_eq!(
                is_read(&Pass::These(vec![path])),
                expected,
                "{name}: {contents}"
            );
        }
    }

    #[gpui::test]
    async fn a_query_before_the_build_finishes_reports_building_not_empty(cx: &mut TestAppContext) {
        init_test(cx);
        let (_held, project) = a_project(&[("one.rs", "pub fn first() {}\n")], cx).await;
        let (_held, index_dir) = a_scratch_index_dir();

        // Deliberately not `run_until_parked`: the point of the test is what
        // a query answers before the background pass has had a chance to run
        // at all.
        let index = open_index(project, index_dir, cx);

        let state = index.read_with(cx, |index, _| index.state().clone());
        assert!(
            matches!(state, State::Building),
            "expected Building, found {state:?}"
        );
        let found = index.read_with(cx, |index, _| index.candidates("first", 10));
        assert!(
            found.is_empty(),
            "an index still building has nothing to answer from yet"
        );
    }

    #[gpui::test]
    async fn two_projects_keep_separate_indexes(cx: &mut TestAppContext) {
        init_test(cx);
        let (_held_a, project_a) = a_project(&[("a.rs", "pub fn only_in_a() {}\n")], cx).await;
        let (_held_b, project_b) = a_project(&[("b.rs", "pub fn only_in_b() {}\n")], cx).await;
        // The same index directory for both: this is exactly the case that
        // would collide if the two projects were keyed the same way.
        let (_held, index_dir) = a_scratch_index_dir();

        let index_a = open_index(project_a, index_dir.clone(), cx);
        let index_b = open_index(project_b, index_dir, cx);
        cx.run_until_parked();

        let leaked_into_a = index_a.read_with(cx, |index, _| index.candidates("onlyinb", 10));
        assert!(
            leaked_into_a.is_empty(),
            "b's symbol must not appear in a's index"
        );
        let leaked_into_b = index_b.read_with(cx, |index, _| index.candidates("onlyina", 10));
        assert!(
            leaked_into_b.is_empty(),
            "a's symbol must not appear in b's index"
        );

        let found_a = index_a.read_with(cx, |index, _| index.candidates("onlyina", 10));
        assert_eq!(found_a.len(), 1, "{found_a:?}");
        let found_b = index_b.read_with(cx, |index, _| index.candidates("onlyinb", 10));
        assert_eq!(found_b.len(), 1, "{found_b:?}");
    }

    #[gpui::test]
    async fn a_failed_open_carries_the_reason_and_later_queries_still_answer(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_project_at, project) = a_project(&[("one.rs", "pub fn first() {}\n")], cx).await;

        // A file sitting exactly where the index would need to create its
        // own directory: `create_dir_all` cannot succeed over an existing
        // file, so opening the store fails before any pass is even started.
        let held = tempfile::tempdir().expect("a directory for the test");
        let index_dir = held.path().join("symbol_index");
        std::fs::write(&index_dir, b"in the way").expect("the file blocking the directory");

        let index = open_index(project, index_dir, cx);

        let state = index.read_with(cx, |index, _| index.state().clone());
        match state {
            State::Failed { reason } => assert!(!reason.is_empty(), "a reason must be recorded"),
            other => panic!("expected Failed, found {other:?}"),
        }
        let found = index.read_with(cx, |index, _| index.candidates("anything", 10));
        assert!(
            found.is_empty(),
            "a failed index answers empty rather than panicking"
        );
    }

    /// A pass over a large project takes long enough to be met: a reader who
    /// asks while one runs gets what the last one found.
    #[gpui::test]
    async fn a_pass_that_is_running_does_not_silence_the_index(cx: &mut TestAppContext) {
        init_test(cx);
        let (_project_at, project) = a_project(
            &[
                ("one.rs", "pub fn first() {}\n"),
                ("two.rs", "pub fn second() {\n    first();\n}\n"),
            ],
            cx,
        )
        .await;
        let (_held, index_dir) = a_scratch_index_dir();
        let index = open_index(project, index_dir, cx);
        cx.run_until_parked();

        for pass in [Pass::InitialBuild, Pass::WholeProject] {
            index.update(cx, |index, cx| {
                index.start_pass(pass, cx);
                assert!(index.writer.is_none(), "the pass has taken the store");
                assert_eq!(
                    index
                        .where_declared("rust", "first")
                        .map(|(_, found)| (found.path, found.line)),
                    Some(("one.rs".to_string(), 1))
                );
                let Some(WhatItMeans::TheseAre(places)) = index.what_a_name_means("rust", "first")
                else {
                    panic!("the last finished pass resolved this name");
                };
                assert_eq!(places.len(), 1, "{places:?}");
                assert!(index.relations_of("one.rs").is_some());
            });
            cx.run_until_parked();
        }
    }

    /// Two windows over the same project must not each build their own
    /// index. `ensure_index_at` is what both `init`'s `cx.observe_new` and a
    /// second window opening later would call, so calling it twice here is
    /// exactly what two windows on one project do.
    #[gpui::test]
    async fn two_windows_over_one_project_share_one_index(cx: &mut TestAppContext) {
        init_test(cx);
        let (_project_at, project) = a_project(&[("one.rs", "pub fn first() {}\n")], cx).await;
        let (_held, index_dir) = a_scratch_index_dir();

        let (first, second) = cx.update(|cx| {
            let first = ensure_index_at(project.clone(), index_dir.clone(), cx);
            let second = ensure_index_at(project.clone(), index_dir, cx);
            (first, second)
        });

        assert_eq!(
            first.entity_id(),
            second.entity_id(),
            "two windows over the same project must share one index, not build two"
        );
    }
}
