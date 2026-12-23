use crate::console_statements::statement_separators;
use crate::sql_ast::dialect_for_driver;
use crate::sql_binder::{self, ScopeBinding};
use crate::store::DatabaseStore;
use db_client::schema::TableKind;
use db_client::{ConnectionId, DatabaseDriver, QueryLanguage};
use editor::{CompletionContext, CompletionProvider, Editor};
use gpui::{App, Context, Entity, Hsla, Task, WeakEntity, Window};
use language::{Anchor, Buffer, CodeLabel, ToOffset};
use project::lsp_store::CompletionDocumentation;
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};
use sqlparser::dialect::Dialect;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use theme::ActiveTheme as _;
use ui::IconName;

pub(crate) const CORE_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "ON",
    "USING",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "AS",
    "DISTINCT",
    "ORDER",
    "GROUP",
    "BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "VIEW",
    "INDEX",
    "DROP",
    "ALTER",
    "ADD",
    "COLUMN",
    "PRIMARY",
    "KEY",
    "UNIQUE",
    "REFERENCES",
    "FOREIGN",
    "CONSTRAINT",
    "DEFAULT",
    "SHOW",
    "DESCRIBE",
    "EXPLAIN",
    "USE",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "UNION",
    "ALL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CAST",
    "ASC",
    "DESC",
    "WITH",
    "TRUNCATE",
];

const CORE_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NULLIF",
    "ABS",
    "ROUND",
    "FLOOR",
    "CEIL",
    "LENGTH",
    "LOWER",
    "UPPER",
    "TRIM",
    "REPLACE",
    "SUBSTRING",
    "CONCAT",
    "NOW",
];

const MYSQL_KEYWORDS: &[&str] = &[
    "AUTO_INCREMENT",
    "ENGINE",
    "UNSIGNED",
    "ZEROFILL",
    "DUPLICATE",
    "IGNORE",
    "REGEXP",
    "STRAIGHT_JOIN",
];
const MYSQL_FUNCTIONS: &[&str] = &[
    "IFNULL",
    "IF",
    "GROUP_CONCAT",
    "DATE_FORMAT",
    "UNIX_TIMESTAMP",
    "JSON_EXTRACT",
    "CURDATE",
];

const POSTGRES_KEYWORDS: &[&str] = &[
    "RETURNING",
    "ILIKE",
    "SIMILAR",
    "LATERAL",
    "ARRAY",
    "SERIAL",
    "BIGSERIAL",
    "JSONB",
    "USING",
    "CONFLICT",
    "DO",
    "RECURSIVE",
];
const POSTGRES_FUNCTIONS: &[&str] = &[
    "COALESCE",
    "GREATEST",
    "LEAST",
    "JSONB_BUILD_OBJECT",
    "JSON_AGG",
    "ARRAY_AGG",
    "TO_CHAR",
    "GENERATE_SERIES",
    "STRING_AGG",
];

const SQLITE_KEYWORDS: &[&str] = &[
    "AUTOINCREMENT",
    "WITHOUT",
    "ROWID",
    "PRAGMA",
    "VACUUM",
    "GLOB",
    "ATTACH",
    "DETACH",
];
const SQLITE_FUNCTIONS: &[&str] = &["IFNULL", "TYPEOF", "DATETIME", "STRFTIME", "JSON_EXTRACT"];

const CLICKHOUSE_KEYWORDS: &[&str] = &[
    "ENGINE",
    "PARTITION",
    "PREWHERE",
    "FINAL",
    "SAMPLE",
    "MATERIALIZED",
    "TTL",
    "ARRAY",
    "FORMAT",
    "SETTINGS",
    "TOTALS",
];
const CLICKHOUSE_FUNCTIONS: &[&str] = &[
    "toDateTime",
    "toDate",
    "uniq",
    "arrayJoin",
    "groupArray",
    "quantile",
    "countIf",
    "arrayMap",
    "arrayFilter",
    "groupUniqArray",
    "sumIf",
    "avgIf",
    "uniqExact",
    "uniqCombined",
    "toStartOfDay",
    "toStartOfMonth",
    "multiIf",
];

// CQL overlaps heavily with CORE_KEYWORDS (SELECT/FROM/WHERE/INSERT/UPDATE/...)
// but has its own clauses with no SQL equivalent.
const CASSANDRA_KEYWORDS: &[&str] = &[
    "ALLOW",
    "FILTERING",
    "KEYSPACE",
    "CONTAINS",
    "MATERIALIZED",
    "COUNTER",
    "STATIC",
    "FROZEN",
    "IF",
];
const CASSANDRA_FUNCTIONS: &[&str] = &["TOKEN", "TTL", "WRITETIME", "UUID", "NOW", "TOJSON"];

const MARIADB_KEYWORDS: &[&str] = &[
    "AUTO_INCREMENT",
    "ENGINE",
    "UNSIGNED",
    "ZEROFILL",
    "DUPLICATE",
    "IGNORE",
    "REGEXP",
    "STRAIGHT_JOIN",
    "RETURNING",
    "RECURSIVE",
    "SEQUENCE",
    "PERSISTENT",
    "VERSIONING",
];
const MARIADB_FUNCTIONS: &[&str] = &[
    "IFNULL",
    "IF",
    "GROUP_CONCAT",
    "DATE_FORMAT",
    "UNIX_TIMESTAMP",
    "JSON_EXTRACT",
    "JSON_VALUE",
    "JSON_QUERY",
    "CURDATE",
    "NEXTVAL",
    "LASTVAL",
];

const COCKROACH_KEYWORDS: &[&str] = &[
    "RETURNING",
    "ILIKE",
    "SIMILAR",
    "LATERAL",
    "ARRAY",
    "SERIAL",
    "JSONB",
    "USING",
    "CONFLICT",
    "DO",
    "RECURSIVE",
    "UPSERT",
    "STRING",
    "STORING",
    "CANCEL",
    "JOBS",
    "SYSTEM",
    "LOCALITY",
];
const COCKROACH_FUNCTIONS: &[&str] = &[
    "GREATEST",
    "LEAST",
    "JSONB_BUILD_OBJECT",
    "JSON_AGG",
    "ARRAY_AGG",
    "TO_CHAR",
    "GENERATE_SERIES",
    "STRING_AGG",
    "GEN_RANDOM_UUID",
    "UNIQUE_ROWID",
    "CLUSTER_LOGICAL_TIMESTAMP",
];

const SQL_SERVER_KEYWORDS: &[&str] = &[
    "TOP",
    "OUTPUT",
    "INSERTED",
    "DELETED",
    "IDENTITY",
    "NVARCHAR",
    "MERGE",
    "APPLY",
    "PIVOT",
    "UNPIVOT",
    "OVER",
    "PARTITION",
    "OFFSET",
    "ROWS",
    "FETCH",
    "NEXT",
    "ONLY",
    "EXEC",
    "DECLARE",
    "NOLOCK",
];
const SQL_SERVER_FUNCTIONS: &[&str] = &[
    "ISNULL",
    "IIF",
    "LEN",
    "GETDATE",
    "SYSUTCDATETIME",
    "DATEADD",
    "DATEDIFF",
    "DATEPART",
    "EOMONTH",
    "CONVERT",
    "TRY_CONVERT",
    "TRY_CAST",
    "CHARINDEX",
    "PATINDEX",
    "STUFF",
    "STRING_AGG",
    "FORMAT",
    "NEWID",
    "SCOPE_IDENTITY",
    "OBJECT_ID",
    "ROW_NUMBER",
    "JSON_VALUE",
];

const TRINO_KEYWORDS: &[&str] = &[
    "UNNEST",
    "ORDINALITY",
    "OFFSET",
    "FETCH",
    "RECURSIVE",
    "TABLESAMPLE",
    "ROLLUP",
    "CUBE",
    "MATCH_RECOGNIZE",
    "ARRAY",
    "MAP",
    "ROW",
    "CATALOGS",
    "SCHEMAS",
    "SESSION",
];
const TRINO_FUNCTIONS: &[&str] = &[
    "TRY",
    "TRY_CAST",
    "IF",
    "DATE_TRUNC",
    "DATE_ADD",
    "DATE_DIFF",
    "DATE_FORMAT",
    "FROM_UNIXTIME",
    "APPROX_DISTINCT",
    "APPROX_PERCENTILE",
    "ARBITRARY",
    "MAX_BY",
    "MIN_BY",
    "ARRAY_AGG",
    "MAP_AGG",
    "CARDINALITY",
    "ELEMENT_AT",
    "JSON_EXTRACT",
    "JSON_EXTRACT_SCALAR",
    "REGEXP_LIKE",
    "SPLIT_PART",
    "ROW_NUMBER",
];

