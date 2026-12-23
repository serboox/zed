use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};

use super::query::{
    Condition, NumberField, NumberTest, Order, OrderField, Part, ScanBound, Select, TextField,
    TextTest,
};
use super::records::Message;
use super::values::{Opened, default_partition, may_stand_for_bytes};
use crate::provider::RowSink;

/// How many messages, and how much of them, a query looks at when it does not
/// say. A condition on the content cannot be answered by the brokers, so without
/// a bound a rare word would have the whole topic sent here.
const DEFAULT_MESSAGES: u64 = 200_000;
const DEFAULT_BYTES: u64 = 128 * 1024 * 1024;

const PARTITIONS_AT_A_TIME: usize = 8;
const FIRST_FETCH_BYTES: i32 = 128 * 1024;
const LARGEST_FETCH_BYTES: i32 = 4 * 1024 * 1024;
/// A window read backwards is held in memory whole before its last message, which
/// is the first one wanted, is known.
const WINDOW_BYTES: u64 = 4 * 1024 * 1024;
const WINDOW_MESSAGES: u64 = 20_000;
const FIRST_WINDOW: i64 = 50;
const WINDOW_GROWTH: i64 = 4;
/// `ORDER BY timestamp` knows its first row only after the last message was read, so
/// what may be a row is held until then.
const MOST_SORTED_BYTES: u64 = 256 * 1024 * 1024;
const ROWS_AT_A_TIME: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moment {
    Earliest,
    Latest,
    /// The first message that is not older than this.
    At(i64),
}

#[derive(Debug, Default)]
pub(crate) struct Fetched {
    pub(crate) messages: Vec<Message>,
    /// Where to go on, or `None` when there is nothing from here on.
    pub(crate) next_offset: Option<i64>,
    pub(crate) bytes: u64,
}

/// What a scan needs of a cluster.
#[async_trait]
pub(crate) trait MessageLog: Send + Sync {
    async fn partitions(&self, topic: &str) -> Result<Vec<i32>>;

    /// The offset of a moment in each partition. A partition where no message is
    /// that new is not in the answer.
    async fn offsets(
        &self,
        topic: &str,
        partitions: &[i32],
        moment: Moment,
    ) -> Result<BTreeMap<i32, i64>>;

    /// Messages from `offset` on, and maybe some before it: whole batches come.
    async fn fetch(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        max_bytes: i32,
    ) -> Result<Fetched>;
}

/// The offsets of one partition that a query has to look at, `end` not included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartitionRange {
    pub(crate) partition: i32,
    pub(crate) start: i64,
    pub(crate) end: i64,
    /// The first message newer than the time a query ends at. After it only late ones
    /// fit, and there may be some: a producer sets the time of a message itself.
    pub(crate) late_from: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) ranges: Vec<PartitionRange>,
    /// Where the default partitioner puts the key that is asked for.
    pub(crate) partition_of_the_key: Option<i32>,
}

/// The two ends that the conditions on `field` leave, both included.
fn bounds(conditions: &[Condition], field: NumberField) -> (i64, i64) {
    let mut low = i64::MIN;
    let mut high = i64::MAX;
    for condition in conditions {
        let Condition::Number(found, test) = condition else {
            continue;
        };
        if *found != field {
            continue;
        }
        let (test_low, test_high) = match test {
            NumberTest::Between(low, high) => (*low, *high),
            NumberTest::OneOf(numbers) => (
                numbers.iter().copied().min().unwrap_or(i64::MAX),
                numbers.iter().copied().max().unwrap_or(i64::MIN),
            ),
            NumberTest::NoneOf(_) => continue,
        };
        low = low.max(test_low);
        high = high.min(test_high);
    }
    (low, high)
}

/// The one key a query asks for. What is written the way bytes are shown may be
/// those bytes or that text, which have different partitions.
fn wanted_key(select: &Select) -> Option<&str> {
    select
        .conditions
        .iter()
        .find_map(|condition| match condition {
            Condition::Text(TextField::Whole(Part::Key), TextTest::OneOf(keys)) => {
                match keys.as_slice() {
                    [key] if !may_stand_for_bytes(key) => Some(key.as_str()),
                    _ => None,
                }
            }
            _ => None,
        })
}

