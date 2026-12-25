use db_client::schema::QueryResult;
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ListHorizontalSizingBehavior, ScrollHandle, SharedString, Task, UniformListScrollHandle,
    Window, actions, prelude::*, uniform_list,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use ui::{
    Checkbox, Divider, Icon, ScrollAxes, Scrollbars, Tooltip, WithScrollbar, cyberpunk, prelude::*,
};
use workspace::{Item, item::ItemEvent};

const COLUMN_WIDTH: Pixels = px(140.);
const MARKER_WIDTH: Pixels = px(14.);
const CELL_GAP: Pixels = px(8.);
const ROW_PADDING: Pixels = px(4.);
const KEY_PICKER_MAX_HEIGHT: Pixels = px(84.);

actions!(
    db_compare_data,
    [
        /// Closes the Compare Data view.
        CloseCompareData
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDiffKind {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDiff {
    pub kind: RowDiffKind,
    pub left_row: Option<usize>,
    pub right_row: Option<usize>,
    pub changed_columns: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResult {
    pub columns: Vec<String>,
    pub rows: Vec<RowDiff>,
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub columns_aligned: bool,
}

struct AlignedColumns {
    names: Vec<String>,
    left_index: Vec<usize>,
    right_index: Vec<usize>,
    aligned: bool,
}

fn align_columns(left: &QueryResult, right: &QueryResult) -> AlignedColumns {
    if left.columns == right.columns {
        let count = left.columns.len();
        return AlignedColumns {
            names: left.columns.clone(),
            left_index: (0..count).collect(),
            right_index: (0..count).collect(),
            aligned: true,
        };
    }

    let mut is_taken = vec![false; right.columns.len()];
    let mut matches: Vec<Option<usize>> = vec![None; left.columns.len()];
    let same: [fn(&str, &str) -> bool; 2] = [
        |left, right| left == right,
        |left, right| left.to_lowercase() == right.to_lowercase(),
    ];
    // Every exact match first, so that `ID` does not take the `id` another
    // column of the left side matches exactly.
    for is_same in same {
        for (name, found) in left.columns.iter().zip(matches.iter_mut()) {
            if found.is_some() {
                continue;
            }
            let free = right
                .columns
                .iter()
                .zip(is_taken.iter_mut())
                .enumerate()
                .find(|(_, (other, is_taken))| !**is_taken && is_same(name, other));
            if let Some((position, (_, is_taken))) = free {
                *is_taken = true;
                *found = Some(position);
            }
        }
    }

    let mut names = Vec::new();
    let mut left_index = Vec::new();
    let mut right_index = Vec::new();
    for (left_position, (name, found)) in left.columns.iter().zip(matches).enumerate() {
        if let Some(right_position) = found {
            names.push(name.clone());
            left_index.push(left_position);
            right_index.push(right_position);
        }
    }
    AlignedColumns {
        aligned: names.len() == left.columns.len() && names.len() == right.columns.len(),
        names,
        left_index,
        right_index,
    }
}

fn project_row(row: &[Option<String>], index_map: &[usize]) -> Vec<Option<String>> {
    index_map
        .iter()
        .map(|&index| row.get(index).cloned().flatten())
        .collect()
}

fn cells_equal(left: &Option<String>, right: &Option<String>, tolerance: Option<f64>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left_value), Some(right_value)) => {
            if left_value == right_value {
                return true;
            }
            if let Some(epsilon) = tolerance
                && let (Ok(left_number), Ok(right_number)) = (
                    left_value.trim().parse::<f64>(),
                    right_value.trim().parse::<f64>(),
                )
            {
                return (left_number - right_number).abs() <= epsilon;
            }
            false
        }
        _ => false,
    }
}

fn key_of(projected: &[Option<String>], key_columns: &[usize]) -> Vec<Option<String>> {
    key_columns
        .iter()
        .map(|&index| projected.get(index).cloned().flatten())
        .collect()
}

type ProjectedRow = Vec<Option<String>>;

/// The row of `right_rows` that each row of `left_rows` is compared with. A key may
/// repeat, and then the rows that say the same go together before the rest is taken
/// in order: otherwise a mere change of the order would read as changed rows.
fn pair_by_key(
    left_rows: &[ProjectedRow],
    right_rows: &[ProjectedRow],
    key_columns: &[usize],
    tolerance: Option<f64>,
) -> Vec<Option<usize>> {
    let mut groups: HashMap<Vec<Option<String>>, (Vec<usize>, Vec<usize>)> = HashMap::new();
    for (index, row) in left_rows.iter().enumerate() {
        let (left, _) = groups.entry(key_of(row, key_columns)).or_default();
        left.push(index);
    }
    for (index, row) in right_rows.iter().enumerate() {
        let (_, right) = groups.entry(key_of(row, key_columns)).or_default();
        right.push(index);
    }

    let mut partners = vec![None; left_rows.len()];
    for (mut left, mut right) in groups.into_values() {
        if left.len() > 1 || right.len() > 1 {
            let mut pairs = equal_pairs(&left, &right, left_rows, right_rows);
            take_out(&mut left, &mut right, &pairs);
            if let Some(tolerance) = tolerance {
                let close = close_pairs(&left, &right, left_rows, right_rows, tolerance);
                take_out(&mut left, &mut right, &close);
                pairs.extend(close);
            }
            for (left_index, right_index) in pairs {
                partners[left_index] = Some(right_index);
            }
        }
        for (left_index, right_index) in left.into_iter().zip(right) {
            partners[left_index] = Some(right_index);
        }
    }
    partners
}

fn take_out(left: &mut Vec<usize>, right: &mut Vec<usize>, pairs: &[(usize, usize)]) {
    let (paired_left, paired_right): (HashSet<usize>, HashSet<usize>) =
        pairs.iter().copied().unzip();
    left.retain(|index| !paired_left.contains(index));
    right.retain(|index| !paired_right.contains(index));
}

fn equal_pairs(
    left: &[usize],
    right: &[usize],
    left_rows: &[ProjectedRow],
    right_rows: &[ProjectedRow],
) -> Vec<(usize, usize)> {
    let mut right_by_value: HashMap<&ProjectedRow, VecDeque<usize>> = HashMap::new();
    for &index in right {
        right_by_value
            .entry(&right_rows[index])
            .or_default()
            .push_back(index);
    }
    left.iter()
        .filter_map(|&index| {
            let right_index = right_by_value.get_mut(&left_rows[index])?.pop_front()?;
            Some((index, right_index))
        })
        .collect()
}

/// Pairs of rows whose numbers are within `tolerance`. Both sides are walked in one
/// order, texts before numbers. Where a row has several numbers a near one may order
/// it away from its match, and such rows are left to be paired in order.
fn close_pairs(
    left: &[usize],
    right: &[usize],
    left_rows: &[ProjectedRow],
    right_rows: &[ProjectedRow],
    tolerance: f64,
) -> Vec<(usize, usize)> {
    struct Sorted<'a> {
        index: usize,
        texts: Vec<(bool, Option<&'a str>)>,
        numbers: Vec<f64>,
    }

    fn compare(left: &Sorted, right: &Sorted) -> Ordering {
        left.texts.cmp(&right.texts).then_with(|| {
            left.numbers
                .iter()
                .zip(&right.numbers)
                .map(|(left, right)| left.total_cmp(right))
                .find(|ordering| ordering.is_ne())
                .unwrap_or(Ordering::Equal)
        })
    }

    fn sorted<'a>(indices: &[usize], rows: &'a [ProjectedRow]) -> Vec<Sorted<'a>> {
        let mut sorted: Vec<Sorted> = indices
            .iter()
            .map(|&index| {
                let mut numbers = Vec::new();
                let texts = rows[index]
                    .iter()
                    .map(|cell| {
                        let cell = cell.as_deref();
                        match cell.and_then(|text| text.trim().parse::<f64>().ok()) {
                            Some(number) => {
                                numbers.push(number);
                                (true, None)
                            }
                            None => (false, cell),
                        }
                    })
                    .collect();
                Sorted {
                    index,
                    texts,
                    numbers,
                }
            })
            .collect();
        sorted.sort_by(compare);
        sorted
    }

    let left = sorted(left, left_rows);
    let right = sorted(right, right_rows);
    let mut pairs = Vec::new();
    let (mut left, mut right) = (left.iter().peekable(), right.iter().peekable());
    while let (Some(left_row), Some(right_row)) = (left.peek(), right.peek()) {
        let is_close = left_rows[left_row.index]
            .iter()
            .zip(&right_rows[right_row.index])
            .all(|(left, right)| cells_equal(left, right, Some(tolerance)));
        if is_close {
            pairs.push((left_row.index, right_row.index));
            left.next();
            right.next();
        } else if compare(left_row, right_row).is_gt() {
            right.next();
        } else {
            left.next();
        }
    }
    pairs
}

