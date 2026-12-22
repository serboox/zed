use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use sha2::{Digest as _, Sha256};
use sqlez::statement::Statement;

use crate::languages::Shipped;
use crate::symbols::{self, Read, Symbols};
use crate::walk;

/// How long a file has to have been left alone before the clock is believed
/// about it. The coarsest file systems in use count in steps of two seconds.
const LEFT_ALONE_FOR: Duration = Duration::from_secs(2);

/// Under which name a store says what its files were read by.
const READ_BY: &str = "read by";

/// The SHA-256 of a file's contents.
type Fingerprint = [u8; 32];

/// What a file looks like without being opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Look {
    bytes: i64,
    /// Nanoseconds since the epoch, here and below.
    changed_at: i64,
    /// When anything about the file last changed, its other time included. No
    /// program can set this one, so it tells of an edit that put the time back.
    /// Zero where the system keeps no such time.
    touched_at: i64,
}

impl Look {
    /// `None` for what is no file, or cannot be looked at.
    fn at(path: &Path) -> Option<Self> {
        let about = std::fs::symlink_metadata(path).ok()?;
        if !about.is_file() {
            return None;
        }
        Some(Self {
            bytes: i64::try_from(about.len()).ok()?,
            changed_at: nanoseconds(about.modified().ok()?),
            touched_at: touched_at(&about),
        })
    }

    /// Whether another edit would have to look different from this. One made
    /// within the same step of the clock would not, and nor would one to a file
    /// dated later than now.
    fn is_settled(&self, now: SystemTime) -> bool {
        let left_alone_for = i64::try_from(LEFT_ALONE_FOR.as_nanos()).unwrap_or(i64::MAX);
        self.changed_at
            .max(self.touched_at)
            .saturating_add(left_alone_for)
            < nanoseconds(now)
    }
}

#[cfg(unix)]
fn touched_at(about: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    about
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(about.ctime_nsec())
}

#[cfg(not(unix))]
fn touched_at(_about: &std::fs::Metadata) -> i64 {
    0
}

/// Whether a file cannot change without its look changing. Only Unix keeps a
/// time that a program cannot set back.
pub(crate) const A_LOOK_TELLS_OF_EVERY_CHANGE: bool = cfg!(unix);

fn nanoseconds(when: SystemTime) -> i64 {
    match when.duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => {
            i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |nanoseconds| -nanoseconds)
        }
    }
}

/// What a store remembers of a file, to tell without opening it whether what it
/// holds of the file is still so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    look: Look,
    /// Whether the same look means the same contents. A file edited just before
    /// it was read may be edited again and look no different, so it is read
    /// again next time -- as git does with its own index, for the same reason.
    settled: bool,
    /// `None` for a file of no language the index reads.
    contents: Option<Fingerprint>,
}

impl Held {
    /// Has the file read the next time, whatever it looks like.
    pub(crate) fn distrust(&mut self) {
        self.settled = false;
    }

    pub(crate) fn is_indexed(&self) -> bool {
        self.contents.is_some()
    }
}

/// What a look at one file found, against what the store holds of it.
pub(crate) enum Found {
    AsHeld,
    /// Dated anew and not changed, as a `git checkout` leaves a file it writes
    /// back.
    SaysTheSame(Held),
    OfNoLanguage(Held),
    Reads(Box<Read>, Held),
    CannotBeRead,
}

pub(crate) struct Looked {
    /// Relative to the root, forward slashes.
    pub(crate) path: String,
    pub(crate) was_read: bool,
    pub(crate) found: Found,
}

