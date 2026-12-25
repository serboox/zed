use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// How many lines are kept of what one test has said.
const MOST_LINES: usize = 500;

/// With so many lines kept of all tests there is room for a few of each further one.
const MOST_LINES_OF_ALL: usize = 20_000;
const FEW_LINES: usize = 20;

/// One line of a log can be a whole file of JSON.
const MOST_OF_A_LINE: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Go,
    Gotestsum,
    Pytest,
    Unittest,
    Django,
    Cargo,
    Nextest,
    Vitest,
    Jest,
    Gradle,
    Maven,
    GoogleTest,
}

/// In the order that a list of them has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcome {
    Failed,
    Running,
    Skipped,
    Passed,
}

/// A line of a file, as the tool writes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Place {
    pub file: String,
    /// Counted from one.
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    /// What holds it: the package of Go, the file of Python or of a script, the crate of
    /// Rust, the class of Java.
    pub group: String,
    /// Empty for the group as a whole: some tools say no more of a group that has passed, and
    /// a file that does not compile fails before any of its tests runs.
    pub name: String,
    pub outcome: Outcome,
    pub took: Option<Duration>,
    /// What went wrong, in one line.
    pub message: String,
    pub place: Option<Place>,
    pub output: Vec<String>,
    /// How many lines were left out of the output, and after how many of it.
    pub left_out: Option<(usize, usize)>,
    /// Something was said since it was last looked for what went wrong.
    is_unexplained: bool,
}

impl Test {
    fn new(group: &str, name: &str) -> Self {
        Self {
            group: group.to_string(),
            name: name.to_string(),
            outcome: Outcome::Running,
            took: None,
            message: String::new(),
            place: None,
            output: Vec::new(),
            left_out: None,
            is_unexplained: false,
        }
    }

    /// Keeps the first and the last of so many lines: what went wrong is told at the end by
    /// most tools, and what was done before it at the beginning.
    fn says(&mut self, line: &str, most: usize) {
        if self.output.len() >= most {
            let first = most / 10;
            let middle = first..self.output.len() - most / 2;
            let left_out = self.left_out.map_or(0, |(lines, _)| lines);
            self.left_out = Some((left_out + middle.len(), first));
            self.output.drain(middle);
        }
        let end = line.floor_char_boundary(MOST_OF_A_LINE);
        self.output.push(line[..end].to_string());
        self.is_unexplained = true;
    }

    pub(crate) fn forget_the_output(&mut self) {
        self.output = Vec::new();
        self.left_out = None;
        self.is_unexplained = true;
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub failed: usize,
    pub running: usize,
    pub skipped: usize,
    pub passed: usize,
    /// The groups that have passed and of whose tests nothing more was said.
    pub groups: usize,
}

/// What one run of a test tool has said so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub tool: Tool,
    /// The directory that the places are told from, where the tool says so.
    pub root: Option<String>,
    pub is_over: bool,
    /// Which one it is of those that were read one after another.
    pub number: isize,
    tests: Vec<Test>,
    by_name: HashMap<(String, String), usize>,
    /// What the tool counts without naming every one.
    told: Counts,
    lines: usize,
    is_long: bool,
}

/// A report as it was at one moment, for those who show it.
#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub report: Report,
    pub counts: Counts,
    listed: Vec<usize>,
}

impl Summary {
    /// The tests in the order they were told of, but the failed ones first. A test that only
    /// holds others is not among them, and neither is a group whose tests say it all.
    pub fn tests(&self) -> impl ExactSizeIterator<Item = &Test> {
        self.listed.iter().map(|at| &self.report.tests[*at])
    }

    pub fn failed(&self) -> impl Iterator<Item = &Test> {
        self.tests()
            .take_while(|test| test.outcome == Outcome::Failed)
    }

    pub fn test(&self, at: usize) -> Option<&Test> {
        self.report.tests.get(*self.listed.get(at)?)
    }

    /// Whether it can have become the other one. A run that is over does not change, and one
    /// that goes on forgets no test it has named.
    pub(crate) fn may_go_on_as(&self, later: &Self) -> bool {
        if self.report.is_over {
            return self.tells_the_same(later);
        }
        let known: HashSet<&str> = later.report.tests.iter().map(|test| &*test.name).collect();
        let mut tests = self.report.tests.iter();
        tests.all(|test| known.contains(test.name.as_str()))
    }

    /// Whether nothing but the number tells one from the other.
    pub(crate) fn tells_the_same(&self, other: &Self) -> bool {
        self.counts == other.counts
            && self.listed == other.listed
            && self.report.tool == other.report.tool
            && self.report.root == other.report.root
            && self.report.is_over == other.report.is_over
            && self.report.tests == other.report.tests
    }
}

