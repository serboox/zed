use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fs::{FakeFs, Fs as _};
use gpui::{AppContext as _, Entity, TestAppContext};
use project::Project;
use semantic_index::measure::the_most_memory_so_far;
use semantic_index::symbols::Symbols;
use semantic_index::walk;
use settings::SettingsStore;

use crate::{State, SymbolIndex};

/// How many files a branch switch is taken to change.
const MANY: usize = 200;
/// One save is over within the step the processor time is counted in.
const SAVES: usize = 20;
/// Longer than any file system's clock takes to make a step, so that a file
/// changed before it is one that has been left alone.
const LEFT_ALONE_FOR: Duration = Duration::from_secs(3);
/// More than the index waits for a project to go quiet.
const QUIET: Duration = Duration::from_secs(3);
const CHANGED_BY_THE_MEASUREMENT: [&str; 7] = ["rs", "go", "java", "py", "ts", "c", "cpp"];

/// What the process has used up so far, as Linux counts it.
struct Used {
    at: Instant,
    processor: Duration,
    read: u64,
    written: u64,
}

impl Used {
    fn so_far() -> Self {
        // What Linux has counted processor time in for as long as anybody asks.
        const TICKS_A_SECOND: u64 = 100;
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        // The name of the process comes before, and may have spaces in it.
        let ticks: u64 = stat
            .rsplit(')')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .skip(11)
            .take(2)
            .filter_map(|number| number.parse::<u64>().ok())
            .sum();
        let io = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
        let counted = |name: &str| {
            io.lines()
                .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
                .unwrap_or_default()
        };
        Self {
            at: Instant::now(),
            processor: Duration::from_millis(ticks * 1000 / TICKS_A_SECOND),
            read: counted("rchar:"),
            written: counted("wchar:"),
        }
    }
}

fn begun() -> Used {
    // Has the kernel forget the highest the process has reached.
    if let Err(error) = std::fs::write("/proc/self/clear_refs", "5") {
        println!("the memory is the highest of all steps so far: {error}");
    }
    Used::so_far()
}

/// Prints what a step cost since it was begun, a share of it for each of
/// `times`.
fn report(
    step: &str,
    times: usize,
    before: Used,
    index: &Entity<SymbolIndex>,
    index_dir: &Path,
    cx: &TestAppContext,
) {
    let after = Used::so_far();
    let State::Ready {
        symbols,
        files_parsed_last_pass,
    } = index.read_with(cx, |index, _| index.state().clone())
    else {
        panic!("{step}: the index is not ready");
    };
    let megabytes = |bytes: u64| bytes as f64 / (1024. * 1024.);
    let share = times as f64;
    let kept_in: u64 = std::fs::read_dir(index_dir)
        .expect("the directory of the index")
        .filter_map(|entry| Some(entry.ok()?.metadata().ok()?.len()))
        .sum();
    println!(
        "{step:<34} wall {:>9.1} ms  processor {:>9.1} ms  read {:>8.2} MB  written {:>8.2} MB  \
         files parsed {files_parsed_last_pass:>6}  symbols {symbols:>8}  store {:>7.1} MB  \
         peak memory {:>7.1} MB",
        after.at.duration_since(before.at).as_secs_f64() * 1000. / share,
        after
            .processor
            .saturating_sub(before.processor)
            .as_secs_f64()
            * 1000.
            / share,
        megabytes(after.read.saturating_sub(before.read)) / share,
        megabytes(after.written.saturating_sub(before.written)) / share,
        megabytes(kept_in),
        megabytes(the_most_memory_so_far().unwrap_or_default()),
    );
}

/// Opens the project's index as the editor does and says what that cost.
fn open_and_report(
    step: &str,
    project: &Entity<Project>,
    index_dir: &Path,
    cx: &mut TestAppContext,
) -> Entity<SymbolIndex> {
    let before = begun();
    let index = opened(project, index_dir, cx);
    report(step, 1, before, &index, index_dir, cx);
    index
}

fn opened(
    project: &Entity<Project>,
    index_dir: &Path,
    cx: &mut TestAppContext,
) -> Entity<SymbolIndex> {
    let index =
        cx.new(|cx| SymbolIndex::new_with_index_dir(project.clone(), index_dir.to_path_buf(), cx));
    cx.run_until_parked();
    index
}

fn closed(index: Entity<SymbolIndex>, cx: &mut TestAppContext) {
    drop(index);
    cx.update(|_| {});
    cx.run_until_parked();
}

/// Changes a file the way it costs the least to undo and no language minds.
fn add_a_line(path: &Path) -> Vec<u8> {
    let mut contents = std::fs::read(path).expect("a file of the copy");
    contents.push(b'\n');
    std::fs::write(path, &contents).expect("a file of the copy");
    contents
}