/// Looks at one file, and reads it only where its look does not say it is the
/// file `held` tells of. `None` for a path that is not text.
pub(crate) fn look_at(root: &Path, path: &Path, held: &HashMap<String, Held>) -> Option<Looked> {
    path.file_name()?.to_str()?;
    let named = walk::relative_to(root, path)?;
    let held = held.get(&named);
    let without_reading = |path: String, found: Found| {
        Some(Looked {
            path,
            was_read: false,
            found,
        })
    };

    // Before the file is opened, so that an edit made meanwhile looks different
    // the next time.
    let now = SystemTime::now();
    let Some(look) = Look::at(path) else {
        return without_reading(named, Found::CannotBeRead);
    };
    if held.is_some_and(|held| held.settled && held.look == look) {
        return without_reading(named, Found::AsHeld);
    }
    let settled = look.is_settled(now);
    let of_no_language = Held {
        look,
        settled,
        contents: None,
    };
    let languages = Shipped::languages();
    let Some(language) = languages.language_of(path) else {
        let found = match held == Some(&of_no_language) {
            true => Found::AsHeld,
            false => Found::OfNoLanguage(of_no_language),
        };
        return without_reading(named, found);
    };

    let Ok(contents) = std::fs::read(path) else {
        return without_reading(named, Found::CannotBeRead);
    };
    let now = Held {
        look,
        settled,
        contents: Some(fingerprint_of(&contents)),
    };
    let found = match held {
        Some(held) if *held == now => Found::AsHeld,
        Some(held) if held.contents == now.contents => Found::SaysTheSame(now),
        _ => match languages.compiled(language) {
            Some(language) => match symbols::read(&named, &contents, language) {
                Some(read) => Found::Reads(Box::new(read), now),
                None => Found::CannotBeRead,
            },
            None => Found::OfNoLanguage(of_no_language),
        },
    };
    Some(Looked {
        path: named,
        was_read: true,
        found,
    })
}

fn fingerprint_of(contents: &[u8]) -> Fingerprint {
    Sha256::digest(contents).into()
}

/// Everything the store remembers of the files of its project.
pub(crate) fn held(store: &Symbols) -> Result<HashMap<String, Held>> {
    let mut statement = Statement::prepare(
        &store.connection,
        "SELECT path, bytes, changed_at, touched_at, settled, contents FROM stock",
    )?;
    Ok(statement.map(read_held)?.into_iter().collect())
}

/// The same for these files alone.
pub(crate) fn held_of<'a>(
    store: &Symbols,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<HashMap<String, Held>> {
    let mut statement = Statement::prepare(
        &store.connection,
        "SELECT path, bytes, changed_at, touched_at, settled, contents FROM stock WHERE path = ?",
    )?;
    let mut held = HashMap::new();
    for path in paths {
        statement.reset();
        statement.bind_text(1, path)?;
        held.extend(statement.maybe(read_held)?);
    }
    Ok(held)
}

/// The files the store remembers under a directory.
pub(crate) fn held_under(store: &Symbols, directory: &str) -> Result<Vec<String>> {
    let mut statement = Statement::prepare(
        &store.connection,
        "SELECT path FROM stock WHERE path > ? AND path < ?",
    )?;
    statement.bind_text(1, &format!("{directory}/"))?;
    // The letter that follows the slash.
    statement.bind_text(2, &format!("{directory}0"))?;
    statement.map(|row| Ok(row.column_text(0)?.to_string()))
}

fn read_held(row: &mut Statement) -> Result<(String, Held)> {
    Ok((
        row.column_text(0)?.to_string(),
        Held {
            look: Look {
                bytes: row.column_int64(1)?,
                changed_at: row.column_int64(2)?,
                touched_at: row.column_int64(3)?,
            },
            settled: row.column_int64(4)? == 1,
            contents: Fingerprint::try_from(row.column_blob(5)?).ok(),
        },
    ))
}

/// Writes down what files looked like, in the transaction that writes what they
/// say: remembering one without the other is how an index goes wrong for good.
pub(crate) struct StockWriting<'a> {
    write: Statement<'a>,
    forget: Statement<'a>,
}

impl<'a> StockWriting<'a> {
    pub(crate) fn on(store: &'a Symbols) -> Result<Self> {
        Ok(Self {
            write: Statement::prepare(
                &store.connection,
                "INSERT INTO stock (path, bytes, changed_at, touched_at, settled, contents)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (path) DO UPDATE SET
                     bytes = excluded.bytes,
                     changed_at = excluded.changed_at,
                     touched_at = excluded.touched_at,
                     settled = excluded.settled,
                     contents = excluded.contents",
            )?,
            forget: Statement::prepare(&store.connection, "DELETE FROM stock WHERE path = ?")?,
        })
    }

    pub(crate) fn remember(&mut self, path: &str, held: &Held) -> Result<()> {
        self.write.reset();
        self.write.bind_text(1, path)?;
        self.write.bind_int64(2, held.look.bytes)?;
        self.write.bind_int64(3, held.look.changed_at)?;
        self.write.bind_int64(4, held.look.touched_at)?;
        self.write.bind_int64(5, i64::from(held.settled))?;
        match &held.contents {
            Some(contents) => self.write.bind_blob(6, contents)?,
            None => self.write.bind_null(6)?,
        }
        self.write.exec()
    }

