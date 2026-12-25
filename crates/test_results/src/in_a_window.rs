use std::process::ExitStatus;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use editor::Editor;
use gpui::{
    App, AppContext as _, Bounds, Entity, Modifiers, Pixels, Point as GpuiPoint, Size, Task,
    TestAppContext, VisualTestContext, Window, px,
};
use language::{Buffer, Point};
use picker::Picker;
use project::{FakeFs, Project, ProjectItem as _, ProjectPath};
use settings::SettingsStore;
use task::SpawnInTerminal;
use terminal::terminal_settings::{AlternateScroll, CursorShape};
use terminal::{Terminal, TerminalBounds, TerminalBuilder};
use terminal_view::TerminalView;
use util::path;
use util::paths::PathStyle;
use util::rel_path::rel_path;
use workspace::{MultiWorkspace, TerminalProvider, Workspace};

use crate::report::Outcome;
use crate::results_picker::ResultsDelegate;
use crate::runs::{READ_AT_MOST_EVERY, TESTS_SERVER_ID, runs_of};
use crate::{ForgetResults, RerunFailed, Show, TestResultsIndicator};

const TILL: &str = "package till\n\nimport \"testing\"\n\nfunc TestWrong(t *testing.T) {\n\tif got := Add(1, 2); got != 4 {\n\t\tt.Errorf(\"got %d, want 4\", got)\n\t}\n}\n\nfunc TestRight(t *testing.T) {\n}\n";

const FAILED: &str = "=== RUN   TestWrong\n    till_test.go:7: got 3, want 4\n--- FAIL: TestWrong (0.00s)\n=== RUN   TestRight\n--- PASS: TestRight (0.00s)\nFAIL\nFAIL\texample.com/shop/till\t0.002s\nFAIL\n";

const PASSED: &str =
    "=== RUN   TestWrong\n--- PASS: TestWrong (0.00s)\nPASS\nok  \texample.com/shop/till\t0.002s\n";

struct Shop {
    workspace: Entity<Workspace>,
    project: Entity<Project>,
    view: Entity<TerminalView>,
}

#[derive(Default, Clone)]
struct Asked(Arc<Mutex<Vec<SpawnInTerminal>>>);

impl TerminalProvider for Asked {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        self.0.lock().expect("the list").push(task);
        Task::ready(Some(Ok(ExitStatus::default())))
    }
}

