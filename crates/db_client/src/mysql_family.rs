use std::collections::HashMap;

use anyhow::Result;
use sqlx::mysql::MySqlConnectOptions;

use crate::connection::DatabaseDriver;
use crate::interrupt::Interrupt;
use crate::read_only::{Language, check_console_statement, with_spaced_dashes};
use crate::schema::{ColumnInfo, ForeignKey, IndexInfo, TableInfo, TableKind};

/// The server that answers on a connection speaking MySQL's protocol. It is asked of
/// the server itself: a connection saved as MySQL may well lead to one of the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Server {
    MySql,
    MariaDb,
    TiDb,
    StarRocks,
    Doris,
    SingleStore,
}

/// Databases that hold the server's own bookkeeping.
const TIDB_INTERNAL_DATABASES: &[&str] = &["METRICS_SCHEMA"];
const STARROCKS_INTERNAL_DATABASES: &[&str] = &["_statistics_"];
const DORIS_INTERNAL_DATABASES: &[&str] = &["__internal_schema"];
const SINGLESTORE_INTERNAL_DATABASES: &[&str] = &["cluster", "memsql"];

/// What the interface takes for a column that the server fills by itself.
const EXTRA_GENERATED_KEY: &str = "auto_increment";

impl Server {
    pub(crate) fn of_driver(driver: DatabaseDriver) -> Self {
        match driver {
            DatabaseDriver::MariaDb => Self::MariaDb,
            DatabaseDriver::TiDb => Self::TiDb,
            DatabaseDriver::StarRocks => Self::StarRocks,
            DatabaseDriver::Doris => Self::Doris,
            DatabaseDriver::SingleStore => Self::SingleStore,
            _ => Self::MySql,
        }
    }

    pub(crate) fn driver(self) -> DatabaseDriver {
        match self {
            Self::MySql => DatabaseDriver::MySQL,
            Self::MariaDb => DatabaseDriver::MariaDb,
            Self::TiDb => DatabaseDriver::TiDb,
            Self::StarRocks => DatabaseDriver::StarRocks,
            Self::Doris => DatabaseDriver::Doris,
            Self::SingleStore => DatabaseDriver::SingleStore,
        }
    }

    /// Reads `VERSION()` and `@@version_comment`. `None` for MySQL and MariaDB, and for
    /// StarRocks, which names itself in neither.
    pub(crate) fn from_version(version: &str, comment: &str) -> Option<Self> {
        let said = format!("{version} {comment}").to_ascii_lowercase();
        if said.contains("tidb") {
            Some(Self::TiDb)
        } else if said.contains("starrocks") {
            Some(Self::StarRocks)
        } else if said.contains("doris") {
            Some(Self::Doris)
        } else if said.contains("singlestore") || said.contains("memsql") {
            Some(Self::SingleStore)
        } else {
            None
        }
    }

    /// Whether the comment may be that of StarRocks, which is its version and the hash
    /// of its build: `3.5.2-19a3f66`. MySQL and its forks have words there.
    pub(crate) fn may_be_a_build_of_starrocks(comment: &str) -> bool {
        let comment = comment.trim();
        comment.contains('-')
            && (comment.starts_with(|first: char| first.is_ascii_digit())
                || comment.starts_with("main-")
                || comment.starts_with("branch-"))
    }