const SNOWFLAKE_KEYWORDS: &[&str] = &[
    "QUALIFY",
    "ILIKE",
    "LATERAL",
    "FLATTEN",
    "PIVOT",
    "UNPIVOT",
    "SAMPLE",
    "TOP",
    "OFFSET",
    "FETCH",
    "ASOF",
    "MATCH_CONDITION",
    "MATCH_RECOGNIZE",
    "CLONE",
    "TRANSIENT",
    "VARIANT",
    "WAREHOUSE",
    "WAREHOUSES",
    "SCHEMAS",
    "OBJECTS",
];
const SNOWFLAKE_FUNCTIONS: &[&str] = &[
    "IFF",
    "NVL",
    "ZEROIFNULL",
    "TRY_CAST",
    "TRY_TO_NUMBER",
    "TO_VARCHAR",
    "TO_DATE",
    "TO_TIMESTAMP",
    "CONVERT_TIMEZONE",
    "DATEADD",
    "DATEDIFF",
    "DATE_TRUNC",
    "PARSE_JSON",
    "GET_PATH",
    "OBJECT_CONSTRUCT",
    "ARRAY_AGG",
    "LISTAGG",
    "APPROX_COUNT_DISTINCT",
    "REGEXP_SUBSTR",
    "SPLIT_PART",
    "ROW_NUMBER",
    "GET_DDL",
    "RESULT_SCAN",
];

const BIGQUERY_KEYWORDS: &[&str] = &[
    "QUALIFY",
    "UNNEST",
    "STRUCT",
    "ARRAY",
    "EXCEPT DISTINCT",
    "INTERSECT DISTINCT",
    "TABLESAMPLE",
    "SYSTEM_TIME",
    "OFFSET",
    "WINDOW",
    "PIVOT",
    "UNPIVOT",
    "RECURSIVE",
    "PARTITION",
    "CLUSTER",
    "OPTIONS",
    "INT64",
    "FLOAT64",
    "STRING",
    "BYTES",
];
const BIGQUERY_FUNCTIONS: &[&str] = &[
    "IF",
    "IFNULL",
    "SAFE_CAST",
    "SAFE_DIVIDE",
    "SAFE_OFFSET",
    "DATE_TRUNC",
    "DATE_DIFF",
    "DATE_ADD",
    "TIMESTAMP_TRUNC",
    "TIMESTAMP_DIFF",
    "FORMAT_DATE",
    "PARSE_DATE",
    "GENERATE_ARRAY",
    "GENERATE_DATE_ARRAY",
    "ARRAY_AGG",
    "ARRAY_LENGTH",
    "ARRAY_TO_STRING",
    "STRING_AGG",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "COUNTIF",
    "ANY_VALUE",
    "JSON_VALUE",
    "JSON_QUERY",
    "TO_JSON_STRING",
    "REGEXP_CONTAINS",
    "REGEXP_EXTRACT",
    "ROW_NUMBER",
];

/// PartiQL as DynamoDB takes it is a few statements on one table.
const PARTIQL_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "BETWEEN",
    "IS",
    "NULL",
    "MISSING",
    "ORDER",
    "BY",
    "ASC",
    "DESC",
    "LIMIT",
    "INSERT",
    "INTO",
    "VALUE",
    "UPDATE",
    "SET",
    "REMOVE",
    "DELETE",
    "RETURNING",
];
const PARTIQL_FUNCTIONS: &[&str] = &["attribute_type", "begins_with", "contains", "size"];

const INFLUXDB_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "GROUP",
    "BY",
    "FILL",
    "ORDER",
    "ASC",
    "DESC",
    "LIMIT",
    "OFFSET",
    "SHOW",
    "DATABASES",
    "MEASUREMENTS",
    "TAG",
    "FIELD",
    "KEYS",
    "VALUES",
    "SERIES",
    "TABLES",
    "COLUMNS",
    "EXPLAIN",
];
const INFLUXDB_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "MEAN",
    "AVG",
    "MIN",
    "MAX",
    "FIRST",
    "LAST",
    "MEDIAN",
    "PERCENTILE",
    "STDDEV",
    "DERIVATIVE",
    "DIFFERENCE",
    "DATE_BIN",
    "NOW",
];

const CYPHER_KEYWORDS: &[&str] = &[
    "MATCH",
    "OPTIONAL",
    "WHERE",
    "RETURN",
    "WITH",
    "UNWIND",
    "ORDER",
    "BY",
    "ASC",
    "DESC",
    "SKIP",
    "LIMIT",
    "DISTINCT",
    "AS",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "STARTS",
    "ENDS",
    "CONTAINS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "UNION",
    "CALL",
    "YIELD",
    "CREATE",
    "MERGE",
    "ON",
    "SET",
    "REMOVE",
    "DELETE",
    "DETACH",
    "FOREACH",
    "SHOW",
    "INDEX",
    "CONSTRAINT",
    "EXPLAIN",
    "PROFILE",
];
const CYPHER_FUNCTIONS: &[&str] = &[
    "count",
    "collect",
    "sum",
    "avg",
    "min",
    "max",
    "labels",
    "type",
    "properties",
    "keys",
    "elementId",
    "startNode",
    "endNode",
    "nodes",
    "relationships",
    "length",
    "size",
    "coalesce",
    "shortestPath",
    "date",
    "datetime",
    "duration",
    "toInteger",
    "toFloat",
    "toString",
    "toLower",
    "toUpper",
    "split",
    "range",
];

fn keywords_for(driver: DatabaseDriver) -> Vec<&'static str> {
    let extra = match driver {
        DatabaseDriver::MySQL => MYSQL_KEYWORDS,
        DatabaseDriver::PostgreSQL => POSTGRES_KEYWORDS,
        DatabaseDriver::SQLite => SQLITE_KEYWORDS,
        DatabaseDriver::ClickHouse => CLICKHOUSE_KEYWORDS,
        DatabaseDriver::Cassandra => CASSANDRA_KEYWORDS,
        DatabaseDriver::Redis => &[],
        DatabaseDriver::MongoDB => &[],
        DatabaseDriver::Aerospike => &[],
        DatabaseDriver::SqlServer => SQL_SERVER_KEYWORDS,
        DatabaseDriver::MariaDb => MARIADB_KEYWORDS,
        DatabaseDriver::CockroachDb => COCKROACH_KEYWORDS,
        DatabaseDriver::Trino => TRINO_KEYWORDS,
        DatabaseDriver::Snowflake => SNOWFLAKE_KEYWORDS,
        DatabaseDriver::BigQuery => BIGQUERY_KEYWORDS,
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => &[],
        // None of these has all the words that the dialects of SQL have in common.
        DatabaseDriver::Neo4j => return CYPHER_KEYWORDS.to_vec(),
        DatabaseDriver::DynamoDb => return PARTIQL_KEYWORDS.to_vec(),
        DatabaseDriver::InfluxDb => return INFLUXDB_KEYWORDS.to_vec(),
    };
    CORE_KEYWORDS.iter().chain(extra.iter()).copied().collect()
}