/// Compares two result sets. With `key_columns` (indices into the aligned
/// column set) rows are matched by key and differing rows are reported as
/// `Changed`; without a key, rows are matched as a multiset of values and only
/// `Added`/`Removed`/`Unchanged` are produced. `tolerance`, when set, treats two
/// numeric cells within `epsilon` as equal.
pub fn compute_diff(
    left: &QueryResult,
    right: &QueryResult,
    key_columns: Option<&[usize]>,
    tolerance: Option<f64>,
) -> DiffResult {
    let columns = align_columns(left, right);
    let left_rows: Vec<Vec<Option<String>>> = left
        .rows
        .iter()
        .map(|row| project_row(row, &columns.left_index))
        .collect();
    let right_rows: Vec<Vec<Option<String>>> = right
        .rows
        .iter()
        .map(|row| project_row(row, &columns.right_index))
        .collect();

    let mut rows = Vec::new();
    let (mut added, mut removed, mut changed, mut unchanged) = (0usize, 0usize, 0usize, 0usize);

    match key_columns {
        Some(keys) => {
            let partners = pair_by_key(&left_rows, &right_rows, keys, tolerance);
            let mut matched_right = vec![false; right_rows.len()];
            for ((left_index, left_projected), partner) in
                left_rows.iter().enumerate().zip(partners)
            {
                if let Some(right_index) = partner {
                    matched_right[right_index] = true;
                    let right_projected = &right_rows[right_index];
                    let mut changed_columns = Vec::new();
                    for column in 0..columns.names.len() {
                        let left_cell = left_projected.get(column).cloned().flatten();
                        let right_cell = right_projected.get(column).cloned().flatten();
                        if !cells_equal(&left_cell, &right_cell, tolerance) {
                            changed_columns.push(column);
                        }
                    }
                    if changed_columns.is_empty() {
                        unchanged += 1;
                        rows.push(RowDiff {
                            kind: RowDiffKind::Unchanged,
                            left_row: Some(left_index),
                            right_row: Some(right_index),
                            changed_columns,
                        });
                    } else {
                        changed += 1;
                        rows.push(RowDiff {
                            kind: RowDiffKind::Changed,
                            left_row: Some(left_index),
                            right_row: Some(right_index),
                            changed_columns,
                        });
                    }
                } else {
                    removed += 1;
                    rows.push(RowDiff {
                        kind: RowDiffKind::Removed,
                        left_row: Some(left_index),
                        right_row: None,
                        changed_columns: Vec::new(),
                    });
                }
            }

            for (right_index, matched) in matched_right.iter().enumerate() {
                if !matched {
                    added += 1;
                    rows.push(RowDiff {
                        kind: RowDiffKind::Added,
                        left_row: None,
                        right_row: Some(right_index),
                        changed_columns: Vec::new(),
                    });
                }
            }
        }
        None => {
            let mut right_by_value: HashMap<Vec<Option<String>>, VecDeque<usize>> = HashMap::new();
            for (index, projected) in right_rows.iter().enumerate() {
                right_by_value
                    .entry(projected.clone())
                    .or_default()
                    .push_back(index);
            }

            let mut matched_right = vec![false; right_rows.len()];
            for (left_index, left_projected) in left_rows.iter().enumerate() {
                if let Some(queue) = right_by_value.get_mut(left_projected)
                    && let Some(right_index) = queue.pop_front()
                {
                    matched_right[right_index] = true;
                    unchanged += 1;
                    rows.push(RowDiff {
                        kind: RowDiffKind::Unchanged,
                        left_row: Some(left_index),
                        right_row: Some(right_index),
                        changed_columns: Vec::new(),
                    });
                } else {
                    removed += 1;
                    rows.push(RowDiff {
                        kind: RowDiffKind::Removed,
                        left_row: Some(left_index),
                        right_row: None,
                        changed_columns: Vec::new(),
                    });
                }
            }

            for (right_index, matched) in matched_right.iter().enumerate() {
                if !matched {
                    added += 1;
                    rows.push(RowDiff {
                        kind: RowDiffKind::Added,
                        left_row: None,
                        right_row: Some(right_index),
                        changed_columns: Vec::new(),
                    });
                }
            }
        }
    }

    DiffResult {
        columns: columns.names,
        rows,
        added,
        removed,
        changed,
        unchanged,
        columns_aligned: columns.aligned,
    }
}

