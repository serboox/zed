use std::collections::BTreeMap;
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};

use gpui::{App, Context, Window};
use project::{Project, TaskSourceKind};
use task::{ShellKind, TaskContext, TaskId, TaskTemplate};
use workspace::Workspace;

use crate::RerunFailed;
use crate::command_line::{CommandLine, Word};
use crate::reading::{is_about_no_test, without_the_row};
use crate::report::{Test, Tool};
use crate::runs::{Results, runs_of};

pub(crate) fn rerun_failed(
    workspace: &mut Workspace,
    _: &RerunFailed,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let runs = runs_of(&cx.entity(), cx);
    let Some(results) = runs.read(cx).latest().cloned() else {
        return;
    };
    let Some(line) = line_for(&results, shell_of(workspace.project().read(cx), cx)) else {
        return;
    };
    let task = results.task.as_deref();
    let template = TaskTemplate {
        label: "Failed tests".to_string(),
        command: "test".to_string(),
        env: task.map(|task| task.env.clone()).unwrap_or_default(),
        env_file: task
            .and_then(|task| task.env_file.as_ref())
            .map(|file| file.to_string_lossy().into_owned()),
        cwd: results
            .directory
            .as_ref()
            .map(|directory| directory.to_string_lossy().into_owned()),
        ..TaskTemplate::default()
    };
    let context = TaskContext {
        cwd: results.directory.clone(),
        ..TaskContext::default()
    };
    let Some(mut resolved) = template.resolve_task("test_results", &context) else {
        return;
    };
    // By the last part of its id a task is told from others of its template, which run in the
    // same tab.
    if let Some((template, _)) = resolved.id.0.rsplit_once('_') {
        let id = TaskId(format!("{template}_{:x}", hash_of(&line)));
        resolved.resolved.id = id.clone();
        resolved.id = id;
    }
    // Not through the template, where a name with `$ZED_FILE` in it would be filled in.
    resolved.resolved.command = Some(line);
    runs.update(cx, |runs, _| {
        runs.will_run_again(resolved.id.clone(), results.summary.clone())
    });
    workspace.schedule_resolved_task(TaskSourceKind::UserInput, resolved, false, window, cx);
}

fn hash_of(line: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish()
}

/// The one that a task is run with, which reads the names of the tests.
fn shell_of(project: &Project, cx: &App) -> ShellKind {
    let remote = project
        .remote_client()
        .and_then(|client| client.read(cx).shell());
    match remote {
        Some(shell) => ShellKind::new(&shell, project.path_style(cx).is_windows()),
        None => ShellKind::system(),
    }
}

