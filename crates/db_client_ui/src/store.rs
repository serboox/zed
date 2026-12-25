use crate::db_migration::ConnectionSecrets;
use crate::query_runs::{CancelReport, QueryCancelled, RunningQueries, RunningQuery};
use crate::saved_queries::SavedQueries;
use crate::tracked::Tracked;
use anyhow::{Context as _, Result};
use credentials_provider::CredentialsProvider;
use db_client::{
    ConnectionConfig, ConnectionId, DatabaseDriver, FkInfo, Folder, FolderId, ForeignKey,
    KubernetesRelayCommand, KubernetesRelayCommandKind, KubernetesTarget, KubernetesTargetKind,
    KubernetesTunnel, KubernetesTunnelMode, KubernetesTunnelModeKind, MAX_FOLDER_DEPTH,
    ReadOnlyProvider, RuntimeProvider, SshAuth, SshAuthMethod, SshTunnel,
    aerospike_provider::AerospikeProvider,
    bigquery::BigQueryProvider,
    cassandra_provider::CassandraProvider,
    clickhouse::ClickHouseProvider,
    couchbase::CouchbaseProvider,
    databricks::DatabricksProvider,
    duckdb_provider::DuckDbProvider,
    dynamodb::DynamoDbProvider,
    elasticsearch::ElasticsearchProvider,
    etcd::EtcdProvider,
    influxdb::InfluxDbProvider,
    interrupt::{Interrupt, Interrupted},
    kafka::KafkaProvider,
    mongo_provider::MongoProvider,
    mssql::MssqlProvider,
    mysql::MySqlProvider,
    neo4j::Neo4jProvider,
    on_runtime,
    oracle_provider::OracleProvider,
    postgres::PostgresProvider,
    provider::DbProvider,
    redis_provider::RedisProvider,
    sap_hana::SapHanaProvider,
    schema::{
        CheckConstraintInfo, ColumnInfo, DatabaseInfo, EventInfo, IndexInfo, ProcedureInfo,
        SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
    },
    snowflake::SnowflakeProvider,
    sqlite::SqliteProvider,
    surrealdb::SurrealDbProvider,
    trino::TrinoProvider,
};
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::future::{self, Either, Shared};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, SharedString, Task,
    TaskExt as _, WeakEntity,
};
use project::running_work::RunningWorkRegistry;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use util::ResultExt;

const MAX_QUERY_HISTORY: usize = 100;
const CONNECTIONS_FILE: &str = "db_connections.json";
const RUN_CONFIGS_FILE: &str = "db_run_configs.json";
const DDL_CACHE_FILE: &str = "db_ddl_cache.json";
/// One file per connection, named after its id.
const SCHEMA_CACHE_DIRECTORY: &str = "db_schema_cache";
/// The one file older editors keep every connection in. An editor that does not
/// find it reads the schemas from the servers again, and one that writes it is
/// caught up with by `load_schema_cache`.
const SINGLE_SCHEMA_CACHE_FILE: &str = "db_schema_cache.json";

/// Upper bounds for the background full-schema prefetch so a huge server does
/// not stall the worker or balloon memory. Beyond these the rest stays lazy.
/// How long a schema read from a server is taken to still describe it.
///
/// Reading it again is not free: on a server with a hundred and fifty databases,
/// reached over a corporate link where a round trip costs a fifth of a second,
/// the read is minutes of talking to the server -- through the one connection
/// the reader's own queries also have to use. A day-old list of tables is a
/// far better answer than making somebody wait for a fresh one, and the
/// refresh in the tree is there for when it matters.
const SCHEMA_STAYS_FRESH_FOR: Duration = Duration::from_secs(24 * 60 * 60);

const MAX_PREFETCH_DATABASES: usize = 50;
const MAX_PREFETCH_TABLES_PER_DATABASE: usize = 300;
/// Total describe_table calls a single prefetch may spend loading columns across
/// all databases, so a server with many large schemas stays responsive.
const MAX_PREFETCH_COLUMN_TABLES_TOTAL: usize = 1000;

/// Cached DDL for one connection so `Go to DDL` works while disconnected.
/// `tables` is keyed database -> table -> DDL to keep JSON map keys as strings.
#[derive(Default, Clone, Serialize, Deserialize)]
struct DdlCache {
    #[serde(default)]
    databases: HashMap<String, String>,
    #[serde(default)]
    tables: HashMap<String, HashMap<String, String>>,
}

/// Persisted full-schema snapshot for one connection, the source the completion
/// provider reads from so suggestions are instant and survive restarts/offline.
/// Map keys stay strings (database, then table) for plain JSON.
#[derive(Default, Clone, Serialize, Deserialize)]
struct SchemaCache {
    #[serde(default)]
    databases: Vec<DatabaseInfo>,
    #[serde(default)]
    tables: HashMap<String, Vec<TableInfo>>,
    #[serde(default)]
    views: HashMap<String, Vec<String>>,
    #[serde(default)]
    columns: HashMap<String, HashMap<String, Arc<[ColumnInfo]>>>,
    /// Unix-epoch milliseconds when this snapshot was captured, so the panel
    /// can show how stale it is. `None` for a cache written before this field
    /// existed -- the freshness affordance simply stays quiet for those.
    #[serde(default)]
    cached_at_unix_ms: Option<i64>,
}

/// One connection's schema-cache lifecycle, as shown by the tree row's status
/// affordance. Returning `None` (no variant, see `DatabaseStore::schema_cache_status`)
/// means nothing has ever been attempted, so the row stays free of any icon.
#[derive(Debug, Clone, PartialEq)]
pub enum SchemaCacheStatus {
    /// A prefetch is running. `progress` becomes `Some((tables_done,
    /// tables_total))` once the column-loading phase knows the table count
    /// -- see `prefetch_full_schema` -- so the caller can switch from an
    /// indeterminate spinner to a determinate bar.
    Loading { progress: Option<(usize, usize)> },
    /// The last prefetch attempt failed; `reason` is the error text for a
    /// hover tooltip.
    Failed { reason: String },
    /// Schema is cached. `age` is how long ago it was captured; `None` when
    /// the cache predates the freshness field and its age is simply unknown.
    Cached { age: Option<Duration> },
}

/// The kind of a flattened schema entry, as surfaced to the go-to-object palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaObjectKind {
    Database,
    Table,
    View,
    Column,
}

/// One database/table/view/column entry from the prefetched schema cache,
/// flattened for fuzzy search. See `DatabaseStore::schema_objects`.
#[derive(Debug, Clone)]
pub struct SchemaObjectRef {
    pub kind: SchemaObjectKind,
    pub database: String,
    pub table: Option<String>,
    pub column: Option<String>,
}

impl SchemaObjectRef {
    /// Fully-qualified label used for both fuzzy matching and display, e.g.
    /// "db", "db.table", or "db.table.column".
    pub fn display_label(&self) -> String {
        match (&self.table, &self.column) {
            (Some(table), Some(column)) => format!("{}.{table}.{column}", self.database),
            (Some(table), None) => format!("{}.{table}", self.database),
            (None, _) => self.database.clone(),
        }
    }
}

/// A table or a view of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownTable {
    pub connection_id: ConnectionId,
    pub database: String,
    pub name: String,
    pub is_view: bool,
}

/// What the store knows of the tables of one connection. The long part is shared with
/// the store and not copied, so that it can be gone through on another thread.
pub(crate) struct KnownTables {
    connection_id: ConnectionId,
    /// The name of the connection after those of the folders it is in.
    pub connection: String,
    cached: Option<Arc<SchemaCache>>,
    /// The databases opened in the tree that are not in the cache.
    opened: Vec<(String, Vec<TableInfo>, Vec<String>)>,
}

impl KnownTables {
    /// Each table and each view once.
    pub(crate) fn tables(&self) -> Vec<KnownTable> {
        let cached = self.cached.iter().flat_map(|cache| {
            cache.databases.iter().map(move |database| {
                let tables = cache.tables.get(&database.name);
                let views = cache.views.get(&database.name);
                (&database.name, tables, views)
            })
        });
        let opened = self
            .opened
            .iter()
            .map(|(database, tables, views)| (database, Some(tables), Some(views)));
        let mut known = HashSet::new();
        let mut found = Vec::new();
        for (database, tables, views) in cached.chain(opened) {
            let tables = tables
                .into_iter()
                .flatten()
                .map(|table| (&table.name, matches!(table.kind, TableKind::View)));
            let views = views.into_iter().flatten().map(|view| (view, true));
            for (name, is_view) in tables.chain(views) {
                if known.insert((database, name)) {
                    found.push(KnownTable {
                        connection_id: self.connection_id,
                        database: database.clone(),
                        name: name.clone(),
                        is_view,
                    });
                }
            }
        }
        found
    }
}

/// On-disk shape of the connection tree: the folder set plus the connections.
/// Older config files held a bare `[ConnectionConfig]` array; `load_tree_from_disk`
/// migrates those into this form.
#[derive(Default, Serialize, Deserialize)]
struct StoredTree {
    #[serde(default)]
    folders: Vec<Folder>,
    #[serde(default)]
    connections: Vec<ConnectionConfig>,
}

/// Parses the connection file in either the current object form or the legacy
/// bare-array form, migrating legacy flat `folder` names into `Folder` records
/// and assigning each connection a stable `folder_id`.
fn parse_stored_tree(bytes: &[u8]) -> Result<StoredTree> {
    if let Ok(tree) = serde_json::from_slice::<StoredTree>(bytes) {
        return Ok(tree);
    }
    let mut connections: Vec<ConnectionConfig> = serde_json::from_slice(bytes)?;
    Ok(migrate_legacy_connections(&mut connections))
}

/// Converts legacy flat `folder` strings into top-level `Folder` records and
/// points each connection at the matching `folder_id`. The legacy field is
/// cleared so it is not written back.
fn migrate_legacy_connections(connections: &mut [ConnectionConfig]) -> StoredTree {
    let mut folders: Vec<Folder> = Vec::new();
    for config in connections.iter_mut() {
        let Some(name) = config.folder.take() else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let id = folders
            .iter()
            .find(|folder| folder.name == name && folder.parent_id.is_none())
            .map(|folder| folder.id)
            .unwrap_or_else(|| {
                let order = folders.len() as i64;
                let folder = Folder::new(name.to_string(), None, order);
                let id = folder.id;
                folders.push(folder);
                id
            });
        config.folder_id = Some(id);
    }
    StoredTree {
        folders,
        connections: connections.to_vec(),
    }
}

/// Keychain key for a connection's password. The connection id keeps the entry
/// stable across label/host edits.
fn connection_credentials_url(id: ConnectionId) -> String {
    format!("db_client://connection/{id}")
}

/// Keychain key for a connection's SSH tunnel password. Separate entry from
/// the DB password so the two secrets don't collide or get confused.
fn ssh_connection_credentials_url(id: ConnectionId) -> String {
    format!("db_client://connection/{id}/ssh")
}

/// Returns a copy of `config` with both the DB password and the SSH tunnel
/// password cleared. The on-disk JSON must never hold either plaintext
/// secret; both live in the OS keychain.
fn redact_password(config: &ConnectionConfig) -> ConnectionConfig {
    let mut redacted = config.clone();
    redacted.password = String::new();
    redacted.ssh_password = String::new();
    redacted
}

/// How long after a statement that changed a schema it is read again. A script of many
/// such statements is followed by one reading.
const REREAD_THE_SCHEMA_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

fn changes_the_schema(driver: DatabaseDriver, sql: &str) -> bool {
    use db_client::QueryLanguage;
    let words = crate::result_view::statement_words(sql);
    let first = words.split(' ').next().unwrap_or_default();
    matches!(
        driver.query_language(),
        QueryLanguage::Sql | QueryLanguage::Cql | QueryLanguage::PartiQl
    ) && matches!(first, "CREATE" | "ALTER" | "DROP" | "RENAME")
}

/// What statements have changed in a schema since it was last read.
struct SchemaToReread {
    /// The words of these statements, the names of the changed tables among them.
    words: HashSet<String>,
    _waiting: Task<()>,
}

/// The parts of a text that a name can be made of, in lower case.
fn words_of(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|character: char| {
        !(character.is_alphanumeric() || character == '_' || character == '$')
    })
    .filter(|word| !word.is_empty())
    .map(str::to_lowercase)
}

/// Whether statements of these words may name a table. One with a space in its name is
/// told by its parts, and is then read once more than it has to be at worst.
fn is_made_of(name: &str, words: &HashSet<String>) -> bool {
    words_of(name).all(|word| words.contains(&word))
}

/// Whether `sql` names the database `known`, as a word of its own.
fn names(sql: &str, known: &str) -> bool {
    let is_part_of_a_name =
        |character: char| character.is_alphanumeric() || character == '_' || character == '$';
    sql.match_indices(known).any(|(at, found)| {
        !known.is_empty()
            && !sql[..at].chars().next_back().is_some_and(is_part_of_a_name)
            && !sql[at + found.len()..]
                .chars()
                .next()
                .is_some_and(is_part_of_a_name)
    })
}

/// Whether `text` could change data, read in the connection's own language:
/// a MongoDB or Redis command is not SQL, and reading it as SQL refuses every
/// one of them, reads included.
pub(crate) fn writes(driver: DatabaseDriver, text: &str) -> bool {
    match driver {
        DatabaseDriver::MongoDB => db_client::mongo_provider::check_read_only(text).is_err(),
        DatabaseDriver::Redis | DatabaseDriver::Valkey => {
            db_client::read_only::check_redis(text).is_err()
        }
        // Not known here: a request writes or reads by its address, which only
        // the provider can work out.
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => false,
        DatabaseDriver::MySQL
        | DatabaseDriver::PostgreSQL
        | DatabaseDriver::SQLite
        | DatabaseDriver::ClickHouse
        | DatabaseDriver::Cassandra
        | DatabaseDriver::Aerospike
        | DatabaseDriver::SqlServer
        | DatabaseDriver::MariaDb
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::Neo4j
        | DatabaseDriver::Trino
        | DatabaseDriver::DynamoDb
        | DatabaseDriver::InfluxDb
        | DatabaseDriver::Snowflake
        | DatabaseDriver::BigQuery
        | DatabaseDriver::TiDb
        | DatabaseDriver::StarRocks
        | DatabaseDriver::Doris
        | DatabaseDriver::SingleStore
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum
        | DatabaseDriver::QuestDb
        | DatabaseDriver::Redshift
        | DatabaseDriver::Kafka
        | DatabaseDriver::Couchbase
        | DatabaseDriver::SurrealDb
        | DatabaseDriver::Etcd
        | DatabaseDriver::Databricks
        | DatabaseDriver::SapHana
        | DatabaseDriver::Oracle
        | DatabaseDriver::DuckDb => crate::db_agent_tools::requires_confirmation(text, driver),
    }
}

/// Whether running `text` once more could change something once more. Stricter than
/// [`writes`], which takes `SELECT nextval('s')` for a read: it is asked before the
/// client repeats a statement that nobody asked it to repeat.
pub(crate) fn may_change_something(driver: DatabaseDriver, text: &str) -> bool {
    writes(driver, text) || db_client::read_only::does_more_than_it_says(driver, text)
}

/// Puts the provider of a read-only connection behind one that does not write.
///
/// [`writes`] only looks at words, and it is asked where a statement is typed.
/// This holds for whoever takes the provider and runs something on it: an
/// export, a copy, a comparison.
fn guarded(config: &ConnectionConfig, provider: Arc<dyn DbProvider>) -> Arc<dyn DbProvider> {
    if config.read_only {
        Arc::new(ReadOnlyProvider::new(provider))
    } else {
        provider
    }
}

fn read_only_error(label: &str) -> anyhow::Error {
    anyhow::anyhow!("Connection '{label}' is read-only — write and DDL statements are blocked.")
}

async fn store_connection_password(
    provider: &Arc<dyn CredentialsProvider>,
    config: &ConnectionConfig,
    cx: &AsyncApp,
) -> Result<()> {
    provider
        .write_credentials(
            &connection_credentials_url(config.id),
            &config.username,
            config.password.as_bytes(),
            cx,
        )
        .await
}

async fn read_connection_password(
    provider: &Arc<dyn CredentialsProvider>,
    id: ConnectionId,
    cx: &AsyncApp,
) -> Result<Option<String>> {
    let credentials = provider
        .read_credentials(&connection_credentials_url(id), cx)
        .await?;
    Ok(credentials.map(|(_username, password)| String::from_utf8_lossy(&password).into_owned()))
}

async fn store_connection_ssh_password(
    provider: &Arc<dyn CredentialsProvider>,
    config: &ConnectionConfig,
    cx: &AsyncApp,
) -> Result<()> {
    provider
        .write_credentials(
            &ssh_connection_credentials_url(config.id),
            config.ssh_username.as_deref().unwrap_or(""),
            config.ssh_password.as_bytes(),
            cx,
        )
        .await
}

async fn read_connection_ssh_password(
    provider: &Arc<dyn CredentialsProvider>,
    id: ConnectionId,
    cx: &AsyncApp,
) -> Result<Option<String>> {
    let credentials = provider
        .read_credentials(&ssh_connection_credentials_url(id), cx)
        .await?;
    Ok(credentials.map(|(_username, password)| String::from_utf8_lossy(&password).into_owned()))
}

#[derive(Debug, Clone)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

/// The transaction a connection held before a statement ran and after it did.
///
/// `tracks` is the provider's own answer to whether it holds transactions at
/// all: without it a connection that never tracks one is indistinguishable from
/// one whose transaction just ended, and every statement on ClickHouse or
/// Cassandra would read as having closed something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionEdge {
    pub tracks: bool,
    pub before: Option<Instant>,
    pub after: Option<Instant>,
}

impl TransactionEdge {
    /// The statement left a transaction open that was not open before it.
    pub fn opened(&self) -> bool {
        self.tracks && self.before.is_none() && self.after.is_some()
    }

    /// The statement ended the transaction that was open before it.
    pub fn closed(&self) -> bool {
        self.tracks && self.before.is_some() && self.after.is_none()
    }

    /// It ended one and opened another, which is what `COMMIT AND CHAIN` does.
    pub fn chained(&self) -> bool {
        self.tracks && self.before.is_some() && self.after.is_some() && self.before != self.after
    }

    /// A transaction was open throughout and is the same one.
    pub fn stayed_open(&self) -> bool {
        self.tracks && self.before.is_some() && self.before == self.after
    }
}

#[derive(Clone)]
pub struct ActiveConnection {
    pub config: ConnectionConfig,
    pub status: ConnectionStatus,
    pub provider: Option<Arc<dyn DbProvider>>,
    pub databases: Option<Vec<DatabaseInfo>>,
    pub expanded_databases: HashMap<String, Vec<TableInfo>>,
    pub db_views: HashMap<String, Vec<String>>,
    pub db_procedures: HashMap<String, Vec<ProcedureInfo>>,
    pub db_sequences: HashMap<String, Vec<SequenceInfo>>,
    pub db_events: HashMap<String, Vec<EventInfo>>,
    pub expanded_tables: HashMap<(String, String), Arc<[ColumnInfo]>>,
    pub table_indexes: HashMap<(String, String), Vec<IndexInfo>>,
    pub table_fks: HashMap<(String, String), Vec<FkInfo>>,
    pub table_triggers: HashMap<(String, String), Vec<TriggerInfo>>,
    /// The foreign keys from and to the tables of a database, for those whose rows have
    /// been followed from one table to another.
    pub foreign_keys: HashMap<String, Arc<[ForeignKey]>>,
    pub expanded_database_set: HashSet<String>,
    pub expanded_table_set: HashSet<(String, String)>,
    /// When the transaction this connection is holding opened, or `None` when
    /// it holds none.
    ///
    /// Read from the provider after every statement rather than worked out
    /// here from the statement's text. The provider is the only place that
    /// knows: it is the one holding the connection, and it already has to tell
    /// `COMMIT AND CHAIN` from `COMMIT`, and `ROLLBACK TO SAVEPOINT` from
    /// `ROLLBACK`, to decide whether to let the connection go. A second reading
    /// of the same statements here would disagree with it on exactly those.
    pub transaction_open_since: Option<Instant>,
    /// What the last statement on this connection did to its transaction.
    ///
    /// The level above says what is open now; this says what changed, and only
    /// the change can tell a `COMMIT` that ended a transaction from a `COMMIT`
    /// that had none to end. Both look identical afterwards.
    pub last_transaction_edge: Option<TransactionEdge>,
    /// What the driver had to say about the last statement's result, such as that a
    /// scan stopped before its end.
    pub last_notes: Vec<String>,
    /// Bumped every time the connection is torn down or replaced. Tasks capture
    /// it before they start and compare on completion, so a slow connect,
    /// refresh or prefetch belonging to a previous incarnation cannot write its
    /// result -- otherwise it would silently resurrect a connection the user
    /// just disconnected.
    epoch: u64,
}

impl ActiveConnection {
    pub(crate) fn new(config: ConnectionConfig) -> Self {
        Self {
            config,
            status: ConnectionStatus::Disconnected,
            provider: None,
            databases: None,
            expanded_databases: HashMap::new(),
            db_views: HashMap::new(),
            db_procedures: HashMap::new(),
            db_sequences: HashMap::new(),
            db_events: HashMap::new(),
            expanded_tables: HashMap::new(),
            table_indexes: HashMap::new(),
            table_fks: HashMap::new(),
            table_triggers: HashMap::new(),
            foreign_keys: HashMap::new(),
            expanded_database_set: HashSet::new(),
            expanded_table_set: HashSet::new(),
            transaction_open_since: None,
            last_transaction_edge: None,
            last_notes: Vec::new(),
            epoch: 0,
        }
    }
}

pub enum DatabaseStoreEvent {
    ConnectionsChanged,
    SchemaChanged,
    ExecJobsChanged,
    /// A statement began or ended, or a stop was asked for.
    QueriesChanged,
    SavedQueriesChanged,
    /// Why they are not in step with the disk, for the reader.
    SavedQueriesFailed(String),
}

/// The foreign keys of one database on their way, for everybody who waits for them.
pub(crate) type ForeignKeysRead =
    Shared<Task<std::result::Result<Arc<[ForeignKey]>, SharedString>>>;

/// Whichever kind of tunnel keeps a connection's underlying driver reachable
/// on `127.0.0.1`, held alive for as long as the connection is open. Neither
/// variant's payload is read again after construction -- it exists only so
/// `Drop` tears the tunnel process down when the connection closes.
#[allow(dead_code)]
enum ActiveTunnel {
    Ssh(SshTunnel),
    Kubernetes(KubernetesTunnel),
}

pub struct DatabaseStore {
    pub connections: Tracked<Vec<ActiveConnection>>,
    pub folders: Tracked<Vec<Folder>>,
    pub query_history: Vec<String>,
    pub active_connection_id: Option<ConnectionId>,
    tunnels: HashMap<ConnectionId, ActiveTunnel>,
    ddl_cache: HashMap<ConnectionId, DdlCache>,
    schema_cache: HashMap<ConnectionId, Arc<SchemaCache>>,
    /// Where the snapshots are kept, or `None` under test, which must not touch
    /// the reader's own.
    schema_cache_directory: Option<PathBuf>,
    /// The last change made to that directory. Each one waits for the one before
    /// it, so a slow write cannot land after a later one.
    schema_cache_writes: Task<()>,
    prefetching_schema: HashSet<ConnectionId>,
    /// (tables introspected so far, planned total) for a connection whose
    /// prefetch has reached the column-loading phase -- see
    /// `prefetch_full_schema`. Absent while the database/table lists
    /// themselves are still being listed, since no total is known yet.
    schema_load_progress: HashMap<ConnectionId, (usize, usize)>,
    /// The error text of the most recent failed prefetch, shown on hover by
    /// the tree row's status affordance. Cleared as soon as a prefetch for
    /// the same connection succeeds.
    schema_load_errors: HashMap<ConnectionId, String>,
    /// The reader's own queries running on each connection. The schema reader
    /// looks at this and stands aside: reading a schema ahead of time is meant
    /// to keep out of the reader's way, not to queue in front of them on the
    /// one connection they have.
    queries_in_flight: HashMap<ConnectionId, Arc<AtomicUsize>>,
    /// Every statement being run, for the lists and buttons that show and stop
    /// them. Kept apart from the counter above, which only has to say whether
    /// anything is running.
    running_queries: Arc<RunningQueries>,
    /// The schemas a statement has just changed, waiting to be read again once no
    /// other statement follows it.
    schemas_to_reread: HashMap<(ConnectionId, String), SchemaToReread>,
    /// How many times a stop was asked for on each connection. A script that
    /// runs statement after statement compares this with what it saw when it
    /// began, so a stop that comes between two statements still stops it.
    stop_requests: HashMap<ConnectionId, u64>,
    /// The stop in progress on a connection, for whoever has to tell the reader
    /// how it ended.
    stops_in_progress: HashMap<ConnectionId, Shared<oneshot::Receiver<CancelReport>>>,
    /// How the last stop on each connection ended. A statement that was stopped
    /// can answer after the stop has settled, and it still has to be able to
    /// tell the reader what happened.
    last_stops: HashMap<ConnectionId, CancelReport>,
    /// Each with a number, which tells whether the read that ends is still the one asked
    /// for: a schema that changes in between is read again.
    foreign_key_reads: HashMap<(ConnectionId, String), (usize, ForeignKeysRead)>,
    next_foreign_keys_read: usize,
    pub(crate) saved_queries: SavedQueries,
    run_configurations: Vec<RunConfiguration>,
    pub exec_jobs: Vec<crate::sql_exec::ExecJob>,
    pub(crate) next_exec_job_id: usize,
    /// Whether the saved connections have been read from disk. Until then an
    /// empty list means "not read yet", not "there are none".
    connections_loaded: bool,
}

/// One of the reader's queries, counted as running for as long as this is held.
pub struct QueryInFlight(Arc<AtomicUsize>);

impl Drop for QueryInFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long the schema reader waits before looking again at whether the reader
/// still has a query of their own running.
const WHILE_THE_READER_IS_BUSY: Duration = Duration::from_millis(150);

/// For how long standing aside is worth it. A reader who keeps the connection
/// busy for this long is not going to be interrupted by one more schema read,
/// and a schema that is never read is a tree that never fills in -- so past
/// this the reader's queries and the schema share the connection as they did
/// before, a chunk each.
const ONLY_STAND_ASIDE_FOR: Duration = Duration::from_secs(30);

/// Stands aside while the reader has a query running on this connection. Both
/// share one physical connection, so a schema read that starts now is a schema
/// read the reader waits behind.
async fn while_the_reader_is_busy(
    store: &gpui::WeakEntity<DatabaseStore>,
    id: ConnectionId,
    cx: &mut gpui::AsyncApp,
) {
    // Counted from what was waited for rather than read off the clock: the two
    // agree, and only the count moves when a test drives the clock itself.
    let mut stood_aside_for = Duration::ZERO;
    loop {
        let busy = store
            .read_with(cx, |store, _| store.the_reader_has_a_query_running(id))
            .unwrap_or(false);
        if !busy {
            return;
        }
        if stood_aside_for >= ONLY_STAND_ASIDE_FOR {
            log::info!(
                "db_client: the schema reader stood aside for {stood_aside_for:?} and is \
                 carrying on"
            );
            return;
        }
        cx.background_executor()
            .timer(WHILE_THE_READER_IS_BUSY)
            .await;
        stood_aside_for += WHILE_THE_READER_IS_BUSY;
    }
}

/// App-global handle to the single workspace `DatabaseStore`, set when the
/// Database Explorer panel initializes. Lets non-UI callers (CLI, agent tools)
/// reach the live connections.
pub struct GlobalDatabaseStore(pub Entity<DatabaseStore>);

impl Global for GlobalDatabaseStore {}

/// Plain query result handed to non-UI callers (CLI, agent tools), free of any
/// `db_client` types so the consuming crates need not depend on it.
pub struct CliQueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_affected: u64,
    pub execution_time_ms: u64,
}

/// One entry of the tree — a folder or a connection — for the drag-and-drop
/// reordering API on `DatabaseStore`. Folders and connections share one
/// `order` space per parent (see `next_order_in`), so a "sibling" list mixes
/// both kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeItemRef {
    Folder(FolderId),
    Connection(ConnectionId),
}

/// Where a dragged item lands relative to the anchor sibling it was dropped
/// next to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativePosition {
    Before,
    After,
}

