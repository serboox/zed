use crate::log_reader::{Field, Level, LogEvent, LogLine, LogParser};
use collections::HashMap;
use terminal::ContentFromRow;

/// What a fresh read of the terminal turned out to be, relative to what was
/// read before.
#[derive(Debug, PartialEq, Eq)]
pub enum Advance {
    /// Nothing but the still-unfinished last line changed.
    Unchanged,
    /// These complete lines are new at the bottom.
    Appended(String),
    /// The text no longer continues what was read, so everything must be read
    /// again: the terminal was cleared, or scrolled every line that had been
    /// read out of its scrollback.
    Restarted(String),
}

/// How far back to look for the lines already read once the scrollback is full
/// and drops an old line for each new one, before the whole of it is read.
const ROWS_DROPPED_AT_MOST: usize = 512;

/// Finds the part of the terminal's text that has not been read yet.
///
/// The terminal keeps thousands of lines, but a program can only change the
/// ones on its screen. So the text read last time is kept from a little above
/// the screen down, and the next read starts there: what follows the kept text
/// is the only text the readers see.
///
/// Matching on text alone cannot separate a run of byte-identical lines from a
/// scroll through that run, so the least-scrolled reading is taken. A terminal
/// whose scrollback has filled up and is repeating one line exactly can
/// therefore under-count that line; nothing in the terminal's own text can tell
/// the two cases apart.
#[derive(Default)]
pub struct TerminalTail {
    last_read: Option<LastRead>,
}

struct LastRead {
    row: usize,
    /// The complete lines from `row` down.
    lines: String,
}

impl TerminalTail {
    /// Splits what `content_from_row` has into the complete lines that are new
    /// and the last, still-unfinished line. The unfinished line is never
    /// consumed, so a line the program is still writing is read again each time
    /// it grows.
    pub fn advance(
        &mut self,
        mut content_from_row: impl FnMut(usize) -> ContentFromRow,
    ) -> (Advance, String) {
        if let Some(last_read) = self.last_read.take()
            && !last_read.lines.is_empty()
        {
            let mut content = content_from_row(last_read.row);
            let mut new = lines_after_prefix(complete_lines(&content.text), &last_read.lines)
                .filter(|_| content.first_row == last_read.row)
                .map(Advance::of_new_lines);
            let looked_from = last_read.row.saturating_sub(ROWS_DROPPED_AT_MOST);
            for row in [looked_from, 0] {
                if new.is_some() || content.first_row == 0 {
                    break;
                }
                content = content_from_row(row);
                new = lines_after_last(complete_lines(&content.text), &last_read.lines)
                    .map(Advance::of_new_lines);
            }
            let advance = new.unwrap_or_else(|| {
                let lines = complete_lines(&content.text);
                lines_after_overlap(lines, &last_read.lines).map_or_else(
                    || Advance::Restarted(lines.to_string()),
                    Advance::of_new_lines,
                )
            });
            return (advance, self.remember(&content));
        }
        let content = content_from_row(0);
        let complete = complete_lines(&content.text);
        let advance = if complete.is_empty() {
            Advance::Unchanged
        } else {
            Advance::Restarted(complete.to_string())
        };
        (advance, self.remember(&content))
    }

    /// Keeps the lines the next read is matched against, and hands back the
    /// unfinished one.
    fn remember(&mut self, content: &ContentFromRow) -> String {
        let complete = complete_lines(&content.text);
        let on_screen = complete
            .get(content.resume_offset..)
            .filter(|lines| !lines.is_empty());
        self.last_read = Some(match on_screen {
            Some(lines) => LastRead {
                row: content.resume_row,
                lines: lines.to_string(),
            },
            // A cleared screen has nothing to match against, and the unfinished
            // line may be above it.
            None => LastRead {
                row: content.first_row,
                lines: complete.to_string(),
            },
        });
        without_trailing_blank_lines(&content.text)
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

impl Advance {
    fn of_new_lines(lines: &str) -> Self {
        if lines.is_empty() {
            Self::Unchanged
        } else {
            Self::Appended(lines.to_string())
        }
    }
}

fn complete_lines(content: &str) -> &str {
    without_trailing_blank_lines(content)
        .rsplit_once('\n')
        .map_or("", |(complete, _)| complete)
}

/// The lines below `read` where `lines` starts with it.
fn lines_after_prefix<'a>(lines: &'a str, read: &str) -> Option<&'a str> {
    let rest = lines.strip_prefix(read)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix('\n')
}

