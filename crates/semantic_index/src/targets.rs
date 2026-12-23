use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;

use crate::definitions::{Definition, Standing};
use crate::inventory::{Held, StockWriting};
use crate::languages;
use crate::modules::{self, ModuleTree, Placed};
use crate::symbols::{FactWriting, Placement, Read, Symbols, TargetWriting, Writing};

/// The one language whose arrangement of files into modules is read, and so the
/// only one whose names are resolved past being declared once.
pub(crate) const ARRANGED_BY_MODULES: &str = "rust";

/// The path a crate's root file is placed at.
const THE_CRATE_ROOT: &str = "crate";

/// Works out what each occurrence refers to, once the whole project has been
/// read, and records it beside the occurrence.
///
/// Measured on this fork: of 350 names declined for being declared more than
/// once, 264 have their declarations in different crates -- which this tells
/// apart without any type inference. The other 86 stay declined.
///
/// Runs inside the caller's transaction, over files whose occurrences were all
/// just written and resolve to nothing yet.
pub(crate) fn resolve_the_whole_project(
    files: &mut modules::Files,
    store: &Symbols,
    declared: &[(String, Vec<Definition>)],
) -> Result<()> {
    let names = declared.iter().flat_map(|(path, found)| {
        found
            .iter()
            .filter(|one| one.standing == Standing::Defines)
            .map(move |one| (path.as_str(), one.name.as_str(), row_of(one), 0))
    });
    let tree = match modules::read_from(files, names) {
        Ok(tree) => tree,
        Err(trouble) => {
            // Without a tree every name declared more than once is declined,
            // which is where this index started -- worse, not broken. Said out
            // loud, because a silent one would read as the index simply
            // knowing less than it does.
            log::warn!(
                "the module tree could not be read, so shared names stay declined: {trouble:#}"
            );
            return Ok(());
        }
    };

    let mut facts = FactWriting::on(&store.connection)?;
    let mut writing = TargetWriting::on(&store.connection)?;
    for (path, _) in declared {
        for (place, occurrence) in store.occurrences_in(path)?.iter().enumerate() {
            if let Some(target) = tree.what_a_name_means(path, &occurrence.name) {
                writing.set(path, place as i64, Some(&target.path))?;
            }
        }
        facts.replace_placement(path, tree.placed(path).map(placement_of).as_ref())?;
    }
    Ok(())
}

/// What a pass found different from what the store holds.
#[derive(Default)]
pub(crate) struct Different {
    pub(crate) read: Vec<Read>,
    /// What nothing may be held of any longer.
    pub(crate) gone: Vec<String>,
    /// What the files that are there look like now.
    pub(crate) stock: Vec<(String, Held)>,
    pub(crate) manifests: Manifests,
}

impl Different {
    pub(crate) fn is_nothing(&self) -> bool {
        self.read.is_empty()
            && self.gone.is_empty()
            && self.stock.is_empty()
            && self.manifests == Manifests::AreAsTheyWere
    }
}

/// Replaces what the store holds about the files that were `read`, drops the
/// ones that are `gone`, and works out again every target either of those could
/// have changed. Returns how many of `gone` the store held.
///
/// One transaction, because three hundred files written one at a time is three
/// hundred of them and a branch switch has two seconds, and because whoever
/// reads the store meanwhile has to see it before or after and never between.
///
/// A target depends on what the occurrence's own file imports, on where files
/// sit in the module tree, and on what the module a name leads to declares. So
/// besides the files read again, the ones to look at are those writing a name
/// that a changed file started or stopped declaring -- which on most saves is
/// nobody.
pub(crate) fn bring_in_line(root: &Path, store: &Symbols, different: &Different) -> Result<usize> {
    let Different {
        read,
        gone,
        stock,
        manifests,
    } = different;
    store.in_one_transaction(|store| {
        let mut writing = Writing::on(&store.connection)?;
        let mut facts = FactWriting::on(&store.connection)?;
        let mut stocking = StockWriting::on(store)?;
        let mut stale = Stale::default();

        let mut forgotten = 0;
        for path in gone {
            if store.language_of(path)?.as_deref() == Some(ARRANGED_BY_MODULES) {
                stale.rearranged |= store.placement_of(path)?.is_some();
                stale.names.extend(names_declared(&store.in_file(path)?));
            }
            if writing.forget(path)? {
                forgotten += 1;
            }
            stocking.forget(path)?;
        }
        for (path, held) in stock {
            stocking.remember(path, held)?;
        }

        let mut arrived = Vec::new();
        for one in read {
            let mut kept = None;
            if one.is_rust() {
                if !store.knows(&one.path)? {
                    arrived.push(one.path.as_str());
                }
                kept = store.placement_of(&one.path)?;
                stale.compare(
                    &store.in_file(&one.path)?,
                    &store.members_in(&one.path)?,
                    one,
                );
                stale.files.insert(one.path.clone());
            }
            writing.replace(&one.path, &one.found)?;
            facts.replace(&one.path, &one.facts)?;
            facts.replace_placement(&one.path, kept.as_ref())?;
        }

        for path in arrived {
            if !stale.rearranged && a_module_is_declared_for(store, path)? {
                stale.rearranged = true;
            }
        }
        if !stale.rearranged && *manifests == Manifests::MayHaveChanged {
            stale.rearranged = crates_have_moved(root, store)?;
        }
        if stale.rearranged {
            stale.rearrange(root, store, &mut facts)?;
        }
        stale.resolve_again(store)?;
        Ok(forgotten)
    })
}