async fn a_shop(cx: &mut TestAppContext) -> (Shop, VisualTestContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        editor::init(cx);
        crate::init(cx);
        let keys = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-linux.json",
            cx,
        )
        .expect("the shipped keymap loads");
        cx.bind_keys(keys);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shop"),
        serde_json::json!({
            "go.mod": "module example.com/shop\n",
            "till": { "till_test.go": TILL },
            // Another file of the same name, which the package does not name.
            "shelf": { "till_test.go": "package shelf\n\n\n\n\n\n// not this one\n" },
        }),
    )
    .await;
    let project = Project::test(fs, [path!("/shop").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("the window is open");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let view = workspace.update_in(&mut cx, |workspace, window, cx| {
        let terminal = a_terminal(cx);
        let view = cx.new(|cx| {
            TerminalView::new(
                terminal,
                workspace.weak_handle(),
                None,
                workspace.project().downgrade(),
                window,
                cx,
            )
        });
        workspace.add_item_to_center(Box::new(view.clone()), window, cx);
        let workspace_handle = cx.entity();
        let indicator = cx.new(|cx| TestResultsIndicator::new(&workspace_handle, cx));
        workspace.status_bar().update(cx, |status_bar, cx| {
            status_bar.add_left_item(indicator, window, cx)
        });
        view
    });
    cx.run_until_parked();
    (
        Shop {
            workspace,
            project,
            view,
        },
        cx,
    )
}

fn bounds_of(width: Pixels) -> TerminalBounds {
    let size = Size {
        width,
        height: px(200.),
    };
    TerminalBounds::new(
        px(5.),
        px(5.),
        Bounds {
            origin: GpuiPoint::default(),
            size,
        },
    )
}

fn a_terminal(cx: &mut App) -> Entity<Terminal> {
    cx.new(|cx| {
        TerminalBuilder::new_display_only_with_bounds(
            CursorShape::default(),
            AlternateScroll::On,
            None,
            0,
            cx.background_executor(),
            PathStyle::local(),
            bounds_of(px(1200.)),
        )
        .subscribe(cx)
    })
}

impl Shop {
    fn print(&self, text: &str, cx: &mut VisualTestContext) {
        let terminal = self.view.read_with(cx, |view, _| view.terminal().clone());
        self.print_in(&terminal, text, cx);
    }

    fn print_in(&self, terminal: &Entity<Terminal>, text: &str, cx: &mut VisualTestContext) {
        terminal.update(cx, |terminal, cx| {
            // The last line is held back until something follows it, as a prompt does.
            terminal.write_output(format!("{text}$ ").as_bytes(), cx);
        });
        // The pause grows with the time that a read takes, which is real time.
        cx.executor().advance_clock(READ_AT_MOST_EVERY * 40);
        cx.run_until_parked();
    }

    async fn open(&self, path: &str, cx: &mut VisualTestContext) -> Entity<Buffer> {
        let worktree_id = self.project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("the worktree");
            worktree.read(cx).id()
        });
        let path = ProjectPath {
            worktree_id,
            path: rel_path(path).into(),
        };
        let opened = self
            .project
            .update(cx, |project, cx| project.open_buffer(path, cx));
        let buffer = opened.await.expect("the file opens");
        cx.run_until_parked();
        buffer
    }

    /// Puts another terminal into the same tab, as a task does that is run again.
    fn take(&self, terminal: Entity<Terminal>, cx: &mut VisualTestContext) {
        self.view.update_in(cx, |view, window, cx| {
            view.set_terminal(terminal, window, cx);
        });
        cx.run_until_parked();
    }

    fn outcomes(&self, cx: &mut VisualTestContext) -> Vec<(String, Outcome)> {
        let runs = cx.update(|_, cx| runs_of(&self.workspace, cx));
        runs.read_with(cx, |runs, _| {
            let latest = runs.latest();
            let tests = latest.iter().flat_map(|results| results.summary.tests());
            tests
                .map(|test| (test.name.clone(), test.outcome))
                .collect()
        })
    }

    /// The files with marks of failed tests, and how many there are in each.
    fn marked(&self, cx: &mut VisualTestContext) -> Vec<(String, usize)> {
        self.project.read_with(cx, |project, cx| {
            project
                .diagnostic_summaries(true, cx)
                .filter(|(_, server, _)| *server == TESTS_SERVER_ID)
                .map(|(path, _, summary)| {
                    (path.path.as_unix_str().to_string(), summary.error_count)
                })
                .filter(|(_, count)| *count > 0)
                .collect()
        })
    }

    fn list(&self, cx: &VisualTestContext) -> Option<Entity<Picker<ResultsDelegate>>> {
        self.workspace
            .read_with(cx, |workspace, cx| workspace.active_modal(cx))
    }

    fn cursor(&self, cx: &mut VisualTestContext) -> Option<(String, u32)> {
        self.workspace.update(cx, |workspace, cx| {
            let editor = workspace.active_item_as::<Editor>(cx)?;
            editor.update(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).as_singleton()?;
                let path = buffer.read(cx).project_path(cx)?;
                let snapshot = editor.display_snapshot(cx);
                let row = editor
                    .selections
                    .newest::<language::Point>(&snapshot)
                    .head()
                    .row;
                Some((path.path.as_unix_str().to_string(), row + 1))
            })
        })
    }
}

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

