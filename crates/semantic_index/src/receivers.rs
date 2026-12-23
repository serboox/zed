use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

use anyhow::{Context as _, Result};
use tree_sitter::Node;

use crate::candidates::{self, BroughtIn};
use crate::definitions::{Definition, Standing};
use crate::dependencies::MemberAbroad;
use crate::go_packages::{self, GoImport, GoModules};
use crate::includes::{IncludeGraph, Reached};
use crate::languages;
use crate::meaning::{self, Abroad, JavaTypes, Meant, RustPaths};
use crate::per_language;
use crate::resolution::Where;
use crate::said::{self, Said};
use crate::scopes::{InScope, LocalNames};
use crate::symbols::{HowDeclared, Symbols};
use crate::written_types::{
    self, FUTURE, SMART_POINTERS, WrittenType, c_declared_type, last_of, names_a_type_in_rust,
    rust_path, written_type,
};

/// How many selections, calls and bindings one receiver is followed through.
/// Every step rests on the one before it, so a long chain is mostly a way to be
/// wrong slowly -- and in C `auto x = x` leads to itself.
const MOST_STEPS: usize = 6;

/// How many types a member is looked for on, from the receiver's own upwards.
const MOST_TYPES: usize = 64;

/// A type name declared more often than this is not told apart from its rivals.
const MOST_OF_ONE_NAME: usize = 500;

/// How many members one type is listed with.
const MOST_MEMBERS: usize = 2000;

/// How much of a file is read for its import lines.
const HEAD_OF_A_FILE: u64 = 32 * 1024;

/// Names every Rust file has without importing them, so that a project's own
/// `Result` is meant only where a file says so.
const IN_THE_RUST_PRELUDE: &[&str] = &[
    "Box", "Drop", "Fn", "FnMut", "FnOnce", "Iterator", "Option", "Result", "String", "Vec",
];

const OUTSIDE_EVERY_RUST_PROJECT: &[&str] = &["std", "core", "alloc"];

/// Declared by `std` to hand back what they are called on.
const GIVES_THE_SAME: &[&str] = &["clone"];
const GIVES_THE_SAME_WRAPPER: &[&str] = &["as_ref", "as_mut", "take", "cloned"];
const TAKES_OUT_THE_HELD: &[&str] = &["unwrap", "expect", "unwrap_or_default", "unwrap_or"];

/// What the files around a question say about the names they use, read when it
/// is first asked for.
pub struct Surroundings<'a> {
    root: &'a Path,
    /// The file being asked from and its text, which may not be saved.
    open: Option<(&'a str, &'a str)>,
    go_modules: Option<&'a GoModules>,
    includes: Option<&'a IncludeGraph>,
    heads: RefCell<HashMap<String, Rc<Head>>>,
    said: RefCell<HashMap<String, Rc<Vec<Said>>>>,
    reached: RefCell<HashMap<String, Rc<Reached>>>,
}

#[derive(Default)]
struct Head {
    brought_in: Vec<BroughtIn>,
    go_imports: Vec<GoImport>,
}

enum Package {
    At(String),
    OutsideTheProject,
    CannotTell,
}

impl<'a> Surroundings<'a> {
    pub fn new(
        root: &'a Path,
        open: Option<(&'a str, &'a str)>,
        go_modules: Option<&'a GoModules>,
    ) -> Self {
        Self {
            root,
            open,
            go_modules,
            includes: None,
            heads: RefCell::default(),
            said: RefCell::default(),
            reached: RefCell::default(),
        }
    }

    pub fn with_includes(mut self, includes: Option<&'a IncludeGraph>) -> Self {
        self.includes = includes;
        self
    }

    /// What the file at `path` says of its package and of what it uses: the
    /// open one as it reads now, and any other as it was last read.
    pub(crate) fn said_by(
        &self,
        store: &Symbols,
        language: &str,
        path: &str,
    ) -> Result<Rc<Vec<Said>>> {
        if let Some(known) = self.said.borrow().get(path) {
            return Ok(known.clone());
        }
        let said = Rc::new(match self.open {
            Some((open, text)) if open == path => said::said_in_text(language, text),
            _ => store.said_by(path)?,
        });
        self.said
            .borrow_mut()
            .insert(path.to_string(), said.clone());
        Ok(said)
    }

    /// What a C or C++ file sees through its includes. `None` where nobody has
    /// worked out which file includes which.
    pub(crate) fn reached_from(
        &self,
        store: &Symbols,
        language: &str,
        path: &str,
    ) -> Result<Option<Rc<Reached>>> {
        let Some(includes) = self.includes else {
            return Ok(None);
        };
        if let Some(known) = self.reached.borrow().get(path) {
            return Ok(Some(known.clone()));
        }
        let said = self.said_by(store, language, path)?;
        let reached = Rc::new(includes.reached_from(path, &said));
        self.reached
            .borrow_mut()
            .insert(path.to_string(), reached.clone());
        Ok(Some(reached))
    }

    pub(crate) fn includes(&self) -> Option<&'a IncludeGraph> {
        self.includes
    }

    pub(crate) fn go_modules(&self) -> Option<&'a GoModules> {
        self.go_modules
    }

    /// The import a qualifier stands for in the Go file at `path`.
    pub(crate) fn go_import(&self, path: &str, qualifier: &str) -> Option<GoImport> {
        go_packages::what_a_qualifier_means(&self.head_of("go", path).go_imports, qualifier)
            .cloned()
    }

    fn head_of(&self, language: &str, path: &str) -> Rc<Head> {
        if let Some(known) = self.heads.borrow().get(path) {
            return known.clone();
        }
        let head = match self.open {
            Some((open, text)) if open == path => what_a_head_says(language, text),
            _ => self
                .read_the_head(path)
                .map(|text| what_a_head_says(language, &text))
                .unwrap_or_default(),
        };
        let head = Rc::new(head);
        self.heads
            .borrow_mut()
            .insert(path.to_string(), head.clone());
        head
    }

    /// `None` for a file that is gone, which then says nothing.
    fn read_the_head(&self, path: &str) -> Option<String> {
        let file = std::fs::File::open(self.root.join(path)).ok()?;
        let mut head = Vec::new();
        file.take(HEAD_OF_A_FILE).read_to_end(&mut head).ok()?;
        Some(String::from_utf8_lossy(&head).into_owned())
    }

    /// The directory a Go package qualifier written in the file at `path`
    /// stands for.
    fn package(&self, path: &str, qualifier: &str) -> Package {
        let Some(modules) = self.go_modules else {
            return Package::CannotTell;
        };
        let head = self.head_of("go", path);
        match go_packages::what_a_qualifier_means(&head.go_imports, qualifier) {
            Some(import) => modules
                .directory_of(&import.path)
                .map_or(Package::OutsideTheProject, Package::At),
            None => Package::CannotTell,
        }
    }
}

fn what_a_head_says(language: &str, text: &str) -> Head {
    Head {
        brought_in: candidates::brought_in_by(language, text),
        go_imports: match language {
            "go" => go_packages::grammar()
                .map(|grammar| go_packages::imports_of(text, grammar))
                .unwrap_or_default(),
            _ => Vec::new(),
        },
    }
}

/// A type some declaration writes, and the file it is written in, which is what
/// says which of several types of that name is meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    named: String,
    said_in: Rc<str>,
    holding: Option<Box<Seen>>,
}

impl Seen {
    pub(crate) fn plain(named: &str, said_in: &str) -> Self {
        Self {
            named: named.to_string(),
            said_in: said_in.into(),
            holding: None,
        }
    }

    /// `itself` is what `Self` means there: the type the member was reached on.
    fn written(written: &WrittenType, said_in: &Rc<str>, itself: Option<&Seen>) -> Self {
        if written.named == "Self"
            && let Some(itself) = itself
        {
            return itself.clone();
        }
        Self {
            named: written.named.clone(),
            said_in: said_in.clone(),
            holding: written
                .holding
                .as_ref()
                .map(|held| Box::new(Self::written(held, said_in, itself))),
        }
    }

    fn given(gives: &str, said_in: &str, itself: Option<&Seen>) -> Self {
        Self::written(&WrittenType::parse(gives), &said_in.into(), itself)
    }

    fn last_name(&self) -> &str {
        last_of(&self.named)
    }

    fn held(self) -> Option<Seen> {
        self.holding.map(|held| *held)
    }

    /// What `->` and `*` reach in C++, where a smart pointer has members of its
    /// own as well.
    fn behind_a_pointer(self) -> Option<Seen> {
        match SMART_POINTERS.contains(&self.last_name()) {
            true => self.held(),
            false => Some(self),
        }
    }
}

/// Which type of the project a name stands for.
pub(crate) struct TypeSaid {
    name: String,
    /// `None` where it is a type from outside the project.
    pub(crate) declared: Option<Definition>,
    /// The other types of the project that go by the same name.
    rivals: Vec<Definition>,
}

enum Chosen {
    This(usize),
    FromOutside,
    CannotTell,
}

/// What the store says about types and their members, for one language.
pub(crate) struct Types<'a> {
    pub(crate) store: &'a Symbols,
    pub(crate) language: &'a str,
    pub(crate) surroundings: &'a Surroundings<'a>,
}