    /// A question that only this server answers, for the ones that do not name
    /// themselves.
    pub(crate) fn telling_question(self) -> Option<&'static str> {
        match self {
            Self::StarRocks => Some("SELECT current_version()"),
            Self::SingleStore => Some("SELECT @@memsql_version"),
            Self::MySql | Self::MariaDb | Self::TiDb | Self::Doris => None,
        }
    }

    /// MySQL and MariaDB are asked with bound parameters and the queries written for
    /// them. The others take parameters for few statements or for none, and their
    /// catalogs differ, so they are asked in plain text.
    pub(crate) fn has_a_catalog_of_its_own(self) -> bool {
        !matches!(self, Self::MySql | Self::MariaDb)
    }

    /// Whether the server takes the settings the driver sends on connecting. The others
    /// refuse a `sql_mode` that is computed by a query, or have no such modes.
    pub(crate) fn takes_the_settings_of_mysql(self) -> bool {
        matches!(self, Self::MySql | Self::MariaDb | Self::TiDb)
    }

    pub(crate) fn session_settings(self, options: MySqlConnectOptions) -> MySqlConnectOptions {
        if self.takes_the_settings_of_mysql() {
            return options;
        }
        options
            .pipes_as_concat(false)
            .no_engine_substitution(false)
            .timezone(Option::<String>::None)
    }

    /// Whether a read-only transaction refuses writes. TiDB answers it with an error or
    /// lets the writes through, and the others know the words and do nothing.
    pub(crate) fn refuses_writes_when_asked(self) -> bool {
        matches!(self, Self::MySql | Self::MariaDb)
    }

    /// A request for a plan put into the server's own words, where the connection was
    /// saved as `saved` and the interface asked the way that database is asked.
    pub(crate) fn translated_explain(self, saved: DatabaseDriver, sql: &str) -> Option<String> {
        if saved == self.driver() || !self.has_a_catalog_of_its_own() {
            return None;
        }
        let sql = sql.trim_start();
        let behind = |prefix: &str| {
            let (start, rest) = sql.split_at_checked(prefix.len())?;
            start.eq_ignore_ascii_case(prefix).then_some(rest)
        };
        if let Some(query) = behind("EXPLAIN FORMAT=TREE ") {
            self.driver().explain_query(query)
        } else if let Some(query) = behind("EXPLAIN FORMAT=JSON ") {
            self.driver().native_explain_query(query)
        } else if let Some(query) =
            behind("ANALYZE FORMAT=JSON ").or_else(|| behind("EXPLAIN ANALYZE "))
        {
            self.driver().explain_analyze_query(query)
        } else {
            None
        }
    }

    /// Refuses what is not a read, for the servers that do not do it themselves.
    pub(crate) fn check_reads_only(self, sql: &str) -> Result<()> {
        check_console_statement(sql, Language::MySql)?;
        if self.opens_a_comment_with_any_two_dashes() {
            check_console_statement(&with_spaced_dashes(sql), Language::MySql)?;
        }
        Ok(())
    }

    fn opens_a_comment_with_any_two_dashes(self) -> bool {
        self.has_catalogs()
    }

    /// StarRocks and Doris take a few kinds of loads between `BEGIN` and `COMMIT`; reads,
    /// most updates and DDL fail there or do not see what was written.
    pub(crate) fn holds_transactions(self) -> bool {
        !self.has_catalogs()
    }

    /// Why a statement cannot run, if it opens a transaction that cannot be held.
    pub(crate) fn check_no_transaction(self, opens_one: bool, words: &str) -> Result<()> {
        let first = words.split([' ', ';']).next().unwrap_or_default();
        anyhow::ensure!(
            self.holds_transactions()
                || !(opens_one || first == "BEGIN" || words.starts_with("START TRANSACTION")),
            "{} has transactions for a few kinds of loads only, so the console does not open one: \
             run the statements by themselves, each is applied at once.",
            self.driver()
        );
        Ok(())
    }

    /// Catalogs stand above the databases, and one of them holds the server's own.
    pub(crate) fn has_catalogs(self) -> bool {
        self.internal_catalog().is_some()
    }

    pub(crate) fn internal_catalog(self) -> Option<&'static str> {
        match self {
            Self::StarRocks => Some("default_catalog"),
            Self::Doris => Some("internal"),
            Self::MySql | Self::MariaDb | Self::TiDb | Self::SingleStore => None,
        }
    }

    pub(crate) fn hides_database(self, name: &str) -> bool {
        let hidden: &[&str] = match self {
            Self::MySql | Self::MariaDb => &[],
            Self::TiDb => TIDB_INTERNAL_DATABASES,
            Self::StarRocks => STARROCKS_INTERNAL_DATABASES,
            Self::Doris => DORIS_INTERNAL_DATABASES,
            Self::SingleStore => SINGLESTORE_INTERNAL_DATABASES,
        };
        hidden
            .iter()
            .any(|internal| internal.eq_ignore_ascii_case(name))
    }

    /// The external catalog of a database the tree calls `catalog.database`, and the
    /// name of the database in it. Neither may have a dot in it.
    pub(crate) fn split_database(self, database: &str) -> (Option<&str>, &str) {
        match database.split_once('.') {
            Some((catalog, database)) if self.has_catalogs() => {
                let is_external = self.internal_catalog() != Some(catalog);
                (is_external.then_some(catalog), database)
            }
            _ => (None, database),
        }
    }

    /// The database as a statement names it. With its catalog always: without one it
    /// would be looked for in the catalog the session was last switched to.
    pub(crate) fn quoted_database(self, database: &str) -> String {
        let driver = self.driver();
        let (external, name) = self.split_database(database);
        match external.or(self.internal_catalog()) {
            Some(catalog) => format!(
                "{}.{}",
                driver.quote_identifier(catalog),
                driver.quote_identifier(name)
            ),
            None => driver.quote_identifier(name),
        }
    }

    pub(crate) fn quoted_table(self, database: &str, table: &str) -> String {
        format!(
            "{}.{}",
            self.quoted_database(database),
            self.driver().quote_identifier(table)
        )
    }

    /// `query` with `{catalog}` turned into the server's `information_schema` and each
    /// `?` into the next of `values`.
    pub(crate) fn catalog_query(self, query: &str, values: &[&str]) -> String {
        let schema = match self.internal_catalog() {
            Some(catalog) => format!("{catalog}.information_schema"),
            None => "information_schema".to_string(),
        };
        let query = query.replace("{catalog}", &schema);
        let mut parts = query.split('?');
        let mut filled = parts.next().unwrap_or_default().to_string();
        let mut values = values.iter();
        for part in parts {
            match values.next() {
                Some(value) => filled.push_str(&self.driver().quote_string(value)),
                None => filled.push('?'),
            }
            filled.push_str(part);
        }
        filled
    }

    /// The statements that print a table, a view or a materialized view, the likeliest
    /// first: which of them it is, the tree does not say.
    pub(crate) fn ddl_queries(self, database: &str, table: &str) -> Vec<String> {
        let name = self.quoted_table(database, table);
        let kinds: &[&str] = match self {
            Self::MySql | Self::MariaDb | Self::TiDb => &["TABLE"],
            Self::SingleStore => &["TABLE", "VIEW"],
            Self::StarRocks | Self::Doris => &["TABLE", "MATERIALIZED VIEW", "VIEW"],
        };
        kinds
            .iter()
            .map(|kind| format!("SHOW CREATE {kind} {name}"))
            .collect()
    }

    pub(crate) fn rename_table_sql(self, database: &str, from: &str, to: &str) -> String {
        let driver = self.driver();
        let table = self.quoted_table(database, from);
        match self {
            Self::MySql | Self::MariaDb | Self::TiDb => {
                format!(
                    "RENAME TABLE {table} TO {}",
                    self.quoted_table(database, to)
                )
            }
            Self::StarRocks | Self::Doris => {
                format!("ALTER TABLE {table} RENAME {}", driver.quote_identifier(to))
            }
            Self::SingleStore => {
                format!(
                    "ALTER TABLE {table} RENAME TO {}",
                    driver.quote_identifier(to)
                )
            }
        }
    }

    /// Lists what the server is running. TiDB's own list has the sessions of one of its
    /// servers only, and behind a balancer the next connection may be to another.
    /// SingleStore is asked for the aggregator the statement runs on.
    pub(crate) fn process_list_queries(self, elsewhere: Option<&str>) -> Vec<String> {
        const PROCESS_LIST: &str = "SHOW FULL PROCESSLIST";
        match (self, elsewhere) {
            (Self::TiDb, _) => vec![
                "-- name: ListRunningStatements :many\n\
                 SELECT ID AS Id, COMMAND AS Command, INFO AS Info \
                 FROM information_schema.cluster_processlist"
                    .to_string(),
                PROCESS_LIST.to_string(),
            ],
            (Self::SingleStore, Some(node)) => vec![format!(
                "-- name: ListRunningStatements :many\n\
                 SELECT ID AS Id, COMMAND AS Command, INFO AS Info \
                 FROM information_schema.mv_processlist WHERE NODE_ID = {node}"
            )],
            (Self::SingleStore, None) => vec![
                "-- name: ListRunningStatements :many\n\
                 SELECT ID AS Id, COMMAND AS Command, INFO AS Info \
                 FROM information_schema.processlist"
                    .to_string(),
                PROCESS_LIST.to_string(),
            ],
            _ => vec![PROCESS_LIST.to_string()],
        }
    }

    /// The requests that stop `thread`, the next one for when the server refuses the one
    /// before it.
    pub(crate) fn stop_requests(
        self,
        thread: &RunningThread,
        elsewhere: Option<&str>,
        how: Interrupt,
    ) -> Vec<String> {
        let id = &thread.id;
        match (self, how) {
            (Self::MySql | Self::MariaDb, Interrupt::Statement) => vec![format!("KILL QUERY {id}")],
            (Self::MySql | Self::MariaDb, Interrupt::Session) => vec![format!("KILL {id}")],
            // Without the word TiDB may take the number for one of another of its servers
            // and do nothing, by how it is set up.
            (Self::TiDb, Interrupt::Statement) => vec![format!("KILL TIDB QUERY {id}")],
            (Self::TiDb, Interrupt::Session) => vec![format!("KILL TIDB {id}")],
            // A query is known to every frontend by its own id, a connection to one only.
            (Self::StarRocks | Self::Doris, Interrupt::Statement) => thread
                .query_id
                .iter()
                .map(|query_id| format!("KILL QUERY {}", self.driver().quote_string(query_id)))
                .chain([format!("KILL QUERY {id}")])
                .collect(),
            (Self::StarRocks | Self::Doris, Interrupt::Session) => {
                vec![format!("KILL CONNECTION {id}")]
            }
            (Self::SingleStore, _) => {
                let what = match how {
                    Interrupt::Statement => "QUERY",
                    Interrupt::Session => "CONNECTION",
                };
                let node = elsewhere.map(|node| format!(" {node}")).unwrap_or_default();
                vec![format!("KILL {what} {id}{node}")]
            }
        }
    }

    /// Makes the key of a table one that the interface can find a row by.
    ///
    /// Doris calls the columns of a unique key `UNI`, all of them, where MySQL means a
    /// column that is unique by itself. The keys of its other models, and the unique key
    /// of StarRocks, find no single row that could be updated, so they stay as they are.
    pub(crate) fn settle_the_key(self, columns: &mut [ColumnInfo]) {
        let has = |key: &str| {
            columns
                .iter()
                .any(|column| column.column_key.as_deref() == Some(key))
        };
        if self != Self::Doris || has("PRI") || has("MUL") {
            return;
        }
        for column in columns {
            if column.column_key.as_deref() == Some("UNI") {
                column.column_key = Some("PRI".to_string());
            }
        }
    }
}

