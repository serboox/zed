use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use fs::MTime;
use language::BufferId;

/// What the tests have run of one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Line {
    NotRun,
    Partly,
    Run,
}

/// What the tests have run of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FileCoverage {
    /// Counted from one.
    pub(crate) lines: BTreeMap<u32, Line>,
    /// Statements for Go, and lines for the others: whatever the tool counts itself.
    pub(crate) run: usize,
    pub(crate) all: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct CoveredFile {
    pub(crate) path: PathBuf,
    pub(crate) coverage: FileCoverage,
    /// When the tests have read it. Once it is written anew, its lines are others than those
    /// that are told of here. Nothing if it was written while they ran.
    pub(crate) written: Option<MTime>,
}

/// What the open files were on the disk when the tests began to read them.
pub(crate) type Texts = HashMap<BufferId, clock::Global>;

/// What a run of tests has covered in the files of a project, those with the most left first.
#[derive(Debug, Clone, Default)]
pub(crate) struct Coverage {
    pub(crate) files: Vec<CoveredFile>,
    pub(crate) texts: Texts,
}

impl FileCoverage {
    pub(crate) fn percent(&self) -> usize {
        percent(self.run, self.all)
    }

    pub(crate) fn not_run(&self) -> usize {
        let not_run = self.lines.values().filter(|line| **line == Line::NotRun);
        not_run.count()
    }
}

impl Coverage {
    pub(crate) fn new(mut files: Vec<CoveredFile>, texts: Texts) -> Self {
        files.sort_by(|one, two| {
            let left = |file: &CoveredFile| file.coverage.all - file.coverage.run;
            left(two)
                .cmp(&left(one))
                .then_with(|| one.path.cmp(&two.path))
        });
        Self { files, texts }
    }

    pub(crate) fn of(&self, path: &Path) -> Option<&CoveredFile> {
        self.files.iter().find(|file| file.path == path)
    }

    pub(crate) fn percent(&self) -> usize {
        let sum = |count: fn(&FileCoverage) -> usize| -> usize {
            self.files.iter().map(|file| count(&file.coverage)).sum()
        };
        percent(sum(|file| file.run), sum(|file| file.all))
    }
}

/// Rounded down, so that all of it is said only of all of it.
fn percent(run: usize, all: usize) -> usize {
    (run * 100).checked_div(all).unwrap_or(100)
}

/// The files of a profile of Go or of a report in the format of LCOV, which the tools of the
/// other languages can write, under the names that the tool gives them.
pub(crate) fn read(text: &str) -> HashMap<String, FileCoverage> {
    match is_of_go(text) {
        true => read_profile_of_go(text),
        false => read_lcov(text),
    }
}

pub(crate) fn is_of_go(text: &str) -> bool {
    text.starts_with("mode: ")
}

fn read_profile_of_go(text: &str) -> HashMap<String, FileCoverage> {
    type Position = (u32, u32);
    /// `till.go:7.2,8.31 2 1`: from where to where, how many statements, how often.
    fn block(line: &str) -> Option<(&str, Position, Position, usize, bool)> {
        fn position(text: &str) -> Option<Position> {
            let (line, column) = text.split_once('.')?;
            Some((line.parse().ok()?, column.parse().ok()?))
        }
        let (file, rest) = line.rsplit_once(':')?;
        let mut parts = rest.split(' ');
        let (start, end) = parts.next()?.split_once(',')?;
        let statements = parts.next()?.parse().ok()?;
        let has_run = parts.next()? != "0";
        Some((file, position(start)?, position(end)?, statements, has_run))
    }

    // One block is told of by every program of tests that it was built into.
    let mut blocks: HashMap<&str, BTreeMap<(Position, Position), (usize, bool)>> = HashMap::new();
    for (file, start, end, statements, has_run) in text.lines().skip(1).filter_map(block) {
        let known = blocks.entry(file).or_default().entry((start, end));
        known.or_insert((statements, false)).1 |= has_run;
    }
    let files = blocks.into_iter().map(|(file, blocks)| {
        let mut coverage = FileCoverage::default();
        // Where a block of several lines begins and ends there is often only a brace, and the
        // line belongs to the block around it.
        let mut at_the_ends: BTreeMap<u32, Line> = BTreeMap::new();
        for ((start, end), (statements, has_run)) in blocks {
            coverage.all += statements;
            coverage.run += if has_run { statements } else { 0 };
            let state = if has_run { Line::Run } else { Line::NotRun };
            let last = if end.1 <= 1 {
                end.0.saturating_sub(1)
            } else {
                end.0
            };
            for line in start.0..=last.max(start.0) {
                let is_an_end = last > start.0 && (line == start.0 || line == last);
                if is_an_end {
                    let known = at_the_ends.entry(line).or_insert(state);
                    *known = state.max(*known);
                } else {
                    let known = coverage.lines.entry(line).or_insert(state);
                    if *known != state {
                        *known = Line::Partly;
                    }
                }
            }
        }
        for (line, state) in at_the_ends {
            coverage.lines.entry(line).or_insert(state);
        }
        (file.to_string(), coverage)
    });
    files.collect()
}