/// The line that runs the failed tests alone: the one that ran them, with its choice of tests
/// replaced, or the usual one of the tool. Nothing if none has failed or it is not known how.
///
/// The names come from what is printed in a terminal, so each is quoted for the shell: it must
/// not make a command of them.
pub(crate) fn line_for(results: &Results, shell: ShellKind) -> Option<String> {
    let failed: Vec<&Test> = results.summary.failed().collect();
    if failed.is_empty() {
        return None;
    }
    let tool = results.summary.report.tool;
    let task = results.task.as_deref();
    let line = task.and_then(CommandLine::of);
    if line.as_ref().is_some_and(|line| {
        let mut words = line.commands().flatten();
        words.any(|word| word.program() == "ssh")
    }) {
        // The tests are on another machine, and how they are run there is not to be told
        // from here.
        return None;
    }
    let original = line
        .as_ref()
        .and_then(|line| Original::found_in(line, tool));
    let modules_of_python = match (&original, tool) {
        (None, Tool::Unittest) => directory_of_the_modules(results, &failed),
        _ => None,
    };
    let original = original.or_else(|| Original::usual(tool))?;
    let is_the_bare_tool = original.head.ends_with("vitest");
    let mut head = original.head;
    if let Some(directory) = modules_of_python {
        let directory = shell.try_quote(&directory)?.into_owned();
        head = format!("PYTHONPATH={directory} {head}");
    }
    let mut again = Again {
        words: vec![head],
        shell,
        is_quoted: true,
    };
    match tool {
        Tool::Go => {
            let packages = failed.iter().map(|test| test.group.clone());
            again.go(&original.args, &failed, packages.collect());
        }
        Tool::Gotestsum => {
            let (own, of_go) = parted(&original.args);
            again.keep(options_in(own, GOTESTSUM_TAKES_A_VALUE));
            again.add("--");
            let packages = failed.iter().map(|test| package_of_a_module(&test.group));
            again.go(of_go, &failed, packages.collect());
        }
        Tool::Pytest => {
            again.keep(options_in(&original.args, PYTEST_TAKES_A_VALUE));
            for test in &failed {
                again.add_name(&match test.name.as_str() {
                    "" => test.group.clone(),
                    name => format!("{}::{name}", test.group),
                });
            }
        }
        Tool::Unittest | Tool::Django => again.unittest(&original.args, &failed),
        Tool::Cargo => {
            let (of_cargo, of_the_tests) = parted(&original.args);
            again.keep(options_in(of_cargo, CARGO_TAKES_A_VALUE));
            again.add("--");
            let kept = options_in(of_the_tests, &["--test-threads", "--skip", "--format"]);
            again.keep(without(kept, &["exact"], &[]));
            again.add("--exact");
            failed.iter().for_each(|test| again.add_name(&test.name));
        }
        Tool::Nextest => {
            let kept = options_in(&original.args, NEXTEST_TAKES_A_VALUE);
            again.keep(without(kept, &[], &["E", "filter-expr", "filterset"]));
            let names = failed.iter().map(|test| format!("test(={})", test.name));
            again.add("-E");
            again.add(&names.collect::<Vec<_>>().join(" + "));
        }
        Tool::Vitest => {
            if is_the_bare_tool {
                again.add("run");
            }
            let args = match original.args.as_slice() {
                [first, rest @ ..] if matches!(first.read.as_str(), "watch" | "dev") => rest,
                args => args,
            };
            let options = options_in(args, SCRIPT_TAKES_A_VALUE);
            let choice = &["t", "testNamePattern"];
            again.keep(without(options, &["w", "watch", "changed"], choice));
            again.script(&failed);
        }
        Tool::Jest => {
            let takes_a_value = [SCRIPT_TAKES_A_VALUE, &["-w"]].concat();
            let options = options_in(&original.args, &takes_a_value);
            let flags = &["watch", "watchAll", "o", "onlyChanged", "f", "onlyFailures"];
            let choice = &[
                "t",
                "testNamePattern",
                "testPathPattern",
                "testPathPatterns",
            ];
            again.keep(without(options, flags, choice));
            again.script(&failed);
        }
        Tool::Gradle => {
            let task = original.args.iter().find(|arg| {
                !arg.read.starts_with('-') && arg.read.to_lowercase().ends_with("test")
            });
            let options = options_in(&original.args, &["-p", "--project-dir", "-x", "--tests"]);
            again.keep(without(options, &[], &["tests"]));
            match task {
                Some(task) => again.words.push(task.written.clone()),
                None => again.add("test"),
            }
            for test in &failed {
                let class = test.group.rsplit(['.', ' ']).next().unwrap_or_default();
                again.add("--tests");
                again.add(&format!("*{class}.{}", test.name));
            }
        }
        Tool::Maven => {
            let is_a_choice = |arg: &Word| arg.read.starts_with("-Dtest=");
            let kept = original.args.iter().filter(|arg| !is_a_choice(arg));
            again.keep(kept.collect());
            let mut by_class: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for test in &failed {
                by_class.entry(&test.group).or_default().push(&test.name);
            }
            let classes = by_class
                .into_iter()
                .map(|(class, names)| format!("{class}#{}", names.join("+")));
            let chosen = classes.collect::<Vec<_>>().join(",");
            again.add(&format!("-Dtest={chosen}"));
            // The other modules of the project have none of these tests.
            let allows = "-Dsurefire.failIfNoSpecifiedTests=false";
            again.words.push(allows.to_string());
        }
        Tool::GoogleTest => {
            let kept = original.args.iter().collect();
            again.keep(without(kept, &["gtest_filter"], &[]));
            let names = failed
                .iter()
                .map(|test| format!("{}.{}", test.group, test.name));
            let filter = names.collect::<Vec<_>>().join(":");
            again.add(&format!("--gtest_filter={filter}"));
        }
    }
    again.is_quoted.then(|| again.words.join(" "))
}

