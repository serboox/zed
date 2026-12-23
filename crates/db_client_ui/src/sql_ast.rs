#![allow(dead_code)]

use std::ops::Range;

use db_client::DatabaseDriver;
use sqlparser::ast::{
    Expr, Ident, Query, RenameSelectItem, Select, SelectItem, SetExpr, Statement, TableFactor,
    WildcardAdditionalOptions,
};
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect,
    MsSqlDialect, MySqlDialect, OracleDialect, PostgreSqlDialect, RedshiftSqlDialect,
    SQLiteDialect, SnowflakeDialect,
};
use sqlparser::parser::Parser;

use crate::console_statements::{
    EtcdCommands, SapHanaSql, SurrealQlStatements, WarehouseSql, statement_spans,
};

/// Returns the sqlparser dialect matching a connection's driver.
///
/// The databases that are compatible with MySQL or PostgreSQL mostly have no dialect
/// of their own there and are read as the one they are compatible with. Trino is read
/// by the widest of the dialects, and SAP HANA by one of ours. Couchbase's SQL++ has too many
/// clauses that none of them has. Redis, MongoDB, Cassandra, Aerospike, Neo4j,
/// DynamoDB, InfluxDB, SurrealDB, Kafka, etcd
/// and the search engines have no SQL grammar at all, so
/// they deliberately have no dialect (MongoDB's console accepts its own tiny
/// SELECT/INSERT/UPDATE/DELETE subset — see `db_client::mongo_provider` —
/// Cassandra's CQL — see `db_client::cassandra_provider` — neither of
/// which is SQL, so neither is parsed by sqlparser; Aerospike has no query
/// language at all and is accessed through its own Get/Put/Scan form).
pub(crate) fn dialect_for_driver(driver: DatabaseDriver) -> Option<Box<dyn Dialect>> {
    match driver {
        DatabaseDriver::MySQL
        | DatabaseDriver::MariaDb
        | DatabaseDriver::TiDb
        | DatabaseDriver::SingleStore => Some(Box::new(MySqlDialect {})),
        DatabaseDriver::StarRocks => Some(Box::new(WarehouseSql {
            nests_comments: false,
        })),
        DatabaseDriver::Doris => Some(Box::new(WarehouseSql {
            nests_comments: true,
        })),
        DatabaseDriver::PostgreSQL
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum
        | DatabaseDriver::QuestDb => Some(Box::new(PostgreSqlDialect {})),
        DatabaseDriver::SqlServer => Some(Box::new(MsSqlDialect {})),
        DatabaseDriver::SQLite => Some(Box::new(SQLiteDialect {})),
        DatabaseDriver::ClickHouse => Some(Box::new(ClickHouseDialect {})),
        DatabaseDriver::Redshift => Some(Box::new(RedshiftSqlDialect {})),
        DatabaseDriver::Databricks => Some(Box::new(DatabricksDialect {})),
        DatabaseDriver::Oracle => Some(Box::new(OracleDialect {})),
        DatabaseDriver::DuckDb => Some(Box::new(DuckDbDialect {})),
        DatabaseDriver::Redis | DatabaseDriver::Valkey => None,
        DatabaseDriver::MongoDB => None,
        DatabaseDriver::Cassandra => None,
        DatabaseDriver::Aerospike => None,
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => None,
        DatabaseDriver::Trino => Some(Box::new(GenericDialect {})),
        DatabaseDriver::SapHana => Some(Box::new(SapHanaSql)),
        DatabaseDriver::Snowflake => Some(Box::new(SnowflakeDialect {})),
        DatabaseDriver::BigQuery => Some(Box::new(BigQueryDialect {})),
        DatabaseDriver::Neo4j
        | DatabaseDriver::DynamoDb
        | DatabaseDriver::InfluxDb
        | DatabaseDriver::Kafka
        | DatabaseDriver::Couchbase
        | DatabaseDriver::SurrealDb
        | DatabaseDriver::Etcd => None,
    }
}

/// The dialect that says where the statements of a console end. The same as
/// [`dialect_for_driver`], but for the languages that no grammar of SQL reads and that
/// still have rules of their own for that.
pub(crate) fn splitting_dialect_for_driver(driver: DatabaseDriver) -> Option<Box<dyn Dialect>> {
    match driver {
        DatabaseDriver::SurrealDb => Some(Box::new(SurrealQlStatements)),
        DatabaseDriver::Etcd => Some(Box::new(EtcdCommands)),
        _ => dialect_for_driver(driver),
    }
}

