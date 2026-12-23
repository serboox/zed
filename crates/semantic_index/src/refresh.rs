use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use rayon::prelude::*;

use crate::inventory::{self, Found, Held, Looked};
use crate::languages;
use crate::measure;
use crate::symbols::{self, Symbols};
use crate::targets::{self, ARRANGED_BY_MODULES, Different, Manifests};
use crate::walk;

/// How many files are read one after another rather than on threads of their
/// own, which cost more to start than a save has to spend.
const TOO_FEW_FOR_THREADS: usize = 4;

/// What one refresh did.
///
/// `files_parsed` is the number the plan's M3 gates are stated in terms of --
/// it does not depend on the machine at all, and it is what catches an index
/// that quietly reparses more than it needed to.
#[derive(Debug, Clone, Default)]
pub struct Refreshed {
    /// Files that were opened, if only to find that they say what they said.
    pub files_read: usize,
    pub files_parsed: usize,
    pub files_forgotten: usize,
    pub rows_written: u64,
    /// The files the store holds something else of now, and nothing of where
    /// they are gone, relative to the root. Left empty by a build.
    pub changed: Vec<String>,
    /// Whether the store was filled from nothing, none of what it held being
    /// worth believing.
    pub was_built: bool,
    pub took: Duration,
}

/// Brings `symbols` in line with the disk under `root`, reading only the files
/// that look different from what the store remembers of them, reparsing only
/// those whose contents changed, and dropping everything held about files that
/// are gone.
///
/// A store that nothing has filled yet, or that another version of the program
/// filled, is built from nothing.
pub fn refresh(root: &Path, cores: usize, symbols: &Symbols) -> Result<Refreshed> {
    refresh_from(root, cores, symbols, &walk::files_under(root))
}

/// The same, given every file of the project as [`walk::files_under`] lists
/// them.
pub fn refresh_from(
    root: &Path,
    cores: usize,
    symbols: &Symbols,
    files: &[PathBuf],
) -> Result<Refreshed> {
    let started = Instant::now();
    if !inventory::was_read_by_this_program(symbols)? {
        let written_before = symbols.rows_written()?;
        let built = symbols::build_from(root, cores, symbols, files)?;
        return Ok(Refreshed {
            files_read: built.files,
            files_parsed: built.files,
            rows_written: symbols.rows_written()?.saturating_sub(written_before),
            was_built: true,
            took: started.elapsed(),
            ..Refreshed::default()
        });
    }

    let held = inventory::held(symbols)?;
    let looked = look_at_all(root, cores, files, &held)?;
    let there: HashSet<&str> = looked.iter().map(|one| one.path.as_str()).collect();
    let gone = held
        .keys()
        .filter(|path| !there.contains(path.as_str()))
        .cloned()
        .collect();
    settle(root, symbols, looked, gone, &held, started)
}

/// The same for files somebody has named as changed, added or removed: nothing
/// else is looked at.
///
/// Takes paths, never the text of a buffer: there is no parameter through which
/// this could be handed anything but what is on disk, which is what makes the
/// unsaved-buffer rule a fact about this signature rather than a promise about
/// how it happens to be called.
///
/// A path that is no file of the project, ignored ones included, is one the
/// store may hold nothing of, and neither is anything under it. A directory
/// therefore has to be named together with the files in it. What an ignore file
/// says is not followed to the files it is about: whoever hears that one
/// changed has to ask for a [`refresh`].
///
/// Costs one parse and one small write for a save, and a walk of the project
/// only where a `mod` line, a manifest or the crates themselves moved, since
/// only the walk says where the files then sit in the module tree.
pub fn refresh_these(
    root: &Path,
    cores: usize,
    paths: &[PathBuf],
    symbols: &Symbols,
) -> Result<Refreshed> {
    let started = Instant::now();
    if !inventory::was_read_by_this_program(symbols)? {
        return refresh(root, cores, symbols);
    }

    let named: HashMap<String, &PathBuf> = paths
        .iter()
        .filter_map(|path| Some((walk::relative_to(root, path)?, path)))
        .filter(|(named, _)| !named.is_empty())
        .collect();
    let there = walk::these_under(
        root,
        named.values().map(|path| path.to_path_buf()).collect(),
    );
    let are_there: HashSet<&PathBuf> = there.iter().collect();
    let mut held = inventory::held_of(symbols, named.keys())?;
    if !inventory::A_LOOK_TELLS_OF_EVERY_CHANGE {
        held.values_mut().for_each(inventory::Held::distrust);
    }
    let mut gone = Vec::new();
    for (named, path) in &named {
        if are_there.contains(path) {
            continue;
        }
        if held.contains_key(named) {
            gone.push(named.clone());
        }
        // A directory still there is named for being written to, and whatever
        // went out of it is named as well.
        if !path.is_dir() {
            gone.extend(inventory::held_under(symbols, named)?);
        }
    }
    gone.sort();
    gone.dedup();

    let looked = look_at_all(root, cores, &there, &held)?;
    settle(root, symbols, looked, gone, &held, started)
}