/// The lines below the end of `read` where `lines` starts somewhere inside it:
/// a terminal without a scrollback drops lines right off its screen.
fn lines_after_overlap<'a>(lines: &'a str, read: &str) -> Option<&'a str> {
    let line_starts = std::iter::once(0).chain(read.match_indices('\n').map(|(at, _)| at + 1));
    line_starts
        .filter(|start| *start < read.len())
        .find_map(|start| lines_after_prefix(lines, &read[start..]))
}

/// The lines below the last place where `lines` holds `read`.
fn lines_after_last<'a>(lines: &'a str, read: &str) -> Option<&'a str> {
    lines
        .rmatch_indices(read)
        .filter(|(at, _)| *at == 0 || lines[..*at].ends_with('\n'))
        .find_map(|(at, _)| lines_after_prefix(&lines[at..], read))
}

/// The terminal pads its screen with blank rows below the cursor, and those rows
/// fill in as output arrives. Dropping them keeps the read text a suffix-stable
/// stream, which is what lets the anchor above recognise it again.
fn without_trailing_blank_lines(content: &str) -> &str {
    let mut end = content.len();
    loop {
        let line_start = content[..end].rfind('\n').map(|at| at + 1).unwrap_or(0);
        if !content[line_start..end].trim().is_empty() {
            return &content[..end];
        }
        if line_start == 0 {
            return "";
        }
        end = line_start - 1;
    }
}

#[derive(Default)]
struct FieldTally {
    first_value: String,
    events_carrying_it: usize,
    varies: bool,
}

/// One rendered row: either a single line, or a run of consecutive events that
/// said the same thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Indices into the digest's lines, in arrival order. Never emptied, so the
    /// originals of a collapsed run stay reachable.
    pub lines: Vec<usize>,
}

impl Row {
    pub fn count(&self) -> usize {
        self.lines.len()
    }

    pub fn is_collapsed(&self) -> bool {
        self.lines.len() > 1
    }
}

/// Everything the lens knows about the output read so far.
#[derive(Default)]
pub struct LogDigest {
    lines: Vec<LogLine>,
    rows: Vec<Row>,
    parser: LogParser,
    tally: HashMap<String, FieldTally>,
    /// Field names in the order they were first seen, so the header does not
    /// reshuffle as more output arrives.
    field_order: Vec<String>,
    read_count: usize,
    tallied_upto: usize,
    grouped_upto: usize,
}

impl LogDigest {
    pub fn lines(&self) -> &[LogLine] {
        &self.lines
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn line(&self, at: usize) -> Option<&LogLine> {
        self.lines.get(at)
    }

    pub fn event(&self, at: usize) -> Option<&LogEvent> {
        match self.lines.get(at)? {
            LogLine::Read(event) => Some(event),
            LogLine::Raw(_) => None,
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.rows.clear();
        self.tally.clear();
        self.field_order.clear();
        self.read_count = 0;
        self.tallied_upto = 0;
        self.grouped_upto = 0;
        self.parser.reset();
    }

    pub fn read(&mut self, text: &str) {
        let changed = self.parser.read_into(text, &mut self.lines);
        self.retally(changed.clone());
        self.regroup(changed);
    }

    /// A field is folded once every event read so far carries it with the same
    /// value. Absence counts as disagreement, because a header claiming a value
    /// for a line that never said it would be a lie.
    pub fn folded_fields(&self) -> Vec<Field> {
        if self.read_count == 0 {
            return Vec::new();
        }
        self.field_order
            .iter()
            .filter_map(|name| {
                let tally = self.tally.get(name)?;
                (!tally.varies && tally.events_carrying_it == self.read_count).then(|| Field {
                    name: name.clone(),
                    value: tally.first_value.clone(),
                })
            })
            .collect()
    }

    pub fn is_folded(&self, name: &str) -> bool {
        self.read_count > 0
            && self
                .tally
                .get(name)
                .is_some_and(|tally| !tally.varies && tally.events_carrying_it == self.read_count)
    }

    /// The fields of one event that still belong on its row.
    pub fn unfolded_fields<'a>(&self, event: &'a LogEvent) -> Vec<&'a Field> {
        event
            .fields
            .iter()
            .filter(|field| !self.is_folded(&field.name))
            .collect()
    }