/// Which session of SingleStore a connection is: the aggregator it is on, and its number
/// there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerSession {
    pub(crate) node: String,
    pub(crate) id: String,
}

/// One line of the server's list of what it is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningThread {
    pub(crate) id: String,
    query_id: Option<String>,
    is_idle: bool,
    text: String,
}

impl RunningThread {
    /// By the names of the columns: their number and order differ between servers and
    /// between versions of one.
    pub(crate) fn read(row: &NamedRow) -> Option<Self> {
        Some(Self {
            id: row.get("id")?.to_string(),
            query_id: row
                .get("queryid")
                .filter(|query_id| !query_id.is_empty())
                .map(str::to_string),
            // The last statement of an idle session stays in the list of Doris.
            is_idle: row
                .get("command")
                .is_some_and(|command| command.eq_ignore_ascii_case("sleep")),
            text: row.get("info").unwrap_or_default().to_string(),
        })
    }

    /// Whether it runs the statement marked with `tag`. A server may leave comments out
    /// of its list, so a session known by its number counts too.
    pub(crate) fn runs(&self, tag: &str, session: Option<&ServerSession>) -> bool {
        !self.is_idle
            && (self.text.contains(tag) || session.is_some_and(|session| session.id == self.id))
    }
}

/// A row whose cells are found by name, whichever way the server spells it: `Query Id`,
/// `QueryId`, `QUERY_ID`.
#[derive(Debug, Clone, Default)]
pub(crate) struct NamedRow {
    cells: HashMap<String, Option<String>>,
}

impl NamedRow {
    pub(crate) fn new(cells: impl IntoIterator<Item = (String, Option<String>)>) -> Self {
        Self {
            cells: cells
                .into_iter()
                .map(|(name, cell)| (plain_name(&name), cell))
                .collect(),
        }
    }

    /// `name` is in lower case and has letters only.
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.cells.get(name)?.as_deref()
    }

    fn text(&self, name: &str) -> String {
        self.get(name).unwrap_or_default().to_string()
    }
}