/// Turns the conditions on the partition, the offset and the time into offsets,
/// which the brokers can find without reading. The ends are fixed here, so a scan
/// of a topic that is being written to ends.
pub(crate) async fn plan(log: &dyn MessageLog, select: &Select) -> Result<Plan> {
    let topic = &select.topic;
    let all = log.partitions(topic).await?;
    let mut partitions: Vec<i32> = all
        .iter()
        .copied()
        .filter(|partition| {
            select.conditions.iter().all(|condition| match condition {
                Condition::Number(NumberField::Partition, test) => {
                    test.accepts(i64::from(*partition))
                }
                _ => true,
            })
        })
        .collect();
    let home = wanted_key(select)
        .and_then(|key| default_partition(key.as_bytes(), i32::try_from(all.len()).ok()?));
    if select.key_partition_only {
        let Some(home) = home else {
            anyhow::bail!(
                "DEFAULT PARTITIONER goes with a condition on one key that is a text: key = 'abc'"
            );
        };
        partitions.retain(|partition| *partition == home);
    }
    let partition_of_the_key = home.filter(|home| {
        partitions.contains(home) && (partitions.len() > 1 || select.key_partition_only)
    });
    let (first_time, last_time) = bounds(&select.conditions, NumberField::Timestamp);
    let (first_offset, last_offset) = bounds(&select.conditions, NumberField::Offset);
    let nothing_fits = first_time > last_time || first_offset > last_offset || last_time < 0;
    if partitions.is_empty() || nothing_fits {
        return Ok(Plan {
            ranges: Vec::new(),
            partition_of_the_key,
        });
    }
    let earliest = log.offsets(topic, &partitions, Moment::Earliest);
    let latest = log.offsets(topic, &partitions, Moment::Latest);
    let (earliest, latest) = futures::try_join!(earliest, latest)?;
    // The brokers name the first message that is not older than a time, so whatever is
    // before it is older. Numbers below zero have meanings of their own in the protocol.
    let from = match first_time {
        time if time > 0 => Some(log.offsets(topic, &partitions, Moment::At(time)).await?),
        _ => None,
    };
    let to = match last_time.checked_add(1) {
        Some(time) => Some(log.offsets(topic, &partitions, Moment::At(time)).await?),
        None => None,
    };
    let ranges = partitions
        .iter()
        .filter_map(|partition| {
            let log_end = *latest.get(partition)?;
            let mut start = first_offset.max(*earliest.get(partition)?);
            let end = log_end.min(last_offset.saturating_add(1));
            if let Some(from) = &from {
                start = start.max(from.get(partition).copied().unwrap_or(log_end));
            }
            let late_from = to
                .as_ref()
                .and_then(|to| to.get(partition).copied())
                .unwrap_or(end);
            (start < end).then_some(PartitionRange {
                partition: *partition,
                start,
                end,
                late_from: late_from.clamp(start, end),
            })
        })
        .collect();
    Ok(Plan {
        ranges,
        partition_of_the_key,
    })
}

/// What has been looked at so far, and how much may be.
#[derive(Debug)]
struct Budget {
    messages: AtomicU64,
    bytes: AtomicU64,
    most_messages: AtomicU64,
    most_bytes: u64,
}

impl Budget {
    fn new(most_messages: u64, most_bytes: u64) -> Self {
        Self {
            messages: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            most_messages: AtomicU64::new(most_messages),
            most_bytes,
        }
    }