    pub(crate) fn forget(&mut self, path: &str) -> Result<()> {
        self.forget.reset();
        self.forget.bind_text(1, path)?;
        self.forget.exec()
    }
}

/// Whether this very program filled the store, reading files the way it would
/// read them now. What another one made of a file says nothing about what this
/// one would.
pub(crate) fn was_read_by_this_program(store: &Symbols) -> Result<bool> {
    Ok(match this_program() {
        Some(this_program) => store.fingerprint_of(READ_BY)?.as_deref() == Some(this_program),
        None => false,
    })
}

pub(crate) fn sign(store: &Symbols) -> Result<()> {
    match this_program() {
        Some(this_program) => store
            .record_fingerprint(READ_BY, this_program)
            .context("recording what the files were read by"),
        None => Ok(()),
    }
}

/// Tells one build of the program from another, since most of how a file is
/// read is written in Rust. The queries are part of it for a development build,
/// which reads them from the checkout. `None` where the program cannot be told
/// from any other.
fn this_program() -> Option<&'static str> {
    static THIS_PROGRAM: LazyLock<Option<String>> = LazyLock::new(|| {
        // Leads to what is running even after an update has put another file in
        // its place.
        let path = match cfg!(target_os = "linux") {
            true => PathBuf::from("/proc/self/exe"),
            false => std::env::current_exe().ok()?,
        };
        let about = std::fs::metadata(path).ok()?;
        let mut hash = Sha256::new();
        hash.update(about.len().to_le_bytes());
        hash.update(nanoseconds(about.modified().ok()?).to_le_bytes());
        // An unpacked update keeps the time it was built at, and may have been
        // built at the same time as another.
        hash.update(touched_at(&about).to_le_bytes());
        hash.update(Shipped::languages().written().as_bytes());
        Some(
            hash.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    });
    THIS_PROGRAM.as_deref()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::refresh::{Refreshed, refresh};

    /// Has the store believe the clock about every file, as it does once they
    /// have been left alone for a while.
    pub(crate) fn time_goes_by(store: &Symbols) {
        Statement::prepare(&store.connection, "UPDATE stock SET settled = 1")
            .expect("the statement")
            .exec()
            .expect("the update");
    }

    fn a_project() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a directory to put a project in");
        let at = root.path();
        std::fs::create_dir_all(at.join("cmd")).expect("a directory in it");
        std::fs::write(at.join("cmd/main.rs"), "pub fn first() {}\n").expect("a file");
        std::fs::write(at.join("notes.txt"), "not a language we parse\n").expect("another file");
        std::fs::write(at.join(".gitignore"), "built/\n").expect("the ignore file");
        std::fs::create_dir_all(at.join("built")).expect("an ignored directory");
        std::fs::write(at.join("built/output.rs"), "pub fn never() {}\n").expect("an ignored file");
        root
    }

    fn a_pass(at: &Path, store: &Symbols) -> Refreshed {
        refresh(at, 2, store).expect("a pass over the project")
    }

    fn sorted(mut paths: Vec<String>) -> Vec<String> {
        paths.sort();
        paths
    }

    #[test]
    fn a_pass_records_what_the_project_holds_and_nothing_it_ignores() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        let first = a_pass(project.path(), &store);
        assert!(first.was_built);
        assert_eq!(first.files_parsed, 1);

        let held = held(&store).expect("what it recorded");
        assert_eq!(held.len(), 3, "two files and the ignore file itself");
        assert!(
            !held.contains_key("built/output.rs"),
            "an ignored file is not part of the project"
        );
        let source = held.get("cmd/main.rs").expect("the source file");
        assert_eq!(source.look.bytes, 18);
        assert_eq!(
            source.contents,
            Some(fingerprint_of(b"pub fn first() {}\n"))
        );
        assert!(
            !held.get("notes.txt").expect("the text file").is_indexed(),
            "a file of no language we parse is remembered all the same, as one"
        );
    }

    #[test]
    fn a_pass_over_an_unchanged_project_writes_nothing() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(project.path(), &store);
        for time_has_gone_by in [false, true] {
            if time_has_gone_by {
                time_goes_by(&store);
            }
            let repeated = a_pass(project.path(), &store);
            assert!(!repeated.was_built);
            assert_eq!(repeated.rows_written, 0);
            assert_eq!(repeated.files_parsed, 0);
            assert_eq!(repeated.changed, Vec::<String>::new());
            assert_eq!(
                repeated.files_read,
                usize::from(!time_has_gone_by),
                "a file is opened again only while it may still change unseen"
            );
        }
    }

    #[test]
    fn a_pass_names_the_files_that_changed_and_the_ones_that_are_gone() {
        let project = a_project();
        let at = project.path();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(at, &store);

        std::fs::write(at.join("cmd/main.rs"), "pub fn only_this_one() {}\n")
            .expect("editing one file");
        std::fs::write(at.join("cmd/new.rs"), "pub fn new() {}\n").expect("adding another");
        let after_an_edit = a_pass(at, &store);
        assert_eq!(
            sorted(after_an_edit.changed),
            ["cmd/main.rs".to_string(), "cmd/new.rs".to_string()]
        );
        assert_eq!(after_an_edit.files_parsed, 2);
        assert_eq!(after_an_edit.files_forgotten, 0);

        std::fs::remove_file(at.join("notes.txt")).expect("removing one file");
        std::fs::remove_file(at.join("cmd/new.rs")).expect("removing another");
        let after_a_removal = a_pass(at, &store);
        assert_eq!(after_a_removal.files_parsed, 0);
        assert_eq!(after_a_removal.files_forgotten, 1);
        assert_eq!(
            sorted(held(&store).expect("what it holds").into_keys().collect()),
            [".gitignore".to_string(), "cmd/main.rs".to_string()]
        );
    }

    /// Two edits within one step of the clock leave a file that looks as it did.
    /// The one read in between must not be taken for the last one.
    #[test]
    fn a_change_that_keeps_the_size_and_the_time_is_still_noticed() {
        let project = a_project();
        let at = project.path();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(at, &store);

        let file = at.join("cmd/main.rs");
        let before = std::fs::metadata(&file).expect("about the file");
        std::fs::write(&file, "pub fn FIRST() {}\n").expect("the same length, other contents");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("the file, to set its time")
            .set_modified(before.modified().expect("when it changed"))
            .expect("putting the time back");
        // Where the system keeps a time nobody can set, it would give the edit
        // away by itself. Not every one does.
        Statement::prepare(&store.connection, "UPDATE stock SET touched_at = ?")
            .and_then(|mut statement| {
                let look = Look::at(&file).context("the file as it is now")?;
                statement.bind_int64(1, look.touched_at)?;
                statement.exec()
            })
            .expect("the update");

        assert_eq!(a_pass(at, &store).changed, ["cmd/main.rs".to_string()]);
        assert_eq!(
            store.in_file("cmd/main.rs").expect("its symbols")[0].name,
            "FIRST"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_change_dated_back_long_after_is_noticed_too() {
        let project = a_project();
        let at = project.path();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(at, &store);
        time_goes_by(&store);

        let file = at.join("cmd/main.rs");
        let before = std::fs::metadata(&file).expect("about the file");
        // For the file system's own clock to have taken a step.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, "pub fn FIRST() {}\n").expect("the same length, other contents");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("the file, to set its time")
            .set_modified(before.modified().expect("when it changed"))
            .expect("putting the time back");
        assert_eq!(a_pass(at, &store).changed, ["cmd/main.rs".to_string()]);
    }

    #[test]
    fn a_file_dated_anew_is_read_and_not_parsed() {
        let project = a_project();
        let at = project.path();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(at, &store);
        time_goes_by(&store);

        // An hour ago, as after a clock that was put back.
        let file = at.join("cmd/main.rs");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("the file, to set its time")
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .expect("setting the time");
        let touched = a_pass(at, &store);
        assert_eq!(touched.files_read, 1);
        assert_eq!(touched.files_parsed, 0);
        assert_eq!(touched.changed, Vec::<String>::new());
        assert_eq!(touched.rows_written, 1, "only how the file looks");

        time_goes_by(&store);
        assert_eq!(a_pass(at, &store).files_read, 0);

        std::fs::write(&file, "pub fn after_the_clock_went_back() {}\n").expect("an edit");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("the file, to set its time")
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .expect("setting the time");
        assert_eq!(a_pass(at, &store).changed, ["cmd/main.rs".to_string()]);
    }

    #[test]
    fn a_look_is_settled_once_another_edit_would_look_different() {
        let noon = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let changed_at = |when: SystemTime| Look {
            bytes: 1,
            changed_at: nanoseconds(when),
            touched_at: 0,
        };
        assert!(changed_at(noon - Duration::from_secs(3)).is_settled(noon));
        assert!(!changed_at(noon - Duration::from_secs(1)).is_settled(noon));
        assert!(!changed_at(noon).is_settled(noon));
        assert!(!changed_at(noon + Duration::from_secs(3600)).is_settled(noon));
        let touched_just_now = Look {
            touched_at: nanoseconds(noon),
            ..changed_at(noon - Duration::from_secs(3600))
        };
        assert!(!touched_just_now.is_settled(noon));
        assert!(nanoseconds(UNIX_EPOCH - Duration::from_secs(1)) < 0);
    }

    /// The plan's third gate, stated in its own terms: after a branch switch the
    /// number of files whose fingerprint changed is the number git reports.
    #[test]
    fn a_branch_switch_changes_exactly_what_git_says_it_changes() {
        let project = tempfile::tempdir().expect("a directory");
        let at = project.path();
        let git = |arguments: &[&str]| {
            // Through smol rather than std, as the project requires everywhere:
            // a spawn that blocks the calling thread for an unknown time has no
            // business in a test suite either.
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
            .expect("git runs");
            assert!(
                done.status.success(),
                "git {arguments:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).to_string()
        };

        git(&["init", "--initial-branch=first"]);
        for at_number in 0..6 {
            std::fs::write(
                at.join(format!("file{at_number}.rs")),
                format!("pub fn first{at_number}() {{}}\n"),
            )
            .expect("a file");
        }
        git(&["add", "."]);
        git(&["commit", "-m", "first"]);

        git(&["checkout", "-b", "second"]);
        // Three of the six differ between the branches.
        for at_number in 0..3 {
            std::fs::write(
                at.join(format!("file{at_number}.rs")),
                format!("pub fn second{at_number}() {{}}\n"),
            )
            .expect("editing a file");
        }
        git(&["add", "."]);
        git(&["commit", "-m", "second"]);

        let store = Symbols::open_in_memory().expect("a store");
        git(&["checkout", "first"]);
        a_pass(at, &store);
        git(&["checkout", "second"]);
        let after_the_switch = a_pass(at, &store);

        let git_says: Vec<String> = git(&["diff", "--name-only", "first", "second"])
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(
            git_says.len(),
            3,
            "the branches were built to differ in three files"
        );
        // The paths themselves, not just how many there are: a count that happens
        // to agree while naming the wrong files would pass a weaker assertion.
        assert_eq!(sorted(after_the_switch.changed), sorted(git_says));
    }

    #[test]
    fn a_fingerprint_is_of_the_contents_and_of_nothing_else() {
        assert_eq!(fingerprint_of(b"one"), fingerprint_of(b"one"));
        assert_ne!(fingerprint_of(b"one"), fingerprint_of(b"two"));
        // The known answer, so a change of algorithm cannot pass unnoticed.
        let known: String = fingerprint_of(b"abc")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            known,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn what_is_kept_on_disk_is_believed_the_next_time() {
        let project = a_project();
        let kept = tempfile::tempdir().expect("a directory for the store");
        let kept_at = kept.path().join("symbols.db");
        let written = {
            let store = Symbols::open(&kept_at).expect("a store on disk");
            a_pass(project.path(), &store);
            time_goes_by(&store);
            held(&store).expect("what it holds")
        };

        let reopened = Symbols::open(&kept_at).expect("the same store again");
        assert_eq!(held(&reopened).expect("what it holds"), written);
        let again = a_pass(project.path(), &reopened);
        assert!(!again.was_built);
        assert_eq!((again.files_read, again.rows_written), (0, 0));
    }

    /// Another version of the program may read the same file as saying something
    /// else, and nothing about the file would tell.
    #[test]
    fn what_another_program_read_is_read_again() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        a_pass(project.path(), &store);
        time_goes_by(&store);
        store
            .record("cmd/main.rs", &[])
            .expect("what the other one made of the file");
        store
            .record_fingerprint(READ_BY, "another program")
            .expect("its signature");

        let again = a_pass(project.path(), &store);
        assert!(again.was_built);
        assert_eq!(store.in_file("cmd/main.rs").expect("its symbols").len(), 1);
        assert!(!a_pass(project.path(), &store).was_built);
    }
}
