use gpui::{App, Context, Empty, Entity, IntoElement, Render, Subscription, Window};
use ui::{ButtonLike, Tooltip, prelude::*};
use workspace::{HideStatusItem, StatusItemView, Workspace, item::ItemHandle};

use crate::report::Counts;
use crate::runs::{TestRuns, runs_of};
use crate::{Show, ShowCoverage};

/// How many tests of the last run failed and passed, in the status bar. A click lists them.
pub struct TestResultsIndicator {
    runs: Entity<TestRuns>,
    _observation: Subscription,
}

impl TestResultsIndicator {
    pub fn new(workspace: &Entity<Workspace>, cx: &mut Context<Self>) -> Self {
        let runs = runs_of(workspace, cx);
        Self {
            _observation: cx.observe(&runs, |_, _, cx| cx.notify()),
            runs,
        }
    }
}

/// `1 failed · 12 passed`.
pub(crate) fn in_words(counts: Counts) -> String {
    let groups = match counts.groups {
        1 => "1 package passed".to_string(),
        groups => format!("{groups} packages passed"),
    };
    let told = [
        (counts.failed, format!("{} failed", counts.failed)),
        (counts.running, format!("{} running", counts.running)),
        (counts.passed, format!("{} passed", counts.passed)),
        (counts.groups, groups),
        (counts.skipped, format!("{} skipped", counts.skipped)),
    ];
    let told = told.into_iter().filter(|(number, _)| *number > 0);
    let told: Vec<String> = told.map(|(_, words)| words).collect();
    told.join(" · ")
}

/// What matters most of it, as short as the status bar has room for.
fn in_short(counts: Counts, is_running: bool) -> String {
    let only = |failed, running, passed| Counts {
        failed,
        running,
        passed,
        ..Counts::default()
    };
    in_words(match counts {
        _ if is_running && counts.failed + counts.passed > 0 => {
            only(counts.failed, 0, counts.passed)
        }
        _ if is_running => return "Tests are running".to_string(),
        _ if counts.failed > 0 => only(counts.failed, 0, 0),
        _ if counts.passed > 0 => only(0, 0, counts.passed),
        _ => counts,
    })
}

impl Render for TestResultsIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let runs = self.runs.read(cx);
        let covered = runs.coverage().map(|coverage| {
            let files = coverage.files.len();
            ButtonLike::new("coverage")
                .child(
                    Label::new(format!("{}% covered", coverage.percent())).size(LabelSize::Small),
                )
                .tooltip(move |_, cx| {
                    let told = match files {
                        1 => "What the tests have run of 1 file".to_string(),
                        files => format!("What the tests have run of {files} files"),
                    };
                    Tooltip::with_meta("Coverage", Some(&ShowCoverage), told, cx)
                })
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(ShowCoverage), cx);
                })
        });
        let Some(results) = runs.latest() else {
            return Empty.into_any_element();
        };
        let is_running = results.is_running();
        let counts = results.summary.counts;
        let color = match counts.failed {
            0 if is_running => Color::Muted,
            0 => Color::Success,
            _ => Color::Error,
        };
        let button = ButtonLike::new("test-results")
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::ListTodo)
                            .size(IconSize::Small)
                            .color(color),
                    )
                    .child(Label::new(in_short(counts, is_running)).size(LabelSize::Small)),
            )
            .tooltip(move |_, cx| {
                Tooltip::with_meta("Results of the Tests", Some(&Show), in_words(counts), cx)
            })
            .on_click(|_, window, cx| window.dispatch_action(Box::new(Show), cx));
        h_flex()
            .gap_1()
            .child(
                div()
                    .debug_selector(|| "test-results-indicator".to_string())
                    .child(button),
            )
            .children(covered.map(|covered| {
                div()
                    .debug_selector(|| "coverage-indicator".to_string())
                    .child(covered)
            }))
            .into_any_element()
    }
}

impl StatusItemView for TestResultsIndicator {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_are_told_in_words() {
        let counts = Counts {
            failed: 1,
            passed: 12,
            ..Counts::default()
        };
        assert_eq!(in_words(counts), "1 failed · 12 passed");
        assert_eq!(in_short(counts, false), "1 failed");
        assert_eq!(in_short(counts, true), "1 failed · 12 passed");
        let counts = Counts {
            groups: 3,
            skipped: 2,
            ..Counts::default()
        };
        assert_eq!(in_words(counts), "3 packages passed · 2 skipped");
        assert_eq!(in_short(counts, true), "Tests are running");
    }
}