/// Brings the store in line with one file that has just been saved.
pub fn refresh_one_file(root: &Path, path: &Path, symbols: &Symbols) -> Result<Refreshed> {
    refresh_these(root, 1, &[path.to_path_buf()], symbols)
}

fn look_at_all(
    root: &Path,
    cores: usize,
    files: &[PathBuf],
    held: &HashMap<String, Held>,
) -> Result<Vec<Looked>> {
    let look = |path: &PathBuf| inventory::look_at(root, path, held);
    if files.len() <= TOO_FEW_FOR_THREADS {
        return Ok(files.iter().filter_map(look).collect());
    }
    let pool = background_pool(cores)?;
    Ok(pool.install(|| files.par_iter().filter_map(look).collect()))
}

/// Writes down what a look at some files found.
fn settle(
    root: &Path,
    symbols: &Symbols,
    looked: Vec<Looked>,
    gone: Vec<String>,
    held: &HashMap<String, Held>,
    started: Instant,
) -> Result<Refreshed> {
    let mut refreshed = Refreshed {
        files_read: looked.iter().filter(|one| one.was_read).count(),
        ..Refreshed::default()
    };
    let mut different = Different {
        gone,
        ..Different::default()
    };
    let is_a_rust_file = |path: &str| languages::claiming(path) == Some(ARRANGED_BY_MODULES);
    let is_a_manifest = |path: &str| path.rsplit('/').next() == Some("Cargo.toml");
    let mut crates_may_have_moved = different
        .gone
        .iter()
        .any(|path| is_a_rust_file(path) || is_a_manifest(path));

    for Looked { path, found, .. } in looked {
        let was_held = held.get(&path);
        match &found {
            Found::AsHeld | Found::SaysTheSame(_) => {}
            Found::OfNoLanguage(_) | Found::Reads(..) | Found::CannotBeRead => {
                crates_may_have_moved |=
                    is_a_manifest(&path) || (was_held.is_none() && is_a_rust_file(&path));
            }
        }
        match found {
            Found::AsHeld => {}
            Found::SaysTheSame(now) => different.stock.push((path, now)),
            Found::OfNoLanguage(now) => {
                if was_held.is_some_and(Held::is_indexed) {
                    different.gone.push(path.clone());
                }
                different.stock.push((path, now));
            }
            Found::Reads(read, now) => {
                different.read.push(*read);
                different.stock.push((path, now));
            }
            Found::CannotBeRead => {
                if was_held.is_some() {
                    different.gone.push(path);
                }
            }
        }
    }
    if crates_may_have_moved {
        different.manifests = Manifests::MayHaveChanged;
    }

    if !different.is_nothing() {
        let written_before = symbols.rows_written()?;
        refreshed.files_forgotten = targets::bring_in_line(root, symbols, &different)?;
        refreshed.rows_written = symbols.rows_written()?.saturating_sub(written_before);
    }
    refreshed.files_parsed = different.read.len();
    refreshed.changed = different
        .read
        .into_iter()
        .map(|one| one.path)
        .chain(different.gone)
        .collect();
    refreshed.took = started.elapsed();
    Ok(refreshed)
}

/// Threads for a pass nobody waits for.
pub(crate) fn background_pool(threads: usize) -> Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|at| format!("symbol-index-{at}"))
        .start_handler(|_| give_way())
        .build()
        .context("building the pool the pass runs on")
}

/// Lets everything else on the machine go before the calling thread.
///
/// Only on Linux: elsewhere the same call is about the whole process, and the
/// rest of the editor would step back with it.
fn give_way() {
    #[cfg(target_os = "linux")]
    {
        const STEPS_BACK: std::ffi::c_int = 10;
        unsafe extern "C" {
            fn nice(steps: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: takes a number and touches no memory. A refusal leaves the
        // thread at the priority it had, which is no error here.
        unsafe { nice(STEPS_BACK) };
    }
}

/// The plan's ceiling for saving a file this large.
const SAVE_CEILING: Duration = Duration::from_millis(50);
/// The size of file the save gate is stated against.
const SAVE_FILE_LINES: usize = 2000;
/// The plan's ceiling for a branch switch that changes this many files.
const BRANCH_SWITCH_CEILING: Duration = Duration::from_secs(2);
/// The number of changed files the branch-switch gate is stated against.
const BRANCH_SWITCH_FILE_COUNT: usize = 300;

/// What the plan's two M3 scenarios cost, measured against their own
/// ceilings.
#[derive(Debug, Clone, Default)]
pub struct RefreshNumbers {
    pub saving_a_large_file: Duration,
    pub switching_a_branch: Duration,
    pub files_changed_by_the_switch: usize,
    pub files_parsed_by_the_switch: usize,
}

impl fmt::Display for RefreshNumbers {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            out,
            "saving a {SAVE_FILE_LINES}-line file    {:>10}   ceiling {:>10}   {}",
            measure::as_time(self.saving_a_large_file),
            measure::as_time(SAVE_CEILING),
            if self.saving_a_large_file < SAVE_CEILING {
                "under"
            } else {
                "OVER"
            }
        )?;
        writeln!(
            out,
            "switching a branch ({BRANCH_SWITCH_FILE_COUNT} files)   {:>10}   ceiling {:>10}   {}",
            measure::as_time(self.switching_a_branch),
            measure::as_time(BRANCH_SWITCH_CEILING),
            if self.switching_a_branch < BRANCH_SWITCH_CEILING {
                "under"
            } else {
                "OVER"
            }
        )?;
        write!(
            out,
            "  files parsed on the switch: {} of {} changed",
            self.files_parsed_by_the_switch, self.files_changed_by_the_switch
        )
    }
}