/// Whether the crates of the project may have come, gone or moved since the
/// store was last written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Manifests {
    MayHaveChanged,
    /// No manifest was written, and no Rust file came or went.
    #[default]
    AreAsTheyWere,
}

/// What a change to some files leaves to be worked out again.
#[derive(Default)]
struct Stale {
    /// Files whose every occurrence has to be resolved.
    files: HashSet<String>,
    /// Names whose occurrences have to be, whatever file they are written in.
    names: HashSet<String>,
    /// Whether files may sit elsewhere in the module tree than the store says.
    rearranged: bool,
}

impl Stale {
    fn compare(&mut self, before: &[Definition], members_before: &[String], now: &Read) {
        self.names.extend(what_differs(
            names_declared(before),
            names_declared(&now.found),
        ));
        // A function moved into an `impl` is declared as often as it was, and
        // means something else.
        self.names.extend(what_differs(
            members_before.iter().cloned(),
            now.facts.members.iter().cloned(),
        ));
        self.rearranged |= modules_declared(before).ne(modules_declared(&now.found));
    }

    /// Reads the module tree again and records where it puts every file that
    /// is no longer where the store has it.
    fn rearrange(&mut self, root: &Path, store: &Symbols, facts: &mut FactWriting) -> Result<()> {
        let read = languages::readable_named(ARRANGED_BY_MODULES)
            .and_then(|rust| modules::read(root, rust));
        let tree = match read {
            Ok(tree) => tree,
            Err(trouble) => {
                log::warn!(
                    "the module tree could not be read again, so files stay where they were: \
                     {trouble:#}"
                );
                return Ok(());
            }
        };
        let mut before: HashMap<String, Placement> = store.placements()?.into_iter().collect();
        let mut moved = Vec::new();
        for (path, placed) in tree.placements() {
            let now = placement_of(placed);
            if before.remove(path).as_ref() != Some(&now) {
                moved.push((path.to_string(), Some(now)));
            }
        }
        moved.extend(before.into_keys().map(|path| (path, None)));

        for (path, placement) in moved {
            // A file the index has not read has nothing recorded under it, and
            // a placement would be the only trace of it.
            if !store.knows(&path)? {
                continue;
            }
            facts.replace_placement(&path, placement.as_ref())?;
            self.names.extend(names_declared(&store.in_file(&path)?));
            self.files.insert(path);
        }
        Ok(())
    }