#[gpui::test]
async fn a_failed_test_is_counted_marked_and_gone_to(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    draw(cx);
    assert!(cx.debug_bounds("test-results-indicator").is_none());

    shop.print(FAILED, cx);
    assert_eq!(
        shop.outcomes(cx),
        [
            ("TestWrong".to_string(), Outcome::Failed),
            ("TestRight".to_string(), Outcome::Passed)
        ]
    );
    assert_eq!(shop.marked(cx), [("till/till_test.go".to_string(), 1)]);

    // A click on the numbers of the status bar opens the list, and Enter goes to the line.
    draw(cx);
    let numbers = cx
        .debug_bounds("test-results-indicator")
        .expect("the numbers are in the status bar");
    cx.simulate_click(numbers.center(), Modifiers::none());
    cx.run_until_parked();
    let list = shop.list(cx).expect("the list is open");
    draw(cx);
    let failed = cx.debug_bounds("TEST-RESULT TestWrong").expect("a row");
    let passed = cx.debug_bounds("TEST-RESULT TestRight").expect("a row");
    assert!(failed.bottom() <= passed.top(), "what failed is first");
    let shown = |cx: &VisualTestContext| {
        list.read_with(cx, |picker, cx| {
            let (buffer, row) = picker.delegate.shown().expect("an output");
            (buffer.entity_id(), buffer.read(cx).text(), row)
        })
    };
    let (buffer, text, row) = shown(cx);
    assert_eq!((text.as_str(), row), ("till_test.go:7: got 3, want 4", 0));
    // The run goes on, and what is being read stays as it is.
    let more = "\n--- PASS: TestOther (0.00s)\nPASS\nok  \texample.com/shop/other\t0.002s\n";
    shop.print(more, cx);
    assert_eq!(shop.outcomes(cx).len(), 3);
    assert_eq!(shown(cx), (buffer, text, row));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(shop.list(cx).is_none());
    assert_eq!(shop.cursor(cx), Some(("till/till_test.go".to_string(), 7)));

    // The same test passes in the next run, and nothing is wrong with the line anymore.
    shop.print(PASSED, cx);
    assert_eq!(
        shop.outcomes(cx),
        [("TestWrong".to_string(), Outcome::Passed)]
    );
    assert_eq!(shop.marked(cx), []);
}

/// The lines that are marked in a file, as the reader counts them, and what is said there.
fn marks_in(buffer: &Entity<Buffer>, cx: &mut VisualTestContext) -> Vec<(u32, String)> {
    buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let range = Point::zero()..snapshot.max_point();
        snapshot
            .diagnostics_in_range::<_, Point>(range, false)
            .map(|mark| {
                (
                    mark.range.start.row + 1,
                    mark.diagnostic.message.to_string(),
                )
            })
            .collect()
    })
}

#[gpui::test]
async fn a_mark_moves_with_the_line_it_stands_on(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    // The file is edited while its tests run, and what they say is of the file as it was.
    let buffer = shop.open("till/till_test.go", cx).await;
    let above = |lines: &str, cx: &mut VisualTestContext| {
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::zero()..Point::zero(), lines)], None, cx);
        });
        cx.run_until_parked();
    };
    above("// one\n", cx);
    shop.print(FAILED, cx);
    let wrong = "got 3, want 4".to_string();
    assert_eq!(marks_in(&buffer, cx), [(8, wrong.clone())]);

    // Another test of the file fails later. The first mark has moved, and stays there.
    above("// two\n// three\n", cx);
    assert_eq!(marks_in(&buffer, cx), [(10, wrong)]);
    shop.print("$ go test -v -run TestRight ./till\n=== RUN   TestRight\n    till_test.go:12: not right\n--- FAIL: TestRight (0.00s)\nFAIL\nFAIL\texample.com/shop/till\t0.002s\n", cx);
    assert_eq!(
        marks_in(&buffer, cx),
        [(15, "not right".to_string())],
        "only what the last run in this terminal says is marked"
    );
}