/// Builds `root` once, then times the plan's two M3 scenarios against it and
/// prints the result.
///
/// `root` is working storage for the scenarios themselves, not merely a
/// project to read: saving a file and switching a branch both really happen
/// here, including running a real git repository for the branch-switch
/// scenario. `root` should be a directory built for measuring, never a
/// project whose current contents matter.
pub fn measure(root: &Path, cores: usize) -> Result<RefreshNumbers> {
    let symbols = Symbols::open_in_memory()?;
    symbols::build(root, cores, &symbols)?;

    let saving_a_large_file = {
        let path = root.join("m3_measure_save.rs");
        let mut source = String::new();
        for at in 0..SAVE_FILE_LINES {
            source.push_str(&format!("pub fn generated_{at}() {{}}\n"));
        }
        std::fs::write(&path, &source)
            .context("writing the file the save scenario is measured on")?;
        // Recorded once, unmeasured, so the save that follows is an edit to a
        // file already in the index rather than the first sight of it.
        refresh_one_file(root, &path, &symbols)?;

        source.push_str("pub fn generated_last() {}\n");
        std::fs::write(&path, &source).context("saving the file a second time")?;
        refresh_one_file(root, &path, &symbols)?.took
    };

    let (files_changed_by_the_switch, switching_a_branch, files_parsed_by_the_switch) = {
        run_git(root, &["init", "--initial-branch=first"])
            .context("starting the branch-switch fixture")?;
        for at in 0..BRANCH_SWITCH_FILE_COUNT {
            std::fs::write(
                root.join(format!("m3_measure_branch_{at:04}.rs")),
                format!("pub fn f{at}() {{}}\n"),
            )
            .context("writing a branch-switch fixture file")?;
        }
        run_git(root, &["add", "."])?;
        run_git(root, &["commit", "-m", "first"])?;

        run_git(root, &["checkout", "-b", "second"])?;
        for at in 0..BRANCH_SWITCH_FILE_COUNT {
            std::fs::write(
                root.join(format!("m3_measure_branch_{at:04}.rs")),
                format!("pub fn g{at}() {{}}\n"),
            )
            .context("editing a branch-switch fixture file")?;
        }
        run_git(root, &["add", "."])?;
        run_git(root, &["commit", "-m", "second"])?;

        // Brought up to date while still on the branch that will be switched
        // away from, so the switch back is the change being measured, not the
        // fixture's own construction.
        symbols::build(root, cores, &symbols)?;

        run_git(root, &["checkout", "first"])?;
        let git_says = run_git(root, &["diff", "--name-only", "second", "first"])?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();

        let started = Instant::now();
        let refreshed = refresh(root, cores, &symbols)?;
        (git_says, started.elapsed(), refreshed.files_parsed)
    };

    let numbers = RefreshNumbers {
        saving_a_large_file,
        switching_a_branch,
        files_changed_by_the_switch,
        files_parsed_by_the_switch,
    };
    println!("{numbers}");
    Ok(numbers)
}

