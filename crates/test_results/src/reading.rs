use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use regex::{Captures, Regex, RegexSet};

use crate::report::{Counts, Outcome, Place, Report, Test, Tool};

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("a pattern of this file"));
    };
}

/// Tells what the test tools print apart from everything else a terminal shows, and makes a
/// report of it. The formats are those that people read, which is what they run, so nothing
/// about a run has to be set up for this.
#[derive(Default, Clone)]
pub struct TestOutput {
    report: Option<Report>,
    reader: Option<Reader>,
    /// The tests are started once more, so whatever is told next is of another run.
    is_run_again: bool,
}

#[derive(Clone)]
enum Reader {
    Go(Go),
    Gotestsum(Gotestsum),
    Pytest(Pytest),
    Unittest(Unittest),
    Cargo(Cargo),
    Nextest(Nextest),
    Vitest(Vitest),
    Jest(Jest),
    Gradle(Gradle),
    Maven(Maven),
    GoogleTest(GoogleTest),
}

impl TestOutput {
    #[cfg(test)]
    pub fn report(&self) -> Option<&Report> {
        self.report.as_ref().filter(|report| !report.is_empty())
    }

    pub fn into_report(self) -> Option<Report> {
        self.report.filter(|report| !report.is_empty())
    }

    /// The reader of a terminal that was cleared. What was read of the screen alone is not
    /// known here, so the number of the last run has to be told.
    pub fn anew(&self, last: Option<isize>) -> Self {
        let known = self.report.as_ref().map(|report| report.number);
        let mut anew = Self::default();
        if let Some(number) = known.max(last) {
            anew.count_from(number);
        }
        anew
    }

    /// The next run gets the number after this one.
    pub(crate) fn count_from(&mut self, number: isize) {
        let report = self.report.get_or_insert_with(|| {
            // Empty, so nobody is shown it.
            let mut report = Report::new(Tool::Go);
            report.is_over = true;
            report
        });
        report.number = number;
    }

    /// Reads whole lines that follow those read before.
    pub fn read(&mut self, text: &str) {
        for line in text.lines() {
            self.read_a_line(line.trim_end());
        }
        let Some(report) = &mut self.report else {
            return;
        };
        let tool = report.tool;
        for test in report.unexplained() {
            match tool {
                Tool::Go | Tool::Gotestsum => say_what_go_stopped_at(test),
                Tool::Cargo | Tool::Nextest => say_where_rust_panicked(test),
                Tool::Gradle | Tool::Maven => say_where_java_failed(test),
                Tool::Unittest | Tool::Django => say_where_python_failed(test),
                Tool::GoogleTest => say_what_was_not_expected(test),
                Tool::Pytest | Tool::Vitest | Tool::Jest => {}
            }
        }
    }

    /// The program is gone, and nobody will hear any more of the tests that have not ended.
    pub fn ended(&mut self, unfinished: Outcome) {
        if let Some(report) = self.report.as_mut().filter(|report| !report.is_over) {
            report.end(unfinished);
        }
    }

    fn read_a_line(&mut self, line: &str) {
        if let Some((tool, is_a_new_run)) = beginning_of_a_run(line) {
            let is_a_new_run = is_a_new_run || std::mem::take(&mut self.is_run_again);
            let goes_on = self.report.as_ref().is_some_and(|report| {
                // What `gotestsum` shows of a failed test is what `go test` prints, and
                // Django runs the tests of `unittest`.
                let is_of_it = matches!(
                    (report.tool, tool),
                    (Tool::Gotestsum, Tool::Go) | (Tool::Django, Tool::Unittest)
                ) || report.tool == tool;
                is_of_it && !report.is_over && !is_a_new_run
            });
            if !goes_on {
                self.begin(tool, line);
            }
        } else if let Some(reader) = &self.reader {
            self.is_run_again |= reader.is_told_of_another_run(line);
        }
        let (Some(report), Some(reader)) = (&mut self.report, &mut self.reader) else {
            return;
        };
        if report.is_over {
            return;
        }
        match reader {
            Reader::Go(reader) => reader.read(line, report),
            Reader::Gotestsum(reader) => reader.read(line, report),
            Reader::Pytest(reader) => reader.read(line, report),
            Reader::Unittest(reader) => reader.read(line, report),
            Reader::Cargo(reader) => reader.read(line, report),
            Reader::Nextest(reader) => reader.read(line, report),
            Reader::Vitest(reader) => reader.read(line, report),
            Reader::Jest(reader) => reader.read(line, report),
            Reader::Gradle(reader) => reader.read(line, report),
            Reader::Maven(reader) => reader.read(line, report),
            Reader::GoogleTest(reader) => reader.read(line, report),
        }
    }

    fn begin(&mut self, tool: Tool, line: &str) {
        self.is_run_again = false;
        self.reader = Some(Reader::of(tool));
        self.report = Some(match self.report.take() {
            Some(before) => {
                let mut report = before.followed_by(tool);
                // A tool that watches the files tells the directory only when it starts.
                if line.trim_start().starts_with("RERUN ") {
                    report.root = before.root;
                }
                report
            }
            None => Report::new(tool),
        });
    }
}

impl Reader {
    fn of(tool: Tool) -> Self {
        match tool {
            Tool::Go => Self::Go(Go::default()),
            Tool::Gotestsum => Self::Gotestsum(Gotestsum::default()),
            Tool::Pytest => Self::Pytest(Pytest::default()),
            Tool::Unittest | Tool::Django => Self::Unittest(Unittest::default()),
            Tool::Cargo => Self::Cargo(Cargo::default()),
            Tool::Nextest => Self::Nextest(Nextest::default()),
            Tool::Vitest => Self::Vitest(Vitest::default()),
            Tool::Jest => Self::Jest(Jest::default()),
            Tool::Gradle => Self::Gradle(Gradle::default()),
            Tool::Maven => Self::Maven(Maven::default()),
            Tool::GoogleTest => Self::GoogleTest(GoogleTest::default()),
        }
    }

    /// Some tools print nothing at the end, so in a shell only this tells the next run from
    /// the rest of the last one: the command, or what is printed before the tests alone.
    fn is_told_of_another_run(&self, line: &str) -> bool {
        pattern!(BUILT, r"^\s+Finished .*target\(s\) in ");
        match self {
            Self::Go(reader) => {
                let is_between_packages =
                    reader.current.is_none() && reader.broken.is_none() && !reader.ended.is_empty();
                is_between_packages && line.contains("go test")
            }
            Self::Cargo(_) => BUILT.is_match(line),
            _ => false,
        }
    }
}

const GO_PACKAGE: &str = r"^(?P<how>ok|FAIL|\?)\s+(?P<package>[\w./~@+-]+)\s+(?P<rest>(\d+(\.\d+)?s|\(cached\)|\[[a-z ]+\]).*)$";

const GOTESTSUM_VERDICT: &str = r"^(?P<how>PASS|FAIL|SKIP) (?P<package>[\w./~@+-]+?)\.(?P<name>(Test|Example|Fuzz)\S*) \(((?P<took>[\d.]+)s|cached)\)$";
const GOTESTSUM_PACKAGE: &str = r"^(?P<mark>✖|✓|∅) {1,2}(?P<package>[\w./~@+-]+)( \(.+\))*$";
const GOTESTSUM_SECTION: &str = r"^=== (?P<what>Skipped|Failed|Errors)$";
const GOTESTSUM_SUMMARY: &str = r"^=== (?P<how>FAIL|SKIP): (?P<package>\S+) (?P<name>\S*)( \(re-run \d+\))? \((?P<took>[\d.]+)s\)$";

const PYTEST_SUM: &str = r"^(=+ )?(?P<counts>\d+ (passed|failed|errors?|skipped|deselected|xfailed|xpassed|warnings?)(, \d+ [a-z]+)*) in [\d.]+s( \([\d:, a-z]+\))?( =+)?$";

