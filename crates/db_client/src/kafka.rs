mod auth;
mod query;
mod records;
mod scan;
mod values;
mod wire;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::future::{AbortHandle, Abortable};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::document_rows::CollectedRows;
use crate::interrupt::{Interrupt, Interrupted, StatementCancelled, StatementTracker};
use crate::provider::{DbProvider, RowSink};
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};

use query::{Now, Order, OrderField, ScanBound, Select, Statement};
use scan::{MessageLog as _, Moment, Plan, Purpose, ScanReport};
use wire::{Cluster, Security, TopicInfo};

/// The one entry of the tree: topics belong to the cluster and to nothing below it.
const CLUSTER: &str = "cluster";
/// How the note about a scan that stopped at its bound begins.
const CUT_SHORT: &str = "Scanned";
/// The notes of this many statements wait for whoever shows the results.
const NOTES_KEPT: usize = 16;

/// Reads a cluster of Apache Kafka. It cannot write: the requests that produce,
/// commit, create or delete are not among those the client knows.
pub struct KafkaProvider {
    cluster: Cluster,
    statements: StatementTracker,
    /// What is running, by the tag of its statement. Dropping a scan closes the
    /// connections it reads from, which is all there is to stop.
    running: Mutex<HashMap<String, AbortHandle>>,
    /// What there is to say about the results of the last statements.
    notes: Mutex<VecDeque<(String, String)>>,
    /// The offsets that the first page of a query was read from. The next pages
    /// skip what was shown already, and messages that came since would shift them.
    first_page: Mutex<Option<(String, Arc<Plan>)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Refuses a text whose first word is not one of those that read. What else may be
/// wrong with it is for the provider to say, which knows no request that writes.
pub fn check_read_only(text: &str) -> Result<()> {
    query::check_first_word(text)
}

/// The same connection with the first of its brokers alone: a tunnel leads to one.
pub fn with_one_broker(config: &ConnectionConfig) -> Result<ConnectionConfig> {
    let first = wire::parse_addresses(&config.host, config.port)?
        .into_iter()
        .next()
        .context("There is no address of a broker")?;
    Ok(ConnectionConfig {
        host: first.host,
        port: first.port,
        ..config.clone()
    })
}

/// The part of `query` that is on one page of the grid, for [`DatabaseDriver::page_query`].
pub(crate) fn page_query(query: &str, limit: usize, offset: usize) -> Option<String> {
    query::page(query, limit, offset)
}

impl KafkaProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let provider = Self {
            cluster: Cluster::new(
                wire::parse_addresses(&config.host, config.port)?,
                Security::new(config)?,
            ),
            statements: StatementTracker::new(),
            running: Mutex::new(HashMap::new()),
            notes: Mutex::new(VecDeque::new()),
            first_page: Mutex::new(None),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to Apache Kafka")?;
        Ok(provider)
    }

    async fn run(&self, sql: &str, purpose: Purpose, sink: &mut dyn RowSink) -> Result<u64> {
        let running = self.statements.start(self.statements.arrive())?;
        let (handle, registration) = AbortHandle::new_pair();
        let _registered = Registered::new(self, running.tag(), handle);
        // A stop that came before the handle was there has found nothing to drop.
        if running.was_cancelled() {
            return Err(StatementCancelled.into());
        }
        match Abortable::new(self.answer(sql, purpose, sink), registration).await {
            Ok(written) => written,
            Err(_) => Err(StatementCancelled.into()),
        }
    }

    async fn answer(&self, sql: &str, purpose: Purpose, sink: &mut dyn RowSink) -> Result<u64> {
        match query::parse(sql, Now::from_the_clock())? {
            Statement::Select(select) => self.select(sql, &select, purpose, sink).await,
            Statement::Explain(select) => self.explain(&select, sink).await,
            Statement::ShowTopics { with_internal } => {
                let topics = self.cluster.topics(None).await?;
                let rows = topics
                    .iter()
                    .filter(|topic| with_internal || !is_internal(topic))
                    .map(|topic| {
                        vec![
                            Some(topic.name.clone()),
                            Some(topic.partitions.len().to_string()),
                            Some(replication_factor(topic).to_string()),
                            Some(is_internal(topic).to_string()),
                        ]
                    });
                write_table(
                    sink,
                    &["topic", "partitions", "replication_factor", "internal"],
                    rows,
                )
            }
            Statement::ShowConsumerGroups => {
                let groups = self.cluster.consumer_groups().await?;
                let rows = groups.into_iter().map(|group| {
                    vec![
                        Some(group.name),
                        Some(group.state).filter(|state| !state.is_empty()),
                        Some(group.protocol_type).filter(|kind| !kind.is_empty()),
                    ]
                });
                write_table(sink, &["consumer_group", "state", "protocol_type"], rows)
            }
            Statement::ShowConsumerGroup(group) => {
                let rows = self.lag(&group).await?;
                write_table(
                    sink,
                    &[
                        "topic",
                        "partition",
                        "committed_offset",
                        "end_offset",
                        "lag",
                    ],
                    rows.into_iter(),
                )
            }
            Statement::ShowConfiguration(topic) => {
                let settings = self.cluster.settings(&topic).await?;
                let rows = settings.into_iter().map(|setting| {
                    vec![
                        Some(setting.name),
                        setting.value,
                        Some(setting.is_set_on_the_topic.to_string()),
                    ]
                });
                write_table(sink, &["name", "value", "set_on_the_topic"], rows)
            }
            Statement::Describe(topic) => {
                let details = self.partition_details(&topic).await?;
                let rows = details.iter().map(|partition| {
                    vec![
                        Some(partition.id.to_string()),
                        (partition.leader >= 0).then(|| partition.leader.to_string()),
                        Some(joined(&partition.replicas)),
                        Some(joined(&partition.in_sync)),
                        partition.first_offset.map(|offset| offset.to_string()),
                        partition.end_offset.map(|offset| offset.to_string()),
                        partition.messages().map(|messages| messages.to_string()),
                    ]
                });
                write_table(
                    sink,
                    &[
                        "partition",
                        "leader",
                        "replicas",
                        "in_sync_replicas",
                        "first_offset",
                        "end_offset",
                        "messages",
                    ],
                    rows,
                )
            }
        }
    }

