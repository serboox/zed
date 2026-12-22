#![allow(dead_code)]

use std::ops::Range;

use db_client::DatabaseDriver;
use sqlparser::ast::Statement;
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, Dialect, GenericDialect, MsSqlDialect, MySqlDialect,
    PostgreSqlDialect, SQLiteDialect, SnowflakeDialect,
};
use sqlparser::parser::Parser;

use crate::console_statements::statement_spans;

/// Returns the sqlparser dialect matching a connection's driver.
///
/// MariaDB and CockroachDB have no dialect of their own there and are read as
/// the database they are compatible with, and Trino is read by the widest of the
/// dialects. Redis, MongoDB, Cassandra, Aerospike, Neo4j, DynamoDB, InfluxDB
/// and the search engines have no SQL grammar at all, so
/// they deliberately have no dialect (MongoDB's console accepts its own tiny
/// SELECT/INSERT/UPDATE/DELETE subset — see `db_client::mongo_provider` —
/// Cassandra's CQL — see `db_client::cassandra_provider` — neither of
/// which is SQL, so neither is parsed by sqlparser; Aerospike has no query
/// language at all and is accessed through its own Get/Put/Scan form).
pub(crate) fn dialect_for_driver(driver: DatabaseDriver) -> Option<Box<dyn Dialect>> {
    match driver {
        DatabaseDriver::MySQL | DatabaseDriver::MariaDb => Some(Box::new(MySqlDialect {})),
        DatabaseDriver::PostgreSQL | DatabaseDriver::CockroachDb => {
            Some(Box::new(PostgreSqlDialect {}))
        }
        DatabaseDriver::SqlServer => Some(Box::new(MsSqlDialect {})),
        DatabaseDriver::SQLite => Some(Box::new(SQLiteDialect {})),
        DatabaseDriver::ClickHouse => Some(Box::new(ClickHouseDialect {})),
        DatabaseDriver::Redis => None,
        DatabaseDriver::MongoDB => None,
        DatabaseDriver::Cassandra => None,
        DatabaseDriver::Aerospike => None,
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => None,
        DatabaseDriver::Trino => Some(Box::new(GenericDialect {})),
        DatabaseDriver::Snowflake => Some(Box::new(SnowflakeDialect {})),
        DatabaseDriver::BigQuery => Some(Box::new(BigQueryDialect {})),
        DatabaseDriver::Neo4j | DatabaseDriver::DynamoDb | DatabaseDriver::InfluxDb => None,
    }
}

/// Pretty-prints every statement in `text` (keyword case, indentation, line
/// breaks), preserving statement boundaries. Returns `None` — leaving the
/// buffer untouched — if the driver has no SQL dialect, `text` has no
/// non-empty statements, or ANY statement fails to parse: a console buffer is
/// edited live and is often mid-edit or intentionally incomplete, so a
/// formatter that "does its best" on unparseable input risks silently
/// mangling text the user hasn't finished typing yet.
pub(crate) fn format_sql(text: &str, driver: DatabaseDriver) -> Option<String> {
    let dialect = dialect_for_driver(driver)?;
    let format_dialect = match driver {
        DatabaseDriver::PostgreSQL | DatabaseDriver::CockroachDb => sqlformat::Dialect::PostgreSql,
        DatabaseDriver::SqlServer => sqlformat::Dialect::SQLServer,
        DatabaseDriver::MySQL
        | DatabaseDriver::MariaDb
        | DatabaseDriver::SQLite
        | DatabaseDriver::ClickHouse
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
        | DatabaseDriver::BigQuery => sqlformat::Dialect::Generic,
    };
    let options = sqlformat::FormatOptions {
        uppercase: Some(true),
        dialect: format_dialect,
        ..Default::default()
    };

    let mut formatted_statements = Vec::new();
    for span in statement_spans(text, Some(dialect.as_ref())) {
        let trimmed = text[span].trim();
        if trimmed.is_empty() {
            continue;
        }
        Parser::parse_sql(dialect.as_ref(), trimmed).ok()?;
        formatted_statements.push(sqlformat::format(
            trimmed,
            &sqlformat::QueryParams::None,
            &options,
        ));
    }

    if formatted_statements.is_empty() {
        return None;
    }
    Some(format!("{};\n", formatted_statements.join(";\n\n")))
}