/// Whether a statement that answered with `rows` rows may have more of them: rows
/// come in pages of this size, and only the last page is short.
pub(crate) fn may_have_more_rows(rows: usize) -> bool {
    rows > 0 && rows.is_multiple_of(db_client::MAX_RESULT_ROWS)
}

/// One side of a comparison: how many rows were loaded, and whether more may follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoadedRows {
    pub(crate) count: usize,
    pub(crate) may_have_more: bool,
}

impl LoadedRows {
    pub(crate) fn of(result: &QueryResult) -> Self {
        Self {
            count: result.rows.len(),
            may_have_more: may_have_more_rows(result.rows.len()),
        }
    }

    fn describe(self, side: &str) -> String {
        let more = if self.may_have_more {
            " (more may follow)"
        } else {
            ""
        };
        format!("{} on the {side}{more}", self.count)
    }
}

fn partial_rows_note(left: LoadedRows, right: LoadedRows) -> Option<String> {
    (left.may_have_more || right.may_have_more).then(|| {
        format!(
            "Only the loaded rows are compared: {}, {}",
            left.describe("left"),
            right.describe("right")
        )
    })
}

/// The positions of `key` among `columns`, or nothing unless all of it is there:
/// by a part of a key, rows that have nothing to do with each other would pair.
fn key_positions(columns: &[String], key: &[String]) -> HashSet<usize> {
    key.iter()
        .map(|name| {
            columns
                .iter()
                .position(|column| column == name)
                .or_else(|| {
                    columns
                        .iter()
                        .position(|column| column.to_lowercase() == name.to_lowercase())
                })
        })
        .collect::<Option<HashSet<usize>>>()
        .unwrap_or_default()
}