fn plain_name(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

pub(crate) const TABLES_QUERY: &str = "-- name: ListTables :many\n\
     SELECT TABLE_NAME, TABLE_TYPE FROM {catalog}.tables \
     WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME";

/// The columns of every table of a database.
pub(crate) const COLUMNS_QUERY: &str = "-- name: DescribeDatabase :many\n\
     SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT, EXTRA \
     FROM {catalog}.columns WHERE TABLE_SCHEMA = ? \
     ORDER BY TABLE_NAME, ORDINAL_POSITION";

pub(crate) const TABLE_COLUMNS_QUERY: &str = "-- name: DescribeTable :many\n\
     SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT, EXTRA \
     FROM {catalog}.columns WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
     ORDER BY ORDINAL_POSITION";

/// `EXTRA` says nothing of `AUTO_RANDOM`, and TiDB refuses a value written into such a
/// column.
pub(crate) const TIDB_AUTO_RANDOM_QUERY: &str = "-- name: ListAutoRandomTables :many\n\
     SELECT TABLE_NAME FROM information_schema.tables \
     WHERE TABLE_SCHEMA = ? AND TIDB_ROW_ID_SHARDING_INFO LIKE 'PK_AUTO_RANDOM_BITS%'";

pub(crate) const TIDB_INDEXES_QUERY: &str = "-- name: ListIndexes :many\n\
     SELECT KEY_NAME, COLUMN_NAME, EXPRESSION, NON_UNIQUE, CLUSTERED \
     FROM information_schema.tidb_indexes WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
     ORDER BY KEY_NAME, SEQ_IN_INDEX";

pub(crate) const INDEXES_QUERY: &str = "-- name: ListIndexes :many\n\
     SELECT INDEX_NAME AS KEY_NAME, COLUMN_NAME, NON_UNIQUE, INDEX_TYPE \
     FROM {catalog}.statistics WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
     ORDER BY INDEX_NAME, SEQ_IN_INDEX";

pub(crate) const TIDB_CHECKS_QUERY: &str = "-- name: ListCheckConstraints :many\n\
     SELECT CONSTRAINT_NAME, CHECK_CLAUSE FROM information_schema.tidb_check_constraints \
     WHERE CONSTRAINT_SCHEMA = ? AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME";

pub(crate) const TIDB_FOREIGN_KEYS_QUERY: &str = "-- name: ListForeignKeys :many\n\
     SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
     FROM information_schema.key_column_usage \
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL \
     ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION";

/// The foreign keys of a database, with a line for every column.
///
/// The keys that other databases have to this one are looked for only where that costs
/// nothing. MySQL before 8 and MariaDB open the files of every table on the server to
/// answer it, while the connection is kept from the reader's own queries; they take the
/// words after `!80000` for a comment.
pub(crate) const KEYS_BETWEEN_TABLES_QUERY: &str = "-- name: ListKeysBetweenTables :many\n\
     SELECT CONSTRAINT_NAME, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, \
     REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
     FROM information_schema.KEY_COLUMN_USAGE \
     WHERE ? IN (TABLE_SCHEMA /*!80000 , REFERENCED_TABLE_SCHEMA */) \
     AND REFERENCED_TABLE_NAME IS NOT NULL \
     ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION";

pub(crate) const TIDB_KEYS_BETWEEN_TABLES_QUERY: &str = "-- name: ListKeysBetweenTables :many\n\
     SELECT CONSTRAINT_NAME, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, \
     REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
     FROM information_schema.key_column_usage \
     WHERE ? IN (TABLE_SCHEMA, REFERENCED_TABLE_SCHEMA) AND REFERENCED_TABLE_NAME IS NOT NULL \
     ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION";

pub(crate) fn key_between_tables(row: &NamedRow) -> Option<ForeignKey> {
    Some(ForeignKey {
        name: row.text("constraintname"),
        from_database: row.get("tableschema")?.to_string(),
        from_table: row.get("tablename")?.to_string(),
        to_database: row.get("referencedtableschema")?.to_string(),
        to_table: row.get("referencedtablename")?.to_string(),
        columns: vec![(
            row.get("columnname")?.to_string(),
            row.get("referencedcolumnname")?.to_string(),
        )],
    })
}

pub(crate) const TIDB_SEQUENCES_QUERY: &str = "-- name: ListSequences :many\n\
     SELECT SEQUENCE_NAME, INCREMENT FROM information_schema.sequences \
     WHERE SEQUENCE_SCHEMA = ? ORDER BY SEQUENCE_NAME";

pub(crate) const TIDB_TIFLASH_QUERY: &str = "-- name: GetTiFlashReplica :one\n\
     SELECT REPLICA_COUNT, LOCATION_LABELS FROM information_schema.tiflash_replica \
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REPLICA_COUNT > 0";

pub(crate) const ROUTINES_QUERY: &str = "-- name: ListProcedures :many\n\
     SELECT ROUTINE_NAME, ROUTINE_TYPE, ROUTINE_DEFINITION FROM {catalog}.routines \
     WHERE ROUTINE_SCHEMA = ? ORDER BY ROUTINE_TYPE, ROUTINE_NAME";

/// Reads a line of `information_schema.tables`, or of `SHOW FULL TABLES`, whose first
/// column is named after the database.
pub(crate) fn table_from_row(name: Option<&str>, table_type: Option<&str>) -> Option<TableInfo> {
    let table_type = table_type.unwrap_or_default();
    if table_type.eq_ignore_ascii_case("SEQUENCE") {
        return None;
    }
    Some(TableInfo {
        name: name?.to_string(),
        kind: if table_type.to_ascii_uppercase().ends_with("VIEW")
            && !table_type.eq_ignore_ascii_case("SYSTEM VIEW")
        {
            TableKind::View
        } else {
            TableKind::Table
        },
    })
}

pub(crate) fn column_from_catalog(row: &NamedRow) -> ColumnInfo {
    ColumnInfo {
        name: row.text("columnname"),
        data_type: row.text("columntype"),
        is_nullable: is_yes(row.get("isnullable")),
        column_key: row
            .get("columnkey")
            .filter(|key| !key.is_empty())
            .map(str::to_string),
        default_value: row.get("columndefault").map(str::to_string),
        extra: row.text("extra"),
    }
}

/// Reads a line of `SHOW FULL COLUMNS`, for the tables of external catalogs. What it says
/// of their keys differs from one kind of catalog to the next and finds no row.
pub(crate) fn column_from_show(row: &NamedRow) -> Option<ColumnInfo> {
    Some(ColumnInfo {
        name: row.get("field")?.to_string(),
        data_type: row.text("type"),
        is_nullable: is_yes(row.get("null")),
        column_key: None,
        default_value: row.get("default").map(str::to_string),
        extra: row.text("extra"),
    })
}

fn is_yes(text: Option<&str>) -> bool {
    text.is_some_and(|text| text.eq_ignore_ascii_case("yes") || text.eq_ignore_ascii_case("true"))
}

/// Marks the first column of the primary key, the one that `AUTO_RANDOM` can be on.
pub(crate) fn mark_the_random_key(columns: &mut [ColumnInfo]) {
    if let Some(column) = columns
        .iter_mut()
        .find(|column| column.column_key.as_deref() == Some("PRI"))
    {
        column.extra = EXTRA_GENERATED_KEY.to_string();
    }
}

/// Gathers lines of an index list, one per column and in their order. Doris writes all
/// the columns of an index on one line.
pub(crate) fn indexes_from_rows(server: Server, rows: &[NamedRow]) -> Vec<IndexInfo> {
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for row in rows {
        let Some(name) = row.get("keyname") else {
            continue;
        };
        let column = row
            .get("columnname")
            .filter(|column| !column.is_empty())
            .or(row.get("expression"))
            .unwrap_or_default();
        let columns: Vec<String> = if server.has_catalogs() {
            column
                .split(',')
                .map(|column| column.trim().trim_matches('`').to_string())
                .filter(|column| !column.is_empty())
                .collect()
        } else {
            vec![column.to_string()]
        };
        if let Some(index) = indexes.iter_mut().find(|index| index.name == name) {
            index.columns.extend(columns);
            continue;
        }
        let index_type = if name == "__SHARDKEY" {
            "SHARD KEY".to_string()
        } else if is_yes(row.get("clustered")) {
            "BTREE, CLUSTERED".to_string()
        } else if server == Server::TiDb {
            "BTREE".to_string()
        } else {
            row.text("indextype")
        };
        indexes.push(IndexInfo {
            name: name.to_string(),
            columns,
            unique: row.get("nonunique") == Some("0"),
            index_type,
        });
    }
    indexes
}

/// The key a table of StarRocks or Doris is sorted by, which is no index to the server
/// and yet says what the table does with rows that share it.
pub(crate) fn key_of_the_model(columns: &[ColumnInfo]) -> Option<IndexInfo> {
    let (key, name, unique) = [
        ("PRI", "PRIMARY KEY", true),
        ("UNI", "UNIQUE KEY", true),
        ("AGG", "AGGREGATE KEY", true),
        ("DUP", "DUPLICATE KEY", false),
    ]
    .into_iter()
    .find(|(key, _, _)| {
        columns
            .iter()
            .any(|column| column.column_key.as_deref() == Some(key))
    })?;
    Some(IndexInfo {
        name: name.to_string(),
        columns: columns
            .iter()
            .filter(|column| column.column_key.as_deref() == Some(key))
            .map(|column| column.name.clone())
            .collect(),
        unique,
        index_type: name.to_string(),
    })
}

/// What `SHOW CREATE TABLE` of TiDB leaves out: the copies kept in columns.
pub(crate) fn tiflash_statement(table: &str, replica: &NamedRow) -> Option<String> {
    let count = replica.get("replicacount")?;
    let labels: Vec<String> = replica
        .get("locationlabels")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(|label| DatabaseDriver::TiDb.quote_string(label))
        .collect();
    let labels = if labels.is_empty() {
        String::new()
    } else {
        format!(" LOCATION LABELS {}", labels.join(", "))
    };
    Some(format!(
        "ALTER TABLE {table} SET TIFLASH REPLICA {count}{labels};"
    ))
}

/// Reads `'name'@'host'`, the way StarRocks and Doris list their users.
pub(crate) fn split_user(identity: &str) -> (String, String) {
    let unquoted = |text: &str| text.trim().trim_matches(['\'', '`']).to_string();
    match identity.rsplit_once('@') {
        Some((name, host)) => (unquoted(name), unquoted(host)),
        None => (unquoted(identity), String::new()),
    }
}

/// The privileges of a line of Doris's `SHOW ALL GRANTS`, which has a column for each
/// kind of object.
pub(crate) fn doris_grants(row: &NamedRow) -> Vec<String> {
    [
        ("roles", "Roles"),
        ("globalprivs", "Global"),
        ("catalogprivs", "Catalogs"),
        ("databaseprivs", "Databases"),
        ("tableprivs", "Tables"),
        ("colprivs", "Columns"),
        ("resourceprivs", "Resources"),
        ("workloadgroupprivs", "Workload groups"),
    ]
    .into_iter()
    .filter_map(|(column, title)| {
        let privileges = row.get(column)?.trim();
        (!privileges.is_empty() && !privileges.eq_ignore_ascii_case("null"))
            .then(|| format!("{title}: {privileges}"))
    })
    .collect()
}

/// Whether `words`, a statement in upper case, runs another one and gathers how it went.
/// The profile itself is asked for afterwards, and `PROFILE PIPELINE` has its own.
pub(crate) fn profiles_a_statement(words: &str) -> bool {
    let mut words = words.split([' ', '(']).filter(|word| !word.is_empty());
    words.next() == Some("PROFILE")
        && words.next().is_some_and(|word| {
            matches!(
                word,
                "SELECT" | "WITH" | "INSERT" | "REPLACE" | "UPDATE" | "DELETE"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Server; 6] = [
        Server::MySql,
        Server::MariaDb,
        Server::TiDb,
        Server::StarRocks,
        Server::Doris,
        Server::SingleStore,
    ];

    fn row(cells: &[(&str, Option<&str>)]) -> NamedRow {
        NamedRow::new(
            cells
                .iter()
                .map(|(name, cell)| (name.to_string(), cell.map(str::to_string))),
        )
    }

    fn column(name: &str, key: Option<&str>) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: "int".to_string(),
            is_nullable: false,
            column_key: key.map(str::to_string),
            default_value: None,
            extra: String::new(),
        }
    }

    #[test]
    fn keys_are_read_for_a_whole_database_with_their_columns_in_pairs() {
        assert_eq!(
            Server::TiDb.catalog_query(TIDB_KEYS_BETWEEN_TABLES_QUERY, &["it's"]),
            "-- name: ListKeysBetweenTables :many\n\
             SELECT CONSTRAINT_NAME, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, \
             REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
             FROM information_schema.key_column_usage \
             WHERE 'it''s' IN (TABLE_SCHEMA, REFERENCED_TABLE_SCHEMA) \
             AND REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION"
        );
        assert_eq!(KEYS_BETWEEN_TABLES_QUERY.matches('?').count(), 1);
        assert!(
            KEYS_BETWEEN_TABLES_QUERY
                .contains("? IN (TABLE_SCHEMA /*!80000 , REFERENCED_TABLE_SCHEMA */)")
        );

        let line = |column: &str, referenced: &str| {
            row(&[
                ("CONSTRAINT_NAME", Some("of_order")),
                ("TABLE_SCHEMA", Some("shop")),
                ("TABLE_NAME", Some("items")),
                ("COLUMN_NAME", Some(column)),
                ("REFERENCED_TABLE_SCHEMA", Some("sales")),
                ("REFERENCED_TABLE_NAME", Some("orders")),
                ("REFERENCED_COLUMN_NAME", Some(referenced)),
            ])
        };
        let keys = ForeignKey::from_lines(
            [line("order_id", "id"), line("region", "area")]
                .iter()
                .filter_map(key_between_tables),
        );
        assert_eq!(
            keys,
            [ForeignKey {
                name: "of_order".to_string(),
                from_database: "shop".to_string(),
                from_table: "items".to_string(),
                to_database: "sales".to_string(),
                to_table: "orders".to_string(),
                columns: vec![
                    ("order_id".to_string(), "id".to_string()),
                    ("region".to_string(), "area".to_string()),
                ],
            }]
        );
    }

    #[test]
    fn a_server_is_known_by_what_it_says_of_itself() {
        for (version, comment, expected) in [
            (
                "8.0.11-TiDB-v8.5.0",
                "TiDB Server (Apache License 2.0) Community Edition, MySQL 8.0 compatible",
                Some(Server::TiDb),
            ),
            (
                "5.7.99",
                "Doris version doris-3.0.3-rc03-43f06a5e262",
                Some(Server::Doris),
            ),
            (
                "5.7.32",
                "SingleStoreDB source distribution (compatible; MySQL Enterprise & MySQL Commercial)",
                Some(Server::SingleStore),
            ),
            ("8.0.33", "3.5.2-19a3f66", None),
            ("8.4.3", "MySQL Community Server - GPL", None),
            (
                "11.4.2-MariaDB-ubu2404",
                "mariadb.org binary distribution",
                None,
            ),
        ] {
            assert_eq!(
                Server::from_version(version, comment),
                expected,
                "{comment}"
            );
        }
        assert!(Server::may_be_a_build_of_starrocks("3.5.2-19a3f66"));
        assert!(Server::may_be_a_build_of_starrocks("main-19a3f66"));
        assert!(!Server::may_be_a_build_of_starrocks(
            "MySQL Community Server - GPL"
        ));
        assert!(!Server::may_be_a_build_of_starrocks("(Ubuntu)"));
    }

    #[test]
    fn every_server_answers_for_the_driver_it_came_from() {
        for server in ALL {
            assert_eq!(Server::of_driver(server.driver()), server);
        }
    }

    #[test]
    fn a_database_is_named_with_its_catalog_where_there_are_any() {
        assert_eq!(Server::MySql.quoted_database("shop"), "`shop`");
        assert_eq!(Server::TiDb.quoted_database("a.b"), "`a.b`");
        assert_eq!(
            Server::StarRocks.quoted_database("shop"),
            "`default_catalog`.`shop`"
        );
        assert_eq!(Server::Doris.quoted_database("lake.shop"), "`lake`.`shop`");
        assert_eq!(
            Server::Doris.quoted_table("shop", "a`b"),
            "`internal`.`shop`.`a``b`"
        );
        assert_eq!(
            Server::Doris.split_database("internal.shop"),
            (None, "shop")
        );
        assert_eq!(
            Server::StarRocks.split_database("lake.shop"),
            (Some("lake"), "shop")
        );
    }

    #[test]
    fn values_are_written_into_a_catalog_query_as_text() {
        assert_eq!(
            Server::StarRocks.catalog_query(
                "SELECT 1 FROM {catalog}.t WHERE a = ? AND b = ?",
                &["it's", "\\"]
            ),
            "SELECT 1 FROM default_catalog.information_schema.t WHERE a = 'it''s' AND b = '\\\\'"
        );
        assert_eq!(
            Server::SingleStore.catalog_query("{catalog}.t = ?", &["what?"]),
            "information_schema.t = 'what?'"
        );
        // The backslash is a setting of the session in TiDB.
        assert_eq!(
            Server::TiDb.catalog_query("a = ?", &["\\"]),
            "a = _utf8mb4 X'5C'"
        );
    }

    #[test]
    fn a_statement_is_stopped_the_way_each_server_takes_it() {
        let mut thread = RunningThread {
            id: "7".to_string(),
            query_id: Some("ab-cd".to_string()),
            is_idle: false,
            text: String::new(),
        };
        let stop =
            |server: Server, thread: &RunningThread, how| server.stop_requests(thread, None, how);
        assert_eq!(
            stop(Server::MySql, &thread, Interrupt::Statement),
            ["KILL QUERY 7"]
        );
        assert_eq!(
            stop(Server::MariaDb, &thread, Interrupt::Session),
            ["KILL 7"]
        );
        assert_eq!(
            stop(Server::TiDb, &thread, Interrupt::Statement),
            ["KILL TIDB QUERY 7"]
        );
        assert_eq!(
            stop(Server::TiDb, &thread, Interrupt::Session),
            ["KILL TIDB 7"]
        );
        assert_eq!(
            stop(Server::StarRocks, &thread, Interrupt::Statement),
            ["KILL QUERY 'ab-cd'", "KILL QUERY 7"]
        );
        assert_eq!(
            stop(Server::Doris, &thread, Interrupt::Session),
            ["KILL CONNECTION 7"]
        );
        assert_eq!(
            Server::SingleStore.stop_requests(&thread, Some("2"), Interrupt::Statement),
            ["KILL QUERY 7 2"]
        );
        thread.query_id = None;
        assert_eq!(
            stop(Server::Doris, &thread, Interrupt::Statement),
            ["KILL QUERY 7"]
        );
    }

    #[test]
    fn a_running_statement_is_found_whatever_the_list_looks_like() {
        let tag = "zed-run-a-1";
        let mysql = RunningThread::read(&row(&[
            ("Id", Some("5")),
            ("Command", Some("Query")),
            ("Info", Some("/* zed-run-a-1 */ SELECT 1")),
        ]))
        .expect("a thread");
        assert!(mysql.runs(tag, None));
        assert!(!mysql.runs("zed-run-a-2", None));

        let finished = RunningThread::read(&row(&[
            ("CurrentConnected", Some("No")),
            ("Id", Some("5")),
            ("Command", Some("Sleep")),
            ("QueryId", Some("ab-cd")),
            ("Info", Some("/* zed-run-a-1 */ SELECT 1")),
        ]))
        .expect("a thread");
        assert!(!finished.runs(tag, None), "Doris keeps the last statement");
        assert_eq!(finished.query_id.as_deref(), Some("ab-cd"));

        let session = ServerSession {
            node: "1".to_string(),
            id: "5".to_string(),
        };
        let bare = RunningThread::read(&row(&[("ID", Some("5")), ("INFO", Some("SELECT 1"))]))
            .expect("a thread");
        assert!(!bare.runs(tag, None));
        assert!(bare.runs(tag, Some(&session)));
        assert_eq!(RunningThread::read(&row(&[("Info", None)])), None);
    }

    #[test]
    fn only_a_key_that_finds_one_row_to_update_is_a_primary_one() {
        let keys = |server: Server, keys: &[Option<&str>]| -> Vec<Option<String>> {
            let mut columns: Vec<ColumnInfo> = keys.iter().map(|key| column("a", *key)).collect();
            server.settle_the_key(&mut columns);
            columns
                .into_iter()
                .map(|column| column.column_key)
                .collect()
        };
        let pri = Some("PRI".to_string());
        assert_eq!(
            keys(Server::Doris, &[Some("UNI"), Some("UNI"), None]),
            [pri.clone(), pri.clone(), None]
        );
        assert_eq!(
            keys(Server::Doris, &[Some("PRI"), Some("UNI")]),
            [pri, Some("UNI".to_string())]
        );
        assert_eq!(
            keys(Server::Doris, &[Some("DUP")]),
            [Some("DUP".to_string())]
        );
        for server in [Server::StarRocks, Server::TiDb, Server::SingleStore] {
            assert_eq!(keys(server, &[Some("UNI")]), [Some("UNI".to_string())]);
        }
    }

    #[test]
    fn the_key_of_a_model_is_listed_with_its_columns() {
        let key = key_of_the_model(&[
            column("day", Some("DUP")),
            column("id", Some("DUP")),
            column("total", None),
        ])
        .expect("a key");
        assert_eq!(key.name, "DUPLICATE KEY");
        assert_eq!(key.columns, ["day", "id"]);
        assert!(!key.unique);
        assert!(key_of_the_model(&[column("a", None)]).is_none());
    }

    #[test]
    fn indexes_are_gathered_from_their_lines() {
        let singlestore = indexes_from_rows(
            Server::SingleStore,
            &[
                row(&[
                    ("KEY_NAME", Some("PRIMARY")),
                    ("COLUMN_NAME", Some("a")),
                    ("NON_UNIQUE", Some("0")),
                    ("INDEX_TYPE", Some("COLUMNSTORE HASH")),
                ]),
                row(&[
                    ("KEY_NAME", Some("PRIMARY")),
                    ("COLUMN_NAME", Some("b")),
                    ("NON_UNIQUE", Some("0")),
                    ("INDEX_TYPE", Some("COLUMNSTORE HASH")),
                ]),
                row(&[
                    ("KEY_NAME", Some("__SHARDKEY")),
                    ("COLUMN_NAME", Some("a")),
                    ("NON_UNIQUE", Some("1")),
                    ("INDEX_TYPE", Some("METADATA_ONLY")),
                ]),
            ],
        );
        assert_eq!(singlestore.len(), 2);
        assert_eq!(singlestore[0].columns, ["a", "b"]);
        assert!(singlestore[0].unique);
        assert_eq!(singlestore[1].index_type, "SHARD KEY");

        let doris = indexes_from_rows(
            Server::Doris,
            &[row(&[
                ("Key_name", Some("words")),
                ("Column_name", Some("`title`, `text`")),
                ("Non_unique", Some("")),
                ("Index_type", Some("INVERTED")),
            ])],
        );
        assert_eq!(doris[0].columns, ["title", "text"]);
        assert!(!doris[0].unique);

        let tidb = indexes_from_rows(
            Server::TiDb,
            &[
                row(&[
                    ("KEY_NAME", Some("PRIMARY")),
                    ("COLUMN_NAME", Some("id")),
                    ("NON_UNIQUE", Some("0")),
                    ("CLUSTERED", Some("YES")),
                ]),
                row(&[
                    ("KEY_NAME", Some("lowered")),
                    ("COLUMN_NAME", None),
                    ("EXPRESSION", Some("lower(`name`)")),
                    ("NON_UNIQUE", Some("1")),
                    ("CLUSTERED", Some("NO")),
                ]),
            ],
        );
        assert_eq!(tidb[0].index_type, "BTREE, CLUSTERED");
        assert_eq!(tidb[1].columns, ["lower(`name`)"]);
    }

    #[test]
    fn a_table_is_told_from_a_view_and_from_a_sequence() {
        let is_view = |kind: &str| {
            table_from_row(Some("t"), Some(kind)).map(|table| matches!(table.kind, TableKind::View))
        };
        assert_eq!(is_view("BASE TABLE"), Some(false));
        assert_eq!(is_view("VIEW"), Some(true));
        assert_eq!(is_view("SYSTEM VIEW"), Some(false));
        assert_eq!(is_view("SEQUENCE"), None);
    }

    #[test]
    fn a_table_is_renamed_the_way_each_server_takes_it() {
        assert_eq!(
            Server::StarRocks.rename_table_sql("shop", "a", "b"),
            "ALTER TABLE `default_catalog`.`shop`.`a` RENAME `b`"
        );
        assert_eq!(
            Server::SingleStore.rename_table_sql("shop", "a", "b"),
            "ALTER TABLE `shop`.`a` RENAME TO `b`"
        );
        assert_eq!(
            Server::TiDb.rename_table_sql("shop", "a", "b"),
            "RENAME TABLE `shop`.`a` TO `shop`.`b`"
        );
    }

    #[test]
    fn a_replica_in_columns_is_added_to_the_definition() {
        assert_eq!(
            tiflash_statement(
                "`shop`.`orders`",
                &row(&[
                    ("REPLICA_COUNT", Some("2")),
                    ("LOCATION_LABELS", Some("zone,host"))
                ])
            )
            .as_deref(),
            Some(
                "ALTER TABLE `shop`.`orders` SET TIFLASH REPLICA 2 LOCATION LABELS 'zone', 'host';"
            )
        );
        assert_eq!(
            tiflash_statement("t", &row(&[("REPLICA_COUNT", Some("1"))])).as_deref(),
            Some("ALTER TABLE t SET TIFLASH REPLICA 1;")
        );
    }

    #[test]
    fn users_and_their_privileges_are_read_from_the_lists() {
        assert_eq!(
            split_user("'root'@'%'"),
            ("root".to_string(), "%".to_string())
        );
        assert_eq!(
            split_user("'a@b.c'@'10.%'"),
            ("a@b.c".to_string(), "10.%".to_string())
        );
        assert_eq!(
            doris_grants(&row(&[
                ("UserIdentity", Some("'root'@'%'")),
                ("Roles", Some("operator")),
                ("GlobalPrivs", Some("Node_priv,Admin_priv")),
                ("CatalogPrivs", Some("NULL")),
                ("TablePrivs", None),
            ])),
            ["Roles: operator", "Global: Node_priv,Admin_priv"]
        );
    }

    #[test]
    fn a_warehouse_opens_no_transaction_in_the_console() {
        for server in [Server::StarRocks, Server::Doris] {
            for words in [
                "BEGIN",
                "BEGIN; INSERT INTO T VALUES (1)",
                "START TRANSACTION",
            ] {
                let error = server
                    .check_no_transaction(false, words)
                    .expect_err("refused");
                assert!(error.to_string().contains(&server.driver().to_string()));
            }
            assert!(
                server
                    .check_no_transaction(true, "SET AUTOCOMMIT = 0")
                    .is_err()
            );
            assert!(server.check_no_transaction(false, "SELECT 1").is_ok());
        }
        for server in [Server::MySql, Server::TiDb, Server::SingleStore] {
            assert!(server.check_no_transaction(true, "BEGIN").is_ok());
        }
    }

    #[test]
    fn a_write_is_refused_where_the_server_would_let_it_through() {
        for server in [
            Server::TiDb,
            Server::StarRocks,
            Server::Doris,
            Server::SingleStore,
        ] {
            for read in [
                "SELECT 1",
                "-- why\nSELECT /*+ SET_VAR(a=1) */ * FROM t",
                "SHOW TABLES",
                "WITH a AS (SELECT 1) SELECT * FROM a",
                "EXPLAIN SELECT 1",
                "USE shop",
            ] {
                assert!(server.check_reads_only(read).is_ok(), "{server:?}: {read}");
            }
            for write in [
                "INSERT INTO t VALUES (1)",
                "INSERT OVERWRITE t SELECT 1",
                "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
                "WITH a AS (SELECT 1) DELETE FROM t WHERE a = 1",
                "SELECT * FROM t INTO OUTFILE 's3://a'",
                "SELECT * FROM t INTO S3 'a'",
                "BATCH ON id LIMIT 10 DELETE FROM t WHERE a = 1",
                "ADMIN CANCEL DDL JOBS 1",
                "REFRESH MATERIALIZED VIEW a",
                "PROFILE DELETE FROM t",
                "KILL 5",
                "SELECT 1; DROP TABLE t",
                "SET autocommit = 0",
            ] {
                assert!(
                    server.check_reads_only(write).is_err(),
                    "{server:?}: {write}"
                );
            }
        }
        // Two dashes open a comment there with no space after them, so the quote behind
        // them opens nothing.
        let hidden = "SELECT 1 --'\n; DROP TABLE t; --'";
        for server in [Server::StarRocks, Server::Doris] {
            assert!(server.check_reads_only(hidden).is_err(), "{server:?}");
        }
    }

    #[test]
    fn a_plan_is_asked_for_in_the_words_of_the_server_that_answers() {
        let mysql = DatabaseDriver::MySQL;
        let asked = |server: Server, sql: &str| server.translated_explain(mysql, sql);
        assert_eq!(
            asked(Server::TiDb, "EXPLAIN FORMAT=TREE SELECT 1").as_deref(),
            Some("EXPLAIN SELECT 1")
        );
        assert_eq!(
            asked(Server::SingleStore, "explain format=json SELECT 1").as_deref(),
            Some("EXPLAIN JSON SELECT 1")
        );
        assert_eq!(
            asked(Server::SingleStore, "EXPLAIN ANALYZE SELECT 1").as_deref(),
            Some("PROFILE SELECT 1")
        );
        // Doris only plans, and says so itself.
        assert_eq!(asked(Server::Doris, "EXPLAIN ANALYZE SELECT 1"), None);
        assert_eq!(asked(Server::MySql, "EXPLAIN FORMAT=TREE SELECT 1"), None);
        assert_eq!(asked(Server::TiDb, "SELECT 1"), None);
        assert_eq!(
            Server::TiDb.translated_explain(DatabaseDriver::TiDb, "EXPLAIN FORMAT=JSON SELECT 1"),
            None
        );
    }

    #[test]
    fn a_profiled_statement_is_told_from_a_profiled_pipeline() {
        assert!(profiles_a_statement("PROFILE SELECT 1"));
        assert!(profiles_a_statement("PROFILE (SELECT 1)"));
        assert!(profiles_a_statement("PROFILE DELETE FROM T"));
        assert!(!profiles_a_statement("PROFILE PIPELINE P"));
        assert!(!profiles_a_statement("SELECT PROFILE"));
    }

    #[test]
    fn a_line_of_columns_is_read_from_either_list() {
        let from_catalog = column_from_catalog(&row(&[
            ("COLUMN_NAME", Some("id")),
            ("COLUMN_TYPE", Some("bigint(20)")),
            ("IS_NULLABLE", Some("NO")),
            ("COLUMN_KEY", Some("")),
            ("COLUMN_DEFAULT", None),
            ("EXTRA", None),
        ]));
        assert_eq!(from_catalog.name, "id");
        assert!(!from_catalog.is_nullable);
        assert_eq!(from_catalog.column_key, None);

        let from_show = column_from_show(&row(&[
            ("Field", Some("day")),
            ("Type", Some("date")),
            ("Null", Some("Yes")),
            ("Key", Some("true")),
        ]))
        .expect("a column");
        assert!(from_show.is_nullable);
        assert_eq!(from_show.column_key, None);
    }
}
