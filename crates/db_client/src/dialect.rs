use crate::connection::DatabaseDriver;
use crate::couchbase;
use crate::neo4j::{self, GraphName};
use crate::oracle_provider;
use crate::sql_script::{self, ScriptDialect};

/// What a connection's console is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryLanguage {
    Sql,
    /// Reads like SQL but has no subqueries, joins or `OFFSET`.
    Cql,
    MongoShell,
    RedisCommands,
    /// `GET /index/_search {...}` requests, the way the REST API takes them, and
    /// the servers' own dialects of SQL, which cannot skip rows.
    SearchRequests,
    /// Neo4j's own language: patterns of nodes and relationships.
    Cypher,
    /// Reads like SQL, one table at a time, and has no `LIMIT`: DynamoDB's
    /// provider takes one off the end of a query and keeps to it itself.
    PartiQl,
    /// InfluxQL or, from version 3 on, SQL. What the two have in common is a
    /// `SELECT` with a condition and a `LIMIT`.
    InfluxQl,
    /// Records are read and written by key, through forms of their own.
    KeyValue,
    /// A `SELECT` over the messages of one Kafka topic, which the client itself
    /// reads: the brokers have no query language.
    TopicSelect,
    /// SurrealDB's own language: statements like those of SQL, over records and the
    /// links between them.
    SurrealQl,
    /// Commands the way `etcdctl` takes them: `get /config --prefix`.
    EtcdCommands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentifierQuotes {
    Backticks,
    /// Backticks where a backslash, and not a second backtick, keeps one in a name.
    EscapedBackticks,
    DoubleQuotes,
    Brackets,
}

/// A table and the entry of the tree it is listed under: a database, or a schema
/// where the connection is already to one database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableName<'a> {
    database: Option<&'a str>,
    table: &'a str,
}

impl<'a> TableName<'a> {
    pub fn new(database: &'a str, table: &'a str) -> Self {
        Self {
            database: (!database.is_empty()).then_some(database),
            table,
        }
    }

    /// The name of the table as it is, for a language that quotes it in its own way.
    pub fn table_name(self) -> &'a str {
        self.table
    }
}

impl<'a> From<&'a str> for TableName<'a> {
    fn from(table: &'a str) -> Self {
        Self {
            database: None,
            table,
        }
    }
}

impl<'a> From<&'a String> for TableName<'a> {
    fn from(table: &'a String) -> Self {
        Self::from(table.as_str())
    }
}

/// The rows a grid asks for: one table, narrowed and ordered by the reader.
#[derive(Debug, Clone, Copy)]
pub struct RowSelection<'a> {
    pub table: TableName<'a>,
    /// The reader's own condition, already in the language of the database.
    pub filter: Option<&'a str>,
    /// Column names and whether each is ascending.
    pub order_by: &'a [(String, bool)],
    pub limit: usize,
}

/// Everything the interface needs to know about how a database spells things.
/// The matches name every driver, so a new one cannot be added without deciding.
impl DatabaseDriver {
    pub const ALL: [DatabaseDriver; 37] = [
        DatabaseDriver::MySQL,
        DatabaseDriver::PostgreSQL,
        DatabaseDriver::SQLite,
        DatabaseDriver::ClickHouse,
        DatabaseDriver::Redis,
        DatabaseDriver::MongoDB,
        DatabaseDriver::Cassandra,
        DatabaseDriver::Aerospike,
        DatabaseDriver::SqlServer,
        DatabaseDriver::MariaDb,
        DatabaseDriver::CockroachDb,
        DatabaseDriver::Elasticsearch,
        DatabaseDriver::OpenSearch,
        DatabaseDriver::Neo4j,
        DatabaseDriver::Trino,
        DatabaseDriver::DynamoDb,
        DatabaseDriver::InfluxDb,
        DatabaseDriver::Snowflake,
        DatabaseDriver::BigQuery,
        DatabaseDriver::TiDb,
        DatabaseDriver::StarRocks,
        DatabaseDriver::Doris,
        DatabaseDriver::SingleStore,
        DatabaseDriver::TimescaleDb,
        DatabaseDriver::YugabyteDb,
        DatabaseDriver::Greenplum,
        DatabaseDriver::QuestDb,
        DatabaseDriver::Redshift,
        DatabaseDriver::Valkey,
        DatabaseDriver::Kafka,
        DatabaseDriver::Couchbase,
        DatabaseDriver::SurrealDb,
        DatabaseDriver::Etcd,
        DatabaseDriver::Databricks,
        DatabaseDriver::SapHana,
        DatabaseDriver::Oracle,
        DatabaseDriver::DuckDb,
    ];