/// Whether `error` is what a statement fails with when the server was asked to
/// stop it, or its session was ended to do so.
fn looks_like_being_stopped(error: &anyhow::Error) -> bool {
    crate::query_runs::is_cancelled(error)
        || db_client::interrupt::is_interruption(error)
        || db_client::is_transport_error(error)
}

/// What a stop is about: the connection as it was when the stop was asked for.
/// The connection can be replaced while the server is given its time, and the
/// transaction to roll back is the one the statement was in, on the provider
/// the statement ran on.
struct StopTarget {
    connection: ConnectionId,
    epoch: u64,
    provider: Option<Arc<dyn DbProvider>>,
    /// The transaction that was open when the stop was asked for.
    transaction_at_stop: Option<Instant>,
}

/// How long the server is given to stop a statement it was asked to stop, and
/// then to end a session it was asked to end, before the caller stops waiting.
const HOW_LONG_THE_SERVER_IS_GIVEN: Duration = Duration::from_secs(5);

const HOW_OFTEN_TO_LOOK_AT_THE_STATEMENTS: Duration = Duration::from_millis(100);

/// How many looks fit in the time the server is given. Counted rather than
/// read off a clock, so the wait is the same wherever the clock is faked.
const LOOKS_WHILE_THE_SERVER_IS_GIVEN_ITS_TIME: u128 =
    HOW_LONG_THE_SERVER_IS_GIVEN.as_millis() / HOW_OFTEN_TO_LOOK_AT_THE_STATEMENTS.as_millis();

/// Asks the server to stop `running`, waits for them to end, asks harder when
/// they do not, and gives up on them when that does not help either.
async fn stop_what_runs(
    provider: Option<&Arc<dyn DbProvider>>,
    queries: &Arc<RunningQueries>,
    running: &[u64],
    report: &mut CancelReport,
    cx: &mut AsyncApp,
) {
    let still_running = || running.iter().any(|id| queries.is_running(*id));
    let Some(provider) = provider.filter(|provider| provider.can_interrupt()) else {
        queries.abandon(running);
        return;
    };
    match provider.interrupt(Interrupt::Statement).await {
        Ok(Interrupted::Requested) => report.server_stopped = true,
        Ok(Interrupted::NothingRunning | Interrupted::Unsupported) => {}
        Err(error) => log::warn!("asking the server to stop a statement: {error:#}"),
    }
    if wait_until(|| !still_running(), cx).await {
        return;
    }
    match provider.interrupt(Interrupt::Session).await {
        Ok(Interrupted::Requested) => {
            report.server_stopped = true;
            report.session_ended = true;
        }
        Ok(Interrupted::NothingRunning | Interrupted::Unsupported) => {}
        Err(error) => log::warn!("asking the server to end the session: {error:#}"),
    }
    if wait_until(|| !still_running(), cx).await {
        return;
    }
    queries.abandon(running);
    report.server_stopped = false;
}

/// Whether `done` became true within [`HOW_LONG_THE_SERVER_IS_GIVEN`].
async fn wait_until(done: impl Fn() -> bool, cx: &mut AsyncApp) -> bool {
    for _ in 0..LOOKS_WHILE_THE_SERVER_IS_GIVEN_ITS_TIME {
        if done() {
            return true;
        }
        cx.background_executor()
            .timer(HOW_OFTEN_TO_LOOK_AT_THE_STATEMENTS)
            .await;
    }
    done()
}

/// Rolls back the transaction the stopped statement was in, and says so in the
/// report.
///
/// The provider is asked rather than assumed: a driver that holds none has
/// nothing to roll back. And it is the transaction that was open when the stop
/// was asked for: one that ended since, or that another console opened since,
/// is not the reader's to lose.
async fn roll_back_what_is_held(
    store: &gpui::WeakEntity<DatabaseStore>,
    target: &StopTarget,
    report: &mut CancelReport,
    cx: &mut AsyncApp,
) {
    let Some(provider) = target.provider.as_ref() else {
        return;
    };
    let now = provider.transaction_open_since();
    let still_the_same_transaction = match (target.transaction_at_stop, now) {
        (_, None) => false,
        // None was open at the stop and one is now: the stopped statement
        // opened it, which is what a rollback of its transaction is for.
        (None, Some(_)) => true,
        (Some(at_stop), Some(now)) => at_stop == now,
    };
    if !still_the_same_transaction {
        return;
    }
    match provider.rollback_transaction().await {
        Ok(()) => report.rolled_back = true,
        Err(error) => report.rollback_failed = Some(format!("{error:#}")),
    }
    let open_since = provider.transaction_open_since();
    store
        .update(cx, |store, cx| {
            // The transaction belonged to the connection it was opened on, not
            // to whatever replaced it.
            if let Some(connection) = store.connection_at_epoch(target.connection, target.epoch) {
                connection.transaction_open_since = open_since;
                cx.emit(DatabaseStoreEvent::ConnectionsChanged);
                cx.notify();
            }
        })
        .ok();
}

/// How often the open transactions are looked at: to see whether one has been
/// left too long, and to bring the age shown beside it up to date.
///
/// Half a minute rather than every second. The age is shown in minutes, so a
/// second-by-second redraw would change nothing on the screen most of the
/// time, and the limit it is compared against is measured in minutes too.
const HOW_OFTEN_TO_LOOK: Duration = Duration::from_secs(30);

impl DatabaseStore {
    /// Whether any connection is holding a transaction open.
    pub fn holds_a_transaction(&self) -> bool {
        self.connections
            .iter()
            .any(|conn| conn.transaction_open_since.is_some())
    }

    /// The connections whose transaction has been open longer than that
    /// connection's own limit allows.
    fn transactions_left_too_long(&self) -> Vec<ConnectionId> {
        let now = Instant::now();
        self.connections
            .iter()
            .filter(|conn| {
                let Some(limit) = conn.config.transaction_idle_limit() else {
                    return false;
                };
                conn.transaction_open_since
                    .is_some_and(|opened| now.saturating_duration_since(opened) >= limit)
            })
            .map(|conn| conn.config.id)
            .collect()
    }

    /// Commits the transaction one connection is holding.
    pub fn commit_transaction(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.finish_the_transaction(id, true, cx)
    }

    /// Rolls back the transaction one connection is holding.
    ///
    /// Safe to call when there is none: it is what everything that goes wrong
    /// reaches for -- a window closing, an idle transaction expiring, a reader
    /// pressing the button twice -- and none of those can check and then act
    /// without a gap in between.
    pub fn rollback_transaction(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.finish_the_transaction(id, false, cx)
    }