/// Which tool prints such a line, and whether it does so only at the start of a run.
fn beginning_of_a_run(line: &str) -> Option<(Tool, bool)> {
    /// The first of them that fits is taken.
    const BEGINNINGS: &[(&str, Tool, bool)] = &[
        (r"^=+ test session starts =+$", Tool::Pytest, true),
        (
            r"^\s+Starting \d+ tests? across \d+ binar",
            Tool::Nextest,
            true,
        ),
        (r"^\s*(RUN|DEV)\s+v\d+\.\d+", Tool::Vitest, true),
        (r"^\s*RERUN\s+\S", Tool::Vitest, true),
        (
            r"^\[==========\] Running \d+ tests? from \d+ test ",
            Tool::GoogleTest,
            true,
        ),
        (r"^(\[INFO\])?\s+T E S T S$", Tool::Maven, false),
        (GOTESTSUM_VERDICT, Tool::Gotestsum, false),
        (GOTESTSUM_PACKAGE, Tool::Gotestsum, false),
        (GOTESTSUM_SECTION, Tool::Gotestsum, false),
        (GOTESTSUM_SUMMARY, Tool::Gotestsum, false),
        (
            r"^=== RUN\s+\S|^--- (FAIL|PASS|SKIP): \S+ \(|^# \S+ \[\S+\.test\]$",
            Tool::Go,
            false,
        ),
        (GO_PACKAGE, Tool::Go, false),
        (
            r"^=+ (FAILURES|ERRORS) =+$|^(FAILED|ERROR) \S+\.py(::| - |$)",
            Tool::Pytest,
            false,
        ),
        (r"^Found \d+ test\(s\)\.$", Tool::Django, true),
        // All that a quiet run says when nothing has failed.
        (PYTEST_SUM, Tool::Pytest, false),
        (
            r"^(ERROR|FAIL|UNEXPECTED SUCCESS): \S+ \([A-Za-z_][\w.]*\)|^Ran \d+ tests? in [\d.]+s$|^\w+ \([A-Za-z_][\w.]*\) \.\.\.( |$)",
            Tool::Unittest,
            false,
        ),
        (
            r"^running \d+ tests?$|^\s+Running \S.* \(.*-[0-9a-f]{16}(\.exe)?\)$|^\s+Doc-tests \S+$",
            Tool::Cargo,
            false,
        ),
        (r"^(PASS|FAIL) \S+\.[cm]?[jt]sx?( |$)", Tool::Jest, false),
        (
            r"^\S.* > .+\(.*\) (FAILED|PASSED|SKIPPED)$",
            Tool::Gradle,
            false,
        ),
        (
            r"^(\[\w+\] )?Tests run: \d+, Failures: \d+, Errors: \d+",
            Tool::Maven,
            false,
        ),
    ];
    static ANY: LazyLock<RegexSet> = LazyLock::new(|| {
        let patterns = BEGINNINGS.iter().map(|(pattern, ..)| pattern);
        RegexSet::new(patterns).expect("the patterns of this file")
    });
    let first = ANY.matches(line).into_iter().next()?;
    BEGINNINGS
        .get(first)
        .map(|(_, tool, is_a_new_run)| (*tool, *is_a_new_run))
}

fn group<'a>(captures: &Captures<'a>, name: &str) -> &'a str {
    captures.name(name).map_or("", |found| found.as_str())
}

fn number(text: &str) -> usize {
    text.parse().unwrap_or_default()
}

fn seconds(text: &str) -> Option<Duration> {
    text.parse().ok().map(Duration::from_secs_f64)
}

fn milliseconds(text: &str) -> Option<Duration> {
    text.parse().ok().map(Duration::from_millis)
}

fn place(file: &str, line: &str) -> Option<Place> {
    Some(Place {
        file: file.strip_prefix("./").unwrap_or(file).to_string(),
        line: line.parse().ok().filter(|line| *line > 0)?,
    })
}

/// `4 failed, 2 passed` or `4 failed | 2 passed`.
fn counts_in(text: &str) -> Counts {
    pattern!(COUNT, r"(?P<n>\d+) (?P<what>[a-z]+)");
    let mut counts = Counts::default();
    for found in COUNT.captures_iter(text) {
        let number = number(group(&found, "n"));
        match group(&found, "what") {
            "failed" | "error" | "errors" => counts.failed += number,
            "skipped" | "ignored" | "xfailed" | "deselected" | "todo" => counts.skipped += number,
            "passed" | "xpassed" => counts.passed += number,
            _ => {}
        }
    }
    counts
}

/// The name of the test whose output is read now.
type Current = Option<(String, String)>;

fn says(report: &mut Report, current: &Current, line: &str) {
    if let Some((group, name)) = current {
        report.says(group, name, line);
    }
}

/// `go test`, with `-v` and without it.
#[derive(Default, Clone)]
struct Go {
    current: Current,
    /// The package whose errors of the compiler are being read.
    broken: Option<String>,
    ended: Vec<String>,
}

impl Go {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(PACKAGE, GO_PACKAGE);
        pattern!(
            VERDICT,
            r"^\s*--- (?P<how>FAIL|PASS|SKIP): (?P<name>.+) \((?P<took>[\d.]+)s\)$"
        );
        pattern!(RUN, r"^=== (?P<what>RUN|PAUSE|CONT|NAME)\s*(?P<name>.*)$");
        pattern!(BROKEN, r"^# (?P<package>[\w./~@+-]+)( \[.+\])?$");
        pattern!(
            ERROR,
            r"^(?P<file>\S+?\.go):(?P<line>\d+)(:\d+)?: (?P<text>.+)$"
        );

        if let Some(found) = PACKAGE.captures(line) {
            self.package_ended(&found, report);
        } else if let Some(found) = RUN.captures(line) {
            let name = group(&found, "name");
            self.current = match group(&found, "what") {
                "PAUSE" => None,
                _ => (!name.is_empty()).then(|| (String::new(), name.to_string())),
            };
            if let Some((group, name)) = &self.current {
                report.test(group, name);
            }
        } else if let Some(found) = VERDICT.captures(line) {
            let name = group(&found, "name");
            let test = report.finish("", name, outcome_of_go(group(&found, "how")));
            test.took = seconds(group(&found, "took"));
            self.current = Some((String::new(), name.to_string()));
        } else if let Some(found) = BROKEN.captures(line) {
            let package = group(&found, "package").to_string();
            report.finish(&package, "", Outcome::Failed);
            self.broken = Some(package);
            self.current = None;
        } else if matches!(line, "FAIL" | "PASS") {
            self.current = None;
        } else if let Some(package) = &self.broken {
            if let Some(found) = ERROR.captures(line) {
                say_what_does_not_compile(report.test(package, ""), &found);
            }
            report.says(package, "", line);
        } else {
            says(report, &self.current, line);
        }
    }

    fn package_ended(&mut self, found: &Captures, report: &mut Report) {
        let package = group(found, "package");
        let outcome = match group(found, "how") {
            "ok" => Outcome::Passed,
            "FAIL" => Outcome::Failed,
            _ => Outcome::Skipped,
        };
        self.current = None;
        self.broken = None;
        // The same package once more is another run in the same shell.
        if self.ended.iter().any(|ended| ended == package) {
            *report = report.only_what_has_no_group();
            self.ended.clear();
        }
        self.ended.push(package.to_string());
        report.name_the_group(package);
        report.nothing_runs_in(
            package,
            match outcome {
                Outcome::Failed => Outcome::Failed,
                _ => Outcome::Passed,
            },
        );
        let rest = group(found, "rest");
        let test = report.finish(package, "", outcome);
        test.took = rest.split('s').next().and_then(seconds);
        if outcome == Outcome::Failed && test.message.is_empty() {
            // Nothing else says why, as for a package whose `init` panics.
            test.message = match rest.starts_with('[') {
                true => rest.trim_matches(['[', ']']).to_string(),
                false => "The package has failed".to_string(),
            };
        }
    }
}

fn outcome_of_go(how: &str) -> Outcome {
    match how {
        "FAIL" => Outcome::Failed,
        "PASS" => Outcome::Passed,
        _ => Outcome::Skipped,
    }
}

fn say_what_does_not_compile(test: &mut Test, found: &Captures) {
    if test.place.is_none() {
        test.place = place(group(found, "file"), group(found, "line"));
        test.message = group(found, "text").to_string();
    }
}

/// Of all it has said the last line with a place is taken: a test stops at what is fatal, and
/// what it logs comes first.
fn say_what_go_stopped_at(test: &mut Test) {
    pattern!(
        SAID,
        r"^\s+(?P<file>\S+?\.go):(?P<line>\d+): ?(?P<text>.*)$"
    );
    pattern!(
        FRAME,
        r"^\s+(?P<file>/?\S+?\.go):(?P<line>\d+)( \+0x[0-9a-f]+)?$"
    );
    let panicked = test
        .output
        .iter()
        .position(|line| line.starts_with("panic: "));
    if let Some(at) = panicked {
        let text = test.output[at].trim_start_matches("panic: ");
        test.message = text.split(" [recovered").next().unwrap_or(text).to_string();
        test.place = test.output[at..].iter().find_map(|line| {
            let found = FRAME.captures(line)?;
            let file = group(&found, "file");
            let is_of_the_library = ["/src/runtime/", "/src/testing/"]
                .iter()
                .any(|part| file.contains(part));
            (!is_of_the_library).then(|| place(file, group(&found, "line")))?
        });
        return;
    }
    let last = test.output.iter().enumerate().rev().find_map(|(at, line)| {
        let found = SAID.captures(line)?;
        Some((at, found))
    });
    let Some((at, found)) = last else {
        return;
    };
    let place = place(group(&found, "file"), group(&found, "line"));
    test.message = match group(&found, "text").trim() {
        // A library for assertions writes a table below.
        "" => assertion_in(&test.output[at + 1..]),
        text => text.to_string(),
    };
    test.place = place;
}

