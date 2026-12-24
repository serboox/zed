use crate::connection::DatabaseDriver;
use crate::schema::{ColumnInfo, FkInfo, ForeignKey, ProcedureInfo, ProcedureKind, UNENFORCED_KEY};

/// One row as the server prints it over the simple query protocol.
pub(crate) type TextRow = Vec<Option<String>>;

pub(crate) fn cell(row: &TextRow, index: usize) -> Option<&str> {
    row.get(index).and_then(|value| value.as_deref())
}

/// The text of a cell without the spaces that a `character(n)` is filled up with.
pub(crate) fn trimmed(row: &TextRow, index: usize) -> &str {
    cell(row, index).unwrap_or_default().trim_end()
}

fn is_true(row: &TextRow, index: usize) -> bool {
    matches!(cell(row, index), Some("t" | "true"))
}

/// Quotes an identifier the way the server would, doubling any quote inside it
/// so that a name holding one cannot end the quoting early.
pub(crate) fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Quotes a string literal, doubling any apostrophe inside it.
pub(crate) fn quoted_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// What answers on the other side. All of these speak PostgreSQL's protocol, and a
/// connection saved as one of them may well lead to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Server {
    pub(crate) driver: DatabaseDriver,
    /// The version of PostgreSQL that the server's catalogue is that of.
    pub(crate) catalog: (u32, u32),
}

impl Server {
    /// What to go by where the server does not say its version.
    pub(crate) fn assumed(driver: DatabaseDriver) -> Self {
        let catalog = match driver {
            DatabaseDriver::Redshift => (8, 0),
            DatabaseDriver::Greenplum => (9, 4),
            DatabaseDriver::YugabyteDb => (11, 2),
            _ => (12, 0),
        };
        Self { driver, catalog }
    }

    /// Reads the answer to `SELECT version()`. The extension that makes
    /// PostgreSQL a TimescaleDB is not in it.
    pub(crate) fn from_version(version: &str) -> Self {
        let lower = version.to_lowercase();
        let has = |mark: &str| lower.contains(mark);
        let driver = if has("cockroachdb") {
            DatabaseDriver::CockroachDb
        } else if has("redshift") {
            DatabaseDriver::Redshift
        } else if has("questdb") {
            DatabaseDriver::QuestDb
        } else if has("-yb-") {
            DatabaseDriver::YugabyteDb
        } else if ["greenplum", "greengage", "warehousepg", "cloudberry"]
            .into_iter()
            .any(has)
        {
            DatabaseDriver::Greenplum
        } else {
            DatabaseDriver::PostgreSQL
        };
        let catalog = lower
            .strip_prefix("postgresql ")
            .and_then(leading_version)
            .unwrap_or(Self::assumed(driver).catalog);
        Self { driver, catalog }
    }

    pub(crate) fn is(self, driver: DatabaseDriver) -> bool {
        self.driver == driver
    }

    /// Whether statements go over the simple query protocol only. QuestDB runs some
    /// of its commands while it prepares them, and sqlx looks up the types and the
    /// columns of a prepared statement with queries that Redshift has no catalogue for.
    pub(crate) fn takes_plain_statements(self) -> bool {
        matches!(
            self.driver,
            DatabaseDriver::QuestDb | DatabaseDriver::Redshift
        )
    }

    /// Whether the tree is read from `pg_class`. `information_schema` leaves out
    /// materialized views, and in the older versions every schema of another owner.
    pub(crate) fn lists_relations(self) -> bool {
        matches!(
            self.driver,
            DatabaseDriver::TimescaleDb | DatabaseDriver::YugabyteDb | DatabaseDriver::Greenplum
        )
    }

    pub(crate) fn has_transactions(self) -> bool {
        !self.is(DatabaseDriver::QuestDb)
    }

    pub(crate) fn has_procedure_kinds(self) -> bool {
        self.catalog >= (11, 0)
    }

    pub(crate) fn has_sequence_view(self) -> bool {
        self.catalog >= (10, 0)
    }

    pub(crate) fn has_identity_columns(self) -> bool {
        self.catalog >= (10, 0)
    }

    /// Whether the server gives up on a transaction that nobody continues.
    pub(crate) fn has_idle_transaction_guard(self) -> bool {
        self.has_transactions() && !self.is(DatabaseDriver::Redshift) && self.catalog >= (9, 6)
    }
}

/// `9.4.26 (Greenplum ...` is `(9, 4)`, `15.2-yb-2025.1` is `(15, 2)`.
fn leading_version(text: &str) -> Option<(u32, u32)> {
    let numbers: Vec<u32> = text
        .split(|character: char| !character.is_ascii_digit() && character != '.')
        .next()?
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect();
    Some((*numbers.first()?, numbers.get(1).copied().unwrap_or(0)))
}

/// The database a connection goes to where it names none.
pub(crate) fn default_database(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::QuestDb => "qdb",
        DatabaseDriver::YugabyteDb => "yugabyte",
        DatabaseDriver::Redshift => "dev",
        _ => "postgres",
    }
}

/// What a failed connection to `driver` may need besides the server's own words.
pub(crate) fn connection_advice(driver: DatabaseDriver, error: &str) -> Option<&'static str> {
    if driver == DatabaseDriver::Redshift && error.contains("authentication method") {
        return Some(
            "Amazon Redshift asks for the SHA-256 form of its password check, which this client \
             does not have. A user whose password is stored as MD5 can connect: \
             ALTER USER name PASSWORD 'md5...'",
        );
    }
    if driver == DatabaseDriver::QuestDb && error.contains("TLS") {
        return Some("The open source QuestDB has no TLS on this port: turn TLS off");
    }
    None
}

/// The text behind the comments in front of a statement.
pub(crate) fn after_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        let behind = if let Some(comment) = rest.strip_prefix("--") {
            comment.split_once('\n').map(|(_, behind)| behind)
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.split_once("*/").map(|(_, behind)| behind)
        } else {
            return rest;
        };
        rest = behind.unwrap_or_default().trim_start();
    }
}

/// QuestDB takes a table's name for a query of all of it, `trades LATEST ON ts
/// PARTITION BY symbol`, so there a read is whatever does not begin with a command.
pub(crate) fn questdb_reads(sql: &str) -> bool {
    const COMMANDS: &[&str] = &[
        "INSERT",
        "UPDATE",
        "CREATE",
        "ALTER",
        "DROP",
        "TRUNCATE",
        "RENAME",
        "REINDEX",
        "VACUUM",
        "SET",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "CANCEL",
        "BACKUP",
        "CHECKPOINT",
        "SNAPSHOT",
        "REFRESH",
        "GRANT",
        "REVOKE",
        "ADD",
        "REMOVE",
        "ASSUME",
        "EXIT",
        "COMPILE",
        "DISCARD",
        "CLOSE",
        "UNLISTEN",
        "RESET",
        "DEALLOCATE",
    ];
    let first: String = after_comments(sql)
        .chars()
        .take_while(|character| character.is_alphanumeric() || *character == '_')
        .collect();
    let first = first.to_uppercase();
    !after_comments(sql).is_empty() && !COMMANDS.contains(&first.as_str())
}

/// One row of nothing under the names of the columns that `sql` returns. A server
/// that finds no rows sends the names, and sqlx has no way to them without a row.
pub(crate) fn names_without_rows_query(sql: &str) -> Option<String> {
    let query = sql.trim().trim_end_matches(';').trim_end();
    let word = after_comments(query)
        .split(|character: char| !character.is_alphanumeric())
        .next()?
        .to_uppercase();
    matches!(word.as_str(), "SELECT" | "WITH").then(|| {
        format!(
            "SELECT page.* FROM (SELECT 1 AS one) AS anchor LEFT JOIN (\n{query}\n) AS page ON 1 = 0"
        )
    })
}