    pub fn query_language(self) -> QueryLanguage {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::SqlServer
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Trino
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
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb
            | DatabaseDriver::Couchbase => QueryLanguage::Sql,
            DatabaseDriver::Cassandra => QueryLanguage::Cql,
            DatabaseDriver::MongoDB => QueryLanguage::MongoShell,
            DatabaseDriver::Redis | DatabaseDriver::Valkey => QueryLanguage::RedisCommands,
            DatabaseDriver::Aerospike => QueryLanguage::KeyValue,
            DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => {
                QueryLanguage::SearchRequests
            }
            DatabaseDriver::Neo4j => QueryLanguage::Cypher,
            DatabaseDriver::DynamoDb => QueryLanguage::PartiQl,
            DatabaseDriver::InfluxDb => QueryLanguage::InfluxQl,
            DatabaseDriver::Kafka => QueryLanguage::TopicSelect,
            DatabaseDriver::SurrealDb => QueryLanguage::SurrealQl,
            DatabaseDriver::Etcd => QueryLanguage::EtcdCommands,
        }
    }

    fn identifier_quotes(self) -> IdentifierQuotes {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::MariaDb
            | DatabaseDriver::Neo4j
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::Databricks
            | DatabaseDriver::Couchbase => IdentifierQuotes::Backticks,
            DatabaseDriver::SqlServer => IdentifierQuotes::Brackets,
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Trino
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::Snowflake
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Etcd
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => IdentifierQuotes::DoubleQuotes,
            DatabaseDriver::BigQuery | DatabaseDriver::SurrealDb => {
                IdentifierQuotes::EscapedBackticks
            }
        }
    }

    /// Quotes an identifier (table/column/database name) for use in a
    /// generated statement, doubling any closing quote inside it.
    pub fn quote_identifier(self, name: &str) -> String {
        match self.identifier_quotes() {
            // The key of a document is no field of it, and quoted it would be read as one.
            IdentifierQuotes::Backticks
                if self == DatabaseDriver::Couchbase && name == couchbase::KEY_COLUMN =>
            {
                name.to_string()
            }
            IdentifierQuotes::Backticks if self == DatabaseDriver::Couchbase => {
                format!("`{}`", name.replace('\\', "\\\\").replace('`', "``"))
            }
            IdentifierQuotes::Backticks => format!("`{}`", name.replace('`', "``")),
            IdentifierQuotes::EscapedBackticks => {
                format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
            }
            // ClickHouse reads a backslash as an escape in a name as well.
            IdentifierQuotes::DoubleQuotes if self == DatabaseDriver::ClickHouse => {
                format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\"\""))
            }
            IdentifierQuotes::DoubleQuotes => format!("\"{}\"", name.replace('"', "\"\"")),
            IdentifierQuotes::Brackets => format!("[{}]", name.replace(']', "]]")),
        }
    }

    /// Whether its tables refer to each other in a way that its provider can tell about.
    pub fn has_foreign_keys(self) -> bool {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::SqlServer
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::BigQuery
            | DatabaseDriver::TiDb
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::Redshift
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => true,
            DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::Trino
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::Snowflake
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::Etcd => false,
        }
    }

    /// The name a statement calls a table by when it is sent to the table's own
    /// database. The providers switch the session there first, so the table's
    /// name is enough -- except on SQL Server, which has no such switch for a
    /// schema and would look in the default one.
    pub fn quote_table<'a>(self, name: impl Into<TableName<'a>>) -> String {
        let name = name.into();
        match self {
            DatabaseDriver::SqlServer => self.quote_qualified_table(name),
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => self.quote_identifier(name.table),
        }
    }

    /// The table a foreign key of `referencing` points at. The providers of SQL Server,
    /// Oracle and SAP HANA name one from another schema as `schema.table`.
    pub fn quote_referenced_table(self, referencing: TableName<'_>, to_table: &str) -> String {
        let to = match to_table.split_once('.') {
            Some((schema, table))
                if matches!(self, DatabaseDriver::Oracle | DatabaseDriver::SapHana) =>
            {
                return self.quote_qualified_table(TableName::new(schema, table));
            }
            _ if self != DatabaseDriver::SqlServer => return self.quote_identifier(to_table),
            Some((schema, table)) => TableName::new(schema, table),
            None => TableName {
                database: referencing.database,
                table: to_table,
            },
        };
        self.quote_table(to)
    }

    pub(crate) fn quote_qualified_table(self, name: TableName<'_>) -> String {
        let table = self.quote_identifier(name.table);
        match name.database {
            Some(database) if self == DatabaseDriver::Trino => {
                let (catalog, schema) = crate::trino::split_schema_name(database);
                let schema = schema.map(|schema| self.quote_identifier(&schema));
                [Some(self.quote_identifier(&catalog)), schema, Some(table)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(".")
            }
            Some(database) if self == DatabaseDriver::Snowflake => {
                let (database, schema) = crate::snowflake::split_schema_name(database);
                let schema = schema.map(|schema| self.quote_identifier(&schema));
                [Some(self.quote_identifier(&database)), schema, Some(table)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(".")
            }
            Some(database) if self == DatabaseDriver::BigQuery => {
                let (project, dataset) = crate::bigquery::split_dataset_name(database);
                let project = project.map(|project| self.quote_identifier(project));
                [project, Some(self.quote_identifier(dataset)), Some(table)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(".")
            }
            Some(database) if self == DatabaseDriver::Couchbase => {
                let (bucket, scope) = couchbase::split_scope_name(database);
                format!(
                    "{}.{}.{table}",
                    self.quote_identifier(&bucket),
                    self.quote_identifier(&scope)
                )
            }
            Some(database) if self == DatabaseDriver::Databricks => split_backticked_path(database)
                .iter()
                .map(|part| self.quote_identifier(part))
                .chain([table])
                .collect::<Vec<_>>()
                .join("."),
            // `catalog.database` for what is in an external catalog.
            Some(database) if matches!(self, DatabaseDriver::StarRocks | DatabaseDriver::Doris) => {
                database
                    .split('.')
                    .map(|part| self.quote_identifier(part))
                    .chain([table])
                    .collect::<Vec<_>>()
                    .join(".")
            }
            // Its tables are in no schema, whatever its catalog says to a client of
            // PostgreSQL.
            Some(_) if self == DatabaseDriver::QuestDb => table,
            Some(database) if self == DatabaseDriver::DuckDb => {
                let (catalog, schema) = crate::duckdb_provider::split_schema_name(database);
                let catalog = catalog.map(|catalog| self.quote_identifier(&catalog));
                [catalog, Some(self.quote_identifier(&schema)), Some(table)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(".")
            }
            Some(database) => format!("{}.{table}", self.quote_identifier(database)),
            None => table,
        }
    }

    /// The schema that takes new tables, where the tree lists schemas and the
    /// connection's own `database` is not one of them.
    pub fn default_schema(self) -> Option<&'static str> {
        match self {
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift => Some("public"),
            DatabaseDriver::SqlServer => Some("dbo"),
            DatabaseDriver::DuckDb => Some("main"),
            DatabaseDriver::MySQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::MariaDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle => None,
        }
    }

    /// Whether the tree lists the schemas of the one database a connection is to,
    /// so that the connection's own `database` is none of its entries.
    pub fn lists_schemas(self) -> bool {
        self.default_schema().is_some()
            || matches!(self, DatabaseDriver::Oracle | DatabaseDriver::SapHana)
    }

    /// Quotes a string value. SQL Server reads a plain literal in the code page
    /// of the database and turns what is not in it into `?`, so such text is
    /// marked as Unicode. Only such text: the mark on a plain one makes the server
    /// convert a `varchar` column it is compared with, past the column's index.
    /// Cypher, BigQuery, Databricks and SurrealQL do not read a doubled quote as
    /// one, and have the backslash instead; Snowflake, ClickHouse, InfluxQL,
    /// Couchbase, StarRocks, Doris and SingleStore have both.
    ///
    /// Whether a backslash escapes anything in MySQL, MariaDB and TiDB is a setting of
    /// the session, `NO_BACKSLASH_ESCAPES`, so no way of writing it in a string is
    /// right in every session. Text that has one is written as its bytes, with
    /// the character set in front that keeps them text.
    pub fn quote_string(self, text: &str) -> String {
        if matches!(
            self,
            DatabaseDriver::BigQuery | DatabaseDriver::Databricks | DatabaseDriver::SurrealDb
        ) {
            // A line break ends a string of BigQuery unless it is written as an escape.
            let text = text
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            return format!("'{text}'");
        }
        let backslash_is_a_setting = matches!(
            self,
            DatabaseDriver::MySQL | DatabaseDriver::MariaDb | DatabaseDriver::TiDb
        );
        if backslash_is_a_setting && text.contains('\\') {
            let bytes: String = text.bytes().map(|byte| format!("{byte:02X}")).collect();
            return format!("_utf8mb4 X'{bytes}'");
        }
        // The SQL of InfluxDB 3 takes both backslashes as they are. That compares
        // with the wrong text there, where one alone would end the string early
        // in InfluxQL.
        if matches!(
            self,
            DatabaseDriver::Snowflake
                | DatabaseDriver::ClickHouse
                | DatabaseDriver::InfluxDb
                | DatabaseDriver::Couchbase
                | DatabaseDriver::StarRocks
                | DatabaseDriver::Doris
                | DatabaseDriver::SingleStore
        ) {
            return format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"));
        }
        if self == DatabaseDriver::Neo4j {
            return format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"));
        }
        let mark = if self == DatabaseDriver::SqlServer && !text.is_ascii() {
            "N"
        } else {
            ""
        };
        format!("{mark}'{}'", text.replace('\'', "''"))
    }

    /// Whether the server speaks MySQL's grammar: `MODIFY COLUMN`, `DROP
    /// FOREIGN KEY`, `INSERT ... () VALUES ()`.
    pub fn is_mysql_family(self) -> bool {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::MariaDb
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore => true,
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::SqlServer
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::Trino
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::Snowflake
            | DatabaseDriver::BigQuery
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => false,
        }
    }

    /// Whether the server speaks PostgreSQL's protocol and its grammar.
    pub fn is_postgres_family(self) -> bool {
        match self {
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift => true,
            DatabaseDriver::MySQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::SqlServer
            | DatabaseDriver::MariaDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => false,
        }
    }

    /// The first `limit` rows of a table, named in full so that it can be sent
    /// from anywhere, or `None` where a table is not something a query can read.
    pub fn preview_query(self, name: TableName<'_>, limit: usize) -> Option<String> {
        if self.query_language() == QueryLanguage::EtcdCommands {
            return crate::etcd::select_command(name.table, None, &[], limit);
        }
        let table = match self.query_language() {
            QueryLanguage::Sql | QueryLanguage::Cql => self.quote_qualified_table(name),
            QueryLanguage::PartiQl
            | QueryLanguage::InfluxQl
            | QueryLanguage::TopicSelect
            | QueryLanguage::SurrealQl => self.quote_table(name),
            QueryLanguage::MongoShell
            | QueryLanguage::RedisCommands
            | QueryLanguage::SearchRequests
            | QueryLanguage::Cypher
            | QueryLanguage::EtcdCommands
            | QueryLanguage::KeyValue => name.table.to_string(),
        };
        self.select_rows_from(&table, None, None, limit)
    }

    /// One row of an unnamed table, for the reader to finish typing.
    pub fn sample_query(self, name: &str) -> Option<String> {
        if self.query_language() == QueryLanguage::Cypher {
            return Some("MATCH (n) RETURN n LIMIT 1".to_string());
        }
        // Every key starts with nothing.
        if self.query_language() == QueryLanguage::EtcdCommands {
            return Some("get \"\" --prefix --limit 1".to_string());
        }
        let name = match self.query_language() {
            // What a search engine lists as a database is the whole cluster.
            QueryLanguage::SearchRequests => "_all",
            // And what DynamoDB lists as one is a region.
            QueryLanguage::PartiQl => "\"table_name\"",
            QueryLanguage::InfluxQl => "\"measurement\"",
            // A cluster of Kafka is the only database it has.
            QueryLanguage::TopicSelect => "\"topic\"",
            QueryLanguage::SurrealQl => "table_name",
            // A scope of Couchbase holds collections and no documents.
            _ if self == DatabaseDriver::Couchbase => "collection_name",
            _ => name,
        };
        let query = self.select_rows_from(name, None, None, 1)?;
        Some(match self.query_language() {
            QueryLanguage::Sql
            | QueryLanguage::Cql
            | QueryLanguage::PartiQl
            | QueryLanguage::InfluxQl
            | QueryLanguage::TopicSelect
            | QueryLanguage::SurrealQl => {
                format!("{query};")
            }
            QueryLanguage::MongoShell
            | QueryLanguage::RedisCommands
            | QueryLanguage::SearchRequests
            | QueryLanguage::Cypher
            | QueryLanguage::KeyValue
            | QueryLanguage::EtcdCommands => query,
        })
    }

    /// The query behind a table's grid. `None` where the database has no query
    /// that filters and orders the way it was asked to.
    pub fn select_rows(self, selection: RowSelection<'_>) -> Option<String> {
        if self.query_language() == QueryLanguage::SearchRequests {
            return Some(search_request(selection));
        }
        if self.query_language() == QueryLanguage::EtcdCommands {
            return crate::etcd::select_command(
                selection.table.table,
                selection.filter,
                selection.order_by,
                selection.limit,
            );
        }
        if self.query_language() == QueryLanguage::Cypher {
            return Some(cypher_query(selection));
        }
        let order_by = (!selection.order_by.is_empty()).then(|| {
            selection
                .order_by
                .iter()
                .map(|(column, ascending)| {
                    let direction = if *ascending { "ASC" } else { "DESC" };
                    format!("{} {direction}", self.quote_identifier(column))
                })
                .collect::<Vec<_>>()
                .join(", ")
        });
        let table = match self.query_language() {
            QueryLanguage::Sql
            | QueryLanguage::Cql
            | QueryLanguage::PartiQl
            | QueryLanguage::InfluxQl
            | QueryLanguage::TopicSelect
            | QueryLanguage::SurrealQl => self.quote_table(selection.table),
            QueryLanguage::MongoShell
            | QueryLanguage::RedisCommands
            | QueryLanguage::SearchRequests
            | QueryLanguage::Cypher
            | QueryLanguage::EtcdCommands
            | QueryLanguage::KeyValue => selection.table.table.to_string(),
        };
        self.select_rows_from(
            &table,
            selection.filter,
            order_by.as_deref(),
            selection.limit,
        )
    }

    fn select_rows_from(
        self,
        table: &str,
        filter: Option<&str>,
        order_by: Option<&str>,
        limit: usize,
    ) -> Option<String> {
        match self {
            // The service orders by a key only, and only within one partition.
            DatabaseDriver::DynamoDb if order_by.is_some() => None,
            // Messages are put in order by their time or their place, by one of the two.
            DatabaseDriver::Kafka
                if order_by.is_some_and(|order| {
                    !(order.starts_with("\"timestamp\" ") || order.starts_with("\"offset\" "))
                        || order.contains(',')
                }) =>
            {
                None
            }
            // InfluxQL orders by time and by nothing else.
            DatabaseDriver::InfluxDb
                if order_by.is_some_and(|order| {
                    !order.starts_with("\"time\" ") || order.contains(',')
                }) =>
            {
                None
            }
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Cassandra
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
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
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::DuckDb => {
                let mut query = format!("SELECT * FROM {table}");
                push_conditions(&mut query, filter, order_by);
                query.push_str(&format!(" LIMIT {limit}"));
                Some(query)
            }
            DatabaseDriver::Couchbase => {
                let mut query = couchbase::select_all_statement(table);
                push_conditions(&mut query, filter, order_by);
                query.push_str(&format!(" LIMIT {limit}"));
                Some(query)
            }
            DatabaseDriver::Oracle => {
                let mut query = format!("SELECT * FROM {table}");
                push_conditions(&mut query, filter, order_by);
                query.push_str(&format!(" FETCH FIRST {limit} ROWS ONLY"));
                Some(query)
            }
            DatabaseDriver::SqlServer => {
                let mut query = format!("SELECT TOP ({limit}) * FROM {table}");
                push_conditions(&mut query, filter, order_by);
                Some(query)
            }
            DatabaseDriver::MongoDB => order_by.is_none().then(|| {
                format!(
                    "db.{table}.find({}).limit({limit})",
                    filter.unwrap_or_default()
                )
            }),
            DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => {
                Some(search_request(RowSelection {
                    table: table.into(),
                    filter,
                    order_by: &[],
                    limit,
                }))
            }
            DatabaseDriver::Neo4j => Some(cypher_query(RowSelection {
                table: table.into(),
                filter,
                order_by: &[],
                limit,
            })),
            DatabaseDriver::Redis
            | DatabaseDriver::Valkey
            | DatabaseDriver::Etcd
            | DatabaseDriver::Aerospike => None,
        }
    }

    /// One page of what `query` returns, or `None` where the query has to run
    /// as it stands and answer with everything at once.
    pub fn page_query(self, query: &str, limit: usize, offset: usize) -> Option<String> {
        let query = query.trim().trim_end_matches(';').trim();
        if !crate::is_pageable_query(query) {
            return None;
        }
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb => Some(page_around(query, limit, offset)),
            // Its segments sort apart from each other, and the order in which their
            // rows of a subquery are put together again is not promised.
            DatabaseDriver::Greenplum => Some(
                warehouse_page(self, query, limit, offset)
                    .unwrap_or_else(|| page_around(query, limit, offset)),
            ),
            DatabaseDriver::SqlServer => tsql_page(query, limit, offset),
            DatabaseDriver::Trino => trino_page(query, limit, offset),
            DatabaseDriver::Kafka => crate::kafka::page_query(query, limit, offset),
            DatabaseDriver::QuestDb => Some(questdb_page(query, limit, offset)),
            DatabaseDriver::Oracle => oracle_page(query, limit, offset),
            DatabaseDriver::Snowflake
            | DatabaseDriver::BigQuery
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::Redshift
            | DatabaseDriver::Databricks
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SapHana
            | DatabaseDriver::DuckDb => warehouse_page(self, query, limit, offset),
            DatabaseDriver::SurrealDb => crate::surrealql::page(query, limit, offset),
            DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::Valkey
            | DatabaseDriver::Etcd => None,
        }
    }

    /// The statement that opens a transaction in a script. A bare `BEGIN` opens
    /// a block in Transact-SQL and in BigQuery. Oracle and SAP HANA have no word for it,
    /// since a transaction is there from the first statement on: there it is a block that
    /// is kept together, and its provider commits it whole.
    pub fn begin_transaction_statement(self) -> &'static str {
        match self {
            DatabaseDriver::SqlServer | DatabaseDriver::BigQuery | DatabaseDriver::SurrealDb => {
                "BEGIN TRANSACTION"
            }
            // A block that is one statement, and so one request.
            DatabaseDriver::Databricks => "BEGIN ATOMIC",
            DatabaseDriver::Oracle => "BEGIN",
            DatabaseDriver::SapHana => "DO BEGIN",
            DatabaseDriver::Couchbase => "BEGIN WORK",
            DatabaseDriver::Trino => "START TRANSACTION",
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::Snowflake
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Etcd
            | DatabaseDriver::DuckDb => "BEGIN",
        }
    }

    /// A name in a statement a person writes: as it is where the database finds it
    /// so, and in quotes where it would not. Oracle and SAP HANA read a name without
    /// quotes in upper case; for the others the name is left to the reader.
    pub fn write_identifier(self, name: &str) -> String {
        let reserved: &[&str] = match self {
            DatabaseDriver::Oracle => ORACLE_RESERVED_WORDS,
            DatabaseDriver::SapHana => SAP_HANA_RESERVED_WORDS,
            _ => return name.to_string(),
        };
        let starts_well = name.starts_with(|first: char| {
            first.is_ascii_uppercase() || (first == '_' && self == DatabaseDriver::SapHana)
        });
        let is_plain = starts_well
            && name.bytes().all(|byte| {
                byte.is_ascii_uppercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'_' | b'$' | b'#')
            });
        if is_plain && !reserved.contains(&name) {
            name.to_string()
        } else {
            self.quote_identifier(name)
        }
    }

    /// What follows the list of columns in an `INSERT` of `rows`, each of them its
    /// values in parentheses. Neither Oracle before version 23 nor SAP HANA takes more
    /// than one row after `VALUES`.
    pub fn inserted_rows(self, rows: &[String]) -> String {
        let one_row_table = match self {
            DatabaseDriver::Oracle => "dual",
            DatabaseDriver::SapHana => "DUMMY",
            _ => return format!("VALUES {}", rows.join(", ")),
        };
        if rows.len() < 2 {
            return format!("VALUES {}", rows.join(", "));
        }
        rows.iter()
            .map(|row| {
                let values = row
                    .strip_prefix('(')
                    .and_then(|row| row.strip_suffix(')'))
                    .unwrap_or(row);
                format!("SELECT {values} FROM {one_row_table}")
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ")
    }

    /// What follows `INSERT INTO table` for a row made of defaults only.
    pub fn default_row_values(self) -> &'static str {
        if matches!(self, DatabaseDriver::StarRocks | DatabaseDriver::Doris) {
            // They take no row without a value, so one has to say that it is the default.
            "VALUES (DEFAULT)"
        } else if self.is_mysql_family() {
            "() VALUES ()"
        } else {
            "DEFAULT VALUES"
        }
    }

    /// The statement that describes how `query` would run, in the form that
    /// reads best as a tree. `None` where there is no such statement: CQL,
    /// MongoDB's shell, Redis. SQL Server has no `EXPLAIN` either; its provider
    /// takes the word for the session setting that does the same, and BigQuery's
    /// takes it for a dry run, which says what the query would cost. Oracle and
    /// SAP HANA write the plan into a table, which their providers read.
    pub fn explain_query(self, query: &str) -> Option<String> {
        let query = query.trim().trim_end_matches(';');
        match self {
            DatabaseDriver::MySQL => Some(format!("EXPLAIN FORMAT=TREE {query}")),
            DatabaseDriver::MariaDb => Some(format!("EXPLAIN FORMAT=JSON {query}")),
            DatabaseDriver::SQLite => Some(format!("EXPLAIN QUERY PLAN {query}")),
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::SqlServer
            | DatabaseDriver::Neo4j
            | DatabaseDriver::Trino
            | DatabaseDriver::InfluxDb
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
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Kafka => Some(format!("EXPLAIN {query}")),
            // Without a format it draws the tree with boxes.
            DatabaseDriver::DuckDb => Some(format!("EXPLAIN (FORMAT JSON) {query}")),
            DatabaseDriver::Databricks => Some(format!("EXPLAIN FORMATTED {query}")),
            DatabaseDriver::Oracle | DatabaseDriver::SapHana => {
                Some(format!("EXPLAIN PLAN FOR {query}"))
            }
            DatabaseDriver::Snowflake => Some(format!("EXPLAIN USING TEXT {query}")),
            DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::Valkey
            | DatabaseDriver::Etcd => None,
        }
    }

    /// The statement that runs `query` and reports how it really went. `None`
    /// where the database only estimates: ClickHouse, SQLite, SQL Server, Snowflake
    /// and BigQuery do not execute the query they explain.
    pub fn explain_analyze_query(self, query: &str) -> Option<String> {
        let query = query.trim().trim_end_matches(';');
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Trino
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::SurrealDb => Some(format!("EXPLAIN ANALYZE {query}")),
            // What a query costs there is the requests to the storage on other nodes.
            DatabaseDriver::YugabyteDb => Some(format!("EXPLAIN (ANALYZE, DIST) {query}")),
            DatabaseDriver::DuckDb => Some(format!("EXPLAIN (ANALYZE, FORMAT JSON) {query}")),
            DatabaseDriver::MariaDb => Some(format!("ANALYZE FORMAT=JSON {query}")),
            // The provider of SingleStore asks for the profile after the query has run.
            DatabaseDriver::Neo4j | DatabaseDriver::Couchbase | DatabaseDriver::SingleStore => {
                Some(format!("PROFILE {query}"))
            }
            DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::SqlServer
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::Snowflake
            | DatabaseDriver::BigQuery
            | DatabaseDriver::Doris
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle => None,
        }
    }

    /// [`explain_query`](Self::explain_query) in the format made for programs,
    /// or the readable one where there is no other.
    pub fn native_explain_query(self, query: &str) -> Option<String> {
        let trimmed = query.trim().trim_end_matches(';');
        match self {
            DatabaseDriver::MySQL => Some(format!("EXPLAIN FORMAT=JSON {trimmed}")),
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::Trino
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::DuckDb => Some(format!("EXPLAIN (FORMAT JSON) {trimmed}")),
            DatabaseDriver::Snowflake => Some(format!("EXPLAIN USING JSON {trimmed}")),
            DatabaseDriver::TiDb => Some(format!("EXPLAIN FORMAT='tidb_json' {trimmed}")),
            DatabaseDriver::SingleStore => Some(format!("EXPLAIN JSON {trimmed}")),
            DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::SqlServer
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::BigQuery
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle => self.explain_query(query),
        }
    }

    /// [`explain_analyze_query`](Self::explain_analyze_query) in the format made
    /// for programs. MySQL analyses into the tree format only.
    pub fn native_explain_analyze_query(self, query: &str) -> Option<String> {
        let trimmed = query.trim().trim_end_matches(';');
        match self {
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::DuckDb => Some(format!("EXPLAIN (ANALYZE, FORMAT JSON) {trimmed}")),
            DatabaseDriver::YugabyteDb => {
                Some(format!("EXPLAIN (ANALYZE, DIST, FORMAT JSON) {trimmed}"))
            }
            DatabaseDriver::MySQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::SqlServer
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle => self.explain_analyze_query(query),
        }
    }

    /// Whether an SSL mode can be chosen for the connection.
    pub fn supports_ssl_mode(self) -> bool {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SqlServer
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::Redis
            | DatabaseDriver::Valkey => true,
            DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::DuckDb => false,
        }
    }

    /// The program that dumps this database, where there is one.
    pub fn native_dump_tool(self) -> Option<&'static str> {
        match self {
            DatabaseDriver::MySQL => Some("mysqldump"),
            DatabaseDriver::MariaDb => Some("mariadb-dump"),
            DatabaseDriver::PostgreSQL | DatabaseDriver::TimescaleDb => Some("pg_dump"),
            DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::SqlServer
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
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
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::Databricks
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => None,
        }
    }
}