impl Report {
    pub(crate) fn new(tool: Tool) -> Self {
        Self {
            tool,
            root: None,
            is_over: false,
            number: 0,
            tests: Vec::new(),
            by_name: HashMap::new(),
            told: Counts::default(),
            lines: 0,
            is_long: false,
        }
    }

    /// An empty one of the run that comes next.
    pub(crate) fn followed_by(&self, tool: Tool) -> Self {
        Self {
            number: self.number + 1,
            ..Self::new(tool)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tests.is_empty() && self.told == Counts::default()
    }

    pub fn summed_up(self) -> Summary {
        let mut holders = HashSet::new();
        let mut holders_of_failures = HashSet::new();
        let mut groups_with_tests = HashSet::new();
        let mut groups_with_failures = HashSet::new();
        for test in self.tests.iter().filter(|test| !test.name.is_empty()) {
            let group = test.group.as_str();
            groups_with_tests.insert(group);
            if test.outcome == Outcome::Failed {
                groups_with_failures.insert(group);
            }
            // `TestTable` holds `TestTable/one`, and `test_table` holds `test_table (want=1)`.
            let separator = match self.tool {
                Tool::Go | Tool::Gotestsum => Some('/'),
                Tool::Unittest | Tool::Django => Some(' '),
                _ => None,
            };
            if let Some(separator) = separator {
                let ends = test.name.match_indices(separator).map(|(at, _)| at);
                let around = ends.map(|end| (group, &test.name[..end]));
                if test.outcome == Outcome::Failed {
                    holders_of_failures.extend(around.clone());
                }
                holders.extend(around);
            }
        }
        let is_listed = |test: &Test| match (test.name.as_str(), test.outcome) {
            ("", Outcome::Failed) => !groups_with_failures.contains(test.group.as_str()),
            ("", _) => !groups_with_tests.contains(test.group.as_str()),
            // One that fails by itself has more to tell than those it holds.
            (name, Outcome::Failed) => {
                test.place.is_some() || !holders_of_failures.contains(&(test.group.as_str(), name))
            }
            (name, _) => !holders.contains(&(test.group.as_str(), name)),
        };
        let mut listed: Vec<usize> = (0..self.tests.len())
            .filter(|at| is_listed(&self.tests[*at]))
            .collect();
        listed.sort_by_key(|at| self.tests[*at].outcome);

        let mut counts = Counts::default();
        for at in &listed {
            let test = &self.tests[*at];
            match test.outcome {
                Outcome::Failed => counts.failed += 1,
                Outcome::Running => counts.running += 1,
                Outcome::Skipped => counts.skipped += 1,
                Outcome::Passed if test.name.is_empty() => counts.groups += 1,
                Outcome::Passed => counts.passed += 1,
            }
        }
        counts.failed = counts.failed.max(self.told.failed);
        counts.skipped = counts.skipped.max(self.told.skipped);
        counts.passed = counts.passed.max(self.told.passed);
        Summary {
            report: self,
            counts,
            listed,
        }
    }

    pub(crate) fn told_of(&mut self, counts: Counts) {
        self.told.failed += counts.failed;
        self.told.skipped += counts.skipped;
        self.told.passed += counts.passed;
    }

    /// The test of that name, which is running where nothing was told of it yet.
    pub(crate) fn test(&mut self, group: &str, name: &str) -> &mut Test {
        let key = (group.to_string(), name.to_string());
        let at = *self.by_name.entry(key).or_insert_with(|| {
            self.tests.push(Test::new(group, name));
            self.tests.len() - 1
        });
        &mut self.tests[at]
    }

    pub(crate) fn has(&self, group: &str, name: &str) -> bool {
        self.by_name
            .contains_key(&(group.to_string(), name.to_string()))
    }

    pub(crate) fn finish(&mut self, group: &str, name: &str, outcome: Outcome) -> &mut Test {
        let test = self.test(group, name);
        test.outcome = outcome;
        test
    }

    pub(crate) fn says(&mut self, group: &str, name: &str, line: &str) {
        if self.lines >= MOST_LINES_OF_ALL && !self.is_long {
            // What has failed is what anybody looks at.
            for test in &mut self.tests {
                if matches!(test.outcome, Outcome::Passed | Outcome::Skipped) {
                    let forgotten = test.output.len();
                    test.output = Vec::new();
                    if forgotten > 0 {
                        let left_out = test.left_out.map_or(0, |(lines, _)| lines);
                        test.left_out = Some((left_out + forgotten, 0));
                    }
                }
            }
            self.lines = self.tests.iter().map(|test| test.output.len()).sum();
            self.is_long = self.lines >= MOST_LINES_OF_ALL / 2;
        }
        let most = match self.is_long {
            true => FEW_LINES,
            false => MOST_LINES,
        };
        self.test(group, name).says(line, most);
        self.lines += 1;
    }

    pub(crate) fn tests(&self) -> &[Test] {
        &self.tests
    }

    /// The failed tests that have said something since they were asked for the last time.
    pub(crate) fn unexplained(&mut self) -> impl Iterator<Item = &mut Test> {
        self.tests.iter_mut().filter_map(|test| {
            let is_asked = test.outcome == Outcome::Failed && test.is_unexplained;
            is_asked.then(|| {
                test.is_unexplained = false;
                test
            })
        })
    }

    /// Gives a group to the tests that were told of before it was known.
    pub(crate) fn name_the_group(&mut self, group: &str) {
        for (at, test) in self.tests.iter_mut().enumerate() {
            if test.group.is_empty() {
                self.by_name.remove(&(String::new(), test.name.clone()));
                test.group = group.to_string();
                self.by_name
                    .insert((group.to_string(), test.name.clone()), at);
            }
        }
    }

    /// Leaves those tests alone whose group is not known yet.
    pub(crate) fn only_what_has_no_group(&self) -> Self {
        let mut rest = self.followed_by(self.tool);
        for test in self.tests.iter().filter(|test| test.group.is_empty()) {
            *rest.test("", &test.name) = test.clone();
            rest.lines += test.output.len();
        }
        rest
    }

    /// Nobody will hear any more of the tests that have not ended.
    pub(crate) fn nothing_runs_in(&mut self, group: &str, outcome: Outcome) {
        for test in &mut self.tests {
            if test.group == group && test.outcome == Outcome::Running {
                test.outcome = outcome;
            }
        }
    }

    /// `unfinished` is what is to be said of the tests that have not ended.
    pub(crate) fn end(&mut self, unfinished: Outcome) {
        self.is_over = true;
        for test in &mut self.tests {
            if test.outcome == Outcome::Running {
                test.outcome = unfinished;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_and_the_last_lines_of_a_long_output_are_kept() {
        let mut report = Report::new(Tool::Go);
        for line in 0..10_000 {
            report.says("a", "TestLong", &format!("line {line}"));
        }
        let test = report.test("a", "TestLong");
        assert!(test.output.len() <= MOST_LINES);
        assert_eq!(test.output[0], "line 0");
        assert_eq!(test.output.last().map(String::as_str), Some("line 9999"));
        let (left_out, after) = test.left_out.expect("something is left out");
        assert_eq!(left_out + test.output.len(), 10_000);
        assert_eq!(test.output[after - 1], format!("line {}", after - 1));
        assert_eq!(test.output[after], format!("line {}", after + left_out));

        report.says("a", "TestLong", &"\u{44f}".repeat(3_000));
        let kept = report.test("a", "TestLong").output.last().map(String::len);
        assert_eq!(kept, Some(MOST_OF_A_LINE));
    }

    #[test]
    fn a_test_that_holds_others_is_listed_when_it_fails_by_itself() {
        let listed = |child: Outcome, place: Option<Place>| {
            let mut report = Report::new(Tool::Go);
            report.finish("a", "TestTable/one", child);
            report.finish("a", "TestTable", Outcome::Failed).place = place;
            report.finish("a", "", Outcome::Failed);
            let summary = report.summed_up();
            let names = summary.tests().map(|test| test.name.clone());
            names.collect::<Vec<_>>()
        };
        assert_eq!(listed(Outcome::Failed, None), ["TestTable/one"]);
        assert_eq!(
            listed(Outcome::Passed, None),
            ["TestTable", "TestTable/one"]
        );
        let place = Place {
            file: "a_test.go".to_string(),
            line: 3,
        };
        assert_eq!(
            listed(Outcome::Failed, Some(place)),
            ["TestTable/one", "TestTable"]
        );
    }

    #[test]
    fn a_long_run_forgets_what_the_passed_tests_said_first() {
        let mut report = Report::new(Tool::Go);
        for test in 0..200 {
            let name = format!("Test{test}");
            for _ in 0..300 {
                report.says("a", &name, "something");
            }
            let outcome = match test {
                3 => Outcome::Failed,
                _ => Outcome::Passed,
            };
            report.finish("a", &name, outcome);
        }
        let kept: usize = report.tests.iter().map(|test| test.output.len()).sum();
        assert!(kept <= MOST_LINES_OF_ALL, "{kept} lines are kept");
        assert_eq!(report.test("a", "Test3").output.len(), 300);
        assert_eq!(report.test("a", "Test0").left_out, Some((300, 0)));

        // When what is kept is all of failed tests, there is still room for each.
        for test in 0..200 {
            let name = format!("TestFailed{test}");
            for _ in 0..300 {
                report.says("a", &name, "something");
            }
            report.finish("a", &name, Outcome::Failed);
        }
        let kept: usize = report.tests.iter().map(|test| test.output.len()).sum();
        assert!(kept <= MOST_LINES_OF_ALL + 200 * FEW_LINES);
        assert!(!report.test("a", "TestFailed199").output.is_empty());
    }
}
