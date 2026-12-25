use std::path::PathBuf;
use std::sync::Arc;

use gpui::{App, AsyncWindowContext, Context, DismissEvent, Entity, Task, WeakEntity, Window};
use language::{Buffer, HighlightedTextBuilder, Point};
use picker::{MatchLocation, Picker, PickerDelegate, PreviewUpdate};
use project::Project;
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::Workspace;
use workspace::notifications::DetachAndPromptErr as _;

use crate::ShowCoverage;
use crate::coverage::{Coverage, CoveredFile};
use crate::coverage_marks::first_row_not_run;
use crate::results_picker::go_to;
use crate::runs::runs_of;

pub(crate) fn show(
    workspace: &mut Workspace,
    _: &ShowCoverage,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(coverage) = runs_of(&cx.entity(), cx).read(cx).coverage() else {
        return;
    };
    let project = workspace.project().clone();
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = CoverageDelegate {
            workspace: workspace_handle,
            project: project.clone(),
            matches: (0..coverage.files.len()).collect(),
            coverage,
            selected: 0,
            opened: None,
            opening: None,
        };
        let preview = picker_preview::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx)
            .show_scrollbar(true)
            .reopenable(false, cx)
    });
}

struct CoverageDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    coverage: Arc<Coverage>,
    matches: Vec<usize>,
    selected: usize,
    /// The buffer of the chosen file, for the preview.
    opened: Option<(PathBuf, Entity<Buffer>)>,
    opening: Option<Task<()>>,
}

impl CoverageDelegate {
    fn chosen(&self) -> Option<&CoveredFile> {
        self.coverage.files.get(*self.matches.get(self.selected)?)
    }

    fn open_the_chosen(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(path) = self.chosen().map(|file| file.path.clone()) else {
            self.opening = None;
            return;
        };
        if self
            .opened
            .as_ref()
            .is_some_and(|(known, _)| *known == path)
        {
            return;
        }
        let project = self.project.clone();
        self.opening = Some(cx.spawn_in(
            window,
            async move |picker, cx: &mut AsyncWindowContext| {
                let opening =
                    project.update(cx, |project, cx| project.open_local_buffer(&path, cx));
                let Ok(buffer) = opening.await else {
                    return;
                };
                picker
                    .update_in(cx, |picker, window, cx| {
                        picker.delegate.opened = Some((path, buffer));
                        picker.refresh(window, cx);
                    })
                    .ok();
            },
        ));
    }
}

impl PickerDelegate for CoverageDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "coverage"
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

    fn set_selected_index(
        &mut self,
        at: usize,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.selected = at;
        self.open_the_chosen(window, cx);
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Find a file; those with the most lines that no test runs come first…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let files = self.coverage.files.iter().enumerate();
        self.matches = files
            .filter(|(_, file)| {
                let path = file.path.to_string_lossy().to_lowercase();
                words.iter().all(|word| path.contains(word))
            })
            .map(|(at, _)| at)
            .collect();
        self.selected = 0;
        self.open_the_chosen(window, cx);
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(file) = self.chosen() else {
            return;
        };
        let (workspace, path) = (self.workspace.clone(), file.path.clone());
        let coverage = self.coverage.clone();
        let row_in = move |buffer: &Buffer, cx: &App| {
            first_row_not_run(&coverage, buffer, cx).unwrap_or_default()
        };
        go_to(workspace, path, row_in, window, cx).detach_and_prompt_err(
            "Failed to open the file",
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        let file = self.chosen()?;
        let opened = self.opened.as_ref().filter(|(path, _)| *path == file.path);
        let Some((_, buffer)) = opened else {
            let mut message = HighlightedTextBuilder::default();
            message.push_plain("Opening…");
            return Some(PreviewUpdate::message(message.build()));
        };
        let snapshot = buffer.read(cx).text_snapshot();
        let row = first_row_not_run(&self.coverage, buffer.read(cx), cx).unwrap_or_default();
        let (start, end) = (Point::new(row, 0), Point::new(row, snapshot.line_len(row)));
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
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let file = self.coverage.files.get(*self.matches.get(at)?)?;
        let name = file.path.file_name().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        let project = self.project.read(cx);
        let directory = project
            .find_project_path(&file.path, cx)
            .and_then(|path| Some(path.path.parent()?.as_unix_str().to_string()))
            .unwrap_or_default();
        let percent = file.coverage.percent();
        let color = match percent {
            0..50 => Color::Error,
            50..80 => Color::Warning,
            _ => Color::Success,
        };
        let selector = format!("COVERED-FILE {name} {percent}%");
        Some(
            ListItem::new(at)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .debug_selector(move || selector)
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(Label::new(name).truncate())
                        .child(
                            Label::new(directory)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .end_slot(
                    Label::new(format!("{percent}%"))
                        .size(LabelSize::Small)
                        .color(color),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let files = match self.coverage.files.len() {
            1 => "1 file".to_string(),
            files => format!("{files} files"),
        };
        let told = format!("{}% of {files}", self.coverage.percent());
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Label::new(told).size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        )
    }
}