/// `Not equal: expected: 3 actual: 4` of the table that testify writes.
fn assertion_in(lines: &[String]) -> String {
    let mut said = Vec::new();
    let mut is_in_the_error = false;
    for line in lines {
        let line = line.trim();
        match line.split_once(':') {
            Some(("Error", text)) => {
                is_in_the_error = true;
                said.push(text.trim());
            }
            Some(("Error Trace" | "Test" | "Messages" | "Diff", _)) => is_in_the_error = false,
            _ if line.is_empty() => is_in_the_error = false,
            _ if is_in_the_error && said.len() < 4 => said.push(line),
            _ => {}
        }
    }
    let said = said.join(" ");
    said.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `gotestsum` in any of its formats, all of which end with the same summary.
#[derive(Default, Clone)]
struct Gotestsum {
    current: Current,
    /// What was printed before the line that tells whose it is.
    printed: Vec<String>,
    is_in_the_summary: bool,
}

impl Gotestsum {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(VERDICT, GOTESTSUM_VERDICT);
        pattern!(PACKAGE, GOTESTSUM_PACKAGE);
        pattern!(
            PACKAGE_IN_WORDS,
            r"^PASS (?P<package>[\w./~@+-]+)( \(.+\))*$"
        );
        pattern!(SECTION, GOTESTSUM_SECTION);
        pattern!(SUMMARY, GOTESTSUM_SUMMARY);
        pattern!(
            DONE,
            r"^DONE( \d+ runs,)? (?P<all>\d+) tests?(, (?P<skipped>\d+) skipped)?(, .+)? in [\d.]+s$"
        );
        pattern!(
            ERROR,
            r"^(?P<file>\S+?\.go):(?P<line>\d+)(:\d+)?: (?P<text>.+)$"
        );

        if let Some(found) = DONE.captures(line) {
            let skipped = number(group(&found, "skipped"));
            let failed = report
                .tests()
                .iter()
                .filter(|test| test.outcome == Outcome::Failed && !test.name.is_empty())
                .count();
            report.told_of(Counts {
                skipped,
                passed: number(group(&found, "all")).saturating_sub(skipped + failed),
                ..Counts::default()
            });
            report.end(Outcome::Skipped);
        } else if let Some(found) = SUMMARY.captures(line) {
            self.is_in_the_summary = true;
            let (package, name) = (group(&found, "package"), group(&found, "name"));
            let test = report.finish(package, name, outcome_of_go(group(&found, "how")));
            test.took = seconds(group(&found, "took"));
            test.forget_the_output();
            self.current = Some((package.to_string(), name.to_string()));
        } else if SECTION.is_match(line) {
            self.is_in_the_summary = true;
            self.current = None;
        } else if self.is_in_the_summary {
            let error = ERROR.captures(line).filter(|_| self.current.is_none());
            if let Some(found) = error {
                let file = group(&found, "file");
                let package = file.rsplit_once('/').map_or(".", |(package, _)| package);
                let test = report.finish(package, "", Outcome::Failed);
                say_what_does_not_compile(test, &found);
                report.says(package, "", line);
            } else if !line.is_empty() || self.current.is_some() {
                says(report, &self.current, line);
            }
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = outcome_of_go(group(&found, "how"));
            let (package, name) = (group(&found, "package"), group(&found, "name"));
            report.finish(package, name, outcome).took = seconds(group(&found, "took"));
            for line in self.printed.drain(..) {
                report.says(package, name, &line);
            }
        } else if let Some(found) = PACKAGE.captures(line) {
            let outcome = match group(&found, "mark") {
                "✓" => Outcome::Passed,
                "✖" => Outcome::Failed,
                _ => Outcome::Skipped,
            };
            report.finish(group(&found, "package"), "", outcome);
        } else if let Some(found) = PACKAGE_IN_WORDS.captures(line) {
            report.finish(group(&found, "package"), "", Outcome::Passed);
        } else if line.starts_with("=== RUN ") {
            self.printed.clear();
        } else if !line.starts_with("--- ") && self.printed.len() < 1000 {
            self.printed.push(line.to_string());
        }
    }
}

/// `pytest`, with `-v`, with `-q` and without either.
#[derive(Default, Clone)]
struct Pytest {
    current: Current,
    /// The name of a section, for a test that has not been told of by its whole name.
    unknown: Option<String>,
}

impl Pytest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            VERDICT,
            r"^(?P<file>\S+\.py)::(?P<name>.+?) (?P<how>PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS)( \(.*\))?(\s+\[\s*\d+%\])?$"
        );
        pattern!(
            VERDICT_OF_A_WORKER,
            r"^\[gw\d+\]( \[\s*\d+%\])? (?P<how>PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS) (?P<file>\S+\.py)::(?P<name>.+)$"
        );
        pattern!(
            SECTION,
            r"^_{2,} (?P<when>ERROR (at \w+ of|collecting) )?(?P<name>.+?) _{2,}$"
        );
        pattern!(
            SUMMARY,
            r"^(FAILED|ERROR) (?P<file>\S+\.py)(::(?P<name>.+?))?( - (?P<text>.*))?$"
        );
        pattern!(OVER, PYTEST_SUM);
        pattern!(SAID, r"^E\s+(?P<text>.+)$");
        pattern!(PLACE, r"^(?P<file>\S+\.py):(?P<line>\d+)(: .*)?$");

        if let Some(root) = line.strip_prefix("rootdir: ") {
            report.root = Some(root.split(',').next().unwrap_or(root).trim().to_string());
        } else if let Some(found) = VERDICT
            .captures(line)
            .or_else(|| VERDICT_OF_A_WORKER.captures(line))
        {
            let outcome = match group(&found, "how") {
                "PASSED" | "XPASS" => Outcome::Passed,
                "SKIPPED" | "XFAIL" => Outcome::Skipped,
                _ => Outcome::Failed,
            };
            report.finish(group(&found, "file"), group(&found, "name"), outcome);
        } else if let Some(found) = OVER.captures(line) {
            report.told_of(counts_in(group(&found, "counts")));
            report.end(Outcome::Skipped);
        } else if let Some(found) = SUMMARY.captures(line) {
            self.current = None;
            let (file, name) = (group(&found, "file"), group(&found, "name"));
            // Its section came before anybody said which file it is of.
            let is_of_no_file = !report.has(file, name) && report.has("", name);
            if is_of_no_file {
                report.name_the_group(file);
            }
            let test = report.finish(file, name, Outcome::Failed);
            if test.message.is_empty() {
                test.message = group(&found, "text").to_string();
            }
        } else if line.starts_with("===") {
            self.current = None;
        } else if let Some(found) = SECTION.captures(line) {
            let name = group(&found, "name");
            let is_a_file = group(&found, "when").contains("collecting");
            self.current = Some(match is_a_file {
                true => (name.to_string(), String::new()),
                false => self.test_of_a_section(name, report),
            });
            if let Some((group, name)) = &self.current {
                report.finish(group, name, Outcome::Failed);
            }
        } else if let Some((group_name, name)) = self.current.clone() {
            report.says(&group_name, &name, line);
            let test = report.test(&group_name, &name);
            if let Some(found) = SAID.captures(line).filter(|_| test.message.is_empty()) {
                test.message = group(&found, "text").to_string();
            }
            if let Some(found) = PLACE.captures(line) {
                let file = group(&found, "file");
                test.place = place(file, group(&found, "line"));
                if group_name.is_empty() && !file.starts_with('/') && self.unknown.take().is_some()
                {
                    let file = file.to_string();
                    report.name_the_group(&file);
                    self.current = Some((file, name));
                }
            }
        }
    }

    /// The section says `TestShelf.test_raises` of `TestShelf::test_raises`.
    fn test_of_a_section(&mut self, name: &str, report: &Report) -> (String, String) {
        let name = match name.split_once('[') {
            Some((head, tail)) => format!("{}[{tail}", head.replace('.', "::")),
            None => name.replace('.', "::"),
        };
        let known = report
            .tests()
            .iter()
            .find(|test| test.name == name && test.output.is_empty())
            .map(|test| test.group.clone());
        if known.is_none() {
            self.unknown = Some(name.clone());
        }
        (known.unwrap_or_default(), name)
    }
}

/// The `unittest` of Python, which the tests of Django are run with as well.
#[derive(Default, Clone)]
struct Unittest {
    current: Current,
    is_below_the_name: bool,
    /// The test whose verdict is on the next line, behind what it says about itself.
    unfinished: Current,
    all: Option<usize>,
}

const UNEXPECTED_SUCCESS: &str = "It has passed, but was expected to fail";