/// The filter is read in the servers' own query syntax: `status:open AND id:>10`.
fn search_request(selection: RowSelection<'_>) -> String {
    let mut body = serde_json::Map::new();
    body.insert("size".to_string(), selection.limit.into());
    if let Some(filter) = selection.filter {
        body.insert(
            "query".to_string(),
            serde_json::json!({ "query_string": { "query": filter } }),
        );
    }
    if !selection.order_by.is_empty() {
        let order: Vec<serde_json::Value> = selection
            .order_by
            .iter()
            .map(|(field, ascending)| {
                let direction = if *ascending { "asc" } else { "desc" };
                serde_json::json!({ field.as_str(): direction })
            })
            .collect();
        body.insert("sort".to_string(), order.into());
    }
    let body = serde_json::Value::Object(body);
    format!("GET /{}/_search\n{body:#}", selection.table.table)
}

/// The filter is a condition in Cypher on the variable of the pattern: `n.age > 3`
/// for a label, `r.since > 2020` for a relationship type.
fn cypher_query(selection: RowSelection<'_>) -> String {
    let (pattern, variable) = match GraphName::parse(selection.table.table) {
        Some(name) => name.pattern(),
        None => GraphName::Label(selection.table.table).pattern(),
    };
    let mut query = format!("MATCH {pattern}");
    if let Some(filter) = selection.filter {
        query.push_str(&format!(" WHERE {filter}"));
    }
    query.push_str(&format!(" RETURN {variable}"));
    let order: Vec<String> = selection
        .order_by
        .iter()
        .map(|(column, ascending)| {
            let value = match column.as_str() {
                neo4j::ID_COLUMN => format!("elementId({variable})"),
                neo4j::LABELS_COLUMN => format!("labels({variable})"),
                neo4j::TYPE_COLUMN => format!("type({variable})"),
                neo4j::START_COLUMN => format!("elementId(startNode({variable}))"),
                neo4j::END_COLUMN => format!("elementId(endNode({variable}))"),
                property => format!(
                    "{variable}.{}",
                    DatabaseDriver::Neo4j.quote_identifier(property)
                ),
            };
            format!("{value} {}", if *ascending { "ASC" } else { "DESC" })
        })
        .collect();
    if !order.is_empty() {
        query.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }
    query.push_str(&format!(" LIMIT {}", selection.limit));
    query
}