impl Types<'_> {
    /// The type a written name means in the file it is written in, or `None`
    /// where it may mean several.
    pub(crate) fn said(&self, seen: &Seen) -> Result<Option<TypeSaid>> {
        let name = seen.last_name();
        let mut types = self
            .store
            .types_named(self.language, name, MOST_OF_ONE_NAME + 1)?;
        if types.len() > MOST_OF_ONE_NAME {
            return Ok(None);
        }
        let chosen = match types.is_empty() {
            true => Chosen::FromOutside,
            false => {
                let qualifier = seen.named.rsplit_once("::").map(|(qualifier, _)| qualifier);
                match self.language {
                    "rust" => self.rust_type(&types, seen, qualifier)?,
                    "go" => self.go_type(&types, seen, qualifier),
                    "java" => self.java_type(&types, seen, qualifier)?,
                    _ => self.c_type(&types, seen, qualifier)?,
                }
            }
        };
        let declared = match chosen {
            Chosen::CannotTell => return Ok(None),
            Chosen::FromOutside => None,
            Chosen::This(at) if at < types.len() => Some(types.swap_remove(at)),
            Chosen::This(_) => return Ok(None),
        };
        Ok(Some(TypeSaid {
            name: name.to_string(),
            declared,
            rivals: types,
        }))
    }

    fn rust_type(
        &self,
        types: &[Definition],
        seen: &Seen,
        qualifier: Option<&str>,
    ) -> Result<Chosen> {
        let placed = self.store.placement_of(&seen.said_in)?;
        let imports = self.store.imports_in(&seen.said_in)?;
        let (first, rest) = match seen.named.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (seen.named.as_str(), None),
        };
        let imported = imports
            .iter()
            .find(|import| import.binds && import.name == first)
            .map(|import| match rest {
                Some(rest) => format!("{}::{rest}", import.means),
                None => import.means.clone(),
            });

        if imported.is_none() && qualifier.is_none() {
            match the_only(types, |one| *one.path == *seen.said_in) {
                Matching::One(at) => return Ok(Chosen::This(at)),
                Matching::Several => return Ok(Chosen::CannotTell),
                Matching::None => {}
            }
            if let Some(placed) = &placed {
                let mut beside = Vec::new();
                for one in types {
                    beside.push(self.store.placement_of(&one.path)?.as_ref() == Some(placed));
                }
                if let Matching::One(at) = the_only(&beside, |is_beside| *is_beside) {
                    return Ok(Chosen::This(at));
                }
            }
            if let Some(placed) = &placed
                && let Some(chosen) =
                    chosen_among(types, RustPaths::over(self.store).named_in(placed, first)?)
            {
                return Ok(chosen);
            }
            if IN_THE_RUST_PRELUDE.contains(&first) {
                return Ok(Chosen::FromOutside);
            }
            // A glob import brings it in, and which one is not recorded.
            return Ok(match types {
                [_] => Chosen::This(0),
                _ => Chosen::CannotTell,
            });
        }

        let whole = imported.unwrap_or_else(|| seen.named.clone());
        let first = whole.split("::").next().unwrap_or_default();
        if OUTSIDE_EVERY_RUST_PROJECT.contains(&first) {
            return Ok(Chosen::FromOutside);
        }
        let Some(placed) = placed else {
            // Outside every crate this knows of, only the project's own path
            // roots say the type is one of the project's.
            return Ok(match (first, types) {
                ("crate" | "self" | "super", [_]) => Chosen::This(0),
                _ => Chosen::CannotTell,
            });
        };
        let mut places = Vec::with_capacity(types.len());
        for one in types {
            places.push(self.store.placement_of(&one.path)?.map(|place| {
                let whole = format!("{}::{}", place.path, one.name);
                (place.unit, whole)
            }));
        }
        let under_this_module = format!("self::{whole}");
        for means in [whole.as_str(), under_this_module.as_str()] {
            let Some(leads_to) = candidates::where_a_use_leads(&placed, means) else {
                continue;
            };
            if let Matching::One(at) = the_only(&places, |place| place.as_ref() == Some(&leads_to))
            {
                return Ok(Chosen::This(at));
            }
        }
        if let Some(Chosen::This(at)) = chosen_among(
            types,
            RustPaths::over(self.store).path_from(&placed, &whole)?,
        ) {
            return Ok(Chosen::This(at));
        }
        let unit = match first {
            "crate" | "self" | "super" => placed.unit.as_str(),
            other => other,
        };
        let is_in_the_unit = |place: &Option<(String, String)>| {
            place.as_ref().is_some_and(|(held_by, _)| held_by == unit)
        };
        Ok(match the_only(&places, is_in_the_unit) {
            Matching::One(at) => Chosen::This(at),
            Matching::Several => Chosen::CannotTell,
            Matching::None => {
                let is_ours =
                    self.store.holds_the_unit(unit)? || self.store.declares_a_module(first)?;
                match types {
                    _ if !is_ours => Chosen::FromOutside,
                    // Handed on by a crate that does not declare it.
                    [_] => Chosen::This(0),
                    _ => Chosen::CannotTell,
                }
            }
        })
    }

    fn go_type(&self, types: &[Definition], seen: &Seen, qualifier: Option<&str>) -> Chosen {
        let directory = match qualifier {
            None => candidates::directory_of(&seen.said_in).to_string(),
            Some(qualifier) => match self.surroundings.package(&seen.said_in, qualifier) {
                Package::At(directory) => directory,
                Package::OutsideTheProject => return Chosen::FromOutside,
                Package::CannotTell => return Chosen::CannotTell,
            },
        };
        match the_only(types, |one| {
            candidates::directory_of(&one.path) == directory
        }) {
            Matching::One(at) => Chosen::This(at),
            Matching::Several => Chosen::CannotTell,
            Matching::None => Chosen::FromOutside,
        }
    }

    fn java_type(
        &self,
        types: &[Definition],
        seen: &Seen,
        qualifier: Option<&str>,
    ) -> Result<Chosen> {
        let by_the_imports = JavaTypes {
            store: self.store,
            surroundings: self.surroundings,
        }
        .named(
            &seen.said_in,
            &[],
            qualifier
                .map(|qualifier| qualifier.replace("::", "."))
                .as_deref(),
            seen.last_name(),
        )?;
        if let Some(chosen) = chosen_among(types, by_the_imports) {
            return Ok(chosen);
        }
        Ok(self.java_type_by_where_files_are(types, seen, qualifier))
    }

    fn java_type_by_where_files_are(
        &self,
        types: &[Definition],
        seen: &Seen,
        qualifier: Option<&str>,
    ) -> Chosen {
        if let Some(qualifier) = qualifier {
            let outer = last_of(qualifier);
            let as_a_file = BroughtIn::File(seen.named.replace("::", "/"));
            return match the_only(types, |one| {
                one.owner.as_deref() == Some(outer) || as_a_file.holds(&one.path)
            }) {
                Matching::One(at) => Chosen::This(at),
                Matching::Several => Chosen::CannotTell,
                Matching::None => Chosen::FromOutside,
            };
        }
        let head = self.surroundings.head_of(self.language, &seen.said_in);
        let is_imported_by_name = |part: &BroughtIn| match part {
            BroughtIn::File(file) => file.rsplit('/').next() == Some(seen.named.as_str()),
            BroughtIn::Directory(_) => false,
        };
        let is_beside = |one: &Definition| {
            candidates::directory_of(&one.path) == candidates::directory_of(&seen.said_in)
        };
        let is_brought_in =
            |one: &Definition| head.brought_in.iter().any(|part| part.holds(&one.path));

        if let Matching::One(at) = the_only(types, |one| *one.path == *seen.said_in) {
            return Chosen::This(at);
        }
        if head.brought_in.iter().any(is_imported_by_name) {
            return match the_only(types, is_brought_in) {
                Matching::One(at) => Chosen::This(at),
                Matching::Several => Chosen::CannotTell,
                Matching::None => Chosen::FromOutside,
            };
        }
        for is_near in [&is_beside as &dyn Fn(&Definition) -> bool, &is_brought_in] {
            match the_only(types, is_near) {
                Matching::One(at) => return Chosen::This(at),
                Matching::Several => return Chosen::CannotTell,
                Matching::None => {}
            }
        }
        // Nested in a class this one extends, or out of a package imported
        // whole.
        Chosen::CannotTell
    }

    fn c_type(&self, types: &[Definition], seen: &Seen, qualifier: Option<&str>) -> Result<Chosen> {
        let reached = self
            .surroundings
            .reached_from(self.store, self.language, &seen.said_in)?;
        let is_reached = |one: &Definition| {
            reached
                .as_ref()
                .is_some_and(|reached| reached.contains(&one.path))
        };
        if let Some(qualifier) = qualifier {
            let scope = last_of(qualifier);
            let is_in_the_scope = |one: &Definition| one.owner.as_deref() == Some(scope);
            return Ok(match the_only(types, is_in_the_scope) {
                Matching::One(at) => Chosen::This(at),
                Matching::None if scope == "std" => Chosen::FromOutside,
                Matching::None => Chosen::CannotTell,
                Matching::Several => {
                    match the_only(types, |one| is_in_the_scope(one) && is_reached(one)) {
                        Matching::One(at) => Chosen::This(at),
                        _ => Chosen::CannotTell,
                    }
                }
            });
        }
        if let [_] = types {
            return Ok(Chosen::This(0));
        }
        let head = self.surroundings.head_of(self.language, &seen.said_in);
        let is_here = |one: &Definition| *one.path == *seen.said_in;
        let is_brought_in =
            |one: &Definition| head.brought_in.iter().any(|part| part.holds(&one.path));
        let is_beside = |one: &Definition| {
            candidates::directory_of(&one.path) == candidates::directory_of(&seen.said_in)
        };
        for is_near in [
            &is_here as &dyn Fn(&Definition) -> bool,
            &is_brought_in,
            &is_reached,
            &is_beside,
        ] {
            match the_only(types, is_near) {
                Matching::One(at) => return Ok(Chosen::This(at)),
                Matching::Several => return Ok(Chosen::CannotTell),
                Matching::None => {}
            }
        }
        Ok(Chosen::CannotTell)
    }

    /// Whether what the file at `path` says of a type of this name, it says of
    /// this one and not of a rival.
    pub(crate) fn is_said_of(&self, said: &TypeSaid, path: &str) -> Result<bool> {
        let Some(declared) = &said.declared else {
            return Ok(said.rivals.is_empty());
        };
        if declared.path == path || said.rivals.is_empty() {
            return Ok(true);
        }
        match self.language {
            "go" => Ok(candidates::directory_of(&declared.path) == candidates::directory_of(path)),
            "rust" => {
                let unit_of = |path: &str| -> Result<Option<String>> {
                    Ok(self.store.placement_of(path)?.map(|placed| placed.unit))
                };
                let Some(unit) = unit_of(path)? else {
                    return Ok(false);
                };
                if unit_of(&declared.path)?.as_ref() != Some(&unit) {
                    return Ok(false);
                }
                for rival in &said.rivals {
                    if unit_of(&rival.path)?.as_ref() == Some(&unit) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            // The header and the body beside it.
            _ => Ok(candidates::without_its_extension(&declared.path)
                == candidates::without_its_extension(path)),
        }
    }

    /// The members of a type called `name`, taken from the nearest type that
    /// has one on the way up through what it is built on -- or, with no name
    /// given, everything on that way.
    ///
    /// `None` where it cannot be said which type is meant.
    pub(crate) fn members(
        &self,
        receiver: &Seen,
        name: Option<&str>,
    ) -> Result<Option<Vec<Definition>>> {
        let mut waiting = VecDeque::from([receiver.clone()]);
        let mut looked_at: HashSet<(String, Option<(String, u32)>)> = HashSet::new();
        let mut collected = Vec::new();
        while let Some(seen) = waiting.pop_front() {
            if looked_at.len() >= MOST_TYPES {
                break;
            }
            let Some(said) = self.said(&seen)? else {
                if looked_at.is_empty() {
                    return Ok(None);
                }
                continue;
            };
            let identity = said
                .declared
                .as_ref()
                .map(|declared| (declared.path.clone(), declared.line));
            if !looked_at.insert((said.name.clone(), identity)) {
                continue;
            }

            let mut own = Vec::new();
            for one in self
                .store
                .members_of(self.language, &said.name, name, MOST_MEMBERS)?
            {
                if self.is_said_of(&said, &one.path)? {
                    own.push(one);
                }
            }
            for (path, base) in self.store.bases_of(self.language, &said.name)? {
                if !self.is_said_of(&said, &path)? {
                    continue;
                }
                let base = Seen::plain(&base.written, &path);
                // An embedded struct is a field called after its type.
                if self.language == "go"
                    && own.is_empty()
                    && Some(base.last_name()) == name
                    && let Some(embedded) = self.said(&base)?.and_then(|said| said.declared)
                {
                    own.push(embedded);
                }
                waiting.push_back(base);
            }
            if name.is_some() && !own.is_empty() {
                return Ok(Some(own));
            }
            collected.extend(own);
            waiting.extend(self.stands_for(&said)?);
        }
        Ok(Some(collected))
    }

    /// Where the types from outside the project are declared that `receiver` is
    /// or is built on, nearest first.
    pub(crate) fn outside_types(&self, receiver: &Seen) -> Result<Vec<Abroad>> {
        let mut waiting = VecDeque::from([receiver.clone()]);
        let mut looked_at: HashSet<(String, String)> = HashSet::new();
        let mut found: Vec<Abroad> = Vec::new();
        while let Some(seen) = waiting.pop_front() {
            if looked_at.len() >= MOST_TYPES
                || !looked_at.insert((seen.named.clone(), seen.said_in.to_string()))
            {
                continue;
            }
            let Some(said) = self.said(&seen)? else {
                continue;
            };
            if said.declared.is_none() {
                for abroad in meaning::type_abroad(
                    self.store,
                    self.surroundings,
                    self.language,
                    &seen.said_in,
                    &seen.named,
                )? {
                    if !found.contains(&abroad) {
                        found.push(abroad);
                    }
                }
                continue;
            }
            for (path, base) in self.store.bases_of(self.language, &said.name)? {
                if self.is_said_of(&said, &path)? {
                    waiting.push_back(Seen::plain(&base.written, &path));
                }
            }
            waiting.extend(self.stands_for(&said)?);
        }
        Ok(found)
    }

    /// The type an alias is another name of, and the one a `Deref` leads to.
    fn stands_for(&self, said: &TypeSaid) -> Result<Vec<Seen>> {
        let mut found = Vec::new();
        if let Some(declared) = &said.declared
            && matches!(
                declared.kind.as_str(),
                "type_item" | "type_alias" | "type_definition" | "type_spec" | "alias_declaration"
            )
            && let Some(gives) = &declared.signature.gives
        {
            found.push(Seen::given(gives, &declared.path, None));
        }
        if self.language == "rust" {
            let targets = self
                .store
                .members_of(self.language, &said.name, Some("Target"), 2)?;
            if let [target] = targets.as_slice()
                && let Some(gives) = &target.signature.gives
                && self.is_said_of(said, &target.path)?
            {
                found.push(Seen::given(gives, &target.path, None));
            }
        }
        Ok(found)
    }

    /// The type a member gives where it is reached on `receiver`.
    fn given_by(&self, receiver: &Seen, name: &str, called: bool) -> Result<Option<Seen>> {
        let found = self.members(receiver, Some(name))?.unwrap_or_default();
        Ok(what_they_give(
            &the_ones_meant(found, called, None),
            Some(receiver),
        ))
    }
}

/// What the file's own imports say, as a choice among the types of one name.
/// `None` where they do not say.
fn chosen_among(types: &[Definition], meant: Meant) -> Option<Chosen> {
    match meant {
        Meant::This(found) => types
            .iter()
            .position(|one| one.path == found.path && one.line == found.line)
            .map(Chosen::This),
        Meant::Outside {
            for_certain: true, ..
        } => Some(Chosen::FromOutside),
        Meant::Outside { .. } | Meant::CannotTell => None,
    }
}

/// The type every one of several declarations gives, or `None` where they
/// differ.
fn what_they_give(found: &[Definition], receiver: Option<&Seen>) -> Option<Seen> {
    let (first, rest) = found.split_first()?;
    if per_language::declares_a_type(&first.language, &first.kind) {
        return rest
            .is_empty()
            .then(|| Seen::plain(&first.name, &first.path));
    }
    if first.kind == "enum_variant" {
        return receiver.cloned();
    }
    let gives = first.signature.gives.as_deref()?;
    rest.iter()
        .all(|one| one.signature.gives.as_deref() == Some(gives))
        .then(|| Seen::given(gives, &first.path, receiver))
}

/// Of the members one type has under one name, those a use of it can mean: the
/// method where it is called and the field where it is not, and the body rather
/// than the prototype.
pub(crate) fn the_ones_meant(
    mut found: Vec<Definition>,
    called: bool,
    given: Option<usize>,
) -> Vec<Definition> {
    let is_a_field = |one: &Definition| {
        matches!(
            one.kind.as_str(),
            "field_declaration" | "field_identifier" | "pointer_declarator"
        ) && one.language != "cpp"
    };
    if found.iter().any(|one| is_a_field(one) != called) {
        found.retain(|one| is_a_field(one) != called);
    }
    if let Some(given) = given {
        meaning::keep_what_can_be_given(&mut found, given);
    }
    let bodies = found
        .iter()
        .filter(|one| one.standing == Standing::Defines)
        .count();
    // Fewer bodies than prototypes leaves an overload whose body is elsewhere.
    if bodies > 0 && bodies >= found.len() - bodies {
        found.retain(|one| one.standing == Standing::Defines);
    }
    found
}

enum Matching {
    None,
    One(usize),
    Several,
}

fn the_only<T>(among: &[T], is_meant: impl Fn(&T) -> bool) -> Matching {
    let mut matching = among
        .iter()
        .enumerate()
        .filter(|(_, one)| is_meant(one))
        .map(|(at, _)| at);
    match (matching.next(), matching.next()) {
        (None, _) => Matching::None,
        (Some(at), None) => Matching::One(at),
        _ => Matching::Several,
    }
}

/// One text and its parse, for as many questions as are asked about it.
pub struct ParsedText {
    pub(crate) language: String,
    text: String,
    pub(crate) tree: tree_sitter::Tree,
    pub(crate) names: LocalNames,
}

impl ParsedText {
    /// `None` for a language whose members nothing here knows.
    pub fn read(language: &str, text: String) -> Result<Option<Self>> {
        if !written_types::members_are_known(language) {
            return Ok(None);
        }
        let grammar = languages::grammar_parsing(language)
            .with_context(|| format!("the editor ships no grammar for {language}"))?;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar)
            .with_context(|| format!("loading the {language} grammar"))?;
        let tree = languages::parsed(&mut parser, language, text.as_bytes())
            .with_context(|| format!("parsing this {language} text"))?;
        let names = LocalNames::in_tree(language, &tree, text.as_bytes());
        Ok(Some(Self {
            language: language.to_string(),
            text,
            tree,
            names,
        }))
    }

    pub(crate) fn word_at(&self, start: usize) -> Option<Node<'_>> {
        self.tree
            .root_node()
            .named_descendant_for_byte_range(start, start + 1)
            .filter(|node| node.start_byte() == start && node.named_child_count() == 0)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// What the word starting at `start` is selected from, where that is one name and
    /// no local of the place it is written at: in Go, a package then.
    pub fn qualifier_of(&self, start: usize) -> Option<&str> {
        let word = self.word_at(start)?;
        let parent = word.parent()?;
        let qualifier = match parent.kind() {
            "selector_expression" => parent.child_by_field_name("operand")?,
            "qualified_type" => parent.child_by_field_name("package")?,
            _ => return None,
        };
        if qualifier == word || qualifier.named_child_count() > 0 {
            return None;
        }
        let name = self.text.get(qualifier.byte_range())?;
        (self.names.meaning_of(name, qualifier.start_byte()) == crate::scopes::InScope::NotLocal)
            .then_some(name)
    }
}