fn read_lcov(text: &str) -> HashMap<String, FileCoverage> {
    let mut files: HashMap<String, FileCoverage> = HashMap::new();
    let mut current: Option<&mut FileCoverage> = None;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("SF:") {
            current = Some(files.entry(name.to_string()).or_default());
        } else if line == "end_of_record" {
            current = None;
        } else if let (Some(file), Some(data)) = (&mut current, line.strip_prefix("DA:")) {
            let mut parts = data.split(',');
            let line = parts.next().and_then(|line| line.parse().ok());
            let (Some(line), Some(times)) = (line, parts.next()) else {
                continue;
            };
            let state = match times.trim() {
                "0" => Line::NotRun,
                _ => Line::Run,
            };
            let known = file.lines.entry(line).or_insert(state);
            *known = state.max(*known);
        }
    }
    for file in files.values_mut() {
        file.all = file.lines.len();
        file.run = file.all - file.not_run();
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    impl FileCoverage {
        /// The lines of one sort, as ranges of those that follow each other.
        fn ranges_of(&self, sort: Line) -> Vec<(u32, u32)> {
            let mut ranges: Vec<(u32, u32)> = Vec::new();
            for (line, _) in self.lines.iter().filter(|(_, state)| **state == sort) {
                match ranges.last_mut() {
                    Some((_, last)) if *last + 1 == *line => *last = *line,
                    _ => ranges.push((*line, *line)),
                }
            }
            ranges
        }
    }

    #[test]
    fn a_profile_of_go_is_read_line_by_line() {
        let files = read(include_str!("samples/cover.txt"));
        let till = &files["example.com/shop/till/till.go"];
        assert_eq!((till.run, till.all), (7, 11));
        assert_eq!(till.percent(), 63);
        // The loop, the comparison and what follows them; not the two branches that no test
        // has taken, nor the function that nobody calls.
        assert_eq!(
            till.ranges_of(Line::Run),
            [(7, 9), (11, 11), (14, 14), (16, 16), (19, 19)]
        );
        assert_eq!(
            till.ranges_of(Line::NotRun),
            [(10, 10), (12, 12), (17, 17), (23, 23)]
        );

        assert_eq!(till.not_run(), 4);
        assert_eq!(files["example.com/shop/shelf/shelf.go"].percent(), 0);
    }

    /// Before Go 1.26 a block began at its brace, on the line of the condition.
    #[test]
    fn a_condition_is_no_part_of_the_branch_that_is_not_taken() {
        let files = read(
            "mode: count\na/a.go:3.20,5.15 2 4\na/a.go:5.15,7.3 1 0\na/a.go:8.2,8.10 1 4\na/a.go:3.20,5.15 2 0\n",
        );
        let file = &files["a/a.go"];
        assert_eq!(file.ranges_of(Line::Run), [(3, 5), (8, 8)]);
        assert_eq!(file.ranges_of(Line::NotRun), [(6, 7)]);
        assert_eq!((file.run, file.all), (3, 4), "a block is counted once");
    }

    #[test]
    fn a_report_in_the_format_of_lcov_is_read() {
        let files = read(include_str!("samples/lcov.txt"));
        let till = &files["shop/till.py"];
        assert_eq!((till.run, till.all, till.percent()), (7, 9, 77));
        assert_eq!(till.ranges_of(Line::Run), [(1, 4), (6, 7), (10, 10)]);
        assert_eq!(till.ranges_of(Line::NotRun), [(5, 5), (11, 11)]);
        assert_eq!(files["tests/test_till.py"].percent(), 100);
        assert_eq!(files["shop/__init__.py"].all, 0);

        // One file that several programs of tests have read, and lines with a sum of their own.
        let files =
            read("SF:a.rs\nDA:1,0\nDA:2,3,abc\nend_of_record\nSF:a.rs\nDA:1,1\nDA:2,0\nDA:3,0");
        assert_eq!(files["a.rs"].ranges_of(Line::Run), [(1, 2)]);
        assert_eq!(files["a.rs"].ranges_of(Line::NotRun), [(3, 3)]);
        assert!(read("nothing of the kind").is_empty());
    }

    #[test]
    fn the_file_with_the_most_left_comes_first() {
        let file = |name: &str, run: usize, all: usize| CoveredFile {
            path: PathBuf::from(name),
            coverage: FileCoverage {
                run,
                all,
                ..FileCoverage::default()
            },
            written: None,
        };
        let files = vec![file("a", 1, 2), file("b", 90, 100), file("c", 5, 5)];
        let coverage = Coverage::new(files, Texts::default());

        let names: Vec<_> = coverage
            .files
            .iter()
            .map(|file| file.path.as_path())
            .collect();
        assert_eq!(names, [Path::new("b"), Path::new("a"), Path::new("c")]);
        assert_eq!(coverage.percent(), 89);
        let found = coverage.of(Path::new("a")).expect("one of the files");
        assert_eq!(found.coverage.percent(), 50);
    }
}