/// Whether the dialect that reads this driver's SQL lacks clauses the database has in
/// everyday queries, `SAMPLE BY` or `WITH HINT`: what it cannot read is then no sign of
/// a mistake.
pub(crate) fn has_clauses_of_its_own(driver: DatabaseDriver) -> bool {
    matches!(
        driver,
        DatabaseDriver::QuestDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::Redshift
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
    )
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
        DatabaseDriver::PostgreSQL
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum
        | DatabaseDriver::QuestDb
        | DatabaseDriver::Redshift
        | DatabaseDriver::DuckDb => sqlformat::Dialect::PostgreSql,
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
        | DatabaseDriver::Oracle => sqlformat::Dialect::Generic,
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

/// Whether the query `sql` lists the system column `column` of `table`, its only table,
/// under its own name, so that a value there is the address of a row. What cannot be
/// parsed is not trusted.
pub(crate) fn selects_system_column(
    sql: &str,
    driver: DatabaseDriver,
    table: &str,
    column: &str,
) -> bool {
    let Some(select) = plain_select(sql, driver) else {
        return false;
    };
    let [from] = select.from.as_slice() else {
        return false;
    };
    let TableFactor::Table {
        name,
        alias,
        args: None,
        ..
    } = &from.relation
    else {
        return false;
    };
    let table_name = name.0.last().and_then(|part| part.as_ident());
    if !from.joins.is_empty() || !table_name.is_some_and(|name| is_named(name, table)) {
        return false;
    }
    let qualifier = alias.as_ref().map(|alias| &alias.name).or(table_name);
    let is_the_column = |expression: &Expr| match expression {
        Expr::Identifier(name) => is_named(name, column),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [.., owner, name] => {
                is_named(name, column)
                    && qualifier.is_some_and(|qualifier| is_named(owner, &qualifier.value))
            }
            _ => false,
        },
        _ => false,
    };
    let count = select
        .projection
        .iter()
        .filter(|item| match item {
            SelectItem::UnnamedExpr(expression) => is_the_column(expression),
            SelectItem::ExprWithAlias { expr, alias } => {
                is_named(alias, column) && is_the_column(expr)
            }
            _ => false,
        })
        .count();
    count == 1
        && !select
            .projection
            .iter()
            .any(|item| gives_the_name_away(item, column))
}

/// Whether the query `sql` calls something else by the name of `column`, as
/// `SELECT 0 AS id, * FROM t` does. A row must not be looked for by such a value.
pub(crate) fn gives_another_value_the_name(
    sql: &str,
    driver: DatabaseDriver,
    column: &str,
) -> bool {
    plain_select(sql, driver).is_some_and(|select| {
        select
            .projection
            .iter()
            .any(|item| gives_the_name_away(item, column))
    })
}

/// The one `SELECT` that `sql` is made of. A name defined by `WITH` may be that of a
/// table, so such a query is not one.
fn plain_select(sql: &str, driver: DatabaseDriver) -> Option<Box<Select>> {
    let dialect = dialect_for_driver(driver)?;
    let statements = Parser::parse_sql(dialect.as_ref(), sql).ok()?;
    let [Statement::Query(query)]: [Statement; 1] = statements.try_into().ok()? else {
        return None;
    };
    let Query { with, body, .. } = *query;
    match (with, *body) {
        (None, SetExpr::Select(select)) => Some(select),
        _ => None,
    }
}

fn is_named(identifier: &Ident, name: &str) -> bool {
    identifier.value.eq_ignore_ascii_case(name)
}

fn gives_the_name_away(item: &SelectItem, column: &str) -> bool {
    match item {
        SelectItem::UnnamedExpr(_) => false,
        SelectItem::ExprWithAlias { expr, alias } => {
            let is_the_same = match expr {
                Expr::Identifier(name) => is_named(name, column),
                Expr::CompoundIdentifier(parts) => {
                    parts.last().is_some_and(|name| is_named(name, column))
                }
                _ => false,
            };
            is_named(alias, column) && !is_the_same
        }
        SelectItem::ExprWithAliases { aliases, .. } => {
            aliases.iter().any(|alias| is_named(alias, column))
        }
        SelectItem::QualifiedWildcard(_, options) | SelectItem::Wildcard(options) => {
            replaces_the_column(options, column)
        }
    }
}