impl Unittest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            SECTION,
            r"^(?P<how>ERROR|FAIL|UNEXPECTED SUCCESS): (?P<name>\S+) \((?P<class>[A-Za-z_][\w.]*)\)(?P<row> .+)?$"
        );
        pattern!(
            TEST,
            r"^\s*(?P<name>\w+) \((?P<class>[A-Za-z_][\w.]*)\)(?P<row> [(\[].+[)\]])?( \.\.\..*)?$"
        );
        pattern!(
            VERDICT,
            r"\.\.\. (.*?)(?P<how>ok|FAIL|ERROR|skipped .+|expected failure|unexpected success)$"
        );
        pattern!(RAN, r"^Ran (?P<all>\d+) tests? in [\d.]+s$");
        pattern!(OVER, r"^(OK|FAILED|NO TESTS RAN)( \((?P<counts>.+)\))?$");

        if let Some(found) = RAN.captures(line) {
            self.current = None;
            self.all = Some(number(group(&found, "all")));
        } else if let Some((all, found)) = self.all.zip(OVER.captures(line)) {
            // `failures=1, errors=2, expected failures=3`.
            let count = |names: &[&str]| -> usize {
                let counts = group(&found, "counts").split(", ");
                let counts = counts.filter_map(|count| count.split_once('='));
                counts
                    .filter(|(name, _)| names.contains(name))
                    .map(|(_, count)| number(count))
                    .sum()
            };
            let skipped = count(&["skipped", "expected failures"]);
            let failed: HashSet<(&str, &str)> = report
                .tests()
                .iter()
                .filter(|test| test.outcome == Outcome::Failed)
                .map(|test| (test.group.as_str(), without_the_row(&test.name)))
                .filter(|(_, name)| !is_about_no_test(name))
                .collect();
            let passed = all.saturating_sub(skipped + failed.len());
            report.told_of(Counts {
                failed: count(&["failures", "errors", "unexpected successes"]),
                skipped,
                passed,
                ..Counts::default()
            });
            report.end(Outcome::Skipped);
        } else if is_a_rule(line, b'=') {
            self.current = None;
        } else if is_a_rule(line, b'-') && self.current.is_some() {
            // The first one stands between the name of the test and what went wrong.
            if std::mem::replace(&mut self.is_below_the_name, true) {
                self.current = None;
            }
        } else if let Some(found) = SECTION.captures(line) {
            let (class, name) = Self::named(&found);
            let test = report.finish(&class, &name, Outcome::Failed);
            test.forget_the_output();
            if group(&found, "how") == "UNEXPECTED SUCCESS" {
                test.message = UNEXPECTED_SUCCESS.to_string();
            }
            self.current = Some((class, name));
            self.is_below_the_name = false;
        } else if self.current.is_some() {
            says(report, &self.current, line);
        } else {
            if let Some(found) = TEST.captures(line) {
                let (class, name) = Self::named(&found);
                if line.contains(" ...") {
                    report.test(&class, &name);
                }
                self.unfinished = Some((class, name));
            }
            let Some((class, name)) = &self.unfinished else {
                return;
            };
            if let Some(found) = VERDICT.captures(line) {
                let how = group(&found, "how");
                let outcome = match how {
                    "ok" => Outcome::Passed,
                    "FAIL" | "ERROR" | "unexpected success" => Outcome::Failed,
                    _ => Outcome::Skipped,
                };
                let test = report.finish(class, name, outcome);
                if how == "unexpected success" {
                    test.message = UNEXPECTED_SUCCESS.to_string();
                }
                self.unfinished = None;
            }
        }
    }

    /// The class and the test. Since Python 3.11 the name of the test is told with the class
    /// as well.
    fn named(found: &Captures) -> (String, String) {
        let (class, name) = (group(found, "class"), group(found, "name"));
        let class = class
            .strip_suffix(name)
            .and_then(|class| class.strip_suffix('.'))
            .unwrap_or(class);
        (class.to_string(), format!("{name}{}", group(found, "row")))
    }
}

/// `test_table` of `test_table (want=1)`, which is one row of a test that has several.
pub(crate) fn without_the_row(name: &str) -> &str {
    name.split(' ').next().unwrap_or(name)
}

/// What can fail around the tests of a class or of a module.
pub(crate) fn is_about_no_test(name: &str) -> bool {
    let name = without_the_row(name);
    name.starts_with("setUp") || name.starts_with("tearDown")
}

fn is_a_rule(line: &str, of: u8) -> bool {
    line.len() == 70 && line.bytes().all(|letter| letter == of)
}

/// The last place that is not in a library, and the line below the last one of all.
fn say_where_python_failed(test: &mut Test) {
    pattern!(
        FRAME,
        r#"^\s+File "(?P<file>.+)", line (?P<line>\d+)(, in .+)?$"#
    );
    let mut message = None;
    let mut is_below_a_place = false;
    for line in &test.output {
        if let Some(found) = FRAME.captures(line) {
            is_below_a_place = true;
            let file = group(&found, "file");
            let is_of_a_library = ["/lib/python", "/lib64/python", "site-packages", "<"]
                .iter()
                .any(|part| file.contains(part));
            if !is_of_a_library {
                test.place = place(file, group(&found, "line"));
            }
        } else if is_below_a_place && !line.starts_with(' ') && !line.is_empty() {
            is_below_a_place = false;
            message = Some(line.clone());
        }
    }
    if let Some(message) = message {
        test.message = message;
    }
}

/// `thread 'tests::a' (42) panicked at src/lib.rs:3:5:` and the lines below it.
fn say_where_rust_panicked(test: &mut Test) {
    pattern!(
        PANICKED,
        r"^\s*thread '.*'( \(\d+\))? panicked at (?P<file>[^:']+):(?P<line>\d+):\d+:?$"
    );
    let found = test.output.iter().enumerate().find_map(|(at, line)| {
        let found = PANICKED.captures(line)?;
        Some((at, place(group(&found, "file"), group(&found, "line"))))
    });
    if let Some((at, place)) = found {
        let said: Vec<&str> = test.output[at + 1..]
            .iter()
            .map(|line| line.trim())
            .take_while(|line| !line.starts_with("note: ") && !line.is_empty())
            .take(4)
            .collect();
        test.message = said.join(" ");
        test.place = place;
    }
    // The file that it panics in is a temporary one.
    if let Some((file, line)) = example_of_rust(&test.name) {
        test.place = place(file, line);
        if test.message.is_empty() {
            let error = test.output.iter().find(|line| line.starts_with("error"));
            test.message = error.cloned().unwrap_or_default();
        }
    }
}

/// The file and the line of `src/lib.rs - shop::total (line 5)`, which is an example in the
/// documentation.
pub(crate) fn example_of_rust(name: &str) -> Option<(&str, &str)> {
    let (file, rest) = name.split_once(" - ")?;
    let (_, line) = rest.split_once("(line ")?;
    Some((file, line.split_once(')')?.0))
}

#[derive(Default, Clone)]
struct Cargo {
    group: String,
    current: Option<String>,
}

impl Cargo {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            BINARY,
            r"^\s+Running (?P<what>.+) \((.*[/\\])?(?P<name>[\w-]+?)-[0-9a-f]{16}(\.exe)?\)$"
        );
        pattern!(DOCS, r"^\s+Doc-tests (?P<name>\S+)$");
        pattern!(
            VERDICT,
            r"^test (?P<name>.+?) \.\.\. (?P<how>ok|FAILED|ignored)(, .*)?( <(?P<took>[\d.]+)s>)?$"
        );
        pattern!(SECTION, r"^---- (?P<name>.+) (stdout|stderr) ----$");
        pattern!(OVER, r"^test result: \w+\. ");

        if let Some(found) = BINARY.captures(line) {
            let what = group(&found, "what");
            let name = group(&found, "name").replace('_', "-");
            // Several programs of one package, each with tests of its own.
            self.group = match what.starts_with("unittests src/lib") {
                true => name,
                false => what.trim_start_matches("unittests ").to_string(),
            };
            self.current = None;
        } else if let Some(found) = DOCS.captures(line) {
            self.group = format!("{} (examples)", group(&found, "name"));
            self.current = None;
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = match group(&found, "how") {
                "ok" => Outcome::Passed,
                "FAILED" => Outcome::Failed,
                _ => Outcome::Skipped,
            };
            let test = report.finish(&self.group, group(&found, "name"), outcome);
            test.took = seconds(group(&found, "took"));
        } else if let Some(found) = SECTION.captures(line) {
            self.current = Some(group(&found, "name").to_string());
        } else if line == "failures:" || OVER.is_match(line) {
            self.current = None;
        } else if let Some(name) = &self.current {
            report.says(&self.group, name, line);
        }
    }
}

#[derive(Default, Clone)]
struct Nextest {
    current: Current,
}

impl Nextest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            VERDICT,
            r"^\s+(TRY \d+ )?(?P<how>PASS|FAIL|SKIP|SIG[A-Z]+|TIMEOUT|ABORT|LEAK)\s+\[\s*(?P<took>[\d.]+)s\]\s+(\(\s*\d+/\d+\)\s+)?(?P<group>\S+)\s+(?P<name>\S.*)$"
        );
        pattern!(OVER, r"^\s+Summary \[.*\] .* tests? run: (?P<counts>.*)$");
        if let Some(found) = OVER.captures(line) {
            report.told_of(counts_in(group(&found, "counts")));
            report.end(Outcome::Skipped);
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = match group(&found, "how") {
                "PASS" | "LEAK" => Outcome::Passed,
                "SKIP" => Outcome::Skipped,
                _ => Outcome::Failed,
            };
            let (binary, name) = (group(&found, "group"), group(&found, "name"));
            let test = report.finish(binary, name, outcome);
            test.took = seconds(group(&found, "took"));
            self.current = Some((binary.to_string(), name.to_string()));
        } else if let Some((group, name)) = &self.current {
            if report.test(group, name).outcome == Outcome::Failed {
                report.says(group, name, line);
            }
        }
    }
}

/// The names of the suites around a test, each with how far it is moved in.
#[derive(Default, Clone)]
struct Suites(Vec<(usize, String)>);

impl Suites {
    fn enter(&mut self, line: &str, name: &str) {
        self.leave_down_to(line);
        self.0.push((indentation(line), name.to_string()));
    }

    fn leave_down_to(&mut self, line: &str) {
        let at = indentation(line);
        self.0.retain(|(indentation, _)| *indentation < at);
    }

    fn name_of(&mut self, line: &str, name: &str) -> String {
        self.leave_down_to(line);
        let around = self.0.iter().map(|(_, name)| name.as_str());
        around.chain([name]).collect::<Vec<_>>().join(" > ")
    }
}

fn indentation(line: &str) -> usize {
    line.chars().take_while(|letter| *letter == ' ').count()
}

#[derive(Default, Clone)]
struct Vitest {
    file: String,
    suites: Suites,
    current: Current,
}

