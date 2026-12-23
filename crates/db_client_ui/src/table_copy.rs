use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use db_client::TableName;
use db_client::connection::DatabaseDriver;
use db_client::couchbase::{self, NewDocument};
use db_client::provider::{DbProvider, RowSink};
use db_client::schema::ColumnInfo;
use futures::future::BoxFuture;
use gpui::{App, AppContext as _, Task};

const COPY_BATCH_SIZE: usize = 500;

/// A coarse type category a source column's native type is bucketed into
/// before being re-expressed in the target driver's own syntax. Cross-driver
/// type systems don't line up 1:1, so this is deliberately approximate --
/// exact within a driver (see `map_column_type`), best-effort across drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeCategory {
    Integer,
    BigInteger,
    Float,
    Decimal,
    Boolean,
    Date,
    DateTime,
    Text,
    Unknown,
}

fn categorize(source_type: &str) -> TypeCategory {
    let lower = source_type.to_ascii_lowercase();
    if lower.contains("bigint") {
        TypeCategory::BigInteger
    } else if lower.contains("int") {
        TypeCategory::Integer
    } else if lower.contains("bool") {
        TypeCategory::Boolean
    } else if lower.contains("double") || lower.contains("float") || lower.contains("real") {
        TypeCategory::Float
    } else if lower.contains("decimal") || lower.contains("numeric") {
        TypeCategory::Decimal
    } else if lower.contains("timestamp") || lower.contains("datetime") {
        TypeCategory::DateTime
    } else if lower == "date" {
        TypeCategory::Date
    } else if lower.contains("char") || lower.contains("text") || lower.contains("clob") {
        TypeCategory::Text
    } else {
        TypeCategory::Unknown
    }
}

fn type_for_category(target: DatabaseDriver, category: TypeCategory) -> &'static str {
    match target {
        DatabaseDriver::PostgreSQL
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double precision",
            TypeCategory::Decimal => "numeric",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "text",
        },
        DatabaseDriver::MySQL
        | DatabaseDriver::MariaDb
        | DatabaseDriver::TiDb
        | DatabaseDriver::SingleStore => match category {
            TypeCategory::Integer => "int",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "tinyint(1)",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "datetime",
            TypeCategory::Text | TypeCategory::Unknown => "text",
        },
        DatabaseDriver::SQLite => match category {
            TypeCategory::Integer | TypeCategory::BigInteger | TypeCategory::Boolean => "integer",
            TypeCategory::Float | TypeCategory::Decimal => "real",
            TypeCategory::Date
            | TypeCategory::DateTime
            | TypeCategory::Text
            | TypeCategory::Unknown => "text",
        },
        // `text` keeps only what the database's code page has, and `real` only
        // seven digits.
        DatabaseDriver::SqlServer => match category {
            TypeCategory::Integer => "int",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "float",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "bit",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "datetime2",
            TypeCategory::Text | TypeCategory::Unknown => "nvarchar(max)",
        },
        DatabaseDriver::Trino => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "varchar",
        },
        DatabaseDriver::Snowflake => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "float",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp_ntz",
            TypeCategory::Text | TypeCategory::Unknown => "varchar",
        },
        DatabaseDriver::BigQuery => match category {
            TypeCategory::Integer | TypeCategory::BigInteger => "INT64",
            TypeCategory::Float => "FLOAT64",
            TypeCategory::Decimal => "NUMERIC",
            TypeCategory::Boolean => "BOOL",
            TypeCategory::Date => "DATE",
            TypeCategory::DateTime => "DATETIME",
            TypeCategory::Text | TypeCategory::Unknown => "STRING",
        },
        DatabaseDriver::StarRocks | DatabaseDriver::Doris => match category {
            TypeCategory::Integer => "int",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "datetime",
            TypeCategory::Text | TypeCategory::Unknown => "string",
        },
        // `text` is a `varchar(256)` there.
        DatabaseDriver::Redshift => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double precision",
            TypeCategory::Decimal => "numeric(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "varchar(65535)",
        },
        DatabaseDriver::QuestDb => match category {
            TypeCategory::Integer => "int",
            TypeCategory::BigInteger => "long",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "double",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "varchar",
        },
        DatabaseDriver::Databricks => match category {
            TypeCategory::Integer => "int",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "string",
        },
        DatabaseDriver::SapHana => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "nclob",
        },
        // `boolean` is there from version 23 on.
        DatabaseDriver::Oracle => match category {
            TypeCategory::Integer => "number(10)",
            TypeCategory::BigInteger => "number(19)",
            TypeCategory::Float => "binary_double",
            TypeCategory::Decimal => "number(18,4)",
            TypeCategory::Boolean => "number(1)",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "clob",
        },
        DatabaseDriver::DuckDb => match category {
            TypeCategory::Integer => "integer",
            TypeCategory::BigInteger => "bigint",
            TypeCategory::Float => "double",
            TypeCategory::Decimal => "decimal(18,4)",
            TypeCategory::Boolean => "boolean",
            TypeCategory::Date => "date",
            TypeCategory::DateTime => "timestamp",
            TypeCategory::Text | TypeCategory::Unknown => "varchar",
        },
        DatabaseDriver::ClickHouse
        | DatabaseDriver::Redis
        | DatabaseDriver::MongoDB
        | DatabaseDriver::Cassandra
        | DatabaseDriver::Aerospike
        | DatabaseDriver::Elasticsearch
        | DatabaseDriver::OpenSearch
        | DatabaseDriver::Neo4j
        | DatabaseDriver::DynamoDb
        | DatabaseDriver::InfluxDb
        | DatabaseDriver::Valkey
        | DatabaseDriver::Kafka
        | DatabaseDriver::Couchbase
        | DatabaseDriver::SurrealDb
        | DatabaseDriver::Etcd => "text",
    }
}