    fn spend(&self, messages: u64, bytes: u64) {
        self.messages.fetch_add(messages, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn is_spent(&self) -> bool {
        self.messages.load(Ordering::Relaxed) >= self.most_messages.load(Ordering::Relaxed)
            || self.bytes.load(Ordering::Relaxed) >= self.most_bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanReport {
    pub(crate) written: u64,
    pub(crate) scanned_messages: u64,
    pub(crate) scanned_bytes: u64,
    /// The scan stopped at its bound with some of the range not looked at, where
    /// more rows, or in a sorted answer other ones, may be.
    pub(crate) was_cut_short: bool,
    /// What was not looked at came after the time that the query ends at.
    pub(crate) only_late_ones_are_missing: bool,
    /// The one partition that was read, the one for the key: the query says so, or it
    /// had as many rows as were asked for.
    pub(crate) looked_only_in: Option<i32>,
    /// The rows came as they were written, and their times do not go down.
    pub(crate) times_go_up_and_down: bool,
}

/// How far a scan goes when the query does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// For somebody who waits for a page of rows.
    Grid { most_rows: u64 },
    /// Into a file: everything that fits, which is what was asked for.
    Export,
}

/// Reads the messages that a plan names and writes the ones that fit, in order.
pub(crate) async fn scan(
    log: &dyn MessageLog,
    select: &Select,
    plan: &Plan,
    purpose: Purpose,
    sink: &mut dyn RowSink,
) -> Result<ScanReport> {
    let names: Vec<String> = select
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    sink.write_columns(&names)?;
    let asked = select.limit.unwrap_or(u64::MAX);
    let (most_rows, most_messages, most_bytes) = match purpose {
        Purpose::Grid { most_rows } => (asked.min(most_rows), DEFAULT_MESSAGES, DEFAULT_BYTES),
        Purpose::Export => (asked, u64::MAX, u64::MAX),
    };
    let budget = match select.scan {
        ScanBound::Default => Budget::new(most_messages, most_bytes),
        ScanBound::Messages(messages) => Budget::new(messages, u64::MAX),
        ScanBound::Everything => Budget::new(u64::MAX, u64::MAX),
    };
    let mut merge = Merge {
        log,
        select,
        budget: &budget,
        most_rows,
        to_skip: select.skip,
        written: 0,
        last_time: None,
        times_go_up_and_down: false,
    };
    let is_sorted = select.order.field == OrderField::Timestamp;
    let mut sorted = Sorted::new(
        select.order.descending,
        most_rows.saturating_add(select.skip),
        MOST_SORTED_BYTES,
    );
    let stages = stages(select, plan);
    let whole = budget.most_messages.load(Ordering::Relaxed);
    let mut looked_only_in = plan
        .partition_of_the_key
        .filter(|_| select.key_partition_only);
    let mut reached_the_end = true;
    let mut only_late_ones_are_missing = true;
    for (number, stage) in stages.iter().enumerate() {
        let is_last = number + 1 == stages.len();
        // Half of the bound is kept for the other partitions, or a key that some
        // other partitioner placed would never be looked for there.
        let most = if stage.is_for_the_key && !is_last {
            whole / 2
        } else {
            whole
        };
        budget.most_messages.store(most, Ordering::Relaxed);
        let ranges = stage.ranges.clone();
        let reached = if is_sorted {
            merge.collect(ranges, &mut sorted).await?
        } else {
            merge.run(ranges, sink).await?
        };
        reached_the_end &= reached;
        only_late_ones_are_missing &= reached || stage.is_late;
        if !is_sorted && merge.written >= most_rows {
            if stage.is_for_the_key && !is_last && merge.written > 0 {
                looked_only_in = plan.partition_of_the_key;
            }
            break;
        }
    }
    if is_sorted {
        merge.write_sorted(sorted, sink).await?;
    }
    let was_cut_short = !reached_the_end && (is_sorted || merge.written < most_rows);
    Ok(ScanReport {
        written: merge.written,
        scanned_messages: budget.messages.load(Ordering::Relaxed),
        scanned_bytes: budget.bytes.load(Ordering::Relaxed),
        was_cut_short,
        only_late_ones_are_missing: was_cut_short && only_late_ones_are_missing,
        looked_only_in,
        times_go_up_and_down: merge.times_go_up_and_down,
    })
}

/// Ranges that are read together, one stage after the other.
struct Stage {
    ranges: Vec<PartitionRange>,
    is_for_the_key: bool,
    is_late: bool,
}

/// What most likely has the rows is read first, so that a bound is not used up on the
/// rest. An order by offset has to see all partitions at once.
fn stages(select: &Select, plan: &Plan) -> Vec<Stage> {
    if select.order.field == OrderField::Offset {
        return vec![Stage {
            ranges: plan.ranges.clone(),
            is_for_the_key: false,
            is_late: false,
        }];
    }
    let in_time = plan.ranges.iter().map(|range| PartitionRange {
        end: range.late_from,
        ..*range
    });
    let (for_the_key, others): (Vec<PartitionRange>, Vec<PartitionRange>) =
        in_time.partition(|range| Some(range.partition) == plan.partition_of_the_key);
    let late = plan
        .ranges
        .iter()
        .map(|range| PartitionRange {
            start: range.late_from,
            ..*range
        })
        .collect();
    [
        (for_the_key, true, false),
        (others, false, false),
        (late, false, true),
    ]
    .into_iter()
    .map(|(mut ranges, is_for_the_key, is_late)| {
        ranges.retain(|range| range.start < range.end);
        Stage {
            ranges,
            is_for_the_key,
            is_late,
        }
    })
    .filter(|stage| !stage.ranges.is_empty())
    .collect()
}

/// The first messages by their times among all that were added.
struct Sorted {
    /// The last one of them on top.
    messages: BinaryHeap<Placed>,
    descending: bool,
    most: u64,
    bytes: u64,
    most_bytes: u64,
}

struct Placed {
    /// The time, the partition and the offset, turned around where the last is first.
    place: (i64, i32, i64),
    message: Message,
}

impl PartialEq for Placed {
    fn eq(&self, other: &Self) -> bool {
        self.place == other.place
    }
}

impl Eq for Placed {}

impl PartialOrd for Placed {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Placed {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.place.cmp(&other.place)
    }
}

impl Sorted {
    fn new(descending: bool, most: u64, most_bytes: u64) -> Self {
        Self {
            messages: BinaryHeap::new(),
            descending,
            most,
            bytes: 0,
            most_bytes,
        }
    }

    fn add(&mut self, message: &Message) -> Result<()> {
        let place = if self.descending {
            (!message.timestamp, message.partition, !message.offset)
        } else {
            (message.timestamp, message.partition, message.offset)
        };
        let is_full = self.messages.len() as u64 >= self.most;
        if is_full && self.messages.peek().is_none_or(|last| last.place <= place) {
            return Ok(());
        }
        let message = on_its_own(message);
        self.bytes += size(&message);
        self.messages.push(Placed { place, message });
        if is_full && let Some(last) = self.messages.pop() {
            self.bytes -= size(&last.message);
        }
        if self.bytes > self.most_bytes {
            anyhow::bail!(
                "ORDER BY timestamp has to hold {} messages in memory, which are more than {} MB: narrow the range, add a smaller LIMIT, or leave ORDER BY out",
                self.messages.len(),
                self.most_bytes / (1024 * 1024)
            );
        }
        Ok(())
    }
}

/// A copy that does not keep the whole reply it came in.
fn on_its_own(message: &Message) -> Message {
    let copy = |bytes: &Option<Bytes>| bytes.as_deref().map(Bytes::copy_from_slice);
    Message {
        key: copy(&message.key),
        value: copy(&message.value),
        headers: message
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), copy(value)))
            .collect(),
        ..*message
    }
}

fn size(message: &Message) -> u64 {
    let length = |bytes: &Option<Bytes>| bytes.as_ref().map_or(0, Bytes::len);
    let headers: usize = message
        .headers
        .iter()
        .map(|(name, value)| name.len() + length(value))
        .sum();
    (size_of::<Placed>() + length(&message.key) + length(&message.value) + headers) as u64
}

struct Merge<'a> {
    log: &'a dyn MessageLog,
    select: &'a Select,
    budget: &'a Budget,
    most_rows: u64,
    to_skip: u64,
    written: u64,
    last_time: Option<i64>,
    times_go_up_and_down: bool,
}

/// One partition being read, from either end. The buffer has the messages that
/// passed the conditions, the first one to be written in front.
struct Cursor {
    partition: i32,
    start: i64,
    end: i64,
    buffer: VecDeque<Message>,
    window: i64,
    fetch_bytes: i32,
}

impl Cursor {
    fn is_read_to_the_end(&self) -> bool {
        self.start >= self.end
    }

    fn needs_more(&self) -> bool {
        self.buffer.is_empty() && !self.is_read_to_the_end()
    }
}

fn cursors_over(ranges: Vec<PartitionRange>, window: i64) -> Vec<Cursor> {
    ranges
        .into_iter()
        .map(|range| Cursor {
            partition: range.partition,
            start: range.start,
            end: range.end,
            buffer: VecDeque::new(),
            window,
            fetch_bytes: FIRST_FETCH_BYTES,
        })
        .collect()
}