impl Vitest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(START, r"^\s*(RUN|DEV)\s+v\S+ (?P<root>.+)$");
        pattern!(
            FILE,
            r"^\s*(?P<mark>[✓×❯↓]) (\|.+\| )?(?P<file>\S+\.[cm]?[jt]sx?) \((?P<counts>\d+ tests?.*)\)"
        );
        pattern!(
            VERDICT,
            r"^\s*(?P<mark>[✓×↓✗]) (\|.+\| )?(?P<file>\S+\.[cm]?[jt]sx?) > (?P<name>.+?)( (?P<took>\d+)ms)?$"
        );
        pattern!(SUITE, r"^\s+[❯✓↓] (?P<name>.+) \(\d+\)( \d+ms)?$");
        pattern!(
            TEST,
            r"^\s+(?P<mark>[✓×↓✗]) (?P<name>.+?)( (?P<took>\d+)ms)?$"
        );
        pattern!(
            SECTION,
            r"^\s*FAIL\s+(\|.+\| )?(?P<file>\S+\.[cm]?[jt]sx?)( > (?P<name>.+))?( \[.+\])?$"
        );
        pattern!(
            PLACE,
            r"^\s*❯ (.+ )?(?P<file>[^\s()]+):(?P<line>\d+):\d+\)?$"
        );
        pattern!(TOLD, r"^\s+Tests\s+(?P<counts>\d+ .*)$");

        let outcome_of = |mark: &str| match mark {
            "✓" => Outcome::Passed,
            "↓" => Outcome::Skipped,
            _ => Outcome::Failed,
        };
        if let Some(found) = START.captures(line) {
            report.root = Some(group(&found, "root").to_string());
        } else if let Some(found) = TOLD.captures(line) {
            self.current = None;
            report.told_of(counts_in(group(&found, "counts")));
        } else if line.trim_start().starts_with("Duration ") {
            report.end(Outcome::Skipped);
        } else if line.contains("⎯⎯⎯") {
            self.current = None;
        } else if let Some(found) = SECTION.captures(line) {
            let (file, name) = (group(&found, "file"), group(&found, "name"));
            report.finish(file, name, Outcome::Failed);
            self.current = Some((file.to_string(), name.to_string()));
        } else if let Some((group_name, name)) = &self.current {
            let test = report.test(group_name, name);
            if test.message.is_empty() {
                test.message = line.trim().to_string();
            }
            if let Some(found) = PLACE.captures(line).filter(|_| test.place.is_none()) {
                test.place = place(group(&found, "file"), group(&found, "line"))
                    .filter(|place| !place.file.contains("node_modules"));
            }
            report.says(group_name, name, line);
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = outcome_of(group(&found, "mark"));
            let test = report.finish(group(&found, "file"), group(&found, "name"), outcome);
            test.took = milliseconds(group(&found, "took"));
        } else if let Some(found) = FILE.captures(line) {
            self.file = group(&found, "file").to_string();
            self.suites = Suites::default();
        } else if self.file.is_empty() {
        } else if let Some(found) = SUITE.captures(line) {
            self.suites.enter(line, group(&found, "name"));
        } else if let Some(found) = TEST.captures(line) {
            let name = self.suites.name_of(line, group(&found, "name"));
            let test = report.finish(&self.file, &name, outcome_of(group(&found, "mark")));
            test.took = milliseconds(group(&found, "took"));
        }
    }
}

#[derive(Default, Clone)]
struct Jest {
    file: String,
    is_a_list: bool,
    suites: Suites,
    current: Current,
}

impl Jest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(FILE, r"^(PASS|FAIL) (?P<file>\S+\.[cm]?[jt]sx?)( \(.*\))?$");
        pattern!(
            TEST,
            r"^\s+(?P<mark>[✓✕○✎]) (skipped |todo )?(?P<name>.+?)( \((?P<took>\d+) ms\))?$"
        );
        pattern!(SECTION, r"^\s+● (?P<name>\S.*)$");
        pattern!(
            PLACE,
            r"^\s+at (.+ \()?(?P<file>[^\s()]+):(?P<line>\d+):\d+\)?$"
        );
        pattern!(TOLD, r"^Tests:\s+(?P<counts>.+), \d+ total$");

        if let Some(found) = FILE.captures(line) {
            let file = group(&found, "file");
            self.file = file.strip_prefix("./").unwrap_or(file).to_string();
            self.suites = Suites::default();
            self.is_a_list = true;
            self.current = None;
        } else if let Some(found) = TOLD.captures(line) {
            report.told_of(counts_in(group(&found, "counts")));
        } else if line.starts_with("Ran all test suites") {
            report.end(Outcome::Skipped);
        } else if line.starts_with("Test Suites: ") || line.starts_with("Summary of all") {
            self.current = None;
        } else if let Some(found) = SECTION.captures(line) {
            self.is_a_list = false;
            let name = match group(&found, "name") {
                "Test suite failed to run" => String::new(),
                name => name.replace(" › ", " > "),
            };
            // `Console` is what the file has printed.
            let is_a_test = !matches!(name.as_str(), "Console");
            self.current = is_a_test.then(|| (self.file.clone(), name));
            if let Some((group, name)) = &self.current {
                report.finish(group, name, Outcome::Failed);
            }
        } else if let Some((group_name, name)) = &self.current {
            let test = report.test(group_name, name);
            if test.message.is_empty() {
                test.message = line.trim().to_string();
            }
            if let Some(found) = PLACE.captures(line).filter(|_| test.place.is_none()) {
                test.place = place(group(&found, "file"), group(&found, "line"))
                    .filter(|place| !place.file.contains("node_modules"));
            }
            report.says(group_name, name, line);
        } else if self.is_a_list {
            if line.is_empty() {
                self.is_a_list = false;
            } else if let Some(found) = TEST.captures(line) {
                let outcome = match group(&found, "mark") {
                    "✓" => Outcome::Passed,
                    "✕" => Outcome::Failed,
                    _ => Outcome::Skipped,
                };
                let name = self.suites.name_of(line, group(&found, "name"));
                let test = report.finish(&self.file, &name, outcome);
                test.took = milliseconds(group(&found, "took"));
            } else {
                self.suites.enter(line, line.trim());
            }
        }
    }
}

/// The first frame that is of the class of the test: above it are those of the library.
fn say_where_java_failed(test: &mut Test) {
    pattern!(
        FRAME,
        r"^\s+at (\S+//)?(?P<class>[\w.$]+)\.[\w$<>]+\((?P<file>\w+\.\w+):(?P<line>\d+)\)$"
    );
    pattern!(
        SHORT,
        r"^\s+(?P<text>\S.*) at (?P<file>\w+\.\w+):(?P<line>\d+)$"
    );
    let class = test
        .group
        .rsplit(['.', ' '])
        .next()
        .unwrap_or_default()
        .to_string();
    for line in &test.output {
        if let Some(found) = FRAME.captures(line) {
            let is_its_own = group(&found, "class")
                .split(['.', '$'])
                .any(|part| part == class);
            if is_its_own && test.place.is_none() {
                test.place = place(group(&found, "file"), group(&found, "line"));
            }
        } else if let Some(found) = SHORT.captures(line).filter(|_| test.place.is_none()) {
            test.place = place(group(&found, "file"), group(&found, "line"));
            test.message = group(&found, "text").to_string();
        } else if test.message.is_empty() {
            test.message = line.trim().to_string();
        }
    }
}

#[derive(Default, Clone)]
struct Gradle {
    current: Current,
}

impl Gradle {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            VERDICT,
            r"^(?P<group>\S.*) > (?P<name>.+?)(\(\))? (?P<how>FAILED|PASSED|SKIPPED)$"
        );
        pattern!(
            TOLD,
            r"^(?P<all>\d+) tests? completed(, (?P<failed>\d+) failed)?(, (?P<skipped>\d+) skipped)?$"
        );
        if let Some(found) = TOLD.captures(line) {
            self.current = None;
            let (failed, skipped) = (
                number(group(&found, "failed")),
                number(group(&found, "skipped")),
            );
            report.told_of(Counts {
                failed,
                skipped,
                passed: number(group(&found, "all")).saturating_sub(failed + skipped),
                ..Counts::default()
            });
        } else if line.starts_with("BUILD FAILED") || line.starts_with("BUILD SUCCESSFUL") {
            report.end(Outcome::Skipped);
        } else if line.starts_with('>') || line.starts_with("FAILURE:") {
            self.current = None;
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = match group(&found, "how") {
                "FAILED" => Outcome::Failed,
                "PASSED" => Outcome::Passed,
                _ => Outcome::Skipped,
            };
            let (class, name) = (group(&found, "group"), group(&found, "name"));
            report.finish(class, name, outcome);
            self.current =
                (outcome == Outcome::Failed).then(|| (class.to_string(), name.to_string()));
        } else if line.starts_with(' ') || line.is_empty() {
            says(report, &self.current, line);
        } else {
            self.current = None;
        }
    }
}

#[derive(Default, Clone)]
struct Maven {
    current: Current,
}