/// A command that runs tests, parted behind the name of the tool.
struct Original {
    /// `cd backend && RACE=1 go test`, as it is written.
    head: String,
    args: Vec<Word>,
}

impl Original {
    fn usual(tool: Tool) -> Option<Self> {
        let head = match tool {
            Tool::Go => "go test",
            Tool::Gotestsum => "gotestsum",
            Tool::Pytest => "pytest",
            Tool::Unittest => "python3 -m unittest",
            Tool::Django => "python manage.py test",
            Tool::Cargo => "cargo test",
            Tool::Nextest => "cargo nextest run",
            Tool::Vitest => "npx vitest run",
            Tool::Jest => "npx jest",
            Tool::Gradle => "./gradlew",
            Tool::Maven => {
                let line = CommandLine::parse("mvn test".to_string())?;
                return Self::found_in(&line, tool);
            }
            // It is the program itself that is tested, and it does not print its name.
            Tool::GoogleTest => return None,
        };
        Some(Self {
            head: head.to_string(),
            args: Vec::new(),
        })
    }

    fn found_in(line: &CommandLine, tool: Tool) -> Option<Self> {
        let found = |words: &[Word]| {
            let last = last_word_of_the_tool(tool, words)?;
            Some(Self {
                head: line.up_to(words.get(last)?).to_string(),
                args: words.get(last + 1..)?.to_vec(),
            })
        };
        match tool {
            // Whatever comes before it is what builds it.
            Tool::GoogleTest => line.commands().rev().find_map(found),
            _ => line.commands().find_map(found),
        }
    }
}

/// `test` of `go test ./...`, wherever it stands: behind `docker compose exec app` or
/// `uv run` it is the same tool. A script that ends up with the tool is not told from here.
fn last_word_of_the_tool(tool: Tool, words: &[Word]) -> Option<usize> {
    let is = |at: usize, names: &[&str]| {
        words
            .get(at)
            .is_some_and(|word| names.contains(&word.program()))
    };
    let follows = |at: usize, names: &[&str]| is(at, names).then_some(at);
    (0..words.len()).find_map(|at| match tool {
        Tool::Go if is(at, &["go"]) => {
            let has_a_directory = is(at + 1, &["-C"]);
            follows(at + 1 + 2 * usize::from(has_a_directory), &["test"])
        }
        Tool::Gotestsum => follows(at, &["gotestsum"]),
        Tool::Pytest => follows(at, &["pytest", "py.test"]),
        Tool::Unittest if is(at, &["-m"]) => follows(at + 1, &["unittest"]),
        Tool::Unittest | Tool::Django if is(at, &["manage.py", "django", "django-admin"]) => {
            follows(at + 1, &["test"])
        }
        Tool::Cargo | Tool::Nextest if is(at, &["cargo"]) => {
            let toolchain = words.get(at + 1)?.read.starts_with('+');
            let at = at + 1 + usize::from(toolchain);
            match tool {
                Tool::Cargo => follows(at, &["test", "t"]),
                _ => is(at, &["nextest"]).then(|| follows(at + 1, &["run", "r"]))?,
            }
        }
        // Without the word it goes on watching the files.
        Tool::Vitest if is(at, &["vitest"]) => Some(follows(at + 1, &["run"]).unwrap_or(at)),
        Tool::Jest => follows(at, &["jest", "jest.js"]),
        Tool::Gradle => follows(at, &["gradle", "gradlew"]),
        Tool::Maven => follows(at, &["mvn", "mvnw"]),
        Tool::GoogleTest => {
            const RUNNERS: &[&str] = &[
                "ctest", "make", "cmake", "ninja", "meson", "bazel", "bazelisk", "docker", "cd",
                "tee",
            ];
            let is_an_assignment = words.get(at)?.read.contains('=');
            let is_the_program = words[..at].iter().all(|word| word.read.contains('='));
            (is_the_program && !is_an_assignment && !is(at, RUNNERS)).then_some(at)
        }
        _ => None,
    })
}

