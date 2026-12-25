use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use editor::Editor;
use gpui::{
    AnyElement, App, AppContext as _, Context, DismissEvent, Entity, Subscription, Task,
    WeakEntity, Window,
};
use language::{Buffer, HighlightedTextBuilder, Point, TextBufferSnapshot};
use picker::{MatchLocation, Picker, PickerDelegate, PreviewUpdate};
use project::Project;
use task::ShellKind;
use ui::{ListItem, ListItemSpacing, cyberpunk, prelude::*};
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::notifications::{DetachAndPromptErr as _, NotificationId};
use workspace::{OpenOptions, Workspace};

use crate::again;
use crate::places::{Places, Wanted};
use crate::report::{Outcome, Test, Tool};
use crate::runs::{Results, TestRuns, marked_row, runs_of};

use crate::status_item::in_words;
use crate::{ForgetResults, RerunFailed, RunWithCoverage, Show};

pub(crate) fn show(
    workspace: &mut Workspace,
    _: &Show,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let runs = runs_of(&cx.entity(), cx);
    let Some(results) = runs.read(cx).latest().cloned() else {
        tell::<Show>(workspace, NOTHING_WAS_RUN, cx);
        return;
    };
    let project = workspace.project().clone();
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        let observation = cx.observe_in(
            &runs,
            window,
            |picker: &mut Picker<ResultsDelegate>, runs, window, cx| {
                match runs.read(cx).latest().cloned() {
                    Some(results) => picker.delegate.take_in(results, cx),
                    None => cx.emit(DismissEvent),
                }
                picker.refresh(window, cx);
            },
        );
        let delegate = ResultsDelegate {
            workspace: workspace_handle,
            project: project.clone(),
            runs,
            results,
            matches: Vec::new(),
            query: String::new(),
            selected: 0,
            output: None,
            _observation: observation,
        };
        let preview = picker_preview::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx)
            .show_scrollbar(true)
            .reopenable(false, cx)
    });
}

pub(crate) const NOTHING_WAS_RUN: &str =
    "No tests have been run in the terminals of this window yet";

/// Says why an action does nothing.
pub(crate) fn tell<Action: 'static>(
    workspace: &mut Workspace,
    text: &'static str,
    cx: &mut Context<Workspace>,
) {
    workspace.show_notification(NotificationId::unique::<Action>(), cx, |cx| {
        cx.new(|cx| MessageNotification::new(text, cx))
    });
}

pub(crate) struct ResultsDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    runs: Entity<TestRuns>,
    results: Results,
    matches: Vec<usize>,
    query: String,
    selected: usize,
    /// What the chosen test printed, and the row of it that says what went wrong.
    output: Option<(Entity<Buffer>, u32)>,
    _observation: Subscription,
}

impl ResultsDelegate {
    #[cfg(test)]
    pub(crate) fn shown(&self) -> Option<(&Entity<Buffer>, u32)> {
        self.output.as_ref().map(|(buffer, row)| (buffer, *row))
    }

    fn chosen(&self) -> Option<&Test> {
        self.results.summary.test(*self.matches.get(self.selected)?)
    }

    fn take_in(&mut self, results: Results, cx: &mut Context<Picker<Self>>) {
        let chosen = self
            .chosen()
            .map(|test| (test.group.clone(), test.name.clone()));
        self.results = results;
        self.find();
        if let Some((group, name)) = chosen {
            // `go test` names the package only when all its tests have ended.
            let is_chosen =
                |test: &Test| test.name == name && (test.group == group || group.is_empty());
            let summary = &self.results.summary;
            self.selected = self
                .matches
                .iter()
                .position(|at| summary.test(*at).is_some_and(is_chosen))
                .unwrap_or_default();
        }
        self.show_the_output(cx);
    }