    async fn select(
        &self,
        sql: &str,
        select: &Select,
        purpose: Purpose,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let plan = self.plan_of_the_page(sql, select).await?;
        let report = scan::scan(&self.cluster, select, &plan, purpose, sink).await?;
        // A file with a part of the rows would pass for the whole.
        if purpose == Purpose::Export
            && report.was_cut_short
            && let ScanBound::Messages(messages) = select.scan
        {
            anyhow::bail!(
                "The export stopped after {} messages because of SCAN {messages}, and the range has more",
                report.scanned_messages
            );
        }
        for note in notes_about(select, &report) {
            let mut notes = lock(&self.notes);
            notes.push_back((sql.to_string(), note));
            while notes.len() > NOTES_KEPT {
                notes.pop_front();
            }
        }
        Ok(report.written)
    }

    async fn plan_of_the_page(&self, sql: &str, select: &Select) -> Result<Arc<Plan>> {
        let query = query::without_page(sql);
        if select.skip > 0
            && let Some((first, plan)) = lock(&self.first_page).as_ref()
            && Some(first.as_str()) == query
        {
            return Ok(plan.clone());
        }
        let plan = Arc::new(scan::plan(&self.cluster, select).await?);
        *lock(&self.first_page) = query.map(|query| (query.to_string(), plan.clone()));
        Ok(plan)
    }

    /// Which offsets of which partitions a query would read.
    async fn explain(&self, select: &Select, sink: &mut dyn RowSink) -> Result<u64> {
        let plan = scan::plan(&self.cluster, select).await?;
        let lines = plan_lines(select, &plan)
            .into_iter()
            .map(|line| vec![Some(line)]);
        write_table(sink, &["plan"], lines)
    }

    async fn lag(&self, group: &str) -> Result<Vec<Vec<Option<String>>>> {
        let committed = self.cluster.committed_offsets(group).await?;
        let mut partitions: HashMap<&str, Vec<i32>> = HashMap::new();
        for offset in &committed {
            partitions
                .entry(&offset.topic)
                .or_default()
                .push(offset.partition);
        }
        let ends =
            futures::future::join_all(partitions.iter().map(|(topic, partitions)| async move {
                let ends = self
                    .cluster
                    .offsets(topic, partitions, Moment::Latest)
                    .await;
                (*topic, ends)
            }))
            .await;
        let mut end_offsets = HashMap::new();
        for (topic, ends) in ends {
            match ends {
                Ok(ends) => {
                    end_offsets.insert(topic, ends);
                }
                // A group remembers topics that have been deleted since.
                Err(error) => log::info!("no end offsets for {topic}: {error:#}"),
            }
        }
        Ok(committed
            .iter()
            .map(|offset| {
                let end = end_offsets
                    .get(offset.topic.as_str())
                    .and_then(|ends| ends.get(&offset.partition))
                    .copied();
                vec![
                    Some(offset.topic.clone()),
                    Some(offset.partition.to_string()),
                    Some(offset.offset.to_string()),
                    end.map(|end| end.to_string()),
                    end.map(|end| (end - offset.offset).max(0).to_string()),
                ]
            })
            .collect())
    }

    async fn partition_details(&self, topic: &str) -> Result<Vec<PartitionDetails>> {
        let info = self.cluster.topic(topic).await?;
        // A partition without a leader has no offsets to tell, and must not hide
        // the others.
        let with_leader: Vec<i32> = info
            .partitions
            .iter()
            .filter(|partition| partition.leader >= 0)
            .map(|partition| partition.id)
            .collect();
        let first = self
            .cluster
            .offsets(topic, &with_leader, Moment::Earliest)
            .await?;
        let end = self
            .cluster
            .offsets(topic, &with_leader, Moment::Latest)
            .await?;
        Ok(info
            .partitions
            .iter()
            .map(|partition| PartitionDetails {
                id: partition.id,
                leader: partition.leader,
                replicas: partition.replicas.clone(),
                in_sync: partition.in_sync.clone(),
                first_offset: first.get(&partition.id).copied(),
                end_offset: end.get(&partition.id).copied(),
            })
            .collect())
    }
}

/// Keeps the handle of a statement where [`DbProvider::interrupt`] finds it, for
/// as long as the statement runs, however it ends.
struct Registered<'a> {
    provider: &'a KafkaProvider,
    tag: String,
}