    fn resolve_again(self, store: &Symbols) -> Result<()> {
        if self.files.is_empty() && self.names.is_empty() {
            return Ok(());
        }
        let mut resolver = Resolver::over(store)?;
        let mut writing = TargetWriting::on(&store.connection)?;
        for path in &self.files {
            for (place, occurrence) in store.occurrences_in(path)?.iter().enumerate() {
                let target = resolver.target_of(path, &occurrence.name)?;
                writing.set(path, place as i64, target.as_deref())?;
            }
        }

        for name in &self.names {
            // A member's name is never answered about, so nothing ever reads
            // what its occurrences resolve to -- and `new` is written in every
            // file there is.
            if store.is_a_member_name(ARRANGED_BY_MODULES, name)? {
                continue;
            }
            for (path, place) in store.places_named(ARRANGED_BY_MODULES, name)? {
                if !self.files.contains(&path) {
                    let target = resolver.target_of(&path, name)?;
                    writing.set(&path, place, target.as_deref())?;
                }
            }
            // `use a::thing as other` makes every `other` in the file one more
            // place that means `thing`.
            for (path, original) in store.imports_named(ARRANGED_BY_MODULES, name)? {
                if original.binds || self.files.contains(&path) {
                    continue;
                }
                let aliases: HashSet<String> = store
                    .imports_in(&path)?
                    .into_iter()
                    .filter(|one| one.binds && one.means == original.means)
                    .map(|one| one.name)
                    .collect();
                if aliases.is_empty() {
                    continue;
                }
                for (place, occurrence) in store.occurrences_in(&path)?.iter().enumerate() {
                    if aliases.contains(&occurrence.name) {
                        let target = resolver.target_of(&path, &occurrence.name)?;
                        writing.set(&path, place as i64, target.as_deref())?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// The module tree as the store holds it, filled in as far as the questions
/// asked of it reach.
///
/// The rules for what a name means stay the tree's own: this only brings it the
/// declarations and the imports it would otherwise have read from every file of
/// the project.
struct Resolver<'a> {
    store: &'a Symbols,
    tree: ModuleTree,
    files_of: HashMap<(String, String), Vec<String>>,
    modules_read: HashSet<(String, String)>,
    imports_read: HashSet<String>,
    answered: HashMap<String, HashMap<String, Option<String>>>,
}

impl<'a> Resolver<'a> {
    fn over(store: &'a Symbols) -> Result<Self> {
        let mut files_of: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut placed = Vec::new();
        for (path, placement) in store.placements()? {
            files_of
                .entry((placement.unit.clone(), placement.path.clone()))
                .or_default()
                .push(path.clone());
            placed.push((
                path,
                Placed {
                    crate_name: placement.unit,
                    module_path: placement.path,
                },
            ));
        }
        Ok(Self {
            store,
            tree: ModuleTree::arranged_as(placed),
            files_of,
            modules_read: HashSet::new(),
            imports_read: HashSet::new(),
            answered: HashMap::new(),
        })
    }

    fn target_of(&mut self, path: &str, name: &str) -> Result<Option<String>> {
        if let Some(answer) = self.answered.get(path).and_then(|names| names.get(name)) {
            return Ok(answer.clone());
        }
        let target = self.work_out(path, name)?;
        self.answered
            .entry(path.to_string())
            .or_default()
            .insert(name.to_string(), target.clone());
        Ok(target)
    }

    fn work_out(&mut self, path: &str, name: &str) -> Result<Option<String>> {
        let Some(placed) = self.tree.placed(path) else {
            return Ok(None);
        };
        let own_module = (placed.crate_name.clone(), placed.module_path.clone());
        self.read_module(own_module)?;
        if self.imports_read.insert(path.to_string()) {
            let named = self
                .store
                .imports_in(path)?
                .into_iter()
                .filter(|one| one.binds)
                .map(|one| (one.name, one.means))
                .collect();
            self.tree.bring_into(path, named);
        }
        if let Some(module) = self.tree.module_a_name_is_imported_from(path, name) {
            self.read_module(module)?;
        }
        Ok(self
            .tree
            .what_a_name_means(path, name)
            .map(|declared| declared.path.clone()))
    }

    fn read_module(&mut self, module: (String, String)) -> Result<()> {
        if !self.modules_read.insert(module.clone()) {
            return Ok(());
        }
        for path in self.files_of.get(&module).into_iter().flatten() {
            for one in self.store.in_file(path)? {
                if one.standing == Standing::Defines {
                    self.tree.declare(path, &one.name, row_of(&one), 0);
                }
            }
        }
        Ok(())
    }
}

fn placement_of(placed: &Placed) -> Placement {
    Placement {
        unit: placed.crate_name.clone(),
        path: placed.module_path.clone(),
    }
}

/// Zero-based, as a module tree counts. The column is not kept with a
/// definition and nothing asked here needs it: a target is a file.
fn row_of(definition: &Definition) -> u32 {
    definition.line.saturating_sub(1)
}

fn names_declared(found: &[Definition]) -> impl Iterator<Item = String> {
    found
        .iter()
        .filter(|one| one.standing == Standing::Defines)
        .map(|one| one.name.clone())
}

fn modules_declared(found: &[Definition]) -> impl Iterator<Item = &str> {
    found
        .iter()
        .filter(|one| one.kind == "mod_item")
        .map(|one| one.name.as_str())
}

/// The names one list holds more often than the other.
fn what_differs(
    before: impl Iterator<Item = String>,
    now: impl Iterator<Item = String>,
) -> Vec<String> {
    let mut counted: HashMap<String, isize> = HashMap::new();
    for name in before {
        *counted.entry(name).or_default() -= 1;
    }
    for name in now {
        *counted.entry(name).or_default() += 1;
    }
    counted
        .into_iter()
        .filter(|(_, difference)| *difference != 0)
        .map(|(name, _)| name)
        .collect()
}

/// Whether some file already says `mod` for the file at `path`, which is what
/// makes a new file a part of a crate rather than a file beside one.
fn a_module_is_declared_for(store: &Symbols, path: &str) -> Result<bool> {
    let mut segments = path.rsplit('/');
    let Some(stem) = segments.next().and_then(|name| name.strip_suffix(".rs")) else {
        return Ok(false);
    };
    let module = match stem {
        "mod" => segments.next().unwrap_or_default(),
        _ => stem,
    };
    store.declares_a_module(module)
}

fn crates_have_moved(root: &Path, store: &Symbols) -> Result<bool> {
    let now: HashSet<(String, String)> = modules::crate_roots(root)
        .into_iter()
        .filter(|(_, file)| root.join(file).is_file())
        .collect();
    let held: HashSet<(String, String)> = store
        .placements()?
        .into_iter()
        .filter(|(_, placement)| placement.path == THE_CRATE_ROOT)
        .map(|(file, placement)| (placement.unit, file))
        .collect();
    Ok(now != held)
}