/// Finds the byte-range of the statement containing `offset`, per [`statement_spans`].
pub(crate) fn statement_span_at(
    text: &str,
    offset: usize,
    dialect: &dyn Dialect,
) -> Option<Range<usize>> {
    let offset = offset.min(text.len());
    statement_spans(text, Some(dialect))
        .into_iter()
        .find(|span| span.contains(&offset) || span.end == offset)
}

/// Parses the single SQL statement containing `cursor_offset`, or `None` if the
/// driver has no SQL dialect, the statement is incomplete/malformed, or the
/// span does not resolve to exactly one statement. `None` is the signal for
/// callers to fall back to the heuristic offset-based scanner.
pub(crate) fn try_parse_statement_at(
    text: &str,
    driver: DatabaseDriver,
    cursor_offset: usize,
) -> Option<Statement> {
    try_parse_statement_at_with_span(text, driver, cursor_offset).map(|(statement, _)| statement)
}

/// Same as [`try_parse_statement_at`], but also returns the exact byte range
/// within `text` that was parsed (the statement's span with surrounding
/// whitespace trimmed off) -- callers that need to map a location inside the
/// returned AST back to an absolute offset in `text` need this trimmed range,
/// since the AST's own spans are relative to it, not to the untrimmed span.
pub(crate) fn try_parse_statement_at_with_span(
    text: &str,
    driver: DatabaseDriver,
    cursor_offset: usize,
) -> Option<(Statement, Range<usize>)> {
    let dialect = dialect_for_driver(driver)?;
    let span = statement_span_at(text, cursor_offset, dialect.as_ref())?;
    let raw = text.get(span.clone())?;
    let leading = raw.len() - raw.trim_start().len();
    let statement_text = raw.trim();
    if statement_text.is_empty() {
        return None;
    }
    let trimmed_span = (span.start + leading)..(span.start + leading + statement_text.len());
    let mut statements = Parser::parse_sql(dialect.as_ref(), statement_text).ok()?;
    if statements.len() != 1 {
        return None;
    }
    statements.pop().map(|statement| (statement, trimmed_span))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialect_is<D: Dialect + 'static>(driver: DatabaseDriver) -> bool {
        dialect_for_driver(driver)
            .map(|dialect| (*dialect).type_id() == std::any::TypeId::of::<D>())
            .unwrap_or(false)
    }

    #[test]
    fn dialect_for_driver_maps_each_sql_driver_to_its_own_dialect() {
        assert!(dialect_is::<MySqlDialect>(DatabaseDriver::MySQL));
        assert!(dialect_is::<PostgreSqlDialect>(DatabaseDriver::PostgreSQL));
        assert!(dialect_is::<SQLiteDialect>(DatabaseDriver::SQLite));
        assert!(dialect_is::<ClickHouseDialect>(DatabaseDriver::ClickHouse));
        assert!(dialect_is::<MsSqlDialect>(DatabaseDriver::SqlServer));
        assert!(dialect_is::<MySqlDialect>(DatabaseDriver::MariaDb));
        assert!(dialect_is::<PostgreSqlDialect>(DatabaseDriver::CockroachDb));
        assert!(dialect_for_driver(DatabaseDriver::Elasticsearch).is_none());
        assert!(dialect_for_driver(DatabaseDriver::OpenSearch).is_none());
        assert!(dialect_is::<GenericDialect>(DatabaseDriver::Trino));
        assert!(dialect_is::<SnowflakeDialect>(DatabaseDriver::Snowflake));
        assert!(dialect_is::<BigQueryDialect>(DatabaseDriver::BigQuery));
        assert!(dialect_for_driver(DatabaseDriver::Neo4j).is_none());
        assert!(dialect_for_driver(DatabaseDriver::DynamoDb).is_none());
    }

    #[test]
    fn format_sql_keeps_the_brackets_of_sql_server() {
        let formatted = format_sql(
            "select top (5) [order] from [dbo].[orders]",
            DatabaseDriver::SqlServer,
        )
        .expect("valid Transact-SQL formats");
        assert!(formatted.contains("[order]"), "{formatted}");
        assert!(formatted.contains("[dbo].[orders]"), "{formatted}");
    }

    #[test]
    fn dialect_for_driver_returns_none_for_redis() {
        assert!(dialect_for_driver(DatabaseDriver::Redis).is_none());
    }

    #[test]
    fn try_parse_statement_at_resolves_complex_nested_query() {
        let text = "SELECT qpa.pair_id, q1.lang_id \
             FROM (SELECT qdt.currency_ID, qdt.lang_id FROM instruments.qdt AS qdt \
                   WHERE qdt.currency_ID IN (SELECT id FROM instruments.ids)) q1 \
             JOIN instruments.qpa AS qpa ON q1.currency_ID = qpa.cur1 \
             WHERE qpa.pair_id IN (SELECT pair_id FROM instruments.pairs);";
        let cursor = text.find("q1.lang_id").expect("cursor token present");
        let statement = try_parse_statement_at(text, DatabaseDriver::MySQL, cursor);
        assert!(statement.is_some());
    }

    #[test]
    fn try_parse_statement_at_returns_none_for_incomplete_statement() {
        let text = "SELECT s.op FROM";
        let statement = try_parse_statement_at(text, DatabaseDriver::MySQL, text.len());
        assert!(statement.is_none());
    }

    #[test]
    fn try_parse_statement_at_returns_none_for_malformed_statement() {
        let text = "SELECT FROM WHERE;";
        let statement = try_parse_statement_at(text, DatabaseDriver::MySQL, 0);
        assert!(statement.is_none());
    }

    #[test]
    fn try_parse_statement_at_returns_none_for_redis() {
        let text = "SELECT 1;";
        let statement = try_parse_statement_at(text, DatabaseDriver::Redis, 0);
        assert!(statement.is_none());
    }

    #[test]
    fn format_sql_uppercases_keywords_and_breaks_clauses_onto_their_own_lines() {
        let text = "select id, name from users where id = 1 order by name";
        let formatted = format_sql(text, DatabaseDriver::MySQL).expect("valid SQL formats");
        assert_eq!(
            formatted,
            "SELECT\n  id,\n  name\nFROM\n  users\nWHERE\n  id = 1\nORDER BY\n  name;\n"
        );
    }

    #[test]
    fn format_sql_formats_each_statement_independently_and_preserves_boundaries() {
        let text = "select 1; select 2";
        let formatted = format_sql(text, DatabaseDriver::MySQL).expect("valid SQL formats");
        assert_eq!(formatted, "SELECT\n  1;\n\nSELECT\n  2;\n");
    }

    #[test]
    fn format_sql_returns_none_and_does_not_touch_the_buffer_on_a_parse_failure() {
        let text = "select id, from where;";
        assert!(format_sql(text, DatabaseDriver::MySQL).is_none());
    }

    #[test]
    fn format_sql_returns_none_for_an_incomplete_statement_being_typed() {
        let text = "select id, name from";
        assert!(format_sql(text, DatabaseDriver::MySQL).is_none());
    }

    #[test]
    fn format_sql_returns_none_for_redis_which_has_no_sql_dialect() {
        let text = "GET foo";
        assert!(format_sql(text, DatabaseDriver::Redis).is_none());
    }

    #[test]
    fn format_sql_returns_none_for_empty_or_whitespace_only_text() {
        assert!(format_sql("", DatabaseDriver::MySQL).is_none());
        assert!(format_sql("   \n  ", DatabaseDriver::MySQL).is_none());
    }

    #[test]
    fn try_parse_statement_at_only_parses_the_statement_under_the_cursor() {
        let text = "SELECT 1; SELECT FROM WHERE;";
        let first = try_parse_statement_at(text, DatabaseDriver::MySQL, 0);
        assert!(first.is_some());
        let second_cursor = text.find("SELECT FROM").expect("second statement present");
        let second = try_parse_statement_at(text, DatabaseDriver::MySQL, second_cursor);
        assert!(second.is_none());
    }
}