/// Runs one git command against a repository at `at` and returns its
/// standard output, failing loudly with the command and its stderr if it did
/// not succeed. Through `smol::process::Command`, never `std::process::Command`,
/// which this workspace's lints refuse: a spawn that blocks the calling
/// thread for an unknown time has no business running synchronously here
/// either, only the wait for it is kept inside one call rather than left to
/// the operating system's own scheduling.
fn run_git(at: &Path, arguments: &[&str]) -> Result<String> {
    let done = smol::block_on(
        smol::process::Command::new("git")
            .args(arguments)
            .current_dir(at)
            .env("GIT_AUTHOR_NAME", "index")
            .env("GIT_AUTHOR_EMAIL", "index@example.com")
            .env("GIT_COMMITTER_NAME", "index")
            .env("GIT_COMMITTER_EMAIL", "index@example.com")
            .output(),
    )
    .context("running git")?;
    anyhow::ensure!(
        done.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    Ok(String::from_utf8_lossy(&done.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::{Catalogue, CatalogueChanges};

    /// A project already fully built. What every test below starts from, so
    /// each one is only about what happens *after* that point.
    fn baseline(root: &Path, cores: usize) -> Result<Symbols> {
        let symbols = Symbols::open_in_memory()?;
        symbols::build(root, cores, &symbols)?;
        Ok(symbols)
    }

    #[test]
    fn saving_one_file_parses_only_that_file_and_leaves_the_rest_byte_for_byte() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        std::fs::write(at.join("one.rs"), "pub fn first() {}\n").expect("a file");
        std::fs::write(at.join("two.rs"), "pub fn second() {}\n").expect("another file");

        let symbols = Symbols::open_in_memory().expect("a store");
        symbols::build(at, 2, &symbols).expect("the initial build");
        let two_before = symbols.in_file("two.rs").expect("two.rs's symbols before");
        assert!(!two_before.is_empty());

        std::fs::write(at.join("one.rs"), "pub fn first() {}\npub fn also() {}\n")
            .expect("the save");
        let refreshed =
            refresh_one_file(at, &at.join("one.rs"), &symbols).expect("the one-file refresh");

        assert_eq!(refreshed.files_parsed, 1);
        assert_eq!(refreshed.files_forgotten, 0);
        let one_after = symbols.in_file("one.rs").expect("one.rs's symbols after");
        assert_eq!(one_after.len(), 2, "{one_after:?}");

        let two_after = symbols.in_file("two.rs").expect("two.rs's symbols after");
        assert_eq!(
            two_after, two_before,
            "an unrelated file's symbols must be untouched, byte for byte"
        );
    }

    /// What a type is built on, what a member gives and whose it is are all read
    /// from the one file that says so, and replaced with it.
    #[test]
    fn saving_a_file_replaces_what_it_says_of_its_types() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        std::fs::write(
            at.join("one.rs"),
            "impl Sweeps for Near {\n    fn sweep(&self) -> Bin {}\n}\n",
        )
        .expect("a file");
        let symbols = baseline(at, 2).expect("the baseline");
        let said = |of: &str| {
            let bases: Vec<String> = symbols
                .bases_of("rust", of)
                .expect("the bases")
                .into_iter()
                .map(|(_, base)| base.written)
                .collect();
            let gives: Vec<Option<String>> = symbols
                .members_of("rust", of, Some("sweep"), 9)
                .expect("the members")
                .into_iter()
                .map(|one| one.signature.gives)
                .collect();
            (bases, gives)
        };
        let nothing = (Vec::new(), Vec::new());
        assert_eq!(
            said("Near"),
            (vec!["Sweeps".to_string()], vec![Some("Bin".to_string())])
        );

        std::fs::write(
            at.join("one.rs"),
            "impl Dusts for Far {\n    fn sweep(&self) -> Near {}\n}\n",
        )
        .expect("the save");
        refresh_one_file(at, &at.join("one.rs"), &symbols).expect("the one-file refresh");
        assert_eq!(said("Near"), nothing);
        assert_eq!(
            said("Far"),
            (vec!["Dusts".to_string()], vec![Some("Near".to_string())])
        );

        std::fs::remove_file(at.join("one.rs")).expect("deleting the file");
        refresh(at, 2, &symbols).expect("the refresh");
        assert_eq!(said("Far"), nothing);
    }

    #[test]
    fn a_deleted_file_has_its_symbols_forgotten_and_nothing_else_touched() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        std::fs::write(at.join("one.rs"), "pub fn first() {}\n").expect("a file");
        std::fs::write(at.join("two.rs"), "pub fn second() {}\n").expect("another file");

        let symbols = baseline(at, 2).expect("the baseline");
        let two_before = symbols.in_file("two.rs").expect("two.rs's symbols before");

        std::fs::remove_file(at.join("one.rs")).expect("deleting the file");
        let refreshed = refresh(at, 2, &symbols).expect("the refresh");

        assert_eq!(
            refreshed.files_parsed, 0,
            "nothing to reparse, only something to forget"
        );
        assert_eq!(refreshed.files_forgotten, 1);
        assert!(symbols.in_file("one.rs").expect("one.rs after").is_empty());
        assert_eq!(symbols.files().expect("the file count"), 1);
        assert_eq!(symbols.in_file("two.rs").expect("two.rs after"), two_before);
    }

    #[test]
    fn a_file_added_is_parsed_and_recorded() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        std::fs::write(at.join("one.rs"), "pub fn first() {}\n").expect("a file");
        let symbols = baseline(at, 2).expect("the baseline");

        std::fs::write(at.join("two.rs"), "pub fn second() {}\n").expect("a new file");
        let refreshed = refresh(at, 2, &symbols).expect("the refresh");

        assert_eq!(refreshed.files_parsed, 1);
        assert_eq!(refreshed.files_forgotten, 0);
        let two = symbols.in_file("two.rs").expect("the new file's symbols");
        assert_eq!(two.len(), 1, "{two:?}");
        assert_eq!(two[0].name, "second");
    }

    /// The class of bug an incremental index is most at risk of: a pass over
    /// nothing new quietly reparsing everything anyway.
    #[test]
    fn a_refresh_over_an_untouched_project_parses_nothing() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        std::fs::write(at.join("one.rs"), "pub fn first() {}\n").expect("a file");
        let symbols = baseline(at, 2).expect("the baseline");

        let refreshed = refresh(at, 2, &symbols).expect("a repeated refresh");
        assert_eq!(refreshed.files_parsed, 0, "nothing on disk changed");
        assert_eq!(refreshed.files_forgotten, 0);
    }

    /// The plan's own terms for the branch-switch gate: exactly the files
    /// `git diff --name-only` reports are reparsed, and -- the point of the
    /// test -- a file whose modification time the switch touches without
    /// touching its contents is not one of them. `git checkout` puts a new
    /// modification time on every file it writes, changed or not, which is
    /// exactly what makes the untouched files here a real instance of the
    /// case this test exists to catch, not a contrived one.
    #[test]
    fn a_branch_switch_parses_exactly_the_files_that_really_changed() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();

        run_git(at, &["init", "--initial-branch=first"]).expect("git init");
        for at_number in 0..6 {
            std::fs::write(
                at.join(format!("file{at_number}.rs")),
                format!("pub fn first{at_number}() {{}}\n"),
            )
            .expect("a file");
        }
        run_git(at, &["add", "."]).expect("git add");
        run_git(at, &["commit", "-m", "first"]).expect("the first commit");

        run_git(at, &["checkout", "-b", "second"]).expect("a new branch");
        // Three of the six files really change on the second branch; the
        // other three keep their exact contents.
        for at_number in 0..3 {
            std::fs::write(
                at.join(format!("file{at_number}.rs")),
                format!("pub fn second{at_number}() {{}}\n"),
            )
            .expect("editing a file");
        }
        run_git(at, &["add", "."]).expect("git add");
        run_git(at, &["commit", "-m", "second"]).expect("the second commit");

        // Built while on the second branch, so switching back to the first is
        // the change being measured.
        let symbols = baseline(at, 2).expect("the baseline");
        let file3_before = symbols.in_file("file3.rs").expect("file3's symbols before");
        assert_eq!(file3_before.len(), 1, "{file3_before:?}");

        run_git(at, &["checkout", "first"]).expect("switching back");
        let git_says = run_git(at, &["diff", "--name-only", "second", "first"])
            .expect("git's own count")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        assert_eq!(
            git_says, 3,
            "the branches were built to differ in three files"
        );

        let refreshed = refresh(at, 2, &symbols).expect("the refresh after the switch");
        assert_eq!(
            refreshed.files_parsed, git_says,
            "exactly the files git reports as different are reparsed, not the whole tree"
        );
        assert_eq!(refreshed.files_parsed, 3);

        // A weaker check than the count above -- reparsing unchanged content
        // would give the same answer back -- but still worth having: the
        // symbol a file the switch did not touch had before the switch is
        // exactly what it has after.
        let file3_after = symbols.in_file("file3.rs").expect("file3's symbols after");
        assert_eq!(file3_after, file3_before);
    }

    /// Two edits that keep the size and the time would pass unnoticed by a look
    /// at the file alone. Borrows the technique `inventory.rs` uses.
    #[test]
    fn a_change_that_keeps_the_size_and_the_time_is_still_reparsed() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        let file = at.join("one.rs");
        std::fs::write(&file, "pub fn work() {}\n").expect("the first version");
        let symbols = baseline(at, 2).expect("the baseline");
        assert_eq!(symbols.in_file("one.rs").expect("before")[0].name, "work");

        let before_meta = std::fs::metadata(&file).expect("the file's metadata");
        std::fs::write(&file, "pub fn FIRST() {}\n").expect("the same length, other contents");
        let when = before_meta.modified().expect("when it changed");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("the file, to set its time")
            .set_modified(when)
            .expect("putting the time back");

        let refreshed = refresh(at, 2, &symbols).expect("the refresh");
        assert_eq!(
            refreshed.files_parsed, 1,
            "the contents changed, so it has to be reparsed whatever the clock says"
        );
        assert_eq!(symbols.in_file("one.rs").expect("after")[0].name, "FIRST");
    }

    /// The chosen behaviour for a file left mid-edit on disk: a refresh
    /// replaces its symbols with whatever parsing finds right now, which can
    /// be nothing, rather than keeping the last good set.
    ///
    /// Why wipe rather than keep: an incremental refresh has to agree with
    /// what a full rebuild would say about the same disk contents, or the two
    /// ways of arriving at "the index" would disagree with each other for no
    /// reason a person could see. `definitions.rs` already makes this same
    /// call for the same file, for the same reason -- see
    /// `a_file_caught_mid_edit_contributes_nothing_until_it_parses_again` --
    /// and a refresh that kept the old symbols here would make that file the
    /// one case where an incremental update and a fresh build disagree.
    #[test]
    fn a_file_left_mid_edit_has_its_symbols_wiped_not_kept() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        let file = at.join("half.rs");
        std::fs::write(&file, "pub fn work() {}\n").expect("the well-formed version");

        let symbols = Symbols::open_in_memory().expect("a store");
        symbols::build(at, 2, &symbols).expect("the initial build");
        assert_eq!(symbols.in_file("half.rs").expect("before")[0].name, "work");

        std::fs::write(&file, "pub struct Half {\npub fn work(").expect("caught mid-edit");
        let refreshed = refresh_one_file(at, &file, &symbols).expect("the refresh");

        assert_eq!(
            refreshed.files_parsed, 1,
            "it was read and parsed -- it simply found nothing"
        );
        assert!(
            symbols.in_file("half.rs").expect("after").is_empty(),
            "the chosen behaviour: an unparseable file's symbols are wiped, not kept"
        );
    }

    /// Two crates, one of which imports from the other -- once under the name
    /// it is declared by and once under an alias -- and has a module of its own
    /// declaring the same name.
    fn two_crates_sharing_a_name() -> tempfile::TempDir {
        let project = tempfile::tempdir().expect("a directory");
        write_into(
            &project,
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\n    \"crates/first\",\n    \"crates/second\",\n]\n",
                ),
                ("crates/first/Cargo.toml", "[package]\nname = \"first\"\n"),
                (
                    "crates/first/src/lib.rs",
                    "pub fn shared() {}\npub fn kept() {}\n",
                ),
                ("crates/second/Cargo.toml", "[package]\nname = \"second\"\n"),
                (
                    USES,
                    "mod inner;\nuse first::shared;\nuse first::kept as held;\n\
                     pub fn caller() {\n    shared();\n    held();\n}\n",
                ),
                (
                    "crates/second/src/inner.rs",
                    "pub fn shared() {}\npub fn own() {\n    shared();\n}\n",
                ),
            ],
        );
        project
    }

    const FIRST: &str = "crates/first/src/lib.rs";
    const USES: &str = "crates/second/src/lib.rs";

    fn write_into(project: &tempfile::TempDir, files: &[(&str, &str)]) {
        for (name, contents) in files {
            let path = project.path().join(name);
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory).expect("the file's directory");
            }
            std::fs::write(path, contents).expect("a file");
        }
    }

    /// What `name` was resolved to in one file, each answer once: every place a
    /// file writes a name means the same thing by it, the `use` line included.
    fn targets_of(store: &Symbols, path: &str, name: &str) -> Vec<Option<String>> {
        let mut targets: Vec<Option<String>> = store
            .occurrences_in(path)
            .expect("the file's occurrences")
            .into_iter()
            .filter(|one| one.name == name)
            .map(|one| one.resolves_to)
            .collect();
        targets.dedup();
        targets
    }

    /// The one claim an incremental pass has to keep: it leaves the store
    /// saying what a build from nothing would say about the same disk, and
    /// remembering the files a build would remember.
    fn assert_says_what_a_build_would(root: &Path, store: &Symbols) {
        let built = Symbols::open_in_memory().expect("a store");
        symbols::build(root, 2, &built).expect("a build from nothing");
        let mut held = store.file_paths().expect("the files held");
        let mut there = built.file_paths().expect("the files there are");
        held.sort();
        there.sort();
        assert_eq!(held, there);
        let remembered = |store: &Symbols| {
            let mut paths: Vec<(String, bool)> = inventory::held(store)
                .expect("what is remembered")
                .into_iter()
                .map(|(path, held)| (path, held.is_indexed()))
                .collect();
            paths.sort();
            paths
        };
        assert_eq!(remembered(store), remembered(&built));
        for path in &there {
            assert_eq!(
                store.in_file(path).expect("definitions"),
                built.in_file(path).expect("definitions"),
                "what {path} declares"
            );
            assert_eq!(
                store.occurrences_in(path).expect("occurrences"),
                built.occurrences_in(path).expect("occurrences"),
                "what is written in {path}, and what it was resolved to"
            );
            assert_eq!(
                store.imports_in(path).expect("imports"),
                built.imports_in(path).expect("imports"),
                "what {path} imports"
            );
            assert_eq!(
                store.members_in(path).expect("members"),
                built.members_in(path).expect("members"),
                "the members {path} declares"
            );
            assert_eq!(
                store.placement_of(path).expect("placement"),
                built.placement_of(path).expect("placement"),
                "where {path} sits"
            );
        }
    }

    #[test]
    fn saving_a_file_keeps_what_its_names_were_resolved_to() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        assert_eq!(
            targets_of(&symbols, USES, "shared"),
            vec![Some(FIRST.to_string())],
            "what the build resolved the imported name to"
        );
        assert_eq!(
            targets_of(&symbols, USES, "held"),
            vec![Some(FIRST.to_string())]
        );

        write_into(
            &project,
            &[(
                USES,
                "mod inner;\nuse first::shared;\nuse first::kept as held;\n\
                 pub fn caller() {\n\n    shared();\n    held();\n}\n",
            )],
        );
        refresh_one_file(project.path(), &project.path().join(USES), &symbols).expect("the save");

        assert_eq!(
            targets_of(&symbols, USES, "shared"),
            vec![Some(FIRST.to_string())]
        );
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    /// The files that import a name are not read again when the file declaring
    /// it is saved, and what they mean by it changes all the same.
    #[test]
    fn saving_a_declaration_away_unresolves_the_names_that_meant_it() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");

        write_into(&project, &[(FIRST, "pub fn renamed() {}\n")]);
        let refreshed = refresh_one_file(project.path(), &project.path().join(FIRST), &symbols)
            .expect("the save");

        assert_eq!(refreshed.files_parsed, 1);
        assert_eq!(targets_of(&symbols, USES, "shared"), vec![None]);
        assert_eq!(
            targets_of(&symbols, USES, "held"),
            vec![None],
            "an alias means what it stands for, whatever it is spelled"
        );
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    #[test]
    fn a_new_module_file_is_placed_once_something_declares_it() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        let late = "crates/first/src/late.rs";

        write_into(
            &project,
            &[(FIRST, "mod late;\npub fn shared() {}\npub fn kept() {}\n")],
        );
        refresh_one_file(project.path(), &project.path().join(FIRST), &symbols)
            .expect("saving the `mod` line");
        write_into(
            &project,
            &[(late, "fn shared() {}\nfn uses() {\n    shared();\n}\n")],
        );
        refresh_one_file(project.path(), &project.path().join(late), &symbols)
            .expect("saving the file it names");

        assert_eq!(
            targets_of(&symbols, late, "shared"),
            vec![Some(late.to_string())]
        );
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    #[test]
    fn a_branch_switch_leaves_occurrences_imports_and_targets_as_a_build_would() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");

        write_into(
            &project,
            &[
                (
                    FIRST,
                    "pub mod added;\npub fn renamed() {}\n\npub fn kept() {}\n",
                ),
                (
                    "crates/first/src/added.rs",
                    "pub fn shared() {}\npub fn uses() {\n    shared();\n}\n",
                ),
                (
                    "crates/second/src/lib.rs",
                    "use first::added::shared;\npub fn caller() {\n\n    shared();\n}\n",
                ),
            ],
        );
        std::fs::remove_file(project.path().join("crates/second/src/inner.rs"))
            .expect("a file the other branch does not have");
        let refreshed = refresh(project.path(), 2, &symbols).expect("the refresh");

        assert_eq!(refreshed.files_parsed, 3);
        assert_eq!(refreshed.files_forgotten, 1);
        assert_eq!(
            targets_of(&symbols, USES, "shared"),
            vec![Some("crates/first/src/added.rs".to_string())]
        );
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    #[test]
    fn a_branch_switch_that_changes_no_file_a_name_is_written_in_still_moves_its_target() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");

        write_into(&project, &[(FIRST, "pub fn kept() {}\n")]);
        refresh(project.path(), 2, &symbols).expect("the refresh");

        assert_eq!(targets_of(&symbols, USES, "shared"), vec![None]);
        assert_eq!(
            targets_of(&symbols, USES, "held"),
            vec![Some(FIRST.to_string())]
        );
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    const LATE: &str = "crates/first/src/late.rs";

    /// Every way files change between two sessions, or behind the editor's back,
    /// each on top of the last.
    fn changes() -> Vec<(&'static str, Box<dyn Fn(&Path)>)> {
        let write = |path: &'static str, contents: &'static str| {
            Box::new(move |root: &Path| {
                let path = root.join(path);
                if let Some(directory) = path.parent() {
                    std::fs::create_dir_all(directory).expect("the file's directory");
                }
                std::fs::write(path, contents).expect("a file");
            }) as Box<dyn Fn(&Path)>
        };
        let rename = |from: &'static str, to: &'static str| {
            Box::new(move |root: &Path| {
                std::fs::rename(root.join(from), root.join(to)).expect("a rename");
            }) as Box<dyn Fn(&Path)>
        };
        let remove = |path: &'static str| {
            Box::new(move |root: &Path| {
                std::fs::remove_file(root.join(path)).expect("a removal");
            }) as Box<dyn Fn(&Path)>
        };
        vec![
            (
                LATE,
                write(LATE, "fn shared() {}\nfn uses() {\n    shared();\n}\n"),
            ),
            (FIRST, write(FIRST, "mod late;\npub fn shared() {}\n")),
            ("run", write("run", "#!/bin/bash\nsweep() {\n    true\n}\n")),
            ("run", write("run", "no script any longer\n")),
            ("run", write("run", "#!/bin/bash\ndust() {\n    true\n}\n")),
            (
                "crates/first/Cargo.toml",
                write("crates/first/Cargo.toml", "[package]\nname = \"renamed\"\n"),
            ),
            (
                "crates/first/Cargo.toml",
                write(
                    "crates/first/Cargo.toml",
                    "[package]\nname = \"first\"\n\n[lib]\npath = \"src/late.rs\"\n",
                ),
            ),
            (
                "crates/first/Cargo.toml",
                write("crates/first/Cargo.toml", "[package]\nname = \"first\"\n"),
            ),
            (
                "crates/second/src/inner.rs",
                rename("crates/second/src/inner.rs", "crates/second/src/outer.rs"),
            ),
            (
                "crates/second/src/outer.rs",
                rename("crates/second/src/outer.rs", "crates/second/src/inner.rs"),
            ),
            (FIRST, remove(FIRST)),
            (
                FIRST,
                write(FIRST, "pub fn shared() {}\npub fn kept() {}\n"),
            ),
            ("notes.txt", write("notes.txt", "of no language\n")),
            ("notes.txt", remove("notes.txt")),
        ]
    }

    /// The names a change goes by when it is told of: both ends of a rename.
    fn told_as(root: &Path, path: &str) -> Vec<PathBuf> {
        let mut told = vec![root.join(path)];
        if path.ends_with("inner.rs") || path.ends_with("outer.rs") {
            told = ["inner.rs", "outer.rs"]
                .iter()
                .map(|name| root.join("crates/second/src").join(name))
                .collect();
        }
        told
    }

    #[test]
    fn a_look_at_the_project_leaves_what_a_build_would_whatever_has_changed() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        for (path, change) in changes() {
            inventory::tests::time_goes_by(&symbols);
            change(project.path());
            let refreshed = refresh(project.path(), 2, &symbols).expect("the refresh");
            assert!(!refreshed.was_built, "{path}");
            assert!(refreshed.files_read <= 1, "{path}: {refreshed:?}");
            assert_says_what_a_build_would(project.path(), &symbols);
        }
    }

    #[test]
    fn a_look_at_the_named_files_leaves_what_a_build_would_whatever_has_changed() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        for (path, change) in changes() {
            change(project.path());
            let told = told_as(project.path(), path);
            let refreshed = refresh_these(project.path(), 2, &told, &symbols).expect("the refresh");
            assert!(!refreshed.was_built, "{path}");
            assert!(refreshed.files_read <= 1, "{path}: {refreshed:?}");
            assert_says_what_a_build_would(project.path(), &symbols);
        }
    }

    #[test]
    fn a_catalogue_brought_in_line_is_the_one_a_store_gives() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        let mut catalogue = Catalogue::read_from(&symbols).expect("the catalogue");
        for (path, change) in changes() {
            change(project.path());
            let refreshed = refresh(project.path(), 2, &symbols).expect("the refresh");
            catalogue.bring_in_line(
                CatalogueChanges::read_from(&symbols, &refreshed.changed).expect("the changes"),
            );
            let anew = Catalogue::read_from(&symbols).expect("the catalogue");
            assert_eq!(catalogue.len(), anew.len(), "{path}");
            for (query, most) in [("", 100), ("", 3), ("s", 100), ("s", 2), ("shared", 2)] {
                assert_eq!(
                    catalogue.candidates(query, most),
                    anew.candidates(query, most),
                    "{path}: {query:?}"
                );
            }
            assert_eq!(
                catalogue.exactly_named("shared"),
                anew.exactly_named("shared")
            );
        }
    }

    #[test]
    fn a_directory_that_is_gone_takes_its_files_with_it() {
        let project = two_crates_sharing_a_name();
        let symbols = baseline(project.path(), 2).expect("the baseline");
        std::fs::remove_dir_all(project.path().join("crates/second")).expect("the removal");
        let refreshed = refresh_these(
            project.path(),
            2,
            &[project.path().join("crates/second")],
            &symbols,
        )
        .expect("the refresh");
        assert_eq!(refreshed.files_forgotten, 2);
        assert_says_what_a_build_would(project.path(), &symbols);
    }

    #[test]
    fn a_named_file_the_project_ignores_stays_out() {
        let project = two_crates_sharing_a_name();
        write_into(&project, &[(".gitignore", "/target/\n")]);
        let symbols = baseline(project.path(), 2).expect("the baseline");
        write_into(&project, &[("target/debug/out.rs", "pub fn built() {}\n")]);
        let refreshed = refresh_these(
            project.path(),
            2,
            &[
                project.path().join("target/debug/out.rs"),
                project.path().join("target"),
                project.path().to_path_buf(),
            ],
            &symbols,
        )
        .expect("the refresh");
        assert_eq!((refreshed.files_read, refreshed.rows_written), (0, 0));
        assert_says_what_a_build_would(project.path(), &symbols);
    }
}