fn functions_for(driver: DatabaseDriver) -> Vec<&'static str> {
    let extra = match driver {
        DatabaseDriver::MySQL => MYSQL_FUNCTIONS,
        DatabaseDriver::PostgreSQL => POSTGRES_FUNCTIONS,
        DatabaseDriver::SQLite => SQLITE_FUNCTIONS,
        DatabaseDriver::ClickHouse => CLICKHOUSE_FUNCTIONS,
        DatabaseDriver::Cassandra => CASSANDRA_FUNCTIONS,
        DatabaseDriver::Redis => &[],
        DatabaseDriver::MongoDB => &[],
        DatabaseDriver::Aerospike => &[],
        DatabaseDriver::SqlServer => SQL_SERVER_FUNCTIONS,
        DatabaseDriver::MariaDb => MARIADB_FUNCTIONS,
        DatabaseDriver::CockroachDb => COCKROACH_FUNCTIONS,
        DatabaseDriver::Trino => TRINO_FUNCTIONS,
        DatabaseDriver::Snowflake => SNOWFLAKE_FUNCTIONS,
        DatabaseDriver::BigQuery => BIGQUERY_FUNCTIONS,
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => &[],
        DatabaseDriver::Neo4j => return CYPHER_FUNCTIONS.to_vec(),
        DatabaseDriver::DynamoDb => return PARTIQL_FUNCTIONS.to_vec(),
        DatabaseDriver::InfluxDb => return INFLUXDB_FUNCTIONS.to_vec(),
    };
    CORE_FUNCTIONS.iter().chain(extra.iter()).copied().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextKind {
    Tables,
    Columns,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableRef {
    pub(crate) name: String,
    pub(crate) alias: Option<String>,
    pub(crate) schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedContext {
    qualifier: Option<String>,
    kind: ContextKind,
    tables_in_scope: Vec<TableRef>,
    cte_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Schema,
    Table,
    View,
    Column,
    Trigger,
    Keyword,
    Function,
}

impl ItemKind {
    fn rank(self) -> u8 {
        match self {
            ItemKind::Column => 0,
            ItemKind::Table => 1,
            ItemKind::View => 2,
            ItemKind::Schema => 3,
            ItemKind::Trigger => 4,
            ItemKind::Function => 5,
            ItemKind::Keyword => 6,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ItemKind::Schema => "schema",
            ItemKind::Table => "table",
            ItemKind::View => "view",
            ItemKind::Column => "column",
            ItemKind::Trigger => "trigger",
            ItemKind::Keyword => "keyword",
            ItemKind::Function => "function",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateItem {
    text: String,
    kind: ItemKind,
    detail: Option<String>,
}

/// Owned snapshot of the schema cache for the active connection, so candidate
/// building is a pure function (no GPUI context) and unit-testable.
#[derive(Debug, Default, Clone)]
struct SchemaSnapshot {
    databases: Vec<String>,
    tables: Vec<(String, bool)>,
    columns_by_table: HashMap<String, Vec<(String, String)>>,
    schema_objects: HashMap<String, Vec<(String, bool)>>,
    triggers: Vec<String>,
}

fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Text of the statement under the cursor: everything after the last `;`.
fn current_statement(text_before: &str) -> &str {
    match text_before.rfind(';') {
        Some(index) => &text_before[index + 1..],
        None => text_before,
    }
}

/// Text of the SQL statement under the cursor: everything after the last
/// separator, written or implied by where the grammar ends the statement above.
fn current_sql_statement<'a>(text_before: &'a str, dialect: Option<&dyn Dialect>) -> &'a str {
    match statement_separators(text_before, dialect).last() {
        Some(index) => &text_before[index + 1..],
        None => text_before,
    }
}

/// Identifier that sits immediately before a trailing `.` (after stripping the
/// word currently being typed). `from instruments.spl` -> `instruments`.
fn extract_qualifier(text_before: &str) -> Option<String> {
    let before_word = text_before.trim_end_matches(is_identifier_char);
    let before_dot = before_word.strip_suffix('.')?;
    let qualifier: String = before_dot
        .chars()
        .rev()
        .take_while(|c| is_identifier_char(*c))
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if qualifier.is_empty() {
        None
    } else {
        Some(qualifier)
    }
}

fn upper_words(statement: &str) -> Vec<String> {
    statement
        .split(|c: char| !is_identifier_char(c))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_uppercase())
        .collect()
}

/// Whether the cursor expects table-like names or column-like names, based on
/// the most recent significant clause keyword in the current statement.
fn clause_kind(statement_before: &str) -> ContextKind {
    let words = upper_words(statement_before);
    for word in words.iter().rev() {
        match word.as_str() {
            "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "DESCRIBE" | "DESC" => {
                return ContextKind::Tables;
            }
            "SELECT" | "WHERE" | "ON" | "SET" | "HAVING" | "USING" | "AND" | "OR" | "ORDER"
            | "GROUP" => {
                return ContextKind::Columns;
            }
            _ => {}
        }
    }
    ContextKind::Tables
}

/// Tables (with optional aliases) referenced in the FROM/JOIN clauses of the
/// current statement, used to resolve `alias.` and to scope column suggestions.
pub(crate) fn parse_table_refs(statement: &str) -> Vec<TableRef> {
    let tokens: Vec<&str> = statement
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    let stop = [
        "WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "OFFSET", "SET", "ON", "USING", "VALUES",
        "SELECT", "UNION",
    ];
    let mut refs = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let keyword = tokens[index].to_uppercase();
        let collecting = keyword == "FROM" || keyword == "JOIN" || keyword == "INTO";
        if !collecting {
            index += 1;
            continue;
        }
        index += 1;
        while index < tokens.len() {
            let raw = tokens[index];
            let upper = raw.to_uppercase();
            if stop.contains(&upper.as_str()) || upper == "JOIN" || upper == "FROM" {
                break;
            }
            let (schema, name) = split_qualified(raw);
            if name.is_empty() {
                index += 1;
                continue;
            }
            let mut table_ref = TableRef {
                name,
                alias: None,
                schema,
            };
            // Optional alias: `table alias` or `table AS alias`.
            let mut look = index + 1;
            if look < tokens.len() && tokens[look].eq_ignore_ascii_case("AS") {
                look += 1;
            }
            if look < tokens.len() {
                let candidate = tokens[look];
                let candidate_upper = candidate.to_uppercase();
                let is_keyword = stop.contains(&candidate_upper.as_str())
                    || candidate_upper == "JOIN"
                    || candidate_upper == "INNER"
                    || candidate_upper == "LEFT"
                    || candidate_upper == "RIGHT"
                    || candidate_upper == "FULL"
                    || candidate_upper == "CROSS"
                    || candidate_upper == "OUTER";
                if !is_keyword && candidate.chars().all(is_identifier_char) {
                    table_ref.alias = Some(candidate.to_string());
                    index = look;
                }
            }
            refs.push(table_ref);
            index += 1;
        }
    }
    refs
}

/// Splits a possibly-qualified name into its schema (the segment before the
/// last dot, if any) and the final name segment, trimming quotes and parens.
fn split_qualified(raw: &str) -> (Option<String>, String) {
    let trim = |s: &str| {
        s.trim_matches(|c: char| c == '`' || c == '"' || c == '(' || c == ')')
            .to_string()
    };
    match raw.rsplit_once('.') {
        Some((schema, name)) => {
            let schema = trim(schema);
            (
                if schema.is_empty() {
                    None
                } else {
                    Some(schema)
                },
                trim(name),
            )
        }
        None => (None, trim(raw)),
    }
}

/// Byte index just after the innermost unmatched `(` before the cursor, so
/// FROM/JOIN scoping prefers a subquery's tables over the outer query. Zero
/// when the cursor is not inside an open parenthesis.
pub(crate) fn innermost_scope_start(statement_before: &str) -> usize {
    let mut open_stack: Vec<usize> = Vec::new();
    for (index, ch) in statement_before.char_indices() {
        if ch == '(' {
            open_stack.push(index + ch.len_utf8());
        } else if ch == ')' {
            open_stack.pop();
        }
    }
    open_stack.last().copied().unwrap_or(0)
}

/// Splits a statement into identifier tokens plus standalone `(` / `)` tokens.
fn tokens_with_parens(statement: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in statement.chars() {
        if is_identifier_char(ch) {
            current.push(ch);
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            if ch == '(' || ch == ')' {
                tokens.push(ch.to_string());
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Names of common table expressions defined by a leading `WITH a AS (...), b
/// AS (...)`, matched as an identifier directly followed by `AS (`.
fn parse_cte_names(statement: &str) -> Vec<String> {
    if !statement.trim_start().to_uppercase().starts_with("WITH") {
        return Vec::new();
    }
    let tokens = tokens_with_parens(statement);
    let mut names = Vec::new();
    for window in tokens.windows(3) {
        let [name, as_word, paren] = window else {
            continue;
        };
        if as_word.eq_ignore_ascii_case("AS")
            && paren == "("
            && name.chars().all(is_identifier_char)
            && !name.is_empty()
            && !name.eq_ignore_ascii_case("WITH")
            && !name.eq_ignore_ascii_case("RECURSIVE")
        {
            names.push(name.clone());
        }
    }
    names
}

fn parse_context(text_before: &str, dialect: Option<&dyn Dialect>) -> ParsedContext {
    let statement = current_sql_statement(text_before, dialect);
    let scope = &statement[innermost_scope_start(statement)..];
    ParsedContext {
        qualifier: extract_qualifier(text_before),
        kind: clause_kind(statement),
        tables_in_scope: parse_table_refs(scope),
        cte_names: parse_cte_names(statement),
    }
}

/// The AST binder's answer to "which tables/aliases are visible here" for the
/// statement containing `cursor_offset`, converted to the same [`TableRef`]
/// shape [`build_candidates`] already consumes -- so the existing
/// ranking/filtering logic needs no changes, only where its input tables come
/// from. A derived-table/CTE alias becomes a `TableRef` whose `name` equals
/// the alias itself; `extra_columns` carries that alias's own projected
/// column names, to be injected into the schema snapshot before completion
/// runs, since there is no real table to look them up from.
///
/// Returns `None` when the statement under the cursor doesn't fully parse --
/// most commonly because it is still being typed, since a dangling qualifier
/// (`alias.`) with nothing typed after it is not yet valid SQL. The caller
/// falls back to the heuristic scanner in that case, exactly as navigation
/// does.
fn ast_tables_in_scope(
    full_text: &str,
    driver: DatabaseDriver,
    cursor_offset: usize,
) -> Option<(Vec<TableRef>, HashMap<String, Vec<String>>)> {
    let bindings = sql_binder::scope_bindings_at(full_text, driver, cursor_offset)?;
    let mut table_refs = Vec::with_capacity(bindings.len());
    let mut extra_columns = HashMap::new();
    for (alias, binding) in bindings {
        match binding {
            ScopeBinding::Real { database, table } => {
                table_refs.push(TableRef {
                    name: table,
                    alias: Some(alias),
                    schema: database,
                });
            }
            ScopeBinding::Derived { columns } => {
                table_refs.push(TableRef {
                    name: alias.clone(),
                    alias: Some(alias.clone()),
                    schema: None,
                });
                extra_columns.insert(alias, columns);
            }
        }
    }
    Some((table_refs, extra_columns))
}

/// Resolves a qualifier to the referenced table: an alias maps to its table,
/// otherwise a direct table-name match maps to itself.
pub(crate) fn resolve_table_ref<'a>(
    qualifier: &str,
    tables: &'a [TableRef],
) -> Option<&'a TableRef> {
    tables
        .iter()
        .find(|t| {
            t.alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(qualifier))
        })
        .or_else(|| {
            tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(qualifier))
        })
}

