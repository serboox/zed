use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use editor::{Anchor, Editor, MultiBufferSnapshot};
use gpui::{App, Context, Entity, EntityId, Global, Hsla};
use language::{Bias, Buffer, Patch, Point};
use ui::ActiveTheme as _;
use workspace::Workspace;

use crate::coverage::{Coverage, FileCoverage, Line};

/// What is shown in the editors of each project, for those that are opened later.
#[derive(Default)]
struct CoverageOfProjects(HashMap<EntityId, Arc<Coverage>>);

impl Global for CoverageOfProjects {}

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, _, cx| {
        let project = editor.project().map(|project| project.entity_id());
        let known = project.and_then(|project| {
            let shown = cx.default_global::<CoverageOfProjects>();
            shown.0.get(&project).cloned()
        });
        if known.is_some() {
            mark(editor, known.as_deref(), cx);
        }
    })
    .detach();
}

/// Marks the lines in all editors of a window, or takes the marks away.
pub(crate) fn show(workspace: &Entity<Workspace>, coverage: Option<Arc<Coverage>>, cx: &mut App) {
    let project = workspace.read(cx).project().entity_id();
    let editors: Vec<Entity<Editor>> = workspace.read(cx).items_of_type::<Editor>(cx).collect();
    match &coverage {
        Some(coverage) => {
            let shown = cx.default_global::<CoverageOfProjects>();
            shown.0.insert(project, coverage.clone());
        }
        None => forget(project, cx),
    };
    for editor in editors {
        editor.update(cx, |editor, cx| mark(editor, coverage.as_deref(), cx));
    }
}

pub(crate) fn forget(project: EntityId, cx: &mut App) {
    cx.default_global::<CoverageOfProjects>().0.remove(&project);
}

/// The first line of a file that no test has run, as it is counted in the buffer.
pub(crate) fn first_row_not_run(coverage: &Coverage, buffer: &Buffer, cx: &App) -> Option<u32> {
    let (file, edits) = lines_in(coverage, buffer, cx)?;
    let last_row = buffer.max_point().row;
    rows_of(file, Line::NotRun, &edits, last_row)
        .first()
        .copied()
}

fn mark(editor: &mut Editor, coverage: Option<&Coverage>, cx: &mut Context<Editor>) {
    let multi_buffer = editor.buffer().read(cx);
    let highlights = multi_buffer.as_singleton().and_then(|buffer| {
        let (file, edits) = lines_in(coverage?, buffer.read(cx), cx)?;
        let snapshot = multi_buffer.snapshot(cx);
        let last_row = snapshot.max_point().row;
        let color = |line: Line| -> fn(&App) -> Hsla {
            match line {
                Line::Run => |cx| cx.theme().status().success,
                Line::Partly => |cx| cx.theme().status().warning,
                Line::NotRun => |cx| cx.theme().status().error,
            }
        };
        let highlights = [Line::Run, Line::Partly, Line::NotRun].map(|line| {
            let rows = rows_of(file, line, &edits, last_row).into_iter();
            let places = rows.map(|row| place_of(row, &snapshot));
            (color(line), places.collect())
        });
        Some(highlights.to_vec())
    });
    editor.set_gutter_edge_highlights(highlights.unwrap_or_default(), cx);
}

/// What the tests have run of the file in a buffer, and how it was edited since they have read
/// it. Nothing if that is not known, as another program may have written the file.
fn lines_in<'a>(
    coverage: &'a Coverage,
    buffer: &Buffer,
    cx: &App,
) -> Option<(&'a FileCoverage, Patch<Point>)> {
    let path = buffer.file()?.as_local()?.abs_path(cx);
    let file = coverage.of(&path)?;
    let version = match coverage.texts.get(&buffer.remote_id()) {
        Some(version) => version,
        None if file.written.is_some() && buffer.saved_mtime() == file.written => {
            buffer.saved_version()
        }
        None => return None,
    };
    let edits = buffer.edits_since::<Point>(version).collect();
    Some((&file.coverage, Patch::new(edits)))
}