#[gpui::test]
async fn the_marks_of_two_terminals_stand_side_by_side(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let buffer = shop.open("till/till_test.go", cx).await;
    shop.print(FAILED, cx);
    buffer.update(cx, |buffer, cx| {
        buffer.edit(
            [(Point::zero()..Point::zero(), "// one\n// two\n")],
            None,
            cx,
        );
    });
    cx.run_until_parked();
    let wrong = (9, "got 3, want 4".to_string());
    assert_eq!(marks_in(&buffer, cx), std::slice::from_ref(&wrong));

    // The tab takes the terminal of the next run, and the one before it is gone.
    let next = cx.update(|_, cx| a_terminal(cx));
    shop.take(next, cx);
    shop.print("=== RUN   TestRight\n    till_test.go:12: not right\n--- FAIL: TestRight (0.00s)\nFAIL\nFAIL\texample.com/shop/till\t0.002s\n", cx);
    assert_eq!(
        marks_in(&buffer, cx),
        [wrong, (14, "not right".to_string())]
    );

    // The test that failed first passes now.
    let next = cx.update(|_, cx| a_terminal(cx));
    shop.take(next, cx);
    shop.print(PASSED, cx);
    assert_eq!(marks_in(&buffer, cx), [(14, "not right".to_string())]);

    cx.dispatch_action(ForgetResults);
    cx.run_until_parked();
    assert_eq!(marks_in(&buffer, cx), []);
    assert_eq!(shop.outcomes(cx), []);

    // The terminal still shows them, which does not bring them back. The next run does.
    shop.print("ls\ntill\n", cx);
    assert_eq!(shop.outcomes(cx), []);
    shop.print(&format!("go test -v ./till\n{PASSED}"), cx);
    assert_eq!(
        shop.outcomes(cx),
        [("TestWrong".to_string(), Outcome::Passed)],
        "even if it ends as the one that was forgotten"
    );
}

#[gpui::test]
async fn the_run_that_began_last_is_the_one_that_is_shown(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let passed = [("TestWrong".to_string(), Outcome::Passed)];
    let first = shop.view.read_with(cx, |view, _| view.terminal().clone());
    shop.print(PASSED, cx);
    let second = cx.update(|_, cx| a_terminal(cx));
    shop.take(second, cx);
    shop.print(FAILED, cx);
    assert_eq!(shop.outcomes(cx).len(), 2);
    // The first terminal is cleared, and the tests are run there once more.
    const CLEAR: &str = "\u{1b}[H\u{1b}[2J\u{1b}[3J";
    let again = format!("{CLEAR}$ go test -v ./till\n{PASSED}");
    shop.print_in(&first, &again, cx);
    assert_eq!(shop.outcomes(cx), passed);

    // Some tools begin with the same line each time.
    let start =
        "============================= test session starts ==============================\n";
    let failed = "FAILED a.py::test_a - assert 1\n1 failed in 0.1s\n";
    shop.print_in(&first, &format!("{CLEAR}{start}{failed}"), cx);
    shop.print(&format!("{CLEAR}{PASSED}"), cx);
    assert_eq!(shop.outcomes(cx), passed);
    shop.print_in(&first, &format!("{CLEAR}{start}3 passed in 0.1s\n"), cx);
    assert_eq!(shop.outcomes(cx), []);
}

/// Another width wraps the lines anew, which moves all rows, but it is the same run.
#[gpui::test]
async fn a_terminal_that_is_resized_has_not_run_anything(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let first = shop.view.read_with(cx, |view, _| view.terminal().clone());
    let long = "a long line of a log, ".repeat(20);
    let before: String = (0..600).map(|line| format!("{line} {long}\n")).collect();
    let after = format!("{long}\n").repeat(60);
    shop.print(&format!("{before}{FAILED}{after}"), cx);
    let second = cx.update(|_, cx| a_terminal(cx));
    shop.take(second, cx);
    shop.print(PASSED, cx);
    let passed = [("TestWrong".to_string(), Outcome::Passed)];
    assert_eq!(shop.outcomes(cx), passed);

    first.update_in(cx, |terminal, window, cx| {
        terminal.set_size(bounds_of(px(400.)));
        terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
    });
    shop.print_in(&first, "ls\n", cx);
    assert_eq!(shop.outcomes(cx), passed, "the other one is still the last");
}

#[gpui::test]
async fn what_a_terminal_said_last_is_read_when_it_closes(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let terminal = shop.view.read_with(cx, |view, _| view.terminal().clone());
    terminal.update(cx, |terminal, cx| {
        terminal.write_output(format!("{FAILED}$ ").as_bytes(), cx);
    });
    drop(terminal);
    // Before the pause is over.
    let next = cx.update(|_, cx| a_terminal(cx));
    shop.take(next, cx);
    assert_eq!(
        shop.outcomes(cx),
        [
            ("TestWrong".to_string(), Outcome::Failed),
            ("TestRight".to_string(), Outcome::Passed)
        ]
    );
}