/// What is known of the type a name is a member of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhoseMember {
    /// The name is not written as a member, or nothing says of what type.
    NotSaid,
    /// The type is known, and nothing in the project declares such a member of
    /// it. Whatever else goes by that name is not what is meant.
    NotOfTheProject,
    /// What that type declares under the name. More than one is an overload.
    These(Vec<Definition>),
}

/// Finds whose member a name is from what the declarations around it say.
pub struct Members<'a> {
    types: Types<'a>,
    path: &'a str,
    text: &'a ParsedText,
}

/// What a member is selected from.
enum On<'tree> {
    Value(Node<'tree>),
    /// The same through `->`.
    Pointer(Node<'tree>),
    /// `Shelf::`, or the type of a literal whose field is named.
    Type(Node<'tree>),
    /// Nothing: a name inside a class may be a member of it.
    TheClassAround,
}

impl On<'_> {
    fn is_a_value(&self) -> bool {
        matches!(self, Self::Value(_) | Self::Pointer(_))
    }
}

/// Leaves the members that can be selected there, each name once.
pub(crate) fn keep_what_can_be_written(found: &mut Vec<Definition>, is_on_a_value: bool) {
    found.retain(|one| {
        let belongs_to_the_type = matches!(
            one.kind.as_str(),
            "enum_variant" | "const_item" | "associated_type"
        ) || per_language::declares_a_type(&one.language, &one.kind);
        one.standing != Standing::Attaches && !(is_on_a_value && belongs_to_the_type)
    });
    let mut offered: HashSet<String> = HashSet::new();
    found.retain(|one| offered.insert(one.name.clone()));
}

struct Asked<'tree> {
    on: On<'tree>,
    called: bool,
    /// How many arguments it is called with, where overloads are told by that.
    given: Option<usize>,
}