    fn find(&mut self) {
        let query = self.query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let is_meant = |test: &Test| {
            let text = format!("{} {} {}", test.name, test.group, test.message).to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        let tests = self.results.summary.tests().enumerate();
        self.matches = tests
            .filter(|(_, test)| is_meant(test))
            .map(|(at, _)| at)
            .collect();
        self.selected = 0;
    }

    fn show_the_output(&mut self, cx: &mut Context<Picker<Self>>) {
        let printed = self.chosen().and_then(printed_by);
        self.output = printed.map(|(text, row)| {
            // The same text in another buffer would be shown from its beginning again, and a
            // run that goes on brings the same results again and again.
            let shown = self.output.take().map(|(buffer, _)| buffer);
            let shown = shown.filter(|buffer| buffer.read(cx).text() == text);
            let buffer = shown.unwrap_or_else(|| cx.new(|cx| Buffer::local(text, cx)));
            (buffer, row)
        });
    }

    /// Where the function of a test is, for one that has no line to go to.
    fn declared(&self, test: &Test, cx: &App) -> Option<(PathBuf, u32)> {
        let tool = self.results.summary.report.tool;
        let (language, separator) = match tool {
            Tool::Go | Tool::Gotestsum => ("go", "/"),
            Tool::Pytest => ("python", "::"),
            Tool::Unittest | Tool::Django => ("python", "."),
            Tool::Cargo | Tool::Nextest => ("rust", "::"),
            Tool::Gradle | Tool::Maven => ("java", "."),
            Tool::Vitest | Tool::Jest | Tool::GoogleTest => return None,
        };
        let name = match tool {
            // What stands behind the first slash is a row of a table.
            Tool::Go | Tool::Gotestsum => test.name.split(separator).next()?,
            _ => test.name.rsplit(separator).next()?,
        };
        let name = name.split(['[', ' ']).next()?;
        let index = symbol_index::of_project(&self.project, cx)?;
        let (path, declared) = index.read(cx).where_declared(language, name)?;
        Some((path, declared.line))
    }
}

/// The output of a test without the indentation that all of it has, with the row that tells
/// what went wrong.
fn printed_by(test: &Test) -> Option<(String, u32)> {
    let mut lines: Vec<String> = match test.output.is_empty() {
        true => vec![test.message.clone()],
        false => test.output.clone(),
    };
    if let Some((left_out, after)) = test.left_out {
        let told = format!("… {left_out} lines are left out …");
        lines.insert(after.min(lines.len()), told);
    }
    let is_blank = |line: &String| line.trim().is_empty();
    let first = lines.iter().position(|line| !is_blank(line))?;
    let last = lines.iter().rposition(|line| !is_blank(line))?;
    let lines = lines.get(first..=last)?;
    let indentation = lines
        .iter()
        .filter(|line| !is_blank(line) && !line.starts_with('…'))
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or_default();
    let place = test.place.as_ref().map(|place| {
        let name = place.file.rsplit(['/', '\\']).next().unwrap_or_default();
        format!("{name}:{}", place.line)
    });
    let says = |line: &str| !test.message.is_empty() && line.contains(&test.message);
    let is_placed = |line: &str| place.as_ref().is_some_and(|place| line.contains(place));
    let row_where = |is_it: &dyn Fn(&str) -> bool| lines.iter().position(|line| is_it(line));
    let row = row_where(&|line| says(line) && is_placed(line))
        .or_else(|| row_where(&says))
        .or_else(|| row_where(&is_placed))
        .unwrap_or_default();
    let text: Vec<&str> = lines
        .iter()
        .map(|line| match line.starts_with('…') {
            true => line.as_str(),
            false => line.get(indentation..).unwrap_or(line).trim_end(),
        })
        .collect();
    Some((text.join("\n"), row as u32))
}

fn time_of(test: &Test) -> Option<String> {
    let took = test.took?;
    match took.as_millis() {
        0 => None,
        milliseconds if milliseconds < 1000 => Some(format!("{milliseconds} ms")),
        _ => Some(format!("{:.1} s", took.as_secs_f64())),
    }
}

/// Goes to a row of a file, whether it is open or not.
pub(crate) fn go_to(
    workspace: WeakEntity<Workspace>,
    path: PathBuf,
    row_in: impl FnOnce(&Buffer, &App) -> u32 + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    window.spawn(cx, async move |cx| {
        let options = OpenOptions {
            focus: Some(true),
            ..OpenOptions::default()
        };
        let opening = workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(path, options, window, cx)
        })?;
        let item = opening.await?;
        if let Some(editor) = item.downcast::<Editor>() {
            editor.update_in(cx, |editor, window, cx| {
                let buffer = editor.buffer().read(cx);
                let row = buffer
                    .as_singleton()
                    .map(|buffer| row_in(buffer.read(cx), cx));
                let row = row.unwrap_or_default();
                let snapshot = buffer.snapshot(cx);

                let start = snapshot.clip_point(Point::new(row, 0), language::Bias::Left);
                editor.go_to_singleton_buffer_point(start, window, cx);
            })?;
        }
        Ok(())
    })
}