/// Maps `source_type` (as reported by the source driver's introspection) to
/// the closest equivalent type in `target`'s own SQL dialect. Returns the
/// mapped type and whether the mapping is a known-good equivalence (`true`)
/// or a generic fallback the caller should warn about (`false`).
///
/// A same-driver copy always passes the source type through unchanged and
/// exact -- the common case, and the only one that is guaranteed lossless.
pub fn map_column_type(
    source: DatabaseDriver,
    target: DatabaseDriver,
    source_type: &str,
) -> (String, bool) {
    if source == target {
        return (source_type.to_string(), true);
    }
    let category = match source_type.to_ascii_lowercase().as_str() {
        "bit" if source == DatabaseDriver::SqlServer => TypeCategory::Boolean,
        "money" | "smallmoney" if source == DatabaseDriver::SqlServer => TypeCategory::Decimal,
        _ => categorize(source_type),
    };
    let mapped = type_for_category(target, category);
    (mapped.to_string(), category != TypeCategory::Unknown)
}

/// Generates a `CREATE TABLE` statement for `target` from `columns`, mapping
/// each column's type from `source`. Returns the statement plus one warning
/// string per column whose type fell back to a generic mapping.
pub fn generate_create_table_sql<'a>(
    source: DatabaseDriver,
    target: DatabaseDriver,
    table: impl Into<TableName<'a>>,
    columns: &[ColumnInfo],
) -> (String, Vec<String>) {
    let table = table.into();
    if target == DatabaseDriver::Couchbase {
        // A collection has no columns to declare.
        let sql = format!("CREATE COLLECTION {}", target.quote_table(table));
        return (sql, Vec::new());
    }
    let mut warnings = Vec::new();
    let column_defs = columns
        .iter()
        .map(|column| {
            let (mapped_type, exact) = map_column_type(source, target, &column.data_type);
            if !exact {
                warnings.push(format!(
                    "Column \"{}\" ({}) has no exact {target} equivalent -- using \"{mapped_type}\".",
                    column.name, column.data_type
                ));
            }
            let nullable = if column.is_nullable { "" } else { " NOT NULL" };
            format!(
                "{} {mapped_type}{nullable}",
                target.quote_identifier(&column.name)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!("CREATE TABLE {} ({column_defs})", target.quote_table(table));
    if target == DatabaseDriver::Doris {
        // Without the property the first columns become the key, and text cannot be in one.
        sql.push_str(
            " DISTRIBUTED BY RANDOM BUCKETS AUTO \
             PROPERTIES (\"enable_duplicate_without_keys_by_default\" = \"true\")",
        );
    }
    (sql, warnings)
}

/// Whether `existing`'s columns look compatible enough with `source`'s to
/// safely copy rows into (same count and, position-for-position, the same
/// names) -- not a type check, since cross-driver type names never match
/// exactly by design.
pub fn columns_look_compatible(source: &[ColumnInfo], existing: &[ColumnInfo]) -> bool {
    source.len() == existing.len()
        && source
            .iter()
            .zip(existing)
            .all(|(a, b)| a.name.eq_ignore_ascii_case(&b.name))
}

/// Builds one multi-row `INSERT` statement covering every row in `rows`
/// (callers are expected to pass one already-sized batch, not the whole
/// table, so a single statement never grows unbounded).
pub fn build_copy_insert_statement<'a>(
    target: DatabaseDriver,
    table: impl Into<TableName<'a>>,
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Option<String> {
    if rows.is_empty() || columns.is_empty() {
        return None;
    }
    if target == DatabaseDriver::Couchbase {
        let documents: Vec<NewDocument> = rows
            .iter()
            .map(|row| NewDocument::from_row(columns, row))
            .collect();
        let table = target.quote_table(table);
        return Some(couchbase::insert_statement(&table, &documents));
    }
    let columns_sql = columns
        .iter()
        .map(|name| target.quote_identifier(name))
        .collect::<Vec<_>>()
        .join(", ");
    let value_groups = rows
        .iter()
        .map(|row| {
            let cells = row
                .iter()
                .map(|cell| match cell {
                    Some(value) => target.quote_string(value),
                    None => "NULL".to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("({cells})")
        })
        .collect::<Vec<_>>();
    Some(format!(
        "INSERT INTO {} ({columns_sql}) {}",
        target.quote_table(table),
        target.inserted_rows(&value_groups)
    ))
}

/// Which cell of a streamed document belongs to which column of the target. The
/// columns of a collection are worked out from a sample of it, so documents come with
/// others, in another order.
struct DocumentLayout {
    wanted: Vec<String>,
    found: Vec<String>,
}

impl DocumentLayout {
    fn in_wanted_order(&self, row: &[Option<String>]) -> Result<Vec<Option<String>>> {
        let mut cells = vec![None; self.wanted.len()];
        for (name, cell) in self.found.iter().zip(row) {
            let place = self.wanted.iter().position(|wanted| wanted == name);
            match place.and_then(|place| cells.get_mut(place)) {
                Some(place) => *place = cell.clone(),
                None if cell.is_none() => {}
                None => anyhow::bail!(
                    "a document has a field that the sample of the collection did not show (`{name}`), so it has no column to be copied to"
                ),
            }
        }
        Ok(cells)
    }
}

/// Collects streamed source rows into fixed-size batches and hands them to the
/// target connection over a channel. The streaming query and the target inserts
/// progress together inside one task (see `spawn_table_copy`), so a full channel
/// is waited for in `ready_for_more` and never in `write_row`: blocking the
/// thread there would also stop the inserts that empty the channel.
struct TableCopySink {
    documents: Option<DocumentLayout>,
    buffer: Vec<Vec<Option<String>>>,
    full_batches: VecDeque<Vec<Vec<Option<String>>>>,
    sender: smol::channel::Sender<Vec<Vec<Option<String>>>>,
    cancelled: Arc<AtomicBool>,
}

impl TableCopySink {
    async fn send_full_batches(&mut self) -> Result<()> {
        while let Some(batch) = self.full_batches.pop_front() {
            self.sender
                .send(batch)
                .await
                .map_err(|_| anyhow::anyhow!("target insert task is no longer receiving"))?;
        }
        Ok(())
    }

    async fn finish(mut self) -> Result<()> {
        if !self.buffer.is_empty() {
            self.full_batches
                .push_back(std::mem::take(&mut self.buffer));
        }
        self.send_full_batches().await
    }
}

impl RowSink for TableCopySink {
    fn write_columns(&mut self, columns: &[String]) -> Result<()> {
        if let Some(documents) = &mut self.documents {
            documents.found = columns.to_vec();
        }
        Ok(())
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            anyhow::bail!("table copy cancelled");
        }
        self.buffer.push(match &self.documents {
            Some(documents) => documents.in_wanted_order(row)?,
            None => row.to_vec(),
        });
        if self.buffer.len() >= COPY_BATCH_SIZE {
            self.full_batches
                .push_back(std::mem::take(&mut self.buffer));
        }
        Ok(())
    }

    fn ready_for_more(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.send_full_batches())
    }
}

/// Copies every row of `source_table` (on `source_provider`) into
/// `target_table` (on `target_provider`), streaming through a bounded
/// channel so the full result set is never held in memory. If
/// `existing_target_columns` is `None`, a `CREATE TABLE` is issued first
/// (type-mapped from `source_driver` to `target_driver`); if `Some`, the
/// table is assumed to already exist and rows are inserted directly.
/// Cancelling stops issuing further inserts but does not undo rows already
/// written -- unlike a partial exported file, a partial copy of live data in
/// another connection is not something this action silently reverts.
#[allow(clippy::too_many_arguments)]
pub fn spawn_table_copy(
    source_provider: Arc<dyn DbProvider>,
    source_database: String,
    source_table: String,
    source_driver: DatabaseDriver,
    source_columns: Vec<ColumnInfo>,
    target_provider: Arc<dyn DbProvider>,
    target_database: String,
    target_table: String,
    target_driver: DatabaseDriver,
    existing_target_columns: Option<Vec<ColumnInfo>>,
    cancelled: Arc<AtomicBool>,
    cx: &App,
) -> Task<Result<u64, String>> {
    cx.background_spawn(async move {
        if let Some(existing) = &existing_target_columns {
            if !columns_look_compatible(&source_columns, existing) {
                return Err(format!(
                    "\"{target_table}\" already exists with a different column layout \
                     ({} column(s) vs {} on the source) -- copy aborted rather than risk \
                     writing rows into the wrong columns.",
                    existing.len(),
                    source_columns.len()
                ));
            }
        } else {
            let (create_sql, _warnings) = generate_create_table_sql(
                source_driver,
                target_driver,
                TableName::new(&target_database, &target_table),
                &source_columns,
            );
            target_provider
                .execute_query(&target_database, &create_sql)
                .await
                .map_err(|error| error.to_string())?;
        }

        // Cells would lose what tells the values of a document apart.
        let copies_documents = source_driver == DatabaseDriver::Couchbase
            && target_driver == DatabaseDriver::Couchbase;
        let column_names: Vec<String> = if copies_documents {
            [couchbase::KEY_COLUMN, couchbase::DOCUMENT_COLUMN]
                .map(str::to_string)
                .to_vec()
        } else {
            source_columns.iter().map(|c| c.name.clone()).collect()
        };
        let (sender, receiver) = smol::channel::bounded(4);
        let mut sink = TableCopySink {
            documents: (source_driver == DatabaseDriver::Couchbase).then(|| DocumentLayout {
                wanted: column_names.clone(),
                found: Vec::new(),
            }),
            buffer: Vec::new(),
            full_batches: VecDeque::new(),
            sender,
            cancelled: cancelled.clone(),
        };

        let source = TableName::new(&source_database, &source_table);
        let select_sql = if copies_documents {
            couchbase::select_documents_statement(&source_driver.quote_table(source))
        } else if source_driver == DatabaseDriver::Couchbase {
            couchbase::select_all_statement(&source_driver.quote_table(source))
        } else {
            format!("SELECT * FROM {}", source_driver.quote_table(source))
        };
        let producer = async move {
            source_provider
                .execute_query_streaming(&source_database, &select_sql, &mut sink)
                .await
                .map_err(|error| error.to_string())?;
            sink.finish().await.map_err(|error| error.to_string())
        };
        let consumer = async move {
            let mut total = 0u64;
            while let Ok(batch) = receiver.recv().await {
                let Some(statement) = build_copy_insert_statement(
                    target_driver,
                    TableName::new(&target_database, &target_table),
                    &column_names,
                    &batch,
                ) else {
                    continue;
                };
                target_provider
                    .execute_query(&target_database, &statement)
                    .await
                    .map_err(|error| error.to_string())?;
                total += batch.len() as u64;
            }
            Ok::<u64, String>(total)
        };

        let (produced, consumed) = futures::join!(producer, consumer);
        // A failed insert also ends the producer, whose error then only says that
        // nobody was receiving, so the insert's own error goes first.
        let total = consumed?;
        produced?;
        Ok(total)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_client::schema::{DatabaseInfo, QueryResult, TableInfo};

    fn column(name: &str, data_type: &str, is_nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: data_type.to_string(),
            is_nullable,
            column_key: None,
            default_value: None,
            extra: String::new(),
        }
    }

    #[test]
    fn a_table_copied_to_sql_server_keeps_its_text_and_its_precision() {
        let types = |source: &str| {
            map_column_type(
                DatabaseDriver::PostgreSQL,
                DatabaseDriver::SqlServer,
                source,
            )
            .0
        };
        assert_eq!(types("text"), "nvarchar(max)");
        assert_eq!(types("jsonb"), "nvarchar(max)");
        assert_eq!(types("boolean"), "bit");
        assert_eq!(types("timestamp without time zone"), "datetime2");
        assert_eq!(types("double precision"), "float");
        assert_eq!(
            build_copy_insert_statement(
                DatabaseDriver::SqlServer,
                "people",
                &["name".to_string()],
                &[vec![Some("Zoë".to_string())], vec![Some("Ann".to_string())]],
            )
            .as_deref(),
            Some("INSERT INTO [people] ([name]) VALUES (N'Zoë'), ('Ann')")
        );
    }

    #[test]
    fn a_table_copied_from_sql_server_keeps_its_flags_and_money() {
        for (source, expected) in [("bit", "boolean"), ("money", "numeric")] {
            assert_eq!(
                map_column_type(
                    DatabaseDriver::SqlServer,
                    DatabaseDriver::PostgreSQL,
                    source
                ),
                (expected.to_string(), true)
            );
        }
    }

    #[test]
    fn a_compatible_database_takes_the_types_of_the_one_it_follows() {
        for source in ["bigint", "varchar(20)", "timestamp", "numeric(10,2)"] {
            assert_eq!(
                map_column_type(DatabaseDriver::SQLite, DatabaseDriver::MariaDb, source),
                map_column_type(DatabaseDriver::SQLite, DatabaseDriver::MySQL, source)
            );
            assert_eq!(
                map_column_type(DatabaseDriver::SQLite, DatabaseDriver::CockroachDb, source),
                map_column_type(DatabaseDriver::SQLite, DatabaseDriver::PostgreSQL, source)
            );
        }
    }

    #[test]
    fn same_driver_copy_passes_types_through_unchanged() {
        let (mapped, exact) =
            map_column_type(DatabaseDriver::MySQL, DatabaseDriver::MySQL, "varchar(255)");
        assert_eq!(mapped, "varchar(255)");
        assert!(exact);
    }

    #[test]
    fn cross_driver_common_types_map_to_known_equivalents() {
        let (mapped, exact) =
            map_column_type(DatabaseDriver::MySQL, DatabaseDriver::PostgreSQL, "int(11)");
        assert_eq!(mapped, "integer");
        assert!(exact);

        let (mapped, exact) = map_column_type(
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::MySQL,
            "timestamp",
        );
        assert_eq!(mapped, "datetime");
        assert!(exact);
    }

    #[test]
    fn unrecognized_type_falls_back_to_text_and_is_flagged() {
        let (mapped, exact) =
            map_column_type(DatabaseDriver::PostgreSQL, DatabaseDriver::MySQL, "jsonb");
        assert_eq!(mapped, "text");
        assert!(
            !exact,
            "an unmapped type must be reported as a fallback, not silently exact"
        );
    }

    #[test]
    fn create_table_sql_quotes_identifiers_and_marks_nullability() {
        let columns = vec![
            column("id", "int", false),
            column("name", "varchar(255)", true),
        ];
        let (sql, warnings) = generate_create_table_sql(
            DatabaseDriver::MySQL,
            DatabaseDriver::MySQL,
            "people",
            &columns,
        );
        assert_eq!(
            sql,
            "CREATE TABLE `people` (`id` int NOT NULL, `name` varchar(255))"
        );
        assert!(warnings.is_empty(), "a same-driver copy must never warn");
    }

    #[test]
    fn a_table_created_in_doris_says_how_it_is_distributed() {
        let columns = [column("name", "varchar(20)", true)];
        let sql =
            |target| generate_create_table_sql(DatabaseDriver::MySQL, target, "people", &columns).0;
        assert_eq!(
            sql(DatabaseDriver::Doris),
            "CREATE TABLE `people` (`name` string) DISTRIBUTED BY RANDOM BUCKETS AUTO \
             PROPERTIES (\"enable_duplicate_without_keys_by_default\" = \"true\")"
        );
        assert_eq!(
            sql(DatabaseDriver::StarRocks),
            "CREATE TABLE `people` (`name` string)"
        );
    }

    #[test]
    fn create_table_sql_warns_on_fallback_types() {
        let columns = vec![column("payload", "jsonb", true)];
        let (_, warnings) = generate_create_table_sql(
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::MySQL,
            "events",
            &columns,
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("payload"));
    }

    #[test]
    fn compatible_columns_require_same_count_and_names_in_order() {
        let source = vec![column("id", "int", false), column("name", "text", true)];
        let same = vec![
            column("id", "integer", false),
            column("name", "varchar", true),
        ];
        assert!(columns_look_compatible(&source, &same));

        let reordered = vec![column("name", "text", true), column("id", "int", false)];
        assert!(!columns_look_compatible(&source, &reordered));

        let fewer = vec![column("id", "int", false)];
        assert!(!columns_look_compatible(&source, &fewer));
    }

    #[test]
    fn a_table_becomes_a_collection_of_documents() {
        let target = DatabaseDriver::Couchbase;
        let columns = [column("id", "int", false), column("name", "text", true)];
        assert_eq!(
            generate_create_table_sql(DatabaseDriver::MySQL, target, "people", &columns).0,
            "CREATE COLLECTION `people`"
        );
        assert_eq!(
            build_copy_insert_statement(
                target,
                "people",
                &["id".to_string(), "name".to_string()],
                &[vec![Some("1".to_string()), None]],
            )
            .as_deref(),
            Some("INSERT INTO `people` (KEY, VALUE) VALUES (UUID(), {'id': 1})")
        );
    }

    #[test]
    fn documents_are_copied_by_the_names_of_their_fields() {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let layout = DocumentLayout {
            wanted: names(&["META().id", "a", "b"]),
            found: names(&["META().id", "b", "_other_fields"]),
        };
        let cell = |text: &str| Some(text.to_string());
        assert_eq!(
            layout
                .in_wanted_order(&[cell("k"), cell("1"), None])
                .expect("every field has its column"),
            [cell("k"), None, cell("1")]
        );
        let error = layout
            .in_wanted_order(&[cell("k"), None, cell("{\"c\":1}")])
            .expect_err("a field would be lost");
        assert!(error.to_string().contains("did not show"), "{error}");
    }

    #[test]
    fn insert_statement_quotes_strings_and_uses_null_for_none() {
        let rows = vec![
            vec![Some("1".to_string()), Some("O'Brien".to_string())],
            vec![Some("2".to_string()), None],
        ];
        let statement = build_copy_insert_statement(
            DatabaseDriver::PostgreSQL,
            "people",
            &["id".to_string(), "name".to_string()],
            &rows,
        )
        .expect("non-empty rows must produce a statement");
        assert_eq!(
            statement,
            "INSERT INTO \"people\" (\"id\", \"name\") VALUES ('1', 'O''Brien'), ('2', NULL)"
        );
    }

    #[test]
    fn insert_statement_is_none_for_an_empty_batch() {
        assert!(
            build_copy_insert_statement(DatabaseDriver::MySQL, "t", &["id".to_string()], &[])
                .is_none()
        );
    }

    struct RecordingProvider {
        rows: Vec<Vec<Option<String>>>,
        inserted: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl DbProvider for RecordingProvider {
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
        async fn execute_query(&self, _database: &str, sql: &str) -> Result<QueryResult> {
            anyhow::ensure!(
                !sql.starts_with("INSERT INTO `full_table`"),
                "the disk is full"
            );
            self.inserted.lock().unwrap().push(sql.to_string());
            Ok(QueryResult {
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
        async fn execute_query_streaming(
            &self,
            _database: &str,
            _sql: &str,
            sink: &mut dyn RowSink,
        ) -> Result<u64> {
            sink.write_columns(&["id".to_string()])?;
            for row in &self.rows {
                sink.write_row(row)?;
            }
            Ok(self.rows.len() as u64)
        }
    }

    #[gpui::test]
    async fn spawn_table_copy_creates_the_table_then_batches_every_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let rows: Vec<Vec<Option<String>>> = (0..1200).map(|i| vec![Some(i.to_string())]).collect();
        let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: rows.clone(),
            inserted: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: Vec::new(),
            inserted: inserted.clone(),
        });
        let cancelled = Arc::new(AtomicBool::new(false));

        let task = cx.update(|cx| {
            spawn_table_copy(
                source,
                "src_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                vec![column("id", "int", false)],
                target,
                "dst_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                None,
                cancelled,
                cx,
            )
        });
        let total = task.await.expect("copy must succeed");
        assert_eq!(total, 1200);

        let statements = inserted.lock().unwrap().clone();
        assert_eq!(statements[0], "CREATE TABLE `people` (`id` int NOT NULL)");
        let insert_statements = &statements[1..];
        assert_eq!(
            insert_statements.len(),
            3,
            "1200 rows at a 500-row batch size must produce 3 INSERTs (500, 500, 200)"
        );
        assert!(insert_statements[0].contains("VALUES"));
    }

    fn copy_many_rows(
        rows: usize,
        target_table: &str,
        inserted: Arc<std::sync::Mutex<Vec<String>>>,
        cx: &mut gpui::TestAppContext,
    ) -> Task<Result<u64, String>> {
        let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: (0..rows).map(|row| vec![Some(row.to_string())]).collect(),
            inserted: Arc::default(),
        });
        let target: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: Vec::new(),
            inserted,
        });
        cx.update(|cx| {
            spawn_table_copy(
                source,
                "src_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                vec![column("id", "int", false)],
                target,
                "dst_db".to_string(),
                target_table.to_string(),
                DatabaseDriver::MySQL,
                Some(vec![column("id", "int", false)]),
                Arc::new(AtomicBool::new(false)),
                cx,
            )
        })
    }

    #[gpui::test]
    async fn a_copy_larger_than_the_channel_finishes_in_order(cx: &mut gpui::TestAppContext) {
        let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let total = copy_many_rows(5_100, "people", inserted.clone(), cx)
            .await
            .expect("copy must succeed");
        assert_eq!(total, 5_100);
        let statements = inserted.lock().unwrap().clone();
        assert_eq!(statements.len(), 11);
        for (batch, statement) in statements.iter().enumerate() {
            let first = format!("VALUES ('{}')", batch * COPY_BATCH_SIZE);
            assert!(statement.contains(&first), "batch {batch} is out of order");
        }
    }

    #[gpui::test]
    async fn nothing_is_copied_into_a_read_only_connection(cx: &mut gpui::TestAppContext) {
        for existing_columns in [None, Some(vec![column("id", "int", false)])] {
            let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
                rows: vec![vec![Some("1".to_string())]],
                inserted: Arc::default(),
            });
            let target: Arc<dyn DbProvider> = Arc::new(db_client::ReadOnlyProvider::new(Arc::new(
                RecordingProvider {
                    rows: Vec::new(),
                    inserted: inserted.clone(),
                },
            )));
            cx.update(|cx| {
                spawn_table_copy(
                    source,
                    "src_db".to_string(),
                    "people".to_string(),
                    DatabaseDriver::MySQL,
                    vec![column("id", "int", false)],
                    target,
                    "dst_db".to_string(),
                    "people".to_string(),
                    DatabaseDriver::MySQL,
                    existing_columns,
                    Arc::new(AtomicBool::new(false)),
                    cx,
                )
            })
            .await
            .expect_err("the target does not write");
            assert!(inserted.lock().unwrap().is_empty());
        }
    }

    #[gpui::test]
    async fn a_failed_insert_is_reported_in_the_words_of_the_target(cx: &mut gpui::TestAppContext) {
        let error = copy_many_rows(5_100, "full_table", Arc::default(), cx)
            .await
            .expect_err("the target refuses the rows");
        assert_eq!(error, "the disk is full");
    }

    #[gpui::test]
    async fn spawn_table_copy_skips_create_table_when_columns_already_match(
        cx: &mut gpui::TestAppContext,
    ) {
        let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: vec![vec![Some("1".to_string())]],
            inserted: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: Vec::new(),
            inserted: inserted.clone(),
        });
        let cancelled = Arc::new(AtomicBool::new(false));

        let task = cx.update(|cx| {
            spawn_table_copy(
                source,
                "src_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                vec![column("id", "int", false)],
                target,
                "dst_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                Some(vec![column("id", "int", false)]),
                cancelled,
                cx,
            )
        });
        task.await.expect("copy must succeed");

        let statements = inserted.lock().unwrap().clone();
        assert_eq!(
            statements.len(),
            1,
            "no CREATE TABLE when columns already match"
        );
        assert!(statements[0].starts_with("INSERT INTO"));
    }

    #[gpui::test]
    async fn spawn_table_copy_rejects_an_incompatible_existing_table(
        cx: &mut gpui::TestAppContext,
    ) {
        let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: vec![vec![Some("1".to_string())]],
            inserted: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: Vec::new(),
            inserted: inserted.clone(),
        });
        let cancelled = Arc::new(AtomicBool::new(false));

        let task = cx.update(|cx| {
            spawn_table_copy(
                source,
                "src_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                vec![column("id", "int", false)],
                target,
                "dst_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                Some(vec![
                    column("id", "int", false),
                    column("extra", "text", true),
                ]),
                cancelled,
                cx,
            )
        });
        let error = task
            .await
            .expect_err("mismatched column count must be rejected");
        assert!(error.contains("different column layout"));
        assert!(
            inserted.lock().unwrap().is_empty(),
            "must not have inserted anything"
        );
    }

    #[gpui::test]
    async fn cancelling_mid_copy_stops_issuing_further_inserts(cx: &mut gpui::TestAppContext) {
        let rows: Vec<Vec<Option<String>>> = (0..2000).map(|i| vec![Some(i.to_string())]).collect();
        let source: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows,
            inserted: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let inserted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let target: Arc<dyn DbProvider> = Arc::new(RecordingProvider {
            rows: Vec::new(),
            inserted: inserted.clone(),
        });
        let cancelled = Arc::new(AtomicBool::new(true));

        let task = cx.update(|cx| {
            spawn_table_copy(
                source,
                "src_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                vec![column("id", "int", false)],
                target,
                "dst_db".to_string(),
                "people".to_string(),
                DatabaseDriver::MySQL,
                Some(vec![column("id", "int", false)]),
                cancelled,
                cx,
            )
        });
        let error = task
            .await
            .expect_err("a cancelled copy must report failure");
        assert!(error.contains("cancelled"));
        assert!(
            inserted.lock().unwrap().is_empty(),
            "a copy cancelled before it starts must not have inserted any rows"
        );
    }
}