pub(crate) struct Comparison {
    /// What the two sides are called: a table, or the tab of a result.
    pub(crate) names: [SharedString; 2],
    pub(crate) left: Arc<QueryResult>,
    pub(crate) right: Arc<QueryResult>,
    pub(crate) left_rows: LoadedRows,
    pub(crate) right_rows: LoadedRows,
    /// The names of the columns rows are paired by; none to compare whole rows.
    pub(crate) key: Vec<String>,
}

pub struct CompareDataView {
    focus_handle: FocusHandle,
    names: [SharedString; 2],
    left: Arc<QueryResult>,
    right: Arc<QueryResult>,
    columns: AlignedColumns,
    partial_rows_note: Option<SharedString>,
    diff: Option<DiffResult>,
    is_comparing: bool,
    comparison_task: Task<()>,
    key_columns: HashSet<usize>,
    tolerance_editor: Entity<Editor>,
    tolerance_invalid: bool,
    rows_scroll: UniformListScrollHandle,
    key_picker_scroll: ScrollHandle,
}

impl CompareDataView {
    pub(crate) fn new(comparison: Comparison, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let columns = align_columns(&comparison.left, &comparison.right);
        let tolerance_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Tolerance (e.g. 0.01)", window, cx);
            editor
        });
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            names: comparison.names,
            left: comparison.left,
            right: comparison.right,
            partial_rows_note: partial_rows_note(comparison.left_rows, comparison.right_rows)
                .map(SharedString::from),
            key_columns: key_positions(&columns.names, &comparison.key),
            columns,
            diff: None,
            is_comparing: false,
            comparison_task: Task::ready(()),
            tolerance_editor,
            tolerance_invalid: false,
            rows_scroll: UniformListScrollHandle::new(),
            key_picker_scroll: ScrollHandle::new(),
        };
        this.recompute(cx);
        this
    }

    // Re-derives the tolerance and key columns from their editable controls
    // and recomputes the diff. Called whenever a control changes rather than
    // live per-keystroke, since the tolerance text can be transiently invalid
    // while being typed (e.g. "0." or "-").
    fn recompute(&mut self, cx: &mut Context<Self>) {
        let tolerance_text = self.tolerance_editor.read(cx).text(cx);
        let trimmed = tolerance_text.trim();
        let tolerance = if trimmed.is_empty() {
            None
        } else {
            trimmed.parse::<f64>().ok()
        };
        self.tolerance_invalid = !trimmed.is_empty() && tolerance.is_none();
        cx.notify();
        if self.columns.names.is_empty() {
            return;
        }

        let mut key_columns: Vec<usize> = self.key_columns.iter().copied().collect();
        key_columns.sort_unstable();
        let key_columns = (!key_columns.is_empty()).then_some(key_columns);

        let left = self.left.clone();
        let right = self.right.clone();
        let diff = cx.background_spawn(async move {
            compute_diff(&left, &right, key_columns.as_deref(), tolerance)
        });
        self.is_comparing = true;
        self.comparison_task = cx.spawn(async move |this, cx| {
            let diff = diff.await;
            this.update(cx, |this, cx| {
                this.diff = Some(diff);
                this.is_comparing = false;
                cx.notify();
            })
            .ok();
        });
    }

    fn toggle_key_column(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.key_columns.remove(&index) {
            self.key_columns.insert(index);
        }
        self.recompute(cx);
    }

    fn left_cell(&self, row: &RowDiff, column: usize) -> Option<&str> {
        let index = *self.columns.left_index.get(column)?;
        self.left.rows.get(row.left_row?)?.get(index)?.as_deref()
    }

    fn right_cell(&self, row: &RowDiff, column: usize) -> Option<&str> {
        let index = *self.columns.right_index.get(column)?;
        self.right.rows.get(row.right_row?)?.get(index)?.as_deref()
    }

    /// Which of the two a row is in that the other one lacks.
    fn render_legend(&self) -> impl IntoElement {
        let [left, right] = &self.names;
        let side = |marker: &str, color: Color, name: &SharedString| {
            h_flex()
                .min_w_0()
                .gap_1()
                .child(
                    Label::new(marker.to_string())
                        .size(LabelSize::Small)
                        .color(color),
                )
                .child(
                    Label::new(format!("only in {name}"))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
        };
        h_flex()
            .debug_selector(|| "COMPARE_LEGEND".to_string())
            .min_w_0()
            .gap_3()
            .child(side("-", Color::Deleted, left))
            .child(side("+", Color::Created, right))
    }

    fn render_rows(&self, range: Range<usize>, cx: &App) -> Vec<AnyElement> {
        let Some(diff) = self.diff.as_ref() else {
            return Vec::new();
        };
        range
            .filter_map(|index| {
                let row = diff.rows.get(index)?;
                Some(self.render_row(index, row, cx))
            })
            .collect()
    }

    fn render_row(&self, index: usize, row: &RowDiff, cx: &App) -> AnyElement {
        let status = cx.theme().status();
        let (row_background, marker, marker_color) = match row.kind {
            RowDiffKind::Added => (status.created_background, "+", Color::Created),
            RowDiffKind::Removed => (status.deleted_background, "-", Color::Deleted),
            RowDiffKind::Changed => (status.modified_background, "~", Color::Modified),
            RowDiffKind::Unchanged => (gpui::transparent_black(), " ", Color::Muted),
        };
        let column_count = self.columns.names.len();
        let cells = (0..column_count).map(|column| {
            let left = self.left_cell(row, column).unwrap_or("NULL");
            let right = self.right_cell(row, column).unwrap_or("NULL");
            let shown = match row.kind {
                RowDiffKind::Removed => left,
                _ => right,
            };
            let is_changed = row.changed_columns.contains(&column);
            let in_full = if is_changed {
                format!("{left} → {right}")
            } else {
                shown.to_string()
            };
            div()
                .id(("compare-cell", index * column_count + column))
                .flex_none()
                .w(COLUMN_WIDTH)
                .overflow_hidden()
                .tooltip(Tooltip::text(in_full))
                .child(
                    Label::new(shown.replace(['\n', '\r'], " "))
                        .size(LabelSize::Small)
                        .truncate()
                        .when(is_changed, |label| {
                            label.weight(gpui::FontWeight::BOLD).color(Color::Modified)
                        }),
                )
        });
        h_flex()
            .debug_selector(|| format!("COMPARE_ROW-{:?}-{index}", row.kind))
            .flex_none()
            .w(self.row_width())
            .gap(CELL_GAP)
            .px(ROW_PADDING)
            .bg(row_background)
            .child(
                div().flex_none().w(MARKER_WIDTH).child(
                    Label::new(marker)
                        .size(LabelSize::Small)
                        .color(marker_color),
                ),
            )
            .children(cells)
            .into_any_element()
    }

    /// Wide enough for every column with the gaps and the padding of a row.
    fn row_width(&self) -> Pixels {
        MARKER_WIDTH
            + (COLUMN_WIDTH + CELL_GAP) * self.columns.names.len() as f32
            + ROW_PADDING * 2.
    }

    #[cfg(test)]
    pub(crate) fn counts_for_test(&self) -> Option<[usize; 4]> {
        self.diff
            .as_ref()
            .map(|diff| [diff.added, diff.removed, diff.changed, diff.unchanged])
    }

    #[cfg(test)]
    pub(crate) fn key_for_test(&self) -> Vec<String> {
        let mut key: Vec<usize> = self.key_columns.iter().copied().collect();
        key.sort_unstable();
        key.into_iter()
            .filter_map(|index| self.columns.names.get(index).cloned())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn partial_rows_note_for_test(&self) -> Option<String> {
        self.partial_rows_note.as_ref().map(|note| note.to_string())
    }

    #[cfg(test)]
    pub(crate) fn rows_scroll_for_test(&self) -> UniformListScrollHandle {
        self.rows_scroll.clone()
    }
}

impl EventEmitter<DismissEvent> for CompareDataView {}

impl Focusable for CompareDataView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for CompareDataView {
    type Event = DismissEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        let [left, right] = &self.names;
        format!("Compare: {left} vs {right}").into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Copy))
    }

    fn to_item_events(_event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(ItemEvent::CloseItem);
    }
}

