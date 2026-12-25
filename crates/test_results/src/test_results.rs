mod again;
mod command_line;
mod coverage;
mod coverage_marks;
mod coverage_picker;
mod places;
mod reading;
mod report;
mod results_picker;
mod runs;
mod status_item;
mod tail;

#[cfg(test)]
mod in_a_window;

use gpui::{App, actions};
use terminal_view::TerminalView;
use workspace::Workspace;

pub use status_item::TestResultsIndicator;

actions!(
    test_results,
    [
        /// Lists the tests of the last run in a terminal, those that failed first, with what
        /// each of them printed.
        Show,
        /// Runs those tests again that failed in the last run.
        RerunFailed,
        /// Runs the tests of the last run once more, all of them, and marks beside the code
        /// which lines they have run and which they have not.
        RunWithCoverage,
        /// Lists the files that the tests have covered, those with the most left first.
        ShowCoverage,
        /// Clears the results of all runs so far, and their marks in the code.
        ForgetResults,
    ]
);

/// Finds the runs of tests in the terminals of a window, however they were started, and
/// marks the lines that the failed ones stopped at.
pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(results_picker::show);
        workspace.register_action(again::rerun_failed);
        workspace.register_action(again::run_with_coverage);
        workspace.register_action(coverage_picker::show);
        workspace.register_action(|_, _: &ForgetResults, _, cx| {
            let runs = runs::runs_of(&cx.entity(), cx);
            runs.update(cx, |runs, cx| runs.forget_the_results(cx));
        });
    })
    .detach();
    cx.observe_new(|view: &mut TerminalView, _, cx| runs::follow_the_terminal_of(view, cx))
        .detach();
    coverage_marks::init(cx);
}