    fn finish_the_transaction(
        &mut self,
        id: ConnectionId,
        commit: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        let Some(provider) = conn.provider.clone() else {
            return Task::ready(Err(anyhow::anyhow!("Connection is not open")));
        };
        let epoch = conn.epoch;
        cx.spawn(async move |this, cx| {
            let answer = if commit {
                provider.commit_transaction().await
            } else {
                provider.rollback_transaction().await
            };
            // Read back from the provider rather than assumed: a commit that
            // the server refused leaves the transaction open, and telling the
            // reader it is closed would invite them to walk away from work
            // that is still staged and still holding locks.
            let open_since = provider.transaction_open_since();
            this.update(cx, |store, cx| {
                // The transaction belonged to the connection it was opened on,
                // not to whatever replaced it.
                if let Some(conn) = store.connection_at_epoch(id, epoch) {
                    conn.transaction_open_since = open_since;
                    cx.emit(DatabaseStoreEvent::ConnectionsChanged);
                    cx.notify();
                }
            })
            .ok();
            answer
        })
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        let schema_cache_directory = (!cfg!(test)).then(schema_cache_directory_path);
        let mut schema_cache_writes = Task::ready(());

        // Skip disk load under test: it would read the user's real config dir
        // (non-hermetic) and auto-connect, which drives Tokio work whose
        // cross-thread wakes trip GPUI's deterministic test scheduler.
        if !cfg!(test) {
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async { load_tree_from_disk() })
                    .await;
                if let Ok(StoredTree {
                    folders,
                    connections: mut configs,
                }) = result
                {
                    // Passwords are stored in the OS keychain, not the JSON. Read
                    // each one back before auto-connecting. A config that still
                    // carries a non-empty password is a legacy plaintext entry;
                    // keep it so the next save migrates it into the keychain.
                    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
                    for config in &mut configs {
                        if config.password.is_empty() {
                            if let Some(password) =
                                read_connection_password(&provider, config.id, cx)
                                    .await
                                    .log_err()
                                    .flatten()
                            {
                                config.password = password;
                            }
                        }
                        if config.ssh_auth_method == SshAuthMethod::Password
                            && config.ssh_password.is_empty()
                        {
                            if let Some(password) =
                                read_connection_ssh_password(&provider, config.id, cx)
                                    .await
                                    .log_err()
                                    .flatten()
                            {
                                config.ssh_password = password;
                            }
                        }
                    }
                    let auto_connect_ids: Vec<_> = configs
                        .iter()
                        .filter(|c| c.auto_connect)
                        .map(|c| c.id)
                        .collect();

                    this.update(cx, |store, cx| {
                        *store.folders = folders;
                        for config in configs {
                            store.connections.push(ActiveConnection::new(config));
                        }
                        store.hydrate_schema_caches();
                        if !store.connections.is_empty() || !store.folders.is_empty() {
                            cx.emit(DatabaseStoreEvent::ConnectionsChanged);
                            cx.notify();
                        }
                        for id in auto_connect_ids {
                            store.connect(id, cx).detach_and_log_err(cx);
                        }
                    })
                    .ok();
                }
                this.update(cx, |store, _| store.connections_loaded = true)
                    .ok();
            })
            .detach();
        }

        if !cfg!(test) {
            cx.spawn(async move |this, cx| {
                let cache = cx
                    .background_executor()
                    .spawn(async { load_ddl_cache_from_disk() })
                    .await;
                if !cache.is_empty() {
                    this.update(cx, |store, _| store.ddl_cache = cache).ok();
                }
            })
            .detach();

            // Reading may also write, when it splits up the file older editors
            // kept, so it takes its place in the queue of writes.
            let (loaded, when_loaded) = oneshot::channel();
            if let Some(directory) = schema_cache_directory.clone() {
                schema_cache_writes = cx.background_executor().spawn(async move {
                    let single_file = single_schema_cache_file_path();
                    let (cache, to_split_up) = load_schema_cache(&directory, &single_file);
                    // Before splitting up, so that nobody waits for the disk.
                    loaded.send(cache.clone()).ok();
                    if let Some(ids) = to_split_up {
                        split_up_single_schema_cache_file(&directory, &single_file, &cache, &ids);
                    }
                });
            }
            cx.spawn(async move |this, cx| {
                let cache = when_loaded.await.unwrap_or_default();
                if !cache.is_empty() {
                    this.update(cx, |store, cx| {
                        for (id, snapshot) in cache {
                            store.schema_cache.entry(id).or_insert(snapshot);
                        }
                        // Connections may already be loaded; fill their empty maps
                        // so completion is rich before any connect happens.
                        store.hydrate_schema_caches();
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();

            cx.spawn(async move |this, cx| {
                let configs = cx
                    .background_executor()
                    .spawn(async { load_run_configs_from_disk() })
                    .await;
                if !configs.is_empty() {
                    this.update(cx, |store, _| store.run_configurations = configs)
                        .ok();
                }
            })
            .detach();

            // The editor's own guard against a transaction nobody came back
            // to. It is not the same guard as the one the server was told
            // about when the transaction opened: this one ends the wait while
            // the editor is running, and the server's ends it when the editor
            // is not there to.
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(HOW_OFTEN_TO_LOOK).await;
                    let Ok(idle) = this.update(cx, |store, cx| {
                        // Redrawn on every look, not only when something
                        // expires: the badge shows how long the transaction
                        // has been open, and nothing else would bring that
                        // number up to date.
                        if store.holds_a_transaction() {
                            cx.notify();
                        }
                        store.transactions_left_too_long()
                    }) else {
                        return;
                    };
                    for id in idle {
                        if let Ok(task) =
                            this.update(cx, |store, cx| store.rollback_transaction(id, cx))
                        {
                            task.await.log_err();
                        }
                    }
                }
            })
            .detach();

            // Killing the editor runs none of this, which is why the server
            // was given a limit of its own. This is for the ordinary way an
            // editor ends: it rolls the reader's staged work back at once
            // instead of leaving the server to notice minutes later.
            cx.on_app_quit(|store, cx| {
                let rollbacks: Vec<_> = store
                    .connections
                    .iter()
                    .filter(|conn| conn.transaction_open_since.is_some())
                    .filter_map(|conn| conn.provider.clone())
                    .collect();
                cx.background_executor().spawn(async move {
                    for provider in rollbacks {
                        provider.rollback_transaction().await.log_err();
                    }
                })
            })
            .detach();
        }

        let mut store = Self {
            connections_loaded: cfg!(test),
            connections: Tracked::default(),
            folders: Tracked::default(),
            query_history: Vec::new(),
            active_connection_id: None,
            tunnels: HashMap::new(),
            ddl_cache: HashMap::new(),
            schema_cache: HashMap::new(),
            schema_cache_directory,
            schema_cache_writes,
            prefetching_schema: HashSet::new(),
            schema_load_progress: HashMap::new(),
            schema_load_errors: HashMap::new(),
            queries_in_flight: HashMap::new(),
            running_queries: Arc::new(RunningQueries::default()),
            schemas_to_reread: HashMap::new(),
            stop_requests: HashMap::new(),
            stops_in_progress: HashMap::new(),
            last_stops: HashMap::new(),
            foreign_key_reads: HashMap::new(),
            next_foreign_keys_read: 0,
            saved_queries: SavedQueries::default(),
            run_configurations: Vec::new(),
            exec_jobs: Vec::new(),
            next_exec_job_id: 0,
        };
        if !cfg!(test) {
            store.open_saved_queries(Self::saved_queries_path(), cx);
        }
        store
    }

    fn persist_ddl_cache(&self, cx: &mut Context<Self>) {
        let cache = self.ddl_cache.clone();
        cx.background_executor()
            .spawn(async move { save_ddl_cache_to_disk(&cache).log_err() })
            .detach();
    }

    /// Writes the snapshot of one connection, off the UI thread.
    fn persist_schema_snapshot(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        let Some(snapshot) = self.schema_cache.get(&id).cloned() else {
            return;
        };
        self.change_schema_cache_directory(
            move |directory| save_schema_snapshot(directory, id, &snapshot),
            cx,
        );
    }

    fn change_schema_cache_directory(
        &mut self,
        change: impl FnOnce(&Path) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = self.schema_cache_directory.clone() else {
            return;
        };
        let earlier = std::mem::replace(&mut self.schema_cache_writes, Task::ready(()));
        self.schema_cache_writes = cx.background_executor().spawn(async move {
            earlier.await;
            change(&directory).log_err();
        });
    }

    fn persist_run_configurations(&self, cx: &mut Context<Self>) {
        if cfg!(test) {
            return;
        }
        let configs = self.run_configurations.clone();
        cx.background_executor()
            .spawn(async move { save_run_configs_to_disk(&configs).log_err() })
            .detach();
    }

    pub fn run_configurations(&self) -> &[RunConfiguration] {
        &self.run_configurations
    }

    /// The saved run configuration for `path`, if any. `path` is compared as
    /// given (callers are expected to pass an absolute, canonicalized path,
    /// matching how it was stored).
    pub fn run_configuration_for_path(&self, path: &std::path::Path) -> Option<&RunConfiguration> {
        self.run_configurations
            .iter()
            .find(|config| config.file_path == path)
    }

    /// Saves `config`, replacing any existing configuration for the same file
    /// path (a file has at most one run configuration at a time).
    pub fn set_run_configuration(&mut self, config: RunConfiguration, cx: &mut Context<Self>) {
        self.run_configurations
            .retain(|existing| existing.file_path != config.file_path);
        self.run_configurations.push(config);
        self.persist_run_configurations(cx);
    }

    pub fn remove_run_configuration(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) {
        self.run_configurations.retain(|config| config.id != id);
        self.persist_run_configurations(cx);
    }

    /// Fills each connection's empty schema maps from the persisted snapshot so
    /// completion has data offline and right after startup. Never overwrites
    /// live data already fetched from the server.
    fn hydrate_schema_caches(&mut self) {
        self.hydrate_schema_caches_of(None);
    }

    /// The same, for one connection: whatever resets a connection throws its
    /// live maps away, and the snapshot on disk is what a restart would have
    /// filled them from. Without this the reader has to restart the editor to
    /// see the contents of a database they have already read once.
    fn hydrate_schema_cache_of(&mut self, id: ConnectionId) {
        self.hydrate_schema_caches_of(Some(id));
    }

    fn hydrate_schema_caches_of(&mut self, only: Option<ConnectionId>) {
        for conn in self.connections.iter_mut() {
            if only.is_some_and(|id| id != conn.config.id) {
                continue;
            }
            let Some(snapshot) = self.schema_cache.get(&conn.config.id) else {
                continue;
            };
            if conn.databases.is_none() && !snapshot.databases.is_empty() {
                conn.databases = Some(snapshot.databases.clone());
            }
            for (database, tables) in &snapshot.tables {
                conn.expanded_databases
                    .entry(database.clone())
                    .or_insert_with(|| tables.clone());
            }
            for (database, views) in &snapshot.views {
                conn.db_views
                    .entry(database.clone())
                    .or_insert_with(|| views.clone());
            }
            for (database, tables) in &snapshot.columns {
                for (table, columns) in tables {
                    conn.expanded_tables
                        .entry((database.clone(), table.clone()))
                        .or_insert_with(|| columns.clone());
                }
            }
        }
    }

    /// Loads the full schema (every database, its tables/views, and the columns
    /// of the primary database) into the in-memory maps in the background, then
    /// persists it, so the completion provider answers instantly and offline.
    /// Bounded by `MAX_PREFETCH_*` and idempotent per connection (a second call
    /// while one is in flight is a no-op). Columns of non-primary databases stay
    /// lazy to keep the round-trip count sane on large servers.
    /// Counts one of the reader's queries as running on `id` until the returned
    /// marker is dropped -- including when the task holding it is cancelled.
    fn a_query_starts(&mut self, id: ConnectionId) -> QueryInFlight {
        let counter = self.queries_in_flight.entry(id).or_default().clone();
        counter.fetch_add(1, Ordering::SeqCst);
        QueryInFlight(counter)
    }

    pub fn the_reader_has_a_query_running(&self, id: ConnectionId) -> bool {
        self.queries_in_flight
            .get(&id)
            .is_some_and(|counter| counter.load(Ordering::SeqCst) > 0)
    }

    pub fn prefetch_full_schema(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Ok(()));
        };
        // What was read before still describes the server, so the reader gets
        // their connection to themselves. `refresh_schema_cache` is the way to
        // ask for it again.
        if !worth_reading_the_schema_again(
            self.schema_cache.get(&id).map(|cache| {
                (
                    cache.cached_at_unix_ms,
                    cache.tables.values().any(|tables| !tables.is_empty()),
                )
            }),
            SystemTime::now(),
        ) {
            return Task::ready(Ok(()));
        }
        if !self.prefetching_schema.insert(id) {
            return Task::ready(Ok(()));
        }
        // Drop any progress left over from a run this connection interrupted
        // (e.g. a disconnect mid-prefetch), so this run starts as an
        // indeterminate spinner instead of showing a stale fraction until it
        // reaches the column-loading phase and recomputes its own total.
        self.schema_load_progress.remove(&id);
        let preferred_database = conn.config.starting_database().filter(|d| !d.is_empty());
        let name = format!("Reading the tables of {}", conn.config.label);
        let listed = RunningWorkRegistry::add(cx, name, None);

        cx.spawn(async move |this, cx| {
            let progress = listed.progress();
            // Captured out here so the failure handling below can tell whether
            // the connection it is about to blame is still the same one.
            let mut prefetched_epoch = None;
            let outcome = async {
                let provider = this
                    .update(cx, |store, cx| store.ensure_connected(id, cx))?
                    .await?;
                let epoch = this
                    .read_with(cx, |store, _| store.connection_epoch(id))?
                    .context("connection removed while prefetching its schema")?;
                prefetched_epoch = Some(epoch);
                let databases = provider.list_databases().await?;
                let primary = preferred_database
                    .clone()
                    .or_else(|| databases.first().map(|d| d.name.clone()));

                let mut cache = SchemaCache {
                    databases: databases.clone(),
                    ..Default::default()
                };
                for info in databases.iter().take(MAX_PREFETCH_DATABASES) {
                    while_the_reader_is_busy(&this, id, cx).await;
                    let database = info.name.clone();
                    let tables = provider.list_tables(&database).await.unwrap_or_default();
                    let views = provider.list_views(&database).await.unwrap_or_default();
                    cache.tables.insert(database.clone(), tables);
                    cache.views.insert(database, views);
                }
                if databases.len() > MAX_PREFETCH_DATABASES {
                    log::info!(
                        "db_client: schema prefetch capped at {} of {} databases",
                        MAX_PREFETCH_DATABASES,
                        databases.len()
                    );
                }

                // Load columns primary-database-first, then the rest in listing
                // order, spending a shared budget so many large schemas can't
                // issue thousands of describe_table calls.
                let mut column_order: Vec<String> = Vec::new();
                if let Some(primary_database) = primary
                    .clone()
                    .filter(|database| cache.tables.contains_key(database))
                {
                    column_order.push(primary_database);
                }
                for info in databases.iter().take(MAX_PREFETCH_DATABASES) {
                    if !column_order.contains(&info.name) {
                        column_order.push(info.name.clone());
                    }
                }

                // Total tables this prefetch plans to `describe_table`, capped the
                // same way the loop below is, so a determinate progress bar's
                // denominator matches what will actually be attempted.
                let tables_planned: usize = column_order
                    .iter()
                    .filter_map(|database| cache.tables.get(database))
                    .map(|tables| tables.len().min(MAX_PREFETCH_TABLES_PER_DATABASE))
                    .sum::<usize>()
                    .min(MAX_PREFETCH_COLUMN_TABLES_TOTAL);
                if tables_planned > 0 {
                    this.update(cx, |store, cx| {
                        store.schema_load_progress.insert(id, (0, tables_planned));
                        cx.notify();
                    })
                    .ok();
                }

                let mut column_budget = MAX_PREFETCH_COLUMN_TABLES_TOTAL;
                let mut budget_skipped: Vec<String> = Vec::new();
                let mut tables_introspected: usize = 0;
                for database in &column_order {
                    let Some(tables) = cache.tables.get(database) else {
                        continue;
                    };
                    if column_budget == 0 {
                        if !tables.is_empty() {
                            budget_skipped.push(database.clone());
                        }
                        continue;
                    }
                    let total = tables.len();
                    let per_database_limit = MAX_PREFETCH_TABLES_PER_DATABASE.min(column_budget);
                    let wanted: Vec<String> = tables
                        .iter()
                        .take(per_database_limit)
                        .map(|table| table.name.clone())
                        .collect();
                    // One exchange for the whole schema where the server can
                    // answer that way. Asking table by table is a round trip
                    // each, and on a server reached over a slow link a schema of
                    // three hundred tables is a minute of talking through the one
                    // connection the reader's queries need.
                    while_the_reader_is_busy(&this, id, cx).await;
                    let columns: HashMap<String, Arc<[ColumnInfo]>> = provider
                        .describe_database(database, &wanted)
                        .await
                        .log_err()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(table, columns)| (table, columns.into()))
                        .collect();
                    tables_introspected += wanted.len();
                    if tables_planned > 0 {
                        progress.set(tables_introspected as f32 / tables_planned as f32);
                        this.update(cx, |store, cx| {
                            store
                                .schema_load_progress
                                .insert(id, (tables_introspected.min(tables_planned), tables_planned));
                            cx.notify();
                        })
                        .ok();
                    }
                    column_budget = column_budget.saturating_sub(total.min(per_database_limit));
                    if total > per_database_limit {
                        log::info!(
                            "db_client: schema prefetch loaded columns for {} of {} tables in {database}",
                            per_database_limit,
                            total
                        );
                    }
                    if !columns.is_empty() {
                        cache.columns.insert(database.clone(), columns);
                    }
                }
                if !budget_skipped.is_empty() {
                    log::info!(
                        "db_client: schema prefetch column budget of {} exhausted; columns not loaded for {} databases: {}",
                        MAX_PREFETCH_COLUMN_TABLES_TOTAL,
                        budget_skipped.len(),
                        budget_skipped.join(", ")
                    );
                }

                cache.cached_at_unix_ms = Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as i64)
                        .unwrap_or(0),
                );

                this.update(cx, |store, cx| {
                    // A disconnect while the prefetch was running means this
                    // schema belongs to a connection the user already closed.
                    if store.connection_at_epoch(id, epoch).is_none() {
                        return;
                    }
                    if let Some(conn) = store.connections.iter_mut().find(|c| c.config.id == id) {
                        conn.databases = Some(cache.databases.clone());
                        for (database, tables) in &cache.tables {
                            conn.expanded_databases.insert(database.clone(), tables.clone());
                        }
                        for (database, views) in &cache.views {
                            conn.db_views.insert(database.clone(), views.clone());
                        }
                        for (database, columns) in &cache.columns {
                            for (table, cols) in columns {
                                conn.expanded_tables
                                    .insert((database.clone(), table.clone()), cols.clone());
                            }
                        }
                    }
                    store.schema_cache.insert(id, Arc::new(cache));
                    store.persist_schema_snapshot(id, cx);
                    store.schema_load_errors.remove(&id);
                    cx.emit(DatabaseStoreEvent::SchemaChanged);
                    cx.notify();
                })?;
                anyhow::Ok(())
            }
            .await;
            drop(listed);
            this.update(cx, |store, cx| {
                store.prefetching_schema.remove(&id);
                store.schema_load_progress.remove(&id);
                if let (Err(error), Some(epoch)) = (&outcome, prefetched_epoch) {
                    store.note_operation_failure(id, epoch, error, cx);
                    store.schema_load_errors.insert(id, error.to_string());
                }
            })
            .ok();
            outcome
        })
    }

    pub fn connections(&self) -> &[ActiveConnection] {
        &self.connections
    }

    /// The schema-cache status of one connection, for the tree row's status
    /// affordance. Checked in priority order: a prefetch in flight always
    /// wins (even over a previous failure or a still-valid old cache), then
    /// the last failure, then whatever is cached. `None` means the row shows
    /// nothing -- no prefetch has ever run for this connection.
    pub fn schema_cache_status(&self, id: ConnectionId) -> Option<SchemaCacheStatus> {
        if self.prefetching_schema.contains(&id) {
            return Some(SchemaCacheStatus::Loading {
                progress: self.schema_load_progress.get(&id).copied(),
            });
        }
        if let Some(reason) = self.schema_load_errors.get(&id) {
            return Some(SchemaCacheStatus::Failed {
                reason: reason.clone(),
            });
        }
        let cache = self.schema_cache.get(&id)?;
        let age = cache.cached_at_unix_ms.and_then(|cached_at_unix_ms| {
            let cached_at = UNIX_EPOCH.checked_add(Duration::from_millis(
                u64::try_from(cached_at_unix_ms).ok()?,
            ))?;
            SystemTime::now().duration_since(cached_at).ok()
        });
        Some(SchemaCacheStatus::Cached { age })
    }

    /// Flattens the prefetched schema cache of `id` into a single searchable
    /// list of databases/tables/views/columns for the go-to-object palette.
    /// Reads only what `prefetch_full_schema` already loaded -- never issues
    /// a query itself, so an unprefetched connection simply returns nothing.
    pub fn schema_objects(&self, id: ConnectionId) -> Vec<SchemaObjectRef> {
        let Some(cache) = self.schema_cache.get(&id) else {
            return Vec::new();
        };
        let mut objects = Vec::new();
        for db in &cache.databases {
            objects.push(SchemaObjectRef {
                kind: SchemaObjectKind::Database,
                database: db.name.clone(),
                table: None,
                column: None,
            });
            if let Some(tables) = cache.tables.get(&db.name) {
                for table in tables {
                    objects.push(SchemaObjectRef {
                        kind: SchemaObjectKind::Table,
                        database: db.name.clone(),
                        table: Some(table.name.clone()),
                        column: None,
                    });
                }
            }
            if let Some(views) = cache.views.get(&db.name) {
                for view_name in views {
                    objects.push(SchemaObjectRef {
                        kind: SchemaObjectKind::View,
                        database: db.name.clone(),
                        table: Some(view_name.clone()),
                        column: None,
                    });
                }
            }
            if let Some(tables_columns) = cache.columns.get(&db.name) {
                for (table_name, columns) in tables_columns {
                    for column in columns.iter() {
                        objects.push(SchemaObjectRef {
                            kind: SchemaObjectKind::Column,
                            database: db.name.clone(),
                            table: Some(table_name.clone()),
                            column: Some(column.name.clone()),
                        });
                    }
                }
            }
        }
        objects
    }

    /// The tables and views of every connection, as far as they were read before,
    /// whether it is connected now or not. Asks no server.
    pub(crate) fn known_tables(&self) -> Vec<KnownTables> {
        self.connections
            .iter()
            .map(|connection| {
                let id = connection.config.id;
                let cached = self.schema_cache.get(&id).cloned();
                let mut opened: Vec<_> = connection
                    .expanded_databases
                    .iter()
                    .filter(|(database, _)| {
                        cached
                            .as_ref()
                            .is_none_or(|cache| !cache.tables.contains_key(*database))
                    })
                    .map(|(database, tables)| {
                        let views = connection.db_views.get(database).cloned();
                        (database.clone(), tables.clone(), views.unwrap_or_default())
                    })
                    .collect();
                opened.sort_by(|(one, ..), (other, ..)| one.cmp(other));
                KnownTables {
                    connection_id: id,
                    connection: self.path_of(&connection.config),
                    cached,
                    opened,
                }
            })
            .collect()
    }

    /// The name of a connection after those of the folders it is in.
    fn path_of(&self, config: &ConnectionConfig) -> String {
        let mut names = vec![config.label.as_str()];
        let mut folder_id = config.folder_id;
        // A folder that is its own ancestor in a file edited by hand must not hang this.
        for _ in 0..self.folders.len() {
            let Some(folder) = self
                .folders
                .iter()
                .find(|folder| Some(folder.id) == folder_id)
            else {
                break;
            };
            names.push(&folder.name);
            folder_id = folder.parent_id;
        }
        names.reverse();
        names.join("/")
    }

    /// Resolves `connection` (an id or its label) to a `ConnectionId`, the
    /// same lookup `run_query_for_cli` uses so a connection can be named
    /// either way.
    pub fn resolve_connection_id(&self, connection: &str) -> Option<ConnectionId> {
        self.connections
            .iter()
            .find(|c| c.config.id.to_string() == connection || c.config.label == connection)
            .map(|c| c.config.id)
    }

    /// Cached column info for one table, read only from what
    /// `prefetch_full_schema` already loaded -- never issues a query itself.
    /// Returns nothing if the table hasn't been cached yet.
    pub fn cached_table_columns(
        &self,
        id: ConnectionId,
        database: &str,
        table: &str,
    ) -> Arc<[ColumnInfo]> {
        self.schema_cache
            .get(&id)
            .and_then(|cache| cache.columns.get(database))
            .and_then(|tables| tables.get(table))
            .cloned()
            .unwrap_or_default()
    }

    /// Every cached table and view name for one database, read only from
    /// what `prefetch_full_schema` already loaded.
    pub fn cached_table_names(&self, id: ConnectionId, database: &str) -> Vec<String> {
        let Some(cache) = self.schema_cache.get(&id) else {
            return Vec::new();
        };
        let mut names: Vec<String> = cache
            .tables
            .get(database)
            .map(|tables| tables.iter().map(|table| table.name.clone()).collect())
            .unwrap_or_default();
        if let Some(views) = cache.views.get(database) {
            names.extend(views.iter().cloned());
        }
        names
    }

    pub fn active_connection_id(&self) -> Option<ConnectionId> {
        self.active_connection_id
    }

    /// Returns the app-global store handle if the Database Explorer panel has
    /// been initialized. External callers (CLI handler, agent tools) reach the
    /// store through here rather than the workspace-scoped panel.
    pub fn global(cx: &App) -> Option<Entity<DatabaseStore>> {
        cx.try_global::<GlobalDatabaseStore>().map(|g| g.0.clone())
    }

    /// Whether the saved connections have been read from disk yet.
    pub fn connections_loaded(&self) -> bool {
        self.connections_loaded
    }

    /// The statement a console of `connection` (an id or a label) runs with its
    /// cursor at `position` in `text`, read with the dialect of its driver.
    pub fn statement_for_cli(
        &self,
        connection: &str,
        text: &str,
        position: crate::statement_chooser::PositionInText,
    ) -> Result<crate::statement_chooser::StatementAtPosition> {
        let connection = self
            .connections
            .iter()
            .find(|c| c.config.id.to_string() == connection || c.config.label == connection)
            .with_context(|| format!("No database connection matching '{connection}'"))?;
        let dialect = crate::sql_ast::splitting_dialect_for_driver(connection.config.driver);
        crate::statement_chooser::statement_at_position(text, position, dialect.as_deref())
            .map_err(anyhow::Error::msg)
    }

    /// Saved connections as `(id, label, driver)` tuples, without credentials.
    /// Used by the CLI/agent surfaces that must never expose passwords.
    pub fn connection_summaries(&self) -> Vec<(String, String, String)> {
        self.connections
            .iter()
            .map(|c| {
                (
                    c.config.id.to_string(),
                    c.config.label.clone(),
                    c.config.driver.to_string(),
                )
            })
            .collect()
    }

    /// Resolves `connection` (a connection id or its label), connects if the
    /// provider is not live yet, then runs `sql`. Used by the CLI handler and
    /// agent tools so they share one execution path with the panel.
    pub fn run_query_for_cli(
        &mut self,
        connection: String,
        database: Option<String>,
        sql: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<CliQueryOutput>> {
        let Some(conn) = self
            .connections
            .iter()
            .find(|c| c.config.id.to_string() == connection || c.config.label == connection)
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "No database connection matching '{connection}'"
            )));
        };
        let id = conn.config.id;
        let already_connected = conn.provider.is_some();
        let database = database
            .filter(|database| !database.is_empty())
            .or_else(|| conn.config.starting_database())
            .unwrap_or_default();

        cx.spawn(async move |this, cx| {
            if !already_connected {
                let connect_task = this.update(cx, |store, cx| store.connect(id, cx))?;
                connect_task.await?;
            }
            let query_task =
                this.update(cx, |store, cx| store.execute_query(id, database, sql, cx))?;
            let result = query_task.await?;
            Ok(CliQueryOutput {
                columns: result.columns,
                rows: result.rows,
                rows_affected: result.rows_affected,
                execution_time_ms: result.execution_time_ms,
            })
        })
    }

    /// The same lookup as `run_query_for_cli`, for a caller that may only
    /// read: the query goes to the driver's read-only path, which refuses
    /// anything but a read and runs it where the database refuses writes too.
    /// Never through `execute_query`, whose console routing would put it inside
    /// a transaction the reader has open.
    pub fn run_read_only_query_for_cli(
        &mut self,
        connection: String,
        database: Option<String>,
        query: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<CliQueryOutput>> {
        let Some(conn) = self
            .connections
            .iter()
            .find(|c| c.config.id.to_string() == connection || c.config.label == connection)
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "No database connection matching '{connection}'"
            )));
        };
        let id = conn.config.id;
        // PostgreSQL and its kin take a schema here, not a database: the
        // connection is already to its database, and naming that as the schema
        // would hide every table in `public`.
        let default_database = match conn.config.driver {
            driver if driver.lists_schemas() => None,
            _ => conn.config.database.clone(),
        };
        let database = database
            .filter(|database| !database.is_empty())
            .or(default_database)
            .unwrap_or_default();

        cx.spawn(async move |this, cx| {
            let _in_flight = this.update(cx, |store, _| store.a_query_starts(id))?;
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let result = provider.execute_read_only(&database, &query).await?;
            Ok(CliQueryOutput {
                columns: result.columns,
                rows: result.rows,
                rows_affected: result.rows_affected,
                execution_time_ms: result.execution_time_ms,
            })
        })
    }

    pub fn active_connection(&self) -> Option<&ActiveConnection> {
        let id = self.active_connection_id?;
        self.connections
            .iter()
            .find(|c| c.config.id == id && matches!(c.status, ConnectionStatus::Connected))
    }

    /// Points `id`'s connection at `database` for subsequent queries, without
    /// touching any other connection field or persisting the change — used
    /// when invoking a saved run configuration that targets a specific
    /// database, so the run always lands where the user pinned it regardless
    /// of whichever database happened to be selected last.
    pub fn set_connection_database(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(connection) = self.connections.iter_mut().find(|c| c.config.id == id) {
            // The tree lists schemas here, and a statement always spells its own
            // out. Kept as the database, one would break the next reconnect.
            if matches!(
                connection.config.driver,
                DatabaseDriver::SqlServer
                    | DatabaseDriver::DuckDb
                    | DatabaseDriver::Oracle
                    | DatabaseDriver::SapHana
            ) {
                return;
            }
            connection.config.database = Some(database);
            cx.notify();
        }
    }

    pub fn set_active_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        self.active_connection_id = Some(id);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
    }

    pub fn query_history(&self) -> &[String] {
        &self.query_history
    }

    #[cfg(test)]
    pub(crate) fn add_connected_for_test(
        &mut self,
        config: ConnectionConfig,
        provider: Arc<dyn DbProvider>,
        cx: &mut Context<Self>,
    ) {
        let id = config.id;
        // Mirrors a real connect, including the epoch bump, so calling this
        // twice for one id reconnects it rather than adding a duplicate row.
        let epoch = self.connection_epoch(id).unwrap_or(0) + 1;
        let provider = guarded(&config, provider);
        let mut conn = ActiveConnection::new(config);
        conn.status = ConnectionStatus::Connected;
        conn.provider = Some(provider);
        conn.epoch = epoch;
        match self.connections.iter_mut().find(|c| c.config.id == id) {
            Some(existing) => *existing = conn,
            None => self.connections.push(conn),
        }
        self.active_connection_id = Some(id);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_databases_for_test(
        &mut self,
        id: ConnectionId,
        databases: Option<Vec<DatabaseInfo>>,
    ) {
        if let Some(connection) = self.connections.iter_mut().find(|c| c.config.id == id) {
            connection.databases = databases;
        }
    }

    /// Says a connection is holding a transaction opened at `at`, or none.
    ///
    /// The real value is taken from the provider after every statement, which
    /// a test with no server has no way of driving. Everything that reads it
    /// reads it from here, so setting it directly is the same fact arriving by
    /// a shorter road.
    #[cfg(test)]
    pub(crate) fn set_transaction_open_for_test(
        &mut self,
        id: ConnectionId,
        at: Option<Instant>,
        cx: &mut Context<Self>,
    ) {
        if let Some(connection) = self.connections.iter_mut().find(|c| c.config.id == id) {
            connection.transaction_open_since = at;
            cx.emit(DatabaseStoreEvent::ConnectionsChanged);
            cx.notify();
        }
    }

    pub fn add_connection(&mut self, mut config: ConnectionConfig, cx: &mut Context<Self>) {
        config.order = self.next_order_in(config.folder_id);
        self.connections.push(ActiveConnection::new(config));
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// Marks a connection as on its way out, or takes the mark off again.
    ///
    /// Narrower than `update_connection` on purpose: that one rebuilds the
    /// connection from its configuration, which drops the provider and
    /// disconnects. Saying a connection is deprecated must not disconnect
    /// anybody from it -- the mark is about habits, not about access.
    pub fn set_deprecated(&mut self, id: ConnectionId, deprecated: bool, cx: &mut Context<Self>) {
        let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) else {
            return;
        };
        if conn.config.deprecated == deprecated {
            return;
        }
        conn.config.deprecated = deprecated;
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    pub fn update_connection(&mut self, mut config: ConnectionConfig, cx: &mut Context<Self>) {
        let config_id = config.id;
        if let Some(conn) = self
            .connections
            .iter_mut()
            .find(|c| c.config.id == config_id)
        {
            // The edit form does not manage tree placement; keep the existing
            // folder and order so editing a connection never moves it.
            config.folder_id = conn.config.folder_id;
            config.order = conn.config.order;
            *conn = ActiveConnection::new(config);
        } else {
            return;
        }
        self.hydrate_schema_cache_of(config_id);
        self.forget_foreign_keys(config_id);
        self.tunnels.remove(&config_id);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    pub fn duplicate_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        let Some(existing) = self.connections.iter().find(|c| c.config.id == id) else {
            return;
        };
        let mut new_config = existing.config.clone();
        new_config.id = uuid::Uuid::new_v4();
        new_config.label = format!("{} (copy)", new_config.label);
        new_config.auto_connect = false;
        self.add_connection(new_config, cx);
    }

    pub fn remove_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        self.connections.retain(|c| c.config.id != id);
        self.tunnels.remove(&id);
        // A query still running keeps its own count alive; what goes is this
        // map's hold on it, which is otherwise one entry per connection the
        // reader ever had.
        self.queries_in_flight.remove(&id);
        self.stop_requests.remove(&id);
        self.stops_in_progress.remove(&id);
        self.last_stops.remove(&id);
        self.forget_foreign_keys(id);
        self.delete_saved_queries_of(id, cx);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        cx.spawn(async move |_this, cx| {
            let provider = cx.update(|cx| zed_credentials_provider::global(cx));
            provider
                .delete_credentials(&connection_credentials_url(id), cx)
                .await
                .log_err();
            provider
                .delete_credentials(&ssh_connection_credentials_url(id), cx)
                .await
                .log_err();
        })
        .detach();
        self.persist_connections(cx);
    }

    fn persist_connections(&self, cx: &mut Context<Self>) {
        // Tests never touch the real config dir or OS keychain global.
        if cfg!(test) {
            return;
        }
        let configs: Vec<ConnectionConfig> =
            self.connections.iter().map(|c| c.config.clone()).collect();
        let folders = self.folders.clone();
        // Credentials I/O runs on the foreground (the keychain provider returns
        // non-Send futures); the JSON write is moved to a background thread.
        cx.spawn(async move |_this, cx| {
            let provider = cx.update(|cx| zed_credentials_provider::global(cx));
            for config in &configs {
                if !config.password.is_empty() {
                    store_connection_password(&provider, config, cx)
                        .await
                        .log_err();
                }
                if config.ssh_auth_method == SshAuthMethod::Password
                    && !config.ssh_password.is_empty()
                {
                    store_connection_ssh_password(&provider, config, cx)
                        .await
                        .log_err();
                }
            }
            let redacted: Vec<ConnectionConfig> = configs.iter().map(redact_password).collect();
            cx.background_executor()
                .spawn(async move {
                    save_tree_to_disk(StoredTree {
                        folders,
                        connections: redacted,
                    })
                    .log_err();
                })
                .await;
        })
        .detach();
    }

    /// Reads every connection's DB password and SSH tunnel password from the
    /// keychain, for an export bundle. A connection with neither secret set is
    /// skipped entirely.
    pub fn read_all_secrets(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Result<BTreeMap<ConnectionId, ConnectionSecrets>>> {
        let ids: Vec<ConnectionId> = self.connections.iter().map(|c| c.config.id).collect();
        cx.spawn(async move |_this, cx| {
            let provider = cx.update(|cx| zed_credentials_provider::global(cx));
            let mut secrets = BTreeMap::new();
            for id in ids {
                let password = read_connection_password(&provider, id, cx)
                    .await?
                    .unwrap_or_default();
                let ssh_password = read_connection_ssh_password(&provider, id, cx)
                    .await?
                    .unwrap_or_default();
                if !password.is_empty() || !ssh_password.is_empty() {
                    secrets.insert(
                        id,
                        ConnectionSecrets {
                            password,
                            ssh_password,
                        },
                    );
                }
            }
            Ok(secrets)
        })
    }

    /// Restores a folder tree and connections from an import bundle. Upserts by
    /// id: an existing folder/connection is updated in place, a new one is added,
    /// and nothing already present is dropped.
    pub fn restore_tree(
        &mut self,
        folders: Vec<Folder>,
        connections: Vec<ConnectionConfig>,
        cx: &mut Context<Self>,
    ) {
        for folder in folders {
            if let Some(existing) = self.folders.iter_mut().find(|f| f.id == folder.id) {
                *existing = folder;
            } else {
                self.folders.push(folder);
            }
        }
        for config in connections {
            if let Some(conn) = self
                .connections
                .iter_mut()
                .find(|c| c.config.id == config.id)
            {
                conn.config = config;
            } else {
                self.connections.push(ActiveConnection::new(config));
            }
        }
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// Writes decrypted DB and SSH tunnel passwords back to the keychain and
    /// into the in-memory configs, so an imported connection can connect (and
    /// tunnel) without a reload. Unknown connection ids are ignored.
    pub fn restore_secrets(
        &mut self,
        secrets: BTreeMap<ConnectionId, ConnectionSecrets>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let mut db_entries = Vec::new();
        let mut ssh_entries = Vec::new();
        for (id, secrets) in secrets {
            if let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) {
                if !secrets.password.is_empty() {
                    conn.config.password = secrets.password.clone();
                    db_entries.push((id, conn.config.username.clone(), secrets.password));
                }
                if !secrets.ssh_password.is_empty() {
                    conn.config.ssh_password = secrets.ssh_password.clone();
                    ssh_entries.push((
                        id,
                        conn.config.ssh_username.clone().unwrap_or_default(),
                        secrets.ssh_password,
                    ));
                }
            }
        }
        cx.notify();
        cx.spawn(async move |_this, cx| {
            let provider = cx.update(|cx| zed_credentials_provider::global(cx));
            for (id, username, password) in db_entries {
                provider
                    .write_credentials(
                        &connection_credentials_url(id),
                        &username,
                        password.as_bytes(),
                        cx,
                    )
                    .await
                    .log_err();
            }
            for (id, username, ssh_password) in ssh_entries {
                provider
                    .write_credentials(
                        &ssh_connection_credentials_url(id),
                        &username,
                        ssh_password.as_bytes(),
                        cx,
                    )
                    .await
                    .log_err();
            }
            Ok(())
        })
    }

    /// Depth of `folder_id` in the tree, where a top-level folder is depth 1.
    /// Walks parents with a visited guard so a cycle in stored data cannot loop
    /// forever. Returns 0 for an unknown id.
    pub fn folder_depth(&self, folder_id: FolderId) -> usize {
        let mut depth = 0;
        let mut current = Some(folder_id);
        let mut visited = HashSet::new();
        while let Some(id) = current {
            if !visited.insert(id) {
                break;
            }
            let Some(folder) = self.folders.iter().find(|f| f.id == id) else {
                break;
            };
            depth += 1;
            current = folder.parent_id;
        }
        depth
    }

    /// Greatest depth contained within `folder_id`, counting the folder itself
    /// as 1. Used to keep a moved subtree within `MAX_FOLDER_DEPTH`.
    fn subtree_height(&self, folder_id: FolderId) -> usize {
        let children: Vec<FolderId> = self
            .folders
            .iter()
            .filter(|f| f.parent_id == Some(folder_id))
            .map(|f| f.id)
            .collect();
        1 + children
            .into_iter()
            .map(|child| self.subtree_height(child))
            .max()
            .unwrap_or(0)
    }

    /// True when `folder_id` is `ancestor` or sits below it. Prevents moving a
    /// folder into its own subtree (which would orphan the cycle).
    fn is_descendant_of(&self, folder_id: FolderId, ancestor: FolderId) -> bool {
        let mut current = Some(folder_id);
        let mut visited = HashSet::new();
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            if !visited.insert(id) {
                break;
            }
            current = self
                .folders
                .iter()
                .find(|f| f.id == id)
                .and_then(|f| f.parent_id);
        }
        false
    }

    fn next_order_in(&self, parent_id: Option<FolderId>) -> i64 {
        let max_folder = self
            .folders
            .iter()
            .filter(|f| f.parent_id == parent_id)
            .map(|f| f.order)
            .max();
        let max_connection = self
            .connections
            .iter()
            .filter(|c| c.config.folder_id == parent_id)
            .map(|c| c.config.order)
            .max();
        max_folder.max(max_connection).map_or(0, |order| order + 1)
    }

    pub fn folders(&self) -> &[Folder] {
        &self.folders
    }

    /// Creates a folder under `parent_id` and returns its id, or `None` when the
    /// new folder would exceed `MAX_FOLDER_DEPTH`.
    pub fn add_folder(
        &mut self,
        name: String,
        parent_id: Option<FolderId>,
        cx: &mut Context<Self>,
    ) -> Option<FolderId> {
        if let Some(parent) = parent_id {
            if self.folder_depth(parent) >= MAX_FOLDER_DEPTH {
                return None;
            }
        }
        let order = self.next_order_in(parent_id);
        let folder = Folder::new(name, parent_id, order);
        let id = folder.id;
        self.folders.push(folder);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
        Some(id)
    }

    /// Marks `id` and everything under it, folders and connections alike.
    ///
    /// A folder is a statement about what it holds, so marking one has to
    /// reach the whole subtree; leaving the connections alone would put a
    /// struck-through folder above rows that say they are current.
    pub fn set_folder_deprecated(
        &mut self,
        id: FolderId,
        deprecated: bool,
        cx: &mut Context<Self>,
    ) {
        let subtree = self.folder_subtree(id);
        let mut changed = false;

        for folder in self
            .folders
            .iter_mut()
            .filter(|folder| subtree.contains(&folder.id))
        {
            changed |= folder.deprecated != deprecated;
            folder.deprecated = deprecated;
        }
        for conn in self.connections.iter_mut().filter(|conn| {
            conn.config
                .folder_id
                .is_some_and(|folder_id| subtree.contains(&folder_id))
        }) {
            changed |= conn.config.deprecated != deprecated;
            conn.config.deprecated = deprecated;
        }

        if !changed {
            return;
        }
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// `id` together with every folder below it.
    fn folder_subtree(&self, id: FolderId) -> HashSet<FolderId> {
        let mut subtree = HashSet::from_iter([id]);
        // The tree is stored as parent links, so a pass that adds nothing is
        // the only way to know the whole subtree has been reached. A cycle in
        // the stored data cannot make this run forever: a pass only ever adds.
        loop {
            let found: Vec<FolderId> = self
                .folders
                .iter()
                .filter(|folder| {
                    folder
                        .parent_id
                        .is_some_and(|parent| subtree.contains(&parent))
                })
                .map(|folder| folder.id)
                .collect();
            let before = subtree.len();
            subtree.extend(found);
            if subtree.len() == before {
                return subtree;
            }
        }
    }

    pub fn rename_folder(&mut self, id: FolderId, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
            return;
        };
        folder.name = trimmed.to_string();
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// Moves `id` under `new_parent`, rejecting the move when it would create a
    /// cycle or push the subtree past `MAX_FOLDER_DEPTH`. Returns whether it ran.
    pub fn move_folder(
        &mut self,
        id: FolderId,
        new_parent: Option<FolderId>,
        cx: &mut Context<Self>,
    ) -> bool {
        if Some(id) == new_parent {
            return false;
        }
        if let Some(parent) = new_parent {
            if self.is_descendant_of(parent, id) {
                return false;
            }
            if self.folder_depth(parent) + self.subtree_height(id) > MAX_FOLDER_DEPTH {
                return false;
            }
        } else if self.subtree_height(id) > MAX_FOLDER_DEPTH {
            return false;
        }
        let order = self.next_order_in(new_parent);
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
            return false;
        };
        folder.parent_id = new_parent;
        folder.order = order;
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
        true
    }

    /// A folder is empty when it holds no child folders and no connections.
    pub fn folder_is_empty(&self, id: FolderId) -> bool {
        !self.folders.iter().any(|f| f.parent_id == Some(id))
            && !self
                .connections
                .iter()
                .any(|c| c.config.folder_id == Some(id))
    }

    /// Removes a folder only when it is empty. Returns false and changes nothing
    /// for a missing or non-empty folder, so a delete never destroys connections.
    pub fn remove_folder(&mut self, id: FolderId, cx: &mut Context<Self>) -> bool {
        if !self.folders.iter().any(|f| f.id == id) || !self.folder_is_empty(id) {
            return false;
        }
        self.folders.retain(|f| f.id != id);
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
        true
    }

    pub fn move_connection_to_folder(
        &mut self,
        connection_id: ConnectionId,
        folder_id: Option<FolderId>,
        cx: &mut Context<Self>,
    ) {
        let order = self.next_order_in(folder_id);
        let Some(conn) = self
            .connections
            .iter_mut()
            .find(|c| c.config.id == connection_id)
        else {
            return;
        };
        conn.config.folder_id = folder_id;
        conn.config.order = order;
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// Reorders `connection_id` within its current parent by swapping order with
    /// the neighbor in `direction` (-1 up, +1 down). No-op at the boundary.
    pub fn reorder_connection(
        &mut self,
        connection_id: ConnectionId,
        direction: i64,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .connections
            .iter()
            .find(|c| c.config.id == connection_id)
            .map(|c| (c.config.folder_id, c.config.order))
        else {
            return;
        };
        let (parent, order) = current;
        let mut siblings: Vec<(ConnectionId, i64)> = self
            .connections
            .iter()
            .filter(|c| c.config.folder_id == parent)
            .map(|c| (c.config.id, c.config.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == connection_id) else {
            return;
        };
        let target = position as i64 + direction;
        if target < 0 || target as usize >= siblings.len() {
            return;
        }
        let (neighbor_id, neighbor_order) = siblings[target as usize];
        for conn in self.connections.iter_mut() {
            if conn.config.id == connection_id {
                conn.config.order = neighbor_order;
            } else if conn.config.id == neighbor_id {
                conn.config.order = order;
            }
        }
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    /// Reorders `folder_id` among its sibling folders (same `parent_id`) by
    /// swapping order with the neighbor in `direction` (-1 up, +1 down).
    /// No-op at the boundary. Mirrors `reorder_connection`.
    pub fn reorder_folder(&mut self, folder_id: FolderId, direction: i64, cx: &mut Context<Self>) {
        let Some(current) = self
            .folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| (f.parent_id, f.order))
        else {
            return;
        };
        let (parent, order) = current;
        let mut siblings: Vec<(FolderId, i64)> = self
            .folders
            .iter()
            .filter(|f| f.parent_id == parent)
            .map(|f| (f.id, f.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == folder_id) else {
            return;
        };
        let target = position as i64 + direction;
        if target < 0 || target as usize >= siblings.len() {
            return;
        }
        let (neighbor_id, neighbor_order) = siblings[target as usize];
        for folder in self.folders.iter_mut() {
            if folder.id == folder_id {
                folder.order = neighbor_order;
            } else if folder.id == neighbor_id {
                folder.order = order;
            }
        }
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
    }

    fn tree_item_parent(&self, item: TreeItemRef) -> Option<Option<FolderId>> {
        match item {
            TreeItemRef::Folder(id) => self
                .folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.parent_id),
            TreeItemRef::Connection(id) => self
                .connections
                .iter()
                .find(|c| c.config.id == id)
                .map(|c| c.config.folder_id),
        }
    }

    /// Folders and connections directly under `parent_id`, sorted by `order`.
    fn combined_siblings(&self, parent_id: Option<FolderId>) -> Vec<TreeItemRef> {
        let mut siblings: Vec<(TreeItemRef, i64)> = self
            .folders
            .iter()
            .filter(|f| f.parent_id == parent_id)
            .map(|f| (TreeItemRef::Folder(f.id), f.order))
            .chain(
                self.connections
                    .iter()
                    .filter(|c| c.config.folder_id == parent_id)
                    .map(|c| (TreeItemRef::Connection(c.config.id), c.config.order)),
            )
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        siblings.into_iter().map(|(item, _)| item).collect()
    }

    fn set_tree_item_order(&mut self, item: TreeItemRef, parent_id: Option<FolderId>, order: i64) {
        match item {
            TreeItemRef::Folder(id) => {
                if let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) {
                    folder.parent_id = parent_id;
                    folder.order = order;
                }
            }
            TreeItemRef::Connection(id) => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) {
                    conn.config.folder_id = parent_id;
                    conn.config.order = order;
                }
            }
        }
    }

    /// Moves `item` to sit immediately `position` (before/after) `anchor` among
    /// `anchor`'s siblings, reparenting `item` under `anchor`'s parent if it
    /// wasn't already there. Rejects moves that would create a cycle or push a
    /// folder subtree past `MAX_FOLDER_DEPTH`, mirroring `move_folder`'s
    /// guards. Returns whether the move ran.
    pub fn reposition_item(
        &mut self,
        item: TreeItemRef,
        anchor: TreeItemRef,
        position: RelativePosition,
        cx: &mut Context<Self>,
    ) -> bool {
        if item == anchor {
            return false;
        }
        let Some(target_parent) = self.tree_item_parent(anchor) else {
            return false;
        };
        if let TreeItemRef::Folder(item_id) = item {
            if let Some(parent) = target_parent {
                if parent == item_id || self.is_descendant_of(parent, item_id) {
                    return false;
                }
                if self.folder_depth(parent) + self.subtree_height(item_id) > MAX_FOLDER_DEPTH {
                    return false;
                }
            } else if self.subtree_height(item_id) > MAX_FOLDER_DEPTH {
                return false;
            }
        }

        let mut siblings = self.combined_siblings(target_parent);
        siblings.retain(|sibling| *sibling != item);
        let Some(anchor_index) = siblings.iter().position(|sibling| *sibling == anchor) else {
            return false;
        };
        let insert_at = match position {
            RelativePosition::Before => anchor_index,
            RelativePosition::After => anchor_index + 1,
        };
        siblings.insert(insert_at, item);

        for (index, sibling) in siblings.into_iter().enumerate() {
            self.set_tree_item_order(sibling, target_parent, index as i64);
        }

        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        self.persist_connections(cx);
        true
    }

    pub fn connect(&mut self, id: ConnectionId, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        conn.status = ConnectionStatus::Connecting;
        conn.epoch += 1;
        let epoch = conn.epoch;
        let config = conn.config.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = build_provider(&config).await;
            let connect_error = result.as_ref().err().map(|err| err.to_string());
            this.update(cx, |this, cx| {
                let Some(conn) = this.connections.iter_mut().find(|c| c.config.id == id) else {
                    return;
                };
                if conn.epoch != epoch {
                    return;
                }
                let now_connected = matches!(result, Ok(_));
                match result {
                    Ok((provider, tunnel)) => {
                        conn.provider = Some(provider);
                        conn.status = ConnectionStatus::Connected;
                        if let Some(tunnel) = tunnel {
                            this.tunnels.insert(id, tunnel);
                        }
                        if this.active_connection_id.is_none() {
                            this.active_connection_id = Some(id);
                        }
                    }
                    Err(err) => {
                        conn.provider = None;
                        conn.status = ConnectionStatus::Error(err.to_string());
                        this.tunnels.remove(&id);
                    }
                }
                cx.emit(DatabaseStoreEvent::ConnectionsChanged);
                cx.notify();
                if now_connected {
                    this.refresh_databases(id, cx).detach_and_log_err(cx);
                    this.prefetch_full_schema(id, cx).detach_and_log_err(cx);
                }
            })
            .ok();
            connect_task_result(connect_error)
        })
    }

    fn connection_epoch(&self, id: ConnectionId) -> Option<u64> {
        self.connections
            .iter()
            .find(|c| c.config.id == id)
            .map(|c| c.epoch)
    }

    /// Hands back the connection only while it is still the same incarnation the
    /// caller started from, so a task that outlived a disconnect or a rebuild
    /// writes nothing instead of restoring state the user cleared.
    /// Read in the same turn the statement finished, since the next one overwrites
    /// them.
    pub fn last_notes(&self, id: ConnectionId) -> Vec<String> {
        self.connections
            .iter()
            .find(|connection| connection.config.id == id)
            .map(|connection| connection.last_notes.clone())
            .unwrap_or_default()
    }

    fn connection_at_epoch(
        &mut self,
        id: ConnectionId,
        epoch: u64,
    ) -> Option<&mut ActiveConnection> {
        self.connections
            .iter_mut()
            .find(|c| c.config.id == id && c.epoch == epoch)
    }

    /// Drops a connection's provider when a call failed because the connection
    /// itself is gone, so the next operation builds a fresh one instead of
    /// reusing a handle that can only keep failing. Statement-level errors (bad
    /// SQL, missing permissions) leave the connection alone.
    ///
    /// `epoch` is the incarnation the failing call ran against: a failure that
    /// arrives after the user reconnected describes a provider that no longer
    /// exists and must not evict the fresh one.
    ///
    /// Returns whether the provider was evicted.
    pub fn note_operation_failure(
        &mut self,
        id: ConnectionId,
        epoch: u64,
        error: &anyhow::Error,
        cx: &mut Context<Self>,
    ) -> bool {
        if !db_client::is_transport_error(error) {
            return false;
        }
        // Borrows only `connections`, so the tunnel and prefetch bookkeeping
        // below can still be reached.
        let Some(conn) = self
            .connections
            .iter_mut()
            .find(|c| c.config.id == id && c.epoch == epoch)
        else {
            return false;
        };
        if conn.provider.is_none() {
            return false;
        }
        conn.provider = None;
        conn.status = ConnectionStatus::Error(error.to_string());
        conn.transaction_open_since = None;
        conn.epoch += 1;
        self.tunnels.remove(&id);
        self.prefetching_schema.remove(&id);
        log::warn!(
            "db_client: dropping connection {id:?} after a transport failure: {error:#}; the next operation will reconnect"
        );
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
        true
    }

    /// Returns the connection's live provider, establishing the connection first
    /// if it is not connected yet. This is how every provider-backed operation
    /// gets its provider, so a missing connection never blocks an action — it is
    /// opened on demand.
    pub fn ensure_connected(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<dyn DbProvider>>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        // Only a connection the store still considers healthy may hand out its
        // cached provider: after a transport failure the handle is kept nowhere,
        // and an errored connection must be rebuilt rather than reused.
        if matches!(conn.status, ConnectionStatus::Connected)
            && let Some(provider) = conn.provider.clone()
        {
            return Task::ready(Ok(provider));
        }
        cx.spawn(async move |this, cx| {
            let connect_task = this.update(cx, |store, cx| store.connect(id, cx))?;
            connect_task.await?;
            this.read_with(cx, |store, _| {
                store
                    .connections
                    .iter()
                    .find(|c| c.config.id == id)
                    .and_then(|c| c.provider.clone())
            })?
            .ok_or_else(|| anyhow::anyhow!("Failed to connect"))
        })
    }

    /// Tears the connection down and makes that stick: the bumped epoch stops
    /// any connect, refresh or prefetch still in flight from writing its result
    /// afterwards, and clearing the prefetch guard keeps a later reconnect from
    /// finding schema loading permanently disabled.
    pub fn disconnect(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) else {
            return;
        };
        // Rolled back before the provider goes, rather than left to the
        // socket's closing. Dropping the provider does end the transaction --
        // the server rolls one back when its connection closes -- but only
        // once every clone of it is gone, and a query still running holds one.
        // Saying so explicitly ends it now instead of whenever that finishes.
        if conn.transaction_open_since.is_some()
            && let Some(provider) = conn.provider.clone()
        {
            cx.background_executor()
                .spawn(async move { provider.rollback_transaction().await.log_err() })
                .detach();
        }
        let epoch = conn.epoch + 1;
        *conn = ActiveConnection {
            epoch,
            ..ActiveConnection::new(conn.config.clone())
        };
        // The server is gone, not what it holds: put back what was read from
        // it, the way a restart would.
        self.hydrate_schema_cache_of(id);
        self.forget_foreign_keys(id);
        self.tunnels.remove(&id);
        self.prefetching_schema.remove(&id);
        if self.active_connection_id == Some(id) {
            self.active_connection_id = None;
        }
        cx.emit(DatabaseStoreEvent::ConnectionsChanged);
        cx.notify();
    }

    pub fn toggle_database_expanded(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.expanded_database_set.contains(&database) {
            conn.expanded_database_set.remove(&database);
            cx.notify();
            return Task::ready(Ok(()));
        }
        if conn.expanded_databases.contains_key(&database) {
            conn.expanded_database_set.insert(database);
            cx.notify();
            return Task::ready(Ok(()));
        }
        conn.expanded_database_set.insert(database.clone());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let Some(epoch) = this.read_with(cx, |store, _| store.connection_epoch(id))? else {
                return Ok(());
            };
            let (tables, views, procedures, sequences, events) = futures::join!(
                provider.list_tables(&database),
                provider.list_views(&database),
                provider.list_procedures(&database),
                provider.list_sequences(&database),
                provider.list_events(&database)
            );
            let tables = match tables {
                Ok(tables) => tables,
                Err(error) => {
                    this.update(cx, |store, cx| {
                        store.note_operation_failure(id, epoch, &error, cx);
                    })
                    .ok();
                    return Err(error);
                }
            };
            let views = views.unwrap_or_default();
            let procedures = procedures.unwrap_or_default();
            let sequences = sequences.unwrap_or_default();
            let events = events.unwrap_or_default();
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                conn.expanded_databases.insert(database.clone(), tables);
                conn.db_views.insert(database.clone(), views);
                conn.db_procedures.insert(database.clone(), procedures);
                conn.db_sequences.insert(database.clone(), sequences);
                conn.db_events.insert(database, events);
                cx.emit(DatabaseStoreEvent::SchemaChanged);
                cx.notify();
            })
            .ok();
            Ok(())
        })
    }

    pub fn toggle_table_expanded(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let key = (database.clone(), table.clone());
        let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.expanded_table_set.contains(&key) {
            conn.expanded_table_set.remove(&key);
            cx.notify();
            return Task::ready(Ok(()));
        }
        if conn.expanded_tables.contains_key(&key) {
            conn.expanded_table_set.insert(key);
            cx.notify();
            return Task::ready(Ok(()));
        }
        conn.expanded_table_set.insert(key.clone());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let Some(epoch) = this.read_with(cx, |store, _| store.connection_epoch(id))? else {
                return Ok(());
            };
            let (columns, indexes, fks, triggers) = futures::join!(
                provider.describe_table(&database, &table),
                provider.list_indexes(&database, &table),
                provider.list_foreign_keys(&database, &table),
                provider.list_triggers(&database, &table)
            );
            let columns = match columns {
                Ok(columns) => columns,
                Err(error) => {
                    this.update(cx, |store, cx| {
                        store.note_operation_failure(id, epoch, &error, cx);
                    })
                    .ok();
                    return Err(error);
                }
            };
            let indexes = indexes.unwrap_or_default();
            let fks = fks.unwrap_or_default();
            let triggers = triggers.unwrap_or_default();
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                let key = (database, table);
                conn.expanded_tables.insert(key.clone(), columns.into());
                conn.table_indexes.insert(key.clone(), indexes);
                conn.table_fks.insert(key.clone(), fks);
                conn.table_triggers.insert(key, triggers);
                cx.emit(DatabaseStoreEvent::SchemaChanged);
                cx.notify();
            })
            .ok();
            Ok(())
        })
    }

    pub fn refresh_databases(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }

        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let Some(epoch) = this.read_with(cx, |store, _| store.connection_epoch(id))? else {
                return Ok(());
            };
            let databases = match provider.list_databases().await {
                Ok(databases) => databases,
                Err(error) => {
                    this.update(cx, |store, cx| {
                        store.note_operation_failure(id, epoch, &error, cx);
                    })
                    .ok();
                    return Err(error);
                }
            };
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                conn.databases = Some(databases);
                cx.emit(DatabaseStoreEvent::SchemaChanged);
                cx.notify();
            })
            .ok();
            Ok(())
        })
    }

    /// Loads the database list and the given database's tables/views into the
    /// schema cache for autocomplete, without marking any tree node expanded.
    /// No-op when the data is already cached.
    pub fn ensure_schema_for_completion(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Ok(()));
        };
        let Some(provider) = conn.provider.clone() else {
            return Task::ready(Ok(()));
        };
        let epoch = conn.epoch;
        let need_databases = conn.databases.is_none();
        let need_tables = !database.is_empty() && !conn.expanded_databases.contains_key(&database);
        if !need_databases && !need_tables {
            return Task::ready(Ok(()));
        }

        cx.spawn(async move |this, cx| {
            let databases = if need_databases {
                provider.list_databases().await.log_err()
            } else {
                None
            };
            let tables = if need_tables {
                provider.list_tables(&database).await.log_err()
            } else {
                None
            };
            let views = if need_tables {
                Some(provider.list_views(&database).await.unwrap_or_default())
            } else {
                None
            };
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                if let Some(databases) = databases {
                    conn.databases = Some(databases);
                }
                if let Some(tables) = tables {
                    conn.expanded_databases.insert(database.clone(), tables);
                }
                if let Some(views) = views {
                    conn.db_views.insert(database, views);
                }
                cx.emit(DatabaseStoreEvent::SchemaChanged);
                cx.notify();
            })
            .ok();
            Ok(())
        })
    }

    /// Reads the schema again after a statement that changed it, so that the tree, the
    /// completion and the checks know of the table it made. Only what was read before
    /// is read again.
    fn reread_what_was_changed(
        &mut self,
        id: ConnectionId,
        database: &str,
        sql: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return;
        };
        if !changes_the_schema(conn.config.driver, sql) {
            return;
        }
        self.forget_foreign_keys(id);
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return;
        };
        let changed: Vec<String> = conn
            .expanded_databases
            .keys()
            .filter(|known| *known == database || names(sql, known))
            .cloned()
            .collect();
        for database in changed {
            let key = (id, database);
            let mut words = self
                .schemas_to_reread
                .remove(&key)
                .map(|waiting| waiting.words)
                .unwrap_or_default();
            words.extend(words_of(sql));
            let waiting = cx.spawn({
                let key = key.clone();
                async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(REREAD_THE_SCHEMA_AFTER)
                            .await;
                        let is_started = this.update(cx, |store, cx| {
                            // It would put back what it read before the change.
                            if store.prefetching_schema.contains(&id) {
                                return false;
                            }
                            // This lets go of the very task that is running, so the
                            // reading has to be one of its own.
                            if let Some(changed) = store.schemas_to_reread.remove(&key) {
                                store
                                    .reread_schema(id, key.1.clone(), changed.words, cx)
                                    .detach_and_log_err(cx);
                            }
                            true
                        });
                        if is_started.unwrap_or(true) {
                            break;
                        }
                    }
                }
            });
            self.schemas_to_reread.insert(
                key,
                SchemaToReread {
                    words,
                    _waiting: waiting,
                },
            );
        }
    }

    /// Reads which tables and views there are, and the columns of those that are new or
    /// that `words` name. What is known of the others stays.
    fn reread_schema(
        &mut self,
        id: ConnectionId,
        database: String,
        words: HashSet<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Ok(()));
        };
        let Some(provider) = conn.provider.clone() else {
            return Task::ready(Ok(()));
        };
        let epoch = conn.epoch;
        let known: HashSet<String> = conn
            .expanded_databases
            .get(&database)
            .into_iter()
            .flatten()
            .map(|table| table.name.clone())
            .collect();
        cx.spawn(async move |this, cx| {
            let tables = provider.list_tables(&database).await?;
            let views = provider.list_views(&database).await.unwrap_or_default();
            let changed: Vec<String> = tables
                .iter()
                .map(|table| &table.name)
                .filter(|name| !known.contains(*name) || is_made_of(name, &words))
                .take(MAX_PREFETCH_TABLES_PER_DATABASE)
                .cloned()
                .collect();
            let columns: HashMap<String, Arc<[ColumnInfo]>> = match changed.is_empty() {
                true => HashMap::new(),
                false => provider
                    .describe_database(&database, &changed)
                    .await
                    .log_err()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(table, columns)| (table, columns.into()))
                    .collect(),
            };
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                // A changed table that could not be described is one of unknown columns, so
                // that whoever needs them asks again.
                let is_as_before: HashSet<&str> = tables
                    .iter()
                    .map(|table| table.name.as_str())
                    .chain(views.iter().map(String::as_str))
                    .filter(|name| !changed.iter().any(|table| table == name))
                    .collect();
                conn.expanded_tables.retain(|(in_database, table), _| {
                    *in_database != database || is_as_before.contains(table.as_str())
                });
                for (table, columns) in &columns {
                    conn.expanded_tables
                        .insert((database.clone(), table.clone()), columns.clone());
                }
                conn.expanded_databases
                    .insert(database.clone(), tables.clone());
                conn.db_views.insert(database.clone(), views.clone());

                // What the next start of the editor shows before it asks the server.
                if let Some(snapshot) = this.schema_cache.get_mut(&id) {
                    let snapshot = Arc::make_mut(snapshot);
                    let kept = snapshot.columns.entry(database.clone()).or_default();
                    kept.retain(|table, _| is_as_before.contains(table.as_str()));
                    kept.extend(columns);
                    snapshot.tables.insert(database.clone(), tables.clone());
                    snapshot.views.insert(database.clone(), views.clone());
                    this.persist_schema_snapshot(id, cx);
                }
                if let Some(texts) = this
                    .ddl_cache
                    .get_mut(&id)
                    .and_then(|cache| cache.tables.get_mut(&database))
                {
                    let before = texts.len();
                    texts.retain(|table, _| {
                        is_as_before.contains(table.as_str()) && !is_made_of(table, &words)
                    });
                    if texts.len() != before {
                        this.persist_ddl_cache(cx);
                    }
                }
                cx.emit(DatabaseStoreEvent::SchemaChanged);
                cx.notify();
            })
        })
    }

    /// Loads a table's columns into the schema cache for autocomplete, without
    /// marking the tree node expanded. No-op when already cached.
    pub fn ensure_columns_for_completion(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let key = (database.clone(), table.clone());
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Ok(()));
        };
        if conn.expanded_tables.contains_key(&key) {
            return Task::ready(Ok(()));
        }
        let Some(provider) = conn.provider.clone() else {
            return Task::ready(Ok(()));
        };
        let epoch = conn.epoch;

        cx.spawn(async move |this, cx| {
            let columns = provider.describe_table(&database, &table).await.log_err();
            this.update(cx, |this, cx| {
                let Some(conn) = this.connection_at_epoch(id, epoch) else {
                    return;
                };
                if let Some(columns) = columns {
                    conn.expanded_tables
                        .insert((database, table), columns.into());
                    cx.emit(DatabaseStoreEvent::SchemaChanged);
                    cx.notify();
                }
            })
            .ok();
            Ok(())
        })
    }

    /// Drops a connection's cached schema (databases, tables, views, columns,
    /// indexes, foreign keys, triggers) and collapses its tree, then reloads the
    /// database list so the next expand or completion sees the live schema. The
    /// connection itself stays open. This is the user-facing "Refresh".
    pub fn refresh_schema_cache(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) {
            conn.databases = None;
            conn.expanded_databases.clear();
            conn.db_views.clear();
            conn.db_procedures.clear();
            conn.db_sequences.clear();
            conn.db_events.clear();
            conn.expanded_tables.clear();
            conn.table_indexes.clear();
            conn.table_fks.clear();
            conn.table_triggers.clear();
            conn.expanded_database_set.clear();
            conn.expanded_table_set.clear();
            cx.emit(DatabaseStoreEvent::SchemaChanged);
            cx.notify();
        }
        self.forget_foreign_keys(id);
        if self.ddl_cache.remove(&id).is_some() {
            self.persist_ddl_cache(cx);
        }
        if self.schema_cache.remove(&id).is_some() {
            self.change_schema_cache_directory(
                move |directory| remove_schema_snapshot(directory, id),
                cx,
            );
        }
        self.prefetch_full_schema(id, cx)
    }

    /// Folds every connection's schema by clearing the expanded database/table
    /// sets. The cached metadata is kept so re-expanding is instant.
    pub fn collapse_all_schema(&mut self, cx: &mut Context<Self>) {
        for conn in self.connections.iter_mut() {
            conn.expanded_database_set.clear();
            conn.expanded_table_set.clear();
        }
        cx.notify();
    }

    /// Marks every known database of every connected connection as expanded,
    /// fetching the table/view lists that are not cached yet. Tables themselves
    /// are not expanded, so this stays bounded by the number of databases.
    pub fn expand_all_databases(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let mut to_fetch: Vec<(ConnectionId, u64, String, Arc<dyn DbProvider>)> = Vec::new();
        for conn in self.connections.iter_mut() {
            let Some(databases) = conn.databases.clone() else {
                continue;
            };
            let provider = conn.provider.clone();
            let epoch = conn.epoch;
            for db in databases {
                conn.expanded_database_set.insert(db.name.clone());
                if !conn.expanded_databases.contains_key(&db.name)
                    && let Some(provider) = provider.clone()
                {
                    to_fetch.push((conn.config.id, epoch, db.name, provider));
                }
            }
        }
        cx.notify();
        if to_fetch.is_empty() {
            return Task::ready(Ok(()));
        }
        cx.spawn(async move |this, cx| {
            for (id, epoch, database, provider) in to_fetch {
                let tables = provider.list_tables(&database).await.unwrap_or_default();
                let views = provider.list_views(&database).await.unwrap_or_default();
                this.update(cx, |this, cx| {
                    if let Some(conn) = this.connection_at_epoch(id, epoch) {
                        conn.expanded_databases.insert(database.clone(), tables);
                        conn.db_views.insert(database, views);
                        cx.emit(DatabaseStoreEvent::SchemaChanged);
                        cx.notify();
                    }
                })
                .ok();
            }
            Ok(())
        })
    }

    /// Refuses what would only fail halfway on a connection marked read-only,
    /// such as an import.
    pub fn check_may_write(&self, id: ConnectionId) -> Result<()> {
        match self
            .connections
            .iter()
            .find(|connection| connection.config.id == id)
        {
            Some(connection) if connection.config.read_only => {
                Err(read_only_error(&connection.config.label))
            }
            _ => Ok(()),
        }
    }

    pub fn execute_query(
        &mut self,
        id: ConnectionId,
        database: String,
        sql: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<db_client::schema::QueryResult>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.config.read_only && writes(conn.config.driver, &sql) {
            return Task::ready(Err(read_only_error(&conn.config.label)));
        }
        // Read before the statement runs, so what it did to the transaction can
        // be told from the pair rather than guessed from the level afterwards.
        let transaction_before = conn.transaction_open_since;

        self.record_query_history(sql.clone(), cx);

        let running_queries = self.running_queries.clone();
        let (run, abandoned) = running_queries.begin(id, &database, &sql);
        cx.emit(DatabaseStoreEvent::QueriesChanged);

        cx.spawn(async move |this, cx| {
            // Held from before the connection is even asked for: the schema
            // reader looks at this to decide whether to stand aside, and a query
            // that counts itself only once it has a provider can lose the
            // connection to a schema read that started in between.
            let _in_flight = this.update(cx, |store, _| store.a_query_starts(id))?;
            let run_id = run.id();
            let work = Box::pin(async {
                let provider = this
                    .update(cx, |store, cx| store.ensure_connected(id, cx))?
                    .await?;
                let Some(epoch) = this.read_with(cx, |store, _| store.connection_epoch(id))? else {
                    return Err(anyhow::anyhow!("Connection not found"));
                };
                let result = provider.execute_query(&database, &sql).await;
                match &result {
                    Ok(_) => {
                        let open_since = provider.transaction_open_since();
                        let notes = provider.take_notes(&sql);
                        let edge = TransactionEdge {
                            tracks: provider.holds_transactions(),
                            before: transaction_before,
                            after: open_since,
                        };
                        this.update(cx, |store, cx| {
                            // The transaction belongs to the connection this
                            // statement ran on, not to whatever replaced it.
                            if let Some(conn) = store.connection_at_epoch(id, epoch) {
                                conn.last_transaction_edge = Some(edge);
                                conn.last_notes = notes;
                                if conn.transaction_open_since != open_since {
                                    conn.transaction_open_since = open_since;
                                    cx.emit(DatabaseStoreEvent::ConnectionsChanged);
                                    cx.notify();
                                }
                            }
                            store.reread_what_was_changed(id, &database, &sql, cx);
                        })
                        .ok();
                    }
                    // A statement stopped on request fails in whatever way the
                    // server stops it, and a session ended to stop it looks
                    // like a connection that died. Neither says anything about
                    // the connection's health.
                    Err(error)
                        if running_queries.is_stopping(run_id)
                            && looks_like_being_stopped(error) => {}
                    Err(error) => {
                        this.update(cx, |store, cx| {
                            store.note_operation_failure(id, epoch, error, cx);
                        })
                        .ok();
                    }
                }
                result
            });
            let result = match future::select(work, abandoned).await {
                Either::Left((result, _)) => result,
                // Dropping the call is what stops waiting for the server, and
                // is all that can be done where the server cannot be asked.
                Either::Right(_) => Err(QueryCancelled.into()),
            };
            // What a statement that was asked to stop answers is taken for what it
            // is. An error of the kind a server gives for a statement it stopped
            // is the stop. Rows, or an error of its own such as a failed COMMIT,
            // are an answer the reader has to see: the statement finished before
            // the request reached it, or failed for a reason of its own, and
            // saying "cancelled" over either would hide what happened.
            let stopped = running_queries.is_stopping(run_id);
            let outcome = match result {
                Err(error) if stopped && looks_like_being_stopped(&error) => {
                    Err(QueryCancelled.into())
                }
                Ok(answer) if stopped => {
                    running_queries.note_completed_despite_stop(run_id);
                    Ok(answer)
                }
                other => other,
            };
            drop(run);
            this.update(cx, |_, cx| cx.emit(DatabaseStoreEvent::QueriesChanged))
                .ok();
            outcome
        })
    }

    /// The statements being run, on every connection.
    pub fn running_queries(&self) -> Vec<RunningQuery> {
        self.running_queries.all()
    }

    /// How many stops have been asked for on `id`.
    pub fn stop_requests(&self, id: ConnectionId) -> u64 {
        self.stop_requests.get(&id).copied().unwrap_or_default()
    }

    /// How the last stop on `id` ended.
    pub fn last_stop(&self, id: ConnectionId) -> Option<CancelReport> {
        self.last_stops.get(&id).cloned()
    }

    /// Whether `id` has a statement that has been sent and not yet answered.
    pub fn has_running_queries(&self, id: ConnectionId) -> bool {
        !self.running_queries.of_connection(id).is_empty()
    }

    /// The stop in progress on `id`, when there is one.
    pub fn stop_in_progress(
        &self,
        id: ConnectionId,
    ) -> Option<Shared<oneshot::Receiver<CancelReport>>> {
        self.stops_in_progress.get(&id).cloned()
    }

    /// Asks for what `id` is running to stop, and for its transaction to be
    /// rolled back.
    ///
    /// The server is asked to stop the statement, and when it ignores that the
    /// session is ended, which also rolls back what the session held. Where the
    /// server cannot be asked, whoever waits for the statement stops waiting.
    /// The statements that are waiting their turn behind it never start. Then
    /// the transaction the connection holds is rolled back, because a statement
    /// that was stopped leaves its transaction in a state the reader never
    /// chose: open and half done in MySQL, aborted in PostgreSQL.
    ///
    /// Answers with the report once everything has settled, or nothing when
    /// there was nothing to stop. Calling it again while a stop is in progress
    /// returns that stop.
    pub fn stop_queries(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Option<Shared<oneshot::Receiver<CancelReport>>> {
        if let Some(in_progress) = self.stops_in_progress.get(&id) {
            return Some(in_progress.clone());
        }
        *self.stop_requests.entry(id).or_default() += 1;
        let running = self.running_queries.mark_stopping(id);
        if running.is_empty() {
            return None;
        }
        cx.emit(DatabaseStoreEvent::QueriesChanged);
        let connection = self.connections.iter().find(|conn| conn.config.id == id);
        let target = StopTarget {
            connection: id,
            epoch: connection.map_or(0, |conn| conn.epoch),
            provider: connection.and_then(|conn| conn.provider.clone()),
            transaction_at_stop: connection
                .and_then(|conn| conn.provider.as_ref())
                .and_then(|provider| provider.transaction_open_since()),
        };
        let queries = self.running_queries.clone();
        let (report_sender, report_receiver) = oneshot::channel();
        let in_progress = report_receiver.shared();
        self.stops_in_progress.insert(id, in_progress.clone());
        cx.spawn(async move |this, cx| {
            let mut report = CancelReport {
                stopped: running.len(),
                ..CancelReport::default()
            };
            stop_what_runs(
                target.provider.as_ref(),
                &queries,
                &running,
                &mut report,
                cx,
            )
            .await;
            report.finished_first = running
                .iter()
                .filter(|id| queries.take_completed_despite_stop(**id))
                .count();
            roll_back_what_is_held(&this, &target, &mut report, cx).await;
            this.update(cx, |store, cx| {
                store.stops_in_progress.remove(&id);
                store.last_stops.insert(id, report.clone());
                cx.emit(DatabaseStoreEvent::QueriesChanged);
            })
            .ok();
            report_sender.send(report).ok();
        })
        .detach();
        Some(in_progress)
    }

    /// Fetches a single Aerospike record by key. See
    /// [`db_client::provider::DbProvider::get_record`].
    pub fn get_record(
        &mut self,
        id: ConnectionId,
        namespace: String,
        set: String,
        key: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<(String, String)>>>> {
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.get_record(&namespace, &set, &key).await
        })
    }

    /// Writes bins to an Aerospike record by key. See
    /// [`db_client::provider::DbProvider::put_record`].
    pub fn put_record(
        &mut self,
        id: ConnectionId,
        namespace: String,
        set: String,
        key: String,
        bins: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.config.read_only {
            return Task::ready(Err(read_only_error(&conn.config.label)));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.put_record(&namespace, &set, &key, &bins).await
        })
    }

    /// Scans up to `limit` Aerospike records in a namespace/set. See
    /// [`db_client::provider::DbProvider::scan_records`].
    pub fn scan_records(
        &mut self,
        id: ConnectionId,
        namespace: String,
        set: String,
        limit: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<db_client::schema::QueryResult>> {
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.scan_records(&namespace, &set, limit).await
        })
    }

    pub fn describe_table(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ColumnInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.describe_table(&database, &table).await
        })
    }

    pub fn get_table_ddl(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        // Serve the cache on a hit even while connected -- staleness is
        // handled by the explicit refresh path (which clears `ddl_cache`),
        // not by re-fetching on every navigation.
        if let Some(ddl) = self.cached_table_ddl(id, &database, &table) {
            return Task::ready(Ok(ddl));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let epoch = this
                .read_with(cx, |store, _| store.connection_epoch(id))?
                .context("connection removed while fetching table DDL")?;
            let ddl = match provider.get_table_ddl(&database, &table).await {
                Ok(ddl) => ddl,
                Err(error) => {
                    this.update(cx, |store, cx| {
                        store.note_operation_failure(id, epoch, &error, cx);
                    })
                    .ok();
                    return Err(error);
                }
            };
            this.update(cx, |store, cx| {
                store
                    .ddl_cache
                    .entry(id)
                    .or_default()
                    .tables
                    .entry(database)
                    .or_default()
                    .insert(table, ddl.clone());
                store.persist_ddl_cache(cx);
            })
            .ok();
            Ok(ddl)
        })
    }

    fn cached_table_ddl(&self, id: ConnectionId, database: &str, table: &str) -> Option<String> {
        self.ddl_cache
            .get(&id)?
            .tables
            .get(database)?
            .get(table)
            .cloned()
    }

    pub fn get_database_ddl(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        // Serve the cache on a hit even while connected -- staleness is
        // handled by the explicit refresh path (which clears `ddl_cache`),
        // not by re-fetching on every navigation.
        if let Some(ddl) = self
            .ddl_cache
            .get(&id)
            .and_then(|c| c.databases.get(&database).cloned())
        {
            return Task::ready(Ok(ddl));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            let epoch = this
                .read_with(cx, |store, _| store.connection_epoch(id))?
                .context("connection removed while fetching database DDL")?;
            let ddl = match provider.get_database_ddl(&database).await {
                Ok(ddl) => ddl,
                Err(error) => {
                    this.update(cx, |store, cx| {
                        store.note_operation_failure(id, epoch, &error, cx);
                    })
                    .ok();
                    return Err(error);
                }
            };
            this.update(cx, |store, cx| {
                store
                    .ddl_cache
                    .entry(id)
                    .or_default()
                    .databases
                    .insert(database, ddl.clone());
                store.persist_ddl_cache(cx);
            })
            .ok();
            Ok(ddl)
        })
    }

    pub fn list_indexes(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<IndexInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_indexes(&database, &table).await
        })
    }

    pub fn list_foreign_keys(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<FkInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_foreign_keys(&database, &table).await
        })
    }

    /// The foreign keys from and to the tables of `database`, where they have been read.
    pub(crate) fn known_foreign_keys(
        &self,
        id: ConnectionId,
        database: &str,
    ) -> Option<Arc<[ForeignKey]>> {
        self.connections
            .iter()
            .find(|c| c.config.id == id)?
            .foreign_keys
            .get(database)
            .cloned()
    }

    /// Reads them with one request for the whole database. The answer is kept until the
    /// schema changes or is read again.
    pub(crate) fn read_foreign_keys(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) -> ForeignKeysRead {
        if let Some(known) = self.known_foreign_keys(id, &database) {
            return Task::ready(Ok(known)).shared();
        }
        let place = (id, database);
        if let Some((_, read)) = self.foreign_key_reads.get(&place) {
            return read.clone();
        }
        let number = self.next_foreign_keys_read;
        self.next_foreign_keys_read += 1;
        let read = cx
            .spawn({
                let place = place.clone();
                async move |this, cx| {
                    let answer = Self::ask_for_foreign_keys(&this, place, number, cx).await;
                    answer.map_err(|error| SharedString::from(format!("{error:#}")))
                }
            })
            .shared();
        self.foreign_key_reads.insert(place, (number, read.clone()));
        read
    }

    async fn ask_for_foreign_keys(
        this: &WeakEntity<Self>,
        place: (ConnectionId, String),
        number: usize,
        cx: &mut AsyncApp,
    ) -> Result<Arc<[ForeignKey]>> {
        let (id, database) = &place;
        let asked = async {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(*id, cx))?
                .await?;
            let epoch = this
                .read_with(cx, |store, _| store.connection_epoch(*id))?
                .context("The connection is gone")?;
            anyhow::Ok((epoch, provider.list_keys_between_tables(database).await))
        }
        .await;
        this.update(cx, |store, cx| {
            let is_wanted = store
                .foreign_key_reads
                .get(&place)
                .is_some_and(|(wanted, _)| *wanted == number);
            // Lets go of the very task that is running, so nothing may be awaited after it.
            if is_wanted {
                store.foreign_key_reads.remove(&place);
            }
            let (epoch, answer) = asked?;
            match answer {
                Ok(keys) => {
                    let keys: Arc<[ForeignKey]> = keys.into();
                    if is_wanted && let Some(conn) = store.connection_at_epoch(*id, epoch) {
                        conn.foreign_keys.insert(database.clone(), keys.clone());
                        cx.notify();
                    }
                    Ok(keys)
                }
                Err(error) => {
                    store.note_operation_failure(*id, epoch, &error, cx);
                    Err(error)
                }
            }
        })?
    }

    fn forget_foreign_keys(&mut self, id: ConnectionId) {
        if let Some(conn) = self.connections.iter_mut().find(|c| c.config.id == id) {
            conn.foreign_keys.clear();
        }
        self.foreign_key_reads
            .retain(|(connection, _), _| *connection != id);
    }

    pub fn list_check_constraints(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<CheckConstraintInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_check_constraints(&database, &table).await
        })
    }

    pub fn list_procedures(
        &mut self,
        id: ConnectionId,
        database: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ProcedureInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_procedures(&database).await
        })
    }

    pub fn list_triggers(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<TriggerInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_triggers(&database, &table).await
        })
    }

    pub fn list_users(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<UserInfo>>> {
        if !self.connections.iter().any(|c| c.config.id == id) {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.list_users().await
        })
    }

    pub fn truncate_table(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.config.read_only {
            return Task::ready(Err(read_only_error(&conn.config.label)));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.truncate_table(&database, &table).await
        })
    }

    pub fn drop_table(
        &mut self,
        id: ConnectionId,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.config.read_only {
            return Task::ready(Err(read_only_error(&conn.config.label)));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.drop_table(&database, &table).await
        })
    }

    pub fn rename_table(
        &mut self,
        id: ConnectionId,
        database: String,
        old_name: String,
        new_name: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(conn) = self.connections.iter().find(|c| c.config.id == id) else {
            return Task::ready(Err(anyhow::anyhow!("Connection not found")));
        };
        if conn.config.read_only {
            return Task::ready(Err(read_only_error(&conn.config.label)));
        }
        cx.spawn(async move |this, cx| {
            let provider = this
                .update(cx, |store, cx| store.ensure_connected(id, cx))?
                .await?;
            provider.rename_table(&database, &old_name, &new_name).await
        })
    }

    fn record_query_history(&mut self, sql: String, cx: &mut Context<Self>) {
        let trimmed = sql.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.query_history.retain(|q| q != &trimmed);
        self.query_history.insert(0, trimmed);
        self.query_history.truncate(MAX_QUERY_HISTORY);
        cx.notify();
    }
}