impl<'a> Registered<'a> {
    fn new(provider: &'a KafkaProvider, tag: &str, handle: AbortHandle) -> Self {
        lock(&provider.running).insert(tag.to_string(), handle);
        Self {
            provider,
            tag: tag.to_string(),
        }
    }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(&self.provider.running).remove(&self.tag);
    }
}

struct PartitionDetails {
    id: i32,
    leader: i32,
    replicas: Vec<i32>,
    in_sync: Vec<i32>,
    first_offset: Option<i64>,
    end_offset: Option<i64>,
}

impl PartitionDetails {
    /// At most this many: compaction and transactions leave offsets without a
    /// message.
    fn messages(&self) -> Option<i64> {
        Some(self.end_offset? - self.first_offset?)
    }
}

/// The brokers mark only the topics they made themselves. By custom a name that
/// starts with an underscore is a tool's own as well.
fn is_internal(topic: &TopicInfo) -> bool {
    topic.is_internal || topic.name.starts_with('_')
}

fn replication_factor(topic: &TopicInfo) -> usize {
    topic
        .partitions
        .first()
        .map_or(0, |partition| partition.replicas.len())
}

fn joined(numbers: &[i32]) -> String {
    numbers
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_table(
    sink: &mut dyn RowSink,
    columns: &[&str],
    rows: impl Iterator<Item = Vec<Option<String>>>,
) -> Result<u64> {
    let columns: Vec<String> = columns.iter().map(|column| column.to_string()).collect();
    sink.write_columns(&columns)?;
    let mut written = 0;
    for row in rows {
        sink.write_row(&row)?;
        written += 1;
    }
    Ok(written)
}

fn notes_about(select: &Select, report: &ScanReport) -> Vec<String> {
    let mut notes = Vec::new();
    if report.was_cut_short {
        let scanned = format!(
            "{CUT_SHORT} {} messages ({} MB)",
            report.scanned_messages,
            report.scanned_bytes.div_ceil(1024 * 1024)
        );
        let mut note = if report.only_late_ones_are_missing {
            format!(
                "{scanned}, range not exhausted: what was written up to the end of the time was read, and of what came later, where a message with an older time may be, only a part. Add SCAN ALL to read the rest."
            )
        } else {
            format!(
                "{scanned}, range not exhausted: narrow it by timestamp or partition, or add SCAN ALL."
            )
        };
        if select.order.field == OrderField::Timestamp {
            note.push_str(" Only the scanned messages were sorted.");
        }
        notes.push(note);
    }
    if let Some(partition) = report.looked_only_in {
        notes.push(if select.key_partition_only {
            format!(
                "Read partition {partition} only, where the default partitioner puts the key: leave DEFAULT PARTITIONER out to read the others."
            )
        } else {
            format!(
                "Partition {partition}, where the default partitioner puts the key, had enough rows and the others were not read: add ORDER BY timestamp to look in all of them."
            )
        });
    }
    if report.times_go_up_and_down {
        notes.push(
            "The rows are as they were written, the last first, and their times are not in order: add ORDER BY timestamp DESC to sort them.".to_string(),
        );
    }
    notes
}

/// The plan as a tree of lines, with the estimates written as `rows=`, the way the
/// databases that have a planner do it.
fn plan_lines(select: &Select, plan: &Plan) -> Vec<String> {
    let Order { field, descending } = select.order;
    let direction = if descending { "last" } else { "first" };
    let how = match field {
        OrderField::Arrival => format!("as it was written, the {direction} message first"),
        OrderField::Offset => format!("by offset, the {direction} one first"),
        OrderField::Timestamp => {
            format!("whole and sort it by timestamp, the {direction} one first")
        }
    };
    let offsets: i64 = plan
        .ranges
        .iter()
        .map(|range| range.end - range.start)
        .sum();
    let mut lines = vec![format!(
        "Read {} {how} (rows={offsets})",
        DatabaseDriver::Kafka.quote_identifier(&select.topic)
    )];
    let reads_the_likely_first = field != OrderField::Offset;
    lines.extend(plan.ranges.iter().map(|range| {
        let when = match plan.partition_of_the_key.filter(|_| reads_the_likely_first) {
            None => "",
            Some(partition) if partition == range.partition => {
                ", first: the default partitioner puts the key here"
            }
            Some(_) => "",
        };
        let late = if reads_the_likely_first && range.late_from < range.end {
            format!(
                ", from {} on for late messages, after the others",
                range.late_from
            )
        } else {
            String::new()
        };
        format!(
            "  Partition {}, offsets {} to {}{when}{late} (rows={})",
            range.partition,
            range.start,
            range.end - 1,
            range.end - range.start
        )
    }));
    lines
}

fn topic_columns() -> Vec<ColumnInfo> {
    [
        ("partition", "int", false, "the number of the partition"),
        ("offset", "bigint", false, "the place in the partition"),
        ("timestamp", "timestamp", true, "in UTC"),
        ("key", "text", true, "text, JSON, or bytes as 0x..."),
        (
            "value",
            "text",
            true,
            "text, JSON, or bytes as 0x...; NULL marks a deleted key",
        ),
        ("headers", "json", true, "all headers as one object"),
    ]
    .into_iter()
    .map(|(name, data_type, is_nullable, extra)| ColumnInfo {
        name: name.to_string(),
        data_type: data_type.to_string(),
        is_nullable,
        column_key: None,
        default_value: None,
        extra: extra.to_string(),
    })
    .collect()
}

/// A topic in the words of Kafka's own tool, after what the cluster says about it.
fn describe_in_full(
    topic: &str,
    partitions: &[PartitionDetails],
    settings: &[wire::Setting],
) -> String {
    let replication_factor = partitions
        .first()
        .map_or(0, |partition| partition.replicas.len());
    let messages: i64 = partitions
        .iter()
        .filter_map(PartitionDetails::messages)
        .sum();
    let mut text = format!(
        "-- Topic {}\n-- {} partitions, replication factor {replication_factor}, up to {messages} messages\n--\n",
        DatabaseDriver::Kafka.quote_identifier(topic),
        partitions.len(),
    );
    for partition in partitions {
        let leader = if partition.leader < 0 {
            "no leader".to_string()
        } else {
            format!("leader {}", partition.leader)
        };
        let offsets = match (partition.first_offset, partition.end_offset) {
            (Some(first), Some(end)) => format!("offsets {first} to {end}"),
            _ => "offsets unknown".to_string(),
        };
        text.push_str(&format!(
            "-- partition {}: {leader}, replicas {}, in sync {}, {offsets}\n",
            partition.id,
            joined(&partition.replicas),
            joined(&partition.in_sync),
        ));
    }
    text.push_str(&format!(
        "\nkafka-topics.sh --create --topic {} --partitions {} --replication-factor {replication_factor}",
        shell_word(topic),
        partitions.len(),
    ));
    let (own, inherited): (Vec<&wire::Setting>, Vec<&wire::Setting>) = settings
        .iter()
        .partition(|setting| setting.is_set_on_the_topic);
    for setting in own {
        let value = setting.value.as_deref().unwrap_or("(hidden)");
        text.push_str(&format!(
            " \\\n  --config {}",
            shell_word(&format!("{}={value}", setting.name))
        ));
    }
    text.push('\n');
    if !inherited.is_empty() {
        text.push_str("\n-- Settings that come from the brokers and the defaults:\n");
        for setting in inherited {
            let value = setting.value.as_deref().unwrap_or("(hidden)");
            text.push_str(&format!("-- {} = {value}\n", setting.name));
        }
    }
    text
}

fn shell_word(text: &str) -> String {
    let is_plain = !text.is_empty()
        && text.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '=' | ',')
        });
    if is_plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[async_trait]