fn replaces_the_column(options: &WildcardAdditionalOptions, column: &str) -> bool {
    let is_replaced = options.opt_replace.as_ref().is_some_and(|replaced| {
        replaced
            .items
            .iter()
            .any(|item| is_named(&item.column_name, column))
    });
    let is_a_new_name = match &options.opt_rename {
        None => false,
        Some(RenameSelectItem::Single(renamed)) => is_named(&renamed.alias, column),
        Some(RenameSelectItem::Multiple(renamed)) => renamed
            .iter()
            .any(|renamed| is_named(&renamed.alias, column)),
    };
    is_replaced || is_a_new_name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_column_is_known_from_what_only_has_its_name() {
        let selects =
            |sql: &str| selects_system_column(sql, DatabaseDriver::DuckDb, "orders", "rowid");
        for sql in [
            "SELECT rowid, * FROM orders",
            "select RowId, total from main.orders where total > 1 order by 1 limit 5;",
            "SELECT orders.rowid, total FROM orders",
            "SELECT o.rowid AS rowid, o.* FROM orders AS o",
            "SELECT * EXCLUDE (note), rowid FROM orders",
        ] {
            assert!(selects(sql), "{sql}");
        }
        for sql in [
            "SELECT 0 AS rowid, * FROM orders",
            "SELECT 0 AS rowid, rowid FROM orders",
            "SELECT rowid, rowid FROM orders",
            "SELECT total AS rowid FROM orders",
            "SELECT rowid + 1 AS rowid FROM orders",
            "SELECT rowid AS number, * FROM orders",
            "SELECT * RENAME (total AS rowid), rowid FROM orders",
            "SELECT customers.rowid FROM orders",
            "SELECT rowid FROM customers",
            "SELECT orders.rowid FROM orders, customers",
            "SELECT orders.rowid FROM orders JOIN customers ON true",
            "SELECT rowid FROM (SELECT 0 AS rowid) AS orders",
            "SELECT rowid FROM orders(1)",
            "WITH orders AS (SELECT 0 AS rowid) SELECT rowid FROM orders",
            "SELECT rowid FROM orders UNION ALL SELECT 0",
            "SELECT * FROM orders",
            "SELECT rowid FROM",
            "",
        ] {
            assert!(!selects(sql), "{sql}");
        }
    }

    #[test]
    fn a_key_that_is_another_value_by_that_name_is_noticed() {
        let gives = |sql: &str, driver| gives_another_value_the_name(sql, driver, "id");
        for sql in ["SELECT 0 AS id, * FROM t", "SELECT price AS ID FROM t"] {
            for driver in [
                DatabaseDriver::MySQL,
                DatabaseDriver::PostgreSQL,
                DatabaseDriver::SQLite,
            ] {
                assert!(gives(sql, driver), "{driver}: {sql}");
            }
        }
        assert!(gives(
            "SELECT * REPLACE (0 AS id) FROM t",
            DatabaseDriver::DuckDb
        ));
        for sql in [
            "SELECT * FROM t",
            "SELECT id, 1 AS one FROM t",
            "SELECT t.id AS id FROM t",
            "nothing that is SQL",
        ] {
            assert!(!gives(sql, DatabaseDriver::MySQL), "{sql}");
        }
    }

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
        assert!(dialect_is::<MySqlDialect>(DatabaseDriver::TiDb));
        assert!(dialect_is::<WarehouseSql>(DatabaseDriver::Doris));
        assert!(dialect_is::<PostgreSqlDialect>(DatabaseDriver::TimescaleDb));
        assert!(dialect_is::<RedshiftSqlDialect>(DatabaseDriver::Redshift));
        assert!(dialect_is::<DatabricksDialect>(DatabaseDriver::Databricks));
        assert!(dialect_is::<OracleDialect>(DatabaseDriver::Oracle));
        assert!(dialect_is::<DuckDbDialect>(DatabaseDriver::DuckDb));
        assert!(dialect_is::<SapHanaSql>(DatabaseDriver::SapHana));
        assert!(dialect_is::<PostgreSqlDialect>(DatabaseDriver::CockroachDb));
        assert!(dialect_for_driver(DatabaseDriver::Elasticsearch).is_none());
        assert!(dialect_for_driver(DatabaseDriver::OpenSearch).is_none());
        assert!(dialect_is::<GenericDialect>(DatabaseDriver::Trino));
        assert!(dialect_is::<SnowflakeDialect>(DatabaseDriver::Snowflake));
        assert!(dialect_is::<BigQueryDialect>(DatabaseDriver::BigQuery));
        assert!(dialect_for_driver(DatabaseDriver::Neo4j).is_none());
        assert!(dialect_for_driver(DatabaseDriver::DynamoDb).is_none());
        for driver in [
            DatabaseDriver::Valkey,
            DatabaseDriver::Kafka,
            DatabaseDriver::Couchbase,
            DatabaseDriver::SurrealDb,
            DatabaseDriver::Etcd,
        ] {
            assert!(dialect_for_driver(driver).is_none(), "{driver}");
        }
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
    fn two_dashes_open_a_comment_with_no_space_after_them_in_a_warehouse() {
        let text = "SELECT 1 --it's; not the end\n; SELECT 2";
        for driver in [DatabaseDriver::StarRocks, DatabaseDriver::Doris] {
            let dialect = dialect_for_driver(driver).expect("a dialect");
            let spans = statement_spans(text, Some(dialect.as_ref()));
            let last = spans.last().expect("a statement").clone();
            assert_eq!(text[last].trim(), "SELECT 2", "{driver}");
            assert!(
                try_parse_statement_at(text, driver, 0).is_some(),
                "{driver}"
            );
        }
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