#[gpui::test]
async fn a_long_list_is_scrolled_to_both_ends(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let tests: String = (0..200)
        .map(|test| format!("=== RUN   Test{test:03}\n--- PASS: Test{test:03} (0.00s)\n"))
        .collect();
    shop.print(
        &format!("{tests}PASS\nok  \texample.com/shop/till\t0.002s\n"),
        cx,
    );
    cx.dispatch_action(Show);
    cx.run_until_parked();
    draw(cx);
    let first = cx
        .debug_bounds("TEST-RESULT Test000")
        .expect("the first row");
    assert!(cx.debug_bounds("TEST-RESULT Test199").is_none());
    let wheel = |delta: f32, cx: &mut VisualTestContext| {
        for _ in 0..5 {
            cx.simulate_event(gpui::ScrollEvent {
                position: first.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                ..Default::default()
            });
            draw(cx);
        }
    };
    wheel(-3000., cx);
    let footer = cx.debug_bounds("TEST-RESULTS-FOOTER").expect("a footer");
    let last = cx
        .debug_bounds("TEST-RESULT Test199")
        .expect("the last row");
    assert!(
        last.bottom() <= footer.top(),
        "{last:?} is above {footer:?}"
    );
    wheel(3000., cx);
    let back = cx
        .debug_bounds("TEST-RESULT Test000")
        .expect("the first row");
    assert_eq!(back.top(), first.top());
}

/// The name of a test may look like a variable of a task.
#[gpui::test]
async fn a_failed_test_is_run_again_whatever_its_name_is(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let asked = Asked::default();
    shop.workspace.update(cx, |workspace, _| {
        workspace.set_terminal_provider(asked.clone())
    });
    shop.print(
        "FAILED tests/test_a.py::test_a[$ZED_FILE] - assert 1\n1 failed in 0.1s\n",
        cx,
    );
    cx.dispatch_action(RerunFailed);
    cx.run_until_parked();
    let asked = asked.0.lock().expect("the list");
    let lines: Vec<_> = asked.iter().map(|task| task.command.as_deref()).collect();
    assert_eq!(lines, [Some("pytest 'tests/test_a.py::test_a[$ZED_FILE]'")]);
}

#[gpui::test]
async fn the_failed_tests_are_run_again(cx: &mut TestAppContext) {
    let (shop, mut cx) = a_shop(cx).await;
    let cx = &mut cx;
    let asked = Asked::default();
    shop.workspace.update(cx, |workspace, _| {
        workspace.set_terminal_provider(asked.clone())
    });
    // Nothing has failed yet, so nothing is run.
    cx.dispatch_action(RerunFailed);
    cx.run_until_parked();
    assert!(asked.0.lock().expect("the list").is_empty());

    shop.print(FAILED, cx);
    cx.dispatch_action(Show);
    cx.run_until_parked();
    draw(cx);
    let footer = cx.debug_bounds("TEST-RESULTS-FOOTER").expect("a footer");
    let button = cx
        .debug_bounds("BUTTON-Rerun Failed")
        .unwrap_or_else(|| panic!("a button in {footer:?}"));
    assert!(button.right() <= footer.right() && button.left() > footer.center().x);
    cx.simulate_click(button.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(shop.list(cx).is_none());
    // Another test fails, and what runs it again is another task in the same tab.
    shop.print(
        "\n--- FAIL: TestNext (0.00s)\nFAIL\nFAIL\texample.com/shop/next\t0.002s\n",
        cx,
    );
    cx.dispatch_action(RerunFailed);
    cx.run_until_parked();
    let asked = asked.0.lock().expect("the list");
    let [task, next] = asked.as_slice() else {
        panic!("two tasks are run, got {asked:?}");
    };
    assert_ne!(task.id, next.id);
    let template = |task: &SpawnInTerminal| {
        let template = task.id.0.rsplit_once('_').map(|(template, _)| template);
        template.map(str::to_string)
    };
    assert_eq!(template(task), template(next));
    assert_eq!(task.full_label, next.full_label);
    assert_eq!(
        task.command.as_deref(),
        Some("go test -run '^(TestWrong)$' example.com/shop/till")
    );
    assert!(task.args.is_empty());
}