/// What a scope says about a name.
enum Bound<'tree> {
    Typed(Seen),
    To(Node<'tree>),
    /// To what the value holds, as `if let Some(name) = value`.
    ToTheHeld(Node<'tree>),
    /// Something binds it, and nothing says to what.
    Unclear,
    NotHere,
}

impl<'a> Members<'a> {
    /// `path` is the file the text is of, relative to the project's root.
    pub fn new(
        store: &'a Symbols,
        surroundings: &'a Surroundings<'a>,
        path: &'a str,
        text: &'a ParsedText,
    ) -> Self {
        Self {
            types: Types {
                store,
                language: &text.language,
                surroundings,
            },
            path,
            text,
        }
    }

    /// Whose member the word starting at byte `start` is.
    pub fn whose(&self, start: usize) -> Result<WhoseMember> {
        let Some(word) = self.word_at(start) else {
            return Ok(WhoseMember::NotSaid);
        };
        let Some(asked) = self.asked(word) else {
            return Ok(WhoseMember::NotSaid);
        };
        let name = self.text_of(word);
        if matches!(asked.on, On::TheClassAround) {
            for around in self.types_around(word).into_iter().flatten() {
                let mut found = self.types.members(&around, Some(name))?.unwrap_or_default();
                // The name of the class inside it is the class, unless a
                // constructor is called.
                found.retain(|one| asked.called || one.standing != Standing::Attaches);
                if !found.is_empty() {
                    let meant = the_ones_meant(found, asked.called, asked.given);
                    return Ok(WhoseMember::These(meant));
                }
            }
            return Ok(WhoseMember::NotSaid);
        }
        let Some(receiver) = self.receiver(&asked.on)? else {
            return Ok(WhoseMember::NotSaid);
        };
        Ok(match self.types.members(&receiver, Some(name))? {
            None => WhoseMember::NotSaid,
            Some(found) if found.is_empty() => WhoseMember::NotOfTheProject,
            Some(found) => WhoseMember::These(the_ones_meant(found, asked.called, asked.given)),
        })
    }

    /// The member the word starting at byte `start` is of a type from outside
    /// the project, for what holds the sources of those to look for.
    pub fn abroad(&self, start: usize) -> Result<Option<MemberAbroad>> {
        self.looked_for_abroad(start, false)
    }

    /// The same for every member that could be written there.
    pub fn all_abroad(&self, start: usize) -> Result<Option<MemberAbroad>> {
        self.looked_for_abroad(start, true)
    }

    fn looked_for_abroad(&self, start: usize, all: bool) -> Result<Option<MemberAbroad>> {
        let Some(word) = self.word_at(start) else {
            return Ok(None);
        };
        let Some(asked) = self.asked(word) else {
            return Ok(None);
        };
        let is_on_a_value = asked.on.is_a_value();
        let Some(receiver) = self.receiver(&asked.on)? else {
            return Ok(None);
        };
        let of = self.types.outside_types(&receiver)?;
        Ok((!of.is_empty()).then(|| MemberAbroad {
            of,
            name: (!all).then(|| self.text_of(word).to_string()),
            called: asked.called,
            given: asked.given,
            on_a_value: is_on_a_value,
        }))
    }

    /// Everything that could be written where the word starting at `start` is,
    /// nearest type first and each name once, or `None` where the type it would
    /// be a member of is not known.
    pub fn all_at(&self, start: usize) -> Result<Option<Vec<Definition>>> {
        let Some(asked) = self.word_at(start).and_then(|word| self.asked(word)) else {
            return Ok(None);
        };
        let is_on_a_value = asked.on.is_a_value();
        let Some(receiver) = self.receiver(&asked.on)? else {
            return Ok(None);
        };
        let Some(mut found) = self.types.members(&receiver, None)? else {
            return Ok(None);
        };
        keep_what_can_be_written(&mut found, is_on_a_value);
        Ok(Some(found))
    }

    fn contents(&self) -> &'a [u8] {
        self.text.text.as_bytes()
    }

    fn text_of(&self, node: Node) -> &'a str {
        node.utf8_text(self.contents()).unwrap_or_default()
    }

    fn language(&self) -> &'a str {
        &self.text.language
    }

    fn word_at(&self, start: usize) -> Option<Node<'a>> {
        self.text.word_at(start)
    }

    fn written(&self, node: Node<'a>) -> Option<Seen> {
        let written = written_type(self.language(), node, self.contents())?;
        let itself = match self.language() {
            "rust" => self.itself(node),
            _ => None,
        };
        Some(Seen::written(&written, &self.path.into(), itself.as_ref()))
    }

    /// The same where `Self` cannot be written, or is what is being worked out.
    fn named_outright(&self, node: Node) -> Option<Seen> {
        written_type(self.language(), node, self.contents()).map(|written| self.here(&written))
    }

    fn here(&self, written: &WrittenType) -> Seen {
        Seen::written(written, &self.path.into(), None)
    }

    /// How the word at `node` is written as a member, or `None` where it is
    /// not.
    fn asked(&self, node: Node<'a>) -> Option<Asked<'a>> {
        let mut selected = node;
        let mut parent = node.parent()?;
        if matches!(parent.kind(), "template_method" | "template_function") {
            selected = parent;
            parent = parent.parent()?;
        }
        let fills = |field: &str| parent.child_by_field_name(field) == Some(selected);
        let on = match (self.language(), parent.kind()) {
            ("rust", "field_expression") if fills("field") => {
                On::Value(parent.child_by_field_name("value")?)
            }
            ("rust", "scoped_identifier" | "scoped_type_identifier") if fills("name") => {
                On::Type(parent.child_by_field_name("path")?)
            }
            ("rust", "field_initializer") if fills("field") => {
                On::Type(parent.parent()?.parent()?.child_by_field_name("name")?)
            }
            ("rust", "field_pattern") if fills("name") => {
                On::Type(parent.parent()?.child_by_field_name("type")?)
            }
            // The arguments of a macro are its tokens and nothing more.
            ("rust", "token_tree") => On::Value(selected_from_in_tokens(node)?),
            ("go", "selector_expression") if fills("field") => {
                On::Value(parent.child_by_field_name("operand")?)
            }
            ("go", "literal_element") => On::Type(type_of_a_go_literal_with_key(parent)?),
            ("java", "method_invocation") if fills("name") => {
                match parent.child_by_field_name("object") {
                    Some(object) => On::Value(object),
                    None => On::TheClassAround,
                }
            }
            ("java", "field_access") if fills("field") => {
                On::Value(parent.child_by_field_name("object")?)
            }
            ("c" | "cpp", "field_expression") if fills("field") => {
                let from = parent.child_by_field_name("argument")?;
                match self.is_written_with_an_arrow(parent) {
                    true => On::Pointer(from),
                    false => On::Value(from),
                }
            }
            ("cpp", "qualified_identifier") if fills("name") => On::Type(parent),
            ("cpp", "field_initializer") => On::TheClassAround,
            ("cpp", "template_type") if fills("name") => On::TheClassAround,
            ("java" | "cpp", _)
                if (node.kind() == "identifier"
                    || self.language() == "cpp" && node.kind() == "type_identifier")
                    && !fills("name") =>
            {
                match self
                    .text
                    .names
                    .meaning_of(self.text_of(node), node.start_byte())
                {
                    InScope::NotLocal => On::TheClassAround,
                    InScope::Local(_) | InScope::PerhapsLocal => return None,
                }
            }
            _ => return None,
        };
        let mut given = None;
        let called = match parent.kind() {
            "method_invocation" => {
                given = Some(meaning::arguments_in(parent));
                true
            }
            "token_tree" => node.next_sibling().is_some_and(|next| {
                next.kind() == "token_tree" && self.text_of(next).starts_with('(')
            }),
            kind => {
                let mut whole = match kind {
                    "field_expression"
                    | "scoped_identifier"
                    | "selector_expression"
                    | "qualified_identifier" => parent,
                    _ => selected,
                };
                while let Some(around) = whole.parent()
                    && matches!(around.kind(), "generic_function" | "qualified_identifier")
                {
                    whole = around;
                }
                let call = whole.parent().filter(|call| {
                    call.kind() == "call_expression"
                        && call.child_by_field_name("function") == Some(whole)
                });
                if self.language() == "cpp" {
                    given = call.map(meaning::arguments_in);
                }
                call.is_some()
            }
        };
        Some(Asked { on, called, given })
    }

    fn is_written_with_an_arrow(&self, selection: Node) -> bool {
        let mut cursor = selection.walk();
        selection
            .children(&mut cursor)
            .any(|child| child.kind() == "->")
    }

    fn receiver(&self, on: &On<'a>) -> Result<Option<Seen>> {
        match on {
            On::Value(value) => self.seen(*value, MOST_STEPS),
            On::Pointer(value) => Ok(self
                .seen(*value, MOST_STEPS)?
                .and_then(Seen::behind_a_pointer)),
            On::Type(node) => match self.language() {
                "rust" => Ok(self.rust_type_at(*node)),
                "cpp" => self.cpp_scope_of(*node),
                _ => Ok(self.written(*node)),
            },
            On::TheClassAround => Ok(None),
        }
    }

    /// The type the value `node` has, by what is written.
    fn seen(&self, node: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        let Some(steps) = steps.checked_sub(1) else {
            return Ok(None);
        };
        match self.language() {
            "rust" => self.rust_value(node, steps),
            "go" => self.go_value(node, steps),
            "java" => self.java_value(node, steps),
            _ => self.c_value(node, steps),
        }
    }

    /// The same for a node that only wraps another, which is no step.
    fn inside(&self, node: Option<Node<'a>>, steps: usize) -> Result<Option<Seen>> {
        match node {
            Some(node) => self.seen(node, steps + 1),
            None => Ok(None),
        }
    }

    fn given_by(
        &self,
        value: Node<'a>,
        name: Node,
        called: bool,
        steps: usize,
    ) -> Result<Option<Seen>> {
        match self.seen(value, steps)? {
            Some(receiver) => self.types.given_by(&receiver, self.text_of(name), called),
            None => Ok(None),
        }
    }

    fn given_by_the_class_around(
        &self,
        node: Node<'a>,
        name: &str,
        called: bool,
    ) -> Result<Option<Seen>> {
        for around in self.types_around(node).into_iter().flatten() {
            if let Some(given) = self.types.given_by(&around, name, called)? {
                return Ok(Some(given));
            }
        }
        Ok(None)
    }

    fn what_a_binding_gives(&self, bound: Bound<'a>, steps: usize) -> Result<Option<Seen>> {
        match bound {
            Bound::Typed(seen) => Ok(Some(seen)),
            Bound::To(value) => self.seen(value, steps),
            Bound::ToTheHeld(value) => Ok(self.seen(value, steps)?.and_then(Seen::held)),
            Bound::Unclear | Bound::NotHere => Ok(None),
        }
    }

    /// The types whose bodies `node` is written in, innermost first. `None`
    /// stands for one with no name.
    fn types_around(&self, node: Node<'a>) -> Vec<Option<Seen>> {
        let mut found = Vec::new();
        let mut current = node;
        while let Some(parent) = current.parent() {
            match (self.language(), parent.kind()) {
                ("rust", "impl_item") => {
                    let implemented_for = parent.child_by_field_name("type");
                    found.push(implemented_for.and_then(|named| self.named_outright(named)));
                }
                ("rust", "trait_item")
                | (
                    "java",
                    "class_declaration"
                    | "interface_declaration"
                    | "enum_declaration"
                    | "record_declaration",
                )
                | ("cpp", "class_specifier" | "struct_specifier") => {
                    let name = parent.child_by_field_name("name");
                    found.push(name.and_then(|name| self.named_outright(name)));
                }
                ("java", "object_creation_expression") if current.kind() == "class_body" => {
                    found.push(None);
                }
                // `void Shelf::sweep() { .. }` is written inside no class.
                ("cpp", "function_definition") => {
                    if let Some(scope) = scope_of_a_cpp_body(parent, self.contents()) {
                        found.push(Some(Seen::plain(&scope, self.path)));
                    }
                }
                _ => {}
            }
            current = parent;
        }
        found
    }

    /// What `self` and `this` are where `node` is written.
    fn itself(&self, node: Node<'a>) -> Option<Seen> {
        self.types_around(node).into_iter().next().flatten()
    }

    fn rust_type_at(&self, node: Node<'a>) -> Option<Seen> {
        if self.text_of(node) == "Self" {
            return self.itself(node);
        }
        let path = rust_path(node, self.contents())?;
        if !names_a_type_in_rust(last_of(&path)) {
            return None;
        }
        self.written(node)
    }

    fn rust_value(&self, node: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "self" => Ok(self.itself(node)),
            "identifier" => {
                if let Some(from) = selected_from_in_tokens(node) {
                    return self.given_by(from, node, false, steps);
                }
                if self.is_bound_among_tokens(node) {
                    return Ok(None);
                }
                match self.bound_in_rust(node, self.text_of(node)) {
                    Bound::NotHere => self.given_by_an_item(self.text_of(node), false),
                    bound => self.what_a_binding_gives(bound, steps),
                }
            }
            "parenthesized_expression" | "reference_expression" | "unary_expression" => {
                let inner = field("value").or_else(|| node.named_child(0));
                self.inside(inner, steps)
            }
            "try_expression" => Ok(self
                .inside(node.named_child(0), steps)?
                .and_then(Seen::held)),
            "await_expression" => Ok(self
                .inside(node.named_child(0), steps)?
                .filter(|seen| seen.last_name() == FUTURE)
                .and_then(Seen::held)),
            "struct_expression" => Ok(field("name").and_then(|name| self.rust_type_at(name))),
            "type_cast_expression" => Ok(field("type").and_then(|written| self.written(written))),
            "field_expression" => match (field("value"), field("field")) {
                (Some(value), Some(name)) => self.given_by(value, name, false, steps),
                _ => Ok(None),
            },
            "scoped_identifier" => {
                let on = field("path").and_then(|path| self.rust_type_at(path));
                match (on, field("name")) {
                    (Some(on), Some(name)) => self.types.given_by(&on, self.text_of(name), false),
                    _ => Ok(None),
                }
            }
            "call_expression" => {
                let Some(mut function) = field("function") else {
                    return Ok(None);
                };
                if function.kind() == "generic_function"
                    && let Some(inner) = function.child_by_field_name("function")
                {
                    function = inner;
                }
                self.rust_call(node, function, steps)
            }
            _ => Ok(None),
        }
    }

    /// Whether what binds a Rust name is written among the tokens of a macro,
    /// where nothing says what it is bound to.
    fn is_bound_among_tokens(&self, node: Node<'a>) -> bool {
        let meant = self
            .text
            .names
            .meaning_of(self.text_of(node), node.start_byte());
        let InScope::Local(local) = meant else {
            return false;
        };
        self.word_at(local.declared.start)
            .and_then(|binding| binding.parent())
            .is_some_and(|around| around.kind() == "token_tree")
    }

    fn rust_call(&self, call: Node<'a>, function: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        match function.kind() {
            "identifier" => match self.bound_in_rust(function, self.text_of(function)) {
                Bound::NotHere => self.given_by_an_item(self.text_of(function), true),
                _ => Ok(None),
            },
            "field_expression" => {
                let (Some(value), Some(name)) = (
                    function.child_by_field_name("value"),
                    function.child_by_field_name("field"),
                ) else {
                    return Ok(None);
                };
                let Some(receiver) = self.seen(value, steps)? else {
                    return Ok(None);
                };
                let name = self.text_of(name);
                if receiver.holding.is_some() && TAKES_OUT_THE_HELD.contains(&name) {
                    return Ok(receiver.held());
                }
                if receiver.holding.is_some() && GIVES_THE_SAME_WRAPPER.contains(&name) {
                    return Ok(Some(receiver));
                }
                let given = self.types.given_by(&receiver, name, true)?;
                Ok(given.or_else(|| GIVES_THE_SAME.contains(&name).then_some(receiver)))
            }
            "scoped_identifier" => {
                let (Some(path), Some(name)) = (
                    function.child_by_field_name("path"),
                    function.child_by_field_name("name"),
                ) else {
                    return Ok(None);
                };
                let name = self.text_of(name);
                if name == "new" && matches!(self.text_of(path), "Box" | "Rc" | "Arc") {
                    let wrapped = call
                        .child_by_field_name("arguments")
                        .and_then(|arguments| arguments.named_child(0));
                    return self.inside(wrapped, steps);
                }
                match self.rust_type_at(path) {
                    Some(on) => self.types.given_by(&on, name, true),
                    None if names_a_type_in_rust(last_of(self.text_of(path))) => Ok(None),
                    None => self.given_by_an_item(name, true),
                }
            }
            _ => Ok(None),
        }
    }

    /// What a function, a constant or a tuple struct that belongs to no type
    /// gives, where the project has one of that name.
    fn given_by_an_item(&self, name: &str, called: bool) -> Result<Option<Seen>> {
        let HowDeclared::Once(only) = self.types.store.how_declared(self.language(), name)? else {
            return Ok(None);
        };
        let is_a_function = matches!(
            only.kind.as_str(),
            "function_item" | "function_signature_item" | "function_definition"
        ) || matches!(only.standing, Standing::Announces(_));
        let is_a_type = per_language::declares_a_type(&only.language, &only.kind);
        let is_a_member = match only.owner.as_deref() {
            // A namespace owns what it holds and is no type to reach it through.
            Some(owner) if self.language() == "cpp" => !self
                .types
                .store
                .types_named(self.language(), owner, MOST_OF_ONE_NAME)?
                .is_empty(),
            Some(_) => true,
            None => false,
        };
        // A type may stand for its one value or be called to make one.
        if is_a_member || !is_a_type && is_a_function != called {
            return Ok(None);
        }
        Ok(what_they_give(std::slice::from_ref(&only), None))
    }

    /// The nearest binding of `name` around `node`, and what it is bound to,
    /// which the scopes of the file do not say.
    fn bound_in_rust(&self, node: Node<'a>, name: &str) -> Bound<'a> {
        let mut current = node;
        while let Some(parent) = current.parent() {
            let bound = match parent.kind() {
                "block" => self.bound_by_a_let_before(current, name),
                "let_chain" => self.bound_by_conditions_before(current, name),
                "if_expression" | "while_expression" => {
                    let holds_where_it_matches = [
                        parent.child_by_field_name("consequence"),
                        parent.child_by_field_name("body"),
                    ]
                    .contains(&Some(current));
                    match parent.child_by_field_name("condition") {
                        Some(condition) if holds_where_it_matches => {
                            self.bound_by_a_condition(condition, name)
                        }
                        _ => Bound::NotHere,
                    }
                }
                "match_arm" => {
                    let matched = parent
                        .parent()
                        .and_then(|block| block.parent())
                        .and_then(|matching| matching.child_by_field_name("value"));
                    self.bound_by_a_pattern(
                        parent.child_by_field_name("pattern"),
                        None,
                        matched,
                        name,
                    )
                }
                "for_expression" => match parent.child_by_field_name("body") == Some(current) {
                    true => self.bound_by_a_pattern(
                        parent.child_by_field_name("pattern"),
                        None,
                        None,
                        name,
                    ),
                    false => Bound::NotHere,
                },
                "closure_expression" | "function_item" => {
                    self.bound_by_a_parameter(parent.child_by_field_name("parameters"), name)
                }
                _ => Bound::NotHere,
            };
            // A function sees nothing of what the function around it binds.
            if !matches!(bound, Bound::NotHere) || parent.kind() == "function_item" {
                return bound;
            }
            current = parent;
        }
        Bound::NotHere
    }

    fn bound_by_a_let_before(&self, node: Node<'a>, name: &str) -> Bound<'a> {
        let mut before = node.prev_named_sibling();
        while let Some(statement) = before {
            if statement.kind() == "let_declaration" {
                let bound = self.bound_by_a_pattern(
                    statement.child_by_field_name("pattern"),
                    statement.child_by_field_name("type"),
                    statement.child_by_field_name("value"),
                    name,
                );
                if !matches!(bound, Bound::NotHere) {
                    return bound;
                }
            }
            before = statement.prev_named_sibling();
        }
        Bound::NotHere
    }

    fn bound_by_conditions_before(&self, node: Node<'a>, name: &str) -> Bound<'a> {
        let mut before = node.prev_named_sibling();
        while let Some(condition) = before {
            let bound = self.bound_by_a_condition(condition, name);
            if !matches!(bound, Bound::NotHere) {
                return bound;
            }
            before = condition.prev_named_sibling();
        }
        Bound::NotHere
    }

    fn bound_by_a_condition(&self, condition: Node<'a>, name: &str) -> Bound<'a> {
        match condition.kind() {
            "let_condition" => self.bound_by_a_pattern(
                condition.child_by_field_name("pattern"),
                None,
                condition.child_by_field_name("value"),
                name,
            ),
            "let_chain" => {
                let last = condition
                    .named_child_count()
                    .checked_sub(1)
                    .and_then(|last| condition.named_child(last as u32));
                let Some(last) = last else {
                    return Bound::NotHere;
                };
                match self.bound_by_a_condition(last, name) {
                    Bound::NotHere => self.bound_by_conditions_before(last, name),
                    bound => bound,
                }
            }
            _ => Bound::NotHere,
        }
    }

    fn bound_by_a_parameter(&self, parameters: Option<Node<'a>>, name: &str) -> Bound<'a> {
        let Some(parameters) = parameters else {
            return Bound::NotHere;
        };
        let mut cursor = parameters.walk();
        for parameter in parameters.named_children(&mut cursor) {
            let bound = match parameter.kind() {
                "parameter" => self.bound_by_a_pattern(
                    parameter.child_by_field_name("pattern"),
                    parameter.child_by_field_name("type"),
                    None,
                    name,
                ),
                "self_parameter" => Bound::NotHere,
                _ => self.bound_by_a_pattern(Some(parameter), None, None, name),
            };
            if !matches!(bound, Bound::NotHere) {
                return bound;
            }
        }
        Bound::NotHere
    }

    fn bound_by_a_pattern(
        &self,
        pattern: Option<Node<'a>>,
        written: Option<Node<'a>>,
        value: Option<Node<'a>>,
        name: &str,
    ) -> Bound<'a> {
        let Some(mut pattern) = pattern else {
            return Bound::NotHere;
        };
        while matches!(
            pattern.kind(),
            "match_pattern" | "mut_pattern" | "ref_pattern" | "reference_pattern"
        ) && let Some(inner) = first_past_a_mut(pattern)
        {
            pattern = inner;
        }
        let is_the_name = |node: Node| node.kind() == "identifier" && self.text_of(node) == name;
        if is_the_name(pattern) {
            return match (written, value) {
                (Some(written), _) => self.written(written).map_or(Bound::Unclear, Bound::Typed),
                (None, Some(value)) => Bound::To(value),
                (None, None) => Bound::Unclear,
            };
        }
        if pattern.kind() == "tuple_struct_pattern"
            && written.is_none()
            && let Some(value) = value
            && let Some(matched) = pattern.child_by_field_name("type")
            && matches!(self.text_of(matched), "Some" | "Ok")
            && pattern.named_child(1).is_some_and(is_the_name)
        {
            return Bound::ToTheHeld(value);
        }
        match self.is_bound_inside(pattern, name) {
            true => Bound::Unclear,
            false => Bound::NotHere,
        }
    }

    fn is_bound_inside(&self, pattern: Node<'a>, name: &str) -> bool {
        if matches!(pattern.kind(), "identifier" | "shorthand_field_identifier") {
            return self.text_of(pattern) == name;
        }
        let matched_against = pattern.child_by_field_name("type");
        let mut cursor = pattern.walk();
        pattern
            .named_children(&mut cursor)
            .filter(|child| Some(*child) != matched_against)
            .any(|child| self.is_bound_inside(child, name))
    }

    /// What the scopes of a Go, Java or C file say about the name at `node`.
    fn bound_by_the_scopes(&self, node: Node<'a>) -> Bound<'a> {
        let local = match self
            .text
            .names
            .meaning_of(self.text_of(node), node.start_byte())
        {
            InScope::Local(local) if !local.is_a_type => local,
            InScope::Local(_) | InScope::PerhapsLocal => return Bound::Unclear,
            InScope::NotLocal => return Bound::NotHere,
        };
        let Some(binding) = self.word_at(local.declared.start) else {
            return Bound::Unclear;
        };
        let bound = match self.language() {
            "go" => self.bound_in_go(binding),
            "java" => self.bound_in_java(binding),
            _ => self.bound_in_c(binding),
        };
        bound.unwrap_or(Bound::Unclear)
    }

    fn typed(&self, written: Node) -> Option<Bound<'a>> {
        self.named_outright(written).map(Bound::Typed)
    }

    fn bound_in_go(&self, binding: Node<'a>) -> Option<Bound<'a>> {
        let parent = binding.parent()?;
        match parent.kind() {
            "parameter_declaration" => self.typed(parent.child_by_field_name("type")?),
            "var_spec" => match parent.child_by_field_name("type") {
                Some(written) => self.typed(written),
                None => value_for_a_go_name(
                    named_before(parent, "name", binding),
                    parent.child_by_field_name("value")?,
                ),
            },
            "expression_list" => {
                let declaration = parent.parent()?;
                if declaration.kind() != "short_var_declaration" {
                    return None;
                }
                let mut cursor = parent.walk();
                let position = parent
                    .named_children(&mut cursor)
                    .position(|one| one == binding)?;
                value_for_a_go_name(position, declaration.child_by_field_name("right")?)
            }
            _ => None,
        }
    }

    fn go_value(&self, node: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "identifier" => match self.bound_by_the_scopes(node) {
                Bound::NotHere => self
                    .given_by_a_go_package(candidates::directory_of(self.path), self.text_of(node)),
                bound => self.what_a_binding_gives(bound, steps),
            },
            "parenthesized_expression" => self.inside(node.named_child(0), steps),
            "unary_expression" => {
                let is_about_a_pointer = field("operator")
                    .is_some_and(|operator| matches!(self.text_of(operator), "&" | "*"));
                match is_about_a_pointer {
                    true => self.inside(field("operand"), steps),
                    false => Ok(None),
                }
            }
            "composite_literal" | "type_assertion_expression" | "type_conversion_expression" => {
                Ok(field("type").and_then(|written| self.written(written)))
            }
            "selector_expression" => {
                let (Some(operand), Some(name)) = (field("operand"), field("field")) else {
                    return Ok(None);
                };
                match self.go_package_at(operand) {
                    Package::At(directory) => {
                        self.given_by_a_go_package(&directory, self.text_of(name))
                    }
                    Package::OutsideTheProject => Ok(None),
                    Package::CannotTell => self.given_by(operand, name, false, steps),
                }
            }
            "call_expression" => {
                let Some(function) = field("function") else {
                    return Ok(None);
                };
                match function.kind() {
                    "identifier" => {
                        if !matches!(self.bound_by_the_scopes(function), Bound::NotHere) {
                            return Ok(None);
                        }
                        let name = self.text_of(function);
                        if name == "new" {
                            let made =
                                field("arguments").and_then(|arguments| arguments.named_child(0));
                            return Ok(made.and_then(|made| self.written(made)));
                        }
                        self.given_by_a_go_package(candidates::directory_of(self.path), name)
                    }
                    "selector_expression" => self.inside(Some(function), steps),
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn go_package_at(&self, operand: Node<'a>) -> Package {
        if operand.kind() != "identifier"
            || !matches!(self.bound_by_the_scopes(operand), Bound::NotHere)
        {
            return Package::CannotTell;
        }
        self.types
            .surroundings
            .package(self.path, self.text_of(operand))
    }

    fn given_by_a_go_package(&self, directory: &str, name: &str) -> Result<Option<Seen>> {
        let mut found =
            self.types
                .store
                .every_declaration(self.language(), name, MOST_OF_ONE_NAME)?;
        found.retain(|one| {
            candidates::directory_of(&one.path) == directory
                && per_language::declares_at_package_level(&one.language, &one.kind)
        });
        Ok(what_they_give(&found, None))
    }

    fn bound_in_java(&self, binding: Node<'a>) -> Option<Bound<'a>> {
        let parent = binding.parent()?;
        match parent.kind() {
            "formal_parameter" | "enhanced_for_statement" | "resource" => {
                match self.typed(parent.child_by_field_name("type")?) {
                    Some(typed) => Some(typed),
                    None if parent.kind() == "resource" => {
                        parent.child_by_field_name("value").map(Bound::To)
                    }
                    None => None,
                }
            }
            "variable_declarator" => {
                let declaration = parent.parent()?;
                // `Shelf... many` and `Shelf many[]` are arrays of them.
                if declaration.kind() != "local_variable_declaration"
                    || parent.child_by_field_name("dimensions").is_some()
                {
                    return None;
                }
                self.typed(declaration.child_by_field_name("type")?)
                    .or_else(|| parent.child_by_field_name("value").map(Bound::To))
            }
            "instanceof_expression" => self.typed(parent.child_by_field_name("right")?),
            "type_pattern" | "record_pattern_component" => self.typed(parent.named_child(0)?),
            _ => None,
        }
    }

    fn java_value(&self, node: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "this" => Ok(self.itself(node)),
            "super" => Ok(self.java_superclass_around(node)),
            "identifier" => match self.bound_by_the_scopes(node) {
                Bound::NotHere => {
                    let name = self.text_of(node);
                    if let Some(given) = self.given_by_the_class_around(node, name, false)? {
                        return Ok(Some(given));
                    }
                    let reads_as_a_type = name.chars().next().is_some_and(char::is_uppercase);
                    Ok(reads_as_a_type.then(|| Seen::plain(name, self.path)))
                }
                bound => self.what_a_binding_gives(bound, steps),
            },
            "parenthesized_expression" => self.inside(node.named_child(0), steps),
            "cast_expression" | "object_creation_expression" => {
                Ok(field("type").and_then(|written| self.written(written)))
            }
            "field_access" => match (field("object"), field("field")) {
                (Some(object), Some(name)) => self.given_by(object, name, false, steps),
                _ => Ok(None),
            },
            "method_invocation" => match (field("object"), field("name")) {
                (Some(object), Some(name)) => self.given_by(object, name, true, steps),
                (None, Some(name)) => {
                    self.given_by_the_class_around(node, self.text_of(name), true)
                }
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    fn java_superclass_around(&self, node: Node<'a>) -> Option<Seen> {
        let mut current = node;
        while let Some(parent) = current.parent() {
            match parent.kind() {
                "class_declaration" => {
                    let extended = parent.child_by_field_name("superclass")?;
                    return self.written(extended.named_child(0)?);
                }
                "object_creation_expression" if current.kind() == "class_body" => return None,
                _ => {}
            }
            current = parent;
        }
        None
    }

    fn bound_in_c(&self, binding: Node<'a>) -> Option<Bound<'a>> {
        let mut current = binding;
        let mut initialised_to = None;
        while let Some(parent) = current.parent() {
            match parent.kind() {
                "init_declarator" => initialised_to = parent.child_by_field_name("value"),
                "parameter_declaration"
                | "optional_parameter_declaration"
                | "declaration"
                | "for_range_loop" => {
                    return c_declared_type(self.language(), binding, parent, self.contents())
                        .map(|written| Bound::Typed(self.here(&written)))
                        .or_else(|| initialised_to.map(Bound::To));
                }
                "pointer_declarator"
                | "reference_declarator"
                | "array_declarator"
                | "function_declarator"
                | "parenthesized_declarator"
                | "attributed_declarator" => {}
                _ => return None,
            }
            current = parent;
        }
        None
    }

    fn c_value(&self, node: Node<'a>, steps: usize) -> Result<Option<Seen>> {
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "this" => Ok(self.itself(node)),
            "identifier" => match self.bound_by_the_scopes(node) {
                Bound::NotHere => {
                    let name = self.text_of(node);
                    match self.given_by_the_class_around(node, name, false)? {
                        Some(given) => Ok(Some(given)),
                        None => self.given_by_an_item(name, false),
                    }
                }
                bound => self.what_a_binding_gives(bound, steps),
            },
            "parenthesized_expression" => self.inside(node.named_child(0), steps),
            "pointer_expression" => {
                let pointed_at = self.inside(field("argument"), steps)?;
                Ok(match self.text_of(node).starts_with('*') {
                    true => pointed_at.and_then(Seen::behind_a_pointer),
                    false => pointed_at,
                })
            }
            "new_expression" | "compound_literal_expression" | "cast_expression" => {
                Ok(field("type").and_then(|written| self.written(written)))
            }
            "field_expression" => self.given_by_a_c_selection(node, false, steps),
            "call_expression" => {
                let Some(function) = field("function") else {
                    return Ok(None);
                };
                match function.kind() {
                    "field_expression" => self.given_by_a_c_selection(function, true, steps),
                    "identifier" => {
                        if !matches!(self.bound_by_the_scopes(function), Bound::NotHere) {
                            return Ok(None);
                        }
                        let name = self.text_of(function);
                        match self.given_by_the_class_around(node, name, true)? {
                            Some(given) => Ok(Some(given)),
                            None => self.given_by_an_item(name, true),
                        }
                    }
                    "qualified_identifier" | "template_function" => {
                        self.given_by_a_cpp_path(function)
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn given_by_a_c_selection(
        &self,
        selection: Node<'a>,
        called: bool,
        steps: usize,
    ) -> Result<Option<Seen>> {
        let (Some(from), Some(name)) = (
            selection.child_by_field_name("argument"),
            selection.child_by_field_name("field"),
        ) else {
            return Ok(None);
        };
        let mut receiver = self.seen(from, steps)?;
        if self.is_written_with_an_arrow(selection) {
            receiver = receiver.and_then(Seen::behind_a_pointer);
        }
        match receiver {
            Some(receiver) => self.types.given_by(&receiver, self.text_of(name), called),
            None => Ok(None),
        }
    }

    /// What `Shelf::made()`, `stock::made()` and `std::make_unique<Shelf>()`
    /// give.
    fn given_by_a_cpp_path(&self, function: Node<'a>) -> Result<Option<Seen>> {
        let (scopes, last) = cpp_path(function, self.contents());
        if last.kind() == "template_function"
            && let Some(name) = last.child_by_field_name("name")
        {
            let named = || {
                let arguments = last.child_by_field_name("arguments")?;
                self.written(arguments.named_child(0)?)
            };
            let wrapped_in = match self.text_of(name) {
                "make_unique" => Some("unique_ptr"),
                "make_shared" => Some("shared_ptr"),
                "static_cast" | "dynamic_cast" | "const_cast" | "reinterpret_cast" => {
                    return Ok(named());
                }
                _ => None,
            };
            if let Some(pointer) = wrapped_in {
                return Ok(named().map(|held| Seen {
                    holding: Some(Box::new(held)),
                    ..Seen::plain(pointer, self.path)
                }));
            }
        }
        let name = match last.child_by_field_name("name") {
            Some(name) => self.text_of(name),
            None => self.text_of(last),
        };
        if scopes.is_empty() {
            return self.given_by_an_item(name, true);
        }
        let scope = Seen::plain(&scopes.join("::"), self.path);
        match self.types.said(&scope)? {
            Some(said) if said.declared.is_some() => self.types.given_by(&scope, name, true),
            _ => {
                let mut found =
                    self.types
                        .store
                        .every_declaration(self.language(), name, MOST_OF_ONE_NAME)?;
                found.retain(|one| one.owner.as_deref() == Some(scope.last_name()));
                Ok(what_they_give(&found, None))
            }
        }
    }

    /// The class written before the last `::` of the path the qualified name
    /// at `node` ends, or `None` where it is a namespace.
    fn cpp_scope_of(&self, node: Node<'a>) -> Result<Option<Seen>> {
        let mut whole = node;
        while let Some(parent) = whole.parent()
            && parent.kind() == "qualified_identifier"
            && parent.child_by_field_name("name") == Some(whole)
        {
            whole = parent;
        }
        let (scopes, _) = cpp_path(whole, self.contents());
        if scopes.is_empty() {
            return Ok(None);
        }
        let scope = Seen::plain(&scopes.join("::"), self.path);
        let is_a_type = self
            .types
            .said(&scope)?
            .is_some_and(|said| said.declared.is_some());
        Ok(is_a_type.then_some(scope))
    }
}

/// In the tokens of a macro call, what the word at `node` is selected from.
fn selected_from_in_tokens(node: Node) -> Option<Node> {
    if node.parent()?.kind() != "token_tree" {
        return None;
    }
    let dot = node.prev_sibling().filter(|dot| dot.kind() == ".")?;
    dot.prev_sibling()
        .filter(|from| matches!(from.kind(), "identifier" | "self"))
}

fn first_past_a_mut(pattern: Node) -> Option<Node> {
    let first = pattern.named_child(0)?;
    match first.kind() {
        "mutable_specifier" => pattern.named_child(1),
        _ => Some(first),
    }
}

/// The type of the Go literal that has `element` as a key, where the literal
/// says it is one with fields.
fn type_of_a_go_literal_with_key(element: Node) -> Option<Node> {
    let keyed = element.parent()?;
    if keyed.kind() != "keyed_element" || keyed.named_child(0) != Some(element) {
        return None;
    }
    let literal = keyed.parent()?.parent()?;
    literal.child_by_field_name("type").filter(|written| {
        matches!(
            written.kind(),
            "type_identifier" | "qualified_type" | "generic_type"
        )
    })
}

fn named_before(declaration: Node, field: &str, binding: Node) -> usize {
    let mut cursor = declaration.walk();
    declaration
        .children_by_field_name(field, &mut cursor)
        .take_while(|one| *one != binding)
        .count()
}

/// The value the Go name at `position` is given. One call may give several
/// names their values, and of those only the first is known.
fn value_for_a_go_name<'tree>(position: usize, values: Node<'tree>) -> Option<Bound<'tree>> {
    let count = values.named_child_count();
    if position > 0 && count <= position {
        return None;
    }
    values.named_child(position as u32).map(Bound::To)
}

/// The scopes a C++ name is written with, outermost first, and what is left.
pub(crate) fn cpp_path<'tree>(node: Node<'tree>, contents: &[u8]) -> (Vec<String>, Node<'tree>) {
    let mut scopes = Vec::new();
    let mut last = node;
    while last.kind() == "qualified_identifier"
        && let Some(inner) = last.child_by_field_name("name")
    {
        if let Some(scope) = last.child_by_field_name("scope") {
            // A parameter of the template is no type of the project, and still
            // keeps the name from being read as an unqualified one.
            let named = match written_type("cpp", scope, contents) {
                Some(written) => Some(written.named),
                None if scope.kind() == "namespace_identifier" => {
                    scope.utf8_text(contents).ok().map(str::to_string)
                }
                None => None,
            };
            scopes.extend(named);
        }
        last = inner;
    }
    (scopes, last)
}

/// The class a function written outside it is a member of.
pub(crate) fn scope_of_a_cpp_body(definition: Node, contents: &[u8]) -> Option<String> {
    let mut declarator = definition.child_by_field_name("declarator")?;
    while declarator.kind() != "qualified_identifier" {
        declarator = declarator.child_by_field_name("declarator").or_else(|| {
            // A reference declarator names no field.
            (declarator.kind() == "reference_declarator")
                .then(|| declarator.named_child(0))
                .flatten()
        })?;
    }
    let (scopes, _) = cpp_path(declarator, contents);
    (!scopes.is_empty()).then(|| scopes.join("::"))
}

/// Whether one place a member's name is written means the member asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeansTheMember {
    Yes,
    /// It is written on a type that has nothing to do with the asked one.
    No,
    CannotTell,
}

/// Tells which of `places` can mean one of `asked`, which are members of one
/// type under one name.
///
/// A member of a type and the one it overrides are one name to a reader, so
/// only a type neither built on the other is another's.
pub fn which_mean(
    store: &Symbols,
    root: &Path,
    go_modules: Option<&GoModules>,
    asked: &[Definition],
    places: Vec<Where>,
) -> Result<Vec<(Where, MeansTheMember)>> {
    let Some(first) = asked.first() else {
        return Ok(places
            .into_iter()
            .map(|place| (place, MeansTheMember::CannotTell))
            .collect());
    };
    let related = related_types(store, asked)?;
    let mut by_file: BTreeMap<String, Vec<Where>> = BTreeMap::new();
    for place in places {
        by_file.entry(place.path.clone()).or_default().push(place);
    }

    let mut told = Vec::new();
    for (path, places) in by_file {
        let text = std::fs::read_to_string(root.join(&path)).ok();
        let language =
            languages::claiming(&path).map_or(first.language.as_str(), |claimed| claimed);
        let Some(parsed) = text
            .map(|text| ParsedText::read(language, text))
            .transpose()?
            .flatten()
        else {
            told.extend(
                places
                    .into_iter()
                    .map(|place| (place, MeansTheMember::CannotTell)),
            );
            continue;
        };
        let surroundings = Surroundings::new(
            root,
            Some((path.as_str(), parsed.text.as_str())),
            go_modules,
        );
        let members = Members::new(store, &surroundings, &path, &parsed);
        let lines = line_starts(&parsed.text);
        for place in places {
            let whose = match lines.get(place.row as usize) {
                Some(line) => members.whose(line.start + place.column as usize)?,
                None => WhoseMember::NotSaid,
            };
            let means = match whose {
                WhoseMember::NotSaid => MeansTheMember::CannotTell,
                WhoseMember::NotOfTheProject => MeansTheMember::No,
                WhoseMember::These(found) => {
                    let is_related = found.iter().any(|one| {
                        one.owner
                            .as_ref()
                            .is_none_or(|owner| related.contains(owner))
                    });
                    match is_related {
                        true => MeansTheMember::Yes,
                        false => MeansTheMember::No,
                    }
                }
            };
            told.push((place, means));
        }
    }
    Ok(told)
}

fn line_starts(text: &str) -> Vec<Range<usize>> {
    let mut at = 0;
    text.split_inclusive('\n')
        .map(|line| {
            let start = at;
            at += line.len();
            start..at
        })
        .collect()
}

/// The names of the types the owners of `asked` are built on and of those built
/// on them.
fn related_types(store: &Symbols, asked: &[Definition]) -> Result<HashSet<String>> {
    let mut related: HashSet<String> = HashSet::new();
    for one in asked {
        let Some(owner) = &one.owner else {
            continue;
        };
        for upwards in [true, false] {
            let mut waiting = VecDeque::from([owner.clone()]);
            let mut looked_at: HashSet<String> = HashSet::new();
            while let Some(name) = waiting.pop_front() {
                if looked_at.len() >= MOST_MEMBERS || !looked_at.insert(name.clone()) {
                    continue;
                }
                match upwards {
                    true => waiting.extend(
                        store
                            .bases_of(&one.language, &name)?
                            .into_iter()
                            .map(|(_, base)| last_of(&base.written).to_string()),
                    ),
                    false => waiting.extend(
                        store
                            .built_on(&one.language, &name)?
                            .into_iter()
                            .map(|(_, base)| base.of),
                    ),
                }
            }
            related.extend(looked_at);
        }
    }
    Ok(related)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols;

    type Place = (String, u32);

    fn a_project(files: &[(&str, &str)]) -> (tempfile::TempDir, Symbols) {
        let project = tempfile::tempdir().expect("a directory");
        for (name, contents) in files {
            let path = project.path().join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(path, contents.replacen('^', "", 1)).expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(project.path(), 2, &store).expect("the build");
        (project, store)
    }

    /// Asks about the word that stands right after `^` in one of the files.
    fn asked<Answer>(
        files: &[(&str, &str)],
        question: impl FnOnce(&Members, usize) -> Answer,
    ) -> Answer {
        let (project, store) = a_project(files);
        let (path, marked) = *files
            .iter()
            .find(|(_, contents)| contents.contains('^'))
            .expect("one of the files is asked from");
        let start = marked.find('^').expect("the mark");
        let text = marked.replacen('^', "", 1);
        let language = languages::claiming(path).expect("a language");
        let modules = GoModules::read(project.path());
        let surroundings =
            Surroundings::new(project.path(), Some((path, text.as_str())), Some(&modules));
        let parsed = ParsedText::read(language, text.clone())
            .expect("the text parses")
            .expect("a language whose members are known");
        question(&Members::new(&store, &surroundings, path, &parsed), start)
    }

    /// The places a member is declared at, none of them where the type is known
    /// to have no such member, and `None` where the type is not known.
    fn declared_at(files: &[(&str, &str)]) -> Option<Vec<Place>> {
        match asked(files, |members, start| members.whose(start)).expect("an answer") {
            WhoseMember::NotSaid => None,
            WhoseMember::NotOfTheProject => Some(Vec::new()),
            WhoseMember::These(found) => {
                Some(found.into_iter().map(|one| (one.path, one.line)).collect())
            }
        }
    }

    fn at(path: &str, line: u32) -> Option<Vec<Place>> {
        Some(vec![(path.to_string(), line)])
    }

    const NOT_OF_THE_PROJECT: Option<Vec<Place>> = Some(Vec::new());

    const RUST_SHELVES: &str = "\
pub struct Near { pub bin: Box<Far>, pub kept: Option<Far> }
impl Near {
    pub fn new() -> Self { todo!() }
    pub fn tried() -> Result<Self, u8> { todo!() }
    pub fn far(&self) -> &Far { &self.bin }
    pub async fn waited(&self) -> Far { todo!() }
    pub fn sweep(&self) {}
}
pub struct Far;
impl Far {
    pub fn sweep(&self) {}
    pub fn dust(&self) {}
}
pub fn made() -> std::sync::Arc<Far> { todo!() }
pub enum Kind { One }
impl Kind { pub fn sweep(&self) {} }
";

    fn in_rust(uses: &str) -> Option<Vec<Place>> {
        declared_at(&[("shelf.rs", RUST_SHELVES), ("uses.rs", uses)])
    }

    #[test]
    fn a_rust_method_is_the_one_of_the_type_its_receiver_is_written_with() {
        let near = at("shelf.rs", 7);
        let far = at("shelf.rs", 11);
        for (uses, expected) in [
            ("fn f(x: &mut Near) { x.^sweep(); }", &near),
            ("fn f(x: &Near) { x.bin.^sweep(); }", &far),
            ("fn f(x: Near) { x.far().^sweep(); }", &far),
            ("async fn f(x: Near) { x.waited().await.^sweep(); }", &far),
            ("fn f() { let x: Box<Far> = other(); x.^sweep(); }", &far),
            ("fn f() { let x = Near::new(); x.^sweep(); }", &near),
            (
                "fn f() { let x = Near::tried().unwrap(); x.^sweep(); }",
                &near,
            ),
            ("fn f() { Near::tried()?.clone().^sweep(); }", &near),
            (
                "fn f(a: Far) { let x = Near { bin: a }; x.^sweep(); }",
                &near,
            ),
            ("fn f() { let x = Arc::new(Far); x.^sweep(); }", &far),
            ("fn f() { let x = made(); x.^sweep(); }", &far),
            (
                "fn f(x: Near) { if let Some(y) = &x.kept { y.^sweep(); } }",
                &far,
            ),
            ("fn f(x: Near) { let g = |x: Far| x.^sweep(); }", &far),
            ("fn f(x: Near) { println!(\"{}\", x.bin.^sweep()); }", &far),
            ("fn f(x: Near) { Far::^sweep(&x.bin); }", &far),
            ("fn f() { Kind::One.^sweep(); }", &at("shelf.rs", 16)),
            ("impl Near { fn g(&self) { self.^sweep(); } }", &near),
            (
                "impl Near { fn g(x: Option<Self>) { x.unwrap().^sweep(); } }",
                &near,
            ),
        ] {
            assert_eq!(&in_rust(uses), expected, "{uses}");
        }
    }

    #[test]
    fn a_rust_field_is_the_one_of_the_literal_or_the_pattern_it_is_written_in() {
        for uses in [
            "fn f(a: Far) { let x = Near { ^bin: a }; }",
            "fn f(x: Near) { let Near { ^bin, .. } = x; }",
        ] {
            assert_eq!(in_rust(uses), at("shelf.rs", 1), "{uses}");
        }
    }

    #[test]
    fn a_rust_receiver_of_no_written_type_says_nothing() {
        for uses in [
            "fn f(x: Near) { let x = other(); x.^sweep(); }",
            "fn f(x: Near) { for x in many() { x.^sweep(); } }",
            "fn f(x: Near) { let g = |x| x.^sweep(); }",
            "fn f(x: Near) { println!(\"{}\", many.all(|x| x.^sweep())); }",
            "fn f<Near>(x: Near) { x.^sweep(); }",
            "fn f(x: Near) { fn g() { x.^sweep(); } }",
            "fn f() { x.^sweep(); }",
        ] {
            assert_eq!(in_rust(uses), None, "{uses}");
        }
    }

    #[test]
    fn a_member_the_known_type_lacks_is_nobody_elses() {
        for uses in [
            "fn f(x: Near) { x.^dust(); }",
            "fn f(x: Vec<Near>) { x.^sweep(); }",
            "fn f(x: Option<Near>) { x.^sweep(); }",
            "fn f(x: Arc<Mutex<Near>>) { x.^sweep(); }",
            "fn f(x: Elsewhere) { x.^sweep(); }",
            "fn f(x: [Near; 2]) { x.^sweep(); }",
        ] {
            assert_eq!(in_rust(uses), NOT_OF_THE_PROJECT, "{uses}");
        }
    }

    #[test]
    fn a_rust_member_is_looked_for_in_the_traits_a_type_implements() {
        let shelves = "\
pub trait Counts { fn count(&self) {} }
pub trait Sweeps: Counts { fn sweep(&self); }
pub struct Shelf;
impl Sweeps for Shelf { fn sweep(&self) {} }
pub trait Trims { fn trimmed(&self) {} }
impl Trims for String {}
pub struct Wrapper;
impl std::ops::Deref for Wrapper {
    type Target = Shelf;
}
pub type Alias = Shelf;
";
        for (uses, expected) in [
            ("fn f(x: Shelf) { x.^sweep(); }", 4),
            ("fn f(x: Shelf) { x.^count(); }", 1),
            ("fn f(x: &dyn Sweeps) { x.^sweep(); }", 2),
            ("fn f(x: &(dyn Sweeps + Send)) { x.^sweep(); }", 2),
            ("fn f(x: impl Sweeps + Send) { x.^count(); }", 1),
            ("fn f(x: String) { x.^trimmed(); }", 5),
            ("fn f(x: Wrapper) { x.^sweep(); }", 4),
            ("fn f(x: Alias) { x.^sweep(); }", 4),
        ] {
            assert_eq!(
                declared_at(&[("shelf.rs", shelves), ("uses.rs", uses)]),
                at("shelf.rs", expected),
                "{uses}"
            );
        }
    }

    #[test]
    fn one_of_two_rust_types_of_a_name_is_the_one_the_file_imports() {
        const SHELF: &str = "pub struct Shelf;\nimpl Shelf {\n    pub fn sweep(&self) {}\n}\n";
        let landed = |uses: &str| {
            declared_at(&[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\n    \"a\",\n    \"b\",\n    \"c\",\n]\n",
                ),
                ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
                ("a/src/lib.rs", SHELF),
                ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
                ("b/src/lib.rs", SHELF),
                ("c/Cargo.toml", "[package]\nname = \"c\"\n"),
                ("c/src/lib.rs", uses),
            ])
        };
        assert_eq!(
            landed("use b::Shelf;\nfn f(x: &Shelf) { x.^sweep(); }\n"),
            at("b/src/lib.rs", 3)
        );
        assert_eq!(
            landed("fn f(x: &a::Shelf) { x.^sweep(); }\n"),
            at("a/src/lib.rs", 3)
        );
        assert_eq!(
            landed("use std::Shelf;\nfn f(x: &Shelf) { x.^sweep(); }\n"),
            NOT_OF_THE_PROJECT
        );
        assert_eq!(
            landed("fn f(x: &Shelf) { x.^sweep(); }\n"),
            None,
            "either could be meant"
        );
    }

    const GO_SHELVES: &str = "\
package shop

type Base struct{ Label string }

func (b *Base) Dust() {}

type Near struct {
	*Base
	Bin  Far
	Many []Far
}

func (n *Near) Sweep() {}

func (n *Near) Opened() *Far { return nil }

type Far struct{}

func (f Far) Sweep() {}

func NewFar() (*Far, error) { return nil, nil }
";

    #[test]
    fn a_go_member_is_the_one_of_the_type_its_receiver_is_declared_with() {
        for (uses, expected) in [
            ("func f(x *Near) { x.^Sweep() }", at("shelf.go", 13)),
            ("func f(x Near) { x.Bin.^Sweep() }", at("shelf.go", 19)),
            ("func f(x Near) { x.Opened().^Sweep() }", at("shelf.go", 19)),
            ("func f() { x := &Near{}; x.^Sweep() }", at("shelf.go", 13)),
            ("func f() { x := new(Far); x.^Sweep() }", at("shelf.go", 19)),
            (
                "func f() { x, err := NewFar(); x.^Sweep() }",
                at("shelf.go", 19),
            ),
            ("func f() { var x Far; x.^Sweep() }", at("shelf.go", 19)),
            ("func (n *Near) g() { n.^Sweep() }", at("shelf.go", 13)),
            ("func f(x Near) { x.^Dust() }", at("shelf.go", 5)),
            ("func f(x Near) { x.^Label = \"\" }", at("shelf.go", 3)),
            ("func f(x Near) { x.^Base.Dust() }", at("shelf.go", 3)),
            ("func f() { x := Near{^Bin: Far{}} }", at("shelf.go", 9)),
            ("func f(x Far) { x.^Dust() }", NOT_OF_THE_PROJECT),
            ("func f(x Near) { x.Many.^Sweep() }", NOT_OF_THE_PROJECT),
            ("func f(x Near) { { x := other(); x.^Sweep() } }", None),
            ("func f[Far any](x Far) { x.^Sweep() }", None),
        ] {
            let uses = format!("package shop\n\n{uses}\n");
            assert_eq!(
                declared_at(&[("shelf.go", GO_SHELVES), ("uses.go", &uses)]),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn a_go_type_is_the_one_of_the_package_it_is_qualified_by() {
        let shelf = "package any\n\ntype Shelf struct{}\n\nfunc (s Shelf) Sweep() {}\n\n\
                     func NewShelf() *Shelf { return nil }\n";
        for (uses, expected) in [
            (
                "func f(x near.Shelf) { x.^Sweep() }",
                at("near/shelf.go", 5),
            ),
            (
                "func f() { x := far.NewShelf(); x.^Sweep() }",
                at("far/shelf.go", 5),
            ),
            ("func f(x other.Shelf) { x.^Sweep() }", NOT_OF_THE_PROJECT),
            ("func f(x unknown.Shelf) { x.^Sweep() }", None),
        ] {
            let uses = format!(
                "package shop\n\nimport (\n\t\"shop/near\"\n\t\"shop/far\"\n\t\"example.com/other\"\n)\n\n{uses}\n"
            );
            assert_eq!(
                declared_at(&[
                    ("go.mod", "module shop\n"),
                    ("near/shelf.go", shelf),
                    ("far/shelf.go", shelf),
                    ("uses.go", &uses),
                ]),
                expected,
                "{uses}"
            );
        }
    }

    const JAVA_SHELVES: &str = "\
class Base { void dust() {} }
class Near extends Base {
    Far bin;
    int size;
    int size() { return size; }
    void sweep() {}
    Far opened() { return bin; }
    static Near made() { return null; }
}
class Far {
    void sweep() {}
    void trim() {}
}
";

    #[test]
    fn a_java_member_is_the_one_of_the_class_its_receiver_is_declared_with() {
        for (body, expected) in [
            ("void f(Near x) { x.^sweep(); }", at("Shelves.java", 6)),
            ("void f(Near x) { x.bin.^sweep(); }", at("Shelves.java", 11)),
            (
                "void f(Near x) { x.opened().^sweep(); }",
                at("Shelves.java", 11),
            ),
            (
                "void f() { Far x = other(); x.^sweep(); }",
                at("Shelves.java", 11),
            ),
            (
                "void f() { var x = new Near(); x.^sweep(); }",
                at("Shelves.java", 6),
            ),
            (
                "void f() { var x = Near.made(); x.^sweep(); }",
                at("Shelves.java", 6),
            ),
            ("void f() { Near.^made(); }", at("Shelves.java", 8)),
            ("void f(Near x) { x.^dust(); }", at("Shelves.java", 1)),
            ("void f(Near x) { x.^size(); }", at("Shelves.java", 5)),
            ("void f(Near x) { use(x.^size); }", at("Shelves.java", 4)),
            (
                "Near held; void f() { held.^sweep(); }",
                at("Shelves.java", 6),
            ),
            (
                "Near held; void f() { this.held.^sweep(); }",
                at("Shelves.java", 6),
            ),
            ("void f() { ^trim(); }", at("Shelves.java", 12)),
            ("void f() { super.^trim(); }", at("Shelves.java", 12)),
            ("void f(Near x) { x.^trim(); }", NOT_OF_THE_PROJECT),
            ("void f(List<Near> x) { x.^sweep(); }", NOT_OF_THE_PROJECT),
            ("Near x; void f(Object y) { use(x -> x.^sweep()); }", None),
            ("<Near> void f(Near x) { x.^sweep(); }", None),
        ] {
            let uses = format!("class Uses extends Far {{ {body} }}\n");
            assert_eq!(
                declared_at(&[("Shelves.java", JAVA_SHELVES), ("Uses.java", &uses)]),
                expected,
                "{body}"
            );
        }
    }

    #[test]
    fn one_of_two_java_classes_of_a_name_is_the_one_the_file_imports() {
        let shelf = |package: &str| {
            format!("package {package};\npublic class Shelf {{\n    public void sweep() {{}}\n}}\n")
        };
        let landed = |import: &str| {
            declared_at(&[
                ("src/near/Shelf.java", &shelf("near")),
                ("src/far/Shelf.java", &shelf("far")),
                (
                    "src/shop/Uses.java",
                    &format!(
                        "package shop;\n{import}\nclass Uses {{ void f(Shelf x) {{ x.^sweep(); }} }}\n"
                    ),
                ),
            ])
        };
        assert_eq!(landed("import far.Shelf;"), at("src/far/Shelf.java", 3));
        assert_eq!(landed("import near.*;"), at("src/near/Shelf.java", 3));
        assert_eq!(landed("import other.Shelf;"), NOT_OF_THE_PROJECT);
        assert_eq!(landed(""), None);
    }

    const CPP_SHELVES: &str = "\
class Far {
 public:
  void sweep();
};
class Base { public: void dust() {} };
class Near : public Base {
 public:
  Far *bin;
  std::unique_ptr<Far> owned;
  Far &opened();
  static Near *made(int depth);
  void sweep() {}
  void trim();
};
";

    #[test]
    fn a_cpp_member_is_the_one_of_the_class_its_receiver_is_declared_with() {
        let near = at("shelf.h", 12);
        let far = at("shelf.cpp", 2);
        for (uses, expected) in [
            ("void f(const Near &x) { x.^sweep(); }", &near),
            ("void f(Near *x) { x->^sweep(); }", &near),
            ("void f(Near *x) { x->bin->^sweep(); }", &far),
            ("void f(Near *x) { (*x).opened().^sweep(); }", &far),
            ("void f(Near x) { x.owned->^sweep(); }", &far),
            ("void f(Near x) { x.owned.^sweep(); }", &NOT_OF_THE_PROJECT),
            ("void f() { Far x; x.^sweep(); }", &far),
            ("void f() { auto x = new Near(); x->^sweep(); }", &near),
            ("void f() { auto *x = Near::made(1); x->^sweep(); }", &near),
            (
                "void f() { auto x = std::make_unique<Far>(); x->^sweep(); }",
                &far,
            ),
            ("void f(Near x) { x.^dust(); }", &at("shelf.h", 5)),
            ("void f() { Near::^made(1); }", &at("shelf.h", 11)),
            ("void Near::trim() { this->^sweep(); }", &near),
            ("void Near::trim() { ^sweep(); }", &near),
            ("void Near::trim() { bin->^sweep(); }", &far),
            ("void f(Far x) { x.^dust(); }", &NOT_OF_THE_PROJECT),
            (
                "void f(std::vector<Near> x) { x.^sweep(); }",
                &NOT_OF_THE_PROJECT,
            ),
            (
                "void f(Near x) { { auto x = other(); x.^sweep(); } }",
                &None,
            ),
            ("void f() { auto x = x; x.^sweep(); }", &None),
            (
                "template <typename Near> void f(Near x) { x.^sweep(); }",
                &None,
            ),
        ] {
            assert_eq!(
                &declared_at(&[
                    ("shelf.h", CPP_SHELVES),
                    ("shelf.cpp", "#include \"shelf.h\"\nvoid Far::sweep() {}\n"),
                    ("uses.cpp", uses),
                ]),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn a_c_field_is_the_one_of_the_struct_its_receiver_is_declared_with() {
        let shelves = "struct near { int depth; };\ntypedef struct { int depth; } far_t;\n";
        for (uses, expected) in [
            ("void f(struct near *x) { x->^depth; }", at("shelf.c", 1)),
            ("void f(void) { far_t x; x.^depth = 1; }", at("shelf.c", 2)),
            ("void f(struct other *x) { x->^depth; }", NOT_OF_THE_PROJECT),
            ("void f(void) { x->^depth; }", None),
        ] {
            assert_eq!(
                declared_at(&[("shelf.c", shelves), ("uses.c", uses)]),
                expected,
                "{uses}"
            );
        }
    }

    #[test]
    fn everything_a_known_type_has_is_listed_and_nothing_of_another() {
        let listed = |files: &[(&str, &str)]| -> Option<Vec<String>> {
            let found = asked(files, |members, start| members.all_at(start)).expect("an answer")?;
            let mut names: Vec<String> = found.into_iter().map(|one| one.name).collect();
            names.sort();
            Some(names)
        };
        let named = |names: &[&str]| {
            Some(
                names
                    .iter()
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            listed(&[
                ("shelf.rs", RUST_SHELVES),
                ("uses.rs", "fn f(x: &Far) {\n    x.^member;\n}\n"),
            ]),
            named(&["dust", "sweep"])
        );
        assert_eq!(
            listed(&[
                ("shelf.rs", RUST_SHELVES),
                ("uses.rs", "fn f() {\n    Kind::^member;\n}\n"),
            ]),
            named(&["One", "sweep"])
        );
        assert_eq!(
            listed(&[
                ("shelf.go", GO_SHELVES),
                (
                    "uses.go",
                    "package shop\n\nfunc f(x *Near) {\n\tx.^member;\n}\n"
                ),
            ]),
            named(&["Bin", "Dust", "Label", "Many", "Opened", "Sweep"])
        );
        assert_eq!(
            listed(&[
                ("shelf.rs", RUST_SHELVES),
                ("uses.rs", "fn f() {\n    x.^member;\n}\n"),
            ]),
            None
        );
    }

    #[test]
    fn a_place_on_another_type_is_told_from_one_on_the_same() {
        let uses = "\
fn one(x: Near) { x.sweep(); }
fn two(x: Far) { x.sweep(); }
fn three() { x.sweep(); }
";
        let (project, store) = a_project(&[("shelf.rs", RUST_SHELVES), ("uses.rs", uses)]);
        let asked = store
            .members_of("rust", "Near", Some("sweep"), 2)
            .expect("the member");
        assert_eq!(asked.len(), 1);
        let places = uses
            .lines()
            .enumerate()
            .map(|(row, line)| Where {
                path: "uses.rs".to_string(),
                row: row as u32,
                column: line.find("sweep").expect("the call") as u32,
            })
            .collect();
        let told: Vec<MeansTheMember> = which_mean(&store, project.path(), None, &asked, places)
            .expect("an answer")
            .into_iter()
            .map(|(_, means)| means)
            .collect();
        assert_eq!(
            told,
            vec![
                MeansTheMember::Yes,
                MeansTheMember::No,
                MeansTheMember::CannotTell
            ]
        );
    }
}