impl EventEmitter<DatabaseStoreEvent> for DatabaseStore {}

/// Connects with `config` and pings the server, without storing the connection.
/// Used by the connection form's "Test Connection" button.
pub fn test_connection(config: ConnectionConfig, cx: &App) -> Task<Result<()>> {
    cx.background_spawn(async move {
        let (provider, _tunnel) = build_provider(&config).await?;
        provider.ping().await
    })
}

/// Maps `connect()`'s captured `build_provider` failure (if any) to the
/// `Task<Result<()>>` it returns to callers. Kept separate from `connect()`
/// itself so this mapping -- the exact thing that must reflect a real
/// connection failure instead of always resolving `Ok(())` -- is directly
/// unit-testable without needing a real provider connection attempt.
fn connect_task_result(connect_error: Option<String>) -> Result<()> {
    match connect_error {
        Some(message) => Err(anyhow::anyhow!(message)),
        None => Ok(()),
    }
}

async fn build_provider(
    config: &ConnectionConfig,
) -> Result<(Arc<dyn DbProvider>, Option<ActiveTunnel>)> {
    let one_broker = (config.driver == DatabaseDriver::Kafka
        && (config.uses_ssh() || config.uses_kubernetes_tunnel()))
    .then(|| db_client::kafka::with_one_broker(config))
    .transpose()?;
    let config = one_broker.as_ref().unwrap_or(config);
    let (effective_config, tunnel) = if config.uses_ssh() {
        let ssh_host = config.ssh_host.as_deref().unwrap_or_default();
        let auth = match config.ssh_auth_method {
            SshAuthMethod::Password => SshAuth::Password(&config.ssh_password),
            SshAuthMethod::KeyFile => SshAuth::KeyFile(config.ssh_private_key_path.as_deref()),
        };
        let tunnel = SshTunnel::establish(
            ssh_host,
            config.ssh_port,
            config.ssh_username.as_deref(),
            auth,
            &config.host,
            config.port,
        )
        .await?;
        let local_port = tunnel.local_port();
        let mut modified = config.clone();
        modified.host = "127.0.0.1".to_string();
        modified.port = local_port;
        (modified, Some(ActiveTunnel::Ssh(tunnel)))
    } else if config.uses_kubernetes_tunnel() {
        let context = config.k8s_context.as_deref().unwrap_or_default();
        let mode = match config.k8s_tunnel_mode {
            KubernetesTunnelModeKind::PortForward => KubernetesTunnelMode::PortForward,
            KubernetesTunnelModeKind::Exec => {
                let relay = match config.k8s_relay_command {
                    KubernetesRelayCommandKind::Socat => KubernetesRelayCommand::Socat,
                    KubernetesRelayCommandKind::Nc => KubernetesRelayCommand::Nc,
                };
                KubernetesTunnelMode::Exec(relay)
            }
        };
        let target = match config.k8s_target_kind {
            KubernetesTargetKind::Pod => KubernetesTarget::Pod(config.k8s_target_name.clone()),
            KubernetesTargetKind::Service => {
                KubernetesTarget::Service(config.k8s_target_name.clone())
            }
        };
        let tunnel = KubernetesTunnel::establish(
            mode,
            context,
            &config.k8s_namespace,
            config.k8s_kubeconfig_path.as_deref(),
            target,
            &config.host,
            config.port,
        )
        .await?;
        let local_port = tunnel.local_port();
        let mut modified = config.clone();
        modified.host = "127.0.0.1".to_string();
        modified.port = local_port;
        (modified, Some(ActiveTunnel::Kubernetes(tunnel)))
    } else {
        (config.clone(), None)
    };

    let raw: Arc<dyn DbProvider> = match effective_config.driver {
        DatabaseDriver::MySQL
        | DatabaseDriver::MariaDb
        | DatabaseDriver::TiDb
        | DatabaseDriver::StarRocks
        | DatabaseDriver::Doris
        | DatabaseDriver::SingleStore => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { MySqlProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::PostgreSQL
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum
        | DatabaseDriver::QuestDb
        | DatabaseDriver::Redshift => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { PostgresProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::SQLite => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { SqliteProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::ClickHouse => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { ClickHouseProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Redis | DatabaseDriver::Valkey => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { RedisProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::MongoDB => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { MongoProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Cassandra => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { CassandraProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Aerospike => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { AerospikeProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::SqlServer => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { MssqlProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => {
            let config = effective_config.clone();
            Arc::new(
                on_runtime(async move { ElasticsearchProvider::connect(&config).await }).await?,
            )
        }
        DatabaseDriver::Neo4j => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { Neo4jProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Trino => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { TrinoProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::DynamoDb => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { DynamoDbProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::InfluxDb => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { InfluxDbProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Snowflake => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { SnowflakeProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::BigQuery => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { BigQueryProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Kafka => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { KafkaProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Couchbase => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { CouchbaseProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::SurrealDb => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { SurrealDbProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Etcd => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { EtcdProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Databricks => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { DatabricksProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::SapHana => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { SapHanaProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::Oracle => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { OracleProvider::connect(&config).await }).await?)
        }
        DatabaseDriver::DuckDb => {
            let config = effective_config.clone();
            Arc::new(on_runtime(async move { DuckDbProvider::connect(&config).await }).await?)
        }
    };
    let provider = guarded(config, Arc::new(RuntimeProvider::new(raw)));
    Ok((provider, tunnel))
}

fn connections_file_path() -> std::path::PathBuf {
    paths::config_dir().join(CONNECTIONS_FILE)
}

fn load_tree_from_disk() -> Result<StoredTree> {
    let bytes = std::fs::read(connections_file_path())?;
    parse_stored_tree(&bytes)
}

fn save_tree_to_disk(tree: StoredTree) -> Result<()> {
    let json = serde_json::to_vec_pretty(&tree)?;
    std::fs::write(connections_file_path(), json)?;
    Ok(())
}

fn ddl_cache_file_path() -> std::path::PathBuf {
    paths::config_dir().join(DDL_CACHE_FILE)
}

/// Loads the DDL cache, returning an empty map when the file is missing or
/// unreadable so a corrupt cache never blocks startup.
fn load_ddl_cache_from_disk() -> HashMap<ConnectionId, DdlCache> {
    let Ok(bytes) = std::fs::read(ddl_cache_file_path()) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_ddl_cache_to_disk(cache: &HashMap<ConnectionId, DdlCache>) -> Result<()> {
    let json = serde_json::to_vec_pretty(cache)?;
    std::fs::write(ddl_cache_file_path(), json)?;
    Ok(())
}

/// Whether the schema of a connection is worth reading from the server again.
///
/// `held` is what the cache has for it: when it was written, and whether it
/// actually holds any tables. Nothing cached, nothing in it, or nothing saying
/// when it was written all mean the server has to be asked; otherwise it is
/// asked only once the day is up.
fn worth_reading_the_schema_again(held: Option<(Option<i64>, bool)>, now: SystemTime) -> bool {
    let Some((cached_at_unix_ms, holds_tables)) = held else {
        return true;
    };
    if !holds_tables {
        return true;
    }
    let Some(cached_at_unix_ms) = cached_at_unix_ms else {
        return true;
    };
    let Some(cached_at) = u64::try_from(cached_at_unix_ms)
        .ok()
        .and_then(|millis| UNIX_EPOCH.checked_add(Duration::from_millis(millis)))
    else {
        return true;
    };
    // A cache stamped in the future is a clock that moved; read it again rather
    // than trust it until the clock catches up.
    match now.duration_since(cached_at) {
        Ok(age) => age >= SCHEMA_STAYS_FRESH_FOR,
        Err(_) => true,
    }
}

fn schema_cache_directory_path() -> PathBuf {
    paths::config_dir().join(SCHEMA_CACHE_DIRECTORY)
}

fn single_schema_cache_file_path() -> PathBuf {
    paths::config_dir().join(SINGLE_SCHEMA_CACHE_FILE)
}

fn schema_snapshot_path(directory: &Path, id: ConnectionId) -> PathBuf {
    directory.join(format!("{id}.json"))
}

/// Loads the persisted schema snapshots. One that is missing or unreadable is
/// left out, so a corrupt cache never blocks startup.
///
/// Where `single_file` exists, what it holds is used too unless the connection
/// has a newer snapshot of its own, and the ids taken from it are returned for
/// `split_up_single_schema_cache_file`.
fn load_schema_cache(
    directory: &Path,
    single_file: &Path,
) -> (
    HashMap<ConnectionId, Arc<SchemaCache>>,
    Option<Vec<ConnectionId>>,
) {
    let mut cache = read_schema_snapshots(directory);
    let Ok(bytes) = std::fs::read(single_file) else {
        return (cache, None);
    };
    let Some(from_single_file) =
        serde_json::from_slice::<HashMap<ConnectionId, SchemaCache>>(&bytes).log_err()
    else {
        return (cache, None);
    };
    let mut taken = Vec::new();
    for (id, snapshot) in from_single_file {
        let is_held = cache
            .get(&id)
            .is_some_and(|held| held.cached_at_unix_ms >= snapshot.cached_at_unix_ms);
        if !is_held {
            cache.insert(id, Arc::new(snapshot));
            taken.push(id);
        }
    }
    (cache, Some(taken))
}

/// Gives each of `ids` a file of its own and then removes `single_file`. It goes
/// last, once the rest is safely on disk, so a crash in between leaves it to be
/// split up again.
fn split_up_single_schema_cache_file(
    directory: &Path,
    single_file: &Path,
    cache: &HashMap<ConnectionId, Arc<SchemaCache>>,
    ids: &[ConnectionId],
) {
    let mut all_saved = true;
    for id in ids {
        if let Some(snapshot) = cache.get(id) {
            all_saved &= save_schema_snapshot(directory, *id, snapshot)
                .log_err()
                .is_some();
        }
    }
    if all_saved && sync_directory(directory).log_err().is_some() {
        std::fs::remove_file(single_file).log_err();
    }
}

fn read_schema_snapshots(directory: &Path) -> HashMap<ConnectionId, Arc<SchemaCache>> {
    let mut cache = HashMap::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return cache;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<ConnectionId>().ok())
        else {
            continue;
        };
        let snapshot = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<SchemaCache>(&bytes)?));
        if let Some(snapshot) = snapshot.log_err() {
            cache.insert(id, Arc::new(snapshot));
        }
    }
    cache
}

/// Replaces the snapshot of one connection in one step: a crash leaves either
/// the old one or the new one.
fn save_schema_snapshot(directory: &Path, id: ConnectionId, snapshot: &SchemaCache) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    zed_credentials_provider::replace_file(
        &schema_snapshot_path(directory, id),
        &serde_json::to_vec(snapshot)?,
    )
}

fn remove_schema_snapshot(directory: &Path, id: ConnectionId) -> Result<()> {
    match std::fs::remove_file(schema_snapshot_path(directory, id)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Makes the renames in `directory` survive a power cut. Only Unix can open a
/// directory to ask for that.
fn sync_directory(directory: &Path) -> Result<()> {
    if cfg!(unix) && directory.exists() {
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

/// A saved association between a `.sql` file and the connection (and
/// optionally a specific database on it) it should always run against, so
/// running the same maintenance script twice never risks targeting the wrong
/// data source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunConfiguration {
    pub id: uuid::Uuid,
    pub name: String,
    pub file_path: std::path::PathBuf,
    pub connection_id: ConnectionId,
    pub database: Option<String>,
}

fn run_configs_file_path() -> std::path::PathBuf {
    paths::config_dir().join(RUN_CONFIGS_FILE)
}

/// Loads saved run configurations, returning an empty list when the file is
/// missing or unreadable so a corrupt file never blocks startup.
fn load_run_configs_from_disk() -> Vec<RunConfiguration> {
    let Ok(bytes) = std::fs::read(run_configs_file_path()) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_run_configs_to_disk(configs: &[RunConfiguration]) -> Result<()> {
    let json = serde_json::to_vec_pretty(configs)?;
    std::fs::write(run_configs_file_path(), json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_runs::test_support::HangingProvider;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockCredentials {
        store: Mutex<HashMap<String, (String, Vec<u8>)>>,
    }

    impl CredentialsProvider for MockCredentials {
        fn read_credentials<'a>(
            &'a self,
            url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async move {
                Ok(self
                    .store
                    .lock()
                    .expect("credentials mock lock")
                    .get(url)
                    .cloned())
            })
        }

        fn write_credentials<'a>(
            &'a self,
            url: &'a str,
            username: &'a str,
            password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async move {
                self.store
                    .lock()
                    .expect("credentials mock lock")
                    .insert(url.to_string(), (username.to_string(), password.to_vec()));
                Ok(())
            })
        }

        fn delete_credentials<'a>(
            &'a self,
            url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async move {
                self.store
                    .lock()
                    .expect("credentials mock lock")
                    .remove(url);
                Ok(())
            })
        }
    }

    fn config_in(folder_id: Option<FolderId>, order: i64) -> ConnectionConfig {
        ConnectionConfig {
            folder_id,
            order,
            ..ConnectionConfig::default()
        }
    }

    #[test]
    fn migrates_legacy_flat_folders_into_folder_records() {
        let mut a = ConnectionConfig::default();
        a.folder = Some("Work".to_string());
        let mut b = ConnectionConfig::default();
        b.folder = Some("Work".to_string());
        let mut c = ConnectionConfig::default();
        c.folder = Some("  ".to_string());
        let mut connections = vec![a, b, c];

        let tree = migrate_legacy_connections(&mut connections);

        // Two connections share one "Work" folder; the blank folder is dropped.
        assert_eq!(tree.folders.len(), 1);
        assert_eq!(tree.folders[0].name, "Work");
        assert!(tree.folders[0].parent_id.is_none());
        let folder_id = tree.folders[0].id;
        assert_eq!(tree.connections[0].folder_id, Some(folder_id));
        assert_eq!(tree.connections[1].folder_id, Some(folder_id));
        assert_eq!(tree.connections[2].folder_id, None);
        // The legacy field is cleared so it is not written back.
        assert!(tree.connections[0].folder.is_none());
    }

    #[test]
    fn parses_both_legacy_array_and_object_forms() {
        let legacy = br#"[{"id":"00000000-0000-0000-0000-000000000001","label":"x","driver":"MySQL","host":"h","port":3306,"username":"u","password":"","folder":"F"}]"#;
        let tree = parse_stored_tree(legacy).expect("legacy parse");
        assert_eq!(tree.connections.len(), 1);
        assert_eq!(tree.folders.len(), 1);

        let object = br#"{"folders":[],"connections":[]}"#;
        let tree = parse_stored_tree(object).expect("object parse");
        assert!(tree.connections.is_empty());
        assert!(tree.folders.is_empty());
    }

    #[gpui::test]
    fn restore_tree_upserts_folders_and_connections(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let folder = Folder::new("Imported".to_string(), None, 0);
        let folder_id = folder.id;
        let mut connection = ConnectionConfig::default();
        connection.label = "Imported DB".to_string();
        let connection_id = connection.id;

        store.update(cx, |store, cx| {
            store.restore_tree(vec![folder.clone()], vec![connection.clone()], cx);
            assert_eq!(store.folders().len(), 1);
            assert_eq!(store.connections().len(), 1);

            // Re-importing the same ids updates in place instead of duplicating.
            let mut updated_folder = folder.clone();
            updated_folder.name = "Renamed".to_string();
            let mut updated_connection = connection.clone();
            updated_connection.label = "Renamed DB".to_string();
            store.restore_tree(vec![updated_folder], vec![updated_connection], cx);

            assert_eq!(store.folders().len(), 1);
            assert_eq!(store.connections().len(), 1);
            assert_eq!(
                store
                    .folders()
                    .iter()
                    .find(|f| f.id == folder_id)
                    .unwrap()
                    .name,
                "Renamed"
            );
            assert_eq!(
                store
                    .connections()
                    .iter()
                    .find(|c| c.config.id == connection_id)
                    .unwrap()
                    .config
                    .label,
                "Renamed DB"
            );
        });
    }

    #[gpui::test]
    fn folder_depth_and_guards(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let root = store.add_folder("root".into(), None, cx).expect("root");
            let level2 = store.add_folder("l2".into(), Some(root), cx).expect("l2");
            let level3 = store.add_folder("l3".into(), Some(level2), cx).expect("l3");
            let level4 = store.add_folder("l4".into(), Some(level3), cx).expect("l4");
            let level5 = store.add_folder("l5".into(), Some(level4), cx).expect("l5");
            assert_eq!(store.folder_depth(level5), 5);
            // A sixth level exceeds MAX_FOLDER_DEPTH and is rejected.
            assert!(store.add_folder("l6".into(), Some(level5), cx).is_none());
            // Moving an ancestor into its own descendant is rejected (cycle).
            assert!(!store.move_folder(root, Some(level3), cx));
            // Moving a leaf to the top level is allowed.
            assert!(store.move_folder(level5, None, cx));
            assert_eq!(store.folder_depth(level5), 1);
        });
    }

    #[gpui::test]
    fn move_and_reorder_connections(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let folder = store.add_folder("f".into(), None, cx).expect("folder");
            let first = config_in(None, 0);
            let second = config_in(None, 1);
            let first_id = first.id;
            let second_id = second.id;
            store.connections.push(ActiveConnection::new(first));
            store.connections.push(ActiveConnection::new(second));

            store.move_connection_to_folder(first_id, Some(folder), cx);
            let moved = store
                .connections
                .iter()
                .find(|c| c.config.id == first_id)
                .expect("conn");
            assert_eq!(moved.config.folder_id, Some(folder));

            // second is now alone at top level; reordering up is a no-op.
            store.reorder_connection(second_id, -1, cx);
            let order = store
                .connections
                .iter()
                .find(|c| c.config.id == second_id)
                .expect("conn")
                .config
                .order;
            assert_eq!(order, 1);
        });
    }

    #[gpui::test]
    fn reposition_item_reorders_same_parent_siblings(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let a = store.add_folder("A".into(), None, cx).expect("a");
            let b = store.add_folder("B".into(), None, cx).expect("b");
            let c = store.add_folder("C".into(), None, cx).expect("c");

            // A, B, C -> drop A after C -> B, C, A.
            assert!(store.reposition_item(
                TreeItemRef::Folder(a),
                TreeItemRef::Folder(c),
                RelativePosition::After,
                cx,
            ));
            assert_eq!(
                store.combined_siblings(None),
                [
                    TreeItemRef::Folder(b),
                    TreeItemRef::Folder(c),
                    TreeItemRef::Folder(a),
                ]
            );

            // Drop A before B -> A, B, C again.
            assert!(store.reposition_item(
                TreeItemRef::Folder(a),
                TreeItemRef::Folder(b),
                RelativePosition::Before,
                cx,
            ));
            assert_eq!(
                store.combined_siblings(None),
                [
                    TreeItemRef::Folder(a),
                    TreeItemRef::Folder(b),
                    TreeItemRef::Folder(c),
                ]
            );
        });
    }

    #[gpui::test]
    fn reposition_item_interleaves_folders_and_connections(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let folder = store.add_folder("F".into(), None, cx).expect("folder");
            let conn = config_in(None, 1);
            let conn_id = conn.id;
            store.connections.push(ActiveConnection::new(conn));

            // Root siblings today: folder (order 0), connection (order 1).
            assert_eq!(
                store.combined_siblings(None),
                [
                    TreeItemRef::Folder(folder),
                    TreeItemRef::Connection(conn_id)
                ]
            );

            // Drop the connection before the folder -> connection, folder.
            assert!(store.reposition_item(
                TreeItemRef::Connection(conn_id),
                TreeItemRef::Folder(folder),
                RelativePosition::Before,
                cx,
            ));
            assert_eq!(
                store.combined_siblings(None),
                [
                    TreeItemRef::Connection(conn_id),
                    TreeItemRef::Folder(folder)
                ]
            );
        });
    }

    #[gpui::test]
    fn reposition_item_moves_across_parents(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let folder_a = store.add_folder("A".into(), None, cx).expect("a");
            let folder_b = store.add_folder("B".into(), None, cx).expect("b");
            let conn = config_in(Some(folder_a), 0);
            let conn_id = conn.id;
            store.connections.push(ActiveConnection::new(conn));
            let anchor = config_in(Some(folder_b), 0);
            let anchor_id = anchor.id;
            store.connections.push(ActiveConnection::new(anchor));

            // Drag the connection out of folder A and drop it after the
            // connection already sitting in folder B.
            assert!(store.reposition_item(
                TreeItemRef::Connection(conn_id),
                TreeItemRef::Connection(anchor_id),
                RelativePosition::After,
                cx,
            ));

            assert!(store.combined_siblings(Some(folder_a)).is_empty());
            assert_eq!(
                store.combined_siblings(Some(folder_b)),
                [
                    TreeItemRef::Connection(anchor_id),
                    TreeItemRef::Connection(conn_id)
                ]
            );
            let moved = store
                .connections
                .iter()
                .find(|c| c.config.id == conn_id)
                .expect("conn");
            assert_eq!(moved.config.folder_id, Some(folder_b));
        });
    }

    #[gpui::test]
    fn reposition_item_rejects_no_op_and_cycles(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let parent = store.add_folder("parent".into(), None, cx).expect("parent");
            let child = store
                .add_folder("child".into(), Some(parent), cx)
                .expect("child");
            let sibling = store
                .add_folder("sibling".into(), None, cx)
                .expect("sibling");

            // Dropping an item relative to itself is a no-op.
            assert!(!store.reposition_item(
                TreeItemRef::Folder(sibling),
                TreeItemRef::Folder(sibling),
                RelativePosition::After,
                cx,
            ));

            // Dropping a folder next to its own descendant would orphan the
            // cycle — rejected, same guard as `move_folder`.
            assert!(!store.reposition_item(
                TreeItemRef::Folder(parent),
                TreeItemRef::Folder(child),
                RelativePosition::Before,
                cx,
            ));
            store.folders.iter().for_each(|f| {
                if f.id == parent {
                    assert_eq!(
                        f.parent_id, None,
                        "rejected move must not mutate the parent"
                    );
                }
            });
        });
    }

    #[gpui::test]
    fn reposition_item_handles_single_item_list(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let only = store.add_folder("only".into(), None, cx).expect("only");
            let other_parent = store.add_folder("other".into(), None, cx).expect("other");

            // A single-item sibling list has no valid anchor other than itself
            // once "only" is excluded, but repositioning it relative to a
            // folder under a different (empty) parent must still work cleanly.
            assert!(store.reposition_item(
                TreeItemRef::Folder(only),
                TreeItemRef::Folder(other_parent),
                RelativePosition::After,
                cx,
            ));
            assert_eq!(
                store
                    .folders
                    .iter()
                    .find(|f| f.id == only)
                    .unwrap()
                    .parent_id,
                None
            );
        });
    }

    #[gpui::test]
    fn remove_folder_only_deletes_empty(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            let parent = store.add_folder("parent".into(), None, cx).expect("parent");
            let child = store
                .add_folder("child".into(), Some(parent), cx)
                .expect("child");
            let conn = config_in(Some(child), 0);
            let conn_id = conn.id;
            store.connections.push(ActiveConnection::new(conn));

            // A folder with a connection is not empty and is not removed.
            assert!(!store.folder_is_empty(child));
            assert!(!store.remove_folder(child, cx));
            assert!(store.folders.iter().any(|f| f.id == child));
            assert_eq!(
                store
                    .connections
                    .iter()
                    .find(|c| c.config.id == conn_id)
                    .expect("conn")
                    .config
                    .folder_id,
                Some(child)
            );

            // A folder with a child folder is not empty either.
            assert!(!store.folder_is_empty(parent));
            assert!(!store.remove_folder(parent, cx));
            assert!(store.folders.iter().any(|f| f.id == parent));

            // Emptying the child lets it be deleted; the parent then becomes empty.
            store.move_connection_to_folder(conn_id, Some(parent), cx);
            assert!(store.folder_is_empty(child));
            assert!(store.remove_folder(child, cx));
            assert!(store.folders.iter().all(|f| f.id != child));
        });
    }

    #[test]
    fn redacts_password_but_keeps_other_fields() {
        let config = ConnectionConfig {
            password: "secret".to_string(),
            ..ConnectionConfig::default()
        };
        let redacted = redact_password(&config);
        assert!(redacted.password.is_empty());
        assert_eq!(redacted.username, config.username);
        assert_eq!(redacted.id, config.id);
    }

    /// The passphrase and the pasted key travel in the password, and the file with
    /// the secret is known by its path alone.
    #[test]
    fn the_secret_of_a_cloud_warehouse_is_not_written_down() {
        for driver in [DatabaseDriver::Snowflake, DatabaseDriver::BigQuery] {
            let config = ConnectionConfig {
                driver,
                password: "{\"private_key\":\"secret\"}".to_string(),
                credentials_path: Some("~/keys/key.json".to_string()),
                ..ConnectionConfig::default()
            };
            let written =
                serde_json::to_string(&redact_password(&config)).expect("a connection is saved");
            assert!(!written.contains("secret"), "{written}");
            assert!(written.contains("~/keys/key.json"), "{written}");
        }
    }

    #[test]
    fn redacts_ssh_password_too() {
        let config = ConnectionConfig {
            ssh_password: "tunnel-secret".to_string(),
            ..ConnectionConfig::default()
        };
        let redacted = redact_password(&config);
        assert!(redacted.ssh_password.is_empty());
    }

    #[test]
    fn credentials_url_is_stable_per_id() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            connection_credentials_url(id),
            format!("db_client://connection/{id}")
        );
    }

    #[gpui::test]
    async fn password_roundtrips_through_provider(cx: &mut gpui::TestAppContext) {
        let provider: Arc<dyn CredentialsProvider> = Arc::new(MockCredentials::default());
        let config = ConnectionConfig {
            password: "p@ss:w/rd ".to_string(),
            ..ConnectionConfig::default()
        };
        let async_cx = cx.to_async();

        store_connection_password(&provider, &config, &async_cx)
            .await
            .expect("write password");
        let loaded = read_connection_password(&provider, config.id, &async_cx)
            .await
            .expect("read password");
        assert_eq!(loaded.as_deref(), Some("p@ss:w/rd "));

        provider
            .delete_credentials(&connection_credentials_url(config.id), &async_cx)
            .await
            .expect("delete password");
        let after = read_connection_password(&provider, config.id, &async_cx)
            .await
            .expect("read password");
        assert_eq!(after, None);
    }

    #[gpui::test]
    async fn ssh_password_roundtrips_through_provider_independently_of_db_password(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider: Arc<dyn CredentialsProvider> = Arc::new(MockCredentials::default());
        let config = ConnectionConfig {
            password: "db-secret".to_string(),
            ssh_auth_method: SshAuthMethod::Password,
            ssh_password: "tunnel-secret".to_string(),
            ..ConnectionConfig::default()
        };
        let async_cx = cx.to_async();

        store_connection_password(&provider, &config, &async_cx)
            .await
            .expect("write db password");
        store_connection_ssh_password(&provider, &config, &async_cx)
            .await
            .expect("write ssh password");

        let db_password = read_connection_password(&provider, config.id, &async_cx)
            .await
            .expect("read db password");
        let ssh_password = read_connection_ssh_password(&provider, config.id, &async_cx)
            .await
            .expect("read ssh password");
        assert_eq!(db_password.as_deref(), Some("db-secret"));
        assert_eq!(ssh_password.as_deref(), Some("tunnel-secret"));

        provider
            .delete_credentials(&ssh_connection_credentials_url(config.id), &async_cx)
            .await
            .expect("delete ssh password");
        let db_password_still_there = read_connection_password(&provider, config.id, &async_cx)
            .await
            .expect("read db password");
        let ssh_password_after_delete =
            read_connection_ssh_password(&provider, config.id, &async_cx)
                .await
                .expect("read ssh password");
        assert_eq!(
            db_password_still_there.as_deref(),
            Some("db-secret"),
            "deleting the SSH secret must not touch the unrelated DB password entry"
        );
        assert_eq!(ssh_password_after_delete, None);
    }

    struct SchemaMockProvider;

    #[async_trait::async_trait]
    impl DbProvider for SchemaMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(vec![DatabaseInfo {
                name: "shop".into(),
            }])
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(vec![TableInfo {
                name: "users".into(),
                kind: db_client::schema::TableKind::Table,
            }])
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(vec![ColumnInfo {
                name: "id".into(),
                data_type: "int".into(),
                is_nullable: false,
                column_key: Some("PRI".into()),
                default_value: None,
                extra: String::new(),
            }])
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    /// A server whose queries hang until the test lets them finish, and which
    /// writes down every schema read it is asked for.
    struct BusyReaderProvider {
        release_the_query: smol::channel::Receiver<()>,
        schema_reads: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl DbProvider for BusyReaderProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(vec![DatabaseInfo {
                name: "shop".into(),
            }])
        }
        async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
            self.schema_reads
                .lock()
                .unwrap()
                .push(format!("tables of {database}"));
            Ok(vec![TableInfo {
                name: "users".into(),
                kind: db_client::schema::TableKind::Table,
            }])
        }
        async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
            self.schema_reads
                .lock()
                .unwrap()
                .push(format!("columns of {database}.{table}"));
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            self.release_the_query.recv().await.ok();
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    struct RoutineMockProvider;

    #[async_trait::async_trait]
    impl DbProvider for RoutineMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(vec![DatabaseInfo {
                name: "shop".into(),
            }])
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(vec![TableInfo {
                name: "users".into(),
                kind: db_client::schema::TableKind::Table,
            }])
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
        async fn list_procedures(&self, _database: &str) -> Result<Vec<ProcedureInfo>> {
            Ok(vec![ProcedureInfo {
                name: "recalc_totals".into(),
                kind: db_client::schema::ProcedureKind::Procedure,
                definition: Some("BEGIN UPDATE orders SET total = 0; END".into()),
            }])
        }
        async fn list_sequences(&self, _database: &str) -> Result<Vec<SequenceInfo>> {
            Ok(vec![SequenceInfo {
                name: "orders_id_seq".into(),
                current_value: Some(42),
                increment: Some(1),
            }])
        }
        async fn list_events(&self, _database: &str) -> Result<Vec<EventInfo>> {
            Ok(vec![EventInfo {
                name: "nightly_cleanup".into(),
                status: Some("ENABLED".into()),
                definition: Some("DELETE FROM sessions WHERE expired = 1".into()),
            }])
        }
    }

    /// Tables with their columns, changed by the statements it is given.
    #[derive(Default)]
    struct ChangingProvider {
        tables: std::sync::Mutex<std::collections::BTreeMap<String, Vec<String>>>,
        listings: std::sync::atomic::AtomicUsize,
        described: std::sync::Mutex<Vec<String>>,
        is_failing: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl DbProvider for ChangingProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            self.listings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let tables = self.tables.lock().expect("nobody panicked");
            Ok(tables
                .keys()
                .map(|name| TableInfo {
                    name: name.clone(),
                    kind: db_client::TableKind::Table,
                })
                .collect())
        }
        async fn describe_table(&self, _database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
            self.described
                .lock()
                .expect("nobody panicked")
                .push(table.to_string());
            anyhow::ensure!(
                !self.is_failing.load(std::sync::atomic::Ordering::SeqCst),
                "the server does not answer"
            );
            let tables = self.tables.lock().expect("nobody panicked");
            Ok(tables
                .get(table)
                .into_iter()
                .flatten()
                .map(|name| ColumnInfo {
                    name: name.clone(),
                    data_type: "int".to_string(),
                    is_nullable: false,
                    column_key: None,
                    default_value: None,
                    extra: String::new(),
                })
                .collect())
        }
        async fn execute_query(
            &self,
            _database: &str,
            sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            let mut tables = self.tables.lock().expect("nobody panicked");
            let statement = sql.lines().last().unwrap_or_default();
            let words: Vec<&str> = statement.split_whitespace().collect();
            match words.as_slice() {
                ["CREATE", "TABLE", name, column, ..] => {
                    tables.insert(name.to_string(), vec![column.to_string()]);
                }
                ["ALTER", "TABLE", name, "ADD", column, ..] => tables
                    .entry(name.trim_matches('"').to_string())
                    .or_default()
                    .push(column.to_string()),
                ["DROP", "TABLE", name] => {
                    tables.remove(*name);
                }
                _ => {}
            }
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
            Ok(format!("CREATE TABLE {table}"))
        }
    }

    /// A store with the schema `shop` open in the tree.
    fn a_changing_schema(
        tables: &[(&str, &str)],
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<DatabaseStore>, ConnectionId, Arc<ChangingProvider>) {
        let provider = Arc::new(ChangingProvider::default());
        provider.tables.lock().expect("nobody panicked").extend(
            tables
                .iter()
                .map(|(name, column)| (name.to_string(), vec![column.to_string()])),
        );
        let config = ConnectionConfig::default();
        let id = config.id;
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
            store
                .toggle_database_expanded(id, "shop".to_string(), cx)
                .detach();
        });
        cx.run_until_parked();
        (store, id, provider)
    }

    async fn run_in_shop(
        store: &Entity<DatabaseStore>,
        id: ConnectionId,
        sql: &str,
        cx: &mut gpui::TestAppContext,
    ) {
        store
            .update(cx, |store, cx| {
                store.execute_query(id, "shop".to_string(), sql.to_string(), cx)
            })
            .await
            .expect("it runs");
    }

    fn the_schema_is_read_again(cx: &mut gpui::TestAppContext) {
        cx.executor().advance_clock(REREAD_THE_SCHEMA_AFTER * 2);
        cx.run_until_parked();
    }

    /// The tables of `shop` that the tree shows, each with the columns that are known.
    fn known_of_shop(
        store: &Entity<DatabaseStore>,
        cx: &mut gpui::TestAppContext,
    ) -> Vec<(String, Vec<String>)> {
        store.read_with(cx, |store, _| {
            let conn = &store.connections()[0];
            conn.expanded_databases["shop"]
                .iter()
                .map(|table| {
                    let columns = conn
                        .expanded_tables
                        .get(&("shop".to_string(), table.name.clone()))
                        .into_iter()
                        .flat_map(|columns| columns.iter())
                        .map(|column| column.name.clone())
                        .collect();
                    (table.name.clone(), columns)
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn the_tables_are_read_again_once_after_the_statements_that_made_them(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering::SeqCst;
        let (store, id, provider) = a_changing_schema(&[], cx);
        assert_eq!(provider.listings.load(SeqCst), 1);

        run_in_shop(&store, id, "SELECT 1", cx).await;
        the_schema_is_read_again(cx);
        assert_eq!(provider.listings.load(SeqCst), 1, "a read changes nothing");

        for number in 0..5 {
            let sql = format!("-- one more\nCREATE TABLE t{number} id int");
            run_in_shop(&store, id, &sql, cx).await;
        }
        the_schema_is_read_again(cx);
        assert_eq!(known_of_shop(&store, cx).len(), 5);
        assert_eq!(provider.listings.load(SeqCst), 2, "all of them at once");
    }

    #[gpui::test]
    async fn only_what_a_statement_changed_is_read_again(cx: &mut gpui::TestAppContext) {
        let (store, id, provider) = a_changing_schema(
            &[("carts", "id"), ("order items", "id"), ("users", "id")],
            cx,
        );
        for table in ["carts", "order items", "users"] {
            store
                .update(cx, |store, cx| {
                    store.ensure_columns_for_completion(id, "shop".into(), table.into(), cx)
                })
                .await
                .expect("the columns are read");
            store
                .update(cx, |store, cx| {
                    store.get_table_ddl(id, "shop".into(), table.into(), cx)
                })
                .await
                .expect("the text is read");
        }
        let described = |cx: &mut gpui::TestAppContext| {
            cx.run_until_parked();
            std::mem::take(&mut *provider.described.lock().expect("nobody panicked"))
        };
        assert_eq!(described(cx).len(), 3);
        let of = |table: &str, columns: &[&str]| {
            (
                table.to_string(),
                columns
                    .iter()
                    .map(|name| name.to_string())
                    .collect::<Vec<_>>(),
            )
        };

        run_in_shop(&store, id, "ALTER TABLE carts ADD total int", cx).await;
        the_schema_is_read_again(cx);
        assert_eq!(described(cx), ["carts"]);
        assert_eq!(
            known_of_shop(&store, cx),
            [
                of("carts", &["id", "total"]),
                of("order items", &["id"]),
                of("users", &["id"])
            ]
        );
        let texts_kept = store.read_with(cx, |store, _| {
            ["carts", "users"].map(|table| store.cached_table_ddl(id, "shop", table).is_some())
        });
        assert_eq!(
            texts_kept,
            [false, true],
            "the text of the changed one is old"
        );

        run_in_shop(&store, id, "CREATE TABLE bills id int", cx).await;
        run_in_shop(&store, id, "DROP TABLE users", cx).await;
        the_schema_is_read_again(cx);
        assert_eq!(described(cx), ["bills"]);
        assert_eq!(
            known_of_shop(&store, cx),
            [
                of("bills", &["id"]),
                of("carts", &["id", "total"]),
                of("order items", &["id"]),
            ]
        );
        store.read_with(cx, |store, _| {
            let gone = ("shop".to_string(), "users".to_string());
            assert!(!store.connections()[0].expanded_tables.contains_key(&gone));
        });
    }

    #[gpui::test]
    async fn a_changed_table_that_was_not_described_is_asked_about_again(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering::SeqCst;
        let (store, id, provider) = a_changing_schema(&[("carts", "id"), ("users", "id")], cx);
        let needed = |table: &str, cx: &mut gpui::TestAppContext| {
            store.update(cx, |store, cx| {
                store
                    .ensure_columns_for_completion(id, "shop".into(), table.into(), cx)
                    .detach_and_log_err(cx);
            });
            cx.run_until_parked();
        };
        needed("carts", cx);
        needed("users", cx);
        let columns = |cx: &mut gpui::TestAppContext| {
            known_of_shop(&store, cx)
                .into_iter()
                .map(|(_, columns)| columns)
                .collect::<Vec<_>>()
        };

        provider.is_failing.store(true, SeqCst);
        run_in_shop(&store, id, "ALTER TABLE carts ADD total int", cx).await;
        the_schema_is_read_again(cx);
        assert_eq!(
            columns(cx),
            [Vec::new(), vec!["id".to_string()]],
            "the old columns of the changed one are of no use"
        );

        provider.is_failing.store(false, SeqCst);
        needed("carts", cx);
        assert_eq!(
            columns(cx),
            [
                vec!["id".to_string(), "total".to_string()],
                vec!["id".to_string()]
            ]
        );
    }

    #[test]
    fn a_table_is_told_by_the_words_of_a_statement() {
        let words: HashSet<String> =
            words_of("ALTER TABLE \"Shop\".\"Order Items\" ADD total int").collect();
        for (name, expected) in [
            ("order items", true),
            ("Order Items", true),
            ("orders", false),
            ("items", true),
            ("order_items", false),
        ] {
            assert_eq!(is_made_of(name, &words), expected, "{name}");
        }
    }

    #[test]
    fn a_database_is_named_by_a_whole_word() {
        assert!(names("CREATE TABLE shop.t (a int)", "shop"));
        assert!(names("drop table `shop`.`t`", "shop"));
        assert!(!names("CREATE TABLE workshop.t (a int)", "shop"));
        assert!(!names("CREATE TABLE shop_old.t (a int)", "shop"));
        assert!(!names("CREATE TABLE t (a int)", ""));
    }

    #[gpui::test]
    fn toggle_database_expanded_loads_procedures_sequences_and_events(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(RoutineMockProvider), cx);
            store
                .toggle_database_expanded(id, "shop".to_string(), cx)
                .detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            let procedures = conn.db_procedures.get("shop").expect("procedures cached");
            assert_eq!(procedures.len(), 1);
            assert_eq!(procedures[0].name, "recalc_totals");
            assert_eq!(
                procedures[0].definition.as_deref(),
                Some("BEGIN UPDATE orders SET total = 0; END")
            );

            let sequences = conn.db_sequences.get("shop").expect("sequences cached");
            assert_eq!(sequences.len(), 1);
            assert_eq!(sequences[0].name, "orders_id_seq");
            assert_eq!(sequences[0].current_value, Some(42));

            let events = conn.db_events.get("shop").expect("events cached");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].name, "nightly_cleanup");
        });
    }

    #[gpui::test]
    fn refresh_schema_cache_clears_procedures_sequences_and_events(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(RoutineMockProvider), cx);
            store
                .toggle_database_expanded(id, "shop".to_string(), cx)
                .detach();
        });
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(!conn.db_procedures.is_empty());
        });

        store.update(cx, |store, cx| {
            store.refresh_schema_cache(id, cx).detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(
                conn.db_procedures.is_empty(),
                "refreshing the schema cache must drop stale cached routines"
            );
            assert!(conn.db_sequences.is_empty());
            assert!(conn.db_events.is_empty());
        });
    }

    struct MultiDbSchemaMockProvider;

    #[async_trait::async_trait]
    impl DbProvider for MultiDbSchemaMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(vec![
                DatabaseInfo {
                    name: "shop".into(),
                },
                DatabaseInfo {
                    name: "analytics".into(),
                },
            ])
        }
        async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
            let name = if database == "shop" {
                "users"
            } else {
                "events"
            };
            Ok(vec![TableInfo {
                name: name.into(),
                kind: db_client::schema::TableKind::Table,
            }])
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(vec![ColumnInfo {
                name: "id".into(),
                data_type: "int".into(),
                is_nullable: false,
                column_key: Some("PRI".into()),
                default_value: None,
                extra: String::new(),
            }])
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    struct DdlMockProvider;

    #[async_trait::async_trait]
    impl DbProvider for DdlMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
            Ok(format!("CREATE TABLE `{table}` (id INT)"))
        }
        async fn get_database_ddl(&self, database: &str) -> Result<String> {
            Ok(format!("CREATE DATABASE `{database}`"))
        }
    }

    #[gpui::test]
    async fn ddl_cache_serves_offline_after_fetch(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(DdlMockProvider), cx);
        });

        let table_fetch = store.update(cx, |store, cx| {
            store.get_table_ddl(id, "shop".into(), "users".into(), cx)
        });
        assert_eq!(
            table_fetch.await.expect("connected fetch"),
            "CREATE TABLE `users` (id INT)"
        );
        let db_fetch = store.update(cx, |store, cx| {
            store.get_database_ddl(id, "shop".into(), cx)
        });
        assert_eq!(
            db_fetch.await.expect("connected fetch"),
            "CREATE DATABASE `shop`"
        );

        store.update(cx, |store, cx| store.disconnect(id, cx));

        let table_cached = store.update(cx, |store, cx| {
            store.get_table_ddl(id, "shop".into(), "users".into(), cx)
        });
        assert_eq!(
            table_cached.await.expect("cached while offline"),
            "CREATE TABLE `users` (id INT)"
        );
        let db_cached = store.update(cx, |store, cx| {
            store.get_database_ddl(id, "shop".into(), cx)
        });
        assert_eq!(
            db_cached.await.expect("cached while offline"),
            "CREATE DATABASE `shop`"
        );
    }

    /// A DDL provider that returns a different string on every live fetch (by
    /// stamping a call counter into the DDL text), so a test can tell a cache
    /// hit apart from a live re-fetch: if `get_table_ddl`/`get_database_ddl`
    /// on the store ever returned a *second* live fetch, the returned string
    /// would change; a cache hit returns the exact string from the first
    /// fetch.
    #[derive(Default)]
    struct CountingDdlMockProvider {
        table_ddl_calls: Mutex<usize>,
        database_ddl_calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl DbProvider for CountingDdlMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
            let mut calls = self.table_ddl_calls.lock().expect("table ddl calls lock");
            *calls += 1;
            Ok(format!(
                "CREATE TABLE `{table}` (id INT) /* call {calls} */"
            ))
        }
        async fn get_database_ddl(&self, database: &str) -> Result<String> {
            let mut calls = self
                .database_ddl_calls
                .lock()
                .expect("database ddl calls lock");
            *calls += 1;
            Ok(format!("CREATE DATABASE `{database}` /* call {calls} */"))
        }
    }

    #[gpui::test]
    async fn ddl_cache_serves_while_connected(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        let provider = Arc::new(CountingDdlMockProvider::default());
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });

        let table_first = store.update(cx, |store, cx| {
            store.get_table_ddl(id, "shop".into(), "users".into(), cx)
        });
        let table_first = table_first.await.expect("connected fetch");
        let db_first = store.update(cx, |store, cx| {
            store.get_database_ddl(id, "shop".into(), cx)
        });
        let db_first = db_first.await.expect("connected fetch");

        // Still connected: a second lookup for the same table/database must
        // be served from `ddl_cache` and must not perform another live fetch.
        let table_second = store.update(cx, |store, cx| {
            store.get_table_ddl(id, "shop".into(), "users".into(), cx)
        });
        assert_eq!(
            table_second.await.expect("cached while connected"),
            table_first,
            "a cached DDL lookup while connected must not trigger a live re-fetch"
        );
        let db_second = store.update(cx, |store, cx| {
            store.get_database_ddl(id, "shop".into(), cx)
        });
        assert_eq!(
            db_second.await.expect("cached while connected"),
            db_first,
            "a cached DDL lookup while connected must not trigger a live re-fetch"
        );

        assert_eq!(
            *provider
                .table_ddl_calls
                .lock()
                .expect("table ddl calls lock"),
            1,
            "get_table_ddl must hit the live provider exactly once"
        );
        assert_eq!(
            *provider
                .database_ddl_calls
                .lock()
                .expect("database ddl calls lock"),
            1,
            "get_database_ddl must hit the live provider exactly once"
        );
    }

    // A real end-to-end #[gpui::test] driving connect() through an actual
    // (even locally-failing) provider connection attempt hits GPUI's
    // deterministic test scheduler's "parking forbidden" guard, since the
    // real connection attempt needs genuine async I/O to resolve -- exactly
    // why connect()'s network path is otherwise left to integration/manual
    // testing (see the comment on `ensure_connected_returns_existing_provider`
    // below). `connect_task_result` isolates the exact logic that was buggy
    // (the mapping from a captured failure to the Task's Ok/Err) so it can be
    // tested directly without any real connection attempt.
    #[test]
    fn connect_task_result_reports_failure_instead_of_always_ok() {
        assert!(connect_task_result(None).is_ok());
        let err = connect_task_result(Some("boom".to_string()))
            .expect_err("a captured connect error must not resolve to Ok(())");
        assert_eq!(err.to_string(), "boom");
    }

    #[gpui::test]
    async fn ensure_connected_returns_existing_provider(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(DdlMockProvider), cx);
        });

        // An already-connected connection resolves to its live provider without
        // attempting a fresh connect (the None -> connect path hits a real
        // network and is covered by integration/manual testing instead).
        let provider = store.update(cx, |store, cx| store.ensure_connected(id, cx));
        assert!(provider.await.is_ok());
    }

    #[gpui::test]
    async fn refresh_clears_ddl_cache(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(DdlMockProvider), cx);
        });
        let fetch = store.update(cx, |store, cx| {
            store.get_table_ddl(id, "shop".into(), "users".into(), cx)
        });
        fetch.await.expect("connected fetch");
        store.read_with(cx, |store, _| {
            assert!(store.cached_table_ddl(id, "shop", "users").is_some());
        });

        let refresh = store.update(cx, |store, cx| store.refresh_schema_cache(id, cx));
        refresh.await.ok();
        store.read_with(cx, |store, _| {
            assert!(store.cached_table_ddl(id, "shop", "users").is_none());
        });
    }

    #[test]
    fn ddl_cache_round_trips() {
        let id = ConnectionConfig::default().id;
        let mut cache: HashMap<ConnectionId, DdlCache> = HashMap::new();
        let entry = cache.entry(id).or_default();
        entry
            .tables
            .entry("shop".into())
            .or_default()
            .insert("users".into(), "CREATE TABLE users".into());
        entry
            .databases
            .insert("shop".into(), "CREATE DATABASE shop".into());

        let bytes = serde_json::to_vec(&cache).expect("serialize");
        let restored: HashMap<ConnectionId, DdlCache> =
            serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(
            restored
                .get(&id)
                .and_then(|c| c.tables.get("shop"))
                .and_then(|t| t.get("users")),
            Some(&"CREATE TABLE users".to_string())
        );
        assert_eq!(
            restored.get(&id).and_then(|c| c.databases.get("shop")),
            Some(&"CREATE DATABASE shop".to_string())
        );
    }

    #[gpui::test]
    fn completion_schema_cache_loads_and_refreshes(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
            store
                .ensure_schema_for_completion(id, "shop".into(), cx)
                .detach();
        });
        cx.run_until_parked();

        store.update(cx, |store, cx| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(conn.databases.is_some(), "databases cached");
            assert_eq!(
                conn.expanded_databases.get("shop").map(|t| t.len()),
                Some(1)
            );
            // Loading the schema for completion must not expand the tree.
            assert!(conn.expanded_database_set.is_empty());

            store
                .ensure_columns_for_completion(id, "shop".into(), "users".into(), cx)
                .detach();
        });
        cx.run_until_parked();

        store.update(cx, |store, cx| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(
                conn.expanded_tables
                    .contains_key(&("shop".to_string(), "users".to_string())),
                "columns cached"
            );
            assert!(conn.expanded_table_set.is_empty());

            store.refresh_schema_cache(id, cx).detach();
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(conn.databases.is_none(), "cache cleared on refresh");
            assert!(conn.expanded_databases.is_empty());
            assert!(conn.expanded_tables.is_empty());
        });
    }

    #[gpui::test]
    fn schema_objects_flattens_the_prefetched_cache_for_the_go_to_object_palette(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
        });
        // Before the schema is prefetched there is nothing to flatten yet.
        store.read_with(cx, |store, _| {
            assert!(store.schema_objects(id).is_empty());
        });

        store.update(cx, |store, cx| {
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let objects = store.schema_objects(id);
            let labels: Vec<String> = objects.iter().map(|o| o.display_label()).collect();
            assert!(
                labels.contains(&"shop".to_string()),
                "expected the database itself: {labels:?}"
            );
            assert!(
                labels.contains(&"shop.users".to_string()),
                "expected the table: {labels:?}"
            );
            assert!(
                labels.contains(&"shop.users.id".to_string()),
                "expected the column: {labels:?}"
            );
            assert_eq!(
                objects
                    .iter()
                    .find(|o| o.display_label() == "shop")
                    .map(|o| o.kind),
                Some(SchemaObjectKind::Database)
            );
            assert_eq!(
                objects
                    .iter()
                    .find(|o| o.display_label() == "shop.users")
                    .map(|o| o.kind),
                Some(SchemaObjectKind::Table)
            );
            assert_eq!(
                objects
                    .iter()
                    .find(|o| o.display_label() == "shop.users.id")
                    .map(|o| o.kind),
                Some(SchemaObjectKind::Column)
            );
        });
    }

    /// The reader asks for their connection and gets it: while a query of theirs
    /// is running, the schema reader must not be talking over the one connection
    /// they share. It was waiting behind a thousand schema reads that made him
    /// wait for his own query.
    #[gpui::test]
    fn the_schema_reader_stands_aside_while_the_reader_has_a_query_running(
        cx: &mut gpui::TestAppContext,
    ) {
        let (let_it_finish, release_the_query) = smol::channel::unbounded();
        let schema_reads = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(BusyReaderProvider {
            release_the_query,
            schema_reads: schema_reads.clone(),
        });
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider, cx);
        });

        let query = store.update(cx, |store, cx| {
            store.execute_query(id, "shop".into(), "SELECT 1".into(), cx)
        });
        cx.run_until_parked();
        assert!(
            store.read_with(cx, |store, _| store.the_reader_has_a_query_running(id)),
            "the reader's query has to be counted as running while it hangs"
        );

        store.update(cx, |store, cx| {
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(WHILE_THE_READER_IS_BUSY * 4);
        cx.run_until_parked();
        assert!(
            schema_reads.lock().unwrap().is_empty(),
            "the schema reader may not touch the connection while the reader's own \
             query is running, but it read {:?}",
            schema_reads.lock().unwrap()
        );

        let_it_finish.try_send(()).expect("the query is released");
        cx.background_executor.run_until_parked();
        query.detach();
        cx.run_until_parked();
        cx.executor().advance_clock(WHILE_THE_READER_IS_BUSY * 4);
        cx.run_until_parked();
        assert!(
            !schema_reads.lock().unwrap().is_empty(),
            "and it has to carry on once the reader is done"
        );
    }

    /// Standing aside is bounded: a reader who holds the connection for minutes
    /// would otherwise leave the tree empty, and one more schema read is not
    /// what is keeping them waiting by then.
    #[gpui::test]
    fn the_schema_reader_does_not_stand_aside_for_ever(cx: &mut gpui::TestAppContext) {
        let (_let_it_finish, release_the_query) = smol::channel::unbounded();
        let schema_reads = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(BusyReaderProvider {
            release_the_query,
            schema_reads: schema_reads.clone(),
        });
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider, cx);
        });

        let _query = store.update(cx, |store, cx| {
            store.execute_query(id, "shop".into(), "SELECT 1".into(), cx)
        });
        cx.run_until_parked();
        store.update(cx, |store, cx| {
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();
        assert!(
            schema_reads.lock().unwrap().is_empty(),
            "it stands aside first"
        );

        cx.executor()
            .advance_clock(ONLY_STAND_ASIDE_FOR + WHILE_THE_READER_IS_BUSY * 2);
        cx.run_until_parked();
        assert!(
            !schema_reads.lock().unwrap().is_empty(),
            "and carries on once it has waited long enough, query or no query"
        );
    }

    #[gpui::test]
    fn prefetch_full_schema_populates_index(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(conn.databases.is_some(), "databases indexed");
            assert_eq!(
                conn.expanded_databases.get("shop").map(|t| t.len()),
                Some(1),
                "tables indexed for every database"
            );
            assert!(
                conn.expanded_tables
                    .contains_key(&("shop".to_string(), "users".to_string())),
                "columns indexed for the primary database"
            );
            // Prefetch must not expand the tree.
            assert!(conn.expanded_database_set.is_empty());
            assert!(conn.expanded_table_set.is_empty());
        });
    }

    #[gpui::test]
    fn prefetch_full_schema_indexes_columns_for_all_databases(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(MultiDbSchemaMockProvider), cx);
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store
                .connections()
                .iter()
                .find(|c| c.config.id == id)
                .unwrap();
            assert!(
                conn.expanded_tables
                    .contains_key(&("shop".to_string(), "users".to_string())),
                "columns indexed for the primary database"
            );
            assert!(
                conn.expanded_tables
                    .contains_key(&("analytics".to_string(), "events".to_string())),
                "columns indexed for non-primary databases within the budget"
            );
        });
    }

    #[test]
    fn run_configuration_round_trips_through_serde() {
        let config = RunConfiguration {
            id: uuid::Uuid::new_v4(),
            name: "Weekly cleanup".to_string(),
            file_path: std::path::PathBuf::from("/scripts/weekly_cleanup.sql"),
            connection_id: ConnectionConfig::default().id,
            database: Some("analytics".to_string()),
        };
        let bytes = serde_json::to_vec(&config).expect("serialize");
        let restored: RunConfiguration = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(restored, config);
    }

    #[gpui::test]
    fn run_configuration_resolves_by_its_exact_file_path(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let connection_id = ConnectionConfig::default().id;
        let path = std::path::PathBuf::from("/scripts/seed.sql");
        store.update(cx, |store, cx| {
            store.set_run_configuration(
                RunConfiguration {
                    id: uuid::Uuid::new_v4(),
                    name: "Seed".to_string(),
                    file_path: path.clone(),
                    connection_id,
                    database: None,
                },
                cx,
            );
        });
        store.read_with(cx, |store, _| {
            let found = store
                .run_configuration_for_path(&path)
                .expect("configuration must resolve by its exact path");
            assert_eq!(found.connection_id, connection_id);
            assert!(
                store
                    .run_configuration_for_path(std::path::Path::new("/scripts/other.sql"))
                    .is_none(),
                "an unrelated path must not resolve to someone else's configuration"
            );
        });
    }

    #[gpui::test]
    fn saving_a_second_run_configuration_for_the_same_file_replaces_the_first(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let path = std::path::PathBuf::from("/scripts/seed.sql");
        let first_connection = ConnectionConfig::default().id;
        let second_connection = ConnectionConfig::default().id;
        store.update(cx, |store, cx| {
            store.set_run_configuration(
                RunConfiguration {
                    id: uuid::Uuid::new_v4(),
                    name: "Seed".to_string(),
                    file_path: path.clone(),
                    connection_id: first_connection,
                    database: None,
                },
                cx,
            );
            store.set_run_configuration(
                RunConfiguration {
                    id: uuid::Uuid::new_v4(),
                    name: "Seed".to_string(),
                    file_path: path.clone(),
                    connection_id: second_connection,
                    database: None,
                },
                cx,
            );
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .run_configurations()
                    .iter()
                    .filter(|config| config.file_path == path)
                    .count(),
                1,
                "a file must have at most one run configuration at a time"
            );
            assert_eq!(
                store
                    .run_configuration_for_path(&path)
                    .unwrap()
                    .connection_id,
                second_connection
            );
        });
    }

    /// A schema already read is not read again. It costs minutes on a large
    /// server over a slow link, through the one connection the reader's own
    /// queries need, so the day-old answer is the better one.
    #[test]
    fn a_schema_read_today_is_not_read_again() {
        let now = SystemTime::now();
        let stamp = |ago: Duration| {
            now.checked_sub(ago)
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as i64)
        };

        assert!(
            !worth_reading_the_schema_again(Some((stamp(Duration::from_secs(60)), true)), now),
            "a schema read a minute ago describes the server well enough"
        );
        assert!(
            !worth_reading_the_schema_again(
                Some((
                    stamp(SCHEMA_STAYS_FRESH_FOR - Duration::from_secs(60)),
                    true
                )),
                now
            ),
            "and so does one read just inside the day"
        );
        assert!(
            worth_reading_the_schema_again(
                Some((
                    stamp(SCHEMA_STAYS_FRESH_FOR + Duration::from_secs(60)),
                    true
                )),
                now
            ),
            "past the day it is worth asking again"
        );
        assert!(
            worth_reading_the_schema_again(None, now),
            "a connection with nothing cached has to ask"
        );
        assert!(
            worth_reading_the_schema_again(Some((stamp(Duration::from_secs(60)), false)), now),
            "a cache holding no tables at all is not an answer"
        );
        assert!(
            worth_reading_the_schema_again(Some((None, true)), now),
            "a cache that does not say when it was written cannot be trusted to be fresh"
        );
        let ahead = now
            .checked_add(Duration::from_secs(600))
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_millis() as i64);
        assert!(
            worth_reading_the_schema_again(Some((ahead, true)), now),
            "a cache stamped in the future is a clock that moved, not a fresh read"
        );
    }

    #[test]
    fn schema_cache_round_trips() {
        let id = ConnectionConfig::default().id;
        let mut cache: HashMap<ConnectionId, SchemaCache> = HashMap::new();
        let entry = cache.entry(id).or_default();
        entry.databases.push(DatabaseInfo {
            name: "shop".into(),
        });
        entry.tables.insert(
            "shop".into(),
            vec![TableInfo {
                name: "users".into(),
                kind: db_client::schema::TableKind::Table,
            }],
        );
        entry.columns.entry("shop".into()).or_default().insert(
            "users".into(),
            Arc::from([ColumnInfo {
                name: "id".into(),
                data_type: "int".into(),
                is_nullable: false,
                column_key: Some("PRI".into()),
                default_value: None,
                extra: String::new(),
            }]),
        );

        let bytes = serde_json::to_vec(&cache).expect("serialize");
        let restored: HashMap<ConnectionId, SchemaCache> =
            serde_json::from_slice(&bytes).expect("deserialize");
        let snapshot = restored.get(&id).expect("connection entry");
        assert_eq!(
            snapshot.databases.first().map(|d| d.name.as_str()),
            Some("shop")
        );
        assert_eq!(
            snapshot
                .tables
                .get("shop")
                .and_then(|t| t.first())
                .map(|t| t.name.as_str()),
            Some("users")
        );
        assert_eq!(
            snapshot
                .columns
                .get("shop")
                .and_then(|t| t.get("users"))
                .and_then(|c| c.first())
                .map(|c| c.name.as_str()),
            Some("id")
        );
    }

    /// A directory of its own for one test, removed when the test ends.
    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("db_schema_cache_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn snapshots(&self) -> PathBuf {
            self.0.join(SCHEMA_CACHE_DIRECTORY)
        }

        fn single_file(&self) -> PathBuf {
            self.0.join(SINGLE_SCHEMA_CACHE_FILE)
        }

        fn load(&self) -> HashMap<ConnectionId, Arc<SchemaCache>> {
            let (cache, to_split_up) = load_schema_cache(&self.snapshots(), &self.single_file());
            if let Some(ids) = to_split_up {
                split_up_single_schema_cache_file(
                    &self.snapshots(),
                    &self.single_file(),
                    &cache,
                    &ids,
                );
            }
            cache
        }

        /// The way an editor from before one file per connection writes it.
        fn write_single_file(&self, cache: &HashMap<ConnectionId, SchemaCache>) {
            std::fs::write(
                self.single_file(),
                serde_json::to_vec_pretty(cache).unwrap(),
            )
            .unwrap();
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).log_err();
        }
    }

    fn snapshot_with_database(name: &str, cached_at_unix_ms: Option<i64>) -> SchemaCache {
        SchemaCache {
            databases: vec![DatabaseInfo { name: name.into() }],
            cached_at_unix_ms,
            ..Default::default()
        }
    }

    fn database_names(cache: &HashMap<ConnectionId, Arc<SchemaCache>>) -> BTreeMap<String, String> {
        cache
            .iter()
            .map(|(id, snapshot)| (id.to_string(), snapshot.databases[0].name.clone()))
            .collect()
    }

    #[test]
    fn the_single_schema_cache_file_is_split_up_once_and_loses_nothing() {
        let root = TestDirectory::new();
        let [interrupted, plain, undated] = [(); 3].map(|()| uuid::Uuid::new_v4());
        root.write_single_file(&HashMap::from([
            (interrupted, snapshot_with_database("stale", Some(100))),
            (plain, snapshot_with_database("plain", Some(100))),
            (undated, snapshot_with_database("undated", None)),
        ]));
        // As after a crash halfway, and a schema read since.
        save_schema_snapshot(
            &root.snapshots(),
            interrupted,
            &snapshot_with_database("fresh", Some(200)),
        )
        .unwrap();

        // Loading alone removes nothing: a crash right after it costs nothing.
        load_schema_cache(&root.snapshots(), &root.single_file());
        assert!(root.single_file().exists());

        let expected = BTreeMap::from([
            (interrupted.to_string(), "fresh".to_string()),
            (plain.to_string(), "plain".to_string()),
            (undated.to_string(), "undated".to_string()),
        ]);
        assert_eq!(database_names(&root.load()), expected);
        assert!(!root.single_file().exists(), "it is split up only once");
        assert_eq!(database_names(&root.load()), expected);

        // An older editor run in between leaves the single file again.
        root.write_single_file(&HashMap::from([
            (interrupted, snapshot_with_database("older", Some(150))),
            (plain, snapshot_with_database("newer", Some(300))),
        ]));
        let names = database_names(&root.load());
        assert_eq!(names[&interrupted.to_string()], "fresh");
        assert_eq!(names[&plain.to_string()], "newer");
        assert_eq!(names[&undated.to_string()], "undated");
    }

    #[test]
    fn a_single_schema_cache_file_that_cannot_be_split_up_is_kept() {
        let root = TestDirectory::new();
        let id = uuid::Uuid::new_v4();
        root.write_single_file(&HashMap::from([(
            id,
            snapshot_with_database("shop", Some(100)),
        )]));
        std::fs::write(root.snapshots(), b"in the way of the directory").unwrap();

        assert_eq!(root.load().len(), 1, "what it holds is still used");
        assert!(root.single_file().exists());
    }

    #[test]
    fn a_damaged_schema_snapshot_costs_only_its_own_connection() {
        let root = TestDirectory::new();
        let [damaged, sound] = [(); 2].map(|()| uuid::Uuid::new_v4());
        for id in [damaged, sound] {
            save_schema_snapshot(&root.snapshots(), id, &snapshot_with_database("shop", None))
                .unwrap();
        }
        std::fs::write(schema_snapshot_path(&root.snapshots(), damaged), b"{\"dat").unwrap();
        std::fs::write(root.snapshots().join("notes.json"), b"{}").unwrap();

        let cache = root.load();
        assert_eq!(cache.keys().collect::<Vec<_>>(), vec![&sound]);
    }

    #[gpui::test]
    fn reading_a_schema_writes_only_the_file_of_its_connection(cx: &mut gpui::TestAppContext) {
        let root = TestDirectory::new();
        let store = cx.new(DatabaseStore::new);
        let [first, second] = [(); 2].map(|()| ConnectionConfig::default());
        let [first_id, second_id] = [first.id, second.id];
        store.update(cx, |store, cx| {
            store.schema_cache_directory = Some(root.snapshots());
            store.add_connected_for_test(first, Arc::new(SchemaMockProvider), cx);
            store.add_connected_for_test(second, Arc::new(SchemaMockProvider), cx);
            store.prefetch_full_schema(first_id, cx).detach();
        });
        cx.run_until_parked();
        let first_path = schema_snapshot_path(&root.snapshots(), first_id);
        let second_path = schema_snapshot_path(&root.snapshots(), second_id);
        assert!(first_path.exists());
        assert!(!second_path.exists());

        std::fs::write(&first_path, b"not to be written over").unwrap();
        store.update(cx, |store, cx| {
            store.prefetch_full_schema(second_id, cx).detach();
        });
        cx.run_until_parked();
        assert!(second_path.exists());
        assert_eq!(
            std::fs::read(&first_path).unwrap(),
            b"not to be written over"
        );

        // A refresh removes the file and then writes it, in that order.
        store.update(cx, |store, cx| {
            store.refresh_schema_cache(first_id, cx).detach();
        });
        cx.run_until_parked();
        assert_eq!(root.load().len(), 2);
    }

    #[gpui::test]
    fn the_columns_of_a_table_are_held_once(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
            store.prefetch_full_schema(id, cx).detach();
        });
        cx.run_until_parked();
        // Also after a reset, which fills the connection from the snapshot.
        for _ in 0..2 {
            store.update(cx, |store, cx| {
                let key = ("shop".to_string(), "users".to_string());
                let shown = &store.connections[0].expanded_tables[&key];
                assert!(!shown.is_empty());
                assert!(Arc::ptr_eq(
                    shown,
                    &store.cached_table_columns(id, "shop", "users")
                ));
                store.disconnect(id, cx);
            });
        }
    }

    #[gpui::test]
    fn schema_cache_status_is_none_before_anything_is_attempted(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.read_with(cx, |store, _| {
            assert!(store.schema_cache_status(id).is_none());
        });
    }

    #[gpui::test]
    fn schema_cache_status_reports_loading_with_no_progress_yet(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.update(cx, |store, _| {
            store.prefetching_schema.insert(id);
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.schema_cache_status(id),
                Some(SchemaCacheStatus::Loading { progress: None })
            );
        });
    }

    #[gpui::test]
    fn schema_cache_status_reports_loading_with_a_determinate_progress(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.update(cx, |store, _| {
            store.prefetching_schema.insert(id);
            store.schema_load_progress.insert(id, (3, 10));
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.schema_cache_status(id),
                Some(SchemaCacheStatus::Loading {
                    progress: Some((3, 10))
                })
            );
        });
    }

    #[gpui::test]
    fn schema_cache_status_reports_failure_reason(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.update(cx, |store, _| {
            store
                .schema_load_errors
                .insert(id, "connection refused".to_string());
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.schema_cache_status(id),
                Some(SchemaCacheStatus::Failed {
                    reason: "connection refused".to_string()
                })
            );
        });
    }

    #[gpui::test]
    fn schema_cache_status_prioritizes_loading_over_a_stale_failure(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.update(cx, |store, _| {
            store
                .schema_load_errors
                .insert(id, "connection refused".to_string());
            store.prefetching_schema.insert(id);
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.schema_cache_status(id),
                Some(SchemaCacheStatus::Loading { progress: None }),
                "a retry in flight must hide the previous failure"
            );
        });
    }

    #[gpui::test]
    fn schema_cache_status_reports_cache_age_when_known(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        let sixty_seconds_ago = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 60_000;
        store.update(cx, |store, _| {
            store.schema_cache.insert(
                id,
                Arc::new(SchemaCache {
                    cached_at_unix_ms: Some(sixty_seconds_ago),
                    ..Default::default()
                }),
            );
        });
        store.read_with(cx, |store, _| match store.schema_cache_status(id) {
            Some(SchemaCacheStatus::Cached { age: Some(age) }) => {
                assert!(
                    age >= Duration::from_secs(59) && age <= Duration::from_secs(65),
                    "expected an age of about 60s, got {age:?}"
                );
            }
            other => panic!("expected a cached status with a known age, got {other:?}"),
        });
    }

    #[gpui::test]
    fn schema_cache_status_omits_age_for_a_pre_freshness_cache(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let id = ConnectionConfig::default().id;
        store.update(cx, |store, _| {
            store.schema_cache.insert(id, Arc::default());
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.schema_cache_status(id),
                Some(SchemaCacheStatus::Cached { age: None })
            );
        });
    }

    struct CliMockProvider;

    #[async_trait::async_trait]
    impl DbProvider for CliMockProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: vec!["n".into()],
                rows: vec![vec![Some("1".into())]],
                rows_affected: 0,
                execution_time_ms: 7,
                timing: None,
                raw_documents: None,
            })
        }
        async fn execute_guarded(
            &self,
            database: &str,
            sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            self.execute_query(database, sql).await
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    #[gpui::test]
    fn global_store_is_set_and_retrievable(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        cx.update(|cx| assert!(DatabaseStore::global(cx).is_none()));
        cx.update(|cx| cx.set_global(GlobalDatabaseStore(store.clone())));
        cx.update(|cx| {
            assert_eq!(
                DatabaseStore::global(cx).map(|s| s.entity_id()),
                Some(store.entity_id())
            )
        });
    }

    #[gpui::test]
    async fn run_query_for_cli_resolves_by_id_and_label(cx: &mut gpui::TestAppContext) {
        let mut config = ConnectionConfig::default();
        config.label = "primary".into();
        let id = config.id;
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(CliMockProvider), cx);
            let summaries = store.connection_summaries();
            assert_eq!(summaries.len(), 1);
            assert_eq!(summaries[0].0, id.to_string());
            assert_eq!(summaries[0].1, "primary");
        });

        for connection in [id.to_string(), "primary".to_string()] {
            let task = store.update(cx, |store, cx| {
                store.run_query_for_cli(connection, None, "SELECT 1".into(), cx)
            });
            let output = task.await.expect("query runs through the cli path");
            assert_eq!(output.columns, vec!["n".to_string()]);
            assert_eq!(output.rows, vec![vec![Some("1".to_string())]]);
            assert_eq!(output.execution_time_ms, 7);
        }
    }

    /// Counts which of the two ways in a query took.
    struct ReadOnlyTrackingProvider {
        offers_read_only: bool,
        console_queries: Arc<std::sync::atomic::AtomicUsize>,
        read_only_queries: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl DbProvider for ReadOnlyTrackingProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            self.console_queries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(db_client::schema::QueryResult {
                raw_documents: None,
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
            })
        }
        async fn execute_read_only(
            &self,
            _database: &str,
            _query: &str,
        ) -> Result<db_client::schema::QueryResult> {
            if !self.offers_read_only {
                anyhow::bail!("read-only queries are not offered for this kind of database");
            }
            self.read_only_queries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(db_client::schema::QueryResult {
                raw_documents: None,
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    /// The CLI's way in never reaches the console's `execute_query`, and a
    /// driver without a read-only path refuses rather than falling back to it.
    #[gpui::test]
    async fn the_cli_only_ever_reaches_the_read_only_path(cx: &mut gpui::TestAppContext) {
        for offers_read_only in [true, false] {
            let console_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let read_only_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut config = ConnectionConfig::default();
            config.label = "primary".into();
            let store = cx.new(DatabaseStore::new);
            store.update(cx, |store, cx| {
                store.add_connected_for_test(
                    config,
                    Arc::new(ReadOnlyTrackingProvider {
                        offers_read_only,
                        console_queries: console_queries.clone(),
                        read_only_queries: read_only_queries.clone(),
                    }),
                    cx,
                );
            });
            let answer = store
                .update(cx, |store, cx| {
                    store.run_read_only_query_for_cli("primary".into(), None, "SELECT 1".into(), cx)
                })
                .await;
            assert_eq!(
                answer.is_ok(),
                offers_read_only,
                "{:?}",
                answer.as_ref().err()
            );
            assert_eq!(
                console_queries.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the console's path is never taken"
            );
            assert_eq!(
                read_only_queries.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(offers_read_only)
            );
        }
    }

    /// Whether a request to a search engine writes depends on its address, so on
    /// a read-only connection every one goes the way the provider guards.
    #[gpui::test]
    async fn a_read_only_search_connection_leaves_the_check_to_the_provider(
        cx: &mut gpui::TestAppContext,
    ) {
        for (driver, read_only, guarded) in [
            (DatabaseDriver::Elasticsearch, true, 1),
            (DatabaseDriver::OpenSearch, true, 1),
            (DatabaseDriver::OpenSearch, false, 0),
        ] {
            let console_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let read_only_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut config = ConnectionConfig::default();
            config.driver = driver;
            config.read_only = read_only;
            let id = config.id;
            let store = cx.new(DatabaseStore::new);
            store.update(cx, |store, cx| {
                store.add_connected_for_test(
                    config,
                    Arc::new(ReadOnlyTrackingProvider {
                        offers_read_only: true,
                        console_queries: console_queries.clone(),
                        read_only_queries: read_only_queries.clone(),
                    }),
                    cx,
                );
            });
            store
                .update(cx, |store, cx| {
                    store.execute_query(id, String::new(), "DELETE /orders".into(), cx)
                })
                .await
                .expect("the provider answers");
            let count = |queries: &std::sync::atomic::AtomicUsize| {
                queries.load(std::sync::atomic::Ordering::SeqCst)
            };
            assert_eq!(count(&read_only_queries), guarded, "{driver}");
            assert_eq!(count(&console_queries), 1 - guarded, "{driver}");
        }
    }

    /// The words of a statement do not tell a write on every driver, so none of
    /// them may reach a read-only connection the ordinary way, whether it is
    /// typed in the console or streamed to a file.
    #[gpui::test]
    async fn everything_on_a_read_only_connection_goes_the_guarded_way(
        cx: &mut gpui::TestAppContext,
    ) {
        let sql = "SELECT NEXT VALUE FOR dbo.order_ids";
        for driver in [
            DatabaseDriver::MySQL,
            DatabaseDriver::MariaDb,
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::SQLite,
            DatabaseDriver::ClickHouse,
            DatabaseDriver::Cassandra,
            DatabaseDriver::SqlServer,
            DatabaseDriver::Trino,
            DatabaseDriver::TiDb,
            DatabaseDriver::StarRocks,
            DatabaseDriver::Doris,
            DatabaseDriver::SingleStore,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::YugabyteDb,
            DatabaseDriver::Greenplum,
            DatabaseDriver::QuestDb,
            DatabaseDriver::Redshift,
            DatabaseDriver::DuckDb,
        ] {
            let console_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let read_only_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut config = ConnectionConfig::default();
            config.driver = driver;
            config.read_only = true;
            let id = config.id;
            let store = cx.new(DatabaseStore::new);
            store.update(cx, |store, cx| {
                store.add_connected_for_test(
                    config,
                    Arc::new(ReadOnlyTrackingProvider {
                        offers_read_only: true,
                        console_queries: console_queries.clone(),
                        read_only_queries: read_only_queries.clone(),
                    }),
                    cx,
                );
                assert!(store.check_may_write(id).is_err());
            });
            let answer = store
                .update(cx, |store, cx| {
                    store.execute_query(id, String::new(), sql.into(), cx)
                })
                .await;
            // Where the words do tell, the statement does not get as far.
            if answer.is_err() {
                assert!(writes(driver, sql), "{driver}");
                assert_eq!(console_queries.load(std::sync::atomic::Ordering::SeqCst), 0);
                continue;
            }

            let provider = store
                .read_with(cx, |store, _| {
                    store
                        .connections()
                        .first()
                        .and_then(|connection| connection.provider.clone())
                })
                .expect("it is connected");
            let path = std::env::temp_dir().join(format!(
                "db_client_guarded_export_{}.csv",
                uuid::Uuid::new_v4()
            ));
            cx.update(|cx| {
                crate::execute_to_file::spawn_execute_to_file(
                    provider,
                    String::new(),
                    sql.into(),
                    path.clone(),
                    crate::execute_to_file::ExecuteToFileFormat::Csv,
                    Arc::default(),
                    cx,
                )
            })
            .await
            .expect("the export runs");
            std::fs::remove_file(&path).expect("the export left a file");

            let count = |queries: &std::sync::atomic::AtomicUsize| {
                queries.load(std::sync::atomic::Ordering::SeqCst)
            };
            assert_eq!(count(&read_only_queries), 2, "{driver}");
            assert_eq!(count(&console_queries), 0, "{driver}");
        }
    }

    #[test]
    fn a_sql_server_write_is_told_from_a_read() {
        assert!(super::writes(
            DatabaseDriver::SqlServer,
            "SELECT * INTO copy FROM t"
        ));
        assert!(!super::writes(
            DatabaseDriver::SqlServer,
            "SELECT [it's] FROM t"
        ));
    }

    #[test]
    fn what_may_change_something_is_not_repeated() {
        for (driver, text) in [
            (DatabaseDriver::PostgreSQL, "SELECT nextval('s')"),
            (DatabaseDriver::PostgreSQL, "SELECT pg_advisory_lock(1)"),
            (DatabaseDriver::PostgreSQL, "UPDATE t SET a = a + 1"),
            (
                DatabaseDriver::PostgreSQL,
                "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
            ),
            (DatabaseDriver::MariaDb, "SELECT NEXT VALUE FOR s"),
            (DatabaseDriver::SQLite, "DELETE FROM t RETURNING id"),
            (DatabaseDriver::SqlServer, "SELECT NEXT VALUE FOR dbo.s"),
            (DatabaseDriver::SqlServer, "SELECT 1 DELETE FROM t"),
            (DatabaseDriver::MongoDB, "db.users.deleteOne({})"),
            (DatabaseDriver::Redis, "INCR visits"),
            (DatabaseDriver::Neo4j, "CREATE (n) RETURN n"),
            (DatabaseDriver::Elasticsearch, "POST /orders/_doc\n{}"),
            (DatabaseDriver::OpenSearch, "DELETE /orders"),
            (DatabaseDriver::Valkey, "INCR visits"),
            (DatabaseDriver::Etcd, "del a"),
            (DatabaseDriver::SurrealDb, "RETURN (CREATE person)"),
            (DatabaseDriver::Oracle, "SELECT s.NEXTVAL FROM dual"),
            (DatabaseDriver::Couchbase, "UPSERT INTO t VALUES ('a', {})"),
        ] {
            assert!(
                super::may_change_something(driver, text),
                "{driver}: {text}"
            );
        }
        for (driver, text) in [
            (
                DatabaseDriver::PostgreSQL,
                "-- by name\nSELECT name, count(*) FROM t GROUP BY name;",
            ),
            (DatabaseDriver::MySQL, "SHOW TABLES"),
            (DatabaseDriver::SqlServer, "SELECT TOP 5 [update] FROM t"),
            (DatabaseDriver::MongoDB, "db.users.find({})"),
            (DatabaseDriver::Redis, "GET greeting"),
            (DatabaseDriver::Neo4j, "MATCH (n) RETURN n"),
            (DatabaseDriver::Elasticsearch, "GET /orders/_search"),
            (DatabaseDriver::OpenSearch, "SELECT * FROM orders"),
            (DatabaseDriver::Valkey, "GET greeting"),
            (DatabaseDriver::Etcd, "get a --prefix"),
            (DatabaseDriver::SurrealDb, "SELECT * FROM person // all"),
            (DatabaseDriver::Oracle, "SELECT a FROM t -- all"),
            (DatabaseDriver::Kafka, "SELECT * FROM \"orders\" LIMIT 5"),
            (DatabaseDriver::DuckDb, "FROM orders"),
        ] {
            assert!(
                !super::may_change_something(driver, text),
                "{driver}: {text}"
            );
        }
    }

    /// A read-only connection reads in its own language and still refuses a write,
    /// MongoDB's `aggregate` into a collection included.
    #[gpui::test]
    async fn a_read_only_connection_reads_and_refuses_in_its_own_language(
        cx: &mut gpui::TestAppContext,
    ) {
        for (driver, reads, writes) in [
            (
                DatabaseDriver::MongoDB,
                "db.users.find({})",
                "db.users.aggregate([{ $out: \"copy\" }])",
            ),
            (DatabaseDriver::Redis, "GET greeting", "SET greeting bye"),
            (
                DatabaseDriver::Neo4j,
                "MATCH (n:Person) RETURN n.set",
                "MATCH (n:Person) SET n.age = 1",
            ),
            (
                DatabaseDriver::Trino,
                "SELECT '\\' AS a, 'DROP' AS b",
                "SELECT '\\'; DROP TABLE t",
            ),
            (
                DatabaseDriver::InfluxDb,
                "SHOW MEASUREMENTS",
                "SELECT * FROM a WHERE b =~ /'/; DROP MEASUREMENT a; SELECT 'x'",
            ),
            (
                DatabaseDriver::DynamoDb,
                "SELECT * FROM \"orders\"",
                "INSERT INTO \"orders\" VALUE {'id': 1}",
            ),
            (
                DatabaseDriver::Snowflake,
                "SELECT 'DROP' AS a FROM \"SET\"",
                "SELECT $$'$$; DROP TABLE t; SELECT $$'$$",
            ),
            (
                DatabaseDriver::BigQuery,
                "SELECT `set` FROM `sales`.`orders`",
                "SELECT '''a' '''; DROP TABLE t -- '",
            ),
            (
                DatabaseDriver::Databricks,
                "SELECT `set` FROM main.sales.orders",
                "SELECT '\\'; DROP TABLE t -- '",
            ),
            (
                DatabaseDriver::Oracle,
                "SELECT 'DROP' AS a FROM \"UPDATE\" -- all",
                "SELECT 1 FROM dual; DROP TABLE t",
            ),
            (
                DatabaseDriver::SapHana,
                "SELECT TOP 5 * FROM t",
                "UPSERT t VALUES (1)",
            ),
            (
                DatabaseDriver::DuckDb,
                "SUMMARIZE orders",
                "COPY orders TO 'a.csv'",
            ),
            (
                DatabaseDriver::Couchbase,
                "SELECT META(o).id FROM orders AS o",
                "DELETE FROM orders USE KEYS 'a'",
            ),
            (
                DatabaseDriver::SurrealDb,
                "SELECT * FROM person:tobie",
                "DELETE person:tobie",
            ),
            (DatabaseDriver::Etcd, "get a", "put a b"),
            (
                DatabaseDriver::Kafka,
                "SELECT * FROM \"orders\"",
                "INSERT INTO \"orders\" VALUES (1)",
            ),
            (DatabaseDriver::Valkey, "GET greeting", "SET greeting bye"),
        ] {
            let mut config = ConnectionConfig::default();
            config.label = "prod".into();
            config.driver = driver;
            config.read_only = true;
            let id = config.id;
            let store = cx.new(DatabaseStore::new);
            store.update(cx, |store, cx| {
                store.add_connected_for_test(config, Arc::new(CliMockProvider), cx);
            });
            let read = store
                .update(cx, |store, cx| {
                    store.execute_query(id, String::new(), reads.into(), cx)
                })
                .await;
            assert!(read.is_ok(), "{driver:?} reads: {:?}", read.err());
            let write = store
                .update(cx, |store, cx| {
                    store.execute_query(id, String::new(), writes.into(), cx)
                })
                .await;
            assert!(write.is_err(), "{driver:?} refuses: {writes}");
        }
    }

    #[gpui::test]
    async fn execute_query_blocks_writes_but_allows_reads_on_a_read_only_connection(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut config = ConnectionConfig::default();
        config.label = "prod".into();
        config.read_only = true;
        let id = config.id;
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(CliMockProvider), cx);
        });

        let write = store.update(cx, |store, cx| {
            store.execute_query(id, String::new(), "UPDATE users SET name = 'x'".into(), cx)
        });
        let error = write
            .await
            .expect_err("a write must be rejected on a read-only connection");
        assert!(
            error.to_string().contains("read-only"),
            "the error should explain why the write was blocked: {error}"
        );

        let read = store.update(cx, |store, cx| {
            store.execute_query(id, String::new(), "SELECT 1".into(), cx)
        });
        read.await
            .expect("reads must still run on a read-only connection");
    }

    #[gpui::test]
    async fn truncate_and_drop_table_are_blocked_on_a_read_only_connection(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut config = ConnectionConfig::default();
        config.read_only = true;
        let id = config.id;
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(CliMockProvider), cx);
        });

        let truncate = store.update(cx, |store, cx| {
            store.truncate_table(id, "shop".into(), "users".into(), cx)
        });
        assert!(
            truncate.await.is_err(),
            "Truncate Table must be blocked on a read-only connection"
        );

        let drop = store.update(cx, |store, cx| {
            store.drop_table(id, "shop".into(), "users".into(), cx)
        });
        assert!(
            drop.await.is_err(),
            "Drop Table must be blocked on a read-only connection"
        );
    }

    struct FailingProvider {
        error: String,
    }

    #[async_trait::async_trait]
    impl DbProvider for FailingProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            anyhow::bail!("{}", self.error)
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    #[gpui::test]
    async fn a_lost_connection_drops_its_provider_while_a_bad_statement_does_not(
        cx: &mut gpui::TestAppContext,
    ) {
        // A statement the server rejected travelled over a healthy socket, so
        // the connection must stay usable.
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(
                config,
                Arc::new(FailingProvider {
                    error: "You have an error in your SQL syntax near 'SELCT'".into(),
                }),
                cx,
            );
        });
        let query = store.update(cx, |store, cx| {
            store.execute_query(id, "shop".into(), "SELCT 1".into(), cx)
        });
        assert!(query.await.is_err());
        store.read_with(cx, |store, _| {
            let conn = store.connections.first().expect("connection present");
            assert!(
                conn.provider.is_some(),
                "a rejected statement must not throw the connection away"
            );
            assert!(matches!(conn.status, ConnectionStatus::Connected));
        });

        // A dead socket, however, leaves a handle that can never succeed again.
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(
                config,
                Arc::new(FailingProvider {
                    error: "Lost connection to MySQL server during query".into(),
                }),
                cx,
            );
        });
        let query = store.update(cx, |store, cx| {
            store.execute_query(id, "shop".into(), "SELECT 1".into(), cx)
        });
        assert!(query.await.is_err());
        store.read_with(cx, |store, _| {
            let conn = store.connections.first().expect("connection present");
            assert!(
                conn.provider.is_none(),
                "a lost connection must be dropped so the next call rebuilds it"
            );
            assert!(
                matches!(conn.status, ConnectionStatus::Error(_)),
                "the tree must stop claiming the connection is healthy, got {:?}",
                conn.status
            );
        });
    }

    struct BlockingSchemaProvider {
        release: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl DbProvider for BlockingSchemaProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            let release = self.release.lock().expect("poisoned").take();
            if let Some(release) = release {
                release.await.ok();
            }
            Ok(vec![DatabaseInfo {
                name: "shop".into(),
            }])
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    /// Disconnecting throws away what was read from the server, and nothing put
    /// it back: the reader saw an empty database and had to restart the editor,
    /// Marking a folder is a statement about everything it holds, so it has to
    /// reach the connections and the folders below it, and taking the mark off
    /// has to reach just as far.
    #[gpui::test]
    fn marking_a_folder_reaches_everything_under_it(cx: &mut gpui::TestAppContext) {
        let store = cx.new(DatabaseStore::new);
        let (outer, inner, near, deep, elsewhere) = store.update(cx, |store, cx| {
            let outer = store.add_folder("v1".into(), None, cx).expect("folder");
            let inner = store
                .add_folder("reports".into(), Some(outer), cx)
                .expect("nested folder");
            let other = store.add_folder("v2".into(), None, cx).expect("sibling");

            let mut placed = |folder: FolderId| {
                let mut config = ConnectionConfig::default();
                config.id = uuid::Uuid::new_v4();
                config.folder_id = Some(folder);
                let id = config.id;
                store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
                id
            };
            let near = placed(outer);
            let deep = placed(inner);
            let elsewhere = placed(other);
            (outer, inner, near, deep, elsewhere)
        });

        let marked = |store: &DatabaseStore| {
            (
                store.folders.iter().filter(|f| f.deprecated).count(),
                store
                    .connections
                    .iter()
                    .filter(|conn| conn.config.deprecated)
                    .map(|conn| conn.config.id)
                    .collect::<Vec<_>>(),
            )
        };

        store.update(cx, |store, cx| store.set_folder_deprecated(outer, true, cx));
        store.read_with(cx, |store, _| {
            let (folders, connections) = marked(store);
            assert_eq!(
                folders, 2,
                "the folder it was asked about and the one in it"
            );
            assert!(
                connections.contains(&near) && connections.contains(&deep),
                "a connection under the folder, however deep, is on its way out too"
            );
            assert!(
                !connections.contains(&elsewhere),
                "a connection in another folder has nothing to do with this one"
            );
            assert!(
                store
                    .folders
                    .iter()
                    .find(|folder| folder.id == inner)
                    .is_some_and(|folder| folder.deprecated),
                "the folder inside is marked, not only the one clicked"
            );
        });

        store.update(cx, |store, cx| {
            store.set_folder_deprecated(outer, false, cx)
        });
        store.read_with(cx, |store, _| {
            let (folders, connections) = marked(store);
            assert_eq!(
                folders, 0,
                "taking the mark off reaches as far as putting it on"
            );
            assert!(connections.is_empty(), "and so do the connections under it");
        });
    }

    /// Disconnecting throws away what was read from the server, and nothing put
    /// it back: the reader saw an empty database and had to restart the editor,
    /// because a restart was the only thing that read the snapshot off disk.
    #[gpui::test]
    async fn a_connection_that_is_reset_is_refilled_from_what_was_already_read(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(SchemaMockProvider), cx);
            store.schema_cache.insert(
                id,
                Arc::new(SchemaCache {
                    databases: vec![db_client::DatabaseInfo {
                        name: "shop".to_string(),
                    }],
                    tables: HashMap::default(),
                    views: HashMap::default(),
                    columns: HashMap::default(),
                    cached_at_unix_ms: None,
                }),
            );
            store.hydrate_schema_caches();
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store.connections.first().expect("connection present");
            assert_eq!(
                conn.databases.as_ref().map(Vec::len),
                Some(1),
                "the snapshot should have filled the connection to begin with"
            );
        });

        store.update(cx, |store, cx| store.disconnect(id, cx));
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store.connections.first().expect("connection present");
            let databases = conn
                .databases
                .as_ref()
                .map(|databases| {
                    databases
                        .iter()
                        .map(|database| database.name.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert_eq!(
                databases,
                vec!["shop".to_string()],
                "disconnecting emptied what had already been read, and only a \
                 restart would have put it back"
            );
        });
    }

    #[gpui::test]
    async fn disconnect_is_not_undone_by_a_schema_prefetch_that_was_still_running(
        cx: &mut gpui::TestAppContext,
    ) {
        let (release, blocked) = futures::channel::oneshot::channel();
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(
                config,
                Arc::new(BlockingSchemaProvider {
                    release: Mutex::new(Some(blocked)),
                }),
                cx,
            );
        });

        let prefetch = store.update(cx, |store, cx| store.prefetch_full_schema(id, cx));
        cx.run_until_parked();
        store.update(cx, |store, cx| store.disconnect(id, cx));

        release.send(()).expect("release the prefetch");
        prefetch.await.ok();
        cx.run_until_parked();

        store.read_with(cx, |store, _| {
            let conn = store.connections.first().expect("connection present");
            assert!(
                matches!(conn.status, ConnectionStatus::Disconnected),
                "a late prefetch must not revive a disconnected connection, got {:?}",
                conn.status
            );
            assert!(conn.provider.is_none());
            assert!(
                conn.databases.is_none(),
                "schema fetched for the closed connection must not be shown"
            );
            assert!(
                !store.prefetching_schema.contains(&id),
                "the prefetch guard must be cleared, or reconnecting can never load a schema again"
            );
        });
    }

    #[gpui::test]
    async fn a_late_failure_does_not_evict_a_connection_that_was_already_rebuilt(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config.clone(), Arc::new(DdlMockProvider), cx);
        });
        let stale_epoch = store
            .read_with(cx, |store, _| store.connection_epoch(id))
            .expect("connection present");

        // The user disconnects and reconnects, so the live provider now belongs
        // to a later incarnation than the call that is about to fail.
        store.update(cx, |store, cx| store.disconnect(id, cx));
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, Arc::new(DdlMockProvider), cx);
        });
        let fresh_epoch = store
            .read_with(cx, |store, _| store.connection_epoch(id))
            .expect("connection present");
        assert_ne!(stale_epoch, fresh_epoch);

        let evicted = store.update(cx, |store, cx| {
            store.note_operation_failure(
                id,
                stale_epoch,
                &anyhow::anyhow!("Lost connection to MySQL server during query"),
                cx,
            )
        });
        assert!(
            !evicted,
            "a failure from a previous incarnation must not touch the current connection"
        );
        store.read_with(cx, |store, _| {
            let conn = store
                .connections
                .iter()
                .find(|c| c.config.id == id)
                .expect("connection present");
            assert!(conn.provider.is_some());
            assert!(matches!(conn.status, ConnectionStatus::Connected));
        });

        // The same failure reported against the live incarnation does evict.
        let evicted = store.update(cx, |store, cx| {
            store.note_operation_failure(
                id,
                fresh_epoch,
                &anyhow::anyhow!("Lost connection to MySQL server during query"),
                cx,
            )
        });
        assert!(evicted);
    }

    fn a_running_statement(
        cx: &mut gpui::TestAppContext,
        provider: Arc<HangingProvider>,
    ) -> (
        Entity<DatabaseStore>,
        ConnectionId,
        Task<Result<db_client::schema::QueryResult>>,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider, cx);
        });
        let statement = store.update(cx, |store, cx| {
            store.execute_query(id, "shop".into(), "SELECT SLEEP(60)".into(), cx)
        });
        cx.run_until_parked();
        (store, id, statement)
    }

    #[gpui::test]
    async fn a_stop_asks_the_server_and_the_statement_answers_as_cancelled(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, false);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        assert_eq!(
            store
                .read_with(cx, |store, _| store.running_queries())
                .len(),
            1,
            "the statement is listed while it runs"
        );

        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        let error = statement
            .await
            .expect_err("a stopped statement is an error");
        assert!(crate::query_runs::is_cancelled(&error), "{error:#}");
        let report = report.await.expect("the report arrives");

        assert!(report.server_stopped && !report.session_ended && !report.rolled_back);
        assert_eq!(*provider.interrupts.lock().unwrap(), [Interrupt::Statement]);
        assert!(
            store
                .read_with(cx, |store, _| store.running_queries())
                .is_empty(),
            "a stopped statement is no longer listed"
        );
    }

    #[gpui::test]
    async fn the_transaction_a_stopped_statement_was_in_is_rolled_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, false);
        provider.hold_a_transaction();
        let (store, id, statement) = a_running_statement(cx, provider.clone());

        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        statement.await.expect_err("stopped");
        let report = report.await.expect("the report arrives");

        assert!(report.rolled_back, "{report:?}");
        assert_eq!(provider.rollbacks.load(Ordering::SeqCst), 1);
        assert!(provider.transaction_open_since().is_none());
        assert!(
            report
                .describe()
                .ends_with("The transaction was rolled back.")
        );
    }

    #[gpui::test]
    async fn nothing_is_rolled_back_where_no_transaction_is_held(cx: &mut gpui::TestAppContext) {
        let provider = HangingProvider::new(true, false);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        statement.await.expect_err("stopped");
        let report = report.await.expect("the report arrives");
        assert!(!report.rolled_back);
        assert_eq!(provider.rollbacks.load(Ordering::SeqCst), 0);
    }

    #[gpui::test]
    async fn a_server_that_ignores_the_request_is_asked_to_end_the_session(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, true);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        for _ in 0..(LOOKS_WHILE_THE_SERVER_IS_GIVEN_ITS_TIME + 5) {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(HOW_OFTEN_TO_LOOK_AT_THE_STATEMENTS);
        }
        statement.await.expect_err("stopped");
        let report = report.await.expect("the report arrives");

        assert!(report.server_stopped && report.session_ended, "{report:?}");
        assert_eq!(
            *provider.interrupts.lock().unwrap(),
            [Interrupt::Statement, Interrupt::Session]
        );
    }

    #[gpui::test]
    async fn a_server_that_cannot_be_asked_is_given_up_on(cx: &mut gpui::TestAppContext) {
        let provider = HangingProvider::new(false, false);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        let error = statement.await.expect_err("the caller stopped waiting");
        assert!(crate::query_runs::is_cancelled(&error), "{error:#}");
        let report = report.await.expect("the report arrives");

        assert!(!report.server_stopped, "nothing was asked of the server");
        assert!(provider.interrupts.lock().unwrap().is_empty());
        assert!(report.describe().starts_with("Stopped waiting."));
    }

    #[gpui::test]
    async fn a_stop_with_nothing_running_is_still_counted_for_a_script_between_statements(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.new(DatabaseStore::new);
        let config = ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, HangingProvider::new(true, false), cx);
        });
        assert_eq!(store.read_with(cx, |store, _| store.stop_requests(id)), 0);
        assert!(
            store
                .update(cx, |store, cx| store.stop_queries(id, cx))
                .is_none()
        );
        assert_eq!(store.read_with(cx, |store, _| store.stop_requests(id)), 1);
    }

    #[gpui::test]
    async fn a_second_stop_while_one_is_in_progress_is_the_same_stop(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, true);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let first = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        let second = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("the stop in progress");
        for _ in 0..(LOOKS_WHILE_THE_SERVER_IS_GIVEN_ITS_TIME + 5) {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(HOW_OFTEN_TO_LOOK_AT_THE_STATEMENTS);
        }
        statement.await.expect_err("stopped");
        assert_eq!(
            first.await.expect("the report arrives"),
            second.await.expect("the same report arrives")
        );
        assert_eq!(
            provider
                .interrupts
                .lock()
                .unwrap()
                .iter()
                .filter(|how| **how == Interrupt::Statement)
                .count(),
            1,
            "the server was asked once"
        );
    }

    #[gpui::test]
    async fn a_statement_that_finished_before_the_stop_arrived_is_not_called_cancelled(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, false);
        provider.finish_when_released();
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");

        statement
            .await
            .expect("its answer is shown: it was done before the stop reached it");
        let report = report.await.expect("the report arrives");

        assert_eq!(report.finished_first, 1, "{report:?}");
        assert!(report.describe().starts_with("Not stopped"));
    }

    #[gpui::test]
    async fn an_error_of_the_statements_own_is_not_hidden_by_a_stop(cx: &mut gpui::TestAppContext) {
        let provider = HangingProvider::new(true, false);
        provider.fail_when_released("deferred constraint violated");
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");

        let error = statement.await.expect_err("it failed");
        report.await.expect("the report arrives");

        assert!(!crate::query_runs::is_cancelled(&error), "{error:#}");
        assert!(format!("{error:#}").contains("deferred constraint violated"));
    }

    #[gpui::test]
    async fn a_transaction_another_console_opened_meanwhile_is_not_rolled_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = HangingProvider::new(true, false);
        provider.hold_a_transaction();
        provider.replace_the_transaction_when_stopped();
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        statement.await.expect_err("stopped");
        let report = report.await.expect("the report arrives");

        assert!(!report.rolled_back, "{report:?}");
        assert_eq!(provider.rollbacks.load(Ordering::SeqCst), 0);
    }

    #[gpui::test]
    async fn the_rollback_goes_to_the_provider_the_statement_ran_on(cx: &mut gpui::TestAppContext) {
        let old = HangingProvider::new(true, false);
        old.hold_a_transaction();
        let (store, id, statement) = a_running_statement(cx, old.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        // The connection is replaced while the server is given its time.
        let new = HangingProvider::new(true, false);
        new.hold_a_transaction();
        store.update(cx, |store, cx| {
            let config = store.connections()[0].config.clone();
            store.add_connected_for_test(config, new.clone(), cx);
        });
        statement.await.expect_err("stopped");
        let report = report.await.expect("the report arrives");

        assert!(report.rolled_back, "{report:?}");
        assert_eq!(old.rollbacks.load(Ordering::SeqCst), 1);
        assert_eq!(
            new.rollbacks.load(Ordering::SeqCst),
            0,
            "the transaction of the new connection is not the one that was stopped"
        );
        assert!(new.transaction_open_since().is_some());
    }

    #[gpui::test]
    async fn what_a_stop_leaves_behind_goes_with_the_connection(cx: &mut gpui::TestAppContext) {
        let provider = HangingProvider::new(true, false);
        let (store, id, statement) = a_running_statement(cx, provider.clone());
        let report = store
            .update(cx, |store, cx| store.stop_queries(id, cx))
            .expect("something was running");
        statement.await.expect_err("stopped");
        report.await.expect("the report arrives");
        assert!(
            store
                .read_with(cx, |store, _| store.last_stop(id))
                .is_some()
        );
        assert_eq!(store.read_with(cx, |store, _| store.stop_requests(id)), 1);

        store.update(cx, |store, cx| store.remove_connection(id, cx));

        assert!(
            store
                .read_with(cx, |store, _| store.last_stop(id))
                .is_none()
        );
        assert_eq!(store.read_with(cx, |store, _| store.stop_requests(id)), 0);
    }

    /// Numbers its answers about the foreign keys, and gives the first when it is let to.
    #[derive(Default)]
    struct KeysProvider {
        requests: AtomicUsize,
        gate: Mutex<Option<smol::channel::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl DbProvider for KeysProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
            let number = self.requests.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().expect("the lock is not poisoned").take();
            if let Some(gate) = gate {
                gate.recv().await.ok();
            }
            Ok(vec![ForeignKey {
                name: format!("answer {number}"),
                from_database: database.to_string(),
                from_table: "items".to_string(),
                to_database: database.to_string(),
                to_table: "orders".to_string(),
                columns: Vec::new(),
            }])
        }
        async fn execute_query(
            &self,
            _database: &str,
            _sql: &str,
        ) -> Result<db_client::schema::QueryResult> {
            Ok(db_client::schema::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    #[gpui::test]
    fn foreign_keys_read_before_a_change_of_the_schema_are_not_kept(cx: &mut gpui::TestAppContext) {
        let provider = Arc::new(KeysProvider::default());
        let (let_it_answer, gate) = smol::channel::bounded(1);
        *provider.gate.lock().expect("the lock is not poisoned") = Some(gate);
        let config = ConnectionConfig::default();
        let id = config.id;
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });
        let read = |cx: &mut gpui::TestAppContext| {
            let read = store.update(cx, |store, cx| {
                store.read_foreign_keys(id, "shop".to_string(), cx)
            });
            cx.run_until_parked();
            read
        };
        let requests = || provider.requests.load(Ordering::SeqCst);
        let answer = |read: ForeignKeysRead| {
            let keys = read.now_or_never().expect("it has ended");
            keys.expect("it has an answer")[0].name.clone()
        };

        let [first, second] = [read(cx), read(cx)];
        assert_eq!(requests(), 1, "both wait for one answer");
        store.update(cx, |store, cx| {
            store
                .execute_query(
                    id,
                    "shop".to_string(),
                    "ALTER TABLE items ADD a INT".to_string(),
                    cx,
                )
                .detach();
        });
        cx.run_until_parked();
        let third = read(cx);
        assert_eq!(requests(), 2, "the schema is another one now");

        let_it_answer.try_send(()).expect("the first request waits");
        cx.run_until_parked();
        assert_eq!(answer(first), "answer 0");
        assert_eq!(answer(second), "answer 0");
        assert_eq!(answer(third), "answer 1");
        let known = store.read_with(cx, |store, _| store.known_foreign_keys(id, "shop"));
        assert_eq!(known.expect("they are kept")[0].name, "answer 1");
        assert_eq!(answer(read(cx)), "answer 1");
        assert_eq!(requests(), 2);
    }
}