fn resolve_table(qualifier: &str, tables: &[TableRef]) -> Option<String> {
    resolve_table_ref(qualifier, tables).map(|t| t.name.clone())
}

// Methods the Mongo provider actually executes -- see the method match in
// `db_client::mongo_provider`. Keeping this list in sync with that match is a
// hidden constraint: suggesting a method here the provider doesn't implement
// would autocomplete into a runtime "unsupported command" error.
const MONGO_SHELL_METHODS: &[&str] = &[
    "find",
    "findOne",
    "insertOne",
    "insertMany",
    "updateOne",
    "updateMany",
    "deleteOne",
    "deleteMany",
    "replaceOne",
    "findOneAndUpdate",
    "findOneAndDelete",
    "findOneAndReplace",
    "aggregate",
    "countDocuments",
    "count",
    "distinct",
    "bulkWrite",
    "drop",
    "createIndex",
    "dropIndex",
    "getIndexes",
    "stats",
    "estimatedDocumentCount",
    "renameCollection",
];

// A curated set of the most frequently used Redis commands, offered as
// completion candidates. Unlike `MONGO_SHELL_METHODS`, this is not an
// exhaustive "supported" list -- `RedisProvider::execute_query` forwards any
// command name straight to the `redis` crate, so an unlisted command still
// works, it just won't be suggested.
const REDIS_COMMANDS: &[&str] = &[
    "GET",
    "SET",
    "DEL",
    "EXISTS",
    "EXPIRE",
    "TTL",
    "PERSIST",
    "TYPE",
    "KEYS",
    "SCAN",
    "INCR",
    "DECR",
    "APPEND",
    "STRLEN",
    "MGET",
    "MSET",
    "HGET",
    "HSET",
    "HGETALL",
    "HDEL",
    "HKEYS",
    "HVALS",
    "HLEN",
    "HEXISTS",
    "LPUSH",
    "RPUSH",
    "LPOP",
    "RPOP",
    "LRANGE",
    "LLEN",
    "LINDEX",
    "SADD",
    "SREM",
    "SMEMBERS",
    "SISMEMBER",
    "SCARD",
    "SUNION",
    "SINTER",
    "SDIFF",
    "ZADD",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "ZSCORE",
    "ZRANK",
    "ZCARD",
    "ZCOUNT",
    "ZREM",
    "RENAME",
    "COPY",
    "DUMP",
    "RESTORE",
    "OBJECT",
    "DBSIZE",
    "FLUSHDB",
    "PING",
    "ECHO",
];

/// Redis commands (`COMMAND key [args...]`) are whitespace-tokenized, not
/// SQL, so the SQL-shaped `ParsedContext`/keyword tables above don't apply.
/// This offers command names at the start of a statement, and known key
/// names (from the connection's schema snapshot) right after the command.
fn redis_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let statement = current_statement(text_before).trim_start();
    match statement.split_once(char::is_whitespace) {
        None => REDIS_COMMANDS
            .iter()
            .map(|command| CandidateItem {
                text: (*command).to_string(),
                kind: ItemKind::Function,
                detail: None,
            })
            .collect(),
        Some((_, after_command)) => {
            let key_part = after_command.trim_start();
            if key_part.contains(char::is_whitespace) {
                // Already past the first argument -- no more suggestions.
                return Vec::new();
            }
            schema
                .tables
                .iter()
                .map(|(name, _)| CandidateItem {
                    text: name.clone(),
                    kind: ItemKind::Table,
                    detail: None,
                })
                .collect()
        }
    }
}

const SEARCH_REQUEST_METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "HEAD"];
const SEARCH_REQUEST_ENDPOINTS: &[&str] = &[
    "_search",
    "_count",
    "_mapping",
    "_settings",
    "_doc",
    "_bulk",
    "_cat/indices",
    "_cluster/health",
];

/// The request line of a search engine's console: a method, then a path made of
/// index names and endpoints. The JSON under it is left alone.
fn search_request_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let line = text_before.lines().next_back().unwrap_or_default();
    let line = if text_before.ends_with('\n') {
        ""
    } else {
        line
    };
    let Some((method, path)) = line.trim_start().split_once(char::is_whitespace) else {
        return SEARCH_REQUEST_METHODS
            .iter()
            .map(|method| CandidateItem {
                text: (*method).to_string(),
                kind: ItemKind::Keyword,
                detail: None,
            })
            .collect();
    };
    let is_a_path = SEARCH_REQUEST_METHODS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(method))
        && !path.trim_start().contains(char::is_whitespace);
    if !is_a_path {
        return Vec::new();
    }
    let indexes = schema.tables.iter().map(|(name, _)| CandidateItem {
        text: name.clone(),
        kind: ItemKind::Table,
        detail: None,
    });
    let endpoints = SEARCH_REQUEST_ENDPOINTS
        .iter()
        .map(|endpoint| CandidateItem {
            text: (*endpoint).to_string(),
            kind: ItemKind::Function,
            detail: None,
        });
    indexes.chain(endpoints).collect()
}

/// Labels right after `(:` or `(n:`, relationship types right after `[:` or
/// `[r:`, and the words of the language everywhere else. The tree lists both kinds
/// with their brackets on, which are left out of what is typed in.
fn cypher_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let before_word = text_before
        .trim_end_matches(|character: char| character.is_alphanumeric() || character == '_');
    if let Some(before_colon) = before_word.strip_suffix(':') {
        let bracket = before_colon
            .trim_end_matches(|character: char| {
                character.is_alphanumeric() || matches!(character, '_' | ':' | '|' | '&')
            })
            .chars()
            .next_back();
        let (opening, closing) = if bracket == Some('[') {
            ("[:", ']')
        } else {
            ("(:", ')')
        };
        return schema
            .tables
            .iter()
            .filter_map(|(name, _)| name.strip_prefix(opening)?.strip_suffix(closing))
            .map(|name| CandidateItem {
                text: name.to_string(),
                kind: ItemKind::Table,
                detail: None,
            })
            .collect();
    }
    let keywords = CYPHER_KEYWORDS.iter().map(|word| (word, ItemKind::Keyword));
    let functions = CYPHER_FUNCTIONS
        .iter()
        .map(|word| (word, ItemKind::Function));
    keywords
        .chain(functions)
        .map(|(word, kind)| CandidateItem {
            text: (*word).to_string(),
            kind,
            detail: None,
        })
        .collect()
}

/// MongoDB shell queries (`db.<collection>.<method>(...)`) are JS
/// method-chaining, not SQL, so the SQL-shaped `ParsedContext`/keyword tables
/// above don't apply. This offers collection names right after `db.` and
/// method names right after `db.<collection>.`.
fn mongo_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let statement = current_statement(text_before).trim_start();
    let Some(after_db) = statement.strip_prefix("db.") else {
        return Vec::new();
    };
    match after_db.split_once('.') {
        None => schema
            .tables
            .iter()
            .map(|(name, _)| CandidateItem {
                text: name.clone(),
                kind: ItemKind::Table,
                detail: None,
            })
            .collect(),
        Some(_) => MONGO_SHELL_METHODS
            .iter()
            .map(|method| CandidateItem {
                text: method.to_string(),
                kind: ItemKind::Function,
                detail: None,
            })
            .collect(),
    }
}