/// A copy of what the index would read, for the measurement to change files in.
fn a_copy_of(project: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().expect("a directory for the copy");
    for path in walk::files_under(project) {
        let to = copy.path().join(
            path.strip_prefix(project)
                .expect("a file of the project is in it"),
        );
        std::fs::create_dir_all(to.parent().expect("the directory of a file"))
            .expect("a directory of the copy");
        std::fs::copy(&path, &to).expect("copying a file");
    }
    copy
}

/// What a project costs to index, to open again and to keep up with.
///
/// Run by hand, in release, with the machine otherwise idle:
/// `MEASURE_PROJECT=<path> cargo test --release -p symbol_index
/// how_long_the_index_takes -- --ignored --nocapture`.
#[gpui::test]
#[ignore = "a measurement, of the project MEASURE_PROJECT names"]
async fn how_long_the_index_takes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
    });
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    cx.executor().set_num_cpus(cores);

    let measured = PathBuf::from(
        std::env::var("MEASURE_PROJECT").expect("MEASURE_PROJECT names the project to measure"),
    );
    let copy = a_copy_of(&measured);
    let root = copy.path();
    let mut to_change: Vec<PathBuf> = walk::files_under(root)
        .into_iter()
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| CHANGED_BY_THE_MEASUREMENT.contains(&extension))
        })
        .collect();
    to_change.sort();
    // From all over the project rather than from its first directory.
    let stride = (to_change.len() / MANY).max(1);
    let to_change: Vec<PathBuf> = to_change.into_iter().step_by(stride).take(MANY).collect();
    let one = to_change
        .get(to_change.len() / 2)
        .expect("a file of a language the measurement changes")
        .clone();

    // The editor's side holds only the files that are saved while it is open:
    // the index reads the disk, and hears from the project what to read.
    let fs = FakeFs::new(cx.executor());
    fs.create_dir(root).await.expect("the root");
    for path in &to_change {
        fs.create_dir(path.parent().expect("the directory of a file"))
            .await
            .expect("a directory");
        fs.write(path, b"\n").await.expect("a file");
    }
    let project = Project::test(fs.clone(), [root], cx).await;
    let held = tempfile::tempdir().expect("a directory for the index");
    let index_dir = held.path().join("symbol_index");
    std::thread::sleep(LEFT_ALONE_FOR);

    println!(
        "{} on {cores} cores, {} files changed at once",
        measured.display(),
        to_change.len()
    );
    // Warms the page cache, which both sides of a comparison then start from.
    for path in walk::files_under(root) {
        std::fs::read(path).expect("a file of the copy");
    }

    let index = open_and_report("the first build", &project, &index_dir, cx);
    closed(index, cx);
    let index = open_and_report("opened again, nothing changed", &project, &index_dir, cx);
    closed(index, cx);

    add_a_line(&one);
    std::thread::sleep(LEFT_ALONE_FOR);
    let index = open_and_report("opened again, one file changed", &project, &index_dir, cx);
    closed(index, cx);

    for path in &to_change {
        add_a_line(path);
    }
    std::thread::sleep(LEFT_ALONE_FOR);
    let index = open_and_report("opened again, many files changed", &project, &index_dir, cx);

    let before = begun();
    for _ in 0..SAVES {
        let contents = add_a_line(&one);
        tell(&fs, &[(one.clone(), contents)], cx).await;
    }
    report("one save", SAVES, before, &index, &index_dir, cx);

    let before = begun();
    let changed: Vec<(PathBuf, Vec<u8>)> = to_change
        .iter()
        .map(|path| (path.clone(), add_a_line(path)))
        .collect();
    tell(&fs, &changed, cx).await;
    report(
        "many files changed while open",
        1,
        before,
        &index,
        &index_dir,
        cx,
    );
    closed(index, cx);

    let kept_at = std::fs::read_dir(&index_dir)
        .expect("the directory of the index")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|extension| extension == "db"))
        .expect("the store");
    let store = Symbols::open_for_reading(&kept_at).expect("the store");
    println!(
        "the store holds {} files, {} symbols",
        store.files().expect("the files"),
        store.count().expect("the symbols")
    );
}

/// Has the project hear of all of these at once, and waits for the index to be
/// done with them.
async fn tell(fs: &Arc<FakeFs>, changed: &[(PathBuf, Vec<u8>)], cx: &mut TestAppContext) {
    fs.pause_events();
    for (path, contents) in changed {
        fs.write(path, contents)
            .await
            .expect("a file the project has");
    }
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    cx.executor().advance_clock(QUIET);
    cx.run_until_parked();
}