impl Merge<'_> {
    /// Writes the messages of several partitions in one order. Each partition is
    /// read a piece at a time, and only when the next message in order may be in
    /// it. Returns whether everything was read or enough was written.
    async fn run(&mut self, ranges: Vec<PartitionRange>, sink: &mut dyn RowSink) -> Result<bool> {
        if self.written >= self.most_rows {
            return Ok(true);
        }
        let first_window = self.first_window(ranges.len());
        let mut cursors = cursors_over(ranges, first_window);
        loop {
            let (hungry, mut ready): (Vec<Cursor>, Vec<Cursor>) =
                cursors.into_iter().partition(Cursor::needs_more);
            ready.extend(self.refill_all(hungry).await?);
            cursors = ready;
            let is_spent = self.budget.is_spent();
            loop {
                let Some(cursor) = first_in_order(&mut cursors, self.select.order) else {
                    return Ok(cursors.iter().all(Cursor::is_read_to_the_end));
                };
                let Some(message) = cursor.buffer.pop_front() else {
                    break;
                };
                let needs_more = cursor.needs_more();
                self.write(&message, sink)?;
                if self.written >= self.most_rows {
                    return Ok(true);
                }
                if needs_more && !is_spent {
                    break;
                }
            }
            sink.ready_for_more().await?;
        }
    }

    /// Reads whole ranges, since any message may have any time. Returns whether
    /// everything was read.
    async fn collect(&self, ranges: Vec<PartitionRange>, sorted: &mut Sorted) -> Result<bool> {
        let mut cursors = cursors_over(ranges, FIRST_WINDOW);
        loop {
            cursors.retain(Cursor::needs_more);
            if cursors.is_empty() {
                return Ok(true);
            }
            if self.budget.is_spent() {
                return Ok(false);
            }
            cursors = self.refill_all(cursors).await?;
            for cursor in &mut cursors {
                for message in cursor.buffer.drain(..) {
                    sorted.add(&message)?;
                }
            }
        }
    }

    async fn write_sorted(&mut self, sorted: Sorted, sink: &mut dyn RowSink) -> Result<()> {
        let messages = sorted.messages.into_sorted_vec();
        for piece in messages.chunks(ROWS_AT_A_TIME) {
            for placed in piece {
                self.write(&placed.message, sink)?;
            }
            sink.ready_for_more().await?;
        }
        Ok(())
    }

    async fn refill_all(&self, cursors: Vec<Cursor>) -> Result<Vec<Cursor>> {
        futures::stream::iter(cursors)
            .map(|cursor| self.refill(cursor))
            .buffer_unordered(PARTITIONS_AT_A_TIME)
            .try_collect()
            .await
    }

    fn write(&mut self, message: &Message, sink: &mut dyn RowSink) -> Result<()> {
        if self.to_skip > 0 {
            self.to_skip -= 1;
            return Ok(());
        }
        let opened = Opened::new(message);
        let row: Vec<Option<String>> = self
            .select
            .columns
            .iter()
            .map(|column| opened.cell(&column.operand))
            .collect();
        sink.write_row(&row)?;
        self.written += 1;
        if self.select.order.field == OrderField::Arrival {
            self.times_go_up_and_down |= self
                .last_time
                .is_some_and(|last_time| last_time < message.timestamp);
            self.last_time = Some(message.timestamp);
        }
        Ok(())
    }

    /// Without a condition on the content every message is a row, and a share of
    /// the rows from each partition is about what will be needed.
    fn first_window(&self, partitions: usize) -> i64 {
        let every_message_fits = self
            .select
            .conditions
            .iter()
            .all(|condition| matches!(condition, Condition::Number(..)));
        if !every_message_fits {
            return FIRST_WINDOW;
        }
        let wanted = self.most_rows.saturating_add(self.to_skip);
        let share = (wanted / partitions.max(1) as u64).saturating_add(1);
        i64::try_from(share).map_or(FIRST_WINDOW, |share| share.min(FIRST_WINDOW))
    }

    async fn refill(&self, mut cursor: Cursor) -> Result<Cursor> {
        while cursor.needs_more() && !self.budget.is_spent() {
            if self.select.order.descending {
                self.read_window_before_the_end(&mut cursor).await?;
            } else {
                self.read_on_from_the_start(&mut cursor).await?;
            }
        }
        Ok(cursor)
    }

    async fn read_on_from_the_start(&self, cursor: &mut Cursor) -> Result<()> {
        let fetched = self
            .fetch(cursor.partition, cursor.start, cursor.fetch_bytes)
            .await?;
        self.keep_what_fits(&fetched, cursor.start, cursor.end, &mut cursor.buffer);
        cursor.start = match fetched.next_offset {
            Some(next) if next > cursor.start => next,
            _ => cursor.end,
        };
        cursor.fetch_bytes = larger_fetch(cursor.fetch_bytes);
        Ok(())
    }

    /// The brokers read forwards only, so the newest messages are found by reading
    /// the last few offsets, then the few before them, and so on.
    async fn read_window_before_the_end(&self, cursor: &mut Cursor) -> Result<()> {
        let window_start = cursor.end.saturating_sub(cursor.window).max(cursor.start);
        let mut position = window_start;
        let mut fetch_bytes = FIRST_FETCH_BYTES;
        let mut found = VecDeque::new();
        let mut messages = 0;
        let mut bytes = 0;
        while position < cursor.end {
            let fetched = self.fetch(cursor.partition, position, fetch_bytes).await?;
            messages += self.keep_what_fits(&fetched, position, cursor.end, &mut found);
            bytes += fetched.bytes;
            match fetched.next_offset {
                Some(next) if next > position => position = next,
                _ => break,
            }
            fetch_bytes = larger_fetch(fetch_bytes);
        }
        cursor.buffer = found.into_iter().rev().collect();
        cursor.window = next_window(cursor.end - window_start, messages, bytes);
        cursor.end = window_start;
        Ok(())
    }

    async fn fetch(&self, partition: i32, offset: i64, max_bytes: i32) -> Result<Fetched> {
        self.log
            .fetch(&self.select.topic, partition, offset, max_bytes)
            .await
    }

    /// Counts the messages between the two offsets and keeps the ones that pass.
    fn keep_what_fits(
        &self,
        fetched: &Fetched,
        start: i64,
        end: i64,
        kept: &mut VecDeque<Message>,
    ) -> u64 {
        let mut count = 0;
        for message in &fetched.messages {
            if !(start..end).contains(&message.offset) {
                continue;
            }
            count += 1;
            if Opened::new(message).passes(&self.select.conditions) {
                kept.push_back(message.clone());
            }
        }
        self.budget.spend(count, fetched.bytes);
        count
    }
}