pub(crate) fn schemas_query(server: Server) -> &'static str {
    match server.driver {
        DatabaseDriver::Redshift => {
            "-- name: ListSchemas :many
             SELECT schema_name
             FROM svv_all_schemas
             WHERE database_name = current_database()
             ORDER BY schema_name"
        }
        _ => {
            "-- name: ListSchemas :many
             SELECT nspname
             FROM pg_namespace
             ORDER BY nspname"
        }
    }
}

/// Whether a schema is the server's own and not the reader's.
pub(crate) fn is_system_schema(server: Server, name: &str) -> bool {
    // No other database than these lets a user take a name with `pg_` in front.
    if name.starts_with("pg_") || name == "information_schema" {
        return true;
    }
    match server.driver {
        DatabaseDriver::TimescaleDb => {
            name.starts_with("_timescaledb_")
                || matches!(
                    name,
                    "timescaledb_information" | "timescaledb_experimental" | "toolkit_experimental"
                )
        }
        DatabaseDriver::Greenplum => matches!(name, "gp_toolkit" | "gp_exttable_fdw"),
        DatabaseDriver::Redshift => name == "catalog_history",
        DatabaseDriver::CockroachDb => name == "crdb_internal",
        _ => false,
    }
}

/// The name and the kind of every relation of a schema, the partitions of a
/// Greenplum table left out: there are hundreds of them, and the table shows them.
pub(crate) fn relations_query(server: Server, schema: &str) -> String {
    let schema = quoted_literal(schema);
    if server.is(DatabaseDriver::Redshift) {
        return format!(
            "-- name: ListTables :many
             SELECT table_name, table_type
             FROM svv_all_tables
             WHERE database_name = current_database() AND schema_name = {schema}
             ORDER BY table_name"
        );
    }
    let partitions = match server.driver {
        DatabaseDriver::Greenplum if server.catalog >= (10, 0) => {
            "\n               AND NOT relation.relispartition"
        }
        DatabaseDriver::Greenplum => {
            "\n               AND NOT EXISTS (
                     SELECT 1 FROM pg_partition_rule rule
                     WHERE rule.parchildrelid = relation.oid
                   )"
        }
        _ => "",
    };
    format!(
        "-- name: ListTables :many
             SELECT relation.relname,
                    CASE WHEN relation.relkind IN ('v', 'm') THEN 'VIEW' ELSE 'TABLE' END
             FROM pg_class relation
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE space.nspname = {schema}
               AND relation.relkind IN ('r', 'p', 'v', 'm', 'f'){partitions}
             ORDER BY relation.relname"
    )
}

/// Redshift keeps the rows of a materialized view in a table of its own.
pub(crate) fn is_a_redshift_store(name: &str) -> bool {
    name.starts_with("mv_tbl__")
}

/// The columns of one table, however its name is spelled, or of the whole schema.
pub(crate) fn columns_query(server: Server, schema: &str, table: Option<&str>) -> String {
    let schema = quoted_literal(schema);
    if server.is(DatabaseDriver::Redshift) {
        let table = table
            .map(|table| format!(" AND lower(table_name) = lower({})", quoted_literal(table)))
            .unwrap_or_default();
        return format!(
            "-- name: DescribeTable :many
             SELECT table_name, column_name, data_type, is_nullable, column_default,
                    character_maximum_length, numeric_precision, numeric_scale
             FROM svv_all_columns
             WHERE database_name = current_database() AND schema_name = {schema}{table}
             ORDER BY table_name, ordinal_position"
        );
    }
    let table = table
        .map(|table| {
            format!(
                "\n               AND lower(relation.relname) = lower({})",
                quoted_literal(table)
            )
        })
        .unwrap_or_default();
    let identity = if server.has_identity_columns() {
        "attribute.attidentity <> ''"
    } else {
        "false"
    };
    let (distribution, policy) = if server.is(DatabaseDriver::Greenplum) {
        (
            "attribute.attnum = ANY (policy.distkey)",
            "\n             LEFT JOIN gp_distribution_policy policy ON policy.localoid = relation.oid",
        )
    } else {
        ("false", "")
    };
    format!(
        "-- name: DescribeTable :many
             SELECT relation.relname,
                    attribute.attname,
                    format_type(attribute.atttypid, attribute.atttypmod),
                    attribute.attnotnull,
                    pg_get_expr(fallback.adbin, fallback.adrelid),
                    EXISTS (
                      SELECT 1 FROM pg_constraint constraint_
                      WHERE constraint_.conrelid = relation.oid
                        AND constraint_.contype = 'p'
                        AND attribute.attnum = ANY (constraint_.conkey)
                    ),
                    {identity},
                    {distribution}
             FROM pg_attribute attribute
             JOIN pg_class relation ON relation.oid = attribute.attrelid
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             LEFT JOIN pg_attrdef fallback
                    ON fallback.adrelid = attribute.attrelid
                   AND fallback.adnum = attribute.attnum{policy}
             WHERE space.nspname = {schema}
               AND relation.relkind IN ('r', 'p', 'v', 'm', 'f'){table}
               AND attribute.attnum > 0
               AND NOT attribute.attisdropped
             ORDER BY relation.relname, attribute.attnum"
    )
}

/// The table a row of [`columns_query`] is about, and its column.
pub(crate) fn column_of(server: Server, row: &TextRow) -> Option<(String, ColumnInfo)> {
    let table = cell(row, 0)?.to_string();
    let name = cell(row, 1)?.to_string();
    let data_type = cell(row, 2).unwrap_or_default();
    if server.is(DatabaseDriver::Redshift) {
        let column = ColumnInfo {
            name,
            data_type: redshift_type(data_type, cell(row, 5), cell(row, 6), cell(row, 7)),
            is_nullable: !cell(row, 3).is_some_and(|answer| answer.eq_ignore_ascii_case("no")),
            column_key: None,
            default_value: cell(row, 4)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            extra: String::new(),
        };
        return Some((table, column));
    }
    let mut notes = Vec::new();
    if is_true(row, 6) {
        notes.push("identity");
    }
    if is_true(row, 7) {
        notes.push("distribution key");
    }
    let column = ColumnInfo {
        name,
        data_type: data_type.to_string(),
        is_nullable: !is_true(row, 3),
        column_key: is_true(row, 5).then(|| "PRI".to_string()),
        default_value: cell(row, 4).map(str::to_string),
        extra: notes.join(", "),
    };
    Some((table, column))
}

/// The catalogue gives the size of a type apart from its name.
fn redshift_type(
    name: &str,
    length: Option<&str>,
    precision: Option<&str>,
    scale: Option<&str>,
) -> String {
    fn sized(value: Option<&str>) -> Option<&str> {
        value.filter(|value| !matches!(*value, "" | "0"))
    }
    match name.to_lowercase().as_str() {
        "character varying" | "varchar" | "character" | "char" | "bpchar" | "varbyte"
        | "binary varying" => match sized(length) {
            Some(length) if !name.contains('(') => format!("{name}({length})"),
            _ => name.to_string(),
        },
        "numeric" | "decimal" => match (sized(precision), scale) {
            (Some(precision), Some(scale)) => format!("{name}({precision},{scale})"),
            _ => name.to_string(),
        },
        _ => name.to_string(),
    }
}

/// `SHOW CONSTRAINTS` is the one place where Redshift says what the keys are in the
/// order of their columns.
pub(crate) fn redshift_constraints_query(kind: &str, schema: &str, table: &str) -> String {
    format!(
        "SHOW CONSTRAINTS {kind} KEYS FROM TABLE {}.{}",
        quoted(schema),
        quoted(table)
    )
}