/// Where the lines of one sort are now, without those that are gone.
fn rows_of(file: &FileCoverage, sort: Line, edits: &Patch<Point>, last_row: u32) -> Vec<u32> {
    let lines = file.lines.iter().filter(|(_, state)| **state == sort);
    let rows = lines.filter_map(|(line, _)| {
        let start = edits.old_to_new(Point::new(line.saturating_sub(1), 0));
        let next = edits.old_to_new(Point::new(*line, 0));
        // Of a line that is gone nothing is left before the next one.
        (start < next && start.row <= last_row).then_some(start.row)
    });
    let mut rows: Vec<u32> = rows.collect();
    rows.dedup();
    rows
}

/// The text of a line, without what is written later in lines above it or below. A range of
/// several lines would take in one that comes between them, which no test has run.
fn place_of(row: u32, snapshot: &MultiBufferSnapshot) -> Range<Anchor> {
    let start = Point::new(row, 0);
    let end = snapshot.clip_point(Point::new(row, u32::MAX), Bias::Left);
    let end_anchor = snapshot.anchor_before(end);
    match start < end {
        true => snapshot.anchor_after(start)..end_anchor,
        false => end_anchor..end_anchor,
    }
}

#[cfg(test)]
mod tests {
    use language::{BufferId, ReplicaId, TextBuffer};

    use super::*;

    /// The rows of the lines that are covered, after some text of the file was replaced.
    #[track_caller]
    fn check(edits: &[(Range<Point>, &str)], expected: &[u32]) {
        let text: String = (0..12).map(|row| format!("line {row}\n")).collect();
        let id = BufferId::new(1).expect("an id");
        let mut buffer = TextBuffer::new(ReplicaId::LOCAL, id, text);
        let version = buffer.version();
        for (range, text) in edits {
            buffer.edit([(range.clone(), *text)]);
        }
        let lines = [3, 4, 5, 9, 20];
        let file = FileCoverage {
            lines: lines.into_iter().map(|line| (line, Line::Run)).collect(),
            ..FileCoverage::default()
        };
        let edits = Patch::new(buffer.edits_since::<Point>(&version).collect());
        let last_row = buffer.max_point().row;
        assert_eq!(rows_of(&file, Line::Run, &edits, last_row), expected);
    }

    #[test]
    fn the_lines_are_found_in_an_edited_file() {
        let at = |row: u32, column: u32| Point::new(row, column);
        // The report names a line that the file does not have.
        check(&[], &[2, 3, 4, 8]);
        // Lines that come in above, at the edges, and between.
        check(&[(at(0, 0)..at(0, 0), "a\nb\n")], &[4, 5, 6, 10]);
        check(&[(at(2, 0)..at(2, 0), "a\n")], &[3, 4, 5, 9]);
        check(&[(at(1, 6)..at(1, 6), "\na")], &[3, 4, 5, 9]);
        check(&[(at(4, 6)..at(4, 6), "\na")], &[2, 3, 4, 9]);
        check(&[(at(6, 0)..at(6, 0), "a\n")], &[2, 3, 4, 9]);
        check(&[(at(3, 0)..at(3, 0), "a\n")], &[2, 4, 5, 9]);
        // Lines that go: one of them, the last two, and what lies across the first.
        check(&[(at(8, 0)..at(9, 0), "")], &[2, 3, 4]);
        check(&[(at(4, 0)..at(6, 0), "")], &[2, 3, 6]);
        check(&[(at(1, 0)..at(3, 0), "")], &[1, 2, 6]);
        // One line is written anew, and two are joined.
        check(&[(at(8, 0)..at(8, 6), "other")], &[2, 3, 4, 8]);
        check(&[(at(7, 6)..at(8, 0), " ")], &[2, 3, 4, 7]);
        check(&[(at(2, 6)..at(3, 0), " ")], &[2, 3, 7]);
    }
}