    /// What differed across a collapsed run, one phrase per field that varied.
    pub fn differences(&self, row: &Row) -> Vec<String> {
        if !row.is_collapsed() {
            return Vec::new();
        }
        let mut names = Vec::new();
        for at in &row.lines {
            let Some(event) = self.event(*at) else {
                continue;
            };
            for field in &event.fields {
                if !names.contains(&field.name) {
                    names.push(field.name.clone());
                }
            }
        }
        names
            .into_iter()
            .filter_map(|name| self.difference_for(row, &name))
            .collect()
    }

    fn difference_for(&self, row: &Row, name: &str) -> Option<String> {
        let values: Vec<&str> = row
            .lines
            .iter()
            .filter_map(|at| self.event(*at))
            .filter_map(|event| event.field(name))
            .collect();
        if values.len() < 2 || values.iter().all(|value| *value == values[0]) {
            return None;
        }
        let mut distinct: Vec<&str> = Vec::new();
        for value in &values {
            if !distinct.contains(value) {
                distinct.push(value);
            }
        }
        if let Some(numbers) = contiguous_range(&distinct) {
            return Some(format!("{name} {}–{}", numbers.0, numbers.1));
        }
        Some(format!("{name} {} values", distinct.len()))
    }

    fn retally(&mut self, changed: std::ops::Range<usize>) {
        // A block growing into a row that was already tallied reopens the
        // range, but its fields were counted the first time round.
        for at in changed.start.max(self.tallied_upto)..changed.end {
            let Some(LogLine::Read(event)) = self.lines.get(at) else {
                continue;
            };
            self.read_count += 1;
            let fields = event.fields.clone();
            for field in fields {
                match self.tally.get_mut(&field.name) {
                    Some(tally) => {
                        tally.events_carrying_it += 1;
                        tally.varies |= tally.first_value != field.value;
                    }
                    None => {
                        self.field_order.push(field.name.clone());
                        self.tally.insert(
                            field.name,
                            FieldTally {
                                first_value: field.value,
                                events_carrying_it: 1,
                                varies: false,
                            },
                        );
                    }
                }
            }
        }
        self.tallied_upto = changed.end.max(self.tallied_upto);
    }

    fn regroup(&mut self, changed: std::ops::Range<usize>) {
        for at in changed.start.max(self.grouped_upto)..changed.end {
            if self.joins_previous_row(at) {
                if let Some(row) = self.rows.last_mut() {
                    row.lines.push(at);
                    continue;
                }
            }
            self.rows.push(Row { lines: vec![at] });
        }
        self.grouped_upto = changed.end.max(self.grouped_upto);
    }

    /// A run collapses on level, caller and message: the three things that say
    /// "this is the same event again". Fields are deliberately not part of the
    /// key, since the one that differs is what the count summarises.
    fn joins_previous_row(&self, at: usize) -> bool {
        let Some(previous) = self.rows.last().and_then(|row| row.lines.last().copied()) else {
            return false;
        };
        if previous >= at {
            return false;
        }
        let (Some(event), Some(previous_event)) = (self.event(at), self.event(previous)) else {
            return false;
        };
        event.block.is_empty()
            && previous_event.block.is_empty()
            && event.level == previous_event.level
            && event.caller == previous_event.caller
            && event.message == previous_event.message
    }

    pub fn matches_filter(&self, row: &Row, threshold: Level, needle: &str) -> bool {
        let needle = needle.trim().to_lowercase();
        row.lines.iter().any(|at| match self.lines.get(*at) {
            Some(LogLine::Read(event)) => {
                event.level.is_none_or(|level| level >= threshold)
                    && (needle.is_empty() || event.message.to_lowercase().contains(&needle))
            }
            Some(LogLine::Raw(text)) => needle.is_empty() || text.to_lowercase().contains(&needle),
            None => false,
        })
    }
}

/// `Some((low, high))` when the values are integers covering every step from
/// `low` to `high` with nothing missing.
fn contiguous_range(values: &[&str]) -> Option<(i64, i64)> {
    if values.len() < 2 {
        return None;
    }
    let mut numbers: Vec<i64> = values
        .iter()
        .map(|value| value.trim().parse::<i64>().ok())
        .collect::<Option<Vec<i64>>>()?;
    numbers.sort_unstable();
    numbers.dedup();
    let low = *numbers.first()?;
    let high = *numbers.last()?;
    let span = high.checked_sub(low)?.checked_add(1)?;
    (span == numbers.len() as i64).then_some((low, high))
}