/// Redshift takes a primary key as a promise and lets two rows have the same one, so
/// it is told about and not used to find the row that an edit is meant for.
pub(crate) fn redshift_key_note(row: &TextRow) -> Option<(String, String, String)> {
    Some((
        cell(row, 2)?.trim_end().to_string(),
        cell(row, 4)?.trim_end().to_string(),
        UNENFORCED_KEY.to_string(),
    ))
}

pub(crate) fn redshift_foreign_key(row: &TextRow) -> Option<FkInfo> {
    Some(FkInfo {
        name: trimmed(row, 9).to_string(),
        from_column: cell(row, 7)?.trim_end().to_string(),
        to_table: cell(row, 2)?.trim_end().to_string(),
        to_column: cell(row, 3)?.trim_end().to_string(),
    })
}

/// The foreign keys from and to the tables of a schema, with a line for every column.
///
/// `information_schema` shows them to the owner of the tables alone and does not say
/// which column looks for which. A partition repeats the keys of its table as its own,
/// which `conislocal` tells apart; the catalogue of Redshift is older than that column.
pub(crate) fn keys_between_tables_query(server: Server, schema: &str) -> Option<String> {
    if server.is(DatabaseDriver::QuestDb) {
        return None;
    }
    let schema = quoted_literal(schema);
    let not_repeated = if server.is(DatabaseDriver::Redshift) {
        ""
    } else {
        " AND key_.conislocal"
    };
    Some(format!(
        "-- name: ListKeysBetweenTables :many
             SELECT key_.conname, from_schema.nspname, from_table.relname, from_column.attname,
                    to_schema.nspname, to_table.relname, to_column.attname
             FROM pg_constraint key_
             JOIN pg_class from_table ON from_table.oid = key_.conrelid
             JOIN pg_namespace from_schema ON from_schema.oid = from_table.relnamespace
             JOIN pg_class to_table ON to_table.oid = key_.confrelid
             JOIN pg_namespace to_schema ON to_schema.oid = to_table.relnamespace
             JOIN generate_series(1, 32) AS place(number) ON TRUE
             JOIN pg_attribute from_column
               ON from_column.attrelid = key_.conrelid
              AND from_column.attnum = key_.conkey[place.number]
             JOIN pg_attribute to_column
               ON to_column.attrelid = key_.confrelid
              AND to_column.attnum = key_.confkey[place.number]
             WHERE key_.contype = 'f'{not_repeated}
               AND (from_schema.nspname = {schema} OR to_schema.nspname = {schema})
             ORDER BY from_schema.nspname, from_table.relname, key_.conname, place.number"
    ))
}

/// Each piece of a hypertable has the keys of its table as well, and there may be
/// thousands of them. They are in a schema that the tree does not show.
pub(crate) fn keys_between_tables(server: Server, rows: &[TextRow]) -> Vec<ForeignKey> {
    ForeignKey::from_lines(
        rows.iter()
            .filter_map(|row| key_between_tables(server, row))
            .filter(|key| !is_system_schema(server, &key.from_database)),
    )
}

fn key_between_tables(server: Server, row: &TextRow) -> Option<ForeignKey> {
    let name = |index| -> Option<String> {
        let name = cell(row, index)?;
        Some(match server.is(DatabaseDriver::Redshift) {
            true => name.trim_end().to_string(),
            false => name.to_string(),
        })
    };
    Some(ForeignKey {
        name: name(0).unwrap_or_default(),
        from_database: name(1)?,
        from_table: name(2)?,
        to_database: name(4)?,
        to_table: name(5)?,
        columns: vec![(name(3)?, name(6)?)],
    })
}

/// The functions of a schema where the catalogue is not PostgreSQL's of today:
/// `(name, kind, definition)`. `None` where it is.
pub(crate) fn procedures_query(server: Server, schema: &str) -> Option<String> {
    let schema = quoted_literal(schema);
    if server.is(DatabaseDriver::Redshift) {
        return Some(format!(
            "-- name: ListProcedures :many
             SELECT p.proname, p.prokind, p.prosrc
             FROM pg_proc_info p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = {schema} AND p.prokind IN ('f', 'p')
             ORDER BY p.prokind, p.proname"
        ));
    }
    // An aggregate has no definition to print, and asking for one is an error.
    (!server.has_procedure_kinds()).then(|| {
        format!(
            "-- name: ListProcedures :many
             SELECT p.proname, 'f', pg_get_functiondef(p.oid)
             FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = {schema} AND NOT p.proisagg AND NOT p.proiswindow
             ORDER BY p.proname"
        )
    })
}

pub(crate) fn procedure(row: TextRow) -> Option<ProcedureInfo> {
    let mut cells = row.into_iter();
    let name = cells.next().flatten()?;
    let kind = cells.next().flatten()?;
    Some(ProcedureInfo {
        name,
        kind: if kind == "p" {
            ProcedureKind::Procedure
        } else {
            ProcedureKind::Function
        },
        definition: cells.next().flatten(),
    })
}

pub(crate) fn old_sequences_query(schema: &str) -> String {
    format!(
        "-- name: ListSequences :many
             SELECT relation.relname
             FROM pg_class relation
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE space.nspname = {} AND relation.relkind = 'S'
             ORDER BY relation.relname",
        quoted_literal(schema)
    )
}

/// The statements that may print the definition of a relation, the likeliest first.
pub(crate) fn show_definition_statements(
    server: Server,
    schema: &str,
    table: &str,
    kind: &str,
) -> Vec<String> {
    let kind = kind.to_uppercase();
    if server.is(DatabaseDriver::QuestDb) {
        let kinds: &[&str] = match kind.as_str() {
            "VIEW" => &["VIEW"],
            "LIVE VIEW" => &["LIVE VIEW"],
            "MATERIALIZED VIEW" => &["MATERIALIZED VIEW"],
            // The versions before the views had a word of their own in the list.
            _ => &["TABLE", "MATERIALIZED VIEW", "VIEW"],
        };
        return kinds
            .iter()
            .map(|kind| format!("SHOW CREATE {kind} {}", quoted(table)))
            .collect();
    }
    let name = format!("{}.{}", quoted(schema), quoted(table));
    let word = if kind.contains("EXTERNAL") {
        "EXTERNAL TABLE"
    } else if kind.contains("VIEW") {
        "VIEW"
    } else {
        "TABLE"
    };
    vec![format!("SHOW {word} {name}")]
}

/// Redshift prints a view as its query alone, unless it does not know the tables of
/// it yet.
pub(crate) fn definition_statement(schema: &str, table: &str, shown: &str) -> String {
    let shown = shown.trim();
    let begins_with = |word: &str| {
        shown
            .get(..word.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(word))
    };
    let statement = if begins_with("SELECT") || begins_with("WITH") {
        format!(
            "CREATE VIEW {}.{} AS\n{shown}",
            quoted(schema),
            quoted(table)
        )
    } else {
        shown.to_string()
    };
    if statement.ends_with(';') {
        format!("{statement}\n")
    } else {
        format!("{statement};\n")
    }
}

pub(crate) const QUESTDB_TABLES: &str = "-- name: ListTables :many
             SELECT table_name, table_type FROM information_schema.tables()";

pub(crate) fn questdb_columns_query(table: &str) -> String {
    format!(
        "-- name: DescribeTable :many
             SELECT \"column\", type, indexed, designated, upsertKey
             FROM table_columns({})",
        quoted_literal(table)
    )
}