impl Maven {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(
            TOLD,
            r"^(\[\w+\] )?Tests run: (?P<all>\d+), Failures: (?P<failures>\d+), Errors: (?P<errors>\d+), Skipped: (?P<skipped>\d+)(?P<rest>.*)$"
        );
        pattern!(
            VERDICT,
            r"^(\[\w+\] )?(?P<group>[\w.$]+)\.(?P<name>[^\s.(]+)(\(.*\))?(\[\d+\])? -- Time elapsed: (?P<took>[\d.]+) s <<< (FAILURE|ERROR)!$"
        );
        pattern!(
            OLD_VERDICT,
            r"^(\[\w+\] )?(?P<name>[^\s(]+)\((?P<group>[\w.$]+)\)\s+Time elapsed: (?P<took>[\d.]+) s\s+<<< (FAILURE|ERROR)!$"
        );
        pattern!(
            OVER,
            r"^(\[\w+\] )?(BUILD (SUCCESS|FAILURE)$|Failed to execute goal )"
        );
        if let Some(found) = VERDICT
            .captures(line)
            .or_else(|| OLD_VERDICT.captures(line))
        {
            let (class, name) = (group(&found, "group"), group(&found, "name"));
            let test = report.finish(class, name, Outcome::Failed);
            test.took = seconds(group(&found, "took"));
            self.current = Some((class.to_string(), name.to_string()));
        } else if let Some(found) = TOLD.captures(line) {
            self.current = None;
            // The lines of the classes come first, and the sum of them last.
            if group(&found, "rest").is_empty() {
                let failed = number(group(&found, "failures")) + number(group(&found, "errors"));
                let skipped = number(group(&found, "skipped"));
                report.told_of(Counts {
                    failed,
                    skipped,
                    passed: number(group(&found, "all")).saturating_sub(failed + skipped),
                    ..Counts::default()
                });
            }
        } else if OVER.is_match(line) {
            // Each module of a project has a sum of its own, so that is not the end.
            report.end(Outcome::Skipped);
        } else if line.is_empty() || line.starts_with('[') {
            self.current = None;
        } else {
            says(report, &self.current, line);
        }
    }
}

#[derive(Default, Clone)]
struct GoogleTest {
    current: Current,
}

impl GoogleTest {
    fn read(&mut self, line: &str, report: &mut Report) {
        pattern!(RUN, r"^\[ RUN      \] (?P<group>[^.\s]+)\.(?P<name>\S+)$");
        pattern!(
            VERDICT,
            r"^\[ +(?P<how>OK|FAILED|SKIPPED) +\] (?P<group>[^.\s]+)\.(?P<name>[^\s,]+)(, where .+)? \((?P<took>\d+) ms\)$"
        );
        pattern!(OVER, r"^\[==========\] .+ ran\.");
        if let Some(found) = RUN.captures(line) {
            let (suite, name) = (group(&found, "group"), group(&found, "name"));
            report.test(suite, name);
            self.current = Some((suite.to_string(), name.to_string()));
        } else if let Some(found) = VERDICT.captures(line) {
            let outcome = match group(&found, "how") {
                "OK" => Outcome::Passed,
                "FAILED" => Outcome::Failed,
                _ => Outcome::Skipped,
            };
            let test = report.finish(group(&found, "group"), group(&found, "name"), outcome);
            test.took = milliseconds(group(&found, "took"));
            self.current = None;
        } else if OVER.is_match(line) {
            // What follows is only told once more.
            report.end(Outcome::Skipped);
        } else {
            says(report, &self.current, line);
        }
    }
}