/// `/shop/tests` where `test_till.TillTest` is in `/shop/tests/test_till.py`. The tests may
/// have been looked for there, which is not to be seen in a shell, and without it Python
/// does not find the module.
fn directory_of_the_modules(results: &Results, failed: &[&Test]) -> Option<String> {
    let directory = failed.iter().find_map(|test| {
        let file = Path::new(&test.place.as_ref()?.file).with_extension("");
        let whole = match test.group.ends_with("._FailedTest") {
            true => test.name.clone(),
            false => test.group.clone(),
        };
        let mut module = PathBuf::from(whole.replace('.', "/"));
        loop {
            if file.is_absolute() && file.ends_with(&module) {
                let above = module.components().count();
                return file.ancestors().nth(above).map(Path::to_path_buf);
            }
            // The last names are those of classes.
            if !module.pop() || module.as_os_str().is_empty() {
                return None;
            }
        }
    })?;
    let is_where_it_runs = results.directory.as_deref() == Some(directory.as_path());
    (!is_where_it_runs).then(|| directory.to_string_lossy().into_owned())
}

struct Again {
    words: Vec<String>,
    shell: ShellKind,
    /// No name was met that cannot be written for the shell.
    is_quoted: bool,
}

impl Again {
    fn keep(&mut self, args: Vec<&Word>) {
        self.words
            .extend(args.into_iter().map(|arg| arg.written.clone()));
    }

    fn add(&mut self, arg: &str) {
        match self.shell.try_quote(arg) {
            Some(quoted) => self.words.push(quoted.into_owned()),
            None => self.is_quoted = false,
        }
    }

    /// Adds what a terminal has shown as the name of a test or of a file, which must not be
    /// taken for an option.
    fn add_name(&mut self, name: &str) {
        self.is_quoted &= !name.starts_with('-');
        self.add(name);
    }

    fn go(&mut self, args: &[Word], failed: &[&Test], packages: Vec<String>) {
        let options = options_in(args, GO_TAKES_A_VALUE);
        self.keep(without(
            options,
            &[],
            &["run", "skip", "bench", "list", "fuzz"],
        ));
        let mut names: Vec<&str> = Vec::new();
        for test in failed {
            // Rows of several tables cannot be named together, but the tests that have them
            // can.
            let name = test.name.split('/').next().unwrap_or_default();
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        // A package that fails as a whole is run as a whole.
        if failed.iter().all(|test| !test.name.is_empty()) {
            self.add("-run");
            self.add(&format!("^({})$", names.join("|")));
        }
        let mut chosen: Vec<String> = Vec::new();
        for package in packages {
            if !chosen.contains(&package) {
                self.add_name(&package);
                chosen.push(package);
            }
        }
    }

    fn unittest(&mut self, args: &[Word], failed: &[&Test]) {
        let discovers = args.iter().any(|arg| arg.read == "discover");
        let mut chosen: Vec<String> = Vec::new();
        for test in failed {
            let name = without_the_row(&test.name);
            let whole = if test.group.ends_with("._FailedTest") {
                // A module that cannot be imported, which is all that is known of its tests.
                name.to_string()
            } else if is_about_no_test(name) {
                test.group.clone()
            } else {
                format!("{}.{name}", test.group)
            };
            if !chosen.contains(&whole) {
                chosen.push(whole);
            }
        }
        match discovers {
            // The names are those of the directory that it looks through.
            true => {
                self.keep(without(args.iter().collect(), &[], &["k"]));
                for name in chosen {
                    self.add("-k");
                    self.add(&name);
                }
            }
            false => {
                self.keep(options_in(args, UNITTEST_TAKES_A_VALUE));
                chosen.iter().for_each(|name| self.add_name(name));
            }
        }
    }

    fn script(&mut self, failed: &[&Test]) {
        let mut files: Vec<&str> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for test in failed {
            if !files.contains(&test.group.as_str()) {
                files.push(&test.group);
            }
            let name = regex::escape(&test.name.replace(" > ", " "));
            if !names.contains(&name) {
                names.push(name);
            }
        }
        files.iter().for_each(|file| self.add_name(file));
        // A file that does not even load has no tests to name.
        if failed.iter().all(|test| !test.name.is_empty()) {
            self.add("-t");
            self.add(&format!("({})", names.join("|")));
        }
    }
}

/// The arguments before `--` and those after it.
fn parted(args: &[Word]) -> (&[Word], &[Word]) {
    match args.iter().position(|arg| arg.read == "--") {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[]),
    }
}