fn larger_fetch(bytes: i32) -> i32 {
    bytes.saturating_mul(4).min(LARGEST_FETCH_BYTES)
}

/// How many offsets to go back next: as many as hold about [`WINDOW_BYTES`], going
/// by the last window, and more of them where the log has gaps.
fn next_window(window: i64, messages: u64, bytes: u64) -> i64 {
    let grown = window.max(1).saturating_mul(WINDOW_GROWTH);
    if messages == 0 {
        return grown;
    }
    let average = (bytes / messages).max(1);
    let wanted = (WINDOW_BYTES / average).clamp(1, WINDOW_MESSAGES);
    let offsets_for_a_message = (window.max(1) as u64 / messages).max(1);
    let offsets = wanted.saturating_mul(offsets_for_a_message);
    grown.min(i64::try_from(offsets).unwrap_or(i64::MAX))
}

/// The partition whose next message comes first. Within a partition the messages
/// stay as they were written, whatever times their producers gave them.
fn first_in_order(cursors: &mut [Cursor], order: Order) -> Option<&mut Cursor> {
    let place = |cursor: &Cursor| {
        let message = cursor.buffer.front()?;
        let place = match order.field {
            OrderField::Arrival | OrderField::Timestamp => message.timestamp,
            OrderField::Offset => message.offset,
        };
        Some((place, message.partition))
    };
    let waiting = cursors
        .iter()
        .enumerate()
        .filter_map(|(index, cursor)| Some((index, place(cursor)?)));
    let first = if order.descending {
        waiting.max_by_key(|(_, (place, partition))| (*place, Reverse(*partition)))
    } else {
        waiting.min_by_key(|(_, place)| *place)
    };
    let (index, _) = first?;
    cursors.get_mut(index)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::super::query::{Now, Statement, parse};
    use super::*;
    use crate::document_rows::CollectedRows;

    /// A topic in memory. Messages come in batches of a few, as from a broker.
    #[derive(Default)]
    pub(crate) struct MemoryLog {
        pub(crate) partitions: BTreeMap<i32, Vec<Message>>,
        batch: usize,
        fetches: Mutex<Vec<(i32, i64)>>,
    }

    impl MemoryLog {
        pub(crate) fn new(partitions: i32) -> Self {
            Self {
                partitions: (0..partitions).map(|id| (id, Vec::new())).collect(),
                batch: 3,
                fetches: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn add(&mut self, partition: i32, timestamp: i64, key: &str, value: &str) {
            let messages = self.partitions.entry(partition).or_default();
            let offset = messages.last().map_or(0, |last| last.offset + 1);
            messages.push(Message {
                partition,
                offset,
                timestamp,
                key: Some(Bytes::copy_from_slice(key.as_bytes())),
                value: Some(Bytes::copy_from_slice(value.as_bytes())),
                headers: Vec::new(),
            });
        }

        fn fetched_partitions(&self) -> Vec<i32> {
            let mut partitions: Vec<i32> = self
                .fetches
                .lock()
                .expect("not poisoned")
                .iter()
                .map(|(partition, _)| *partition)
                .collect();
            partitions.sort_unstable();
            partitions.dedup();
            partitions
        }
    }

    #[async_trait]
    impl MessageLog for MemoryLog {
        async fn partitions(&self, _topic: &str) -> Result<Vec<i32>> {
            Ok(self.partitions.keys().copied().collect())
        }

        async fn offsets(
            &self,
            _topic: &str,
            partitions: &[i32],
            moment: Moment,
        ) -> Result<BTreeMap<i32, i64>> {
            Ok(partitions
                .iter()
                .filter_map(|partition| {
                    let messages = self.partitions.get(partition)?;
                    let offset = match moment {
                        Moment::Earliest => messages.first().map_or(0, |first| first.offset),
                        Moment::Latest => messages.last().map_or(0, |last| last.offset + 1),
                        Moment::At(time) => {
                            assert!(time >= 0, "the protocol reads {time} in its own way");
                            messages
                                .iter()
                                .find(|message| message.timestamp >= time)?
                                .offset
                        }
                    };
                    Some((*partition, offset))
                })
                .collect())
        }

        async fn fetch(
            &self,
            _topic: &str,
            partition: i32,
            offset: i64,
            _max_bytes: i32,
        ) -> Result<Fetched> {
            self.fetches
                .lock()
                .expect("not poisoned")
                .push((partition, offset));
            let messages = self.partitions.get(&partition).expect("it is there");
            let Some(place) = messages.iter().position(|message| message.offset >= offset) else {
                return Ok(Fetched::default());
            };
            let batch_start = place - place % self.batch;
            let batch: Vec<Message> = messages
                .iter()
                .skip(batch_start)
                .take(self.batch)
                .cloned()
                .collect();
            Ok(Fetched {
                next_offset: batch.last().map(|last| last.offset + 1),
                bytes: batch.len() as u64 * 100,
                messages: batch,
            })
        }
    }

    fn select(text: &str) -> Select {
        match parse(text, Now(1_000_000)) {
            Ok(Statement::Select(select)) => select,
            other => panic!("{text} was read as {other:?}"),
        }
    }

    async fn run(log: &MemoryLog, text: &str, purpose: Purpose) -> (Vec<String>, ScanReport) {
        let select = select(text);
        let plan = plan(log, &select).await.expect("it is planned");
        let mut rows = CollectedRows::default();
        let report = scan(log, &select, &plan, purpose, &mut rows)
            .await
            .expect("it is scanned");
        let rows = rows
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|cell| cell.unwrap_or_else(|| "NULL".to_string()))
                    .collect::<Vec<_>>()
                    .join(":")
            })
            .collect();
        (rows, report)
    }

    const GRID: Purpose = Purpose::Grid { most_rows: 500 };

    /// Three partitions written in turn: message `n` is in partition `n % 3` at
    /// time `n * 10`.
    fn in_turn(count: i64) -> MemoryLog {
        let mut log = MemoryLog::new(3);
        for number in 0..count {
            log.add(
                (number % 3) as i32,
                number * 10,
                &format!("k{number}"),
                &format!("v{number}"),
            );
        }
        log
    }

    fn values(numbers: impl Iterator<Item = i64>) -> Vec<String> {
        numbers.map(|number| format!("v{number}")).collect()
    }

    #[tokio::test]
    async fn the_newest_messages_of_all_partitions_come_first() {
        let log = in_turn(1_000);
        let (rows, report) = run(&log, "SELECT value FROM t LIMIT 100", GRID).await;
        assert_eq!(rows, values((900..1_000).rev()));
        assert_eq!(report.written, 100);
        assert!(!report.was_cut_short);
        assert!(
            report.scanned_messages < 400,
            "a hundred rows took {} messages",
            report.scanned_messages
        );
    }

    #[tokio::test]
    async fn every_order_gives_every_message_once() {
        let log = in_turn(200);
        for (order, expected) in [
            ("", values((0..200).rev())),
            ("ORDER BY timestamp", values(0..200)),
            ("ORDER BY timestamp DESC", values((0..200).rev())),
        ] {
            let (rows, report) = run(&log, &format!("SELECT value FROM t {order}"), GRID).await;
            assert_eq!(rows, expected, "{order}");
            assert_eq!(report.scanned_messages, 200);
            assert!(!report.was_cut_short);
        }
        let (rows, _) = run(
            &log,
            "SELECT offset, partition FROM t ORDER BY offset DESC LIMIT 4",
            GRID,
        )
        .await;
        assert_eq!(rows, ["66:0", "66:1", "65:0", "65:1"]);
    }

    #[tokio::test]
    async fn pages_follow_each_other() {
        let log = in_turn(300);
        let mut all = Vec::new();
        for page in 0..4 {
            let text = format!("SELECT value FROM t LIMIT 80 OFFSET {}", page * 80);
            all.extend(run(&log, &text, GRID).await.0);
        }
        assert_eq!(all, values((0..300).rev()));
    }

    #[tokio::test]
    async fn a_partition_with_old_messages_does_not_push_in_front() {
        let mut log = MemoryLog::new(2);
        for number in 0..50 {
            log.add(0, number, "old", &format!("v{number}"));
            log.add(1, 1_000 + number, "new", &format!("v{}", 1_000 + number));
        }
        let (rows, _) = run(&log, "SELECT value FROM t LIMIT 60", GRID).await;
        assert_eq!(rows, values((1_000..1_050).rev().chain((40..50).rev())));
    }

    #[tokio::test]
    async fn times_and_offsets_become_ranges_where_that_is_safe() {
        let log = in_turn(3_000);
        for (condition, expected, scanned) in [
            // What was written after the time may still be older than it.
            (
                "timestamp >= 1000 AND timestamp < 1100",
                values((100..110).rev()),
                2_900,
            ),
            (
                "timestamp BETWEEN 1000 AND 1100",
                values((100..111).rev()),
                2_900,
            ),
            ("timestamp = 500", values(50..51), 2_950),
            ("timestamp < 30", values((0..3).rev()), 3_000),
            ("timestamp > 29980", values(2_999..3_000), 1),
            ("timestamp > 99999999", Vec::new(), 0),
            ("timestamp < 0", Vec::new(), 0),
            ("partition = 1 AND offset = 10", values(31..32), 1),
            ("offset >= 999", values((2_997..3_000).rev()), 3),
            (
                "partition IN (0, 2) AND offset < 1",
                values([2, 0].into_iter()),
                2,
            ),
            ("partition = 9", Vec::new(), 0),
            ("offset > 5 AND offset < 3", Vec::new(), 0),
        ] {
            let text = format!("SELECT value FROM t WHERE {condition}");
            let (rows, report) = run(&log, &text, GRID).await;
            assert_eq!(rows, expected, "{condition}");
            assert_eq!(report.scanned_messages, scanned, "{condition}");
            assert!(!report.was_cut_short);
        }
        let (rows, report) = run(
            &log,
            "SELECT value FROM t WHERE timestamp < 1100 LIMIT 5",
            GRID,
        )
        .await;
        assert_eq!(rows, values((105..110).rev()));
        assert!(
            report.scanned_messages < 100,
            "the likely offsets are read first: {report:?}"
        );
    }

    /// One partition where the times jump: the newest message is in the middle, and
    /// one of the oldest came last but one.
    fn out_of_order() -> MemoryLog {
        let mut log = MemoryLog::new(1);
        for time in [10, 20, 9_000, 1_000, 15, 2_000] {
            log.add(0, time, "k", &format!("at {time}"));
        }
        log
    }

    #[tokio::test]
    async fn a_late_message_is_not_lost_behind_the_end_of_the_time() {
        let log = out_of_order();
        for (rest, expected) in [
            ("timestamp < 100", vec!["at 20", "at 10", "at 15"]),
            ("timestamp BETWEEN 12 AND 18", vec!["at 15"]),
            (
                "timestamp < 100 ORDER BY timestamp",
                vec!["at 10", "at 15", "at 20"],
            ),
            (
                "timestamp < 100 ORDER BY offset DESC",
                vec!["at 15", "at 20", "at 10"],
            ),
        ] {
            let text = format!("SELECT value FROM t WHERE {rest}");
            assert_eq!(run(&log, &text, GRID).await.0, expected, "{rest}");
            assert_eq!(
                run(&log, &text, Purpose::Export).await.0,
                expected,
                "{rest}"
            );
        }
    }

    #[tokio::test]
    async fn a_bound_that_leaves_out_only_late_messages_is_told_apart() {
        let log = in_turn(9_000);
        let text = "SELECT value FROM t WHERE timestamp < 300 SCAN 200";
        let (rows, report) = run(&log, text, GRID).await;
        assert_eq!(rows, values((0..30).rev()));
        assert!(report.was_cut_short && report.only_late_ones_are_missing);
        let text = "SELECT value FROM t WHERE timestamp < 80000 AND value = 'v1' SCAN 200";
        let (_, report) = run(&log, text, GRID).await;
        assert!(report.was_cut_short && !report.only_late_ones_are_missing);
    }

    #[tokio::test]
    async fn an_order_by_time_is_kept_within_a_partition_as_well() {
        let log = out_of_order();
        for (rest, expected) in [
            ("ORDER BY timestamp DESC LIMIT 2", ["at 9000", "at 2000"]),
            ("ORDER BY timestamp LIMIT 2", ["at 10", "at 15"]),
            ("ORDER BY timestamp LIMIT 2 OFFSET 2", ["at 20", "at 1000"]),
        ] {
            let (rows, report) = run(&log, &format!("SELECT value FROM t {rest}"), GRID).await;
            assert_eq!(rows, expected, "{rest}");
            assert!(!report.was_cut_short && !report.times_go_up_and_down);
        }
        let (rows, report) = run(&log, "SELECT value FROM t LIMIT 2", GRID).await;
        assert_eq!(rows, ["at 2000", "at 15"], "as they were written");
        assert!(!report.times_go_up_and_down);
        let (_, report) = run(&log, "SELECT value FROM t", GRID).await;
        assert!(report.times_go_up_and_down);
    }

    #[tokio::test]
    async fn a_sorted_answer_says_when_not_everything_was_sorted() {
        let log = in_turn(9_000);
        let text = "SELECT value FROM t ORDER BY timestamp DESC LIMIT 5 SCAN 300";
        let (rows, report) = run(&log, text, GRID).await;
        assert_eq!(rows, values((8_995..9_000).rev()));
        assert!(report.was_cut_short, "newer ones may be further back");
    }

    #[test]
    fn what_is_sorted_is_bounded_in_memory() {
        let message = |timestamp| Message {
            partition: 0,
            offset: timestamp,
            timestamp,
            key: None,
            value: Some(Bytes::from(vec![0; 1024])),
            headers: Vec::new(),
        };
        let mut few = Sorted::new(false, 3, 8 * 1024);
        for time in (0..100).rev() {
            few.add(&message(time)).expect("three are held");
        }
        let times: Vec<i64> = few
            .messages
            .into_sorted_vec()
            .iter()
            .map(|placed| placed.message.timestamp)
            .collect();
        assert_eq!(times, [0, 1, 2]);
        let mut many = Sorted::new(false, 100, 8 * 1024);
        let outcome = (0..100).try_for_each(|time| many.add(&message(time)));
        let error = outcome.expect_err("they do not fit").to_string();
        assert!(error.contains("ORDER BY timestamp"), "{error}");
    }

    #[tokio::test]
    async fn gaps_in_the_log_are_passed() {
        let mut log = MemoryLog::new(1);
        log.partitions.insert(
            0,
            [5, 6, 1_000, 1_000_000, 50_000_000]
                .into_iter()
                .map(|offset| super::super::records::tests::message(offset, None, Some("x")))
                .collect(),
        );
        let (rows, report) = run(&log, "SELECT offset FROM t", GRID).await;
        assert_eq!(rows, ["50000000", "1000000", "1000", "6", "5"]);
        assert!(!report.was_cut_short);
        let fetches = log.fetches.lock().expect("not poisoned").len();
        assert!(fetches < 40, "{fetches} requests for five messages");
        let (rows, _) = run(&log, "SELECT offset FROM t ORDER BY offset", GRID).await;
        assert_eq!(rows, ["5", "6", "1000", "1000000", "50000000"]);
    }

    #[tokio::test]
    async fn a_scan_stops_at_its_bound_and_says_so() {
        let log = in_turn(9_000);
        let (rows, report) = run(
            &log,
            "SELECT value FROM t WHERE value LIKE '%nowhere%' SCAN 1000",
            GRID,
        )
        .await;
        assert!(rows.is_empty());
        assert!(report.was_cut_short);
        assert!(
            (1_000..5_000).contains(&report.scanned_messages),
            "{report:?}"
        );
        let (rows, report) = run(
            &log,
            "SELECT value FROM t WHERE value = 'v17' SCAN ALL",
            GRID,
        )
        .await;
        assert_eq!(rows, ["v17"]);
        assert!(!report.was_cut_short);
        assert_eq!(report.scanned_messages, 9_000);
        let (_, report) = run(&log, "SELECT value FROM t LIMIT 5 SCAN 10", GRID).await;
        assert!(!report.was_cut_short, "there were enough rows");
    }

    #[tokio::test]
    async fn an_export_has_no_bound_but_the_one_it_is_given() {
        let log = in_turn(3_000);
        let (rows, report) = run(&log, "SELECT value FROM t", Purpose::Export).await;
        assert_eq!(rows, values((0..3_000).rev()));
        assert!(!report.was_cut_short);
        let (rows, _) = run(&log, "SELECT value FROM t LIMIT 700", Purpose::Export).await;
        assert_eq!(rows.len(), 700);
        let (rows, _) = run(&log, "SELECT value FROM t", GRID).await;
        assert_eq!(rows.len(), 500);
    }

    #[tokio::test]
    async fn a_key_is_looked_for_in_every_partition_and_first_in_its_own() {
        let mut log = MemoryLog::new(8);
        let home = default_partition(b"abc", 8).expect("there are partitions");
        for partition in 0..8 {
            for number in 0..20 {
                log.add(partition, number, "other", "x");
            }
        }
        log.add(home, 100, "abc", "at home");
        log.add((home + 1) % 8, 200, "abc", "elsewhere");
        let first_partition = |log: &MemoryLog| {
            let mut fetches = log.fetches.lock().expect("not poisoned");
            let first = fetches.first().map(|(partition, _)| *partition);
            fetches.clear();
            first
        };
        let (rows, report) = run(&log, "SELECT value FROM t WHERE key = 'abc'", GRID).await;
        assert_eq!(rows, ["at home", "elsewhere"]);
        assert_eq!(report.looked_only_in, None);
        assert!(!report.was_cut_short);
        assert_eq!(first_partition(&log), Some(home));

        let text = "SELECT value FROM t WHERE key = 'abc' ORDER BY timestamp DESC LIMIT 1";
        let (rows, report) = run(&log, text, GRID).await;
        assert_eq!(rows, ["elsewhere"]);
        assert_eq!(report.looked_only_in, None);
        first_partition(&log);

        for rest in ["DEFAULT PARTITIONER", "LIMIT 1"] {
            let text = format!("SELECT value FROM t WHERE key = 'abc' {rest}");
            let (rows, report) = run(&log, &text, GRID).await;
            assert_eq!(rows, ["at home"], "{rest}");
            assert_eq!(report.looked_only_in, Some(home), "{rest}");
            assert_eq!(log.fetched_partitions(), [home], "{rest}");
        }
    }

    #[tokio::test]
    async fn the_partition_of_a_key_needs_a_key() {
        let log = MemoryLog::new(2);
        for rest in [
            "DEFAULT PARTITIONER",
            "WHERE key LIKE 'a%' DEFAULT PARTITIONER",
            "WHERE key = '0xff' DEFAULT PARTITIONER",
        ] {
            let select = select(&format!("SELECT * FROM t {rest}"));
            let error = plan(&log, &select).await.expect_err("there is no key");
            assert!(error.to_string().contains("DEFAULT PARTITIONER"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_key_that_another_partitioner_placed_is_found_as_well() {
        let mut log = MemoryLog::new(8);
        let home = default_partition(b"abc", 8).expect("there are partitions");
        log.add(home, 1, "other", "x");
        log.add((home + 3) % 8, 2, "abc", "elsewhere");
        let (rows, report) = run(&log, "SELECT value FROM t WHERE key = 'abc'", GRID).await;
        assert_eq!(rows, ["elsewhere"]);
        assert_eq!(report.looked_only_in, None);
        // Such a text may be the bytes or the text itself.
        let select = select("SELECT * FROM t WHERE key = '0xff'");
        let plan = plan(&log, &select).await.expect("it is planned");
        assert_eq!(plan.partition_of_the_key, None);
    }

    #[tokio::test]
    async fn an_empty_topic_has_columns_and_no_rows() {
        let log = MemoryLog::new(2);
        let select = select("SELECT * FROM t");
        let plan = plan(&log, &select).await.expect("it is planned");
        let mut rows = CollectedRows::default();
        let report = scan(&log, &select, &plan, GRID, &mut rows)
            .await
            .expect("it is scanned");
        assert_eq!(rows.columns.len(), 6);
        assert!(rows.rows.is_empty());
        assert!(!report.was_cut_short);
    }

    #[test]
    fn a_window_grows_until_it_is_heavy() {
        assert_eq!(next_window(50, 50, 5_000), 200);
        assert_eq!(next_window(50, 0, 0), 200);
        // Messages of a megabyte: four of them are enough.
        assert_eq!(next_window(50, 50, 50 * 1024 * 1024), 4);
        assert_eq!(next_window(20_000, 20_000, 200_000), 20_000);
        // One message in a thousand offsets.
        assert_eq!(next_window(100_000, 100, 10_000), 400_000);
        assert_eq!(next_window(i64::MAX, 0, 0), i64::MAX);
    }
}