impl Render for CompareDataView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let counts = self.diff.as_ref().map(|diff| {
            h_flex()
                .gap_3()
                .child(Label::new(format!("+{}", diff.added)).color(Color::Created))
                .child(Label::new(format!("-{}", diff.removed)).color(Color::Deleted))
                .child(Label::new(format!("~{}", diff.changed)).color(Color::Modified))
                .child(Label::new(format!("={}", diff.unchanged)).color(Color::Muted))
        });

        let key_picker = h_flex()
            .id("compare-key-picker")
            .flex_1()
            .min_w_0()
            .max_h(KEY_PICKER_MAX_HEIGHT)
            .gap_2()
            .flex_wrap()
            .items_center()
            .overflow_y_scroll()
            .track_scroll(&self.key_picker_scroll)
            .children(
                self.columns
                    .names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| {
                        let selected = self.key_columns.contains(&index);
                        div()
                            .debug_selector(|| format!("COMPARE_KEY-{name}"))
                            .child(
                                Checkbox::new(("compare-key-col", index), selected.into())
                                    .label(name.clone())
                                    .on_click(cx.listener(move |this, _, _window, cx| {
                                        this.toggle_key_column(index, cx);
                                    })),
                            )
                            .into_any_element()
                    })
                    .collect::<Vec<_>>(),
            )
            .vertical_scrollbar_for(&self.key_picker_scroll, window, cx);

        let controls = h_flex()
            .flex_none()
            .w_full()
            .gap_3()
            .items_center()
            .child(
                Label::new("Key columns:")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(key_picker)
            .child(Divider::vertical())
            .child(
                Label::new("Tolerance:")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                crate::widgets::text_field(&self.tolerance_editor, cx)
                    .flex_none()
                    .w(px(100.)),
            )
            .when(self.tolerance_invalid, |el| {
                el.child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(IconName::Warning)
                                .color(Color::Warning)
                                .size(IconSize::XSmall),
                        )
                        .child(
                            Label::new("Not a number, ignored")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        ),
                )
            })
            .child(
                div().flex_none().child(
                    Button::new("compare-recompute", "Re-compare")
                        .style(cyberpunk::Rank::Quiet.style())
                        .on_click(cx.listener(|this, _, _window, cx| this.recompute(cx))),
                ),
            );

        let scrolled_by = self.rows_scroll.0.borrow().base_handle.offset().x;
        let column_header = div().flex_none().w_full().overflow_hidden().child(
            h_flex()
                .relative()
                .left(scrolled_by)
                .w(self.row_width())
                .gap(CELL_GAP)
                .px(ROW_PADDING)
                .child(div().flex_none().w(MARKER_WIDTH))
                .children(
                    self.columns
                        .names
                        .iter()
                        .map(|name| {
                            div().flex_none().w(COLUMN_WIDTH).overflow_hidden().child(
                                Label::new(name.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
        );

        let row_count = self.diff.as_ref().map_or(0, |diff| diff.rows.len());
        let rows = uniform_list(
            "compare-rows",
            row_count,
            cx.processor(|this, range: Range<usize>, _window, cx| this.render_rows(range, cx)),
        )
        .size_full()
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.rows_scroll);

        let differing_columns_note = if self.columns.names.is_empty() {
            Some("The two have no column with the same name, so there is nothing to compare")
        } else if !self.columns.aligned {
            Some("Comparing shared columns only (column sets differ)")
        } else {
            None
        };
        let notes: Vec<SharedString> = differing_columns_note
            .map(SharedString::from)
            .into_iter()
            .chain(self.partial_rows_note.clone())
            .collect();

        v_flex()
            .key_context("CompareData")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .p_3()
            .gap_2()
            .on_action(cx.listener(|_, _: &CloseCompareData, _window, cx| cx.emit(DismissEvent)))
            .child(
                h_flex()
                    .flex_none()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .min_w_0()
                            .child(Label::new("Compare Data").size(LabelSize::Large))
                            .children(counts)
                            .child(self.render_legend())
                            .when(self.is_comparing, |row| {
                                row.child(
                                    Label::new("Comparing…")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .child(
                        IconButton::new("close-compare", IconName::Close)
                            .style(cyberpunk::Rank::Neutral.style())
                            .tooltip(Tooltip::text("Close"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .when(!notes.is_empty(), |column| {
                column.child(
                    h_flex()
                        .flex_none()
                        .w_full()
                        .flex_wrap()
                        .gap_x_3()
                        .children(notes.into_iter().map(|note| {
                            Label::new(note)
                                .size(LabelSize::Small)
                                .color(Color::Warning)
                        })),
                )
            })
            .child(Divider::horizontal())
            .child(controls)
            .child(Divider::horizontal())
            .child(column_header)
            .child(
                div()
                    .debug_selector(|| "COMPARE_ROWS".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(rows)
                    .custom_scrollbars(
                        Scrollbars::always_visible(ScrollAxes::Both)
                            .tracked_scroll_handle(&self.rows_scroll),
                        window,
                        cx,
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: &[&str], rows: Vec<Vec<Option<&str>>>) -> QueryResult {
        QueryResult {
            columns: columns.iter().map(|name| name.to_string()).collect(),
            rows: rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|cell| cell.map(|value| value.to_string()))
                        .collect()
                })
                .collect(),
            rows_affected: 0,
            execution_time_ms: 0,
            timing: None,
            raw_documents: None,
        }
    }

    fn kinds(diff: &DiffResult) -> Vec<RowDiffKind> {
        diff.rows.iter().map(|row| row.kind).collect()
    }

    #[test]
    fn keyed_diff_detects_added_removed_changed() {
        let left = result(
            &["id", "name"],
            vec![
                vec![Some("1"), Some("alice")],
                vec![Some("2"), Some("bob")],
                vec![Some("3"), Some("carol")],
            ],
        );
        let right = result(
            &["id", "name"],
            vec![
                vec![Some("1"), Some("alice")],
                vec![Some("2"), Some("robert")],
                vec![Some("4"), Some("dave")],
            ],
        );

        let diff = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.changed, 1);
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.added, 1);

        let changed = diff
            .rows
            .iter()
            .find(|row| row.kind == RowDiffKind::Changed)
            .expect("a changed row");
        assert_eq!(changed.changed_columns, vec![1]);
    }

    #[test]
    fn keyless_diff_matches_on_full_row() {
        let left = result(&["a"], vec![vec![Some("x")], vec![Some("y")]]);
        let right = result(&["a"], vec![vec![Some("y")], vec![Some("z")]]);

        let diff = compute_diff(&left, &right, None, None);
        assert_eq!(
            kinds(&diff)
                .iter()
                .filter(|k| **k == RowDiffKind::Unchanged)
                .count(),
            1
        );
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.added, 1);
        assert_eq!(diff.changed, 0);
    }

    #[test]
    fn tolerance_treats_close_numbers_as_equal() {
        let left = result(&["id", "amount"], vec![vec![Some("1"), Some("10.00")]]);
        let right = result(&["id", "amount"], vec![vec![Some("1"), Some("10.004")]]);

        let strict = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!(strict.changed, 1);

        let lenient = compute_diff(&left, &right, Some(&[0]), Some(0.01));
        assert_eq!(lenient.changed, 0);
        assert_eq!(lenient.unchanged, 1);
    }

    #[test]
    fn rows_of_one_key_pair_with_their_equals_first() {
        let row = |key: &'static str, value: &'static str| vec![Some(key), Some(value)];
        let left = result(&["id", "v"], vec![row("1", "A"), row("1", "B")]);
        let right = result(&["id", "v"], vec![row("1", "B"), row("1", "A")]);
        let diff = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!((diff.unchanged, diff.changed), (2, 0));
        assert_eq!(diff.rows[0].right_row, Some(1));

        let left = result(
            &["id", "v"],
            vec![row("1", "A"), row("1", "B"), row("1", "C"), row("1", "D")],
        );
        let right = result(
            &["id", "v"],
            vec![row("1", "C"), row("1", "X"), row("1", "Y")],
        );
        let diff = compute_diff(&left, &right, Some(&[0]), None);
        let partners: Vec<_> = diff.rows.iter().map(|row| row.right_row).collect();
        assert_eq!(partners, [Some(1), Some(2), Some(0), None]);
        assert_eq!(
            (diff.unchanged, diff.changed, diff.removed, diff.added),
            (1, 2, 1, 0)
        );
    }

    #[test]
    fn rows_of_one_key_pair_with_close_numbers_before_the_rest() {
        let left = result(
            &["id", "note", "v"],
            vec![
                vec![Some("1"), Some("a"), Some("1.0")],
                vec![Some("1"), Some("a"), Some("2.0")],
                vec![Some("1"), Some("b"), None],
            ],
        );
        let right = result(
            &["id", "note", "v"],
            vec![
                vec![Some("1"), Some("b"), None],
                vec![Some("1"), Some("a"), Some("2.001")],
                vec![Some("1"), Some("a"), Some("1.001")],
            ],
        );
        let diff = compute_diff(&left, &right, Some(&[0]), Some(0.01));
        assert_eq!((diff.unchanged, diff.changed), (3, 0));
    }

    #[test]
    fn a_large_group_of_one_key_is_compared_in_reasonable_time() {
        const ROWS: usize = 100_000;
        let rows_in = |order: &mut dyn Iterator<Item = usize>, shift: f64| {
            let mut rows = result(&["id", "v"], Vec::new());
            rows.rows = order
                .map(|row| {
                    vec![
                        Some("1".to_string()),
                        Some((row as f64 + shift).to_string()),
                    ]
                })
                .collect();
            rows
        };
        let left = rows_in(&mut (0..ROWS), 0.0);
        let start = std::time::Instant::now();
        for (shift, tolerance) in [(0.0, None), (0.25, Some(0.3))] {
            let right = rows_in(&mut (0..ROWS).rev(), shift);
            let diff = compute_diff(&left, &right, Some(&[0]), tolerance);
            assert_eq!((diff.unchanged, diff.changed), (ROWS, 0));
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn mismatched_columns_compare_shared_only() {
        let left = result(
            &["id", "name", "extra"],
            vec![vec![Some("1"), Some("a"), Some("L")]],
        );
        let right = result(
            &["id", "name", "other"],
            vec![vec![Some("1"), Some("a"), Some("R")]],
        );

        let diff = compute_diff(&left, &right, Some(&[0]), None);
        assert!(!diff.columns_aligned);
        assert_eq!(diff.columns, vec!["id".to_string(), "name".to_string()]);
        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.changed, 0);
    }

    #[test]
    fn null_cells_compare_equal() {
        let left = result(&["id", "note"], vec![vec![Some("1"), None]]);
        let right = result(&["id", "note"], vec![vec![Some("1"), None]]);

        let diff = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.changed, 0);
    }

    #[test]
    fn columns_match_by_exact_name_first_and_by_case_after_that() {
        let left = result(
            &["ID", "id", "Name"],
            vec![vec![Some("1"), Some("2"), Some("a")]],
        );
        let right = result(
            &["name", "id", "Id"],
            vec![vec![Some("a"), Some("2"), Some("1")]],
        );
        let aligned = align_columns(&left, &right);
        assert_eq!(aligned.names, ["ID", "id", "Name"]);
        assert_eq!(aligned.right_index, [2, 1, 0]);
        assert!(aligned.aligned, "every column has its match");

        let diff = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!((diff.unchanged, diff.changed), (1, 0));
    }

    #[test]
    fn null_differs_from_an_empty_string() {
        let left = result(&["id", "note"], vec![vec![Some("1"), None]]);
        let right = result(&["id", "note"], vec![vec![Some("1"), Some("")]]);
        let by_key = compute_diff(&left, &right, Some(&[0]), None);
        assert_eq!(by_key.changed, 1);
        let by_row = compute_diff(&left, &right, None, None);
        assert_eq!((by_row.added, by_row.removed), (1, 1));
    }

    #[test]
    fn a_key_counts_only_when_all_of_it_is_there() {
        let columns = ["Id".to_string(), "tenant".to_string()];
        let key =
            |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
        assert_eq!(
            key_positions(&columns, &key(&["id", "tenant"])),
            HashSet::from([0, 1])
        );
        assert!(key_positions(&columns, &key(&["id", "region"])).is_empty());
        assert!(key_positions(&columns, &[]).is_empty());
    }

    #[test]
    fn a_comparison_of_a_part_of_the_rows_says_so() {
        let loaded = |count: usize| LoadedRows {
            count,
            may_have_more: may_have_more_rows(count),
        };
        assert_eq!(partial_rows_note(loaded(20), loaded(0)), None);
        assert_eq!(
            partial_rows_note(loaded(500), loaded(20)).as_deref(),
            Some(
                "Only the loaded rows are compared: 500 on the left (more may follow), 20 on the right"
            )
        );
    }

    #[gpui::test]
    async fn a_wide_and_long_comparison_scrolls_to_both_ends(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let columns: Vec<String> = (0..30).map(|column| format!("column_{column}")).collect();
        let result = Arc::new(QueryResult {
            rows: (0..1500)
                .map(|row| vec![Some(row.to_string()); columns.len()])
                .collect(),
            columns,
            rows_affected: 0,
            execution_time_ms: 0,
            timing: None,
            raw_documents: None,
        });
        let window = cx.add_window(|window, cx| {
            let comparison = Comparison {
                names: ["left".into(), "right".into()],
                left_rows: LoadedRows::of(&result),
                right_rows: LoadedRows::of(&result),
                left: result.clone(),
                right: result,
                key: vec!["COLUMN_0".to_string()],
            };
            CompareDataView::new(comparison, window, cx)
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(700.), px(400.)));
        cx.run_until_parked();

        let (scroll, counts, key, note) = window
            .update(&mut cx, |view, _, _| {
                (
                    view.rows_scroll_for_test(),
                    view.counts_for_test(),
                    view.key_for_test(),
                    view.partial_rows_note_for_test(),
                )
            })
            .expect("the window is open");
        assert_eq!(counts, Some([0, 0, 0, 1500]));
        assert_eq!(key, ["column_0"]);
        assert!(note.is_some_and(|note| note.contains("1500 on the left (more may follow)")));

        let rows = cx.debug_bounds("COMPARE_ROWS").expect("the rows are drawn");
        assert!(
            rows.bottom() <= px(400.) && rows.size.height > px(60.),
            "the rows stand at {rows:?} in a window 400px high"
        );
        assert!(cx.debug_bounds("COMPARE_ROW-Unchanged-0").is_some());
        for delta in [
            gpui::point(px(0.), px(-100_000.)),
            gpui::point(px(-100_000.), px(0.)),
        ] {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: rows.center(),
                delta: gpui::ScrollDelta::Pixels(delta),
                ..Default::default()
            });
            cx.run_until_parked();
        }
        assert!(
            cx.debug_bounds("COMPARE_ROW-Unchanged-1499").is_some(),
            "the wheel reaches the last row"
        );
        let base = scroll.0.borrow().base_handle.clone();
        assert!(base.max_offset().x > px(0.));
        assert!(
            (base.offset().x + base.max_offset().x).abs() < px(1.),
            "the wheel reaches the last column: {:?} of {:?}",
            base.offset(),
            base.max_offset()
        );
    }
}