/// The options with their values, and nothing of what the command was run for.
fn options_in<'a>(args: &'a [Word], take_a_value: &[&str]) -> Vec<&'a Word> {
    let mut options = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg.read.starts_with('-') {
            options.push(arg);
            if take_a_value.contains(&arg.read.as_str()) {
                options.extend(args.next());
            }
        }
    }
    options
}

/// Leaves out some options, by their names without dashes: those that stand alone, and those
/// that have a value.
fn without<'a>(args: Vec<&'a Word>, flags: &[&str], with_a_value: &[&str]) -> Vec<&'a Word> {
    let mut kept = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let name = arg.read.trim_start_matches('-');
        let name = name.split('=').next().unwrap_or(name);
        let is_an_option = arg.read.starts_with('-');
        if is_an_option && with_a_value.contains(&name) {
            if !arg.read.contains('=') {
                args.next();
            }
        } else if !is_an_option || !flags.contains(&name) {
            kept.push(arg);
        }
    }
    kept
}

/// `gotestsum` says `till` of `example.com/shop/till`, but not where it is of another module.
fn package_of_a_module(name: &str) -> String {
    let first = name.split('/').next().unwrap_or_default();
    match first.contains('.') {
        true => name.to_string(),
        false => format!("./{name}"),
    }
}

const GO_TAKES_A_VALUE: &[&str] = &[
    "-run",
    "-skip",
    "-bench",
    "-list",
    "-fuzz",
    "-tags",
    "-count",
    "-timeout",
    "-parallel",
    "-p",
    "-cpu",
    "-ldflags",
    "-gcflags",
    "-asmflags",
    "-exec",
    "-mod",
    "-modfile",
    "-coverprofile",
    "-covermode",
    "-coverpkg",
    "-shuffle",
    "-o",
    "-overlay",
    "-pkgdir",
    "-toolexec",
    "-vet",
];

const GOTESTSUM_TAKES_A_VALUE: &[&str] = &[
    "-f",
    "--format",
    "--format-icons",
    "--jsonfile",
    "--jsonfile-timing-events",
    "--junitfile",
    "--junitfile-testcase-classname",
    "--junitfile-testsuite-name",
    "--junitfile-project-name",
    "--no-summary",
    "--hide-summary",
    "--post-run-command",
    "--max-fails",
];

const PYTEST_TAKES_A_VALUE: &[&str] = &[
    "-c",
    "--config-file",
    "--rootdir",
    "-p",
    "-o",
    "--override-ini",
    "-n",
    "--numprocesses",
    "--dist",
    "--maxfail",
    "--tb",
    "--durations",
    "--durations-min",
    "-k",
    "-m",
    "-r",
    "-W",
    "--pythonwarnings",
    "--junitxml",
    "--junit-xml",
    "--junit-prefix",
    "--log-level",
    "--log-cli-level",
    "--log-file",
    "--log-format",
    "--log-date-format",
    "--confcutdir",
    "--basetemp",
    "--ignore",
    "--ignore-glob",
    "--deselect",
    "--import-mode",
    "--color",
    "--capture",
    "--show-capture",
    "--verbosity",
    "--asyncio-mode",
    "--timeout",
    "--reruns",
    "--cov-config",
    "--cov-report",
    "--ds",
    "--dc",
    "--html",
    "--lfnf",
];