/// The tables whose columns the context can offer, in lower case: the one that
/// the qualifier names, or every table in scope.
fn tables_offering_columns(context: &ParsedContext) -> Vec<String> {
    match &context.qualifier {
        Some(qualifier) => vec![
            resolve_table(qualifier, &context.tables_in_scope)
                .unwrap_or_else(|| qualifier.clone())
                .to_lowercase(),
        ],
        None => context
            .tables_in_scope
            .iter()
            .map(|table| table.name.to_lowercase())
            .collect(),
    }
}

/// Pure candidate builder: turns a schema snapshot + parsed context + dialect
/// into the ordered list of suggestions, before any prefix filtering (the
/// editor filters interactively).
fn build_candidates(
    context: &ParsedContext,
    schema: &SchemaSnapshot,
    driver: DatabaseDriver,
    text_before: &str,
) -> Vec<CandidateItem> {
    if driver == DatabaseDriver::MongoDB {
        return mongo_completions(text_before, schema);
    }
    if driver == DatabaseDriver::Redis {
        return redis_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::SearchRequests {
        return search_request_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::Cypher {
        return cypher_completions(text_before, schema);
    }

    let mut items: Vec<CandidateItem> = Vec::new();

    if let Some(qualifier) = &context.qualifier {
        // `schema.` -> the objects of that schema.
        if let Some(objects) = schema.schema_objects.get(qualifier) {
            for (name, is_view) in objects {
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: if *is_view {
                        ItemKind::View
                    } else {
                        ItemKind::Table
                    },
                    detail: None,
                });
            }
        }
        // `alias.`/`table.` -> that table's columns.
        for table in tables_offering_columns(context) {
            let Some(columns) = schema.columns_by_table.get(&table) else {
                continue;
            };
            for (name, data_type) in columns {
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: ItemKind::Column,
                    detail: Some(data_type.clone()),
                });
            }
        }
        return dedup_sorted(items);
    }

    match context.kind {
        ContextKind::Columns => {
            for table in tables_offering_columns(context) {
                if let Some(columns) = schema.columns_by_table.get(&table) {
                    for (name, data_type) in columns {
                        items.push(CandidateItem {
                            text: name.clone(),
                            kind: ItemKind::Column,
                            detail: Some(data_type.clone()),
                        });
                    }
                }
            }
            for function in functions_for(driver) {
                items.push(CandidateItem {
                    text: function.to_string(),
                    kind: ItemKind::Function,
                    detail: None,
                });
            }
        }
        ContextKind::Tables => {
            for (name, is_view) in &schema.tables {
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: if *is_view {
                        ItemKind::View
                    } else {
                        ItemKind::Table
                    },
                    detail: None,
                });
            }
            for cte in &context.cte_names {
                items.push(CandidateItem {
                    text: cte.clone(),
                    kind: ItemKind::Table,
                    detail: None,
                });
            }
            for database in &schema.databases {
                items.push(CandidateItem {
                    text: database.clone(),
                    kind: ItemKind::Schema,
                    detail: None,
                });
            }
            for trigger in &schema.triggers {
                items.push(CandidateItem {
                    text: trigger.clone(),
                    kind: ItemKind::Trigger,
                    detail: None,
                });
            }
        }
    }

    for keyword in keywords_for(driver) {
        items.push(CandidateItem {
            text: keyword.to_string(),
            kind: ItemKind::Keyword,
            detail: None,
        });
    }

    dedup_sorted(items)
}

fn dedup_sorted(mut items: Vec<CandidateItem>) -> Vec<CandidateItem> {
    items.sort_by_cached_key(|item| (item.kind.rank(), item.text.to_lowercase()));
    items.dedup_by(|a, b| a.text == b.text && a.kind == b.kind);
    items
}

pub struct SqlCompletionProvider {
    store: WeakEntity<DatabaseStore>,
    connection_id: Option<ConnectionId>,
}

impl SqlCompletionProvider {
    pub fn new(store: WeakEntity<DatabaseStore>, connection_id: Option<ConnectionId>) -> Self {
        Self {
            store,
            connection_id,
        }
    }

    fn text_before(buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> String {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        snapshot.text_for_range(0..offset).collect()
    }

    fn compute_replace_range(buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> Range<Anchor> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let text_before: String = snapshot.text_for_range(0..offset).collect();
        let start = snapshot.anchor_before(offset - trailing_identifier_byte_len(&text_before));
        let end = snapshot.anchor_after(offset);
        start..end
    }
}

#[derive(Clone, Copy)]
struct IconColors {
    accent: Hsla,
    muted: Hsla,
    default: Hsla,
}

/// Type icon for a suggestion. Keywords stay icon-less so they read as plain
/// language tokens rather than schema objects.
fn icon_for(kind: ItemKind) -> Option<IconName> {
    match kind {
        ItemKind::Schema => Some(IconName::DatabaseZap),
        ItemKind::Table => Some(IconName::ListTree),
        ItemKind::View => Some(IconName::Eye),
        ItemKind::Column => Some(IconName::SquareDot),
        ItemKind::Trigger => Some(IconName::BoltFilled),
        ItemKind::Function => Some(IconName::Code),
        ItemKind::Keyword => None,
    }
}

fn icon_color_for(kind: ItemKind, colors: &IconColors) -> Option<Hsla> {
    match kind {
        ItemKind::Schema | ItemKind::Table | ItemKind::View => Some(colors.accent),
        ItemKind::Column => Some(colors.muted),
        ItemKind::Trigger | ItemKind::Function => Some(colors.default),
        ItemKind::Keyword => None,
    }
}

fn make_completion(
    item: &CandidateItem,
    replace_range: Range<Anchor>,
    colors: &IconColors,
) -> Completion {
    let detail = match (&item.detail, item.kind) {
        (Some(data_type), ItemKind::Column) => format!("column · {data_type}"),
        _ => item.kind.label().to_string(),
    };
    Completion {
        replace_range,
        new_text: item.text.clone(),
        label: CodeLabel::plain(item.text.clone(), None),
        documentation: Some(CompletionDocumentation::SingleLine(detail.into())),
        source: CompletionSource::Custom,
        icon_path: icon_for(item.kind).map(|icon| icon.path().into()),
        icon_color: icon_color_for(item.kind, colors),
        match_start: None,
        snippet_deduplication_key: None,
        insert_text_mode: None,
        confirm: None,
        group: None,
    }
}

/// Connection used for completion: the editor's bound connection when it is
/// connected, otherwise the store's active connection. Returns its id, dialect,
/// and the database to complete against.
fn resolve_connection(
    store: &DatabaseStore,
    preferred: Option<ConnectionId>,
) -> Option<(ConnectionId, DatabaseDriver, String)> {
    let conn = preferred
        .and_then(|id| store.connections().iter().find(|c| c.config.id == id))
        .filter(|c| matches!(c.status, crate::store::ConnectionStatus::Connected))
        .or_else(|| store.active_connection())?;
    let database = conn
        .config
        .starting_database()
        .filter(|d| !d.is_empty())
        .or_else(|| {
            conn.databases
                .as_ref()
                .and_then(|list| list.first())
                .map(|info| info.name.clone())
        })
        .unwrap_or_default();
    Some((conn.config.id, conn.config.driver, database))
}

fn read_schema_snapshot(
    store: &DatabaseStore,
    id: ConnectionId,
    database: &str,
    qualifier_schema: Option<&str>,
    context: &ParsedContext,
) -> SchemaSnapshot {
    let Some(conn) = store.connections().iter().find(|c| c.config.id == id) else {
        return SchemaSnapshot::default();
    };
    let mut snapshot = SchemaSnapshot::default();
    if let Some(databases) = &conn.databases {
        snapshot.databases = databases.iter().map(|d| d.name.clone()).collect();
    }
    let mut object_set: HashMap<String, bool> = HashMap::new();
    if let Some(tables) = conn.expanded_databases.get(database) {
        for table in tables {
            object_set.insert(table.name.clone(), matches!(table.kind, TableKind::View));
        }
    }
    if let Some(views) = conn.db_views.get(database) {
        for view in views {
            object_set.insert(view.clone(), true);
        }
    }
    snapshot.tables = object_set.into_iter().collect();

    if let Some(schema_name) = qualifier_schema {
        let mut objects: HashMap<String, bool> = HashMap::new();
        if let Some(tables) = conn.expanded_databases.get(schema_name) {
            for table in tables {
                objects.insert(table.name.clone(), matches!(table.kind, TableKind::View));
            }
        }
        if let Some(views) = conn.db_views.get(schema_name) {
            for view in views {
                objects.insert(view.clone(), true);
            }
        }
        snapshot
            .schema_objects
            .insert(schema_name.to_string(), objects.into_iter().collect());
    }

    // Only what the context asks for: a connection can hold the columns of a
    // thousand tables, and this runs on every keystroke.
    let wanted: HashSet<String> = tables_offering_columns(context).into_iter().collect();
    for ((table_database, table), columns) in &conn.expanded_tables {
        let table = table.to_lowercase();
        if !wanted.contains(&table) {
            continue;
        }
        // Several databases can have a table of this name; the one being
        // queried knows best which columns it has.
        if table_database != database && snapshot.columns_by_table.contains_key(&table) {
            continue;
        }
        snapshot.columns_by_table.insert(
            table,
            columns
                .iter()
                .map(|c| (c.name.clone(), c.data_type.clone()))
                .collect(),
        );
    }
    for triggers in conn.table_triggers.values() {
        for trigger in triggers {
            snapshot.triggers.push(trigger.name.clone());
        }
    }
    snapshot
}

impl CompletionProvider for SqlCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        let Some(store) = self.store.upgrade() else {
            return Task::ready(Ok(vec![]));
        };