/// The keys of deduplication are the only thing that tells the rows of a QuestDB
/// table apart.
pub(crate) fn questdb_column(row: &TextRow) -> Option<ColumnInfo> {
    let data_type = cell(row, 1).unwrap_or_default().to_string();
    let (is_indexed, is_designated, is_a_key) = (is_true(row, 2), is_true(row, 3), is_true(row, 4));
    let has_no_null = matches!(
        data_type.to_uppercase().as_str(),
        "BOOLEAN" | "BYTE" | "SHORT"
    );
    let notes: Vec<&str> = [
        (is_designated, "designated timestamp"),
        (is_indexed, "indexed"),
        (is_a_key, "deduplication key"),
    ]
    .into_iter()
    .filter_map(|(holds, note)| holds.then_some(note))
    .collect();
    Some(ColumnInfo {
        name: cell(row, 0)?.to_string(),
        data_type,
        is_nullable: !has_no_null && !is_designated,
        // It holds for what is written after it was switched on, and rows from before may
        // share one.
        column_key: None,
        default_value: None,
        extra: notes.join(", "),
    })
}

/// A running statement and the number to stop it by, as `(number, text)` rows.
pub(crate) fn running_statements_queries(driver: DatabaseDriver) -> &'static [&'static str] {
    match driver {
        DatabaseDriver::QuestDb => &["SELECT query_id, query FROM query_activity()"],
        // A cluster is asked for the process, a serverless workgroup for the session,
        // and only a cluster has the first of the two lists.
        DatabaseDriver::Redshift => &[
            "SELECT pid, query FROM stv_recents WHERE status = 'Running'",
            "SELECT session_id, query_text FROM sys_query_history \
             WHERE status IN ('planning', 'queued', 'running', 'returning')",
        ],
        _ => &[],
    }
}

/// The numbers of the statements that carry `tag`. The search is not among them: its
/// own text does not have the tag.
pub(crate) fn statements_with_tag(rows: &[TextRow], tag: &str) -> Vec<i64> {
    rows.iter()
        .filter(|row| cell(row, 1).is_some_and(|text| text.contains(tag)))
        .filter_map(|row| trimmed(row, 0).trim().parse().ok())
        .collect()
}

/// What to say where a conflict, and not a mistake, ended the statement.
pub(crate) const RETRY_ADVICE: &str = "Another transaction got in the way, and the server asks \
     for this one to be run again from its start (40001)";

/// The numbered facts about a table that end up behind its columns in the DDL.
pub(crate) fn yugabyte_clauses_queries(relation: i64) -> [String; 2] {
    [
        format!(
            "SELECT num_tablets, num_hash_key_columns, is_colocated \
             FROM yb_table_properties({relation}::oid)"
        ),
        format!("SELECT yb_get_range_split_clause({relation}::oid)"),
    ]
}