const UNITTEST_TAKES_A_VALUE: &[&str] = &[
    "-k",
    "--durations",
    "--settings",
    "--pythonpath",
    "--parallel",
    "--tag",
    "--exclude-tag",
    "--testrunner",
    "--shuffle",
    "-W",
];

const CARGO_TAKES_A_VALUE: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--test",
    "--bin",
    "--bench",
    "--example",
    "-F",
    "--features",
    "--manifest-path",
    "--target",
    "--target-dir",
    "--profile",
    "--config",
    "-j",
    "--jobs",
    "-Z",
    "--color",
    "--message-format",
];

const NEXTEST_TAKES_A_VALUE: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--test",
    "--bin",
    "--bench",
    "--example",
    "-F",
    "--features",
    "--manifest-path",
    "--target",
    "--target-dir",
    "--config",
    "-Z",
    "--color",
    "-P",
    "--profile",
    "--cargo-profile",
    "-j",
    "--test-threads",
    "--build-jobs",
    "--retries",
    "-E",
    "--filter-expr",
    "--filterset",
    "--failure-output",
    "--success-output",
    "--status-level",
    "--max-fail",
    "--partition",
    "--run-ignored",
    "--config-file",
    "--tool-config-file",
];

const SCRIPT_TAKES_A_VALUE: &[&str] = &[
    "-c",
    "--config",
    "-r",
    "--root",
    "--dir",
    "--project",
    "--reporter",
    "--environment",
    "-t",
    "--testNamePattern",
    "--testPathPattern",
    "--testPathPatterns",
    "--maxWorkers",
    "--testTimeout",
    "--env",
    "--rootDir",
    "--coverageDirectory",
    "--reporters",
    "--mode",
];

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use task::SpawnInTerminal;

    use crate::reading::TestOutput;

    use super::*;

    fn again(text: &str, original: Option<&str>) -> Option<String> {
        again_in("/w", text, original)
    }

    fn again_in(directory: &str, text: &str, original: Option<&str>) -> Option<String> {
        let mut output = TestOutput::default();
        output.read(text);
        // As the terminal keeps it.
        let task = original.map(|line| {
            Arc::new(SpawnInTerminal {
                command: Some("/bin/zsh".to_string()),
                args: ["-i", "-c", line].map(str::to_string).to_vec(),
                ..SpawnInTerminal::default()
            })
        });
        let results = Results {
            summary: Arc::new(output.into_report().expect("a run of tests").summed_up()),
            directory: Some(PathBuf::from(directory)),
            again_of: None,
            task,
        };
        line_for(&results, ShellKind::Posix)
    }

    #[track_caller]
    fn check(text: &str, original: &str, expected: &str) {
        assert_eq!(again(text, Some(original)).as_deref(), Some(expected));
    }

    #[test]
    fn only_the_failed_tests_of_go_are_run_again() {
        let text = "--- FAIL: TestWrong (0.00s)\n--- FAIL: TestTable (0.00s)\n    --- FAIL: TestTable/one (0.00s)\n    --- FAIL: TestTable/two (0.00s)\nFAIL\nFAIL\texample.com/shop/till\t0.025s\n--- FAIL: TestShelf (0.00s)\nFAIL\nFAIL\texample.com/shop/shelf\t0.025s\n";
        let chosen =
            "-run '^(TestWrong|TestTable|TestShelf)$' example.com/shop/till example.com/shop/shelf";
        assert_eq!(again(text, None), Some(format!("go test {chosen}")));
        for (original, head) in [
            ("go test ./...", "go test"),
            ("make test", "go test"),
            (r"go test -run \^TestOld\$ -skip=TestSlow ./...", "go test"),
            (
                "/usr/bin/go test -v -race -tags a,b -run ^TestOld$ -count=1 ./till 2>&1 | tee log",
                "/usr/bin/go test -v -race -tags a,b -count=1",
            ),
            ("go -C backend test ./...", "go -C backend test"),
            (
                "cd backend && RACE=1 $HOME/.envs/with-env go test -coverprofile \"$HOME/a b\" ./...",
                "cd backend && RACE=1 $HOME/.envs/with-env go test -coverprofile \"$HOME/a b\"",
            ),
        ] {
            check(text, original, &format!("{head} {chosen}"));
        }
        assert_eq!(again(text, Some("ssh far 'cd a && go test ./...'")), None);
        // One of the packages does not even compile, so there is no test of it to name.
        assert_eq!(
            again(include_str!("samples/go.txt"), None).as_deref(),
            Some("go test example.com/shop/broken example.com/shop/panics example.com/shop/till")
        );
        assert_eq!(again("ok  \texample.com/a\t0.003s\n", None), None);

        let text = "FAIL till.TestWrong (0.00s)\nFAIL example.org/other/shelf.TestShelf (0.00s)\n\nDONE 2 tests, 2 failures in 0.1s\n";
        let chosen = "-run '^(TestWrong|TestShelf)$' ./till example.org/other/shelf";
        assert_eq!(again(text, None), Some(format!("gotestsum -- {chosen}")));
        check(
            text,
            "gotestsum -f short-verbose --junitfile a.xml ./... -- -race ./...",
            &format!("gotestsum -f short-verbose --junitfile a.xml -- -race {chosen}"),
        );
    }

    #[test]
    fn only_the_failed_tests_of_python_are_run_again() {
        let pytest = include_str!("samples/pytest_verbose.txt");
        let chosen = "tests/test_till.py::test_wrong 'tests/test_till.py::test_table[prices1-2]' tests/test_till.py::TestShelf::test_raises tests/test_till.py::test_with_fixture";
        assert_eq!(again(pytest, None), Some(format!("pytest {chosen}")));
        check(
            pytest,
            "docker compose exec app /venv/bin/python -m pytest -v --rootdir . -m 'not slow' tests",
            &format!(
                "docker compose exec app /venv/bin/python -m pytest -v --rootdir . -m 'not slow' {chosen}"
            ),
        );

        let unittest = include_str!("samples/unittest.txt");
        let names = [
            "test_broken",
            "test_till.ShelfTest",
            "test_till.TillTest.test_raises",
            "test_till.TillTest.test_table",
            "test_till.TillTest.test_wrong",
        ];
        let chosen = names.join(" ");
        assert_eq!(
            again(unittest, None),
            Some(format!("python3 -m unittest {chosen}"))
        );
        // The modules are found from the directory that the tests were looked for in.
        assert_eq!(
            again_in("/", unittest, None),
            Some(format!("PYTHONPATH=/w python3 -m unittest {chosen}"))
        );
        let nested = "FAIL: test_shelf (shop.tests.test_shelf.ShelfTest.test_shelf)\n----------------------------------------------------------------------\nTraceback (most recent call last):\n  File \"/a b/shop/tests/test_shelf.py\", line 9, in test_shelf\n    self.fail()\nAssertionError: None\n\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nFAILED (failures=1)\n";
        assert_eq!(
            again_in("/a b/shop", nested, None).as_deref(),
            Some(
                "PYTHONPATH='/a b' python3 -m unittest shop.tests.test_shelf.ShelfTest.test_shelf"
            )
        );
        let django = format!("Found 6 test(s).\n{unittest}");
        assert_eq!(
            again_in("/", &django, None),
            Some(format!("python manage.py test {chosen}"))
        );
        check(
            unittest,
            "python manage.py test --settings a.b --keepdb shop",
            &format!("python manage.py test --settings a.b --keepdb {chosen}"),
        );
        check(
            unittest,
            "python -m unittest discover -s tests -k test_",
            &format!(
                "python -m unittest discover -s tests -k {}",
                names.join(" -k ")
            ),
        );
    }

    #[test]
    fn only_the_failed_tests_of_rust_are_run_again() {
        let cargo = include_str!("samples/cargo.txt");
        let chosen = "--exact till::tests::is_wrong till::tests::panics";
        assert_eq!(again(cargo, None), Some(format!("cargo test -- {chosen}")));
        check(
            cargo,
            "cargo +nightly test -p shop --lib old_name -- --nocapture --exact old",
            &format!("cargo +nightly test -p shop --lib -- --nocapture {chosen}"),
        );
        check(
            include_str!("samples/nextest.txt"),
            "cargo nextest run -p shop -E 'test(old)' old",
            "cargo nextest run -p shop -E 'test(=till::tests::is_wrong)'",
        );
    }

    #[test]
    fn only_the_failed_tests_of_a_script_are_run_again() {
        let chosen = "shelf.test.js till.test.js -t '(till is wrong|till nested throws)'";
        let vitest = include_str!("samples/vitest.txt");
        assert_eq!(
            again(vitest, None),
            Some(format!("npx vitest run {chosen}"))
        );
        check(
            vitest,
            "pnpm exec vitest watch --config a.ts -t old till",
            &format!("pnpm exec vitest run --config a.ts {chosen}"),
        );
        let jest = include_str!("samples/jest.txt");
        check(
            jest,
            "npx jest --watch --runInBand",
            &format!("npx jest --runInBand {chosen}"),
        );
        check(
            jest,
            "npx jest -w 2 --onlyChanged a.test.js",
            &format!("npx jest -w 2 {chosen}"),
        );
        check(jest, "npm test", &format!("npx jest {chosen}"));
    }

    #[test]
    fn only_the_failed_tests_of_a_class_are_run_again() {
        let gradle = include_str!("samples/gradle.txt");
        let chosen = "--tests '*TillTest.throwsIt' --tests '*TillTest.isWrong'";
        assert_eq!(
            again(gradle, None),
            Some(format!("./gradlew test {chosen}"))
        );
        check(
            gradle,
            "./gradlew :till:test --info --tests '*Old'",
            &format!("./gradlew --info :till:test {chosen}"),
        );
        let maven = include_str!("samples/maven.txt");
        let chosen =
            "'-Dtest=shop.TillTest#throwsIt+isWrong' -Dsurefire.failIfNoSpecifiedTests=false";
        assert_eq!(again(maven, None), Some(format!("mvn test {chosen}")));
        check(
            maven,
            "./mvnw -q -pl till verify -Dtest=Old",
            &format!("./mvnw -q -pl till verify {chosen}"),
        );

        let google = include_str!("samples/googletest.txt");
        let chosen = "'--gtest_filter=Till.IsWrong:Till.Throws:Rows/Table.HasRow/1'";
        check(
            google,
            "cmake --build out && LOG=1 ./out/till_test --gtest_filter='Till.*' --gtest_brief",
            &format!("cmake --build out && LOG=1 ./out/till_test --gtest_brief {chosen}"),
        );
        assert_eq!(again(google, None), None);
        assert_eq!(again(google, Some("make test")), None);
    }

    #[test]
    fn a_name_is_never_an_option() {
        let text = "FAIL -exec 0.1s\nFAIL ./runner 0.1s\nFAIL example.com/a 0.1s\n";
        assert_eq!(again(text, None), None);
        let text = "FAILED -p.py - assert 1\n1 failed in 0.1s\n";
        assert_eq!(again(text, None), None);
    }

    /// Whatever a terminal shows is taken for the name of a test, so none of it may be run.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test may block")]
    fn a_name_is_never_a_command_for_the_shell() {
        for name in [
            "test_a[$(echo run)]",
            "test_a[`echo run`]",
            "test_a[it's; echo run]",
            "test_a[\"$HOME\" & echo run]",
            "test_a[\\'; echo run; ']",
            "test_a[a b!$ZED_FILE]",
        ] {
            let text = format!("FAILED tests/test_a.py::{name} - assert 1\n1 failed in 0.1s\n");
            let line = again(&text, Some("pytest tests")).expect("a line");
            let names = line.strip_prefix("pytest ").expect("the tool");
            let output = std::process::Command::new("sh")
                .args(["-c", &format!("printf '%s|' {names}")])
                .output()
                .expect("the shell runs");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("tests/test_a.py::{name}|"),
                "{line}"
            );
        }
    }
}