impl PickerDelegate for ResultsDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "test results"
    }

    fn shows_preview_at_first() -> bool {
        true
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, at: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected = at;
        self.show_the_output(cx);
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Find a test by its name or by what it says…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        let has_names = self.results.summary.tests().len() > 0;
        Some(match has_names {
            true => "No test of that name".into(),
            false => "The tests have passed, but were not named".into(),
        })
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if self.query != query || self.matches.is_empty() {
            self.query = query;
            self.find();
        }
        self.show_the_output(cx);
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(test) = self.chosen() else {
            return;
        };
        let results = &self.results;
        let wanted = Wanted::of(&results.summary.report, test, results.directory.as_deref());
        let line = test.place.as_ref().map_or(1, |place| place.line);
        let name = match test.name.as_str() {
            "" => test.group.clone(),
            name => name.to_string(),
        };
        let declared = self.declared(test, cx);
        let places = Places::of(self.project.read(cx), cx);
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let stopped = cx.background_spawn(async move {
                let wanted = wanted?;
                let mut found = places.find(HashSet::from([wanted.clone()])).await;
                Some((found.remove(&wanted)?, line))
            });
            let Some((path, line)) = stopped.await.or(declared) else {
                anyhow::bail!("The line of {name} was not found in this project");
            };
            // The file may have been edited since.
            let row_in = move |buffer: &Buffer, _: &App| {
                marked_row(buffer, &name).unwrap_or(line.saturating_sub(1))
            };
            cx.update(|window, cx| go_to(workspace, path, row_in, window, cx))?
                .await
        })
        .detach_and_prompt_err("Failed to go to the test", window, cx, |error, _, _| {
            Some(error.to_string())
        });
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        let test = self.chosen()?;
        let Some((buffer, row)) = &self.output else {
            let mut message = HighlightedTextBuilder::default();
            message.push_plain(match test.left_out {
                Some(_) => "What this test has printed was not kept",
                None => "This test has printed nothing",
            });
            return Some(PreviewUpdate::message(message.build()));
        };
        let snapshot: TextBufferSnapshot = buffer.read(cx).text_snapshot();
        let start = Point::new(*row, 0);
        let end = Point::new(*row, snapshot.line_len(*row));
        let offset = snapshot.point_to_offset(start);
        let location = MatchLocation {
            anchor_range: snapshot.anchor_before(start)..snapshot.anchor_after(end),
            range: offset..offset,
        };
        Some(PreviewUpdate::from_buffer(buffer.clone(), location))
    }

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let test = self.results.summary.test(*self.matches.get(at)?)?;
        let (icon, color) = match test.outcome {
            Outcome::Failed => (IconName::XCircle, Color::Error),
            Outcome::Running => (IconName::ArrowCircle, Color::Muted),
            Outcome::Skipped => (IconName::Dash, Color::Muted),
            Outcome::Passed => (IconName::Check, Color::Success),
        };
        let (name, beside) = match (test.name.as_str(), test.outcome) {
            ("", _) => (test.group.as_str(), test.message.as_str()),
            (name, Outcome::Failed) if !test.message.is_empty() => (name, test.message.as_str()),
            (name, _) => (name, test.group.as_str()),
        };
        let selector = format!("TEST-RESULT {name}");
        Some(
            ListItem::new(at)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    h_flex()
                        .debug_selector(move || selector)
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .max_w_3_4()
                                .child(Label::new(name.to_string()).truncate()),
                        )
                        .child(
                            div().min_w_0().flex_1().child(
                                Label::new(beside.to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                        ),
                )
                .end_slot::<Label>(
                    time_of(test)
                        .map(|time| Label::new(time).size(LabelSize::Small).color(Color::Muted)),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let task = self.results.task.as_ref();
        let rerun_all = task.map(|task| {
            let task_id = task.id.0.clone();
            Button::new("rerun-all-tests", "Rerun All")
                .style(cyberpunk::Rank::Neutral.style())
                .on_click(cx.listener(move |_, _, window, cx| {
                    let rerun = zed_actions::Rerun {
                        task_id: Some(task_id.clone()),
                        allow_concurrent_runs: Some(true),
                        use_new_terminal: Some(false),
                        reevaluate_context: false,
                    };
                    cx.emit(DismissEvent);
                    window.dispatch_action(Box::new(rerun), cx);
                }))
        });
        let forget = Button::new("forget-test-results", "Forget")
            .style(cyberpunk::Rank::Quiet.style())
            .tooltip(|_, cx| {
                ui::Tooltip::for_action(
                    "Clear the Results and Their Marks in the Code",
                    &ForgetResults,
                    cx,
                )
            })
            .on_click(cx.listener(|picker, _, _, cx| {
                let runs = picker.delegate.runs.clone();
                cx.emit(DismissEvent);
                runs.update(cx, |runs, cx| runs.forget_the_results(cx));
            }));
        let can_be_covered = again::can_be_covered(&self.results, self.project.read(cx));
        let needed = again::needed_for_the_coverage(self.results.summary.report.tool);
        let with_coverage = can_be_covered.then(|| {
            Button::new("run-with-coverage", "With Coverage")
                .style(cyberpunk::Rank::Neutral.style())
                .tooltip(move |_, cx| {
                    let title = "Run the Tests and Mark the Lines They Run";
                    match needed {
                        Some(needed) => {
                            ui::Tooltip::with_meta(title, Some(&RunWithCoverage), needed, cx)
                        }
                        None => ui::Tooltip::for_action(title, &RunWithCoverage, cx),
                    }
                })
                .on_click(cx.listener(|_, _, window, cx| {
                    cx.emit(DismissEvent);
                    window.dispatch_action(Box::new(RunWithCoverage), cx);
                }))
        });
        // Whatever the shell, there is a line for it or there is none.
        let rerun_failed = again::line_for(&self.results, ShellKind::Posix).map(|_| {
            Button::new("rerun-failed-tests", "Rerun Failed")
                .style(cyberpunk::Rank::Accent.style())
                .on_click(cx.listener(|_, _, window, cx| {
                    cx.emit(DismissEvent);
                    window.dispatch_action(Box::new(RerunFailed), cx);
                }))
        });
        Some(
            h_flex()
                .debug_selector(|| "TEST-RESULTS-FOOTER".to_string())
                .w_full()
                .p_1p5()
                .gap_2()
                .justify_between()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Label::new(in_words(self.results.summary.counts))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .child(forget)
                        .children(with_coverage)
                        .children(rerun_all)
                        .children(rerun_failed),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::reading::TestOutput;

    use super::*;

    #[test]
    fn the_output_is_moved_to_the_left_and_the_error_is_found_in_it() {
        let mut output = TestOutput::default();
        output.read(include_str!("samples/go_verbose.txt"));
        let summary = output.into_report().expect("a run of tests").summed_up();
        let named = |name: &str| {
            let test = summary.tests().find(|test| test.name == name);
            printed_by(test.expect("the test"))
        };
        assert_eq!(
            named("TestWrong"),
            Some((
                "till_test.go:17: about to fail\ntill_test.go:19: got 3, want 4\ntill_test.go:21: two\n    lines".to_string(),
                2
            ))
        );
        assert_eq!(named("TestSlow"), None);
    }

    #[test]
    fn what_is_left_out_of_a_long_output_is_told() {
        let mut output = TestOutput::default();
        let lines: String = (0..900)
            .map(|line| format!("    a_test.go:{}: {line}\n", line + 1))
            .collect();
        output.read(&format!(
            "=== RUN   TestLong\n{lines}--- FAIL: TestLong (0.00s)\n"
        ));
        let summary = output.into_report().expect("a run of tests").summed_up();
        let test = summary.failed().next().expect("it has failed");
        let (text, row) = printed_by(test).expect("it has printed something");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[row as usize], "a_test.go:900: 899");
        let told = lines
            .iter()
            .filter(|line| line.contains("lines are left out"));
        assert_eq!(told.count(), 1);
    }
}