/// The first of the expectations that were not met: the others often follow from it.
fn say_what_was_not_expected(test: &mut Test) {
    pattern!(
        FAILURE,
        r"^(unknown file|(?P<file>.+?)[:(](?P<line>\d+)\)?): (Failure|error: ?)(?P<text>.*)$"
    );
    let first = test.output.iter().enumerate().find_map(|(at, line)| {
        let found = FAILURE.captures(line)?;
        let place = place(group(&found, "file"), group(&found, "line"));
        Some((at, place, group(&found, "text").to_string()))
    });
    let Some((at, place, text)) = first else {
        return;
    };
    let below = test.output[at + 1..]
        .iter()
        .take_while(|line| !line.is_empty() && !FAILURE.is_match(line))
        .take(6);
    let said: Vec<&str> = std::iter::once(text.trim())
        .chain(below.map(|line| line.trim()))
        .filter(|line| !line.is_empty())
        .collect();
    test.message = said.join(" ");
    test.place = place;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Summary;

    fn read(text: &str) -> Summary {
        let mut output = TestOutput::default();
        // In pieces, as a terminal hands it out.
        let mut lines = text.lines().peekable();
        while lines.peek().is_some() {
            let piece: Vec<&str> = lines.by_ref().take(7).collect();
            output.read(&piece.join("\n"));
        }
        output.into_report().expect("a run of tests").summed_up()
    }

    fn counts(failed: usize, skipped: usize, passed: usize) -> Counts {
        Counts {
            failed,
            skipped,
            passed,
            ..Counts::default()
        }
    }

    /// The group, the name, the message and the place of each that failed.
    fn failures(report: &Summary) -> Vec<(&str, &str, &str, String)> {
        report
            .failed()
            .map(|test| {
                let place = test.place.as_ref();
                let place = place.map(|place| format!("{}:{}", place.file, place.line));
                (
                    test.group.as_str(),
                    test.name.as_str(),
                    test.message.as_str(),
                    place.unwrap_or_default(),
                )
            })
            .collect()
    }

    #[test]
    fn go_test_is_read() {
        let expected = [
            (
                "example.com/shop/broken",
                "",
                "undefined: missing",
                "broken/broken_test.go:6".to_string(),
            ),
            (
                "example.com/shop/panics",
                "TestPanics",
                "runtime error: index out of range [3] with length 0",
                "/w/panics/panics_test.go:9".to_string(),
            ),
            (
                "example.com/shop/till",
                "TestWrong",
                "two",
                "till_test.go:21".to_string(),
            ),
            (
                "example.com/shop/till",
                "TestTable/one",
                "got 0, want 1",
                "till_test.go:28".to_string(),
            ),
        ];
        let verbose = read(include_str!("samples/go_verbose.txt"));
        assert_eq!(failures(&verbose), expected);
        assert_eq!(verbose.counts, counts(4, 1, 4));
        let wrong = verbose.failed().nth(2).expect("the third");
        assert_eq!(
            wrong.output,
            [
                "    till_test.go:17: about to fail",
                "    till_test.go:19: got 3, want 4",
                "    till_test.go:21: two",
                "        lines"
            ]
        );
        let slow = verbose.tests().find(|test| test.name == "TestSlow");
        assert_eq!(
            slow.and_then(|test| test.took),
            Some(Duration::from_millis(20))
        );

        // Without `-v` it tells of the failures alone.
        let short = read(include_str!("samples/go.txt"));
        assert_eq!(failures(&short), expected);
        assert_eq!(short.counts, counts(4, 0, 0));
    }

    #[test]
    fn the_table_of_an_assertion_of_go_is_read() {
        let report = read(
            "--- FAIL: TestShelf (0.00s)\n    shelf_test.go:20:\n        \tError Trace:\t/w/shelf_test.go:20\n        \tError:      \tNot equal:\n        \t            \texpected: 3\n        \t            \tactual  : 4\n        \tTest:       \tTestShelf\nFAIL\nFAIL\texample.com/shelf\t0.003s\n",
        );
        assert_eq!(
            failures(&report),
            [(
                "example.com/shelf",
                "TestShelf",
                "Not equal: expected: 3 actual : 4",
                "shelf_test.go:20".to_string()
            )]
        );
    }

    #[test]
    fn packages_and_running_tests_of_go_are_told_apart() {
        let report = read(
            "ok      example.com/a   0.003s\n?       example.com/b   [no test files]\nok      example.com/c   (cached)\n=== RUN   TestLong\n",
        );
        assert_eq!(
            report.counts,
            Counts {
                running: 1,
                skipped: 1,
                groups: 2,
                ..Counts::default()
            }
        );
        // The same package again is another run in the same shell.
        let report = read(
            "--- FAIL: TestA (0.00s)\nFAIL\nFAIL\texample.com/a\t0.003s\nFAIL\n--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/a\t0.003s\n",
        );
        assert_eq!(report.counts, counts(0, 0, 1));
    }

    #[test]
    fn pytest_is_read() {
        let file = "tests/test_till.py";
        let of = |name, message, line: u32| (file, name, message, format!("{file}:{line}"));
        let broken = |place: &str| {
            (
                file,
                "test_with_fixture",
                "fixture 'missing_fixture' not found",
                place.to_string(),
            )
        };
        let verbose = read(include_str!("samples/pytest_verbose.txt"));
        assert_eq!(verbose.report.root.as_deref(), Some("/w"));
        assert_eq!(verbose.counts, counts(4, 1, 2));
        let wrong = of("test_wrong", "AssertionError: the sum is wrong", 15);
        let table = of("test_table[prices1-2]", "assert 1 == 2", 20);
        let raises = of("TestShelf::test_raises", "KeyError: 'row'", 30);
        assert_eq!(
            failures(&verbose),
            [
                wrong.clone(),
                table.clone(),
                raises.clone(),
                broken("/w/tests/test_till.py:33")
            ]
        );
        assert!(verbose.report.is_over);

        for text in [
            include_str!("samples/pytest.txt"),
            include_str!("samples/pytest_quiet.txt"),
        ] {
            let report = read(text);
            assert_eq!(report.counts, counts(4, 1, 2));
            assert_eq!(
                failures(&report),
                [
                    broken("/w/tests/test_till.py:33"),
                    wrong.clone(),
                    table.clone(),
                    raises.clone(),
                ]
            );
        }
    }

    #[test]
    fn a_file_of_python_that_cannot_be_read_has_failed() {
        let report = read(
            "============================= test session starts ==============================\ncollected 0 items / 1 error\n\n==================================== ERRORS ====================================\n_____________________ ERROR collecting tests/test_a.py _____________________\ntests/test_a.py:1: in <module>\n    import missing\nE   ModuleNotFoundError: No module named 'missing'\n=========================== short test summary info ============================\nERROR tests/test_a.py\n=============================== 1 error in 0.05s ===============================\n",
        );
        assert_eq!(
            failures(&report),
            [(
                "tests/test_a.py",
                "",
                "ModuleNotFoundError: No module named 'missing'",
                "tests/test_a.py:1".to_string()
            )]
        );
        assert_eq!(report.counts, counts(1, 0, 0));
    }

    #[test]
    fn cargo_test_and_nextest_are_read() {
        let message = "assertion `left == right` failed: the sum is wrong left: 3 right: 4";
        let report = read(include_str!("samples/cargo.txt"));
        assert_eq!(
            failures(&report),
            [
                (
                    "shop",
                    "till::tests::is_wrong",
                    message,
                    "src/till.rs:21".to_string()
                ),
                (
                    "shop",
                    "till::tests::panics",
                    "index out of bounds: the len is 0 but the index is 3",
                    "src/till.rs:27".to_string()
                ),
                (
                    "shop (examples)",
                    "src/lib.rs - documented (line 5)",
                    "assertion `left == right` failed left: 1 right: 2",
                    "src/lib.rs:5".to_string()
                )
            ]
        );
        assert_eq!(report.counts, counts(3, 1, 2));

        assert!(
            report
                .tests()
                .any(|test| test.group == "tests/opening.rs" && test.name == "it_opens")
        );

        let report = read(include_str!("samples/nextest.txt"));
        assert_eq!(
            failures(&report),
            [
                (
                    "shop",
                    "till::tests::panics",
                    "index out of bounds: the len is 0 but the index is 3",
                    "src/till.rs:27".to_string()
                ),
                (
                    "shop",
                    "till::tests::is_wrong",
                    message,
                    "src/till.rs:21".to_string()
                )
            ]
        );
        assert_eq!(report.counts, counts(2, 1, 2));

        // An example that does not even compile.
        let report = read(
            "   Doc-tests shop\n\nrunning 1 test\ntest src/lib.rs - (line 3) ... FAILED\n\nfailures:\n\n---- src/lib.rs - (line 3) stdout ----\nerror[E0425]: cannot find function `total` in this scope\n --> src/lib.rs:4:1\n  |\nerror: aborting due to 1 previous error\n\nCouldn't compile the test.\n\nfailures:\n    src/lib.rs - (line 3)\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s\n",
        );
        let message = "error[E0425]: cannot find function `total` in this scope";
        assert_eq!(
            failures(&report),
            [(
                "shop (examples)",
                "src/lib.rs - (line 3)",
                message,
                "src/lib.rs:3".to_string()
            )]
        );
    }

    #[test]
    fn vitest_and_jest_are_read() {
        let at = |file: &str, line: u32| format!("{file}:{line}");
        let vitest = |file: &'static str| {
            [
                (
                    file,
                    "till > is wrong",
                    "AssertionError: expected 3 to be 4 // Object.is equality",
                    at(file, 6),
                ),
                (
                    file,
                    "till > nested > throws",
                    "TypeError: Cannot read properties of null (reading 'row')",
                    at(file, 10),
                ),
            ]
        };
        let (shelf, till) = ("shelf.test.js", "till.test.js");
        let report = read(include_str!("samples/vitest.txt"));
        assert_eq!(failures(&report), [vitest(shelf), vitest(till)].concat());
        assert_eq!(report.counts, counts(4, 2, 2));
        assert_eq!(report.report.root.as_deref(), Some("/w"));
        let report = read(include_str!("samples/vitest_verbose.txt"));
        assert_eq!(failures(&report), [vitest(till), vitest(shelf)].concat());
        assert_eq!(report.counts, counts(4, 2, 2));

        let jest = |file: &'static str| {
            let mut all = vitest(file);
            all[0].2 = "expect(received).toBe(expected) // Object.is equality";
            all
        };
        for text in [
            include_str!("samples/jest.txt"),
            include_str!("samples/jest_verbose.txt"),
        ] {
            let report = read(text);
            assert_eq!(failures(&report), [jest(shelf), jest(till)].concat());
            assert_eq!(report.counts, counts(4, 2, 2));
            assert!(report.report.is_over);
        }
        let verbose = read(include_str!("samples/jest_verbose.txt"));
        assert!(
            verbose
                .tests()
                .any(|test| test.name == "till > nested > is skipped"
                    && test.outcome == Outcome::Skipped)
        );
    }

    #[test]
    fn gradle_and_maven_are_read() {
        let report = read(include_str!("samples/gradle.txt"));
        assert_eq!(
            failures(&report),
            [
                (
                    "TillTest",
                    "throwsIt",
                    "java.lang.NullPointerException",
                    "TillTest.java:23".to_string()
                ),
                (
                    "TillTest",
                    "isWrong",
                    "org.opentest4j.AssertionFailedError",
                    "TillTest.java:17".to_string()
                )
            ]
        );
        assert_eq!(report.counts, counts(2, 1, 1));
        let report = read(include_str!("samples/gradle_info.txt"));
        let messages: Vec<_> = failures(&report)
            .into_iter()
            .map(|(_, name, message, place)| (name, message, place))
            .collect();
        assert_eq!(
            messages,
            [
                (
                    "throwsIt",
                    "java.lang.NullPointerException: Cannot invoke \"Object.toString()\" because \"row\" is null",
                    "TillTest.java:23".to_string()
                ),
                (
                    "isWrong",
                    "org.opentest4j.AssertionFailedError: the sum is wrong ==> expected: <4> but was: <3>",
                    "TillTest.java:17".to_string()
                )
            ]
        );

        for text in [
            include_str!("samples/maven.txt"),
            include_str!("samples/maven_quiet.txt"),
        ] {
            let report = read(text);
            assert_eq!(
                failures(&report),
                [
                    (
                        "shop.TillTest",
                        "throwsIt",
                        "java.lang.NullPointerException: Cannot invoke \"Object.toString()\" because \"row\" is null",
                        "TillTest.java:23".to_string()
                    ),
                    (
                        "shop.TillTest",
                        "isWrong",
                        "org.opentest4j.AssertionFailedError: the sum is wrong ==> expected: <4> but was: <3>",
                        "TillTest.java:17".to_string()
                    )
                ]
            );
            assert_eq!(report.counts, counts(2, 1, 1));
            assert!(report.report.is_over);
        }
    }

    #[test]
    fn what_is_no_test_is_left_alone() {
        for text in [
            "$ ls -la\ntotal 12\n-rw-r--r-- 1 a a 12 till.go\n",
            "PASS the salt\nFAIL to plan, plan to fail\n",
            "commit 1f2e3d4c\n    FAIL safe\nok  then\n",
            "error: could not compile `shop` (lib) due to 1 previous error\n",
        ] {
            let mut output = TestOutput::default();
            output.read(text);
            assert_eq!(output.report(), None, "{text}");
        }
    }

    fn told(output: &TestOutput) -> (Tool, Counts) {
        let report = output.report().expect("a run of tests").clone();
        (report.tool, report.summed_up().counts)
    }

    fn number(output: &TestOutput) -> isize {
        output.report().expect("a run of tests").number
    }

    #[test]
    fn gotestsum_is_read_in_all_its_formats() {
        let compiler = "undefined: missing";
        let expected = [
            (
                "broken",
                "",
                compiler,
                "broken/broken_test.go:6".to_string(),
            ),
            (
                "panics",
                "TestPanics",
                "runtime error: index out of range [3] with length 0",
                "/w/panics/panics_test.go:9".to_string(),
            ),
            ("till", "TestWrong", "two", "till_test.go:21".to_string()),
            (
                "till",
                "TestTable/one",
                "got 0, want 1",
                "till_test.go:28".to_string(),
            ),
        ];
        for text in [
            include_str!("samples/gotestsum.txt"),
            include_str!("samples/gotestsum_short.txt"),
            include_str!("samples/gotestsum_standard.txt"),
        ] {
            let summary = read(text);
            let mut found = failures(&summary);
            found.sort();
            let mut expected = expected.clone();
            expected.sort();
            assert_eq!(found, expected);
            assert_eq!(summary.counts, counts(4, 1, 4));
            assert_eq!(summary.report.tool, Tool::Gotestsum);
            assert!(summary.report.is_over);
        }

        // What has failed is told before the summary comes.
        let short = include_str!("samples/gotestsum_short.txt");
        let (before, _) = short.split_once("=== Skipped").expect("a summary");
        let summary = read(before);
        let wrong = summary.failed().find(|test| test.name == "TestWrong");
        let wrong = wrong.expect("the test");
        assert_eq!(wrong.message, "two");
        assert_eq!(wrong.output.len(), 4);

        let summary = read("PASS till.TestSlow (0.02s)\nPASS till\n\nDONE 1 tests in 0.025s\n");
        assert_eq!(summary.counts, counts(0, 0, 1));
        let summary = read(
            "✓  till (cached)\n✓  shelf (12ms) (coverage: 80.0% of statements)\n∅  cmd\n\nDONE 7 tests in 0.025s\n",
        );
        assert_eq!(
            summary.counts,
            Counts {
                passed: 7,
                skipped: 1,
                groups: 2,
                ..Counts::default()
            }
        );
    }

    #[test]
    fn another_run_in_the_same_shell_starts_anew() {
        let mut output = TestOutput::default();
        output.read(include_str!("samples/pytest.txt"));
        assert_eq!(number(&output), 0);
        output.read("$ pytest -q\n.                              [100%]\n1 passed in 0.01s\n");
        assert_eq!(told(&output), (Tool::Pytest, counts(0, 0, 1)));
        assert_eq!(number(&output), 1);
        for run in 2..4 {
            output.read(include_str!("samples/cargo.txt"));
            assert_eq!(told(&output), (Tool::Cargo, counts(3, 1, 2)));

            assert_eq!(number(&output), run);
        }
        let mut output = output.anew(Some(7));
        assert_eq!(output.report(), None);
        output.read(include_str!("samples/vitest.txt"));
        assert_eq!(told(&output).0, Tool::Vitest);
        assert_eq!(number(&output), 8);
    }

    #[test]
    fn a_run_of_go_ends_where_the_next_command_is_typed() {
        let mut output = TestOutput::default();
        output.read(include_str!("samples/go_verbose.txt"));
        output.read("$ ls\ntill\n");
        assert_eq!(told(&output), (Tool::Go, counts(4, 1, 4)));
        output.read("$ go test -v -run TestRight ./till\n=== RUN   TestRight\n");
        assert_eq!(
            told(&output).1,
            Counts {
                running: 1,
                ..Counts::default()
            }
        );
        // A test may run the tool itself.
        output.read("    a_test.go:3: go test ./...\n--- FAIL: TestRight (0.00s)\nFAIL\nFAIL\texample.com/shop/till\t0.002s\n");
        assert_eq!(told(&output).1, counts(1, 0, 0));
    }

    #[test]
    fn a_tool_that_watches_the_files_starts_anew_in_the_same_directory() {
        let mut output = TestOutput::default();
        output.read(include_str!("samples/vitest.txt"));
        output.read("\n RERUN  till.test.js x1\n\n ✓ till.test.js (4 tests | 1 skipped) 3ms\n\n Test Files  1 passed (1)\n      Tests  3 passed | 1 skipped (4)\n   Duration  12ms\n");
        assert_eq!(told(&output), (Tool::Vitest, counts(0, 1, 3)));
        let root = output.report().and_then(|report| report.root.as_deref());
        assert_eq!(root, Some("/w"));
    }

    #[test]
    fn the_modules_of_maven_are_added_up() {
        let module = |name: &str| {
            format!(
                "[INFO] -------------------------------------------------------\n[INFO]  T E S T S\n[INFO] -------------------------------------------------------\n[INFO] Running shop.{name}\n[ERROR] Tests run: 2, Failures: 1, Errors: 0, Skipped: 0, Time elapsed: 0.03 s <<< FAILURE! -- in shop.{name}\n[ERROR] shop.{name}.isWrong -- Time elapsed: 0.002 s <<< FAILURE!\norg.opentest4j.AssertionFailedError: expected: <4> but was: <3>\n\tat shop.{name}.isWrong({name}.java:17)\n\n[INFO] \n[INFO] Results:\n[ERROR] Tests run: 2, Failures: 1, Errors: 0, Skipped: 0\n[INFO] \n"
            )
        };
        let text = format!(
            "{}{}[INFO] BUILD FAILURE\n",
            module("TillTest"),
            module("ShelfTest")
        );
        let summary = read(&text);
        assert_eq!(summary.counts, counts(2, 0, 2));
        assert_eq!(failures(&summary).len(), 2);
        assert!(summary.report.is_over);
    }

    #[test]
    fn the_workers_of_pytest_are_read() {
        let summary = read(
            "============================= test session starts ==============================\ngw0 [2] / gw1 [2]\n\ntests/test_till.py::test_total \ntests/test_till.py::test_wrong \n[gw0] [ 50%] PASSED tests/test_till.py::test_total \n[gw1] [100%] FAILED tests/test_till.py::test_wrong \n\n=================================== FAILURES ===================================\n__________________________________ test_wrong __________________________________\n[gw1] linux -- Python 3.12.3 /usr/bin/python3\n\n    def test_wrong():\n>       assert 3 == 4\nE       assert 3 == 4\n\ntests/test_till.py:7: AssertionError\n=========================== short test summary info ============================\nFAILED tests/test_till.py::test_wrong - assert 3 == 4\n========================= 1 failed, 1 passed in 0.31s ==========================\n",
        );
        assert_eq!(summary.counts, counts(1, 0, 1));
        assert_eq!(
            failures(&summary),
            [(
                "tests/test_till.py",
                "test_wrong",
                "assert 3 == 4",
                "tests/test_till.py:7".to_string()
            )]
        );
    }

    #[test]
    fn the_unittest_of_python_is_read() {
        for text in [
            include_str!("samples/unittest.txt"),
            include_str!("samples/unittest_verbose.txt"),
        ] {
            let summary = read(text);
            assert_eq!(
                failures(&summary),
                [
                    (
                        "unittest.loader._FailedTest",
                        "test_broken",
                        "ModuleNotFoundError: No module named 'missing'",
                        "/w/test_broken.py:1".to_string()
                    ),
                    (
                        "test_till.ShelfTest",
                        "setUpClass",
                        "RuntimeError: no shelf",
                        "/w/test_till.py:32".to_string()
                    ),
                    (
                        "test_till.TillTest",
                        "test_raises",
                        "KeyError: 'row'",
                        "/w/test_till.py:17".to_string()
                    ),
                    (
                        "test_till.TillTest",
                        "test_table (want=1)",
                        "AssertionError: 0 != 1",
                        "/w/test_till.py:26".to_string()
                    ),
                    (
                        "test_till.TillTest",
                        "test_wrong",
                        "AssertionError: 3 != 4 : the sum is wrong",
                        "/w/test_till.py:13".to_string()
                    )
                ]
            );
            assert_eq!(summary.counts, counts(5, 1, 1));
            assert!(summary.report.is_over);
        }

        let summary = read(
            "...\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n\nOK (skipped=1)\n",
        );
        assert_eq!(summary.counts, counts(0, 1, 2));
        for text in [
            "test_odd (a.OddTest.test_odd) ... unexpected success\n\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n\nFAILED (expected failures=1, unexpected successes=1)\n",
            ".xu\n======================================================================\nUNEXPECTED SUCCESS: test_odd (a.OddTest.test_odd)\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n\nFAILED (expected failures=1, unexpected successes=1)\n",
        ] {
            let summary = read(text);
            assert_eq!(summary.counts, counts(1, 1, 1), "{text}");
        }
        // Before Python 3.11 only the class is named, and a message may have several lines.
        let summary = read(
            "F\n======================================================================\nFAIL: test_shelf (shop.tests.ShelfTest)\n----------------------------------------------------------------------\nTraceback (most recent call last):\n  File \"/w/shop/tests.py\", line 9, in test_shelf\n    self.check(1)\n  File \"/w/shop/checks.py\", line 4, in check\n    self.assertEqual({'a': 1}, {'a': 2})\nAssertionError: {'a': 1} != {'a': 2}\n- {'a': 1}\n?       ^\n\n+ {'a': 2}\n?       ^\n\n\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nFAILED (failures=1)\n",
        );
        assert_eq!(
            failures(&summary),
            [(
                "shop.tests.ShelfTest",
                "test_shelf",
                "AssertionError: {'a': 1} != {'a': 2}",
                "/w/shop/checks.py:4".to_string()
            )]
        );
        assert_eq!(summary.counts, counts(1, 0, 0));
        assert_eq!(summary.report.tool, Tool::Unittest);

        let text = format!(
            "Found 6 test(s).\nCreating test database for alias 'default'...\nSystem check identified no issues (0 silenced).\n{}Destroying test database for alias 'default'...\n",
            include_str!("samples/unittest.txt")
        );
        let summary = read(&text);
        assert_eq!(summary.report.tool, Tool::Django);
        assert_eq!(summary.counts, counts(5, 1, 1));
    }

    #[test]
    fn google_test_is_read() {
        let summary = read(include_str!("samples/googletest.txt"));
        assert_eq!(
            failures(&summary),
            [
                (
                    "Till",
                    "IsWrong",
                    "Expected equality of these values: total({1, 2}) Which is: 3 4 the sum is wrong",
                    "till_test.cc:13".to_string()
                ),
                (
                    "Till",
                    "Throws",
                    "C++ exception with description \"no till\" thrown in the test body.",
                    String::new()
                ),
                (
                    "Rows/Table",
                    "HasRow/1",
                    "Expected equality of these values: total({}) Which is: 0 GetParam() Which is: 1",
                    "till_test.cc:20".to_string()
                )
            ]
        );
        assert_eq!(summary.counts, counts(3, 1, 2));
        assert!(summary.report.is_over);

        // A test that takes the whole program down has no verdict.
        let mut output = TestOutput::default();
        output.read("[==========] Running 1 test from 1 test suite.\n[ RUN      ] Till.Crashes\nSegmentation fault (core dumped)\n");
        output.ended(Outcome::Failed);
        assert_eq!(told(&output).1, counts(1, 0, 0));
    }
}