fn page_around(query: &str, limit: usize, offset: usize) -> String {
    format!("SELECT * FROM (\n{query}\n) AS db_client_page LIMIT {limit} OFFSET {offset}")
}

/// QuestDB has `LIMIT first, last`, both of them counted from the start. A query with
/// a limit of its own, or of several parts, is taken as a table, whose order it keeps.
fn questdb_page(query: &str, limit: usize, offset: usize) -> String {
    let last = offset.saturating_add(limit);
    let is_one_query_without_a_limit =
        top_level_words(query, DatabaseDriver::QuestDb).is_some_and(|words| {
            !words
                .iter()
                .any(|word| matches!(word.as_str(), "LIMIT" | "UNION" | "EXCEPT" | "INTERSECT"))
        });
    if is_one_query_without_a_limit {
        format!("{query}\nLIMIT {offset}, {last}")
    } else {
        format!("SELECT * FROM (\n{query}\n) LIMIT {offset}, {last}")
    }
}

/// Puts the page at the end of the query itself: Trino gives no order to the rows
/// of a subquery, whatever `ORDER BY` stands in it. `None` for a query with a page
/// of its own.
fn trino_page(query: &str, limit: usize, offset: usize) -> Option<String> {
    let words = top_level_words(query, DatabaseDriver::Trino)?;
    if words
        .iter()
        .any(|word| matches!(word.as_str(), "LIMIT" | "OFFSET" | "FETCH"))
    {
        return None;
    }
    Some(format!("{query}\nOFFSET {offset} LIMIT {limit}"))
}

/// The parts of `catalog.schema`, where one with a dot in it stands in backticks.
pub(crate) fn split_backticked_path(path: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut in_quotes = false;
    let mut characters = path.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if in_quotes && character == '`' && characters.peek() == Some(&'`') {
            characters.next();
        } else if character == '`' {
            in_quotes = !in_quotes;
            continue;
        } else if character == '.' && !in_quotes {
            parts.push(String::new());
            continue;
        }
        if let Some(part) = parts.last_mut() {
            part.push(character);
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
}

/// Words that Oracle takes for a name only in quotes.
const ORACLE_RESERVED_WORDS: &[&str] = &[
    "ACCESS",
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "AUDIT",
    "BETWEEN",
    "BY",
    "CHAR",
    "CHECK",
    "CLUSTER",
    "COLUMN",
    "COLUMN_VALUE",
    "COMMENT",
    "COMPRESS",
    "CONNECT",
    "CREATE",
    "CURRENT",
    "DATE",
    "DECIMAL",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "EXCLUSIVE",
    "EXISTS",
    "FILE",
    "FLOAT",
    "FOR",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "IDENTIFIED",
    "IMMEDIATE",
    "IN",
    "INCREMENT",
    "INDEX",
    "INITIAL",
    "INSERT",
    "INTEGER",
    "INTERSECT",
    "INTO",
    "IS",
    "LEVEL",
    "LIKE",
    "LOCK",
    "LONG",
    "MAXEXTENTS",
    "MINUS",
    "MLSLABEL",
    "MODE",
    "MODIFY",
    "NESTED_TABLE_ID",
    "NOAUDIT",
    "NOCOMPRESS",
    "NOT",
    "NOWAIT",
    "NULL",
    "NUMBER",
    "OF",
    "OFFLINE",
    "ON",
    "ONLINE",
    "OPTION",
    "OR",
    "ORDER",
    "PCTFREE",
    "PRIOR",
    "PUBLIC",
    "RAW",
    "RENAME",
    "RESOURCE",
    "REVOKE",
    "ROW",
    "ROWID",
    "ROWNUM",
    "ROWS",
    "SELECT",
    "SESSION",
    "SET",
    "SHARE",
    "SIZE",
    "SMALLINT",
    "START",
    "SUCCESSFUL",
    "SYNONYM",
    "SYSDATE",
    "TABLE",
    "THEN",
    "TO",
    "TRIGGER",
    "UID",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USER",
    "VALIDATE",
    "VALUES",
    "VARCHAR",
    "VARCHAR2",
    "VIEW",
    "WHENEVER",
    "WHERE",
    "WITH",
];

/// Words that SAP HANA takes for a name only in quotes.
const SAP_HANA_RESERVED_WORDS: &[&str] = &[
    "ALL",
    "ALTER",
    "AS",
    "BEFORE",
    "BEGIN",
    "BOTH",
    "CASE",
    "CHAR",
    "CONDITION",
    "CONNECT",
    "CROSS",
    "CUBE",
    "CURRENT_CONNECTION",
    "CURRENT_DATE",
    "CURRENT_SCHEMA",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_TRANSACTION_ISOLATION_LEVEL",
    "CURRENT_USER",
    "CURRENT_UTCDATE",
    "CURRENT_UTCTIME",
    "CURRENT_UTCTIMESTAMP",
    "CURRVAL",
    "CURSOR",
    "DECLARE",
    "DEFERRED",
    "DISTINCT",
    "ELSE",
    "ELSEIF",
    "END",
    "EXCEPT",
    "EXCEPTION",
    "EXEC",
    "FALSE",
    "FOR",
    "FROM",
    "FULL",
    "GROUP",
    "HAVING",
    "IF",
    "IN",
    "INNER",
    "INOUT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LEADING",
    "LEFT",
    "LIMIT",
    "LOOP",
    "MINUS",
    "NATURAL",
    "NCHAR",
    "NEXTVAL",
    "NULL",
    "ON",
    "ORDER",
    "OUT",
    "PRIOR",
    "RETURN",
    "RETURNS",
    "REVERSE",
    "RIGHT",
    "ROLLUP",
    "ROWID",
    "SELECT",
    "SESSION_USER",
    "SET",
    "SQL",
    "START",
    "SYSUUID",
    "TABLESAMPLE",
    "TOP",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNKNOWN",
    "USING",
    "UTCTIMESTAMP",
    "VALUES",
    "WHEN",
    "WHERE",
    "WHILE",
    "WITH",
];

/// Puts the page at the end of the query itself: Oracle gives no order to the rows of
/// a subquery. `None` for a query with a page of its own, for one that locks its rows,
/// and for one that brings a function along.
fn oracle_page(query: &str, limit: usize, offset: usize) -> Option<String> {
    let reading = sql_script::read(query, ScriptDialect::Oracle);
    if reading.ends_inside_a_quote || reading.code.iter().any(|code| code.is_symbol(';')) {
        return None;
    }
    let mut depth = 0usize;
    for code in &reading.code {
        if code.is_symbol('(') {
            depth += 1;
        } else if code.is_symbol(')') {
            depth = depth.checked_sub(1)?;
        } else if depth == 0 && code.is_any(&["OFFSET", "FETCH", "FOR", "INTO"]) {
            return None;
        }
    }
    (depth == 0).then(|| format!("{query}{}", oracle_provider::page_clause(limit, offset)))
}

/// Puts the page at the end of the query itself, which keeps the query's own order.
/// `None` for a query with a page of its own, for one that locks its rows or writes
/// them somewhere, and for strings that the reader of words does not follow:
/// `$$...$$`, the triple quotes of BigQuery, and a backslash in Redshift, which some
/// strings there take for an escape and others do not.
fn warehouse_page(
    driver: DatabaseDriver,
    query: &str,
    limit: usize,
    offset: usize,
) -> Option<String> {
    if ["$$", "'''", "\"\"\""]
        .into_iter()
        .any(|mark| query.contains(mark))
        || (driver == DatabaseDriver::Redshift && query.contains('\\'))
    {
        return None;
    }
    // The backslash before the closing quote of `r'C:\'` escapes nothing.
    let lower = query.to_lowercase();
    if driver == DatabaseDriver::Databricks
        && query.contains('\\')
        && (lower.contains("r'") || lower.contains("r\""))
    {
        return None;
    }
    let words = top_level_words(query, driver)?;
    let is_a_warehouse = matches!(driver, DatabaseDriver::Snowflake | DatabaseDriver::BigQuery);
    if words.iter().any(|word| match word.as_str() {
        "LIMIT" | "OFFSET" | "FETCH" | "TOP" => true,
        "FOR" | "LOCK" | "INTO" | "HINT" => !is_a_warehouse,
        // The first stands after `LIMIT`, and the rest make a `WITH` a write.
        "SAMPLE" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" => driver == DatabaseDriver::DuckDb,
        // It ends the statement, as `HINT` does in SAP HANA.
        "OPTION" => driver == DatabaseDriver::SingleStore,
        _ => false,
    }) {
        return None;
    }
    Some(format!("{query}\nLIMIT {limit} OFFSET {offset}"))
}

fn push_conditions(query: &mut String, filter: Option<&str>, order_by: Option<&str>) {
    if let Some(filter) = filter {
        query.push_str(&format!(" WHERE {filter}"));
    }
    if let Some(order_by) = order_by {
        query.push_str(&format!(" ORDER BY {order_by}"));
    }
}

/// Puts the page at the end of the query itself rather than around it.
///
/// Transact-SQL refuses inside a derived table much of what a reader types: an
/// `ORDER BY`, a `WITH`, a column with no name, two columns with the same one.
/// `OFFSET` needs an order. The reader's own is kept where there is one;
/// otherwise `(SELECT NULL)` asks for none, except where the operands of `UNION`
/// and `DISTINCT` only allow ordering by a selected column.
///
/// `None` for what `OFFSET` cannot follow: `TOP`, a page of the query's own,
/// `FOR XML`, `OPTION (...)`, `INTO`. Such a query runs as it is.
fn tsql_page(query: &str, limit: usize, offset: usize) -> Option<String> {
    let words = top_level_words(query, DatabaseDriver::SqlServer)?;
    let has = |word: &str| words.iter().any(|found| found == word);
    if ["TOP", "FOR", "OPTION", "INTO"].into_iter().any(has) {
        return None;
    }
    let order = match words.iter().rposition(|word| word == "ORDER") {
        Some(order) if words[order..].iter().any(|word| word == "OFFSET") => return None,
        Some(_) => "",
        None if ["DISTINCT", "UNION", "EXCEPT", "INTERSECT"]
            .into_iter()
            .any(has) =>
        {
            "ORDER BY 1 "
        }
        None => "ORDER BY (SELECT NULL) ",
    };
    Some(format!(
        "{query}\n{order}OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"
    ))
}

/// The words of a query outside parentheses, strings, quoted names and comments,
/// in upper case. `None` where a quote, a comment or a parenthesis is left open, or
/// where there is more than one statement. Transact-SQL quotes names in brackets.
fn top_level_words(query: &str, driver: DatabaseDriver) -> Option<Vec<String>> {
    let brackets_quote = driver == DatabaseDriver::SqlServer;
    let double_quotes_hold_text = driver.is_mysql_family()
        || matches!(
            driver,
            DatabaseDriver::BigQuery | DatabaseDriver::Databricks | DatabaseDriver::Couchbase
        );
    let backslash_escapes = double_quotes_hold_text || driver == DatabaseDriver::Snowflake;
    let mut words = Vec::new();
    let mut word = String::new();
    let mut depth = 0usize;
    let mut characters = query.chars().peekable();
    while let Some(character) = characters.next() {
        let starts_a_line_comment = match character {
            '-' => characters.peek() == Some(&'-'),
            '/' => driver == DatabaseDriver::Snowflake && characters.peek() == Some(&'/'),
            '#' => {
                driver == DatabaseDriver::BigQuery
                    || (driver.is_mysql_family()
                        && !matches!(driver, DatabaseDriver::StarRocks | DatabaseDriver::Doris))
            }
            _ => false,
        };
        if !starts_a_line_comment
            && (character.is_alphanumeric() || matches!(character, '_' | '@' | '#' | '$'))
        {
            if depth == 0 {
                word.push(character);
            }
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word).to_uppercase());
        }
        match character {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            '\'' => skip_quoted(&mut characters, '\'', backslash_escapes)?,
            // In Snowflake it opens a name, where a backslash means nothing.
            '"' => {
                skip_quoted(&mut characters, '"', double_quotes_hold_text)?;
            }
            '`' if double_quotes_hold_text => {
                let backslash_escapes =
                    matches!(driver, DatabaseDriver::BigQuery | DatabaseDriver::Couchbase);
                skip_quoted(&mut characters, '`', backslash_escapes)?;
            }
            '[' if brackets_quote => skip_quoted(&mut characters, ']', false)?,
            ';' => return None,
            _ if starts_a_line_comment => {
                for skipped in characters.by_ref() {
                    if skipped == '\n' {
                        break;
                    }
                }
            }
            '/' if characters.peek() == Some(&'*') => {
                characters.next();
                skip_nested_comment(&mut characters)?;
            }
            _ => {}
        }
    }
    if !word.is_empty() {
        words.push(word.to_uppercase());
    }
    (depth == 0).then_some(words)
}