/// A key with its columns as the index holds them, `HASH` or in order. The
/// definition of the constraint leaves out how the table is spread over the nodes.
pub(crate) fn yugabyte_key(definition: &str, index: &str) -> Option<String> {
    fn columns(text: &str) -> Option<std::ops::Range<usize>> {
        let start = text.find('(')?;
        let mut depth = 0;
        let mut is_quoted = false;
        for (at, character) in text.char_indices().skip_while(|(at, _)| *at < start) {
            match character {
                '"' => is_quoted = !is_quoted,
                '(' if !is_quoted => depth += 1,
                ')' if !is_quoted => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(start..at + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }
    let (_, index) = index.rsplit_once(" USING lsm ")?;
    let replaced = columns(definition)?;
    Some(format!(
        "{}{}{}",
        definition.get(..replaced.start)?,
        index.get(columns(index)?)?,
        definition.get(replaced.end..)?
    ))
}

pub(crate) fn yugabyte_clauses(properties: &[TextRow], range_split: &[TextRow]) -> Vec<String> {
    let Some(row) = properties.first() else {
        return Vec::new();
    };
    if is_true(row, 2) {
        return vec!["WITH (COLOCATION = true)".to_string()];
    }
    let is_hashed = cell(row, 1).is_some_and(|columns| columns != "0");
    if is_hashed {
        return cell(row, 0)
            .map(|tablets| format!("SPLIT INTO {tablets} TABLETS"))
            .into_iter()
            .collect();
    }
    range_split
        .first()
        .and_then(|row| cell(row, 0))
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
        .map(str::to_string)
        .into_iter()
        .collect()
}

pub(crate) fn greenplum_clauses_query(server: Server, relation: i64) -> String {
    if server.catalog >= (10, 0) {
        format!(
            "SELECT array_to_string(relation.reloptions, ', '),
                    pg_get_table_distributedby(relation.oid),
                    pg_get_partkeydef(relation.oid),
                    method.amname
             FROM pg_class relation
             LEFT JOIN pg_am method ON method.oid = relation.relam
             WHERE relation.oid = {relation}"
        )
    } else {
        format!(
            "SELECT array_to_string(relation.reloptions, ', '),
                    pg_get_table_distributedby(relation.oid),
                    pg_get_partition_def(relation.oid, true),
                    NULL
             FROM pg_class relation
             WHERE relation.oid = {relation}"
        )
    }
}

/// Version 7 takes the partitions before the storage, as PostgreSQL does, and
/// version 6 after everything else.
pub(crate) fn greenplum_clauses(server: Server, row: &TextRow) -> Vec<String> {
    let given = |index: usize| {
        cell(row, index)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let options = given(0).map(|options| format!("WITH ({options})"));
    let distribution = given(1).map(str::to_string);
    if server.catalog >= (10, 0) {
        let partitions = given(2).map(|key| format!("PARTITION BY {key}"));
        let method = given(3)
            .filter(|method| *method != "heap")
            .map(|method| format!("USING {method}"));
        [partitions, method, options, distribution]
            .into_iter()
            .flatten()
            .collect()
    } else {
        [options, distribution, given(2).map(str::to_string)]
            .into_iter()
            .flatten()
            .collect()
    }
}

pub(crate) fn external_table_query(relation: i64) -> String {
    format!(
        "SELECT array_to_string(urilocation, E'\\n'), command, fmttype, fmtopts,
                    pg_encoding_to_char(encoding), rejectlimit, rejectlimittype, writable
             FROM pg_exttable
             WHERE reloid = {relation}"
    )
}

/// Turns the `CREATE TABLE` of an external table into the statement that makes one.
pub(crate) fn external_table_ddl(columns: &str, name: &str, row: &TextRow) -> String {
    let mut clauses = Vec::new();
    let locations: Vec<String> = cell(row, 0)
        .unwrap_or_default()
        .lines()
        .map(|location| format!("  {}", quoted_literal(location)))
        .collect();
    let command = cell(row, 1).filter(|command| !command.is_empty());
    let is_web = command.is_some()
        || locations
            .iter()
            .any(|location| location.trim_start().starts_with("'http"));
    if let Some(command) = command {
        clauses.push(format!("EXECUTE {}", quoted_literal(command)));
    } else {
        clauses.push(format!("LOCATION (\n{}\n)", locations.join(",\n")));
    }
    let format = match cell(row, 2) {
        Some("c") => "CSV",
        Some("t") => "TEXT",
        Some("a") => "AVRO",
        Some("p") => "PARQUET",
        _ => "CUSTOM",
    };
    clauses.push(match cell(row, 3).map(str::trim) {
        Some(options) if !options.is_empty() => format!("FORMAT '{format}' ({options})"),
        _ => format!("FORMAT '{format}'"),
    });
    if let Some(encoding) = cell(row, 4).filter(|encoding| !encoding.is_empty()) {
        clauses.push(format!("ENCODING {}", quoted_literal(encoding)));
    }
    if let Some(limit) = cell(row, 5) {
        let unit = match cell(row, 6) {
            Some("p") => "PERCENT",
            _ => "ROWS",
        };
        clauses.push(format!("SEGMENT REJECT LIMIT {limit} {unit}"));
    }
    format!(
        "CREATE {}EXTERNAL {}TABLE {name} (\n{columns}\n)\n{};\n",
        if is_true(row, 7) { "WRITABLE " } else { "" },
        if is_web { "WEB " } else { "" },
        clauses.join("\n")
    )
}

/// What TimescaleDB knows about one hypertable or continuous aggregate.
#[derive(Debug, Default)]
pub(crate) struct Hypertable {
    /// `(chunks, compression)`, and no row for a table that is not a hypertable.
    pub(crate) facts: Vec<TextRow>,
    pub(crate) dimensions: Vec<TextRow>,
    pub(crate) compression: Vec<TextRow>,
    pub(crate) jobs: Vec<TextRow>,
}

pub(crate) fn hypertable_query(schema: &str, table: &str) -> String {
    format!(
        "SELECT num_chunks, compression_enabled
             FROM timescaledb_information.hypertables
             WHERE hypertable_schema = {} AND hypertable_name = {}",
        quoted_literal(schema),
        quoted_literal(table)
    )
}

/// The dimensions of every hypertable of a schema, or of one of them.
pub(crate) fn dimensions_query(schema: &str, table: Option<&str>) -> String {
    let table = table
        .map(|table| format!(" AND hypertable_name = {}", quoted_literal(table)))
        .unwrap_or_default();
    format!(
        "SELECT hypertable_name, column_name, dimension_type, time_interval,
                    integer_interval, num_partitions
             FROM timescaledb_information.dimensions
             WHERE hypertable_schema = {}{table}
             ORDER BY hypertable_name, dimension_number",
        quoted_literal(schema)
    )
}

pub(crate) fn compression_settings_query(schema: &str, table: &str) -> String {
    format!(
        "SELECT segmentby, orderby
             FROM timescaledb_information.hypertable_compression_settings
             WHERE hypertable = {}::regclass",
        quoted_literal(&format!("{}.{}", quoted(schema), quoted(table)))
    )
}

pub(crate) fn jobs_query(schema: &str, table: &str) -> String {
    format!(
        "SELECT job_id, proc_name, schedule_interval, config
             FROM timescaledb_information.jobs
             WHERE hypertable_schema = {} AND hypertable_name = {}
             ORDER BY job_id",
        quoted_literal(schema),
        quoted_literal(table)
    )
}

pub(crate) fn continuous_aggregate_query(schema: &str, view: &str) -> String {
    format!(
        "SELECT materialized_only, view_definition
             FROM timescaledb_information.continuous_aggregates
             WHERE view_schema = {} AND view_name = {}",
        quoted_literal(schema),
        quoted_literal(view)
    )
}

/// What the tree says about the column that a hypertable is cut along.
pub(crate) fn dimension_note(row: &TextRow) -> Option<(String, String, String)> {
    let table = cell(row, 0)?.to_string();
    let column = cell(row, 1)?.to_string();
    let note = match (cell(row, 3), cell(row, 4), cell(row, 5)) {
        (Some(interval), _, _) => format!("hypertable time dimension, chunks of {interval}"),
        (None, Some(interval), _) => format!("hypertable dimension, chunks of {interval}"),
        (None, None, Some(partitions)) => {
            format!("hypertable space dimension, {partitions} partitions")
        }
        (None, None, None) => "hypertable dimension".to_string(),
    };
    Some((table, column, note))
}

/// The statements that make a plain table the hypertable it is.
pub(crate) fn hypertable_statements(schema: &str, table: &str, hypertable: &Hypertable) -> String {
    let name = format!("{}.{}", quoted(schema), quoted(table));
    let relation = quoted_literal(&name);
    let mut ddl = String::new();
    if let Some(facts) = hypertable.facts.first() {
        ddl.push_str(&format!(
            "\n-- A hypertable of {} chunks\n",
            cell(facts, 0).unwrap_or("0")
        ));
        for (position, dimension) in hypertable.dimensions.iter().enumerate() {
            let column = quoted_literal(cell(dimension, 1).unwrap_or_default());
            let range = match (cell(dimension, 3), cell(dimension, 4), cell(dimension, 5)) {
                (Some(interval), _, _) => {
                    format!("by_range({column}, INTERVAL {})", quoted_literal(interval))
                }
                (None, Some(interval), _) => format!("by_range({column}, {interval})"),
                (None, None, Some(partitions)) => format!("by_hash({column}, {partitions})"),
                (None, None, None) => format!("by_range({column})"),
            };
            let function = if position == 0 {
                "create_hypertable"
            } else {
                "add_dimension"
            };
            ddl.push_str(&format!("SELECT {function}({relation}, {range});\n"));
        }
        if is_true(facts, 1) {
            let settings = hypertable.compression.first();
            let setting = |index: usize, option: &str| {
                settings
                    .and_then(|row| cell(row, index))
                    .filter(|columns| !columns.is_empty())
                    .map(|columns| format!("timescaledb.{option} = {}", quoted_literal(columns)))
            };
            let options: Vec<String> = [
                Some("timescaledb.compress".to_string()),
                setting(0, "compress_segmentby"),
                setting(1, "compress_orderby"),
            ]
            .into_iter()
            .flatten()
            .collect();
            ddl.push_str(&format!(
                "ALTER TABLE {name} SET ({});\n",
                options.join(", ")
            ));
        }
    }
    for job in &hypertable.jobs {
        ddl.push_str(&job_statement(&relation, job));
        ddl.push('\n');
    }
    ddl
}

fn job_statement(relation: &str, job: &TextRow) -> String {
    let procedure = cell(job, 1).unwrap_or_default();
    let every = cell(job, 2).unwrap_or_default();
    let config = cell(job, 3).unwrap_or_default();
    let settings: serde_json::Value = serde_json::from_str(config).unwrap_or_default();
    let setting = |name: &str| match settings.get(name) {
        Some(serde_json::Value::String(text)) => Some(format!("INTERVAL {}", quoted_literal(text))),
        Some(serde_json::Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    let known = match procedure {
        "policy_retention" => setting("drop_after").map(|after| {
            format!("SELECT add_retention_policy({relation}, drop_after => {after});")
        }),
        "policy_compression" => setting("compress_after").map(|after| {
            format!("SELECT add_compression_policy({relation}, compress_after => {after});")
        }),
        "policy_refresh_continuous_aggregate" => {
            let offset = |name: &str| setting(name).unwrap_or_else(|| "NULL".to_string());
            Some(format!(
                "SELECT add_continuous_aggregate_policy({relation}, start_offset => {}, \
                 end_offset => {}, schedule_interval => INTERVAL {});",
                offset("start_offset"),
                offset("end_offset"),
                quoted_literal(every)
            ))
        }
        _ => None,
    };
    known.unwrap_or_else(|| {
        format!(
            "-- Job {}: {procedure} every {every} {config}",
            cell(job, 0).unwrap_or_default()
        )
    })
}

pub(crate) fn continuous_aggregate_ddl(schema: &str, view: &str, row: &TextRow) -> String {
    format!(
        "CREATE MATERIALIZED VIEW {}.{}\nWITH (timescaledb.continuous, \
         timescaledb.materialized_only = {}) AS\n{};\n",
        quoted(schema),
        quoted(view),
        is_true(row, 0),
        cell(row, 1)
            .unwrap_or_default()
            .trim()
            .trim_end_matches(';')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[Option<&str>]) -> TextRow {
        cells.iter().map(|cell| cell.map(str::to_string)).collect()
    }

    fn texts(cells: &[&str]) -> TextRow {
        cells.iter().map(|cell| Some(cell.to_string())).collect()
    }

    const GREENPLUM_6: Server = Server {
        driver: DatabaseDriver::Greenplum,
        catalog: (9, 4),
    };
    const GREENPLUM_7: Server = Server {
        driver: DatabaseDriver::Greenplum,
        catalog: (12, 12),
    };

    #[test]
    fn the_server_is_known_by_its_version_whatever_the_connection_was_saved_as() {
        for (version, driver, catalog) in [
            (
                "PostgreSQL 17.6 on x86_64-pc-linux-musl, compiled by gcc, 64-bit",
                DatabaseDriver::PostgreSQL,
                (17, 6),
            ),
            (
                "PostgreSQL 18beta1 on x86_64",
                DatabaseDriver::PostgreSQL,
                (18, 0),
            ),
            (
                "PostgreSQL 15.12-YB-2025.2.9.1-b0 on x86_64-pc-linux-gnu, compiled by clang",
                DatabaseDriver::YugabyteDb,
                (15, 12),
            ),
            (
                "PostgreSQL 9.4.26 (Greenplum Database 6.25.3 build commit:367edc6b) on x86_64",
                DatabaseDriver::Greenplum,
                (9, 4),
            ),
            (
                "PostgreSQL 12.12 (Greenplum Database 7.1.0 build commit:e7c2b1f) on x86_64",
                DatabaseDriver::Greenplum,
                (12, 12),
            ),
            (
                "PostgreSQL 14.4 (Apache Cloudberry 2.0.0 build 1) on x86_64",
                DatabaseDriver::Greenplum,
                (14, 4),
            ),
            (
                "PostgreSQL 12.3, compiled by Visual C++ build 1914, 64-bit, QuestDB",
                DatabaseDriver::QuestDb,
                (12, 3),
            ),
            (
                "PostgreSQL 8.0.2 on i686-pc-linux-gnu, compiled by GCC gcc (GCC) 3.4.2, Redshift 1.0.103000",
                DatabaseDriver::Redshift,
                (8, 0),
            ),
            (
                "CockroachDB CCL v25.4.0 (x86_64-pc-linux-gnu)",
                DatabaseDriver::CockroachDb,
                (12, 0),
            ),
        ] {
            assert_eq!(
                Server::from_version(version),
                Server { driver, catalog },
                "{version}"
            );
        }
    }

    #[test]
    fn an_old_catalogue_is_not_asked_for_what_it_lacks() {
        assert!(!GREENPLUM_6.has_procedure_kinds());
        assert!(!GREENPLUM_6.has_sequence_view());
        assert!(!GREENPLUM_6.has_idle_transaction_guard());
        assert!(!columns_query(GREENPLUM_6, "public", None).contains("attidentity"));
        assert!(relations_query(GREENPLUM_6, "public").contains("pg_partition_rule"));
        assert!(GREENPLUM_7.has_procedure_kinds());
        assert!(GREENPLUM_7.has_idle_transaction_guard());
        assert!(columns_query(GREENPLUM_7, "public", None).contains("attidentity"));
        assert!(relations_query(GREENPLUM_7, "public").contains("relispartition"));

        let redshift = Server::assumed(DatabaseDriver::Redshift);
        assert!(!redshift.has_idle_transaction_guard());
        assert!(redshift.takes_plain_statements() && redshift.has_transactions());
        let questdb = Server::assumed(DatabaseDriver::QuestDb);
        assert!(!questdb.has_transactions() && !questdb.has_idle_transaction_guard());
    }

    #[test]
    fn a_name_cannot_get_out_of_a_catalogue_query() {
        let server = Server::assumed(DatabaseDriver::Redshift);
        assert!(relations_query(server, "it's").contains("schema_name = 'it''s'"));
        assert!(
            columns_query(server, "public", Some("Or'ders"))
                .contains("lower(table_name) = lower('Or''ders')")
        );
        assert!(
            columns_query(GREENPLUM_6, "public", Some("Orders"))
                .contains("lower(relation.relname) = lower('Orders')")
        );
        assert!(questdb_columns_query("it's").contains("table_columns('it''s')"));
        assert_eq!(
            redshift_constraints_query("PRIMARY", "public", "we\"ird"),
            "SHOW CONSTRAINTS PRIMARY KEYS FROM TABLE \"public\".\"we\"\"ird\""
        );
    }

    #[test]
    fn schemas_of_the_server_are_kept_out_of_the_tree() {
        for (driver, schema) in [
            (DatabaseDriver::TimescaleDb, "_timescaledb_internal"),
            (DatabaseDriver::TimescaleDb, "timescaledb_information"),
            (DatabaseDriver::Greenplum, "gp_toolkit"),
            (DatabaseDriver::Greenplum, "pg_aoseg"),
            (DatabaseDriver::Redshift, "pg_automv"),
            (DatabaseDriver::Redshift, "information_schema"),
            (DatabaseDriver::YugabyteDb, "pg_catalog"),
        ] {
            assert!(
                is_system_schema(Server::assumed(driver), schema),
                "{schema}"
            );
        }
        for driver in [
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::Greenplum,
            DatabaseDriver::Redshift,
            DatabaseDriver::YugabyteDb,
        ] {
            assert!(!is_system_schema(Server::assumed(driver), "public"));
            assert!(!is_system_schema(Server::assumed(driver), "sales"));
        }
    }

    #[test]
    fn a_column_of_greenplum_says_that_the_rows_are_spread_by_it() {
        let (table, column) = column_of(
            GREENPLUM_7,
            &row(&[
                Some("orders"),
                Some("id"),
                Some("bigint"),
                Some("t"),
                None,
                Some("t"),
                Some("t"),
                Some("t"),
            ]),
        )
        .expect("a column");
        assert_eq!(table, "orders");
        assert_eq!(column.column_key.as_deref(), Some("PRI"));
        assert!(!column.is_nullable);
        assert_eq!(column.extra, "identity, distribution key");
    }

    #[test]
    fn a_type_of_redshift_gets_its_size_back() {
        let server = Server::assumed(DatabaseDriver::Redshift);
        for (cells, expected) in [
            (
                ["character varying", "256", "", ""],
                "character varying(256)",
            ),
            (["numeric", "", "18", "4"], "numeric(18,4)"),
            (["numeric", "", "18", "0"], "numeric(18,0)"),
            (["integer", "", "32", "0"], "integer"),
            (["super", "", "", ""], "super"),
            (["hllsketch", "", "", ""], "hllsketch"),
            (["varbyte", "1024", "", ""], "varbyte(1024)"),
        ] {
            let [kind, length, precision, scale] = cells;
            let (_, column) = column_of(
                server,
                &texts(&["sales", "a", kind, "NO", "", length, precision, scale]),
            )
            .expect("a column");
            assert_eq!(column.data_type, expected);
            assert!(!column.is_nullable);
            assert_eq!(column.default_value, None);
            assert_eq!(column.column_key, None, "a key that is not enforced");
        }
    }

    #[test]
    fn keys_of_redshift_are_read_from_its_own_list() {
        let (table, column, note) = redshift_key_note(&texts(&[
            "dev",
            "public",
            "orders",
            "orders_pkey",
            "id",
            "1",
        ]))
        .expect("a key");
        assert_eq!((table.as_str(), column.as_str()), ("orders", "id"));
        assert_eq!(note, "primary key, not enforced");
        let key = redshift_foreign_key(&texts(&[
            "dev",
            "public",
            "users",
            "id",
            "dev",
            "public",
            "orders",
            "user_id",
            "1",
            "orders_user_fkey",
            "users_pkey",
        ]))
        .expect("a foreign key");
        assert_eq!(key.name, "orders_user_fkey");
        assert_eq!(key.from_column, "user_id");
        assert_eq!(
            (key.to_table.as_str(), key.to_column.as_str()),
            ("users", "id")
        );
    }

    #[test]
    fn keys_are_read_for_a_whole_schema_with_their_columns_in_pairs() {
        let query = |driver| keys_between_tables_query(Server::assumed(driver), "it's");
        for driver in [
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::YugabyteDb,
        ] {
            let query = query(driver).expect("it has foreign keys");
            assert!(query.contains("from_schema.nspname = 'it''s' OR to_schema.nspname = 'it''s'"));
            assert!(query.contains("key_.conkey[place.number]"));
            assert!(query.contains("key_.confkey[place.number]"));
            assert!(query.contains("AND key_.conislocal"));
        }
        let redshift = query(DatabaseDriver::Redshift).expect("it has foreign keys");
        assert!(!redshift.contains("conislocal"));
        assert_eq!(query(DatabaseDriver::QuestDb), None);

        let pieces = "_timescaledb_internal";
        let rows = [
            [
                "of_order",
                pieces,
                "_hyper_1_1_chunk",
                "order_id",
                "sales",
                "orders",
                "id",
            ],
            [
                "of_order", "shop", "items", "order_id", "sales", "orders", "id",
            ],
            [
                "of_order", "shop", "items", "region", "sales", "orders", "area",
            ],
        ]
        .map(|line| texts(&line));
        let keys = keys_between_tables(Server::assumed(DatabaseDriver::TimescaleDb), &rows);
        assert_eq!(
            keys.len(),
            1,
            "a piece of a hypertable is no table of the reader's"
        );
        assert_eq!(
            (keys[0].from_database.as_str(), keys[0].from_table.as_str()),
            ("shop", "items")
        );
        assert_eq!(
            (keys[0].to_database.as_str(), keys[0].to_table.as_str()),
            ("sales", "orders")
        );
        assert_eq!(
            keys[0].columns,
            [
                ("order_id".to_string(), "id".to_string()),
                ("region".to_string(), "area".to_string()),
            ]
        );
    }

    #[test]
    fn only_the_names_of_redshift_lose_the_spaces_at_their_end() {
        let row = [texts(&[
            "of ",
            "shop ",
            "items ",
            "order_id ",
            "shop ",
            "orders ",
            "id ",
        ])];
        for (driver, table, column) in [
            (DatabaseDriver::PostgreSQL, "orders ", "id "),
            (DatabaseDriver::Redshift, "orders", "id"),
        ] {
            let keys = keys_between_tables(Server::assumed(driver), &row);
            assert_eq!(keys[0].to_table, table);
            assert_eq!(keys[0].columns[0].1, column);
        }
    }

    #[test]
    fn functions_are_listed_by_what_the_catalogue_has() {
        let query = procedures_query(GREENPLUM_6, "public").expect("a query of its own");
        assert!(query.contains("proisagg") && !query.contains("prokind"));
        assert_eq!(procedures_query(GREENPLUM_7, "public"), None);
        let redshift = Server::assumed(DatabaseDriver::Redshift);
        assert!(
            procedures_query(redshift, "public")
                .is_some_and(|query| query.contains("pg_proc_info"))
        );
        let found = procedure(texts(&["load", "p", "BEGIN END"])).expect("a procedure");
        assert_eq!(found.kind, ProcedureKind::Procedure);
        assert_eq!(found.definition.as_deref(), Some("BEGIN END"));
    }

    #[test]
    fn a_definition_is_asked_for_by_the_kind_of_the_relation() {
        let redshift = Server::assumed(DatabaseDriver::Redshift);
        for (kind, expected) in [
            ("TABLE", "SHOW TABLE \"s\".\"t\""),
            ("VIEW", "SHOW VIEW \"s\".\"t\""),
            ("EXTERNAL TABLE", "SHOW EXTERNAL TABLE \"s\".\"t\""),
        ] {
            assert_eq!(
                show_definition_statements(redshift, "s", "t", kind),
                [expected]
            );
        }
        let questdb = Server::assumed(DatabaseDriver::QuestDb);
        assert_eq!(
            show_definition_statements(questdb, "public", "t", "MATERIALIZED VIEW"),
            ["SHOW CREATE MATERIALIZED VIEW \"t\""]
        );
        assert_eq!(
            show_definition_statements(questdb, "public", "t", "BASE TABLE")
                .first()
                .map(String::as_str),
            Some("SHOW CREATE TABLE \"t\"")
        );
    }

    #[test]
    fn a_view_of_redshift_gets_the_head_of_its_statement() {
        assert_eq!(
            definition_statement("public", "v", "SELECT 1;"),
            "CREATE VIEW \"public\".\"v\" AS\nSELECT 1;\n"
        );
        assert_eq!(
            definition_statement(
                "public",
                "t",
                "CREATE TABLE public.t (\na integer\n)\nDISTSTYLE AUTO;"
            ),
            "CREATE TABLE public.t (\na integer\n)\nDISTSTYLE AUTO;\n"
        );
        assert_eq!(
            definition_statement("public", "t", "CREATE TABLE t (a INT)"),
            "CREATE TABLE t (a INT);\n"
        );
    }

    #[test]
    fn a_column_of_questdb_says_what_it_is_for() {
        let column = questdb_column(&texts(&["ts", "TIMESTAMP", "f", "t", "t"])).expect("a column");
        assert!(!column.is_nullable);
        assert_eq!(column.column_key, None, "rows may share it");
        assert_eq!(column.extra, "designated timestamp, deduplication key");
        let column =
            questdb_column(&texts(&["symbol", "SYMBOL", "t", "f", "f"])).expect("a column");
        assert!(column.is_nullable);
        assert_eq!(column.column_key, None);
        assert_eq!(column.extra, "indexed");
        let column = questdb_column(&texts(&["flag", "BOOLEAN", "f", "f", "f"])).expect("a column");
        assert!(!column.is_nullable, "it reads a missing one as false");
    }

    #[test]
    fn a_table_name_alone_is_a_read_in_questdb() {
        for sql in [
            "trades",
            "trades LATEST ON ts PARTITION BY symbol",
            "-- a note\nSELECT 1",
            "/* a */ DECLARE @x := 1 SELECT @x",
            "SHOW TABLES",
            "tables()",
        ] {
            assert!(questdb_reads(sql), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "-- a note\nUPDATE t SET a = 1",
            "create table t (a int)",
            "RENAME TABLE a TO b",
            "",
            "-- only a note",
        ] {
            assert!(!questdb_reads(sql), "{sql}");
        }
    }

    #[test]
    fn names_are_asked_for_with_a_row_that_matches_nothing() {
        assert_eq!(
            names_without_rows_query("/* a */ SELECT a FROM t ;").as_deref(),
            Some(
                "SELECT page.* FROM (SELECT 1 AS one) AS anchor LEFT JOIN (\n/* a */ SELECT a FROM t\n) AS page ON 1 = 0"
            )
        );
        assert_eq!(names_without_rows_query("SHOW TABLES"), None);
        assert_eq!(names_without_rows_query("EXPLAIN SELECT 1"), None);
    }

    #[test]
    fn a_running_statement_is_found_by_its_tag_and_the_search_is_not() {
        let rows = [
            texts(&["29", "SELECT /* zed-run-a-1 */ * FROM trades"]),
            texts(&["30", "SELECT query_id, query FROM query_activity()"]),
            texts(&[" 31 ", "SELECT /* zed-run-b-1 */ 1"]),
        ];
        assert_eq!(statements_with_tag(&rows, "zed-run-a-1"), [29]);
        assert_eq!(statements_with_tag(&rows, "zed-run-b-1"), [31]);
        assert!(statements_with_tag(&rows, "zed-run-c-1").is_empty());
    }

    #[test]
    fn a_key_of_yugabyte_says_how_it_is_spread() {
        assert_eq!(
            yugabyte_key(
                "PRIMARY KEY (id, ts)",
                "CREATE UNIQUE INDEX hh_pkey ON public.hh USING lsm (id HASH, ts ASC)"
            )
            .as_deref(),
            Some("PRIMARY KEY (id HASH, ts ASC)")
        );
        assert_eq!(
            yugabyte_key(
                "UNIQUE (\"a)b\", c) INCLUDE (d)",
                "CREATE UNIQUE INDEX k ON public.t USING lsm ((\"a)b\", c) HASH) INCLUDE (d)"
            )
            .as_deref(),
            Some("UNIQUE ((\"a)b\", c) HASH) INCLUDE (d)")
        );
        assert_eq!(
            yugabyte_key("PRIMARY KEY (id)", "CREATE INDEX x ON t USING btree (id)"),
            None
        );
    }

    #[test]
    fn a_table_of_yugabyte_says_how_it_is_split() {
        assert_eq!(
            yugabyte_clauses(&[texts(&["6", "1", "f"])], &[]),
            ["SPLIT INTO 6 TABLETS"]
        );
        assert_eq!(
            yugabyte_clauses(&[texts(&["1", "0", "t"])], &[]),
            ["WITH (COLOCATION = true)"]
        );
        assert_eq!(
            yugabyte_clauses(
                &[texts(&["2", "0", "f"])],
                &[texts(&["SPLIT AT VALUES ((100))"])]
            ),
            ["SPLIT AT VALUES ((100))"]
        );
        assert!(yugabyte_clauses(&[texts(&["1", "0", "f"])], &[texts(&[""])]).is_empty());
        assert!(yugabyte_clauses(&[], &[]).is_empty());
    }

    #[test]
    fn a_table_of_greenplum_says_how_it_is_stored_in_the_order_of_its_version() {
        assert_eq!(
            greenplum_clauses(
                GREENPLUM_6,
                &row(&[
                    Some("appendonly=true, orientation=column"),
                    Some("DISTRIBUTED BY (id)"),
                    Some("PARTITION BY RANGE(day) (START ('2026-01-01'::date))"),
                    None,
                ])
            ),
            [
                "WITH (appendonly=true, orientation=column)",
                "DISTRIBUTED BY (id)",
                "PARTITION BY RANGE(day) (START ('2026-01-01'::date))",
            ]
        );
        assert_eq!(
            greenplum_clauses(
                GREENPLUM_7,
                &row(&[
                    Some("compresslevel=5"),
                    Some("DISTRIBUTED RANDOMLY"),
                    Some("RANGE (day)"),
                    Some("ao_column"),
                ])
            ),
            [
                "PARTITION BY RANGE (day)",
                "USING ao_column",
                "WITH (compresslevel=5)",
                "DISTRIBUTED RANDOMLY",
            ]
        );
        assert_eq!(
            greenplum_clauses(
                GREENPLUM_7,
                &row(&[None, Some("DISTRIBUTED REPLICATED"), None, Some("heap")])
            ),
            ["DISTRIBUTED REPLICATED"]
        );
    }

    #[test]
    fn an_external_table_is_printed_as_one() {
        assert_eq!(
            external_table_ddl(
                "  \"id\" integer",
                "\"public\".\"loads\"",
                &row(&[
                    Some("gpfdist://etl:8081/a.csv\ngpfdist://etl:8081/b.csv"),
                    None,
                    Some("c"),
                    Some("delimiter ',' null '' escape '\"' quote '\"'"),
                    Some("UTF8"),
                    Some("10"),
                    Some("r"),
                    Some("f"),
                ])
            ),
            "CREATE EXTERNAL TABLE \"public\".\"loads\" (\n  \"id\" integer\n)\nLOCATION (\n  'gpfdist://etl:8081/a.csv',\n  'gpfdist://etl:8081/b.csv'\n)\nFORMAT 'CSV' (delimiter ',' null '' escape '\"' quote '\"')\nENCODING 'UTF8'\nSEGMENT REJECT LIMIT 10 ROWS;\n"
        );
    }

    #[test]
    fn a_hypertable_is_printed_with_all_that_makes_it_one() {
        let hypertable = Hypertable {
            facts: vec![texts(&["12", "t"])],
            dimensions: vec![
                row(&[
                    Some("metrics"),
                    Some("ts"),
                    Some("Time"),
                    Some("7 days"),
                    None,
                    None,
                ]),
                row(&[
                    Some("metrics"),
                    Some("device"),
                    Some("Space"),
                    None,
                    None,
                    Some("4"),
                ]),
            ],
            compression: vec![texts(&["device", "ts DESC"])],
            jobs: vec![
                texts(&[
                    "1000",
                    "policy_retention",
                    "1 day",
                    "{\"drop_after\": \"30 days\", \"hypertable_id\": 1}",
                ]),
                texts(&[
                    "1001",
                    "policy_compression",
                    "12:00:00",
                    "{\"compress_after\": 86400}",
                ]),
                texts(&["1002", "my_job", "01:00:00", "{}"]),
            ],
        };
        assert_eq!(
            hypertable_statements("public", "metrics", &hypertable),
            "\n-- A hypertable of 12 chunks\n\
             SELECT create_hypertable('\"public\".\"metrics\"', by_range('ts', INTERVAL '7 days'));\n\
             SELECT add_dimension('\"public\".\"metrics\"', by_hash('device', 4));\n\
             ALTER TABLE \"public\".\"metrics\" SET (timescaledb.compress, \
             timescaledb.compress_segmentby = 'device', timescaledb.compress_orderby = 'ts DESC');\n\
             SELECT add_retention_policy('\"public\".\"metrics\"', drop_after => INTERVAL '30 days');\n\
             SELECT add_compression_policy('\"public\".\"metrics\"', compress_after => 86400);\n\
             -- Job 1002: my_job every 01:00:00 {}\n"
        );
        assert_eq!(
            hypertable_statements("public", "plain", &Hypertable::default()),
            ""
        );
    }

    #[test]
    fn a_dimension_is_noted_at_its_column() {
        let note = |cells: &[Option<&str>]| dimension_note(&row(cells)).map(|(_, _, note)| note);
        assert_eq!(
            note(&[
                Some("t"),
                Some("ts"),
                Some("Time"),
                Some("1 day"),
                None,
                None
            ])
            .as_deref(),
            Some("hypertable time dimension, chunks of 1 day")
        );
        assert_eq!(
            note(&[Some("t"), Some("d"), Some("Space"), None, None, Some("4")]).as_deref(),
            Some("hypertable space dimension, 4 partitions")
        );
    }

    #[test]
    fn a_continuous_aggregate_is_not_printed_as_a_plain_view() {
        assert_eq!(
            continuous_aggregate_ddl("public", "hourly", &texts(&["f", " SELECT 1;"])),
            "CREATE MATERIALIZED VIEW \"public\".\"hourly\"\nWITH (timescaledb.continuous, timescaledb.materialized_only = false) AS\nSELECT 1;\n"
        );
        let hypertable = Hypertable {
            jobs: vec![texts(&[
                "1003",
                "policy_refresh_continuous_aggregate",
                "01:00:00",
                "{\"start_offset\": \"3 days\", \"end_offset\": null}",
            ])],
            ..Hypertable::default()
        };
        assert_eq!(
            hypertable_statements("public", "hourly", &hypertable),
            "SELECT add_continuous_aggregate_policy('\"public\".\"hourly\"', start_offset => INTERVAL '3 days', end_offset => NULL, schedule_interval => INTERVAL '01:00:00');\n"
        );
    }

    #[test]
    fn a_connection_without_a_database_goes_to_the_one_the_server_has() {
        assert_eq!(default_database(DatabaseDriver::QuestDb), "qdb");
        assert_eq!(default_database(DatabaseDriver::Redshift), "dev");
        assert_eq!(default_database(DatabaseDriver::TimescaleDb), "postgres");
    }
}