        let text_before = Self::text_before(buffer, buffer_position, cx);
        let replace_range = Self::compute_replace_range(buffer, buffer_position, cx);

        let Some((connection_id, driver, database)) =
            resolve_connection(store.read(cx), self.connection_id)
        else {
            return Task::ready(Ok(vec![]));
        };

        // Try the AST binder first: it scopes tables through subqueries,
        // derived tables, and CTEs exactly like real SQL rather than by
        // offset heuristics. It only succeeds when the whole statement fully
        // parses, which a dangling `alias.` mid-keystroke never does — the
        // heuristic context below is then what actually drives completion,
        // not a fallback bolted on as an afterthought.
        let full_text: String = buffer.read(cx).snapshot().text();
        let cursor_offset = text_before.len();
        let dialect = dialect_for_driver(driver);
        let heuristic_context = parse_context(&text_before, dialect.as_deref());
        let (context, extra_columns) = match ast_tables_in_scope(&full_text, driver, cursor_offset)
        {
            Some((tables_in_scope, extra_columns)) => (
                ParsedContext {
                    qualifier: heuristic_context.qualifier,
                    kind: heuristic_context.kind,
                    tables_in_scope,
                    cte_names: heuristic_context.cte_names,
                },
                extra_columns,
            ),
            None => (heuristic_context, HashMap::new()),
        };

        let icon_colors = {
            let colors = cx.theme().colors();
            IconColors {
                accent: colors.text_accent,
                muted: colors.text_muted,
                default: colors.text,
            }
        };