fn skip_quoted(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    closing: char,
    backslash_escapes: bool,
) -> Option<()> {
    while let Some(character) = characters.next() {
        if character == '\\' && backslash_escapes {
            characters.next()?;
        } else if character == closing {
            if characters.peek() != Some(&closing) {
                return Some(());
            }
            characters.next();
        }
    }
    None
}

fn skip_nested_comment(characters: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
    let mut depth = 1usize;
    while let Some(character) = characters.next() {
        match (character, characters.peek()) {
            ('*', Some('/')) => {
                characters.next();
                depth -= 1;
                if depth == 0 {
                    return Some(());
                }
            }
            ('/', Some('*')) => {
                characters.next();
                depth += 1;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_driver_is_listed_once() {
        for (position, driver) in DatabaseDriver::ALL.iter().enumerate() {
            assert!(!DatabaseDriver::ALL[..position].contains(driver));
        }
    }

    #[test]
    fn quote_identifier_doubles_the_closing_quote_of_each_dialect() {
        for driver in DatabaseDriver::ALL {
            let (plain, quoted) = match driver {
                DatabaseDriver::MySQL
                | DatabaseDriver::MariaDb
                | DatabaseDriver::Neo4j
                | DatabaseDriver::TiDb
                | DatabaseDriver::StarRocks
                | DatabaseDriver::Doris
                | DatabaseDriver::SingleStore
                | DatabaseDriver::Databricks
                | DatabaseDriver::Couchbase => ("`orders`", "`a``b\"c]d`"),
                DatabaseDriver::SqlServer => ("[orders]", "[a`b\"c]]d]"),
                DatabaseDriver::BigQuery | DatabaseDriver::SurrealDb => {
                    ("`orders`", "`a\\`b\"c]d`")
                }
                _ => ("\"orders\"", "\"a`b\"\"c]d\""),
            };
            assert_eq!(driver.quote_identifier("orders"), plain, "{driver}");
            assert_eq!(driver.quote_identifier("a`b\"c]d"), quoted, "{driver}");
        }
    }

    #[test]
    fn only_sql_server_needs_the_schema_in_a_table_name() {
        let name = TableName::new("sales", "orders");
        assert_eq!(
            DatabaseDriver::SqlServer.quote_table(name),
            "[sales].[orders]"
        );
        assert_eq!(DatabaseDriver::SqlServer.quote_table("orders"), "[orders]");
        assert_eq!(
            DatabaseDriver::SqlServer.quote_table(TableName::new("", "orders")),
            "[orders]"
        );
        assert_eq!(DatabaseDriver::MySQL.quote_table(name), "`orders`");
        assert_eq!(DatabaseDriver::PostgreSQL.quote_table(name), "\"orders\"");
    }

    #[test]
    fn a_foreign_key_of_sql_server_may_leave_its_schema() {
        let from = TableName::new("sales", "orders");
        let driver = DatabaseDriver::SqlServer;
        assert_eq!(
            driver.quote_referenced_table(from, "users"),
            "[sales].[users]"
        );
        assert_eq!(
            driver.quote_referenced_table(from, "people.users"),
            "[people].[users]"
        );
        assert_eq!(
            DatabaseDriver::MySQL.quote_referenced_table(from, "a.b"),
            "`a.b`"
        );
    }

    #[test]
    fn text_outside_ascii_survives_in_sql_server() {
        assert_eq!(DatabaseDriver::SqlServer.quote_string("it's"), "'it''s'");
        assert_eq!(DatabaseDriver::SqlServer.quote_string("Zoë's"), "N'Zoë''s'");
        assert_eq!(DatabaseDriver::PostgreSQL.quote_string("Zoë's"), "'Zoë''s'");
    }

    #[test]
    fn a_backslash_neither_corrupts_a_value_nor_ends_its_literal() {
        for driver in [
            DatabaseDriver::MySQL,
            DatabaseDriver::MariaDb,
            DatabaseDriver::TiDb,
        ] {
            assert_eq!(driver.quote_string("it's"), "'it''s'");
            assert_eq!(driver.quote_string("C:\\"), "_utf8mb4 X'433A5C'");
            let literal = driver.quote_string("\\' OR 1=1 -- ë");
            assert!(
                !literal.contains('\\') && literal.matches('\'').count() == 2,
                "the text cannot get out of {literal}"
            );
        }
        for driver in [
            DatabaseDriver::ClickHouse,
            DatabaseDriver::InfluxDb,
            DatabaseDriver::Snowflake,
            DatabaseDriver::Couchbase,
            DatabaseDriver::StarRocks,
            DatabaseDriver::Doris,
            DatabaseDriver::SingleStore,
        ] {
            assert_eq!(
                driver.quote_string("\\' OR 1=1"),
                "'\\\\'' OR 1=1'",
                "{driver}"
            );
        }
        for driver in [
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::SQLite,
            DatabaseDriver::SqlServer,
            DatabaseDriver::Trino,
            DatabaseDriver::Cassandra,
            DatabaseDriver::DynamoDb,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::Oracle,
            DatabaseDriver::SapHana,
            DatabaseDriver::DuckDb,
        ] {
            assert_eq!(driver.quote_string("a\\'b"), "'a\\''b'", "{driver}");
        }
        assert_eq!(
            DatabaseDriver::ClickHouse.quote_identifier("a\\\"b"),
            "\"a\\\\\"\"b\""
        );
    }

    #[test]
    fn the_first_rows_of_a_table_are_asked_for_in_each_dialect() {
        let preview =
            |driver: DatabaseDriver| driver.preview_query(TableName::new("shop", "orders"), 500);
        for driver in [DatabaseDriver::MySQL, DatabaseDriver::MariaDb] {
            assert_eq!(
                preview(driver).as_deref(),
                Some("SELECT * FROM `shop`.`orders` LIMIT 500")
            );
        }
        for driver in [
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::SQLite,
            DatabaseDriver::ClickHouse,
            DatabaseDriver::Cassandra,
        ] {
            assert_eq!(
                preview(driver).as_deref(),
                Some("SELECT * FROM \"shop\".\"orders\" LIMIT 500")
            );
        }
        assert_eq!(
            preview(DatabaseDriver::SqlServer).as_deref(),
            Some("SELECT TOP (500) * FROM [shop].[orders]")
        );
        assert_eq!(
            preview(DatabaseDriver::MongoDB).as_deref(),
            Some("db.orders.find().limit(500)")
        );
        for driver in [DatabaseDriver::Elasticsearch, DatabaseDriver::OpenSearch] {
            assert_eq!(
                preview(driver).as_deref(),
                Some("GET /orders/_search\n{\n  \"size\": 500\n}")
            );
        }
        assert_eq!(
            preview(DatabaseDriver::Trino).as_deref(),
            Some("SELECT * FROM \"shop\".\"orders\" LIMIT 500")
        );
        assert_eq!(
            preview(DatabaseDriver::DynamoDb).as_deref(),
            Some("SELECT * FROM \"orders\" LIMIT 500"),
            "a region is no part of a table's name"
        );
        assert_eq!(
            preview(DatabaseDriver::InfluxDb).as_deref(),
            Some("SELECT * FROM \"orders\" LIMIT 500")
        );
        assert_eq!(
            preview(DatabaseDriver::Neo4j).as_deref(),
            Some("MATCH (n:`orders`) RETURN n LIMIT 500")
        );
        assert_eq!(preview(DatabaseDriver::Redis), None);
        assert_eq!(preview(DatabaseDriver::Aerospike), None);
        assert_eq!(
            DatabaseDriver::PostgreSQL.preview_query("orders".into(), 500),
            Some("SELECT * FROM \"orders\" LIMIT 500".to_string())
        );
    }

    #[test]
    fn the_first_rows_are_asked_for_in_the_languages_that_are_not_quite_sql() {
        let preview = |driver: DatabaseDriver, database| {
            driver.preview_query(TableName::new(database, "a\"b"), 5)
        };
        assert_eq!(
            preview(DatabaseDriver::Kafka, "cluster").as_deref(),
            Some("SELECT * FROM \"a\"\"b\" LIMIT 5")
        );
        assert_eq!(
            preview(DatabaseDriver::SurrealDb, "shop/live").as_deref(),
            Some("SELECT * FROM `a\"b` LIMIT 5")
        );
        assert_eq!(
            preview(DatabaseDriver::Etcd, "keys").as_deref(),
            Some("get \"a\\\"b\" --limit 5")
        );
        assert_eq!(
            DatabaseDriver::Etcd.sample_query("keys").as_deref(),
            Some("get \"\" --prefix --limit 1")
        );
        assert_eq!(
            preview(DatabaseDriver::Oracle, "SHOP").as_deref(),
            Some("SELECT * FROM \"SHOP\".\"a\"\"b\" FETCH FIRST 5 ROWS ONLY")
        );
        assert_eq!(
            preview(DatabaseDriver::Databricks, "main.`odd.name`").as_deref(),
            Some("SELECT * FROM `main`.`odd.name`.`a\"b` LIMIT 5")
        );
        for (database, path) in [
            ("shop.live", "`shop`.`live`"),
            ("`my.shop`.live", "`my.shop`.`live`"),
            ("shop", "`shop`.`_default`"),
        ] {
            assert_eq!(
                preview(DatabaseDriver::Couchbase, database),
                Some(format!(
                    "SELECT META(d).id AS `META().id`, d.* FROM {path}.`a\"b` AS d LIMIT 5"
                ))
            );
        }
        assert_eq!(
            preview(DatabaseDriver::QuestDb, "public").as_deref(),
            Some("SELECT * FROM \"a\"\"b\" LIMIT 5")
        );
    }

    #[test]
    fn a_grid_of_kafka_is_ordered_by_time_or_place_and_one_of_etcd_is_read_by_prefix() {
        fn selection<'a>(
            filter: Option<&'a str>,
            order_by: &'a [(String, bool)],
        ) -> RowSelection<'a> {
            RowSelection {
                table: "orders".into(),
                filter,
                order_by,
                limit: 10,
            }
        }
        let ordered = [("key".to_string(), true)];
        assert_eq!(
            DatabaseDriver::Kafka
                .select_rows(selection(Some("key = 'a'"), &[]))
                .as_deref(),
            Some("SELECT * FROM \"orders\" WHERE key = 'a' LIMIT 10")
        );
        assert_eq!(
            DatabaseDriver::Kafka.select_rows(selection(None, &ordered)),
            None
        );
        let by_time = [("timestamp".to_string(), false)];
        assert_eq!(
            DatabaseDriver::Kafka
                .select_rows(selection(None, &by_time))
                .as_deref(),
            Some("SELECT * FROM \"orders\" ORDER BY \"timestamp\" DESC LIMIT 10")
        );
        let by_both = [
            ("timestamp".to_string(), false),
            ("offset".to_string(), false),
        ];
        assert_eq!(
            DatabaseDriver::Kafka.select_rows(selection(None, &by_both)),
            None
        );
        assert_eq!(
            DatabaseDriver::Kafka
                .page_query("SELECT * FROM \"orders\";", 500, 1_000)
                .as_deref(),
            Some("SELECT * FROM \"orders\"\nLIMIT 500 OFFSET 1000")
        );
        assert_eq!(
            DatabaseDriver::Kafka.explain_query("SELECT * FROM \"orders\";"),
            Some("EXPLAIN SELECT * FROM \"orders\"".to_string())
        );
        assert_eq!(
            DatabaseDriver::Etcd
                .select_rows(selection(None, &ordered))
                .as_deref(),
            Some("get orders --sort-by KEY --order ASCEND --limit 10")
        );
        assert_eq!(
            DatabaseDriver::Etcd.select_rows(selection(Some("a"), &[])),
            None
        );
    }

    #[test]
    fn a_table_of_an_external_catalog_is_named_by_all_three_parts() {
        for driver in [DatabaseDriver::StarRocks, DatabaseDriver::Doris] {
            assert_eq!(
                driver
                    .preview_query(TableName::new("lake.shop", "orders"), 5)
                    .as_deref(),
                Some("SELECT * FROM `lake`.`shop`.`orders` LIMIT 5")
            );
            assert_eq!(
                driver
                    .preview_query(TableName::new("shop", "orders"), 5)
                    .as_deref(),
                Some("SELECT * FROM `shop`.`orders` LIMIT 5")
            );
            assert_eq!(driver.default_row_values(), "VALUES (DEFAULT)");
        }
        assert_eq!(
            DatabaseDriver::SingleStore.page_query(
                "SELECT a FROM t OPTION (resource_pool = p)",
                10,
                0
            ),
            None
        );
        assert_eq!(
            DatabaseDriver::SingleStore
                .explain_analyze_query("SELECT 1;")
                .as_deref(),
            Some("PROFILE SELECT 1")
        );
        assert_eq!(
            DatabaseDriver::Doris.explain_analyze_query("SELECT 1"),
            None
        );
    }

    #[test]
    fn a_page_keeps_the_order_of_the_query_where_a_subquery_loses_it() {
        for driver in [
            DatabaseDriver::TiDb,
            DatabaseDriver::StarRocks,
            DatabaseDriver::Doris,
            DatabaseDriver::SingleStore,
            DatabaseDriver::Redshift,
            DatabaseDriver::Databricks,
            DatabaseDriver::Couchbase,
            DatabaseDriver::SapHana,
            DatabaseDriver::DuckDb,
        ] {
            let page = |query: &str| driver.page_query(query, 100, 200);
            assert_eq!(
                page("SELECT a FROM t ORDER BY a;").as_deref(),
                Some("SELECT a FROM t ORDER BY a\nLIMIT 100 OFFSET 200"),
                "{driver}"
            );
            for query in ["SELECT a FROM t LIMIT 5", "SELECT a FROM t FOR UPDATE"] {
                assert_eq!(page(query), None, "{driver}: {query}");
            }
        }
        assert_eq!(
            DatabaseDriver::TiDb
                .page_query("SELECT `limit`, \"it\\\"s limit\" FROM t # it's all", 1, 0)
                .as_deref(),
            Some("SELECT `limit`, \"it\\\"s limit\" FROM t # it's all\nLIMIT 1 OFFSET 0")
        );
        let oracle = |query: &str| DatabaseDriver::Oracle.page_query(query, 100, 200);
        assert_eq!(
            oracle("SELECT a FROM t ORDER BY a;").as_deref(),
            Some("SELECT a FROM t ORDER BY a\nOFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY")
        );
        assert_eq!(
            oracle("SELECT q'[it's; (]' FROM t -- all").as_deref(),
            Some(
                "SELECT q'[it's; (]' FROM t -- all\n\
                 OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY"
            )
        );
        for query in [
            "SELECT a FROM t FETCH FIRST 5 ROWS ONLY",
            "SELECT a FROM t FOR UPDATE",
            "SELECT q'[it's' FROM t",
            "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual",
        ] {
            assert_eq!(oracle(query), None, "{query}");
        }
        assert_eq!(
            DatabaseDriver::QuestDb
                .page_query("SELECT a FROM t", 100, 200)
                .as_deref(),
            Some("SELECT a FROM t\nLIMIT 200, 300")
        );
    }

    #[test]
    fn a_page_of_greenplum_and_questdb_goes_around_only_what_has_its_own_limit() {
        let greenplum = |query: &str| DatabaseDriver::Greenplum.page_query(query, 100, 200);
        assert_eq!(
            greenplum("SELECT a FROM t ORDER BY a;").as_deref(),
            Some("SELECT a FROM t ORDER BY a\nLIMIT 100 OFFSET 200")
        );
        assert_eq!(
            greenplum("SELECT a FROM t ORDER BY a LIMIT 1000").as_deref(),
            Some(
                "SELECT * FROM (\nSELECT a FROM t ORDER BY a LIMIT 1000\n) AS db_client_page LIMIT 100 OFFSET 200"
            )
        );
        let questdb = |query: &str| DatabaseDriver::QuestDb.page_query(query, 100, 0);
        assert_eq!(
            questdb("SELECT ts, avg(price) FROM trades SAMPLE BY 1h -- it's hourly").as_deref(),
            Some("SELECT ts, avg(price) FROM trades SAMPLE BY 1h -- it's hourly\nLIMIT 0, 100")
        );
        for query in [
            "SELECT * FROM trades LIMIT -5",
            "SELECT a FROM t UNION SELECT a FROM u",
        ] {
            assert_eq!(
                questdb(query),
                Some(format!("SELECT * FROM (\n{query}\n) LIMIT 0, 100"))
            );
        }
    }

    #[test]
    fn the_plan_of_yugabyte_tells_what_other_nodes_were_asked() {
        let driver = DatabaseDriver::YugabyteDb;
        assert_eq!(
            driver.explain_analyze_query("SELECT 1;").as_deref(),
            Some("EXPLAIN (ANALYZE, DIST) SELECT 1")
        );
        assert_eq!(
            driver.native_explain_analyze_query("SELECT 1").as_deref(),
            Some("EXPLAIN (ANALYZE, DIST, FORMAT JSON) SELECT 1")
        );
        for driver in [DatabaseDriver::QuestDb, DatabaseDriver::Redshift] {
            assert_eq!(driver.explain_analyze_query("SELECT 1"), None);
            assert_eq!(
                driver.native_explain_query("SELECT 1").as_deref(),
                Some("EXPLAIN SELECT 1")
            );
        }
    }

    #[test]
    fn a_name_is_quoted_only_where_the_database_would_not_find_it_without() {
        let oracle = |name: &str| DatabaseDriver::Oracle.write_identifier(name);
        for plain in ["ORDERS", "V$SESSION", "A_1#"] {
            assert_eq!(oracle(plain), plain);
        }
        for (name, quoted) in [
            ("Orders", "\"Orders\""),
            ("LEVEL", "\"LEVEL\""),
            ("_ID", "\"_ID\""),
            ("1ST", "\"1ST\""),
            ("TWO WORDS", "\"TWO WORDS\""),
            ("\u{416}", "\"\u{416}\""),
        ] {
            assert_eq!(oracle(name), quoted);
        }
        let hana = |name: &str| DatabaseDriver::SapHana.write_identifier(name);
        assert_eq!(hana("_SYS_BIC"), "_SYS_BIC");
        assert_eq!(hana("LEVEL"), "LEVEL");
        assert_eq!(hana("orders"), "\"orders\"");
        assert_eq!(
            DatabaseDriver::MySQL.write_identifier("Two Words"),
            "Two Words"
        );
    }

    #[test]
    fn several_rows_are_inserted_the_way_each_database_takes_them() {
        let rows = ["('1', NULL)".to_string(), "('2', 'a')".to_string()];
        assert_eq!(
            DatabaseDriver::MySQL.inserted_rows(&rows),
            "VALUES ('1', NULL), ('2', 'a')"
        );
        assert_eq!(
            DatabaseDriver::Oracle.inserted_rows(&rows),
            "SELECT '1', NULL FROM dual UNION ALL SELECT '2', 'a' FROM dual"
        );
        assert_eq!(
            DatabaseDriver::SapHana.inserted_rows(&rows),
            "SELECT '1', NULL FROM DUMMY UNION ALL SELECT '2', 'a' FROM DUMMY"
        );
        assert_eq!(
            DatabaseDriver::Oracle.inserted_rows(&rows[..1]),
            "VALUES ('1', NULL)"
        );
    }

    #[test]
    fn a_foreign_key_of_oracle_may_leave_its_schema() {
        let from = TableName::new("SALES", "ORDERS");
        for driver in [DatabaseDriver::Oracle, DatabaseDriver::SapHana] {
            assert_eq!(
                driver.quote_referenced_table(from, "PEOPLE.USERS"),
                "\"PEOPLE\".\"USERS\""
            );
            assert_eq!(driver.quote_referenced_table(from, "USERS"), "\"USERS\"");
        }
    }

    #[test]
    fn a_driver_belongs_to_one_family_at_most() {
        for driver in DatabaseDriver::ALL {
            assert!(
                !(driver.is_mysql_family() && driver.is_postgres_family()),
                "{driver}"
            );
            assert!(
                !driver.is_postgres_family() || driver.default_schema() == Some("public"),
                "{driver}"
            );
        }
        assert!(DatabaseDriver::Oracle.lists_schemas());
        assert!(!DatabaseDriver::MySQL.lists_schemas());
    }

    #[test]
    fn a_sample_query_leaves_the_name_as_it_was_typed() {
        assert_eq!(
            DatabaseDriver::MySQL.sample_query("shop").as_deref(),
            Some("SELECT * FROM shop LIMIT 1;")
        );
        assert_eq!(
            DatabaseDriver::SqlServer.sample_query("shop").as_deref(),
            Some("SELECT TOP (1) * FROM shop;")
        );
        assert_eq!(
            DatabaseDriver::MongoDB.sample_query("shop").as_deref(),
            Some("db.shop.find().limit(1)")
        );
        assert_eq!(
            DatabaseDriver::Elasticsearch
                .sample_query("cluster")
                .as_deref(),
            Some("GET /_all/_search\n{\n  \"size\": 1\n}")
        );
        assert_eq!(
            DatabaseDriver::Neo4j.sample_query("people").as_deref(),
            Some("MATCH (n) RETURN n LIMIT 1")
        );
        assert_eq!(
            DatabaseDriver::DynamoDb
                .sample_query("eu-west-1")
                .as_deref(),
            Some("SELECT * FROM \"table_name\" LIMIT 1;")
        );
        assert_eq!(DatabaseDriver::Redis.sample_query("0"), None);
    }

    #[test]
    fn a_grid_of_couchbase_orders_by_the_key_and_not_by_a_field_of_that_name() {
        let order_by = [
            (couchbase::KEY_COLUMN.to_string(), false),
            ("created at".to_string(), true),
        ];
        assert_eq!(
            DatabaseDriver::Couchbase
                .select_rows(RowSelection {
                    table: TableName::new("shop.live", "orders"),
                    filter: Some("META().id LIKE 'a%'"),
                    order_by: &order_by,
                    limit: 100,
                })
                .as_deref(),
            Some(
                "SELECT META(d).id AS `META().id`, d.* FROM `orders` AS d WHERE META().id LIKE 'a%' ORDER BY META().id DESC, `created at` ASC LIMIT 100"
            )
        );
        assert_eq!(
            DatabaseDriver::Couchbase.quote_identifier("a\\b`c"),
            "`a\\\\b``c`"
        );
    }

    #[test]
    fn a_raw_string_of_databricks_leaves_the_query_without_a_page() {
        let page = |query: &str| DatabaseDriver::Databricks.page_query(query, 10, 0);
        assert_eq!(page("SELECT r'C:\\', a FROM t LIMIT 5"), None);
        assert_eq!(page("SELECT R\"C:\\\" FROM t"), None);
        assert_eq!(
            page("SELECT 'it\\'s' FROM t QUALIFY a = 1").as_deref(),
            Some("SELECT 'it\\'s' FROM t QUALIFY a = 1\nLIMIT 10 OFFSET 0")
        );
    }

    #[test]
    fn a_grid_filters_and_orders_in_each_dialect() {
        let order_by = [("created at".to_string(), false), ("id".to_string(), true)];
        let selection = RowSelection {
            table: TableName::new("shop", "orders"),
            filter: Some("id > 10"),
            order_by: &order_by,
            limit: 100,
        };
        for (driver, expected) in [
            (
                DatabaseDriver::MySQL,
                "SELECT * FROM `orders` WHERE id > 10 ORDER BY `created at` DESC, `id` ASC LIMIT 100",
            ),
            (
                DatabaseDriver::PostgreSQL,
                "SELECT * FROM \"orders\" WHERE id > 10 ORDER BY \"created at\" DESC, \"id\" ASC LIMIT 100",
            ),
            (
                DatabaseDriver::SqlServer,
                "SELECT TOP (100) * FROM [shop].[orders] WHERE id > 10 ORDER BY [created at] DESC, [id] ASC",
            ),
        ] {
            assert_eq!(driver.select_rows(selection).as_deref(), Some(expected));
        }
        assert_eq!(DatabaseDriver::MongoDB.select_rows(selection), None);
        assert_eq!(
            DatabaseDriver::MongoDB.select_rows(RowSelection {
                table: TableName::new("shop", "orders"),
                filter: Some("{ paid: true }"),
                order_by: &[],
                limit: 100,
            }),
            Some("db.orders.find({ paid: true }).limit(100)".to_string())
        );
    }

    #[test]
    fn a_table_of_trino_is_named_with_its_catalog_and_its_schema() {
        let name = TableName::new("hive.\"odd.name\"", "orders");
        assert_eq!(
            DatabaseDriver::Trino.preview_query(name, 5).as_deref(),
            Some("SELECT * FROM \"hive\".\"odd.name\".\"orders\" LIMIT 5")
        );
        assert_eq!(DatabaseDriver::Trino.quote_table(name), "\"orders\"");
    }

    #[test]
    fn a_table_of_a_warehouse_is_named_in_full_and_a_string_keeps_its_backslash() {
        let preview = |driver: DatabaseDriver, database: &str| {
            driver.preview_query(TableName::new(database, "orders"), 5)
        };
        assert_eq!(
            preview(DatabaseDriver::Snowflake, "shop.\"odd.name\"").as_deref(),
            Some("SELECT * FROM \"SHOP\".\"odd.name\".\"orders\" LIMIT 5")
        );
        assert_eq!(
            preview(DatabaseDriver::BigQuery, "sales").as_deref(),
            Some("SELECT * FROM `sales`.`orders` LIMIT 5")
        );
        assert_eq!(
            preview(DatabaseDriver::BigQuery, "example.com:data.sales").as_deref(),
            Some("SELECT * FROM `example.com:data`.`sales`.`orders` LIMIT 5")
        );
        assert_eq!(
            DatabaseDriver::Snowflake.quote_string("it's C:\\"),
            "'it''s C:\\\\'"
        );
        assert_eq!(
            DatabaseDriver::BigQuery.quote_string("it's\nC:\\"),
            "'it\\'s\\nC:\\\\'"
        );
    }

    #[test]
    fn a_table_of_duckdb_is_named_with_the_attached_database() {
        let preview =
            |schema: &str| DatabaseDriver::DuckDb.preview_query(TableName::new(schema, "t"), 5);
        assert_eq!(
            preview("main").as_deref(),
            Some("SELECT * FROM \"main\".\"t\" LIMIT 5")
        );
        assert_eq!(
            preview("other.main").as_deref(),
            Some("SELECT * FROM \"other\".\"main\".\"t\" LIMIT 5")
        );
        assert_eq!(
            preview("\"v1.2\".main").as_deref(),
            Some("SELECT * FROM \"v1.2\".\"main\".\"t\" LIMIT 5")
        );
    }

    #[test]
    fn a_query_of_duckdb_that_takes_no_limit_at_its_end_has_no_pages() {
        for query in [
            "SELECT * FROM t USING SAMPLE 10%",
            "WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a",
        ] {
            assert_eq!(
                DatabaseDriver::DuckDb.page_query(query, 100, 0),
                None,
                "{query}"
            );
        }
    }

    #[test]
    fn a_page_of_a_warehouse_query_is_put_at_its_end() {
        for driver in [DatabaseDriver::Snowflake, DatabaseDriver::BigQuery] {
            let page = |query: &str| driver.page_query(query, 100, 200);
            assert_eq!(
                page("SELECT a, 'it\\'s LIMIT' FROM t ORDER BY a; ").as_deref(),
                Some("SELECT a, 'it\\'s LIMIT' FROM t ORDER BY a\nLIMIT 100 OFFSET 200")
            );
            for query in [
                "SELECT a FROM t LIMIT 5",
                "SELECT $$ ' $$",
                "SELECT '''a'b'''",
                "SHOW TABLES",
                "SELECT 'open",
            ] {
                assert_eq!(page(query), None, "{driver}: {query}");
            }
        }
        assert_eq!(
            DatabaseDriver::Snowflake.page_query("SELECT TOP 5 a FROM t", 100, 0),
            None
        );
        assert_eq!(
            DatabaseDriver::BigQuery
                .page_query("SELECT `limit` FROM t # it's all", 100, 0)
                .as_deref(),
            Some("SELECT `limit` FROM t # it's all\nLIMIT 100 OFFSET 0")
        );
        assert_eq!(
            DatabaseDriver::Snowflake
                .page_query("SELECT a FROM t // it's all", 100, 0)
                .as_deref(),
            Some("SELECT a FROM t // it's all\nLIMIT 100 OFFSET 0")
        );
    }

    #[test]
    fn a_graph_is_filtered_and_ordered_by_its_variable() {
        let order_by = [("first name".to_string(), false), ("_id".to_string(), true)];
        let query = |table: &str, filter: Option<&str>| {
            DatabaseDriver::Neo4j.select_rows(RowSelection {
                table: table.into(),
                filter,
                order_by: &order_by,
                limit: 100,
            })
        };
        assert_eq!(
            query("(:Person)", Some("n.age > 3")).as_deref(),
            Some(
                "MATCH (n:`Person`) WHERE n.age > 3 RETURN n ORDER BY n.`first name` DESC, elementId(n) ASC LIMIT 100"
            )
        );
        assert_eq!(
            query("[:KNOWS]", None).as_deref(),
            Some(
                "MATCH ()-[r:`KNOWS`]->() RETURN r ORDER BY r.`first name` DESC, elementId(r) ASC LIMIT 100"
            )
        );
        assert_eq!(
            DatabaseDriver::Neo4j.quote_string("it's a \\"),
            "'it\\'s a \\\\'"
        );
    }

    #[test]
    fn dynamodb_filters_a_table_and_does_not_order_it() {
        fn selection(order_by: &[(String, bool)]) -> RowSelection<'_> {
            RowSelection {
                table: TableName::new("eu-west-1", "orders"),
                filter: Some("total > 10"),
                order_by,
                limit: 100,
            }
        }
        assert_eq!(
            DatabaseDriver::DynamoDb
                .select_rows(selection(&[]))
                .as_deref(),
            Some("SELECT * FROM \"orders\" WHERE total > 10 LIMIT 100")
        );
        assert_eq!(
            DatabaseDriver::DynamoDb.select_rows(selection(&[("total".to_string(), true)])),
            None
        );
    }

    #[test]
    fn influxdb_orders_by_time_only() {
        let ordered = |column: &str| {
            DatabaseDriver::InfluxDb.select_rows(RowSelection {
                table: "cpu".into(),
                filter: None,
                order_by: &[(column.to_string(), false)],
                limit: 10,
            })
        };
        assert_eq!(
            ordered("time").as_deref(),
            Some("SELECT * FROM \"cpu\" ORDER BY \"time\" DESC LIMIT 10")
        );
        assert_eq!(ordered("value"), None);
    }

    #[test]
    fn a_page_of_a_trino_query_keeps_its_own_order() {
        let page = |query: &str| DatabaseDriver::Trino.page_query(query, 100, 200);
        assert_eq!(
            page("SELECT a, ARRAY[']'] FROM t ORDER BY a;").as_deref(),
            Some("SELECT a, ARRAY[']'] FROM t ORDER BY a\nOFFSET 200 LIMIT 100")
        );
        assert_eq!(
            page("SELECT a FROM (SELECT a FROM t LIMIT 5) x").as_deref(),
            Some("SELECT a FROM (SELECT a FROM t LIMIT 5) x\nOFFSET 200 LIMIT 100")
        );
        for query in [
            "SELECT a FROM t LIMIT 5",
            "SELECT a FROM t OFFSET 5",
            "SELECT a FROM t FETCH FIRST 5 ROWS ONLY",
            "SHOW TABLES",
            "SELECT 'open",
        ] {
            assert_eq!(page(query), None, "{query}");
        }
    }

    #[test]
    fn a_search_engine_filters_and_orders_in_the_body_of_the_request() {
        let order_by = [("created".to_string(), false)];
        let request = DatabaseDriver::OpenSearch
            .select_rows(RowSelection {
                table: TableName::new("cluster", "orders"),
                filter: Some("name:\"a b\" AND id:>10"),
                order_by: &order_by,
                limit: 100,
            })
            .expect("a request");
        let (line, body) = request.split_once('\n').expect("a line and a body");
        assert_eq!(line, "GET /orders/_search");
        let body: serde_json::Value = serde_json::from_str(body).expect("the body is JSON");
        assert_eq!(
            body,
            serde_json::json!({
                "size": 100,
                "query": { "query_string": { "query": "name:\"a b\" AND id:>10" } },
                "sort": [{ "created": "desc" }],
            })
        );
    }

    #[test]
    fn a_page_is_cut_around_the_query_where_the_database_has_limit_and_offset() {
        for driver in [
            DatabaseDriver::MySQL,
            DatabaseDriver::MariaDb,
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::YugabyteDb,
            DatabaseDriver::SQLite,
            DatabaseDriver::ClickHouse,
        ] {
            assert_eq!(
                driver
                    .page_query(" SELECT a FROM t ORDER BY a; ", 100, 200)
                    .as_deref(),
                Some(
                    "SELECT * FROM (\nSELECT a FROM t ORDER BY a\n) AS db_client_page LIMIT 100 OFFSET 200"
                )
            );
            assert_eq!(driver.page_query("SHOW TABLES", 100, 0), None);
        }
    }

    #[test]
    fn a_database_without_subqueries_runs_the_query_as_it_is() {
        for driver in DatabaseDriver::ALL {
            // SurrealQL and the queries of a topic take a page at their end.
            if !matches!(
                driver.query_language(),
                QueryLanguage::Sql | QueryLanguage::SurrealQl | QueryLanguage::TopicSelect
            ) {
                assert_eq!(
                    driver.page_query("SELECT * FROM t", 100, 0),
                    None,
                    "{driver}"
                );
            }
        }
        assert_eq!(
            DatabaseDriver::SurrealDb
                .page_query("SELECT * FROM t;", 100, 200)
                .as_deref(),
            Some("SELECT * FROM t\nLIMIT 100 START 200")
        );
    }

    #[test]
    fn a_page_of_a_transact_sql_query_keeps_its_own_order() {
        let page = |query: &str| DatabaseDriver::SqlServer.page_query(query, 100, 200);
        for (query, expected) in [
            (
                "SELECT COUNT(*) FROM t;",
                "SELECT COUNT(*) FROM t\nORDER BY (SELECT NULL) OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "SELECT a FROM t ORDER BY a DESC",
                "SELECT a FROM t ORDER BY a DESC\nOFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS n FROM t",
                "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS n FROM t\nORDER BY (SELECT NULL) OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "WITH x AS (SELECT TOP 5 a FROM t ORDER BY a) SELECT * FROM x",
                "WITH x AS (SELECT TOP 5 a FROM t ORDER BY a) SELECT * FROM x\nORDER BY (SELECT NULL) OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "SELECT a FROM t UNION SELECT a FROM u",
                "SELECT a FROM t UNION SELECT a FROM u\nORDER BY 1 OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "SELECT DISTINCT a FROM t",
                "SELECT DISTINCT a FROM t\nORDER BY 1 OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
            (
                "SELECT [top], 'it''s; order' AS [a]]; union] FROM t -- order by a",
                "SELECT [top], 'it''s; order' AS [a]]; union] FROM t -- order by a\nORDER BY (SELECT NULL) OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY",
            ),
        ] {
            assert_eq!(page(query).as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_transact_sql_query_that_offset_cannot_follow_runs_as_it_is() {
        for query in [
            "SELECT TOP (10) * FROM t",
            "SELECT a FROM t ORDER BY a OFFSET 5 ROWS",
            "SELECT a FROM t FOR JSON AUTO",
            "SELECT a FROM t OPTION (MAXDOP 1)",
            "SELECT a INTO copy FROM t",
            "SELECT 1; SELECT 2",
            "SELECT 'open",
            "SELECT (1",
            "SELECT 1 /* a /* b */",
            "EXEC sp_who",
        ] {
            assert_eq!(
                DatabaseDriver::SqlServer.page_query(query, 100, 0),
                None,
                "{query}"
            );
        }
    }

    #[test]
    fn a_plan_is_asked_for_in_each_dialect() {
        for (driver, plan, analyzed, native, native_analyzed) in [
            (
                DatabaseDriver::MySQL,
                "EXPLAIN FORMAT=TREE SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN FORMAT=JSON SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
            ),
            (
                DatabaseDriver::MariaDb,
                "EXPLAIN FORMAT=JSON SELECT 1",
                Some("ANALYZE FORMAT=JSON SELECT 1"),
                "EXPLAIN FORMAT=JSON SELECT 1",
                Some("ANALYZE FORMAT=JSON SELECT 1"),
            ),
            (
                DatabaseDriver::PostgreSQL,
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN (FORMAT JSON) SELECT 1",
                Some("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"),
            ),
            (
                DatabaseDriver::CockroachDb,
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
            ),
            (
                DatabaseDriver::Trino,
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN (FORMAT JSON) SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
            ),
            (
                DatabaseDriver::Snowflake,
                "EXPLAIN USING TEXT SELECT 1",
                None,
                "EXPLAIN USING JSON SELECT 1",
                None,
            ),
            (
                DatabaseDriver::BigQuery,
                "EXPLAIN SELECT 1",
                None,
                "EXPLAIN SELECT 1",
                None,
            ),
            (
                DatabaseDriver::Neo4j,
                "EXPLAIN SELECT 1",
                Some("PROFILE SELECT 1"),
                "EXPLAIN SELECT 1",
                Some("PROFILE SELECT 1"),
            ),
            (
                DatabaseDriver::SQLite,
                "EXPLAIN QUERY PLAN SELECT 1",
                None,
                "EXPLAIN QUERY PLAN SELECT 1",
                None,
            ),
            (
                DatabaseDriver::ClickHouse,
                "EXPLAIN SELECT 1",
                None,
                "EXPLAIN SELECT 1",
                None,
            ),
            (
                DatabaseDriver::SqlServer,
                "EXPLAIN SELECT 1",
                None,
                "EXPLAIN SELECT 1",
                None,
            ),
            (
                DatabaseDriver::TiDb,
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN FORMAT='tidb_json' SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
            ),
            (
                DatabaseDriver::Databricks,
                "EXPLAIN FORMATTED SELECT 1",
                None,
                "EXPLAIN FORMATTED SELECT 1",
                None,
            ),
            (
                DatabaseDriver::Oracle,
                "EXPLAIN PLAN FOR SELECT 1",
                None,
                "EXPLAIN PLAN FOR SELECT 1",
                None,
            ),
            (
                DatabaseDriver::SapHana,
                "EXPLAIN PLAN FOR SELECT 1",
                None,
                "EXPLAIN PLAN FOR SELECT 1",
                None,
            ),
            (
                DatabaseDriver::DuckDb,
                "EXPLAIN (FORMAT JSON) SELECT 1",
                Some("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"),
                "EXPLAIN (FORMAT JSON) SELECT 1",
                Some("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"),
            ),
            (
                DatabaseDriver::SurrealDb,
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
                "EXPLAIN SELECT 1",
                Some("EXPLAIN ANALYZE SELECT 1"),
            ),
            (
                DatabaseDriver::Couchbase,
                "EXPLAIN SELECT 1",
                Some("PROFILE SELECT 1"),
                "EXPLAIN SELECT 1",
                Some("PROFILE SELECT 1"),
            ),
        ] {
            assert_eq!(driver.explain_query("SELECT 1;").as_deref(), Some(plan));
            assert_eq!(
                driver.explain_analyze_query("SELECT 1;").as_deref(),
                analyzed
            );
            assert_eq!(
                driver.native_explain_query("SELECT 1;").as_deref(),
                Some(native)
            );
            assert_eq!(
                driver.native_explain_analyze_query("SELECT 1;").as_deref(),
                native_analyzed
            );
        }
        for driver in [
            DatabaseDriver::Redis,
            DatabaseDriver::MongoDB,
            DatabaseDriver::Cassandra,
            DatabaseDriver::Aerospike,
            DatabaseDriver::Elasticsearch,
            DatabaseDriver::OpenSearch,
            DatabaseDriver::DynamoDb,
            DatabaseDriver::Valkey,
            DatabaseDriver::Etcd,
        ] {
            assert_eq!(driver.explain_query("SELECT 1"), None, "{driver}");
            assert_eq!(driver.explain_analyze_query("SELECT 1"), None, "{driver}");
        }
    }
}