impl DbProvider for KafkaProvider {
    async fn ping(&self) -> Result<()> {
        self.cluster.topics(Some(&[])).await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(vec![DatabaseInfo {
            name: CLUSTER.to_string(),
        }])
    }

    /// Without the internal topics, which `SHOW ALL TOPICS` lists.
    async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
        Ok(self
            .cluster
            .topics(None)
            .await
            .context("Failed to list the topics")?
            .into_iter()
            .filter(|topic| !is_internal(topic))
            .map(|topic| TableInfo {
                name: topic.name,
                kind: TableKind::Table,
            })
            .collect())
    }

    async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
        Ok(topic_columns())
    }

    async fn execute_query(&self, _database: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut collected = CollectedRows::default();
        let purpose = Purpose::Grid {
            most_rows: MAX_RESULT_ROWS as u64,
        };
        let written = self.run(sql, purpose, &mut collected).await?;
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected: written,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// Every statement there is only reads. What is different is who asks: a program
    /// does not see the notes, and would take a part of the answer for the whole,
    /// unless it has set the bound itself.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        let result = self.execute_query(database, query).await?;
        let notes = self.take_notes(query);
        let has_a_bound = matches!(
            query::parse(query, Now::from_the_clock()),
            Ok(Statement::Select(select)) if select.scan != ScanBound::Default
        );
        if let Some(note) = notes.iter().find(|note| note.starts_with(CUT_SHORT))
            && !has_a_bound
        {
            anyhow::bail!(
                "{note} {} rows were found so far; `SCAN n` accepts a partial answer",
                result.rows.len()
            );
        }
        Ok(result)
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.execute_query(database, sql).await
    }

    async fn execute_query_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.run(sql, Purpose::Export, sink).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.execute_query_streaming(database, sql, sink).await
    }

    async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
        let partitions = self.partition_details(table).await?;
        let settings = match self.cluster.settings(table).await {
            Ok(settings) => settings,
            // Reading the messages and reading the settings are separate rights.
            Err(error) => {
                let text = describe_in_full(table, &partitions, &[]);
                return Ok(format!(
                    "{text}\n-- The settings are not known: {error:#}\n"
                ));
            }
        };
        Ok(describe_in_full(table, &partitions, &settings))
    }

    async fn get_database_ddl(&self, _database: &str) -> Result<String> {
        self.ping().await?;
        let mut text = "-- Brokers, by the addresses they give to clients\n".to_string();
        for (broker, address) in self.cluster.broker_addresses() {
            text.push_str(&format!("-- broker {broker}: {address}\n"));
        }
        Ok(text)
    }

    fn take_notes(&self, sql: &str) -> Vec<String> {
        let mut notes = lock(&self.notes);
        let (taken, kept) = std::mem::take(&mut *notes)
            .into_iter()
            .partition(|(statement, _)| statement == sql);
        *notes = kept;
        let taken: VecDeque<(String, String)> = taken;
        taken.into_iter().map(|(_, note)| note).collect()
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        self.statements.cancel();
        let running = lock(&self.running);
        for handle in running.values() {
            handle.abort();
        }
        Ok(if running.is_empty() {
            Interrupted::NothingRunning
        } else {
            Interrupted::Requested
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use kafka_protocol::records::Compression;

    use super::records::Message;
    use super::records::tests::encode;
    use super::wire::tests::{create_topic, delete_topic, produce};
    use super::wire::{PartitionInfo, Setting};
    use super::*;
    use crate::connection::{SaslMechanism, SslMode};
    use crate::interrupt::is_interruption;

    fn topic(name: &str, is_internal: bool) -> TopicInfo {
        TopicInfo {
            name: name.to_string(),
            is_internal,
            partitions: vec![PartitionInfo {
                id: 0,
                leader: 1,
                replicas: vec![1, 2],
                in_sync: vec![1],
            }],
        }
    }

    #[test]
    fn topics_of_the_brokers_and_of_tools_are_internal() {
        assert!(is_internal(&topic("__consumer_offsets", true)));
        assert!(is_internal(&topic("_schemas", false)));
        assert!(!is_internal(&topic("orders_", false)));
        assert_eq!(replication_factor(&topic("orders", false)), 2);
    }

    #[test]
    fn a_scan_that_was_cut_short_says_how_far_it_went() {
        let select = |rest: &str| match query::parse(&format!("SELECT * FROM t {rest}"), Now(0)) {
            Ok(Statement::Select(select)) => select,
            other => panic!("{rest} was read as {other:?}"),
        };
        let nothing = ScanReport {
            written: 1,
            scanned_messages: 200_000,
            scanned_bytes: 3 * 1024 * 1024 - 1,
            was_cut_short: false,
            only_late_ones_are_missing: false,
            looked_only_in: None,
            times_go_up_and_down: false,
        };
        assert!(notes_about(&select(""), &nothing).is_empty());
        let cut_short = ScanReport {
            was_cut_short: true,
            ..nothing
        };
        let notes = notes_about(&select(""), &cut_short);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("Scanned 200000 messages (3 MB), range not exhausted"));
        assert!(!notes[0].contains("sorted"));
        let notes = notes_about(&select("ORDER BY timestamp"), &cut_short);
        assert!(notes[0].contains("Only the scanned messages were sorted"));
        let late = ScanReport {
            only_late_ones_are_missing: true,
            ..cut_short
        };
        let notes = notes_about(&select(""), &late);
        assert!(notes[0].starts_with(CUT_SHORT) && notes[0].contains("older time"));
        let one_partition = ScanReport {
            looked_only_in: Some(4),
            ..nothing
        };
        let notes = notes_about(
            &select("WHERE key = 'a' DEFAULT PARTITIONER"),
            &one_partition,
        );
        assert!(
            notes[0].contains("partition 4") && notes[0].contains("leave DEFAULT PARTITIONER out")
        );
        let notes = notes_about(&select("WHERE key = 'a' LIMIT 1"), &one_partition);
        assert!(notes[0].contains("Partition 4") && notes[0].contains("ORDER BY timestamp"));
        let unordered = ScanReport {
            times_go_up_and_down: true,
            ..nothing
        };
        let notes = notes_about(&select(""), &unordered);
        assert!(notes[0].contains("as they were written"));
    }

    #[test]
    fn a_tunnel_is_opened_to_the_first_broker() {
        let config = ConnectionConfig {
            driver: DatabaseDriver::Kafka,
            host: "one:9094, two:9095".to_string(),
            port: 9092,
            ..ConnectionConfig::default()
        };
        let tunnelled = with_one_broker(&config).expect("there is one");
        assert_eq!((tunnelled.host.as_str(), tunnelled.port), ("one", 9094));
        assert_eq!(tunnelled.id, config.id);
    }

    #[test]
    fn a_plan_is_a_tree_with_estimates() {
        let Ok(Statement::Select(select)) = query::parse("SELECT * FROM t WHERE key = 'a'", Now(0))
        else {
            panic!("it is a SELECT");
        };
        let range = |partition, start, end| scan::PartitionRange {
            partition,
            start,
            end,
            late_from: if partition == 0 { 12 } else { end },
        };
        let plan = Plan {
            ranges: vec![range(0, 10, 15), range(3, 0, 1)],
            partition_of_the_key: Some(3),
        };
        assert_eq!(
            plan_lines(&select, &plan),
            [
                "Read \"t\" as it was written, the last message first (rows=6)",
                "  Partition 0, offsets 10 to 14, from 12 on for late messages, after the others (rows=5)",
                "  Partition 3, offsets 0 to 0, first: the default partitioner puts the key here (rows=1)",
            ]
        );
    }

    #[test]
    fn only_words_that_read_pass_the_check_for_reading() {
        for text in [
            "SELECT * FROM t",
            "-- all\nshow topics",
            "DESC t",
            "EXPLAIN SELECT * FROM t",
            "SELECT * FROM \"no",
        ] {
            assert!(check_read_only(text).is_ok(), "{text}");
        }
        for text in [
            "",
            "INSERT INTO t VALUES (1)",
            "/* SELECT */ DROP TABLE t",
            "1",
        ] {
            assert!(check_read_only(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_topic_is_described_with_the_command_that_makes_one_like_it() {
        let partitions = [
            PartitionDetails {
                id: 0,
                leader: 1,
                replicas: vec![1, 2],
                in_sync: vec![1],
                first_offset: Some(10),
                end_offset: Some(15),
            },
            PartitionDetails {
                id: 1,
                leader: -1,
                replicas: vec![2, 1],
                in_sync: Vec::new(),
                first_offset: None,
                end_offset: None,
            },
        ];
        let setting = |name: &str, value: Option<&str>, is_set_on_the_topic| Setting {
            name: name.to_string(),
            value: value.map(str::to_string),
            is_set_on_the_topic,
        };
        let settings = [
            setting("cleanup.policy", Some("compact"), true),
            setting("note", Some("it's"), true),
            setting("retention.ms", Some("604800000"), false),
        ];
        let text = describe_in_full("orders", &partitions, &settings);
        for part in [
            "-- 2 partitions, replication factor 2, up to 5 messages",
            "-- partition 0: leader 1, replicas 1, 2, in sync 1, offsets 10 to 15",
            "-- partition 1: no leader",
            "--topic orders --partitions 2 --replication-factor 2 \\\n  --config cleanup.policy=compact \\\n  --config 'note=it'\\''s'\n",
            "-- retention.ms = 604800000",
        ] {
            assert!(text.contains(part), "{part} is not in\n{text}");
        }
    }

    #[test]
    fn a_topic_has_the_columns_that_a_query_knows() {
        let names: Vec<String> = topic_columns()
            .into_iter()
            .map(|column| column.name)
            .collect();
        let query = format!("SELECT {} FROM t", names.join(", "));
        let every = query::parse("SELECT * FROM t", Now(0)).expect("it is read");
        assert_eq!(query::parse(&query, Now(0)).expect("it is read"), every);
    }

    fn test_config() -> Option<ConnectionConfig> {
        let bootstrap = std::env::var("KAFKA_TEST_BOOTSTRAP").ok()?;
        let variable = |name: &str| std::env::var(name).unwrap_or_default();
        Some(ConnectionConfig {
            driver: DatabaseDriver::Kafka,
            host: bootstrap,
            port: 9092,
            username: variable("KAFKA_TEST_USER"),
            password: variable("KAFKA_TEST_PASSWORD"),
            sasl_mechanism: match variable("KAFKA_TEST_SASL").as_str() {
                "PLAIN" => SaslMechanism::Plain,
                "SCRAM-SHA-256" => SaslMechanism::ScramSha256,
                "SCRAM-SHA-512" => SaslMechanism::ScramSha512,
                _ => SaslMechanism::None,
            },
            ssl_mode: match variable("KAFKA_TEST_TLS").as_str() {
                "require" => SslMode::Require,
                "verify-ca" => SslMode::VerifyCa,
                "verify-full" => SslMode::VerifyFull,
                _ => SslMode::Disabled,
            },
            ssl_ca_path: Some(variable("KAFKA_TEST_CA")),
            ..ConnectionConfig::default()
        })
    }

    struct Fixture {
        provider: KafkaProvider,
        topic: String,
    }

    impl Fixture {
        /// A new topic of three partitions. Message `n` goes to partition `n % 3`
        /// a second after the one before it, the first at 2026-01-01.
        async fn new(messages: i64) -> Self {
            let config = test_config().expect("KAFKA_TEST_BOOTSTRAP is set");
            let provider = KafkaProvider::connect(&config).await.expect("it connects");
            let topic = format!("zed-test-{}", uuid::Uuid::new_v4().simple());
            create_topic(
                &provider.cluster,
                &topic,
                3,
                &[
                    ("retention.ms", "-1"),
                    ("message.timestamp.type", "CreateTime"),
                ],
            )
            .await
            .expect("the topic is created");
            for partition in 0..3 {
                let own: Vec<Message> = (0..messages)
                    .filter(|number| number % 3 == i64::from(partition))
                    .enumerate()
                    .map(|(offset, number)| numbered(partition, offset as i64, number))
                    .collect();
                for (index, piece) in own.chunks(500).enumerate() {
                    // The broker counts on from the end of the partition itself.
                    let piece: Vec<Message> = piece
                        .iter()
                        .enumerate()
                        .map(|(offset, message)| Message {
                            offset: offset as i64,
                            ..message.clone()
                        })
                        .collect();
                    let piece = piece.as_slice();
                    let batch = match index % 2 {
                        0 => encode(piece, Compression::None, <[u8]>::to_vec),
                        _ => encode(piece, Compression::Zstd, |plain| {
                            zstd::stream::encode_all(plain, 0).expect("compressed")
                        }),
                    };
                    fill(&provider, &topic, partition, batch).await;
                }
            }
            Self { provider, topic }
        }

        async fn rows(&self, columns: &str, rest: &str) -> Vec<Vec<Option<String>>> {
            let sql = format!("SELECT {columns} FROM \"{}\" {rest}", self.topic);
            self.provider
                .execute_query(CLUSTER, &sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
                .rows
        }

        async fn numbers(&self, rest: &str) -> Vec<i64> {
            self.rows("value->>'number'", rest)
                .await
                .into_iter()
                .filter_map(|row| row.into_iter().next().flatten()?.parse().ok())
                .collect()
        }

        async fn delete(self) {
            delete_topic(&self.provider.cluster, &self.topic)
                .await
                .expect("the topic is deleted");
        }
    }

    /// A topic has no leaders for a moment after it was created.
    async fn fill(provider: &KafkaProvider, topic: &str, partition: i32, batch: Bytes) {
        for _ in 0..50 {
            match produce(&provider.cluster, topic, partition, batch.clone()).await {
                Ok(()) => return,
                Err(error) => {
                    log::info!("not yet: {error:#}");
                    provider.cluster.topic(topic).await.ok();
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
        panic!("partition {partition} of {topic} takes no messages");
    }

    const NEW_YEAR: i64 = 1_767_225_600_000;

    fn numbered(partition: i32, offset: i64, number: i64) -> Message {
        Message {
            partition,
            offset,
            timestamp: NEW_YEAR + number * 1_000,
            key: Some(format!("key-{number}").into()),
            value: Some(format!("{{\"number\": {number}, \"имя\": \"ü\"}}").into()),
            headers: vec![("trace".to_string(), Some(format!("t{number}").into()))],
        }
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_messages_are_read_in_order_and_by_range() {
        let fixture = Fixture::new(3_000).await;
        assert_eq!(
            fixture.numbers("LIMIT 5").await,
            [2_999, 2_998, 2_997, 2_996, 2_995]
        );
        assert_eq!(
            fixture.numbers("LIMIT 3 OFFSET 5").await,
            [2_994, 2_993, 2_992]
        );
        assert_eq!(
            fixture.numbers("ORDER BY timestamp LIMIT 4").await,
            [0, 1, 2, 3]
        );
        assert_eq!(
            fixture
                .numbers(
                    "WHERE timestamp >= '2026-01-01T00:10:00Z' AND timestamp < '2026-01-01 02:10:03+02:00'"
                )
                .await,
            [602, 601, 600]
        );
        assert_eq!(
            fixture.numbers("WHERE partition = 1 AND offset = 10").await,
            [31]
        );
        assert_eq!(fixture.numbers("WHERE key = 'key-1234'").await, [1_234]);
        assert!(
            fixture
                .numbers("WHERE key = 'key-1234' DEFAULT PARTITIONER")
                .await
                .len()
                <= 1
        );
        let cut_short = format!(
            "SELECT * FROM \"{}\" WHERE value LIKE '%nowhere%' SCAN 100",
            fixture.topic
        );
        fixture
            .provider
            .execute_query(CLUSTER, &cut_short)
            .await
            .expect("it is scanned");
        let notes = fixture.provider.take_notes(&cut_short);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("range not exhausted"), "{notes:?}");
        assert!(fixture.provider.take_notes(&cut_short).is_empty());
        assert_eq!(fixture.numbers("WHERE value->>'number' = 77").await, [77]);
        assert_eq!(
            fixture
                .numbers("WHERE headers->>'trace' LIKE 't299_' AND partition = 0")
                .await,
            [2_997, 2_994, 2_991]
        );
        let row = fixture.rows("*", "WHERE key = 'key-0'").await.remove(0);
        let row: Vec<Option<&str>> = row.iter().map(Option::as_deref).collect();
        assert_eq!(
            row,
            [
                Some("0"),
                Some("0"),
                Some("2026-01-01T00:00:00.000Z"),
                Some("key-0"),
                Some("{\"number\": 0, \"имя\": \"ü\"}"),
                Some("{\"trace\": \"t0\"}"),
            ]
        );
        fixture.delete().await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_nulls_and_binary_values_are_shown() {
        let fixture = Fixture::new(0).await;
        let with = |offset, key: Option<&'static [u8]>, value: Option<&'static [u8]>| Message {
            partition: 0,
            offset,
            timestamp: NEW_YEAR + offset,
            key: key.map(Bytes::from_static),
            value: value.map(Bytes::from_static),
            headers: Vec::new(),
        };
        let messages = [
            with(0, Some(b"gone"), None),
            with(1, None, Some(&[0xff, 0x00])),
            with(2, None, Some(b"\0\0\0\0\x07\x02\x04")),
            with(3, Some(b""), Some(b"")),
        ];
        let batch = encode(&messages, Compression::None, <[u8]>::to_vec);
        fill(&fixture.provider, &fixture.topic, 0, batch).await;
        let rows = fixture.rows("key, value, headers", "ORDER BY offset").await;
        let text = |text: &str| Some(text.to_string());
        assert_eq!(
            rows,
            [
                [text("gone"), None, None],
                [None, text("0xff00"), None],
                [None, text("schema 7: 0x0204"), None],
                [text(""), text(""), None],
            ]
        );
        assert_eq!(fixture.rows("key", "WHERE value IS NULL").await.len(), 1);
        fixture.delete().await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_a_late_message_is_found_and_sorted() {
        let fixture = Fixture::new(0).await;
        let seconds = [10, 20, 9_000, 1_000, 15, 2_000];
        let messages: Vec<Message> = seconds
            .iter()
            .enumerate()
            .map(|(offset, second)| numbered(0, offset as i64, *second))
            .collect();
        let batch = encode(&messages, Compression::None, <[u8]>::to_vec);
        fill(&fixture.provider, &fixture.topic, 0, batch).await;
        for (rest, expected) in [
            (
                "WHERE timestamp < '2026-01-01T00:01:00Z' ORDER BY timestamp",
                vec![10, 15, 20],
            ),
            ("WHERE timestamp < '2026-01-01T00:01:00Z'", vec![20, 10, 15]),
            ("ORDER BY timestamp DESC LIMIT 2", vec![9_000, 2_000]),
            ("LIMIT 2", vec![2_000, 15]),
        ] {
            assert_eq!(fixture.numbers(rest).await, expected, "{rest}");
        }
        fixture.delete().await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_the_tree_and_the_details_of_a_topic() {
        let fixture = Fixture::new(30).await;
        let provider = &fixture.provider;
        let databases = provider.list_databases().await.expect("they are listed");
        assert_eq!(databases.len(), 1);
        let topics = provider
            .list_tables(CLUSTER)
            .await
            .expect("they are listed");
        assert!(topics.iter().any(|table| table.name == fixture.topic));
        assert!(topics.iter().all(|table| !table.name.starts_with('_')));
        let ddl = provider
            .get_table_ddl(CLUSTER, &fixture.topic)
            .await
            .expect("it is described");
        for part in [
            "3 partitions",
            "up to 30 messages",
            "--config retention.ms=-1",
        ] {
            assert!(ddl.contains(part), "{part} is not in\n{ddl}");
        }
        for (sql, first_column, rows) in [
            (format!("DESCRIBE \"{}\"", fixture.topic), "partition", 3),
            (
                format!("EXPLAIN SELECT * FROM \"{}\"", fixture.topic),
                "plan",
                4,
            ),
        ] {
            let result = provider
                .execute_query(CLUSTER, &sql)
                .await
                .expect("it is answered");
            assert_eq!(result.columns[0], first_column);
            assert_eq!(result.rows.len(), rows, "{sql}");
        }
        for sql in ["SHOW TOPICS", "SHOW ALL TOPICS", "SHOW CONSUMER GROUPS"] {
            provider
                .execute_query(CLUSTER, sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error:#}"));
        }
        let error = provider
            .execute_query(CLUSTER, "SELECT * FROM \"no-such-topic\"")
            .await
            .expect_err("there is no such topic");
        assert!(format!("{error:#}").contains("no such topic"), "{error:#}");
        let topics = provider
            .list_tables(CLUSTER)
            .await
            .expect("they are listed");
        assert!(
            topics.iter().all(|table| table.name != "no-such-topic"),
            "asking about a topic created it"
        );
        fixture.delete().await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_an_export_takes_everything_and_a_scan_can_be_stopped() {
        let fixture = Fixture::new(30_000).await;
        let everything = format!("SELECT offset FROM \"{}\"", fixture.topic);
        let mut rows = CollectedRows::default();
        let written = fixture
            .provider
            .execute_query_streaming(CLUSTER, &everything, &mut rows)
            .await
            .expect("it is exported");
        assert_eq!((written, rows.rows.len()), (30_000, 30_000));

        let slow = format!("{everything} WHERE value LIKE '%nowhere%' SCAN ALL");
        let scan = fixture.provider.execute_query(CLUSTER, &slow);
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            fixture.provider.interrupt(Interrupt::Statement).await
        };
        let (outcome, stopped) = futures::join!(scan, stop);
        assert_eq!(stopped.expect("it is stopped"), Interrupted::Requested);
        assert!(is_interruption(&outcome.expect_err("it was cancelled")));
        assert_eq!(fixture.numbers("LIMIT 1").await, [29_999]);
        fixture.delete().await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker: KAFKA_TEST_BOOTSTRAP"]
    async fn test_nothing_is_written() {
        let config = test_config().expect("KAFKA_TEST_BOOTSTRAP is set");
        let provider = KafkaProvider::connect(&config).await.expect("it connects");
        for sql in [
            "DELETE FROM \"orders\"",
            "INSERT INTO \"orders\" VALUES (1)",
            "TRUNCATE TABLE orders",
            "DROP TABLE orders",
        ] {
            let error = provider
                .execute_query(CLUSTER, sql)
                .await
                .expect_err("it is refused");
            assert!(error.to_string().contains("only reads"), "{error:#}");
        }
        assert!(provider.truncate_table(CLUSTER, "orders").await.is_err());
        assert!(provider.drop_table(CLUSTER, "orders").await.is_err());
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker that asks for a password: KAFKA_TEST_SASL and the others"]
    async fn test_a_wrong_password_is_refused() {
        let mut config = test_config().expect("KAFKA_TEST_BOOTSTRAP is set");
        assert_ne!(config.sasl_mechanism, SaslMechanism::None);
        KafkaProvider::connect(&config)
            .await
            .expect("the right one is taken");
        config.password.push('x');
        let error = match KafkaProvider::connect(&config).await {
            Ok(_) => panic!("the wrong password was taken"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains("refused the user name or the password"),
            "{error}"
        );
    }
}