        // Read the cached schema synchronously so completion is instant — no
        // per-keystroke database round-trip. A full prefetch fills the index in
        // the background on connect; if it has not landed for this connection
        // yet, trigger it once here and answer with whatever is cached now.
        let qualifier_is_schema = context
            .qualifier
            .as_ref()
            .map(|qualifier| {
                store
                    .read(cx)
                    .connections()
                    .iter()
                    .find(|c| c.config.id == connection_id)
                    .and_then(|c| c.databases.as_ref())
                    .map(|dbs| dbs.iter().any(|d| d.name.eq_ignore_ascii_case(qualifier)))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let qualifier_schema = if qualifier_is_schema {
            context.qualifier.as_deref()
        } else {
            None
        };

        let mut snapshot = read_schema_snapshot(
            store.read(cx),
            connection_id,
            &database,
            qualifier_schema,
            &context,
        );
        let has_columns = store
            .read(cx)
            .connections()
            .iter()
            .any(|conn| conn.config.id == connection_id && !conn.expanded_tables.is_empty());
        if snapshot.tables.is_empty() && snapshot.databases.is_empty() && !has_columns {
            store
                .update(cx, |store, cx| {
                    store.prefetch_full_schema(connection_id, cx)
                })
                .detach();
        }
        // A derived-table/CTE alias has no real table to look up columns
        // from, so its own projected names are injected as a synthetic
        // entry keyed by the alias — the data type is unknowable for a
        // computed projection, so it is left blank rather than guessed.
        for (alias, columns) in extra_columns {
            snapshot.columns_by_table.insert(
                alias.to_lowercase(),
                columns
                    .into_iter()
                    .map(|name| (name, String::new()))
                    .collect(),
            );
        }

        let completions = build_candidates(&context, &snapshot, driver, &text_before)
            .iter()
            .map(|item| make_completion(item, replace_range.clone(), &icon_colors))
            .collect();

        Task::ready(Ok(vec![CompletionResponse {
            completions,
            display_options: CompletionDisplayOptions::default(),
            is_incomplete: false,
        }]))
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<Buffer>,
        _position: language::Anchor,
        text: &str,
        trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text == "." || trigger_in_words
    }

    fn resolve_completions(
        &self,
        _buffer: Entity<Buffer>,
        _completion_indices: Vec<usize>,
        _completions: Rc<RefCell<Box<[Completion]>>>,
        _cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<bool>> {
        Task::ready(Ok(false))
    }

    fn sort_completions(&self) -> bool {
        true
    }

    fn filter_completions(&self) -> bool {
        true
    }
}

// Byte length of the trailing identifier in `text`. Summing per-char byte
// lengths keeps a derived start offset on a UTF-8 boundary; mixing a byte
// offset with a char count lands mid-character and panics the rope.
fn trailing_identifier_byte_len(text: &str) -> usize {
    text.chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(|c| c.len_utf8())
        .sum()
}

pub fn install_on_editor(
    editor: Entity<Editor>,
    store: WeakEntity<DatabaseStore>,
    connection_id: Option<ConnectionId>,
    cx: &mut App,
) {
    editor.update(cx, |editor, _cx| {
        let provider = Rc::new(SqlCompletionProvider::new(store, connection_id));
        editor.set_completion_provider(Some(provider));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(text_before: &str) -> ParsedContext {
        parse_context(text_before, None)
    }

    #[test]
    fn a_statement_without_a_semicolon_is_scoped_to_its_own_tables() {
        let dialect = sqlparser::dialect::MySqlDialect {};
        let text = "SELECT * FROM orders o\nSELECT * FROM users u WHERE u.";
        let context = parse_context(text, Some(&dialect));
        let aliases: Vec<_> = context
            .tables_in_scope
            .iter()
            .map(|table| table.alias.as_deref())
            .collect();
        assert_eq!(aliases, [Some("u")], "the statement above is not in scope");
        let glued = parse_context(text, None);
        assert!(
            glued.tables_in_scope.len() > 1,
            "without a grammar the two statements are one"
        );
    }

    #[test]
    fn ascii_identifier_length_is_byte_count() {
        assert_eq!(trailing_identifier_byte_len("SELECT * FROM use"), 3);
        assert_eq!(trailing_identifier_byte_len("col_name"), 8);
        assert_eq!(trailing_identifier_byte_len(""), 0);
    }

    #[test]
    fn multibyte_identifier_counts_bytes_not_chars() {
        assert_eq!(trailing_identifier_byte_len("таблица"), 14);
        assert_eq!(trailing_identifier_byte_len("SELECT поле"), 8);
    }

    #[test]
    fn current_statement_is_after_last_semicolon() {
        assert_eq!(current_statement("SELECT 1; SELECT 2"), " SELECT 2");
        assert_eq!(current_statement("SELECT 1"), "SELECT 1");
    }

    #[test]
    fn qualifier_is_identifier_before_dot() {
        assert_eq!(
            extract_qualifier("SELECT * FROM s.tab"),
            Some("s".to_string())
        );
        assert_eq!(extract_qualifier("SELECT u.").as_deref(), Some("u"));
        assert_eq!(extract_qualifier("SELECT col"), None);
        assert_eq!(extract_qualifier("SELECT "), None);
    }

    #[test]
    fn clause_kind_picks_latest_keyword() {
        assert_eq!(clause_kind("SELECT * FROM "), ContextKind::Tables);
        assert_eq!(clause_kind("SELECT "), ContextKind::Columns);
        assert_eq!(clause_kind("SELECT * FROM t WHERE "), ContextKind::Columns);
        assert_eq!(clause_kind("UPDATE "), ContextKind::Tables);
    }

    #[test]
    fn parse_table_refs_reads_aliases() {
        let refs = parse_table_refs("SELECT * FROM users u JOIN orders AS o ON u.id = o.user_id");
        assert_eq!(
            refs,
            vec![
                TableRef {
                    name: "users".to_string(),
                    alias: Some("u".to_string()),
                    schema: None,
                },
                TableRef {
                    name: "orders".to_string(),
                    alias: Some("o".to_string()),
                    schema: None,
                },
            ]
        );
    }

    #[test]
    fn parse_table_refs_keeps_schema_and_handles_no_alias() {
        let refs = parse_table_refs("SELECT * FROM instruments.splits");
        assert_eq!(
            refs,
            vec![TableRef {
                name: "splits".to_string(),
                alias: None,
                schema: Some("instruments".to_string()),
            }]
        );
    }

    #[test]
    fn resolve_table_maps_alias_then_name() {
        let refs = vec![TableRef {
            name: "users".to_string(),
            alias: Some("u".to_string()),
            schema: None,
        }];
        assert_eq!(resolve_table("u", &refs).as_deref(), Some("users"));
        assert_eq!(resolve_table("users", &refs).as_deref(), Some("users"));
        assert_eq!(resolve_table("x", &refs), None);
    }

    #[test]
    fn dialect_keywords_differ_by_driver() {
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"RETURNING"));
        assert!(!keywords_for(DatabaseDriver::MySQL).contains(&"RETURNING"));
        assert!(keywords_for(DatabaseDriver::MySQL).contains(&"AUTO_INCREMENT"));
        assert!(keywords_for(DatabaseDriver::MariaDb).contains(&"RETURNING"));
        assert!(keywords_for(DatabaseDriver::CockroachDb).contains(&"UPSERT"));
        assert!(keywords_for(DatabaseDriver::SqlServer).contains(&"TOP"));
        assert!(functions_for(DatabaseDriver::SqlServer).contains(&"GETDATE"));
        assert!(keywords_for(DatabaseDriver::SQLite).contains(&"AUTOINCREMENT"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"arrayJoin"));
    }

    // CQL is close enough to SQL structurally that CORE_KEYWORDS already
    // covers most of it; this only needed CQL's own extra clauses/functions.
    #[test]
    fn cassandra_gets_cql_specific_keywords_and_functions() {
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"ALLOW"));
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"FILTERING"));
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"SELECT"));
        assert!(functions_for(DatabaseDriver::Cassandra).contains(&"TOKEN"));
        assert!(functions_for(DatabaseDriver::Cassandra).contains(&"WRITETIME"));
    }

    #[test]
    fn clickhouse_gets_its_own_query_clauses_and_array_aggregate_functions() {
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"FORMAT"));
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"SETTINGS"));
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"TOTALS"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"arrayMap"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"sumIf"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"multiIf"));
    }

    #[test]
    fn postgres_gets_upsert_clauses_and_string_aggregation() {
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"DO"));
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"RECURSIVE"));
        assert!(functions_for(DatabaseDriver::PostgreSQL).contains(&"STRING_AGG"));
    }

    // MongoDB shell queries are JS method-chaining, not SQL; before this fix
    // Mongo connections got the exact same SQL keyword/table suggestions as
    // every other driver (SELECT, FROM, WHERE...), which is nonsensical for
    // `db.<collection>.<method>(...)` syntax.
    #[test]
    fn mongodb_suggests_collections_after_db_dot_and_methods_after_the_collection() {
        let schema = sample_schema();
        let context = ctx("");

        let collection_items = build_candidates(&context, &schema, DatabaseDriver::MongoDB, "db.");
        assert!(
            collection_items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table),
            "typing `db.` should suggest collection names"
        );
        assert!(
            !collection_items.iter().any(|i| i.kind == ItemKind::Keyword),
            "MongoDB must not get SQL keyword suggestions"
        );

        let method_items =
            build_candidates(&context, &schema, DatabaseDriver::MongoDB, "db.users.");
        assert!(
            method_items
                .iter()
                .any(|i| i.text == "find" && i.kind == ItemKind::Function),
            "typing `db.users.` should suggest shell methods"
        );
        assert!(
            method_items
                .iter()
                .any(|i| i.text == "insertOne" && i.kind == ItemKind::Function)
        );
        assert!(
            !method_items
                .iter()
                .any(|i| i.kind == ItemKind::Table && i.text == "orders"),
            "collection names must not be suggested once a collection is already chosen"
        );

        assert!(
            build_candidates(&context, &schema, DatabaseDriver::MongoDB, "SELECT * FROM ")
                .is_empty(),
            "text that isn't a `db.` shell command has nothing sensible to suggest"
        );
    }

    // Redis commands (`GET key`, `HGETALL key`, ...) are whitespace-tokenized,
    // not SQL; before this fix Redis connections got the exact same SQL
    // keyword/table suggestions as every other driver, which is nonsensical
    // outside of a `COMMAND key` shape.
    #[test]
    fn redis_suggests_commands_then_keys_then_nothing_further() {
        let schema = sample_schema();
        let context = ctx("");

        let command_items = build_candidates(&context, &schema, DatabaseDriver::Redis, "");
        assert!(
            command_items
                .iter()
                .any(|i| i.text == "GET" && i.kind == ItemKind::Function),
            "an empty statement should suggest Redis command names"
        );
        assert!(
            !command_items.iter().any(|i| i.kind == ItemKind::Keyword),
            "Redis must not get SQL keyword suggestions"
        );

        let key_items = build_candidates(&context, &schema, DatabaseDriver::Redis, "GET ");
        assert!(
            key_items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table),
            "typing `GET ` should suggest known key names"
        );
        assert!(
            !key_items.iter().any(|i| i.kind == ItemKind::Function),
            "command names must not be suggested once a command is already chosen"
        );

        assert!(
            build_candidates(&context, &schema, DatabaseDriver::Redis, "GET users ").is_empty(),
            "there is nothing sensible to suggest past a command's first argument"
        );
    }

    #[test]
    fn a_search_request_is_completed_on_its_first_line_only() {
        let schema = sample_schema();
        let context = ctx("");
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&context, &schema, DatabaseDriver::Elasticsearch, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        assert!(texts("").contains(&"GET".to_string()));
        assert!(!texts("").contains(&"SELECT".to_string()));
        let path = texts("GET /");
        assert!(path.contains(&"users".to_string()));
        assert!(path.contains(&"_search".to_string()));
        assert!(texts("GET /users/_search\n{ \"size\": ").is_empty());
        assert!(texts("GET /users/_search\n{}\n").contains(&"GET".to_string()));
    }

    #[test]
    fn a_cypher_pattern_is_completed_with_labels_or_types() {
        let mut schema = sample_schema();
        schema.tables = vec![
            ("(:Person)".to_string(), false),
            ("[:KNOWS]".to_string(), false),
        ];
        let context = ctx("");
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&context, &schema, DatabaseDriver::Neo4j, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        assert_eq!(texts("MATCH (n:Pe"), ["Person"]);
        assert_eq!(texts("MATCH (:"), ["Person"]);
        assert_eq!(texts("MATCH (n)-[r:"), ["KNOWS"]);
        assert_eq!(texts("MATCH (n)-[:LIKES|:KN"), ["KNOWS"]);
        let words = texts("MA");
        assert!(words.contains(&"MATCH".to_string()));
        assert!(!words.contains(&"SELECT".to_string()));
    }

    #[test]
    fn partiql_is_offered_no_joins() {
        assert!(keywords_for(DatabaseDriver::DynamoDb).contains(&"MISSING"));
        assert!(!keywords_for(DatabaseDriver::DynamoDb).contains(&"JOIN"));
        assert!(functions_for(DatabaseDriver::DynamoDb).contains(&"begins_with"));
        assert!(keywords_for(DatabaseDriver::Trino).contains(&"UNNEST"));
        assert!(keywords_for(DatabaseDriver::Trino).contains(&"SELECT"));
        assert!(keywords_for(DatabaseDriver::Snowflake).contains(&"QUALIFY"));
        assert!(functions_for(DatabaseDriver::BigQuery).contains(&"SAFE_CAST"));
    }

    #[gpui::test]
    fn only_the_columns_of_the_tables_in_scope_are_read(cx: &mut gpui::TestAppContext) {
        let store = gpui::AppContext::new(cx, DatabaseStore::new);
        let config = db_client::ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, _| {
            let mut conn = crate::store::ActiveConnection::new(config);
            let mut add = |database: &str, table: &str, column: &str| {
                let column = db_client::schema::ColumnInfo {
                    name: column.to_string(),
                    data_type: "int".to_string(),
                    is_nullable: false,
                    column_key: None,
                    default_value: None,
                    extra: String::new(),
                };
                conn.expanded_tables.insert(
                    (database.to_string(), table.to_string()),
                    vec![column].into(),
                );
            };
            add("shop", "Users", "current");
            for index in 0..20 {
                add(&format!("archive_{index}"), "users", "archived");
                add("shop", &format!("other_{index}"), "id");
            }
            store.connections.push(conn);
        });

        let read = |text: &str| {
            let context = ctx(text);
            store.read_with(cx, |store, _| {
                read_schema_snapshot(store, id, "shop", None, &context).columns_by_table
            })
        };
        let expected = HashMap::from([(
            "users".to_string(),
            vec![("current".to_string(), "int".to_string())],
        )]);
        assert_eq!(read("SELECT  FROM users u WHERE "), expected);
        assert_eq!(read("SELECT * FROM users u WHERE u."), expected);
        assert_eq!(read("SELECT * FROM users u WHERE users."), expected);
        assert!(read("SELECT * FROM nowhere WHERE ").is_empty());
    }

    fn sample_schema() -> SchemaSnapshot {
        let mut columns_by_table = HashMap::new();
        columns_by_table.insert(
            "users".to_string(),
            vec![
                ("id".to_string(), "int".to_string()),
                ("email".to_string(), "varchar".to_string()),
            ],
        );
        let mut schema_objects = HashMap::new();
        schema_objects.insert(
            "instruments".to_string(),
            vec![("splits".to_string(), false), ("prices".to_string(), false)],
        );
        SchemaSnapshot {
            databases: vec!["instruments".to_string(), "mysql".to_string()],
            tables: vec![("users".to_string(), false), ("orders".to_string(), false)],
            columns_by_table,
            schema_objects,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn after_from_suggests_tables_and_keywords() {
        let context = ctx("SELECT * FROM ");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table)
        );
        assert!(
            items
                .iter()
                .any(|i| i.kind == ItemKind::Schema && i.text == "instruments")
        );
        assert!(items.iter().any(|i| i.kind == ItemKind::Keyword));
        // Tables rank before keywords.
        let first_keyword = items
            .iter()
            .position(|i| i.kind == ItemKind::Keyword)
            .unwrap();
        let first_table = items
            .iter()
            .position(|i| i.kind == ItemKind::Table)
            .unwrap();
        assert!(first_table < first_keyword);
    }

    #[test]
    fn alias_dot_suggests_that_tables_columns() {
        let context = ctx("SELECT * FROM users u WHERE u.");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "id" && i.kind == ItemKind::Column)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "email" && i.kind == ItemKind::Column)
        );
        // Only columns for a qualified completion.
        assert!(items.iter().all(|i| i.kind == ItemKind::Column));
    }

    #[test]
    fn schema_dot_suggests_schema_objects() {
        let context = ctx("SELECT * FROM instruments.");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "splits" && i.kind == ItemKind::Table)
        );
        assert!(items.iter().any(|i| i.text == "prices"));
    }

    #[test]
    fn columns_context_includes_scoped_columns_and_functions() {
        let context = ctx("SELECT  FROM users u");
        // Cursor is right after SELECT (columns expected).
        let context = ParsedContext {
            qualifier: None,
            kind: ContextKind::Columns,
            tables_in_scope: context.tables_in_scope,
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "id" && i.kind == ItemKind::Column)
        );
        assert!(items.iter().any(|i| i.kind == ItemKind::Function));
    }

    #[test]
    fn cte_names_are_parsed_and_offered_as_tables() {
        let context = ctx("WITH recent AS (SELECT 1), totals AS (SELECT 2) SELECT * FROM ");
        assert_eq!(
            context.cte_names,
            vec!["recent".to_string(), "totals".to_string()]
        );
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "recent" && i.kind == ItemKind::Table)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "totals" && i.kind == ItemKind::Table)
        );
    }

    #[test]
    fn subquery_scope_prefers_inner_tables() {
        let context =
            ctx("SELECT * FROM outer_tbl o WHERE o.id IN (SELECT id FROM inner_tbl x WHERE x.");
        // The innermost open paren scopes to the subquery's tables.
        assert_eq!(
            context.tables_in_scope,
            vec![TableRef {
                name: "inner_tbl".to_string(),
                alias: Some("x".to_string()),
                schema: None,
            }]
        );
        assert_eq!(
            resolve_table("x", &context.tables_in_scope).as_deref(),
            Some("inner_tbl")
        );
    }

    #[test]
    fn where_columns_use_table_schema_qualifier() {
        // The table's own `schema.` qualifier is kept so columns load from the
        // right database, not the connection default.
        let context = ctx("SELECT * FROM instruments.splits AS s WHERE ");
        assert_eq!(context.kind, ContextKind::Columns);
        let table_ref = &context.tables_in_scope[0];
        assert_eq!(table_ref.name, "splits");
        assert_eq!(table_ref.schema.as_deref(), Some("instruments"));
        assert_eq!(table_ref.alias.as_deref(), Some("s"));
    }

    #[test]
    fn empty_prefix_in_where_still_yields_columns() {
        // No identifier typed after WHERE: candidates must still include the
        // in-scope table's columns (the editor filters interactively).
        let mut schema = sample_schema();
        schema.columns_by_table.insert(
            "splits".to_string(),
            vec![("ratio".to_string(), "double".to_string())],
        );
        let context = ParsedContext {
            qualifier: None,
            kind: ContextKind::Columns,
            tables_in_scope: vec![TableRef {
                name: "splits".to_string(),
                alias: None,
                schema: Some("instruments".to_string()),
            }],
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &schema, DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "ratio" && i.kind == ItemKind::Column)
        );
    }

    #[test]
    fn type_icons_cover_objects_but_not_keywords() {
        assert!(icon_for(ItemKind::Table).is_some());
        assert!(icon_for(ItemKind::Column).is_some());
        assert!(icon_for(ItemKind::View).is_some());
        assert!(icon_for(ItemKind::Schema).is_some());
        assert!(icon_for(ItemKind::Keyword).is_none());
    }

    #[test]
    fn ast_scope_resolves_a_real_table_through_a_join() {
        let text = "SELECT o.id FROM db.orders o JOIN db.customers c ON o.customer_id = c.id";
        let offset = text.rfind("o.customer_id").expect("marker present") + "o.".len();
        let (tables, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        assert!(tables.contains(&TableRef {
            name: "orders".to_string(),
            alias: Some("o".to_string()),
            schema: Some("db".to_string()),
        }));
        assert!(tables.contains(&TableRef {
            name: "customers".to_string(),
            alias: Some("c".to_string()),
            schema: Some("db".to_string()),
        }));
        assert!(extra_columns.is_empty());
    }

    #[test]
    fn ast_scope_exposes_a_derived_tables_own_projected_names_as_a_virtual_table() {
        let text = "SELECT q.a FROM (SELECT a, b AS c FROM real_table) q WHERE 1 = 1";
        let offset = text.find("q.a").expect("marker present") + "q.".len();
        let (tables, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        assert!(tables.contains(&TableRef {
            name: "q".to_string(),
            alias: Some("q".to_string()),
            schema: None,
        }));
        assert_eq!(
            extra_columns.get("q"),
            Some(&vec!["a".to_string(), "c".to_string()])
        );
    }

    #[test]
    fn ast_scope_end_to_end_offers_a_derived_tables_columns_via_build_candidates() {
        // Proves the whole pipeline a real completion request drives: AST
        // scope resolution feeds `TableRef`s into the same `build_candidates`
        // the heuristic path already uses, and the derived table's projected
        // names are injected into the schema snapshot exactly like
        // `completions()` does before calling it.
        let text = "SELECT q.a FROM (SELECT a, b AS c FROM real_table) q";
        let offset = text.find("q.a").expect("marker present") + "q.".len();
        let (tables_in_scope, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        let mut schema = sample_schema();
        for (alias, columns) in extra_columns {
            schema.columns_by_table.insert(
                alias.to_lowercase(),
                columns
                    .into_iter()
                    .map(|name| (name, String::new()))
                    .collect(),
            );
        }
        let context = ParsedContext {
            qualifier: Some("q".to_string()),
            kind: ContextKind::Columns,
            tables_in_scope,
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &schema, DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "a" && i.kind == ItemKind::Column)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "c" && i.kind == ItemKind::Column)
        );
    }

    #[test]
    fn ast_scope_returns_none_for_a_statement_still_being_typed() {
        // The exact moment completion fires after typing `alias.` -- nothing
        // follows the dot yet, so the whole statement does not parse. The
        // heuristic scanner (unchanged, exercised by every other test in this
        // module) is the fallback for this case, not this function.
        let text = "SELECT * FROM db.orders o WHERE o.";
        assert!(ast_tables_in_scope(text, DatabaseDriver::MySQL, text.len()).is_none());
        // The pre-existing heuristic path is completely unaffected: it still
        // resolves the same in-scope table from the same (incomplete) text.
        let context = parse_context(text, None);
        assert_eq!(context.tables_in_scope[0].alias.as_deref(), Some("o"));
    }

    #[test]
    fn ast_scope_lookup_never_takes_a_connection_or_store_argument() {
        // `ast_tables_in_scope` takes only text/driver/offset -- there is no
        // connection or store parameter to withhold, which is itself the
        // proof this path can never require a live connection. Completion
        // reads the already-cached schema snapshot separately, exactly as it
        // already did before this change.
        let text = "SELECT o.id FROM db.orders o";
        let offset = text.find("o.id").expect("marker present") + "o.".len();
        assert!(ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).is_some());
    }
}
