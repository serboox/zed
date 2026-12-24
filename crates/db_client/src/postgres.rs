use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use smol::lock::Mutex as AsyncMutex;
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgSslMode};
use sqlx::{Column as _, Connection as _, Row as _, ValueRef as _};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker, tag_comment,
};
use crate::postgres_family::{self as family, Hypertable, Server, TextRow, quoted, quoted_literal};
use crate::provider::DbProvider;
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, IndexInfo, ProcedureInfo,
    ProcedureKind, QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
};

pub struct PostgresProvider {
    /// PostgreSQL itself or one of those that speak its protocol, as the server
    /// says of itself: each lacks something of the catalogue, of the process list
    /// or of the functions that print DDL.
    server: Server,
    pool: PgPool,
    /// Kept so a held transaction can open a physical connection of its own
    /// rather than borrow the pool's -- see [`HeldTransaction`].
    connect_options: PgConnectOptions,
    /// How long a transaction here may sit idle before it is given up on, or
    /// nothing where the reader asked for no limit.
    ///
    /// Read from the connection's own settings at connect time and kept, so
    /// that a transaction the reader opens by typing the statement themselves
    /// is guarded by the same number as one opened through the editor. Two
    /// numbers for the same thing is how a guard ends up meaning nothing.
    transaction_idle_limit: Option<Duration>,
    held_transaction: AsyncMutex<Option<HeldTransaction>>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// When the held transaction opened, deliberately outside the async mutex
    /// above. A statement running inside the transaction holds that mutex for
    /// as long as the statement takes, so a `transaction_open_since` that
    /// waited for it would freeze whatever displays the elapsed time, and one
    /// that gave up on it would report "no transaction" for the whole of every
    /// long statement -- the two moments a reader most wants to see the clock.
    /// Written only under the async mutex, in the same critical section that
    /// sets or clears the transaction, so the two cannot disagree.
    transaction_opened_at: Mutex<Option<Instant>>,
}

/// A transaction the console holds open across statements, and the one physical
/// connection it lives on.
struct HeldTransaction {
    /// A standalone connection, established from `connect_options` rather than
    /// taken from the pool.
    ///
    /// Not from the pool for two reasons, either of them sufficient. First,
    /// `connect` sets only `max_connections(1)` and leaves sqlx's pool
    /// lifecycle defaults in place -- `idle_timeout` of 10 minutes and
    /// `max_lifetime` of 30 minutes -- so a pooled connection sitting inside a
    /// transaction while the reader thinks about their next statement would be
    /// closed out from under them with nothing said: the statement after it
    /// would run outside the transaction they believed they were in, and a
    /// commit would report success over work the server had already discarded.
    /// Second, that pool has exactly one connection, so a transaction holding
    /// it would leave nothing for schema browsing to run on at all.
    connection: PgConnection,
    /// The schema `search_path` was last set to on this connection. The switch
    /// is a round trip of its own, so it is not repeated for a schema already
    /// current, and dropping the connection is what invalidates it.
    search_path: String,
}

/// What a statement the reader typed does to the transaction the console is
/// holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionEffect {
    /// Opens one: `BEGIN`, `BEGIN TRANSACTION ISOLATION LEVEL ...`,
    /// `START TRANSACTION`.
    Opens,
    /// Ends the one that is open, whether or not the work survives: `COMMIT`,
    /// `END`, `ROLLBACK`, `ABORT`, `PREPARE TRANSACTION`.
    Ends,
    /// Leaves it exactly as it was.
    Neither,
}

/// Classifies a statement by what it does to an open transaction.
///
/// This exists because a transaction the editor did not notice being opened is
/// the worst state to be in: it holds its locks, nothing on screen says it is
/// there, and nothing will ever close it. So a `BEGIN` the reader typed has to
/// be recognised as opening one, and a `COMMIT` as closing it, exactly as if
/// the editor's own buttons had been pressed.
///
/// Two shapes are easy to get wrong. `ROLLBACK TO SAVEPOINT x` (and its
/// `ROLLBACK TO x` short form) reads like a rollback and ends nothing -- it
/// undoes back to a point and leaves the transaction open and still holding
/// everything. And `COMMIT PREPARED 'x'` / `ROLLBACK PREPARED 'x'` act on some
/// other, already-prepared transaction by name and cannot even run inside a
/// transaction block, so they end nothing here either.
///
/// PostgreSQL has no server-side autocommit setting to watch for. `psql`'s
/// `\set AUTOCOMMIT off` is the client wrapping statements in `BEGIN` itself,
/// and `SET autocommit` was removed from the server long ago, so unlike MySQL
/// there is no statement here that silently changes whether the next statement
/// starts a transaction.
fn transaction_effect(sql: &str) -> TransactionEffect {
    let words = statement_keywords(sql);
    let mut words = words.iter().map(String::as_str);
    match (words.next(), words.next()) {
        (Some("BEGIN"), _) | (Some("START"), Some("TRANSACTION")) => TransactionEffect::Opens,
        (Some("ABORT"), _) => TransactionEffect::Ends,
        (Some("COMMIT") | Some("ROLLBACK"), Some("PREPARED")) => TransactionEffect::Neither,
        (Some("ROLLBACK"), Some("TO")) => TransactionEffect::Neither,
        (Some("COMMIT") | Some("ROLLBACK") | Some("END"), _) => TransactionEffect::Ends,
        (Some("PREPARE"), Some("TRANSACTION")) => TransactionEffect::Ends,
        _ => TransactionEffect::Neither,
    }
}

/// The leading words of a statement, upper-cased, with the leading comments,
/// surrounding whitespace and trailing semicolons that a reader's editor buffer
/// is full of taken off.
///
/// Only the first few words are ever looked at, so the rest of the statement is
/// not scanned; every caller here decides on at most two.
fn statement_keywords(sql: &str) -> Vec<String> {
    let mut rest = sql.trim_start();
    // Every statement this crate sends gets an `ApplicationName` comment
    // prepended, so the first word of a statement as the server sees it is
    // routinely not the first word of the text.
    while let Some(after_open) = rest.strip_prefix("/*") {
        match after_open.find("*/") {
            Some(end) => rest = after_open[end + 2..].trim_start(),
            None => return Vec::new(),
        }
    }
    rest.split(|character: char| character.is_whitespace() || character == ';')
        .filter(|word| !word.is_empty())
        .take(2)
        .map(str::to_uppercase)
        .collect()
}

/// The session-scope guard that ends an abandoned transaction even though the
/// editor is not there to end it.
///
/// `idle_in_transaction_session_timeout` takes milliseconds when no unit is
/// given, zero disables it, and when it fires the server *terminates the
/// session*, which rolls the transaction back and releases its locks. That last
/// part is why it is this parameter and not `statement_timeout`: a statement
/// timeout aborts the statement and leaves the transaction open and holding
/// everything, which is not a guard against abandonment at all.
///
/// Clamped to at least one millisecond because a patience under half a
/// millisecond would round to zero, and zero means "never give up" -- the exact
/// opposite of what asking for a short one says. Clamped at the top to what the
/// parameter can hold.
fn idle_in_transaction_timeout_statement(abandoned_after: Duration) -> String {
    let milliseconds = abandoned_after.as_millis().clamp(1, i32::MAX as u128);
    format!("SET SESSION idle_in_transaction_session_timeout = {milliseconds}")
}

/// Whether a statement returns rows, and so has to be read as a stream rather
/// than executed for a row count.
fn is_read_query(sql: &str) -> bool {
    let trimmed_upper = family::after_comments(sql).to_uppercase();
    trimmed_upper.starts_with("SELECT")
        || trimmed_upper.starts_with("SHOW")
        || trimmed_upper.starts_with("EXPLAIN")
        || trimmed_upper.starts_with("DESCRIBE")
        || trimmed_upper.starts_with("DESC")
        || trimmed_upper.starts_with("TABLE")
        || trimmed_upper.starts_with("WITH")
}

fn search_path_statement(schema: &str) -> String {
    format!("SET search_path = \"{}\"", schema.replace('"', "\"\""))
}

/// [`search_path_statement`] for this server. The functions of TimescaleDB are in
/// `public` by default, and a query of another schema has to find them as well.
fn search_path_on(server: Server, schema: &str) -> String {
    let statement = search_path_statement(schema);
    if server.is(DatabaseDriver::TimescaleDb) && schema != "public" {
        format!("{statement}, public")
    } else {
        statement
    }
}

/// Asks the server to stop the statement that carries `tag`, over a connection
/// of its own, since the one the statement runs on is busy.
///
/// The statement is found in `pg_stat_activity` by the comment in front of its
/// text, not by a process number remembered from earlier: the number goes stale
/// when the connection is replaced, and a transaction is held on a connection
/// that is not the pool's.
async fn stop_the_statement(
    driver: DatabaseDriver,
    options: &PgConnectOptions,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let mut control = tokio::time::timeout(CONTROL_TIMEOUT, PgConnection::connect_with(options))
        .await
        .context("Timed out opening a connection to stop the statement")?
        .context("Failed to open a connection to stop the statement")?;
    let answer = match driver {
        DatabaseDriver::CockroachDb => {
            find_and_stop_in_cockroach(&mut control, statements, tag, how).await
        }
        DatabaseDriver::QuestDb | DatabaseDriver::Redshift => {
            find_and_stop_by_its_text(driver, &mut control, statements, tag, how).await
        }
        DatabaseDriver::YugabyteDb => {
            match find_and_stop(&mut control, statements, tag, how).await {
                Ok(Interrupted::NothingRunning) => {
                    stop_on_another_node(&mut control, options, statements, tag, how).await
                }
                answer => answer,
            }
        }
        _ => find_and_stop(&mut control, statements, tag, how).await,
    };
    hang_up(control).await;
    answer
}

async fn hang_up(control: PgConnection) {
    match tokio::time::timeout(CONTROL_TIMEOUT, control.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            log::warn!("closing the connection that stopped a statement: {error:#}")
        }
        Err(_) => log::warn!("closing the connection that stopped a statement timed out"),
    }
}

/// Every node of YugabyteDB lists only the statements sent to it, and behind a load
/// balancer this connection may have reached another node than the statement's.
async fn stop_on_another_node(
    control: &mut PgConnection,
    options: &PgConnectOptions,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    const TIME_TO_REACH_A_NODE: Duration = Duration::from_secs(3);
    let nodes = tokio::time::timeout(
        CONTROL_TIMEOUT,
        text_rows_of(
            control,
            "SELECT host, port FROM yb_servers() WHERE host <> host(inet_server_addr())",
        ),
    )
    .await
    .context("Timed out listing the nodes of the cluster")?
    .context("Failed to list the nodes of the cluster")?;
    for node in &nodes {
        let (Some(host), Some(port)) = (
            family::cell(node, 0),
            family::cell(node, 1).and_then(|port| port.parse::<u16>().ok()),
        ) else {
            continue;
        };
        let options = options.clone().host(host).port(port);
        let connection =
            tokio::time::timeout(TIME_TO_REACH_A_NODE, PgConnection::connect_with(&options)).await;
        let mut control = match connection {
            Ok(Ok(control)) => control,
            Ok(Err(error)) => {
                log::warn!("a node of the cluster cannot be reached to stop a statement: {error}");
                continue;
            }
            Err(_) => {
                log::warn!("a node of the cluster did not answer in time to stop a statement");
                continue;
            }
        };
        let answer = find_and_stop(&mut control, statements, tag, how).await;
        hang_up(control).await;
        if !matches!(answer, Ok(Interrupted::NothingRunning)) {
            return answer;
        }
    }
    Ok(Interrupted::NothingRunning)
}

async fn find_and_stop(
    control: &mut PgConnection,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let function = match how {
        Interrupt::Statement => "pg_cancel_backend",
        Interrupt::Session => "pg_terminate_backend",
    };
    let pattern = format!("%{tag}%");
    let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
    loop {
        let processes: Vec<i32> = tokio::time::timeout(
            CONTROL_TIMEOUT,
            sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity \
                 WHERE pid <> pg_backend_pid() AND state = 'active' AND query LIKE $1",
            )
            .bind(&pattern)
            .fetch_all(&mut *control),
        )
        .await
        .context("Timed out listing the statements the server is running")?
        .context("Failed to list the statements the server is running")?;
        if !processes.is_empty() {
            for process in processes {
                let stop = format!("SELECT {function}({process})");
                ask_to_stop(control, statements, tag, how, &stop).await?;
            }
            return Ok(Interrupted::Requested);
        }
        if Instant::now() >= deadline {
            return Ok(Interrupted::NothingRunning);
        }
        tokio::time::sleep(BETWEEN_LOOKS).await;
    }
}

/// Asks CockroachDB to stop the statement that carries `tag`. It has no
/// `pg_stat_activity` and no process numbers: a statement and its session have
/// ids of their own, and any node can be asked about the whole cluster.
async fn find_and_stop_in_cockroach(
    control: &mut PgConnection,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let pattern = format!("%{tag}%");
    let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
    loop {
        // This search is a running statement too, and the server lists it with
        // the tag filled in.
        let running: Vec<(String, String)> = tokio::time::timeout(
            CONTROL_TIMEOUT,
            sqlx::query_as(
                "-- name: FindRunningStatement :many
             SELECT query_id, session_id
             FROM [SHOW CLUSTER STATEMENTS]
             WHERE query LIKE $1 AND session_id <> current_setting('session_id')",
            )
            .bind(&pattern)
            .fetch_all(&mut *control),
        )
        .await
        .context("Timed out listing the statements the server is running")?
        .context("Failed to list the statements the server is running")?;
        if !running.is_empty() {
            for (query, session) in &running {
                let stop = cockroach_stop_statement(query, session, how);
                ask_to_stop(control, statements, tag, how, &stop).await?;
            }
            return Ok(Interrupted::Requested);
        }
        if Instant::now() >= deadline {
            return Ok(Interrupted::NothingRunning);
        }
        tokio::time::sleep(BETWEEN_LOOKS).await;
    }
}

/// Looks through the list of running statements here and not in the query, because
/// QuestDB and Redshift list the search as well, with the tag in it.
async fn find_and_stop_by_its_text(
    driver: DatabaseDriver,
    control: &mut PgConnection,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
    let mut queries = family::running_statements_queries(driver).iter();
    let mut query = *queries.next().context("this server lists no statements")?;
    loop {
        let rows = tokio::time::timeout(CONTROL_TIMEOUT, text_rows_of(control, query))
            .await
            .context("Timed out listing the statements the server is running")?;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                let Some(next) = queries.next() else {
                    return Err(error)
                        .context("Failed to list the statements the server is running");
                };
                query = next;
                continue;
            }
        };
        let found = family::statements_with_tag(&rows, tag);
        if !found.is_empty() {
            let mut answer = Interrupted::NothingRunning;
            for number in found {
                if stop_by_number(driver, control, statements, tag, how, number).await? {
                    answer = Interrupted::Requested;
                }
            }
            return Ok(answer);
        }
        if Instant::now() >= deadline {
            return Ok(Interrupted::NothingRunning);
        }
        tokio::time::sleep(BETWEEN_LOOKS).await;
    }
}

/// `false` where the statement ended by itself in between.
async fn stop_by_number(
    driver: DatabaseDriver,
    control: &mut PgConnection,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
    number: i64,
) -> Result<bool> {
    // QuestDB has no way to end a session, so the second request is the first again.
    let ends_the_session = driver == DatabaseDriver::Redshift && how == Interrupt::Session;
    let stop = match driver {
        DatabaseDriver::QuestDb => format!("CANCEL QUERY {number}"),
        _ if ends_the_session => format!("SELECT pg_terminate_backend({number})"),
        _ => format!("SELECT pg_cancel_backend({number})"),
    };
    if ends_the_session {
        statements.session_is_being_ended(tag);
    }
    let answer = tokio::time::timeout(CONTROL_TIMEOUT, text_rows_of(control, &stop))
        .await
        .context("Timed out asking the server to stop the statement")?;
    match answer {
        Ok(_) => Ok(true),
        Err(error) => {
            if ends_the_session {
                statements.session_was_kept(tag);
            }
            if error.to_string().contains("not found in registry") {
                return Ok(false);
            }
            Err(error).context("The server refused to stop the statement")
        }
    }
}

/// The rows of a statement as text, over the simple query protocol, which every
/// server here has and which looks up no types.
async fn text_rows_of(connection: &mut PgConnection, sql: &str) -> sqlx::Result<Vec<TextRow>> {
    let rows = sqlx::raw_sql(AssertSqlSafe(sql))
        .fetch_all(&mut *connection)
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            (0..row.len())
                .map(|index| PostgresProvider::extract_cell(row, index))
                .collect()
        })
        .collect())
}

/// Runs a statement that returns no rows, the way the server takes it.
async fn run_command(server: Server, connection: &mut PgConnection, sql: &str) -> sqlx::Result<()> {
    if server.takes_plain_statements() {
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut *connection)
            .await?;
    } else {
        sqlx::query(AssertSqlSafe(sql))
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

/// Sends the request to stop the statement that carries `tag`. CockroachDB ends
/// a session by closing its socket and saying nothing on it, so only the note
/// left here tells that from a connection that died.
async fn ask_to_stop(
    control: &mut PgConnection,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
    stop: &str,
) -> Result<()> {
    if how == Interrupt::Session {
        statements.session_is_being_ended(tag);
    }
    let answer = tokio::time::timeout(
        CONTROL_TIMEOUT,
        sqlx::query(AssertSqlSafe(stop)).execute(&mut *control),
    )
    .await
    .context("Timed out asking the server to stop the statement")?;
    if answer.is_err() {
        statements.session_was_kept(tag);
    }
    answer.context("The server refused to stop the statement")?;
    Ok(())
}

/// `IF EXISTS`, because the statement may end by itself in between.
fn cockroach_stop_statement(query: &str, session: &str, how: Interrupt) -> String {
    match how {
        Interrupt::Statement => format!("CANCEL QUERY IF EXISTS {}", quoted_literal(query)),
        Interrupt::Session => format!("CANCEL SESSION IF EXISTS {}", quoted_literal(session)),
    }
}

/// Puts the tag behind the first word of the statement. CockroachDB lists a
/// running statement from its first word on and cuts it after a thousand
/// characters, so a comment in front or at the end is not in the list.
fn tagged_after_the_first_word(sql: &str, tag: &str) -> Option<String> {
    let mut start = 0;
    loop {
        let rest = sql.get(start..)?;
        let trimmed = rest.trim_start();
        start += rest.len() - trimmed.len();
        if let Some(comment) = trimmed.strip_prefix("/*") {
            start += 2 + comment.find("*/")? + 2;
        } else if trimmed.starts_with("--") {
            start += trimmed.find('\n')? + 1;
        } else if trimmed.starts_with('(') {
            start += 1;
        } else {
            break;
        }
    }
    // In QuestDB the name of a table is a statement too.
    let statement = sql.get(start..)?;
    let word = statement
        .find(|character: char| !(character.is_alphanumeric() || "_$.".contains(character)))
        .unwrap_or(statement.len());
    let (before, after) = sql.split_at_checked(start + word)?;
    (word > 0).then(|| format!("{before} {}{after}", tag_comment(Some(tag)).trim_end()))
}

fn prefixed_statement(sql: &str, tag: Option<&str>) -> String {
    format!(
        "{}{}{}",
        crate::application_name_comment(crate::DEFAULT_APPLICATION_NAME),
        tag_comment(tag),
        sql
    )
}

fn rows_result(
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    start: Instant,
) -> QueryResult {
    let rows_affected = rows.len() as u64;
    QueryResult {
        raw_documents: None,
        columns,
        rows,
        rows_affected,
        execution_time_ms: start.elapsed().as_millis() as u64,
        timing: None,
    }
}

fn affected_result(rows_affected: u64, start: Instant) -> QueryResult {
    QueryResult {
        raw_documents: None,
        columns: vec![],
        rows: vec![],
        rows_affected,
        execution_time_ms: start.elapsed().as_millis() as u64,
        timing: None,
    }
}

async fn execute_statement<'e, E>(server: Server, executor: E, sql: &str) -> Result<u64>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let result = if server.takes_plain_statements() {
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(executor).await
    } else {
        sqlx::query(AssertSqlSafe(sql)).execute(executor).await
    };
    Ok(result.context("Query execution failed")?.rows_affected())
}

/// How to learn the names of the columns of a result that has no rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhenEmpty {
    Prepare,
    /// Not in a transaction, which a statement that the server refuses would end.
    JoinToNothing,
    LeaveUnnamed,
}

impl WhenEmpty {
    fn of(server: Server, is_in_a_transaction: bool) -> Self {
        if !server.is(DatabaseDriver::Redshift) {
            WhenEmpty::Prepare
        } else if is_in_a_transaction {
            WhenEmpty::LeaveUnnamed
        } else {
            WhenEmpty::JoinToNothing
        }
    }
}

/// Takes the connection itself rather than something to run on, because this
/// needs two turns on it: the rows, and then -- only when there were none --
/// what columns the statement would have returned. It has to be the same
/// connection: a table created inside the reader's transaction does not exist
/// for any other.
async fn collect_rows(
    connection: &mut sqlx::PgConnection,
    sql: &str,
    when_empty: WhenEmpty,
) -> Result<(Vec<String>, Vec<Vec<Option<String>>>)> {
    let mut stream = sqlx::raw_sql(AssertSqlSafe(sql)).fetch(&mut *connection);
    let mut columns: Vec<String> = Vec::new();
    let mut result_rows: Vec<Vec<Option<String>>> = Vec::new();

    while let Some(row) = stream.try_next().await.context("Query execution failed")? {
        if columns.is_empty() {
            columns = row
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect();
        }
        let decoded: Vec<Option<String>> = (0..columns.len())
            .map(|index| PostgresProvider::extract_cell(&row, index))
            .collect();
        result_rows.push(decoded);

        if result_rows.len() >= MAX_RESULT_ROWS {
            break;
        }
    }
    drop(stream);
    if columns.is_empty() {
        columns = the_columns_the_statement_returns(connection, sql, when_empty).await;
    }
    Ok((columns, result_rows))
}

/// The column names a statement would return, asked of the server rather than
/// read off a row.
///
/// A result with no rows has no row to take the names from, and a grid with no
/// columns is not an empty result -- it is a table the reader cannot see the
/// shape of, and cannot add a row to. Asked for only in that case: it is one
/// more round trip, and a round trip to a distant server costs as much as the
/// query did.
///
/// Best effort on purpose. A statement the server will not describe leaves the
/// grid as it was rather than turning an empty result into an error.
async fn the_columns_the_statement_returns(
    connection: &mut sqlx::PgConnection,
    sql: &str,
    when_empty: WhenEmpty,
) -> Vec<String> {
    use sqlx::{Executor as _, SqlSafeStr as _, Statement as _};

    match when_empty {
        WhenEmpty::Prepare => {}
        WhenEmpty::LeaveUnnamed => return Vec::new(),
        WhenEmpty::JoinToNothing => {
            let Some(query) = family::names_without_rows_query(sql) else {
                return Vec::new();
            };
            let row = sqlx::raw_sql(AssertSqlSafe(query.as_str()))
                .fetch_optional(&mut *connection)
                .await;
            return match row {
                Ok(Some(row)) => row
                    .columns()
                    .iter()
                    .map(|column| column.name().to_string())
                    .collect(),
                Ok(None) => Vec::new(),
                Err(error) => {
                    log::debug!("the columns of an empty result stay unnamed: {error}");
                    Vec::new()
                }
            };
        }
    }

    // Prepared rather than described: `describe` is hidden behind a feature
    // meant for the query macros, while preparing a statement is a public way
    // to ask the same thing and gives the columns it would return.
    let statement = AssertSqlSafe(sql.to_string()).into_sql_str();
    match (&mut *connection).prepare(statement).await {
        Ok(prepared) => prepared
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect(),
        // A statement the server will not describe leaves the grid as it was
        // rather than turning an empty result into an error.
        Err(_) => Vec::new(),
    }
}

/// Unlike [`collect_rows`], this never breaks at `MAX_RESULT_ROWS` — the whole
/// point of "execute to file" is exporting result sets too large for the grid.
async fn stream_rows(
    connection: &mut sqlx::PgConnection,
    sql: &str,
    when_empty: WhenEmpty,
    sink: &mut dyn crate::provider::RowSink,
) -> Result<u64> {
    let mut stream = sqlx::raw_sql(AssertSqlSafe(sql)).fetch(&mut *connection);
    let mut columns: Vec<String> = Vec::new();
    let mut row_count: u64 = 0;

    while let Some(row) = stream.try_next().await.context("Query execution failed")? {
        if columns.is_empty() {
            columns = row
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect();
            sink.write_columns(&columns)?;
        }
        let decoded: Vec<Option<String>> = (0..columns.len())
            .map(|index| PostgresProvider::extract_cell(&row, index))
            .collect();
        sink.write_row(&decoded)?;
        row_count += 1;
    }

    if columns.is_empty() {
        // The same reason the grid gets its columns asked for: a file whose
        // header row is missing does not say the result was empty, it says
        // nothing at all about what was exported.
        drop(stream);
        let asked = the_columns_the_statement_returns(connection, sql, when_empty).await;
        sink.write_columns(&asked)?;
    }
    Ok(row_count)
}

/// Opens the transaction a statement of a read-only connection runs in, where
/// the server refuses whatever writes.
///
/// Dropped rather than ended by whoever asked for it: sqlx then rolls it back
/// before the connection is used again, which costs the reader no round trip.
async fn begin_read_only<'connection>(
    server: Server,
    connection: &'connection mut PgConnection,
    schema: &str,
) -> Result<sqlx::Transaction<'connection, sqlx::Postgres>> {
    let mut transaction = connection
        .begin_with("BEGIN READ ONLY")
        .await
        .context("Failed to open a read-only transaction")?;
    if !schema.is_empty() {
        let set_path = search_path_on(server, schema).replacen("SET ", "SET LOCAL ", 1);
        sqlx::raw_sql(AssertSqlSafe(set_path.as_str()))
            .execute(&mut *transaction)
            .await
            .context("Failed to set search_path")?;
    }
    Ok(transaction)
}

/// Whether a statement returns rows to this server's client.
fn reads(server: Server, sql: &str) -> bool {
    is_read_query(sql) || server.is(DatabaseDriver::QuestDb) && family::questdb_reads(sql)
}

async fn set_search_path(server: Server, pool: &PgPool, schema: &str) -> Result<()> {
    // QuestDB takes the statement and does nothing: its tables are in no schema.
    if schema.is_empty() || server.is(DatabaseDriver::QuestDb) {
        return Ok(());
    }
    execute_statement(server, pool, &search_path_on(server, schema))
        .await
        .context("Failed to set search_path")?;
    Ok(())
}

async fn run_on_pool(
    server: Server,
    pool: &PgPool,
    schema: &str,
    sql: &str,
    prefixed: &str,
) -> Result<QueryResult> {
    set_search_path(server, pool, schema).await?;

    let start = Instant::now();
    if reads(server, sql) {
        let mut connection = pool
            .acquire()
            .await
            .context("Failed to take a connection for the query")?;
        let (columns, rows) =
            collect_rows(&mut connection, prefixed, WhenEmpty::of(server, false)).await?;
        Ok(rows_result(columns, rows, start))
    } else {
        let rows_affected = execute_statement(server, pool, prefixed).await?;
        Ok(affected_result(rows_affected, start))
    }
}

fn postgres_ssl_mode(mode: SslMode) -> PgSslMode {
    match mode {
        SslMode::Disabled => PgSslMode::Disable,
        SslMode::Require => PgSslMode::Require,
        SslMode::VerifyCa => PgSslMode::VerifyCa,
        SslMode::VerifyFull => PgSslMode::VerifyFull,
    }
}

pub(crate) fn postgres_connect_options(config: &ConnectionConfig) -> PgConnectOptions {
    let mut opts = PgConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .username(&config.username)
        .password(&config.password)
        .database(
            config
                .database
                .as_deref()
                .unwrap_or(family::default_database(config.driver)),
        )
        .ssl_mode(postgres_ssl_mode(config.ssl_mode));
    if matches!(
        config.driver,
        DatabaseDriver::Redshift | DatabaseDriver::QuestDb
    ) {
        // Neither is said to know it, and a server refuses a connection over a
        // setting that it does not know.
        opts = opts.extra_float_digits(None);
    }
    if config.driver == DatabaseDriver::CockroachDb {
        // Said here because the comment that says it to PostgreSQL is dropped by
        // CockroachDB, like everything in front of a statement.
        opts = opts.application_name(crate::DEFAULT_APPLICATION_NAME);
    }
    if let Some(ca_path) = &config.ssl_ca_path {
        opts = opts.ssl_root_cert(ca_path);
    }
    if let Some(cert_path) = &config.ssl_client_cert_path {
        opts = opts.ssl_client_cert(cert_path);
    }
    if let Some(key_path) = &config.ssl_client_key_path {
        opts = opts.ssl_client_key(key_path);
    }
    opts
}

/// Name, type, `NOT NULL`, default and comment of a column.
type ColumnFacts = (String, String, bool, Option<String>, Option<String>);

fn column_lines(columns: &[ColumnFacts]) -> Vec<String> {
    columns
        .iter()
        .map(|(name, kind, not_null, default, _comment)| {
            let mut line = format!("  {} {}", quoted(name), kind);
            if let Some(default) = default {
                line.push_str(&format!(" DEFAULT {default}"));
            }
            if *not_null {
                line.push_str(" NOT NULL");
            }
            line
        })
        .collect()
}

/// Puts the pieces the catalogue gave back together into one statement, then the
/// indexes and comments after it. Kept apart from the reading so that what it
/// writes can be checked without a server.
fn render_table_ddl(
    schema: &str,
    table: &str,
    columns: &[ColumnFacts],
    constraints: &[(String, String)],
    indexes: &[(String,)],
    table_comment: Option<&str>,
    clauses: &[String],
) -> String {
    let qualified = format!("{}.{}", quoted(schema), quoted(table));
    let mut lines = column_lines(columns);
    for (name, definition) in constraints {
        lines.push(format!("  CONSTRAINT {} {}", quoted(name), definition));
    }

    let mut ddl = format!("CREATE TABLE {qualified} (\n{}\n)", lines.join(",\n"));
    for clause in clauses {
        ddl.push('\n');
        ddl.push_str(clause);
    }
    ddl.push_str(";\n");

    if !indexes.is_empty() {
        ddl.push('\n');
        for (definition,) in indexes {
            ddl.push_str(definition);
            ddl.push_str(";\n");
        }
    }

    let commented: Vec<String> = std::iter::once(table_comment.map(|comment| {
        format!(
            "COMMENT ON TABLE {qualified} IS {};",
            quoted_literal(comment)
        )
    }))
    .chain(columns.iter().map(|(name, _, _, _, comment)| {
        comment.as_deref().map(|comment| {
            format!(
                "COMMENT ON COLUMN {qualified}.{} IS {};",
                quoted(name),
                quoted_literal(comment)
            )
        })
    }))
    .flatten()
    .collect();
    if !commented.is_empty() {
        ddl.push('\n');
        ddl.push_str(&commented.join("\n"));
        ddl.push('\n');
    }

    ddl
}

/// Without `TABLE`, so that the same statement prints a view and a sequence.
fn cockroach_ddl_query(schema: &str, table: &str) -> String {
    format!(
        "-- name: GetTableDDL :one
             SELECT create_statement FROM [SHOW CREATE {}.{}]",
        quoted(schema),
        quoted(table)
    )
}

/// Gathers `(index, column, non-unique)` rows, which come index by index and in
/// the order of the columns.
fn indexes_from_their_columns(rows: Vec<(String, String, String)>) -> Vec<IndexInfo> {
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for (name, column, non_unique) in rows {
        match indexes.last_mut() {
            Some(index) if index.name == name => index.columns.push(column),
            _ => indexes.push(IndexInfo {
                name,
                columns: vec![column],
                unique: non_unique == "NO",
                index_type: String::new(),
            }),
        }
    }
    indexes
}

/// Reads `BEFORE INSERT OR UPDATE` out of a `CREATE TRIGGER` statement.
fn trigger_timing_and_event(definition: &str) -> (String, String) {
    let upper = definition.to_ascii_uppercase();
    let found = ["INSTEAD OF", "BEFORE", "AFTER"]
        .into_iter()
        .filter_map(|timing| Some((upper.find(&format!(" {timing} "))?, timing)))
        .min();
    let Some((position, timing)) = found else {
        return (String::new(), String::new());
    };
    let event = upper
        .get(position + timing.len() + 2..)
        .and_then(|rest| rest.split_once(" ON "))
        .map(|(event, _)| event.trim().to_string())
        .unwrap_or_default();
    (timing.to_string(), event)
}

async fn open_pool(options: &PgConnectOptions) -> sqlx::Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
}

fn connection_failure(driver: DatabaseDriver, error: sqlx::Error) -> anyhow::Error {
    let advice = family::connection_advice(driver, &error.to_string());
    let error = anyhow::Error::new(error).context(format!("Failed to connect to {driver}"));
    match advice {
        Some(advice) => error.context(advice),
        None => error,
    }
}

async fn first_cell(pool: &PgPool, sql: &'static str) -> sqlx::Result<Option<String>> {
    let row = sqlx::raw_sql(sql).fetch_optional(pool).await?;
    Ok(row.and_then(|row| PostgresProvider::extract_cell(&row, 0)))
}

/// Asks the server what it is. Where it does not say, the connection is what the
/// reader has chosen.
async fn server_behind(pool: &PgPool, chosen: DatabaseDriver) -> Server {
    let server = match first_cell(pool, "SELECT version()").await {
        Ok(Some(version)) => Server::from_version(&version),
        Ok(None) => return Server::assumed(chosen),
        Err(error) => {
            log::warn!("the server does not say its version: {error}");
            return Server::assumed(chosen);
        }
    };
    if !server.is(DatabaseDriver::PostgreSQL) {
        return server;
    }
    let extension = "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'";
    match first_cell(pool, extension).await {
        Ok(Some(_)) => Server {
            driver: DatabaseDriver::TimescaleDb,
            ..server
        },
        Ok(None) => server,
        Err(error) => {
            log::warn!("the server does not list its extensions: {error}");
            server
        }
    }
}

fn explained_by(server: Server, error: anyhow::Error) -> anyhow::Error {
    const SERIALIZATION_FAILURE: &str = "40001";
    let from_server = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>()?.as_database_error())
        .map(|error| {
            let is_a_conflict = error
                .code()
                .is_some_and(|code| code == SERIALIZATION_FAILURE);
            (error.message().to_string(), is_a_conflict)
        });
    match from_server {
        // QuestDB gives every error of a statement the same code.
        Some((message, _))
            if server.is(DatabaseDriver::QuestDb) && message.contains("cancelled by user") =>
        {
            StatementCancelled.into()
        }
        Some((message, true)) => error.context(format!("{message}. {}", family::RETRY_ADVICE)),
        _ => error,
    }
}

/// What a relation is and how the catalogue spells it.
struct Relation {
    number: i64,
    schema: String,
    name: String,
    /// `pg_class.relkind`.
    kind: String,
}

impl PostgresProvider {
    /// The schema and table as the catalogue actually spells them, or nothing if
    /// it holds no such table.
    ///
    /// A name reaches here however the reader wrote it. Postgres folds an
    /// unquoted identifier to lower case as it parses it, so a name copied out of
    /// a query that runs perfectly well -- `ciqestimatenumericData` -- is not the
    /// name stored against the table; and a table created with quotes keeps a
    /// spelling nobody will type back exactly. Matching without regard to case
    /// answers both, and an exact match still wins, so two tables differing only
    /// in case each find themselves.
    async fn stored_table_name(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Option<(String, String)>> {
        let found = sqlx::query_as::<_, (String, String)>(
            "-- name: ResolveTableName :one
             SELECT table_schema, table_name
             FROM information_schema.tables
             WHERE lower(table_schema) = lower($1)
               AND lower(table_name) = lower($2)
             ORDER BY (table_schema = $1 AND table_name = $2) DESC,
                      table_schema,
                      table_name
             LIMIT 1",
        )
        .bind(schema)
        .bind(table)
        .fetch_optional(&self.pool)
        .await
        .context("Failed to look up the table")?;
        Ok(found)
    }

    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let opts = postgres_connect_options(config);
        // Single connection: `execute_query` relies on `SET search_path`
        // staying applied for the query that follows it, which only holds
        // when both run on the same physical connection. The metadata
        // queries are fully qualified, so serializing them through one
        // connection is acceptable for a single-user GUI client.
        let (pool, opts) = match open_pool(&opts).await {
            Ok(pool) => (pool, opts),
            // What is taken for PostgreSQL may be a pooler or a Redshift.
            Err(error) if error.to_string().contains("extra_float_digits") => {
                let opts = opts.extra_float_digits(None);
                (
                    open_pool(&opts)
                        .await
                        .map_err(|error| connection_failure(config.driver, error))?,
                    opts,
                )
            }
            Err(error) => return Err(connection_failure(config.driver, error)),
        };
        let server = server_behind(&pool, config.driver).await;
        if server.driver != config.driver {
            log::info!(
                "the {} connection leads to {}",
                config.driver,
                server.driver
            );
        }
        // CockroachDB drops the comment that says it to the others, and a statement
        // is sent on connections that are opened later than this.
        let opts = if server.is(DatabaseDriver::CockroachDb) {
            opts.application_name(crate::DEFAULT_APPLICATION_NAME)
        } else {
            opts
        };
        Ok(Self {
            server,
            pool,
            connect_options: opts,
            transaction_idle_limit: config.transaction_idle_limit(),
            held_transaction: AsyncMutex::new(None),
            statements: StatementTracker::new(),
            transaction_opened_at: Mutex::new(None),
        })
    }

    /// Opens a connection of its own, tells the server how long to wait on it
    /// in silence, and runs `opening_statement` on it.
    ///
    /// Takes the statement rather than always sending `BEGIN` so that a reader
    /// who typed `BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE` gets the
    /// isolation level they asked for instead of a plain `BEGIN` alongside it.
    ///
    /// The guard is set before the transaction opens, not inside it: `SET`
    /// issued inside a transaction block is undone when that block ends, so a
    /// guard set there would be gone by the time the next transaction on this
    /// connection needed it.
    async fn open_held_transaction(
        &self,
        schema: &str,
        abandoned_after: Option<Duration>,
        opening_statement: &str,
    ) -> Result<HeldTransaction> {
        let mut connection = PgConnection::connect_with(&self.connect_options)
            .await
            .context("Failed to open a connection for the transaction")?;

        // Nothing is set where no limit was asked for: the reader stepping
        // through a migration by hand has said they want none, and a value
        // invented here would terminate their session under them.
        // Nor where the server has no such guard; the editor's own timer still runs.
        if let Some(abandoned_after) = abandoned_after
            && self.server.has_idle_transaction_guard()
        {
            let guard = idle_in_transaction_timeout_statement(abandoned_after);
            run_command(self.server, &mut connection, &guard)
                .await
                .context("Failed to set the transaction's idle timeout")?;
        }

        let mut search_path = String::new();
        if !schema.is_empty() {
            run_command(
                self.server,
                &mut connection,
                &search_path_on(self.server, schema),
            )
            .await
            .context("Failed to set search_path")?;
            search_path = schema.to_string();
        }

        run_command(self.server, &mut connection, opening_statement)
            .await
            .context("Failed to begin the transaction")?;

        Ok(HeldTransaction {
            connection,
            search_path,
        })
    }

    /// Decides whether a transaction whose statement just failed is still there
    /// to be finished by hand.
    ///
    /// A failed statement normally leaves the transaction open and aborted, and
    /// only `ROLLBACK` gets out of that -- so it must stay held. But the same
    /// failure is what the reader sees when the server has ended the session
    /// itself, whether on the idle guard or otherwise, and holding a dead
    /// connection would wedge the console: every later statement, `ROLLBACK`
    /// included, would fail on it forever with no way left to clear it.
    async fn keep_if_alive(mut transaction: HeldTransaction) -> Option<HeldTransaction> {
        match transaction.connection.ping().await {
            Ok(()) => Some(transaction),
            Err(_) => None,
        }
    }

    /// Hangs up on a transaction's connection, having already committed or
    /// rolled it back.
    async fn release(transaction: HeldTransaction) -> Result<()> {
        transaction
            .connection
            .close()
            .await
            .context("Failed to close the transaction's connection")
    }

    /// Points `search_path` at `schema` on the held connection, unless it is
    /// already there.
    async fn point_at_schema(
        server: Server,
        transaction: &mut HeldTransaction,
        schema: &str,
    ) -> Result<()> {
        if schema.is_empty() || transaction.search_path == schema {
            return Ok(());
        }
        run_command(
            server,
            &mut transaction.connection,
            &search_path_on(server, schema),
        )
        .await
        .context("Failed to set search_path")?;
        transaction.search_path = schema.to_string();
        Ok(())
    }

    async fn run_held(
        server: Server,
        transaction: &mut HeldTransaction,
        schema: &str,
        sql: &str,
        prefixed: &str,
    ) -> Result<QueryResult> {
        Self::point_at_schema(server, transaction, schema).await?;
        let start = Instant::now();
        if reads(server, sql) {
            let (columns, rows) = collect_rows(
                &mut transaction.connection,
                prefixed,
                WhenEmpty::of(server, true),
            )
            .await?;
            Ok(rows_result(columns, rows, start))
        } else {
            let rows_affected =
                execute_statement(server, &mut transaction.connection, prefixed).await?;
            Ok(affected_result(rows_affected, start))
        }
    }

    /// Waits its turn for the console, and refuses to go around a transaction
    /// that may write.
    async fn nothing_held(&self) -> Result<smol::lock::MutexGuard<'_, Option<HeldTransaction>>> {
        let held = self.held_transaction.lock().await;
        anyhow::ensure!(
            held.is_none(),
            "a transaction is open on this connection, so it cannot be read from as read-only"
        );
        Ok(held)
    }

    fn is_cockroach(&self) -> bool {
        self.server.is(DatabaseDriver::CockroachDb)
    }

    /// What typing a statement does to the transaction that the console holds.
    /// QuestDB takes `BEGIN` and `COMMIT` for the sake of its clients, and what it
    /// does between them cannot be rolled back.
    fn effect_of(&self, sql: &str) -> TransactionEffect {
        if self.server.has_transactions() {
            transaction_effect(sql)
        } else {
            TransactionEffect::Neither
        }
    }

    /// The error of the statement behind `running`, said so that the reader and
    /// whoever stopped the statement know what to make of it.
    fn explained(&self, running: &RunningGuard<'_>, error: anyhow::Error) -> anyhow::Error {
        explained_by(self.server, running.explained(error))
    }

    /// The rows of a query of the catalogue, all of them, as text.
    async fn text_rows(&self, sql: &str) -> sqlx::Result<Vec<TextRow>> {
        let mut connection = self.pool.acquire().await?;
        text_rows_of(&mut connection, sql).await
    }

    /// [`Self::text_rows`] of something that an older version may not have and that
    /// the rest can do without.
    async fn optional_rows(&self, sql: &str) -> Vec<TextRow> {
        self.text_rows(sql).await.unwrap_or_else(|error| {
            log::debug!("{} does not answer `{sql}`: {error}", self.server.driver);
            Vec::new()
        })
    }

    /// The statement as it is sent, with the tag where the server will show it:
    /// QuestDB leaves out what stands in front of a statement, like CockroachDB.
    fn tagged_statement(&self, sql: &str, tag: &str) -> String {
        (self.is_cockroach() || self.server.is(DatabaseDriver::QuestDb))
            .then(|| tagged_after_the_first_word(sql, tag))
            .flatten()
            .unwrap_or_else(|| prefixed_statement(sql, Some(tag)))
    }

    /// The object as CockroachDB prints it. PostgreSQL's functions that print a
    /// column or an index leave out what only CockroachDB has: column families,
    /// hash-sharded indexes, locality.
    async fn cockroach_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let sql = cockroach_ddl_query(schema, table);
        let ddl: String = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
            .fetch_one(&self.pool)
            .await
            .context("Failed to read the definition of the table")?;
        Ok(if ddl.trim_end().ends_with(';') {
            ddl
        } else {
            format!("{ddl};\n")
        })
    }

    fn qualified(&self, schema: &str, table: &str) -> String {
        if self.server.is(DatabaseDriver::QuestDb) {
            quoted(table)
        } else {
            format!("{}.{}", quoted(schema), quoted(table))
        }
    }

    /// Refuses what is no read. QuestDB has no read-only mode of a session, so there
    /// this is all that stands between a read-only connection and a write, and it
    /// looks at every word.
    fn check_reads_only(&self, sql: &str) -> Result<()> {
        let language = crate::read_only::Language::Postgres;
        if self.server.has_transactions() {
            crate::read_only::check_statement(sql, language)
        } else {
            crate::read_only::check_console_statement(sql, language)
        }
    }

    /// The relations of a schema with their kinds, where they are not read from
    /// `information_schema` the way PostgreSQL's are.
    async fn relations_as_text(&self, schema: &str) -> Result<Option<Vec<(String, String)>>> {
        let query = if self.server.is(DatabaseDriver::QuestDb) {
            family::QUESTDB_TABLES.to_string()
        } else if self.server.lists_relations() || self.server.is(DatabaseDriver::Redshift) {
            family::relations_query(self.server, schema)
        } else {
            return Ok(None);
        };
        let rows = self
            .text_rows(&query)
            .await
            .context("Failed to list tables")?;
        let is_redshift = self.server.is(DatabaseDriver::Redshift);
        let mut relations: Vec<(String, String)> = rows
            .iter()
            .filter_map(|row| {
                let name = family::cell(row, 0)?;
                let kind = family::trimmed(row, 1);
                (!is_redshift || !family::is_a_redshift_store(name))
                    .then(|| (name.to_string(), kind.to_string()))
            })
            .collect();
        relations.sort();
        Ok(Some(relations))
    }

    /// The columns of the relations of a schema by the names of the relations, or of
    /// those that are called `table` in one spelling or another.
    async fn columns_of_relations(
        &self,
        schema: &str,
        table: Option<&str>,
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let rows = self
            .text_rows(&family::columns_query(self.server, schema, table))
            .await
            .context("Failed to describe table")?;
        let mut relations: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in &rows {
            if let Some((relation, column)) = family::column_of(self.server, row) {
                relations.entry(relation).or_default().push(column);
            }
        }
        let mut notes = Vec::new();
        if self.server.is(DatabaseDriver::TimescaleDb) {
            let dimensions = self
                .optional_rows(&family::dimensions_query(schema, None))
                .await;
            notes.extend(dimensions.iter().filter_map(family::dimension_note));
        }
        if self.server.is(DatabaseDriver::Redshift)
            && let Some(table) = table
        {
            let query = family::redshift_constraints_query("PRIMARY", schema, table);
            let key = self.optional_rows(&query).await;
            notes.extend(key.iter().filter_map(family::redshift_key_note));
        }
        for (relation, column, note) in notes {
            let column = relations
                .get_mut(&relation)
                .and_then(|columns| columns.iter_mut().find(|found| found.name == column));
            if let Some(column) = column {
                crate::schema::add_note(&mut column.extra, &note);
            }
        }
        Ok(relations)
    }

    /// The columns of the primary key, or none where the server does not say: the
    /// grid then refuses to edit instead of guessing what a row is known by.
    async fn primary_key_columns(&self, schema: &str, table: &str) -> Vec<String> {
        let key = sqlx::query_scalar::<_, String>(
            "-- name: ListPrimaryKeyColumns :many
             SELECT attribute.attname
             FROM pg_constraint constraint_
             JOIN pg_class relation ON relation.oid = constraint_.conrelid
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             JOIN pg_attribute attribute
               ON attribute.attrelid = constraint_.conrelid
              AND attribute.attnum = ANY (constraint_.conkey)
             WHERE constraint_.contype = 'p'
               AND space.nspname = $1 AND relation.relname = $2",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await;
        key.unwrap_or_else(|error| {
            log::warn!("the primary key of {schema}.{table} is not known: {error}");
            Vec::new()
        })
    }

    /// The relation as the catalogue holds it, however its name is spelled, see
    /// [`Self::stored_table_name`]. Materialized views are in no other list.
    async fn relation(&self, schema: &str, table: &str) -> Result<Option<Relation>> {
        let found = sqlx::query_as::<_, (i64, String, String, String)>(
            "-- name: ResolveRelation :one
             SELECT relation.oid::bigint, space.nspname, relation.relname, relation.relkind::text
             FROM pg_class relation
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE lower(space.nspname::text) = lower($1)
               AND lower(relation.relname::text) = lower($2)
               AND relation.relkind IN ('r', 'p', 'v', 'm', 'f')
             ORDER BY (space.nspname::text = $1 AND relation.relname::text = $2) DESC,
                      space.nspname,
                      relation.relname
             LIMIT 1",
        )
        .bind(schema)
        .bind(table)
        .fetch_optional(&self.pool)
        .await
        .context("Failed to look up the table")?;
        Ok(found.map(|(number, schema, name, kind)| Relation {
            number,
            schema,
            name,
            kind,
        }))
    }

    /// The definition as the server prints it by a statement of its own.
    async fn shown_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let relations = self.relations_as_text(schema).await?.unwrap_or_default();
        let found = relations
            .iter()
            .find(|(name, _)| name == table)
            .or_else(|| {
                relations
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(table))
            });
        let Some((name, kind)) = found else {
            anyhow::bail!("there is no table \"{table}\" in \"{schema}\"");
        };
        let mut first_failure = None;
        for statement in family::show_definition_statements(self.server, schema, name, kind) {
            match self.text_rows(&statement).await {
                Ok(rows) => {
                    let lines: Vec<&str> = rows
                        .iter()
                        .filter_map(|row| family::cell(row, row.len().saturating_sub(1)))
                        .collect();
                    anyhow::ensure!(
                        !lines.is_empty(),
                        "the server answered nothing to `{statement}`"
                    );
                    return Ok(family::definition_statement(
                        schema,
                        name,
                        &lines.join("\n"),
                    ));
                }
                Err(error) => {
                    first_failure.get_or_insert(error);
                }
            }
        }
        match first_failure {
            Some(error) => Err(error).context("Failed to read the definition of the table"),
            None => anyhow::bail!("this server prints no definitions"),
        }
    }

    async fn view_ddl(&self, relation: &Relation) -> Result<String> {
        let (schema, name) = (relation.schema.as_str(), relation.name.as_str());
        if self.server.is(DatabaseDriver::TimescaleDb) {
            let rows = self
                .optional_rows(&family::continuous_aggregate_query(schema, name))
                .await;
            if let Some(row) = rows.first() {
                let jobs = Hypertable {
                    jobs: self.optional_rows(&family::jobs_query(schema, name)).await,
                    ..Hypertable::default()
                };
                return Ok(format!(
                    "{}\n{}",
                    family::continuous_aggregate_ddl(schema, name, row),
                    family::hypertable_statements(schema, name, &jobs)
                ));
            }
        }
        let definition = self
            .text_rows(&format!("SELECT pg_get_viewdef({}, true)", relation.number))
            .await
            .context("Failed to read the definition of the view")?
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .context("the server has no definition of this view")?;
        let kind = if relation.kind == "m" {
            "MATERIALIZED VIEW"
        } else {
            "VIEW"
        };
        Ok(format!(
            "CREATE {kind} {}.{} AS\n{};\n",
            quoted(schema),
            quoted(name),
            definition.trim_end().trim_end_matches(';')
        ))
    }

    /// What follows the columns in the statement that creates the table.
    async fn clauses_of(&self, relation: &Relation) -> Vec<String> {
        match self.server.driver {
            DatabaseDriver::YugabyteDb => {
                let [properties, range_split] = family::yugabyte_clauses_queries(relation.number);
                let properties = self.optional_rows(&properties).await;
                let range_split = self.optional_rows(&range_split).await;
                family::yugabyte_clauses(&properties, &range_split)
            }
            DatabaseDriver::Greenplum => {
                let query = family::greenplum_clauses_query(self.server, relation.number);
                self.optional_rows(&query)
                    .await
                    .first()
                    .map(|row| family::greenplum_clauses(self.server, row))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    async fn hypertable(&self, schema: &str, table: &str) -> Hypertable {
        let facts = self
            .optional_rows(&family::hypertable_query(schema, table))
            .await;
        if facts.is_empty() {
            return Hypertable::default();
        }
        Hypertable {
            facts,
            dimensions: self
                .optional_rows(&family::dimensions_query(schema, Some(table)))
                .await,
            compression: self
                .optional_rows(&family::compression_settings_query(schema, table))
                .await,
            jobs: self.optional_rows(&family::jobs_query(schema, table)).await,
        }
    }

    /// Before `pg_sequences` a sequence is a table of one row that says where it is.
    async fn sequences_of_an_old_catalog(&self, schema: &str) -> Result<Vec<SequenceInfo>> {
        let names = self
            .text_rows(&family::old_sequences_query(schema))
            .await
            .context("Failed to list sequences")?;
        let mut sequences = Vec::with_capacity(names.len());
        for name in names
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
        {
            let state = self
                .optional_rows(&format!(
                    "SELECT last_value, increment_by FROM {}.{}",
                    quoted(schema),
                    quoted(&name)
                ))
                .await;
            let number = |index: usize| {
                state
                    .first()
                    .and_then(|row| family::cell(row, index))
                    .and_then(|number| number.parse().ok())
            };
            sequences.push(SequenceInfo {
                current_value: number(0),
                increment: number(1),
                name,
            });
        }
        Ok(sequences)
    }

    async fn cockroach_indexes(&self, schema: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let rows = sqlx::query_as::<_, (String, String, String)>(
            "-- name: ListIndexes :many
             SELECT index_name, column_name, non_unique
             FROM information_schema.statistics
             WHERE table_schema = $1 AND table_name = $2
               AND storing = 'NO' AND implicit = 'NO'
             ORDER BY index_name, seq_in_index",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list indexes")?;
        Ok(indexes_from_their_columns(rows))
    }

    /// The triggers of a table, which CockroachDB has since 24.3 and leaves out
    /// of `pg_trigger`.
    async fn cockroach_triggers(&self, schema: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        const SYNTAX_ERROR: &str = "42601";
        let name = format!("{}.{}", quoted(schema), quoted(table));
        let list = format!(
            "-- name: ListTriggers :many
             SELECT trigger_name FROM [SHOW TRIGGERS FROM {name}] ORDER BY trigger_name"
        );
        let names: Vec<String> = match sqlx::query_scalar(AssertSqlSafe(list.as_str()))
            .fetch_all(&self.pool)
            .await
        {
            Ok(names) => names,
            Err(error)
                if error
                    .as_database_error()
                    .and_then(|error| error.code())
                    .is_some_and(|code| code == SYNTAX_ERROR) =>
            {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error).context("Failed to list triggers"),
        };
        let mut triggers = Vec::with_capacity(names.len());
        for trigger in names {
            let show = format!(
                "-- name: GetTriggerDDL :one
             SELECT create_statement FROM [SHOW CREATE TRIGGER {} ON {name}]",
                quoted(&trigger)
            );
            let definition: String = sqlx::query_scalar(AssertSqlSafe(show.as_str()))
                .fetch_one(&self.pool)
                .await
                .context("Failed to read the definition of a trigger")?;
            let (timing, event) = trigger_timing_and_event(&definition);
            triggers.push(TriggerInfo {
                name: trigger,
                event,
                timing,
                table_name: table.to_string(),
                definition: Some(definition),
            });
        }
        Ok(triggers)
    }

    // A poisoned lock here means a panic happened while a timestamp was being
    // written; the timestamp itself cannot be left half-written, so the value
    // is taken back rather than propagated as an error nobody could act on.
    fn record_transaction_opened_at(&self, opened_at: Option<Instant>) {
        match self.transaction_opened_at.lock() {
            Ok(mut slot) => *slot = opened_at,
            Err(poisoned) => *poisoned.into_inner() = opened_at,
        }
    }

    fn transaction_opened_at(&self) -> Option<Instant> {
        match self.transaction_opened_at.lock() {
            Ok(slot) => *slot,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Renders one cell as the text a reader sees, which is the text `psql` shows
    /// for the same value.
    ///
    /// Rows are read over the simple query protocol, the one `psql` uses, so the
    /// server has already rendered every value with its own output function: a
    /// `numeric` keeps its declared digits, a `bytea` comes as `\x…`, a boolean
    /// as `t` or `f`, a list as `{1,2,3}`, an interval as `1 day 02:00:00`, money
    /// with the server's own currency format. Taking that text as it stands is
    /// both exact and free of a per-type rule here to get wrong.
    fn extract_cell(row: &sqlx::postgres::PgRow, index: usize) -> Option<String> {
        let value = row.try_get_raw(index).ok()?;
        if value.is_null() {
            return None;
        }
        value.as_str().ok().map(str::to_string)
    }
}

#[async_trait]
impl DbProvider for PostgresProvider {
    async fn ping(&self) -> Result<()> {
        if self.server.takes_plain_statements() {
            self.text_rows("SELECT 1").await.context("Ping failed")?;
            return Ok(());
        }
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .context("Ping failed")?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        if self.server.is(DatabaseDriver::QuestDb) {
            return Ok(vec![DatabaseInfo {
                name: "public".to_string(),
            }]);
        }
        if self.server.lists_relations() || self.server.is(DatabaseDriver::Redshift) {
            let rows = self
                .text_rows(family::schemas_query(self.server))
                .await
                .context("Failed to list schemas")?;
            return Ok(rows
                .into_iter()
                .filter_map(|row| row.into_iter().next().flatten())
                .filter(|name| !family::is_system_schema(self.server, name))
                .map(|name| DatabaseInfo { name })
                .collect());
        }
        let rows = sqlx::query_as::<_, (String,)>(
            "-- name: ListSchemas :many
             SELECT schema_name
             FROM information_schema.schemata
             WHERE schema_name NOT IN ('pg_catalog', 'information_schema')
               AND schema_name NOT LIKE 'pg_toast%'
               AND schema_name NOT LIKE 'pg_temp_%'
             ORDER BY schema_name",
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to list schemas")?;
        const COCKROACH_SYSTEM_SCHEMAS: &[&str] = &["crdb_internal", "pg_extension"];
        Ok(rows
            .into_iter()
            .filter(|(name,)| {
                !(self.is_cockroach() && COCKROACH_SYSTEM_SCHEMAS.contains(&name.as_str()))
            })
            .map(|(name,)| DatabaseInfo { name })
            .collect())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        if let Some(relations) = self.relations_as_text(schema).await? {
            return Ok(relations
                .into_iter()
                .map(|(name, kind)| TableInfo {
                    name,
                    kind: if kind.to_uppercase().contains("VIEW") {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                })
                .collect());
        }
        let rows = sqlx::query_as::<_, (String, String)>(
            "-- name: ListTables :many
             SELECT table_name, table_type
             FROM information_schema.tables
             WHERE table_schema = $1
             ORDER BY table_name",
        )
        .bind(schema)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list tables")?;
        Ok(rows
            .into_iter()
            .map(|(name, table_type)| TableInfo {
                name,
                kind: if table_type == "VIEW" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_views(&self, schema: &str) -> Result<Vec<String>> {
        Ok(self
            .list_tables(schema)
            .await?
            .into_iter()
            .filter(|table| matches!(table.kind, TableKind::View))
            .map(|table| table.name)
            .collect())
    }

    async fn describe_database(
        &self,
        schema: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        if self.server.lists_relations() || self.server.is(DatabaseDriver::Redshift) {
            let mut columns = self.columns_of_relations(schema, None).await?;
            columns.retain(|table, _| tables.contains(table));
            return Ok(columns);
        }
        let mut columns = HashMap::new();
        for table in tables {
            match self.describe_table(schema, table).await {
                Ok(found) => {
                    columns.insert(table.clone(), found);
                }
                Err(error) => log::warn!("cannot describe {schema}.{table}: {error:#}"),
            }
        }
        Ok(columns)
    }

    async fn describe_table(&self, schema: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        if self.server.is(DatabaseDriver::QuestDb) {
            let rows = self
                .text_rows(&family::questdb_columns_query(table))
                .await
                .context("Failed to describe table")?;
            return Ok(rows.iter().filter_map(family::questdb_column).collect());
        }
        if self.server.lists_relations() || self.server.is(DatabaseDriver::Redshift) {
            let mut found = self.columns_of_relations(schema, Some(table)).await?;
            let exact = found.remove(table);
            return Ok(exact
                .or_else(|| found.into_values().next())
                .unwrap_or_default());
        }
        // Same reason as the DDL: the name arrives spelled however it was
        // written, and the catalogue holds one spelling.
        let (schema, table) = self
            .stored_table_name(schema, table)
            .await?
            .unwrap_or_else(|| (schema.to_string(), table.to_string()));
        let rows = sqlx::query_as::<_, (String, String, String, Option<String>, Option<String>)>(
            "-- name: DescribeTable :many
             SELECT column_name, data_type, is_nullable, column_default, ''
             FROM information_schema.columns
             WHERE table_schema = $1 AND table_name = $2
             ORDER BY ordinal_position",
        )
        .bind(&schema)
        .bind(&table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to describe table")?;
        let key = self.primary_key_columns(&schema, &table).await;
        Ok(rows
            .into_iter()
            .map(
                |(name, data_type, nullable, default_value, _extra)| ColumnInfo {
                    column_key: key.contains(&name).then(|| "PRI".to_string()),
                    name,
                    data_type,
                    is_nullable: nullable == "YES",
                    default_value,
                    extra: String::new(),
                },
            )
            .collect())
    }

    /// The table as the server itself describes it: exact types, every
    /// constraint, every index and every comment.
    ///
    /// Read from the system catalogue rather than `information_schema`, which
    /// cannot say what a column's type really is -- it reports `numeric` for a
    /// `numeric(32,9)`, splitting the precision into columns of its own -- and
    /// knows nothing of indexes. The catalogue's own functions print each
    /// definition the way the server would, so nothing here is reassembled by
    /// hand and nothing is guessed.
    async fn get_table_ddl(&self, schema: &str, table: &str) -> Result<String> {
        if self.server.takes_plain_statements() {
            return self.shown_ddl(schema, table).await;
        }
        if self.is_cockroach() {
            let Some((schema, table)) = self.stored_table_name(schema, table).await? else {
                anyhow::bail!("there is no table \"{schema}\".\"{table}\" in this database");
            };
            return self.cockroach_ddl(&schema, &table).await;
        }
        let Some(relation) = self.relation(schema, table).await? else {
            anyhow::bail!("there is no table \"{schema}\".\"{table}\" in this database");
        };
        if matches!(relation.kind.as_str(), "v" | "m") {
            return self.view_ddl(&relation).await;
        }
        let (schema, table) = (relation.schema.as_str(), relation.name.as_str());

        let columns = sqlx::query_as::<_, ColumnFacts>(
            "-- name: GetTableColumnsForDDL :many
             SELECT attribute.attname,
                    format_type(attribute.atttypid, attribute.atttypmod),
                    attribute.attnotnull,
                    pg_get_expr(fallback.adbin, fallback.adrelid),
                    col_description(attribute.attrelid, attribute.attnum)
             FROM pg_attribute attribute
             JOIN pg_class relation ON relation.oid = attribute.attrelid
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             LEFT JOIN pg_attrdef fallback
                    ON fallback.adrelid = attribute.attrelid
                   AND fallback.adnum = attribute.attnum
             WHERE space.nspname = $1
               AND relation.relname = $2
               AND attribute.attnum > 0
               AND NOT attribute.attisdropped
             ORDER BY attribute.attnum",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to read the table's columns")?;

        if self.server.is(DatabaseDriver::Greenplum)
            && let [external] = self
                .optional_rows(&family::external_table_query(relation.number))
                .await
                .as_slice()
        {
            return Ok(family::external_table_ddl(
                &column_lines(&columns).join(",\n"),
                &format!("{}.{}", quoted(schema), quoted(table)),
                external,
            ));
        }

        // Printed by the server, so a check expression or a foreign key reads
        // exactly as it would in a dump. Primary key first, then unique, then
        // foreign keys, then checks -- the order a reader expects.
        let constraints = sqlx::query_as::<_, (String, String, Option<String>)>(
            "-- name: GetTableConstraintsForDDL :many
             SELECT constraint_.conname, pg_get_constraintdef(constraint_.oid),
                    CASE WHEN constraint_.contype IN ('p', 'u')
                         THEN pg_get_indexdef(constraint_.conindid) END
             FROM pg_constraint constraint_
             JOIN pg_class relation ON relation.oid = constraint_.conrelid
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE space.nspname = $1 AND relation.relname = $2
             ORDER BY CASE constraint_.contype
                        WHEN 'p' THEN 0 WHEN 'u' THEN 1
                        WHEN 'f' THEN 2 ELSE 3
                      END,
                      constraint_.conname",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to read the table's constraints")?;
        let constraints: Vec<(String, String)> = constraints
            .into_iter()
            .map(|(name, definition, index)| {
                let with_order = index
                    .filter(|_| self.server.is(DatabaseDriver::YugabyteDb))
                    .and_then(|index| family::yugabyte_key(&definition, &index));
                (name, with_order.unwrap_or(definition))
            })
            .collect();

        // An index that exists only to enforce a constraint is left out: it is
        // already stated by the constraint above, and repeating it would read as
        // a second index that is not there.
        let indexes = sqlx::query_as::<_, (String,)>(
            "-- name: GetTableIndexesForDDL :many
             SELECT pg_get_indexdef(index_.indexrelid)
             FROM pg_index index_
             JOIN pg_class relation ON relation.oid = index_.indrelid
             JOIN pg_class index_relation ON index_relation.oid = index_.indexrelid
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE space.nspname = $1
               AND relation.relname = $2
               AND NOT EXISTS (
                     SELECT 1 FROM pg_constraint constraint_
                     WHERE constraint_.conindid = index_.indexrelid
                   )
             ORDER BY index_relation.relname",
        )
        .bind(schema)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to read the table's indexes")?;

        let table_comment = sqlx::query_as::<_, (Option<String>,)>(
            "-- name: GetTableCommentForDDL :one
             SELECT obj_description(relation.oid)
             FROM pg_class relation
             JOIN pg_namespace space ON space.oid = relation.relnamespace
             WHERE space.nspname = $1 AND relation.relname = $2",
        )
        .bind(schema)
        .bind(table)
        .fetch_optional(&self.pool)
        .await
        .context("Failed to read the table's comment")?
        .and_then(|(comment,)| comment);

        let mut ddl = render_table_ddl(
            schema,
            table,
            &columns,
            &constraints,
            &indexes,
            table_comment.as_deref(),
            &self.clauses_of(&relation).await,
        );
        if self.server.is(DatabaseDriver::TimescaleDb) {
            let hypertable = self.hypertable(schema, table).await;
            ddl.push_str(&family::hypertable_statements(schema, table, &hypertable));
        }
        Ok(ddl)
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        if self.server.is(DatabaseDriver::QuestDb) {
            anyhow::bail!("QuestDB has no schemas, so there is no statement that creates one");
        }
        // CockroachDB's `schemata` has no `schema_owner`, and that of the others has
        // only the schemas of the connected user.
        let query = if self.is_cockroach() || self.server.lists_relations() {
            "-- name: GetSchemaOwner :one
             SELECT owner.rolname
             FROM pg_catalog.pg_namespace space
             JOIN pg_catalog.pg_roles owner ON owner.oid = space.nspowner
             WHERE space.nspname = $1"
        } else {
            "-- name: GetSchemaOwner :one
             SELECT schema_owner FROM information_schema.schemata
             WHERE schema_name = $1"
        };
        let owner = if self.server.is(DatabaseDriver::Redshift) {
            let rows = self
                .text_rows(&format!(
                    "-- name: GetSchemaOwner :one
             SELECT owner.usename
             FROM pg_namespace space
             JOIN pg_user owner ON owner.usesysid = space.nspowner
             WHERE space.nspname = {}",
                    quoted_literal(database)
                ))
                .await
                .context("Failed to query schema metadata")?;
            rows.into_iter()
                .next()
                .map(|row| (row.into_iter().next().flatten(),))
        } else {
            sqlx::query_as::<_, (Option<String>,)>(query)
                .bind(database)
                .fetch_optional(&self.pool)
                .await
                .context("Failed to query schema metadata")?
        };

        let escaped = database.replace('"', "\"\"");
        match owner {
            Some((Some(owner),)) => Ok(format!(
                "CREATE SCHEMA \"{}\" AUTHORIZATION \"{}\";\n",
                escaped,
                owner.replace('"', "\"\"")
            )),
            _ => Ok(format!("CREATE SCHEMA \"{}\";\n", escaped)),
        }
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        stop_the_statement(
            self.server.driver,
            &self.connect_options,
            &self.statements,
            &running.tag,
            how,
        )
        .await
    }

    fn holds_transactions(&self) -> bool {
        self.server.has_transactions()
    }

    async fn begin_transaction(
        &self,
        schema: &str,
        abandoned_after: Option<Duration>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.server.has_transactions(),
            "{} has no transactions: every statement takes effect at once",
            self.server.driver
        );
        let mut held = self.held_transaction.lock().await;
        anyhow::ensure!(
            held.is_none(),
            "a transaction is already open on this connection"
        );
        let transaction = self
            .open_held_transaction(schema, abandoned_after, "BEGIN")
            .await?;
        self.record_transaction_opened_at(Some(Instant::now()));
        *held = Some(transaction);
        Ok(())
    }

    async fn commit_transaction(&self) -> Result<()> {
        let mut held = self.held_transaction.lock().await;
        let mut transaction = held
            .take()
            .context("no transaction is open on this connection")?;
        match run_command(self.server, &mut transaction.connection, "COMMIT").await {
            Ok(()) => {
                self.record_transaction_opened_at(None);
                Self::release(transaction).await
            }
            Err(error) => {
                // A commit can fail on its own merits -- a deferred
                // constraint, a serialization failure -- and PostgreSQL rolls
                // the transaction back when it does. Keeping it held anyway,
                // when the connection is still there, is the honest state to
                // be in: nothing here can tell the reader's transaction is
                // gone, and offering them a rollback that reports "nothing
                // open" would be worse than one that says so from the server.
                match Self::keep_if_alive(transaction).await {
                    Some(transaction) => *held = Some(transaction),
                    None => self.record_transaction_opened_at(None),
                }
                let error = anyhow::Error::new(error).context("Failed to commit the transaction");
                Err(explained_by(self.server, error))
            }
        }
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let mut held = self.held_transaction.lock().await;
        let Some(mut transaction) = held.take() else {
            return Ok(());
        };
        self.record_transaction_opened_at(None);
        let hung_up = run_command(self.server, &mut transaction.connection, "ROLLBACK")
            .await
            .is_err();
        // A failed `ROLLBACK` is not a failure to roll back. Hanging up makes
        // the server roll the transaction back and release its locks either
        // way, and the ordinary reason the statement fails is that the server
        // has already ended the session for us. What the failure does say is
        // that waiting for a polite shutdown handshake would wait on a socket
        // nobody is reading, so drop the connection instead of closing it.
        if hung_up {
            return Ok(());
        }
        Self::release(transaction).await
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        self.transaction_opened_at()
    }

    async fn execute_query(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        // The reader's own statements are the only ones routed to the held
        // connection. Every metadata and schema call in this file goes to the
        // pool instead, on purpose: browsing a schema must not become part of
        // the reader's transaction, where it would read under their snapshot
        // and hold its own locks until they were finished.
        let arrival = self.statements.arrive();
        let mut held = self.held_transaction.lock().await;
        let running = self.statements.start(arrival)?;
        let effect = self.effect_of(sql);
        let prefixed = self.tagged_statement(sql, running.tag());

        let Some(mut transaction) = held.take() else {
            if effect == TransactionEffect::Opens {
                let transaction = self
                    .open_held_transaction(schema, self.transaction_idle_limit, prefixed.as_str())
                    .await?;
                self.record_transaction_opened_at(Some(Instant::now()));
                *held = Some(transaction);
                return Ok(affected_result(0, Instant::now()));
            }
            return run_on_pool(self.server, &self.pool, schema, sql, prefixed.as_str())
                .await
                .map_err(|error| self.explained(&running, error));
        };

        let outcome = Self::run_held(
            self.server,
            &mut transaction,
            schema,
            sql,
            prefixed.as_str(),
        )
        .await;
        match outcome {
            Ok(result) => {
                if effect == TransactionEffect::Ends {
                    self.record_transaction_opened_at(None);
                    Self::release(transaction).await?;
                } else {
                    *held = Some(transaction);
                }
                Ok(result)
            }
            Err(error) => {
                match Self::keep_if_alive(transaction).await {
                    Some(transaction) => *held = Some(transaction),
                    None => self.record_transaction_opened_at(None),
                }
                Err(self.explained(&running, error))
            }
        }
    }

    async fn execute_read_only(&self, schema: &str, query: &str) -> Result<QueryResult> {
        crate::read_only::check_sql(query, crate::read_only::Language::Postgres)?;
        // A connection of its own: the pooled one may be inside the console's
        // open transaction or carry a `search_path` of theirs.
        let mut connection = sqlx::PgConnection::connect_with(&self.connect_options)
            .await
            .context("Failed to open a read-only connection")?;
        let has_transactions = self.server.has_transactions();
        let mut statements = Vec::new();
        // Redshift knows a read-only transaction and not a read-only session.
        if has_transactions && !self.server.is(DatabaseDriver::Redshift) {
            statements.push("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY".to_string());
        }
        if has_transactions {
            statements.push("BEGIN READ ONLY".to_string());
        }
        if has_transactions && !schema.is_empty() {
            statements.push(search_path_on(self.server, schema).replacen("SET ", "SET LOCAL ", 1));
        }
        for statement in &statements {
            sqlx::raw_sql(AssertSqlSafe(statement.as_str()))
                .execute(&mut connection)
                .await
                .with_context(|| format!("Failed to run `{statement}`"))?;
        }
        let start = Instant::now();
        let answer = collect_rows(
            &mut connection,
            prefixed_statement(query, None).as_str(),
            WhenEmpty::of(self.server, has_transactions),
        )
        .await
        .map(|(columns, rows)| rows_result(columns, rows, start));
        if has_transactions
            && let Err(error) = sqlx::raw_sql(AssertSqlSafe("ROLLBACK"))
                .execute(&mut connection)
                .await
        {
            log::warn!("rolling back a read-only query: {error:#}");
        }
        if let Err(error) = connection.close().await {
            log::warn!("closing a read-only connection: {error:#}");
        }
        answer
    }

    async fn execute_guarded(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        self.check_reads_only(sql)?;
        let arrival = self.statements.arrive();
        let _held = self.nothing_held().await?;
        let running = self.statements.start(arrival)?;
        let prefixed = self.tagged_statement(sql, running.tag());
        let answer = async {
            let mut connection = self
                .pool
                .acquire()
                .await
                .context("Failed to take a connection for the query")?;
            let start = Instant::now();
            if !self.server.has_transactions() {
                let when_empty = WhenEmpty::of(self.server, false);
                let (columns, rows) =
                    collect_rows(&mut connection, prefixed.as_str(), when_empty).await?;
                return anyhow::Ok(rows_result(columns, rows, start));
            }
            let mut transaction = begin_read_only(self.server, &mut connection, schema).await?;
            let start = Instant::now();
            let when_empty = WhenEmpty::of(self.server, true);
            let (columns, rows) =
                collect_rows(&mut transaction, prefixed.as_str(), when_empty).await?;
            anyhow::Ok(rows_result(columns, rows, start))
        }
        .await;
        answer.map_err(|error| self.explained(&running, error))
    }

    async fn execute_guarded_streaming(
        &self,
        schema: &str,
        sql: &str,
        sink: &mut dyn crate::provider::RowSink,
    ) -> Result<u64> {
        self.check_reads_only(sql)?;
        let arrival = self.statements.arrive();
        let _held = self.nothing_held().await?;
        let running = self.statements.start(arrival)?;
        let prefixed = self.tagged_statement(sql, running.tag());
        let answer = async {
            let mut connection = self
                .pool
                .acquire()
                .await
                .context("Failed to take a connection for the export")?;
            if !self.server.has_transactions() {
                let when_empty = WhenEmpty::of(self.server, false);
                return stream_rows(&mut connection, prefixed.as_str(), when_empty, sink).await;
            }
            let mut transaction = begin_read_only(self.server, &mut connection, schema).await?;
            let when_empty = WhenEmpty::of(self.server, true);
            stream_rows(&mut transaction, prefixed.as_str(), when_empty, sink).await
        }
        .await;
        answer.map_err(|error| self.explained(&running, error))
    }

    async fn execute_query_streaming(
        &self,
        schema: &str,
        sql: &str,
        sink: &mut dyn crate::provider::RowSink,
    ) -> Result<u64> {
        // Routed exactly as `execute_query` is, and for the same reason: an
        // export the reader asked for inside their transaction has to see the
        // rows their transaction sees, not the rows everyone else does.
        let arrival = self.statements.arrive();
        let mut held = self.held_transaction.lock().await;
        let running = self.statements.start(arrival)?;
        let effect = self.effect_of(sql);
        let prefixed = self.tagged_statement(sql, running.tag());

        let Some(mut transaction) = held.take() else {
            if effect == TransactionEffect::Opens {
                let transaction = self
                    .open_held_transaction(schema, self.transaction_idle_limit, prefixed.as_str())
                    .await?;
                self.record_transaction_opened_at(Some(Instant::now()));
                *held = Some(transaction);
                sink.write_columns(&[])?;
                return Ok(0);
            }
            set_search_path(self.server, &self.pool, schema).await?;
            if !reads(self.server, sql) {
                execute_statement(self.server, &self.pool, prefixed.as_str())
                    .await
                    .map_err(|error| self.explained(&running, error))?;
                return Ok(0);
            }
            let mut connection = self
                .pool
                .acquire()
                .await
                .context("Failed to take a connection for the export")?;
            let when_empty = WhenEmpty::of(self.server, false);
            return stream_rows(&mut connection, prefixed.as_str(), when_empty, sink)
                .await
                .map_err(|error| self.explained(&running, error));
        };

        let outcome = async {
            Self::point_at_schema(self.server, &mut transaction, schema).await?;
            if !reads(self.server, sql) {
                let connection = &mut transaction.connection;
                execute_statement(self.server, connection, prefixed.as_str()).await?;
                return Ok(0);
            }
            let when_empty = WhenEmpty::of(self.server, true);
            stream_rows(
                &mut transaction.connection,
                prefixed.as_str(),
                when_empty,
                sink,
            )
            .await
        }
        .await;

        match outcome {
            Ok(row_count) => {
                if effect == TransactionEffect::Ends {
                    self.record_transaction_opened_at(None);
                    Self::release(transaction).await?;
                } else {
                    *held = Some(transaction);
                }
                Ok(row_count)
            }
            Err(error) => {
                match Self::keep_if_alive(transaction).await {
                    Some(transaction) => *held = Some(transaction),
                    None => self.record_transaction_opened_at(None),
                }
                Err(self.explained(&running, error))
            }
        }
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        if self.is_cockroach() {
            return self.cockroach_indexes(database, table).await;
        }
        if self.server.is(DatabaseDriver::QuestDb) {
            // An index there belongs to its column and has no name of its own.
            let columns = self.describe_table(database, table).await?;
            return Ok(columns
                .into_iter()
                .filter(|column| column.extra.contains("indexed"))
                .map(|column| IndexInfo {
                    name: column.name.clone(),
                    columns: vec![column.name],
                    unique: false,
                    index_type: "symbol".to_string(),
                })
                .collect());
        }
        // It has none: `SHOW TABLE` says the sort key, which stands in for them.
        if self.server.is(DatabaseDriver::Redshift) {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (String, String, bool, String)>(
            "-- name: ListIndexes :many
             SELECT i.relname, ARRAY_TO_STRING(ARRAY_AGG(a.attname ORDER BY x.ord), ','), ix.indisunique, am.amname
             FROM pg_index ix
             JOIN pg_class i ON i.oid = ix.indexrelid
             JOIN pg_class t ON t.oid = ix.indrelid
             JOIN pg_namespace n ON n.oid = t.relnamespace
             JOIN LATERAL UNNEST(ix.indkey) WITH ORDINALITY AS x(attnum, ord) ON TRUE
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = x.attnum
             JOIN pg_am am ON am.oid = i.relam
             WHERE n.nspname = $1 AND t.relname = $2
             GROUP BY i.relname, ix.indisunique, am.amname
             ORDER BY i.relname",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list indexes")?;

        Ok(rows
            .into_iter()
            .map(|(name, cols_csv, unique, index_type)| IndexInfo {
                name,
                columns: cols_csv.split(',').map(|s| s.to_string()).collect(),
                unique,
                index_type,
            })
            .collect())
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        if self.server.is(DatabaseDriver::QuestDb) {
            return Ok(Vec::new());
        }
        if self.server.is(DatabaseDriver::Redshift) {
            let query = family::redshift_constraints_query("FOREIGN", database, table);
            let rows = self
                .text_rows(&query)
                .await
                .context("Failed to list foreign keys")?;
            return Ok(rows
                .iter()
                .filter_map(family::redshift_foreign_key)
                .collect());
        }
        let rows = sqlx::query_as::<_, (String, String, String, String)>(
            "-- name: ListForeignKeys :many
             SELECT tc.constraint_name, kcu.column_name, ccu.table_name, ccu.column_name
             FROM information_schema.table_constraints tc
             JOIN information_schema.key_column_usage kcu
               ON kcu.constraint_schema = tc.constraint_schema
              AND kcu.constraint_name = tc.constraint_name
             JOIN information_schema.constraint_column_usage ccu
               ON ccu.constraint_schema = tc.constraint_schema
              AND ccu.constraint_name = tc.constraint_name
             WHERE tc.constraint_type = 'FOREIGN KEY'
               AND tc.table_schema = $1 AND tc.table_name = $2
             ORDER BY tc.constraint_name, kcu.ordinal_position",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list foreign keys")?;

        Ok(rows
            .into_iter()
            .map(|(name, from_column, to_table, to_column)| FkInfo {
                name,
                from_column,
                to_table,
                to_column,
            })
            .collect())
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let Some(query) = family::keys_between_tables_query(self.server, database) else {
            return Ok(Vec::new());
        };
        let rows = self
            .text_rows(&query)
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(family::keys_between_tables(self.server, &rows))
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        // Neither has any.
        if self.server.takes_plain_statements() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (String, String)>(
            "-- name: ListCheckConstraints :many
             SELECT tc.constraint_name, cc.check_clause
             FROM information_schema.table_constraints tc
             JOIN information_schema.check_constraints cc
               ON cc.constraint_schema = tc.constraint_schema
              AND cc.constraint_name = tc.constraint_name
             WHERE tc.constraint_type = 'CHECK'
               AND tc.table_schema = $1 AND tc.table_name = $2
             ORDER BY tc.constraint_name",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list check constraints")?;

        Ok(rows
            .into_iter()
            .map(|(name, expression)| CheckConstraintInfo { name, expression })
            .collect())
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        if self.server.is(DatabaseDriver::QuestDb) {
            return Ok(Vec::new());
        }
        if let Some(query) = family::procedures_query(self.server, database) {
            let rows = self
                .text_rows(&query)
                .await
                .context("Failed to list procedures")?;
            return Ok(rows.into_iter().filter_map(family::procedure).collect());
        }
        let rows = sqlx::query_as::<_, (String, String, Option<String>)>(
            "-- name: ListProcedures :many
             SELECT p.proname, p.prokind::text, pg_get_functiondef(p.oid)
             FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = $1 AND p.prokind IN ('f', 'p')
             ORDER BY p.prokind, p.proname",
        )
        .bind(database)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list procedures")?;

        Ok(rows
            .into_iter()
            .map(|(name, prokind, definition)| ProcedureInfo {
                name,
                kind: if prokind == "f" {
                    ProcedureKind::Function
                } else {
                    ProcedureKind::Procedure
                },
                definition,
            })
            .collect())
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        if self.is_cockroach() {
            return self.cockroach_triggers(database, table).await;
        }
        // Neither has any.
        if self.server.takes_plain_statements() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (String, String, String, String, String)>(
            "-- name: ListTriggers :many
             SELECT t.tgname,
               CASE WHEN t.tgtype & 4 <> 0 THEN 'INSERT' WHEN t.tgtype & 8 <> 0 THEN 'DELETE' ELSE 'UPDATE' END,
               CASE WHEN t.tgtype & 2 <> 0 THEN 'BEFORE' WHEN t.tgtype & 64 <> 0 THEN 'INSTEAD OF' ELSE 'AFTER' END,
               c.relname, pg_get_triggerdef(t.oid)
             FROM pg_trigger t
             JOIN pg_class c ON c.oid = t.tgrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND c.relname = $2 AND NOT t.tgisinternal
             ORDER BY t.tgname",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list triggers")?;

        Ok(rows
            .into_iter()
            .map(
                |(name, event, timing, table_name, definition)| TriggerInfo {
                    name,
                    event,
                    timing,
                    table_name,
                    definition: Some(definition),
                },
            )
            .collect())
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        // Neither has any.
        if self.server.takes_plain_statements() {
            return Ok(Vec::new());
        }
        if !self.server.has_sequence_view() {
            return self.sequences_of_an_old_catalog(database).await;
        }
        let rows = sqlx::query_as::<_, (String, Option<i64>, Option<i64>)>(
            "-- name: ListSequences :many
             SELECT sequencename, last_value, increment_by
             FROM pg_sequences
             WHERE schemaname = $1
             ORDER BY sequencename",
        )
        .bind(database)
        .fetch_all(&self.pool)
        .await
        .context("Failed to list sequences")?;

        Ok(rows
            .into_iter()
            .map(|(name, current_value, increment)| SequenceInfo {
                name,
                current_value,
                increment,
            })
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        if self.server.takes_plain_statements() {
            let is_redshift = self.server.is(DatabaseDriver::Redshift);
            let rows = if is_redshift {
                self.text_rows("SELECT usename FROM pg_user ORDER BY usename")
                    .await
                    .context("Failed to list users")?
            } else {
                self.text_rows("SHOW USERS")
                    .await
                    .context("Only QuestDB Enterprise has a list of users")?
            };
            return Ok(rows
                .into_iter()
                .filter_map(|row| row.into_iter().next().flatten())
                .map(|name| UserInfo {
                    name,
                    host: String::new(),
                    grants: Vec::new(),
                })
                .collect());
        }
        let rows = sqlx::query_as::<_, (String,)>(
            "-- name: ListUsers :many
             SELECT usename FROM pg_user ORDER BY usename",
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to list users")?;

        Ok(rows
            .into_iter()
            .map(|(name,)| UserInfo {
                name,
                host: String::new(),
                grants: Vec::new(),
            })
            .collect())
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let sql = format!(
            "-- name: TruncateTable :exec\nTRUNCATE TABLE {}",
            self.qualified(database, table)
        );
        execute_statement(self.server, &self.pool, &sql)
            .await
            .context("Failed to truncate table")?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let sql = format!(
            "-- name: DropTable :exec\nDROP TABLE {}",
            self.qualified(database, table)
        );
        execute_statement(self.server, &self.pool, &sql)
            .await
            .context("Failed to drop table")?;
        Ok(())
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let sql = if self.server.is(DatabaseDriver::QuestDb) {
            format!(
                "-- name: RenameTable :exec\nRENAME TABLE {} TO {}",
                quoted(old_name),
                quoted(new_name)
            )
        } else {
            rename_table_sql(database, old_name, new_name)
        };
        execute_statement(self.server, &self.pool, &sql)
            .await
            .context("Failed to rename table")?;
        Ok(())
    }
}

fn rename_table_sql(database: &str, old_name: &str, new_name: &str) -> String {
    format!(
        "-- name: RenameTable :exec\nALTER TABLE \"{}\".\"{}\" RENAME TO \"{}\"",
        database.replace('"', "\"\""),
        old_name.replace('"', "\"\""),
        new_name.replace('"', "\"\""),
    )
}

#[cfg(test)]
mod cockroach_tests {
    use super::*;

    #[test]
    fn the_tag_goes_where_cockroach_shows_it() {
        for (sql, expected) in [
            ("SELECT 1", "SELECT /* t-1 */ 1"),
            ("SELECT*FROM t", "SELECT /* t-1 */*FROM t"),
            (
                "-- note\n /* more */ (SELECT 1)",
                "-- note\n /* more */ (SELECT /* t-1 */ 1)",
            ),
            (
                "WITH x AS (SELECT 1) SELECT * FROM x",
                "WITH /* t-1 */ x AS (SELECT 1) SELECT * FROM x",
            ),
            ("COMMIT", "COMMIT /* t-1 */"),
            ("fx_2 LATEST ON ts", "fx_2 /* t-1 */ LATEST ON ts"),
        ] {
            assert_eq!(
                tagged_after_the_first_word(sql, "t-1").as_deref(),
                Some(expected)
            );
        }
        for sql in ["", "/* open", "-- only a note", "\"x\""] {
            assert_eq!(tagged_after_the_first_word(sql, "t-1"), None, "{sql}");
        }
    }

    #[test]
    fn a_statement_is_stopped_by_its_own_id_and_a_session_by_its_own() {
        assert_eq!(
            cockroach_stop_statement("17a", "18b", Interrupt::Statement),
            "CANCEL QUERY IF EXISTS '17a'"
        );
        assert_eq!(
            cockroach_stop_statement("17a", "18b", Interrupt::Session),
            "CANCEL SESSION IF EXISTS '18b'"
        );
    }

    #[test]
    fn the_definition_is_asked_for_by_a_quoted_name() {
        assert_eq!(
            cockroach_ddl_query("public", "we\"ird"),
            "-- name: GetTableDDL :one
             SELECT create_statement FROM [SHOW CREATE \"public\".\"we\"\"ird\"]"
        );
    }

    #[test]
    fn index_columns_are_gathered_in_their_order() {
        let row = |index: &str, column: &str, non_unique: &str| {
            (
                index.to_string(),
                column.to_string(),
                non_unique.to_string(),
            )
        };
        let indexes = indexes_from_their_columns(vec![
            row("by_name", "last", "YES"),
            row("by_name", "first", "YES"),
            row("users_pkey", "id", "NO"),
        ]);
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].columns, ["last", "first"]);
        assert!(!indexes[0].unique);
        assert_eq!(indexes[1].columns, ["id"]);
        assert!(indexes[1].unique);
    }

    #[test]
    fn a_trigger_says_when_it_fires() {
        assert_eq!(
            trigger_timing_and_event(
                "CREATE TRIGGER log BEFORE INSERT OR UPDATE ON shop.public.users FOR EACH ROW EXECUTE FUNCTION f()"
            ),
            ("BEFORE".to_string(), "INSERT OR UPDATE".to_string())
        );
        assert_eq!(
            trigger_timing_and_event("CREATE TRIGGER log"),
            (String::new(), String::new())
        );
    }
}

#[cfg(test)]
mod explained_error_tests {
    use super::*;
    use crate::interrupt::is_interruption;

    #[derive(Debug)]
    struct FromServer {
        message: &'static str,
        code: &'static str,
    }

    impl std::fmt::Display for FromServer {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.message)
        }
    }

    impl std::error::Error for FromServer {}

    impl sqlx::error::DatabaseError for FromServer {
        fn message(&self) -> &str {
            self.message
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.code.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    fn explained(
        driver: DatabaseDriver,
        message: &'static str,
        code: &'static str,
    ) -> anyhow::Error {
        let error = sqlx::Error::Database(Box::new(FromServer { message, code }));
        let error = anyhow::Error::new(error).context("Query execution failed");
        explained_by(Server::assumed(driver), error)
    }

    #[test]
    fn a_stopped_query_of_questdb_is_known_by_its_words() {
        let words = "[32] cancelled by user";
        assert!(is_interruption(&explained(
            DatabaseDriver::QuestDb,
            words,
            "00000"
        )));
        assert!(!is_interruption(&explained(
            DatabaseDriver::PostgreSQL,
            words,
            "00000"
        )));
        let other = explained(DatabaseDriver::QuestDb, "table does not exist", "00000");
        assert!(!is_interruption(&other));
        assert_eq!(other.to_string(), "Query execution failed");
    }

    #[test]
    fn a_conflict_of_transactions_says_to_run_them_again() {
        let error = explained(DatabaseDriver::YugabyteDb, "Restart read required", "40001");
        let shown = error.to_string();
        assert!(shown.starts_with("Restart read required"), "{shown}");
        assert!(shown.contains("run again from its start"), "{shown}");
    }
}

#[cfg(test)]
mod rename_table_tests {
    use super::*;

    #[test]
    fn rename_table_sql_qualifies_the_schema_and_keeps_the_new_name_unqualified() {
        assert_eq!(
            rename_table_sql("public", "users", "customers"),
            "-- name: RenameTable :exec\nALTER TABLE \"public\".\"users\" RENAME TO \"customers\""
        );
    }

    #[test]
    fn rename_table_sql_escapes_embedded_double_quotes() {
        assert_eq!(
            rename_table_sql("pu\"blic", "us\"ers", "cust\"omers"),
            "-- name: RenameTable :exec\nALTER TABLE \"pu\"\"blic\".\"us\"\"ers\" RENAME TO \"cust\"\"omers\""
        );
    }
}

#[cfg(test)]
mod transaction_statement_tests {
    use super::*;

    #[test]
    fn classifies_every_statement_a_reader_can_type() {
        let cases: &[(&str, TransactionEffect)] = &[
            ("BEGIN", TransactionEffect::Opens),
            ("begin", TransactionEffect::Opens),
            ("  BeGiN ;  ", TransactionEffect::Opens),
            ("BEGIN;", TransactionEffect::Opens),
            ("BEGIN WORK", TransactionEffect::Opens),
            ("BEGIN TRANSACTION", TransactionEffect::Opens),
            (
                "begin transaction isolation level serializable",
                TransactionEffect::Opens,
            ),
            ("START TRANSACTION", TransactionEffect::Opens),
            ("start\ttransaction ;", TransactionEffect::Opens),
            ("COMMIT", TransactionEffect::Ends),
            ("commit;", TransactionEffect::Ends),
            ("Commit Work", TransactionEffect::Ends),
            ("END", TransactionEffect::Ends),
            ("end transaction", TransactionEffect::Ends),
            ("ROLLBACK", TransactionEffect::Ends),
            ("  rollback ; ", TransactionEffect::Ends),
            ("ROLLBACK TRANSACTION", TransactionEffect::Ends),
            ("ABORT", TransactionEffect::Ends),
            ("PREPARE TRANSACTION 'gid'", TransactionEffect::Ends),
            // Reads like a rollback and ends nothing: it undoes back to a
            // point and leaves the transaction open, still holding its locks.
            ("ROLLBACK TO SAVEPOINT a", TransactionEffect::Neither),
            ("rollback to savepoint a;", TransactionEffect::Neither),
            ("ROLLBACK TO a", TransactionEffect::Neither),
            ("SAVEPOINT a", TransactionEffect::Neither),
            ("savepoint a;", TransactionEffect::Neither),
            ("RELEASE SAVEPOINT a", TransactionEffect::Neither),
            ("RELEASE a", TransactionEffect::Neither),
            // These name someone else's prepared transaction and cannot even
            // run inside a transaction block.
            ("COMMIT PREPARED 'gid'", TransactionEffect::Neither),
            ("rollback prepared 'gid'", TransactionEffect::Neither),
            ("SELECT 1", TransactionEffect::Neither),
            ("UPDATE t SET a = 1", TransactionEffect::Neither),
            ("", TransactionEffect::Neither),
            ("   ", TransactionEffect::Neither),
            (";", TransactionEffect::Neither),
        ];
        for (sql, expected) in cases {
            assert_eq!(transaction_effect(sql), *expected, "misclassified {sql:?}");
        }
    }

    #[test]
    fn classifies_a_statement_behind_the_application_name_comment() {
        let commit = prefixed_statement("commit;", None);
        assert_eq!(transaction_effect(&commit), TransactionEffect::Ends);
        let begin = prefixed_statement("  BEGIN  ", None);
        assert_eq!(transaction_effect(&begin), TransactionEffect::Opens);
        let savepoint = prefixed_statement("ROLLBACK TO SAVEPOINT a", None);
        assert_eq!(transaction_effect(&savepoint), TransactionEffect::Neither);
    }

    #[test]
    fn an_unterminated_comment_hides_the_whole_statement() {
        assert_eq!(
            transaction_effect("/* never closed COMMIT"),
            TransactionEffect::Neither
        );
    }

    #[test]
    fn the_idle_guard_is_written_in_milliseconds_at_session_scope() {
        assert_eq!(
            idle_in_transaction_timeout_statement(Duration::from_secs(90)),
            "SET SESSION idle_in_transaction_session_timeout = 90000"
        );
    }

    #[test]
    fn a_patience_that_would_round_to_zero_still_guards() {
        // Zero means "never give up" to the server, which is the opposite of
        // what asking for a very short patience says.
        assert_eq!(
            idle_in_transaction_timeout_statement(Duration::ZERO),
            "SET SESSION idle_in_transaction_session_timeout = 1"
        );
        assert_eq!(
            idle_in_transaction_timeout_statement(Duration::from_nanos(1)),
            "SET SESSION idle_in_transaction_session_timeout = 1"
        );
    }

    #[test]
    fn a_patience_beyond_the_parameter_is_capped_to_what_it_holds() {
        assert_eq!(
            idle_in_transaction_timeout_statement(Duration::from_secs(60 * 60 * 24 * 365)),
            format!(
                "SET SESSION idle_in_transaction_session_timeout = {}",
                i32::MAX
            )
        );
    }

    #[test]
    fn read_queries_are_told_apart_from_statements() {
        for sql in [
            "SELECT 1",
            "  select 1",
            "with x as (select 1) select * from x",
            "EXPLAIN SELECT 1",
            "TABLE users",
            "SHOW search_path",
            "-- a note\nSELECT 1",
            "/* a note */ SELECT 1",
        ] {
            assert!(is_read_query(sql), "{sql:?} should be read as a query");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "COMMIT",
            "BEGIN",
            "CREATE TABLE t (a int)",
            "",
        ] {
            assert!(!is_read_query(sql), "{sql:?} should not be read as a query");
        }
    }

    #[test]
    fn a_query_of_any_schema_finds_the_functions_of_timescaledb() {
        let on = |driver, schema| search_path_on(Server::assumed(driver), schema);
        assert_eq!(
            on(DatabaseDriver::TimescaleDb, "sales"),
            "SET search_path = \"sales\", public"
        );
        assert_eq!(
            on(DatabaseDriver::TimescaleDb, "public"),
            "SET search_path = \"public\""
        );
        assert_eq!(
            on(DatabaseDriver::PostgreSQL, "sales"),
            "SET search_path = \"sales\""
        );
    }

    #[test]
    fn only_redshift_is_not_asked_to_prepare_a_result_without_rows() {
        let of = |driver, held| WhenEmpty::of(Server::assumed(driver), held);
        assert_eq!(
            of(DatabaseDriver::Redshift, false),
            WhenEmpty::JoinToNothing
        );
        assert_eq!(of(DatabaseDriver::Redshift, true), WhenEmpty::LeaveUnnamed);
        assert_eq!(of(DatabaseDriver::QuestDb, false), WhenEmpty::Prepare);
        assert_eq!(of(DatabaseDriver::PostgreSQL, true), WhenEmpty::Prepare);
    }

    #[test]
    fn a_schema_holding_a_quote_cannot_end_the_quoting_early() {
        assert_eq!(
            search_path_statement("pu\"blic"),
            "SET search_path = \"pu\"\"blic\""
        );
    }
}

/// Integration tests against a real Postgres server.
///
#[cfg(test)]
mod connect_options_tests {
    use super::postgres_connect_options;
    use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
    use sqlx::postgres::PgSslMode;

    fn base_config() -> ConnectionConfig {
        ConnectionConfig {
            driver: DatabaseDriver::PostgreSQL,
            host: "db.example.com".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: "secret".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn ssl_mode_disabled_by_default() {
        let opts = postgres_connect_options(&base_config());
        assert!(matches!(opts.get_ssl_mode(), PgSslMode::Disable));
    }

    #[test]
    fn ssl_mode_require_maps_to_require() {
        let mut config = base_config();
        config.ssl_mode = SslMode::Require;
        let opts = postgres_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), PgSslMode::Require));
    }

    #[test]
    fn ssl_mode_verify_ca_maps_to_verify_ca() {
        let mut config = base_config();
        config.ssl_mode = SslMode::VerifyCa;
        config.ssl_ca_path = Some("/tmp/ca.pem".to_string());
        let opts = postgres_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), PgSslMode::VerifyCa));
    }

    #[test]
    fn a_connection_that_names_no_database_goes_to_the_one_of_its_server() {
        for (driver, database) in [
            (DatabaseDriver::PostgreSQL, "postgres"),
            (DatabaseDriver::TimescaleDb, "postgres"),
            (DatabaseDriver::Greenplum, "postgres"),
            (DatabaseDriver::YugabyteDb, "yugabyte"),
            (DatabaseDriver::QuestDb, "qdb"),
            (DatabaseDriver::Redshift, "dev"),
        ] {
            let mut config = base_config();
            config.driver = driver;
            let options = postgres_connect_options(&config);
            assert_eq!(options.get_database(), Some(database), "{driver}");
        }
    }

    #[test]
    fn ssl_mode_verify_full_maps_to_verify_full() {
        let mut config = base_config();
        config.ssl_mode = SslMode::VerifyFull;
        let opts = postgres_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), PgSslMode::VerifyFull));
    }
}

#[cfg(test)]
mod ddl_rendering_tests {
    use super::render_table_ddl;

    fn column(
        name: &str,
        kind: &str,
        not_null: bool,
        default: Option<&str>,
        comment: Option<&str>,
    ) -> (String, String, bool, Option<String>, Option<String>) {
        (
            name.to_string(),
            kind.to_string(),
            not_null,
            default.map(str::to_string),
            comment.map(str::to_string),
        )
    }

    #[test]
    fn a_column_keeps_the_precision_its_type_was_declared_with() {
        let ddl = render_table_ddl(
            "public",
            "prices",
            &[column("amount", "numeric(32,9)", false, None, None)],
            &[],
            &[],
            None,
            &[],
        );
        assert!(
            ddl.contains("\"amount\" numeric(32,9)"),
            "a type without its precision is a different type: {ddl}"
        );
    }

    #[test]
    fn constraints_and_indexes_both_appear_and_each_in_its_place() {
        let ddl = render_table_ddl(
            "public",
            "prices",
            &[column("id", "integer", true, None, None)],
            &[("pk_prices".to_string(), "PRIMARY KEY (id)".to_string())],
            &[("CREATE INDEX idx_prices_id ON public.prices USING btree (id)".to_string(),)],
            None,
            &[],
        );
        let statement_ends = ddl.find(");").expect("the table statement is closed");
        let constraint = ddl.find("CONSTRAINT").expect("the constraint is stated");
        let index = ddl.find("CREATE INDEX").expect("the index is stated");
        assert!(
            constraint < statement_ends,
            "a constraint belongs inside the table statement: {ddl}"
        );
        assert!(
            index > statement_ends,
            "an index is its own statement, after the table: {ddl}"
        );
    }

    #[test]
    fn comments_are_written_as_their_own_statements_and_quoted() {
        let ddl = render_table_ddl(
            "public",
            "prices",
            &[column("id", "integer", true, None, Some("what it's for"))],
            &[],
            &[],
            Some("a table"),
            &[],
        );
        assert!(ddl.contains("COMMENT ON TABLE \"public\".\"prices\" IS 'a table';"));
        assert!(
            ddl.contains("IS 'what it''s for';"),
            "an apostrophe has to be doubled or the statement ends early: {ddl}"
        );
    }

    #[test]
    fn a_table_with_nothing_extra_still_reads_as_one_statement() {
        let ddl = render_table_ddl(
            "public",
            "plain",
            &[column("id", "integer", false, None, None)],
            &[],
            &[],
            None,
            &[],
        );
        assert_eq!(
            ddl,
            "CREATE TABLE \"public\".\"plain\" (\n  \"id\" integer\n);\n"
        );
    }

    #[test]
    fn what_a_table_is_spread_by_stands_before_the_end_of_its_statement() {
        let ddl = render_table_ddl(
            "public",
            "orders",
            &[column("id", "integer", false, None, None)],
            &[],
            &[],
            None,
            &["DISTRIBUTED BY (id)".to_string()],
        );
        assert_eq!(
            ddl,
            "CREATE TABLE \"public\".\"orders\" (\n  \"id\" integer\n)\nDISTRIBUTED BY (id);\n"
        );
    }

    #[test]
    fn a_name_holding_a_quote_cannot_end_its_own_quoting() {
        let ddl = render_table_ddl(
            "public",
            "od\"d",
            &[column("id", "integer", false, None, None)],
            &[],
            &[],
            None,
            &[],
        );
        assert!(
            ddl.contains("\"od\"\"d\""),
            "the quote in the name has to be doubled: {ddl}"
        );
    }
}

/// Set POSTGRES_TEST_URL=postgres://user:password@host:port/dbname before
/// running, then use `cargo test -p db_client -- --include-ignored` to
/// execute. Mirrors the MySQL provider's integration_tests convention.
#[cfg(test)]
mod integration_tests {
    use super::PostgresProvider;
    use crate::interrupt::{Interrupt, Interrupted, is_interruption};
    use crate::provider::DbProvider;
    use crate::schema::ProcedureKind;
    use crate::{ConnectionConfig, DatabaseDriver};
    use std::time::Duration;
    use uuid::Uuid;

    fn test_config_from_env() -> Option<ConnectionConfig> {
        let url = std::env::var("POSTGRES_TEST_URL").ok()?;
        let (driver, url) = match url.strip_prefix("cockroachdb://") {
            Some(url) => (DatabaseDriver::CockroachDb, url),
            None => (DatabaseDriver::PostgreSQL, url.strip_prefix("postgres://")?),
        };
        let (userinfo, hostpart) = url.split_once('@')?;
        let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, database) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port_str) = hostport.split_once(':').unwrap_or((hostport, "5432"));
        let port: u16 = port_str.parse().unwrap_or(5432);

        Some(ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            driver,
            host: host.to_string(),
            port,
            username: username.to_string(),
            password: password.to_string(),
            database: if database.is_empty() {
                None
            } else {
                Some(database.to_string())
            },
            auto_connect: false,
            ..ConnectionConfig::default()
        })
    }

    // Gates the "NULL decodes as 0" hypothesis from the grid UX audit for
    // Postgres specifically -- SQLite's manifest typing made the hypothesis
    // true there, but Postgres's strongly-typed driver may already behave
    // correctly; this test must not be skipped in favor of assuming so.
    #[tokio::test]
    #[ignore]
    async fn test_null_cells_decode_as_none() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query(
                "public",
                "SELECT NULL::text AS text_col, NULL::bigint AS int_col",
            )
            .await
            .expect("Failed to execute query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0][0], None,
            "a NULL text column must decode to None, not Some(\"0\")/Some(\"\")"
        );
        assert_eq!(
            result.rows[0][1], None,
            "a NULL integer column must decode to None, not Some(\"0\")"
        );
    }

    /// What the grid shows has to be what `psql` shows. Every expected string
    /// here was taken from that client, run against the same values.
    #[tokio::test]
    #[ignore]
    async fn test_cells_read_the_way_the_psql_client_prints_them() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        // It has neither `money` nor PostgreSQL's spelling of an interval.
        if config.driver == DatabaseDriver::CockroachDb {
            return;
        }
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        let result = provider
            .execute_query(
                "public",
                "SELECT '\\xd41d8cd98f00b204e9800998ecf8427e'::bytea AS a_bytea, \
                        '0b4bd6cb-2b8f-4b0a-9d4c-6d5f1a2b3c4d'::uuid AS an_id, \
                        true AS yes, false AS no, \
                        12345678901234.567890::numeric(20,6) AS exact, \
                        1e30::double precision AS large, \
                        '2026-08-02'::date AS a_day, \
                        '16:28:50'::time AS an_hour, \
                        '2026-08-02 16:28:50'::timestamp AS a_moment, \
                        '2026-08-02 16:28:50+00'::timestamptz AS a_moment_somewhere, \
                        '1 day 2 hours'::interval AS a_span, \
                        '{\"a\": 1}'::jsonb AS a_document, \
                        ARRAY[1,2,3] AS numbers, \
                        ARRAY['x','has space'] AS words, \
                        '192.168.0.1'::inet AS an_address, \
                        1234.56::money AS an_amount, \
                        NULL::text AS nothing",
            )
            .await
            .expect("Failed to execute query");

        let rendered: Vec<String> = result.rows[0]
            .iter()
            .map(|cell| cell.clone().unwrap_or_else(|| "<absent>".to_string()))
            .collect();

        assert_eq!(
            rendered,
            vec![
                "\\xd41d8cd98f00b204e9800998ecf8427e".to_string(),
                "0b4bd6cb-2b8f-4b0a-9d4c-6d5f1a2b3c4d".to_string(),
                "t".to_string(),
                "f".to_string(),
                "12345678901234.567890".to_string(),
                "1e+30".to_string(),
                "2026-08-02".to_string(),
                "16:28:50".to_string(),
                "2026-08-02 16:28:50".to_string(),
                "2026-08-02 16:28:50+00".to_string(),
                "1 day 02:00:00".to_string(),
                "{\"a\": 1}".to_string(),
                "{1,2,3}".to_string(),
                "{x,\"has space\"}".to_string(),
                "192.168.0.1".to_string(),
                "$1,234.56".to_string(),
                // Only a real absence reads as absent: everything above has to
                // arrive as text, not fall through to nothing.
                "<absent>".to_string(),
            ],
            "every value reads the way the psql client prints it"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");
        provider.ping().await.expect("Ping failed");
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_databases_finds_public_schema() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let schemas = provider
            .list_databases()
            .await
            .expect("Failed to list schemas");
        assert!(schemas.iter().any(|s| s.name == "public"));
    }

    /// Runs `body` against a fresh scratch schema (Postgres's rough
    /// equivalent of a MySQL scratch database within one physical database),
    /// dropping it afterward with CASCADE regardless of the outcome.
    async fn with_scratch_schema<'p, F, Fut, T>(provider: &'p PostgresProvider, body: F) -> T
    where
        F: FnOnce(&'p PostgresProvider, String) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let schema = format!("zdbt_{}", Uuid::new_v4().simple());
        provider
            .execute_query("public", &format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("Failed to create scratch schema");

        let result = body(provider, schema.clone()).await;

        provider
            .execute_query("public", &format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("Failed to clean up scratch schema");

        result
    }

    /// What Ctrl-clicking a table has to answer with: the table found however it
    /// was spelled, and described in full.
    ///
    /// Postgres folds an unquoted identifier to lower case, so a name copied out
    /// of a query that runs perfectly well can be spelled in a way the catalogue
    /// has never heard of. Before, that produced an empty `CREATE TABLE ( )` --
    /// which reads as a table with no columns rather than as a table not found.
    #[tokio::test]
    #[ignore]
    async fn test_table_ddl_is_found_whatever_the_spelling_and_says_everything() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, async |provider, schema| {
            provider
                .execute_query(
                    "public",
                    &format!(
                        "CREATE TABLE \"{schema}\".estimates (
                             consensus_id integer NOT NULL,
                             amount numeric(32,9),
                             note text,
                             CONSTRAINT pk_estimates PRIMARY KEY (consensus_id)
                         )"
                    ),
                )
                .await
                .expect("the table was created");
            provider
                .execute_query(
                    "public",
                    &format!(
                        "CREATE INDEX idx_estimates_amount ON \"{schema}\".estimates (amount)"
                    ),
                )
                .await
                .expect("the index was created");
            provider
                .execute_query(
                    "public",
                    &format!("COMMENT ON TABLE \"{schema}\".estimates IS 'what is expected'"),
                )
                .await
                .expect("the comment was set");

            // However it is spelled, it is the same table.
            for spelling in ["estimates", "Estimates", "ESTIMATES", "eStImAtEs"] {
                let found = provider.get_table_ddl(&schema, spelling).await;
                assert!(
                    found.is_ok(),
                    "{spelling} has to find the table: {:?}",
                    found.err()
                );
            }
            // And a table the catalogue holds in mixed case is found by a name
            // written in none of it, which is how anyone would type it back.
            provider
                .execute_query(
                    "public",
                    &format!("CREATE TABLE \"{schema}\".\"MixedCase\" (id integer)"),
                )
                .await
                .expect("the mixed case table was created");
            let mixed = provider
                .get_table_ddl(&schema, "mixedcase")
                .await
                .expect("a mixed case table is found by a lower case name");
            assert!(
                mixed.contains("\"MixedCase\""),
                "the name it is stored under is the name to print: {mixed}"
            );

            let ddl = provider
                .get_table_ddl(&schema, "Estimates")
                .await
                .expect("a table spelled in another case is still that table");

            // CockroachDB writes the statement itself, in its own spelling.
            if provider.is_cockroach() {
                assert!(ddl.contains("amount DECIMAL(32,9)"), "{ddl}");
                return;
            }
            assert!(
                ddl.contains("\"amount\" numeric(32,9)"),
                "the type has to keep the precision it was declared with: {ddl}"
            );
            assert!(
                ddl.contains("PRIMARY KEY"),
                "the primary key is part of what the table is: {ddl}"
            );
            assert!(
                ddl.contains("CREATE INDEX idx_estimates_amount"),
                "an index of its own has to be shown: {ddl}"
            );
            assert!(
                ddl.contains("IS 'what is expected'"),
                "a comment is worth more than most of the rest: {ddl}"
            );
            assert!(
                !ddl.contains("pk_estimates ON"),
                "the index behind the primary key is already stated by the key: {ddl}"
            );

            let missing = provider.get_table_ddl(&schema, "no_such_table").await;
            assert!(
                missing.is_err(),
                "a table that is not there has to say so, not come back as an empty shell"
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_alter_and_drop_table() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".widgets (id INT PRIMARY KEY, name TEXT NOT NULL)"
                    ),
                )
                .await
                .expect("Failed to create table");

            let columns_before = provider
                .describe_table(&schema, "widgets")
                .await
                .expect("Failed to describe table");
            assert_eq!(columns_before.len(), 2);

            provider
                .execute_query(
                    &schema,
                    &format!("ALTER TABLE \"{schema}\".widgets ADD COLUMN weight INT"),
                )
                .await
                .expect("Failed to alter table");
            let columns_after = provider
                .describe_table(&schema, "widgets")
                .await
                .expect("Failed to describe table after ALTER");
            assert_eq!(columns_after.len(), 3);
            assert!(columns_after.iter().any(|c| c.name == "weight"));

            provider
                .drop_table(&schema, "widgets")
                .await
                .expect("Failed to drop table");
            let tables = provider
                .list_tables(&schema)
                .await
                .expect("Failed to list tables");
            assert!(!tables.iter().any(|t| t.name == "widgets"));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_and_drop_index() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".indexed_widgets (id INT PRIMARY KEY, sku TEXT NOT NULL)"
                    ),
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE UNIQUE INDEX sku_idx ON \"{schema}\".indexed_widgets (sku)"
                    ),
                )
                .await
                .expect("Failed to create index");

            let indexes = provider
                .list_indexes(&schema, "indexed_widgets")
                .await
                .expect("Failed to list indexes");
            let sku_index = indexes
                .iter()
                .find(|i| i.name == "sku_idx")
                .expect("sku_idx should be listed");
            assert!(sku_index.unique, "sku_idx was created as UNIQUE");

            provider
                .execute_query(&schema, &format!("DROP INDEX \"{schema}\".sku_idx"))
                .await
                .expect("Failed to drop index");
            let indexes_after = provider
                .list_indexes(&schema, "indexed_widgets")
                .await
                .expect("Failed to list indexes after drop");
            assert!(!indexes_after.iter().any(|i| i.name == "sku_idx"));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_query_and_drop_a_view() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!("CREATE TABLE \"{schema}\".items (id INT PRIMARY KEY, price INT NOT NULL)"),
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(&schema, &format!("INSERT INTO \"{schema}\".items VALUES (1, 150)"))
                .await
                .expect("Failed to insert row");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE VIEW \"{schema}\".pricey_items AS SELECT * FROM \"{schema}\".items WHERE price > 100"
                    ),
                )
                .await
                .expect("Failed to create view");

            let result = provider
                .execute_query(&schema, &format!("SELECT id, price FROM \"{schema}\".pricey_items"))
                .await
                .expect("Failed to query the view");
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0][0].as_deref(), Some("1"));

            provider
                .execute_query(&schema, &format!("DROP VIEW \"{schema}\".pricey_items"))
                .await
                .expect("Failed to drop view");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_insert_update_and_delete_row_lifecycle() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".accounts (id INT PRIMARY KEY, balance INT NOT NULL)"
                    ),
                )
                .await
                .expect("Failed to create table");

            provider
                .execute_query(&schema, &format!("INSERT INTO \"{schema}\".accounts VALUES (1, 100)"))
                .await
                .expect("Failed to insert row");
            let after_insert = provider
                .execute_query(&schema, &format!("SELECT balance FROM \"{schema}\".accounts WHERE id = 1"))
                .await
                .expect("Failed to select after insert");
            assert_eq!(after_insert.rows[0][0].as_deref(), Some("100"));

            provider
                .execute_query(
                    &schema,
                    &format!("UPDATE \"{schema}\".accounts SET balance = 250 WHERE id = 1"),
                )
                .await
                .expect("Failed to update row");
            let after_update = provider
                .execute_query(&schema, &format!("SELECT balance FROM \"{schema}\".accounts WHERE id = 1"))
                .await
                .expect("Failed to select after update");
            assert_eq!(after_update.rows[0][0].as_deref(), Some("250"));

            provider
                .execute_query(&schema, &format!("DELETE FROM \"{schema}\".accounts WHERE id = 1"))
                .await
                .expect("Failed to delete row");
            let after_delete = provider
                .execute_query(&schema, &format!("SELECT balance FROM \"{schema}\".accounts WHERE id = 1"))
                .await
                .expect("Failed to select after delete");
            assert!(after_delete.rows.is_empty(), "row should be gone after DELETE");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_upsert_via_on_conflict_do_update() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".counters (name TEXT PRIMARY KEY, hits INT NOT NULL)"
                    ),
                )
                .await
                .expect("Failed to create table");

            let upsert_sql = format!(
                "INSERT INTO \"{schema}\".counters (name, hits) VALUES ('clicks', 1) \
                 ON CONFLICT (name) DO UPDATE SET hits = \"{schema}\".counters.hits + 1"
            );
            provider
                .execute_query(&schema, &upsert_sql)
                .await
                .expect("Failed first upsert (insert path)");
            provider
                .execute_query(&schema, &upsert_sql)
                .await
                .expect("Failed second upsert (update path)");

            let result = provider
                .execute_query(&schema, &format!("SELECT hits FROM \"{schema}\".counters WHERE name = 'clicks'"))
                .await
                .expect("Failed to select counter");
            assert_eq!(result.rows.len(), 1, "upsert must not create a duplicate row");
            assert_eq!(
                result.rows[0][0].as_deref(),
                Some("2"),
                "the second upsert must have taken the UPDATE branch, not re-inserted at 1"
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_foreign_keys_finds_a_declared_fk() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(&schema, &format!("CREATE TABLE \"{schema}\".authors (id INT PRIMARY KEY)"))
                .await
                .expect("Failed to create authors table");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".posts (\
                             id INT PRIMARY KEY, \
                             author_id INT NOT NULL, \
                             CONSTRAINT fk_posts_author FOREIGN KEY (author_id) REFERENCES \"{schema}\".authors (id)\
                         )"
                    ),
                )
                .await
                .expect("Failed to create posts table");

            let fks = provider
                .list_foreign_keys(&schema, "posts")
                .await
                .expect("Failed to list foreign keys");
            assert_eq!(fks.len(), 1);
            assert_eq!(fks[0].name, "fk_posts_author");
            assert_eq!(fks[0].from_column, "author_id");
            assert_eq!(fks[0].to_table, "authors");
            assert_eq!(fks[0].to_column, "id");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_check_constraints_finds_a_declared_check() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TABLE \"{schema}\".products (\
                             id INT PRIMARY KEY, \
                             price INT NOT NULL, \
                             CONSTRAINT chk_price_positive CHECK (price > 0)\
                         )"
                    ),
                )
                .await
                .expect("Failed to create products table");

            // Postgres's `information_schema.check_constraints` also reports
            // an implicit not-null-derived entry per NOT NULL column (here:
            // `id` via the primary key, and `price`), alongside the real
            // named constraint -- so this asserts the named one is present
            // rather than asserting the total count is exactly one.
            let checks = provider
                .list_check_constraints(&schema, "products")
                .await
                .expect("Failed to list check constraints");
            let chk_price_positive = checks
                .iter()
                .find(|check| check.name == "chk_price_positive")
                .unwrap_or_else(|| panic!("expected chk_price_positive among {checks:?}"));
            assert!(
                chk_price_positive.expression.contains("price"),
                "expected the check expression to reference `price`, got {}",
                chk_price_positive.expression
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_procedures_finds_a_created_procedure_and_function() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE PROCEDURE \"{schema}\".greet(who TEXT) \
                         LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'Hello, %', who; END; $$"
                    ),
                )
                .await
                .expect("Failed to create procedure");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE FUNCTION \"{schema}\".double_it(n INT) RETURNS INT \
                         LANGUAGE plpgsql AS $$ BEGIN RETURN n * 2; END; $$"
                    ),
                )
                .await
                .expect("Failed to create function");

            let procedures = provider
                .list_procedures(&schema)
                .await
                .expect("Failed to list procedures");
            let names: Vec<&str> = procedures.iter().map(|p| p.name.as_str()).collect();
            assert!(names.contains(&"greet"), "expected `greet` among {names:?}");
            assert!(
                names.contains(&"double_it"),
                "expected `double_it` among {names:?}"
            );
            let greet = procedures.iter().find(|p| p.name == "greet").unwrap();
            assert_eq!(greet.kind, ProcedureKind::Procedure);
            let double_it = procedures.iter().find(|p| p.name == "double_it").unwrap();
            assert_eq!(double_it.kind, ProcedureKind::Function);
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_triggers_finds_a_created_trigger() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!("CREATE TABLE \"{schema}\".widgets (id INT PRIMARY KEY, name TEXT)"),
                )
                .await
                .expect("Failed to create widgets table");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE FUNCTION \"{schema}\".widgets_trigger_fn() RETURNS TRIGGER \
                         LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$"
                    ),
                )
                .await
                .expect("Failed to create trigger function");
            provider
                .execute_query(
                    &schema,
                    &format!(
                        "CREATE TRIGGER widgets_after_insert AFTER INSERT ON \"{schema}\".widgets \
                         FOR EACH ROW EXECUTE FUNCTION \"{schema}\".widgets_trigger_fn()"
                    ),
                )
                .await
                .expect("Failed to create trigger");

            let triggers = provider
                .list_triggers(&schema, "widgets")
                .await
                .expect("Failed to list triggers");
            assert_eq!(triggers.len(), 1);
            assert_eq!(triggers[0].name, "widgets_after_insert");
            assert_eq!(triggers[0].event, "INSERT");
            assert_eq!(triggers[0].timing, "AFTER");
            assert_eq!(triggers[0].table_name, "widgets");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_sequences_finds_a_created_sequence() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(&schema, &format!("CREATE SEQUENCE \"{schema}\".order_ids"))
                .await
                .expect("Failed to create sequence");
            provider
                .execute_query(
                    &schema,
                    &format!("SELECT nextval('\"{schema}\".order_ids')"),
                )
                .await
                .expect("Failed to advance sequence");

            let sequences = provider
                .list_sequences(&schema)
                .await
                .expect("Failed to list sequences");
            assert_eq!(sequences.len(), 1);
            assert_eq!(sequences[0].name, "order_ids");
            assert_eq!(sequences[0].current_value, Some(1));
            assert_eq!(sequences[0].increment, Some(1));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_users_finds_the_connected_root_user() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        let users = provider.list_users().await.expect("Failed to list users");
        assert!(
            users.iter().any(|user| user.name == "root"),
            "expected the connected root user among {:?}",
            users.iter().map(|u| &u.name).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_truncate_table_removes_rows_but_keeps_the_table() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!("CREATE TABLE \"{schema}\".crumbs (id INT PRIMARY KEY)"),
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(
                    &schema,
                    &format!("INSERT INTO \"{schema}\".crumbs (id) VALUES (1), (2), (3)"),
                )
                .await
                .expect("Failed to insert rows");

            provider
                .truncate_table(&schema, "crumbs")
                .await
                .expect("Failed to truncate table");

            let tables = provider
                .list_tables(&schema)
                .await
                .expect("Failed to list tables");
            assert!(
                tables.iter().any(|t| t.name == "crumbs"),
                "truncate must not drop the table itself"
            );
            let remaining = provider
                .execute_query(&schema, &format!("SELECT id FROM \"{schema}\".crumbs"))
                .await
                .expect("Failed to select from truncated table");
            assert!(
                remaining.rows.is_empty(),
                "truncate must remove every row, got {:?}",
                remaining.rows
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_rename_table_changes_the_visible_name() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!("CREATE TABLE \"{schema}\".old_name (id INT PRIMARY KEY)"),
                )
                .await
                .expect("Failed to create table");

            provider
                .rename_table(&schema, "old_name", "new_name")
                .await
                .expect("Failed to rename table");

            let tables = provider
                .list_tables(&schema)
                .await
                .expect("Failed to list tables");
            let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
            assert!(
                !names.contains(&"old_name"),
                "the old name must no longer be listed, got {names:?}"
            );
            assert!(
                names.contains(&"new_name"),
                "the new name must be listed, got {names:?}"
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_drop_table_via_provider_method_removes_it() {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_schema(&provider, |provider, schema| async move {
            provider
                .execute_query(
                    &schema,
                    &format!("CREATE TABLE \"{schema}\".throwaway (id INT PRIMARY KEY)"),
                )
                .await
                .expect("Failed to create table");

            provider
                .drop_table(&schema, "throwaway")
                .await
                .expect("Failed to drop table via provider method");

            let tables = provider
                .list_tables(&schema)
                .await
                .expect("Failed to list tables");
            assert!(
                !tables.iter().any(|t| t.name == "throwaway"),
                "drop_table must remove the table"
            );
        })
        .await;
    }

    const A_LONG_QUERY: &str = "SELECT pg_sleep(120)";

    async fn connected() -> std::sync::Arc<PostgresProvider> {
        let config = test_config_from_env()
            .expect("POSTGRES_TEST_URL env var required for integration tests");
        std::sync::Arc::new(
            PostgresProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    #[derive(Default)]
    struct CountedRows(usize);

    impl crate::provider::RowSink for CountedRows {
        fn write_columns(&mut self, _columns: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        fn write_row(&mut self, _row: &[Option<String>]) -> anyhow::Result<()> {
            self.0 += 1;
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore]
    async fn a_read_only_connection_reads_and_the_server_refuses_the_rest() {
        let provider = connected().await;
        for statement in [
            "DROP TABLE IF EXISTS zed_guarded_probe",
            "DROP FUNCTION IF EXISTS zed_guarded_write",
            "CREATE TABLE zed_guarded_probe (a bigint)",
            "CREATE FUNCTION zed_guarded_write() RETURNS bigint LANGUAGE SQL VOLATILE AS \
             'INSERT INTO zed_guarded_probe VALUES (1) RETURNING a'",
        ] {
            provider
                .execute_query("public", statement)
                .await
                .expect("prepare");
        }

        let rows = provider
            .execute_guarded(
                "public",
                "-- a note\nSELECT 'a\\b' AS a, COUNT(*) FROM zed_guarded_probe",
            )
            .await
            .expect("a read runs");
        assert_eq!(
            rows.rows,
            vec![vec![Some("a\\b".to_string()), Some("0".to_string())]]
        );
        let mut sink = CountedRows::default();
        let streamed = provider
            .execute_guarded_streaming("public", "SELECT generate_series(1, 1200)", &mut sink)
            .await
            .expect("an export runs");
        assert_eq!((streamed, sink.0), (1200, 1200), "no grid cap");

        // The text of this one is a read, so only the server can refuse it.
        provider
            .execute_guarded("public", "SELECT zed_guarded_write()")
            .await
            .expect_err("a function that writes is refused by the server");
        let mut sink = CountedRows::default();
        provider
            .execute_guarded_streaming("public", "SELECT zed_guarded_write()", &mut sink)
            .await
            .expect_err("in an export as well");

        // The read-only transaction must not outlive the statement.
        provider
            .execute_query("public", "INSERT INTO zed_guarded_probe VALUES (2)")
            .await
            .expect("the connection itself still writes");
        let rows = provider
            .execute_query("public", "SELECT a FROM zed_guarded_probe")
            .await
            .expect("read");
        assert_eq!(rows.rows, vec![vec![Some("2".to_string())]]);
        for statement in [
            "DROP FUNCTION zed_guarded_write",
            "DROP TABLE zed_guarded_probe",
        ] {
            provider
                .execute_query("public", statement)
                .await
                .expect("clean up");
        }
    }

    fn run_in_the_background(
        provider: &std::sync::Arc<PostgresProvider>,
        sql: &str,
    ) -> tokio::task::JoinHandle<anyhow::Result<crate::schema::QueryResult>> {
        let provider = provider.clone();
        let sql = sql.to_string();
        tokio::spawn(async move { provider.execute_query("public", &sql).await })
    }

    /// A statement that runs for a long time is stopped from outside, the
    /// server says so, and the connection it ran on is still good.
    #[tokio::test]
    #[ignore]
    async fn a_running_statement_is_stopped_and_the_session_survives() {
        let provider = connected().await;
        let running = run_in_the_background(&provider, A_LONG_QUERY);
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("the interrupt is sent"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("the statement ended soon after")
            .expect("the task ran")
            .expect_err("a stopped statement is an error");
        assert!(is_interruption(&error), "{error:#}");

        let after = provider
            .execute_query("public", "SELECT 41 + 1")
            .await
            .expect("the connection is still good");
        assert_eq!(after.rows, vec![vec![Some("42".to_string())]]);
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("a second interrupt is harmless"),
            Interrupted::NothingRunning
        );
    }

    /// The transaction the statement ran in is rolled back once the statement
    /// is stopped, and what it staged before is gone with it.
    #[tokio::test]
    #[ignore]
    async fn a_transaction_is_rolled_back_when_its_running_statement_is_stopped() {
        let provider = connected().await;
        provider
            .execute_query("public", "DROP TABLE IF EXISTS zed_cancel_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "CREATE TABLE zed_cancel_probe (a int)")
            .await
            .expect("create");

        provider
            .begin_transaction("public", None)
            .await
            .expect("the transaction opens");
        provider
            .execute_query("public", "INSERT INTO zed_cancel_probe VALUES (1)")
            .await
            .expect("staged");
        let running = run_in_the_background(
            &provider,
            &format!("INSERT INTO zed_cancel_probe SELECT COUNT(x) FROM ({A_LONG_QUERY}) x"),
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("the interrupt is sent");
        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("the statement ended soon after")
            .expect("the task ran")
            .expect_err("a stopped statement is an error");
        assert!(
            provider.transaction_open_since().is_some(),
            "the server stopped the statement, not the transaction"
        );

        provider
            .rollback_transaction()
            .await
            .expect("the rollback goes through");
        assert!(provider.transaction_open_since().is_none());
        let rows = provider
            .execute_query("public", "SELECT COUNT(*) FROM zed_cancel_probe")
            .await
            .expect("count");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("public", "DROP TABLE zed_cancel_probe")
            .await
            .expect("drop");
    }

    /// A statement still waiting for the connection when the cancel comes never
    /// reaches the server.
    #[tokio::test]
    #[ignore]
    async fn a_statement_waiting_for_the_connection_does_not_start_after_a_cancel() {
        let provider = connected().await;
        provider
            .execute_query("public", "DROP TABLE IF EXISTS zed_cancel_queue_probe")
            .await
            .expect("drop");
        provider
            .execute_query("public", "CREATE TABLE zed_cancel_queue_probe (a int)")
            .await
            .expect("create");

        let running = run_in_the_background(&provider, A_LONG_QUERY);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waiting =
            run_in_the_background(&provider, "INSERT INTO zed_cancel_queue_probe VALUES (1)");
        tokio::time::sleep(Duration::from_millis(300)).await;
        provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("the interrupt is sent");

        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("the running statement ended")
            .expect("the task ran")
            .expect_err("stopped");
        let error = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the waiting statement ended")
            .expect("the task ran")
            .expect_err("it never started");
        assert!(is_interruption(&error), "{error:#}");
        let rows = provider
            .execute_query("public", "SELECT COUNT(*) FROM zed_cancel_queue_probe")
            .await
            .expect("count");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("public", "DROP TABLE zed_cancel_queue_probe")
            .await
            .expect("drop");
    }

    /// Ending the session is the second step. The statement that was stopped
    /// that way is not sent again on the connection that replaces it.
    #[tokio::test]
    #[ignore]
    async fn a_statement_stopped_by_ending_its_session_is_not_sent_again() {
        let provider = connected().await;
        provider
            .execute_query("public", "DROP TABLE IF EXISTS zed_cancel_session_probe")
            .await
            .expect("drop");
        provider
            .execute_query("public", "CREATE TABLE zed_cancel_session_probe (a bigint)")
            .await
            .expect("create");

        let running = run_in_the_background(
            &provider,
            &format!(
                "INSERT INTO zed_cancel_session_probe SELECT COUNT(x) FROM ({A_LONG_QUERY}) x"
            ),
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Session)
                .await
                .expect("the session is ended"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(15), running)
            .await
            .expect("the statement ended soon after")
            .expect("the task ran")
            .expect_err("stopped");
        assert!(is_interruption(&error), "{error:#}");

        let rows = provider
            .execute_query("public", "SELECT COUNT(*) FROM zed_cancel_session_probe")
            .await
            .expect("the provider reconnects for the next statement");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("public", "DROP TABLE zed_cancel_session_probe")
            .await
            .expect("drop");
    }
}

/// The databases that speak PostgreSQL's protocol, each against its own server:
/// `TIMESCALEDB_TEST_URL`, `YUGABYTEDB_TEST_URL`, `GREENPLUM_TEST_URL`,
/// `QUESTDB_TEST_URL` and `REDSHIFT_TEST_URL`, all of the form
/// `postgres://user:password@host:port/database`.
#[cfg(test)]
mod family_integration_tests {
    use super::PostgresProvider;
    use crate::interrupt::{Interrupt, Interrupted, is_interruption};
    use crate::provider::{DbProvider, RowSink};
    use crate::schema::TableKind;
    use crate::{ConnectionConfig, DatabaseDriver, SslMode};
    use std::sync::Arc;
    use std::time::Duration;
    use uuid::Uuid;

    fn config_of(driver: DatabaseDriver) -> ConnectionConfig {
        let variable = match driver {
            DatabaseDriver::TimescaleDb => "TIMESCALEDB_TEST_URL",
            DatabaseDriver::YugabyteDb => "YUGABYTEDB_TEST_URL",
            DatabaseDriver::Greenplum => "GREENPLUM_TEST_URL",
            DatabaseDriver::QuestDb => "QUESTDB_TEST_URL",
            _ => "REDSHIFT_TEST_URL",
        };
        let url = std::env::var(variable)
            .unwrap_or_else(|_| panic!("{variable} env var required for integration tests"));
        let url = url.strip_prefix("postgres://").expect("a postgres:// url");
        let (user, place) = url.rsplit_once('@').expect("user:password@host");
        let (username, password) = user.split_once(':').unwrap_or((user, ""));
        let (host, database) = place.split_once('/').expect("host/database");
        let (host, port) = host.split_once(':').expect("host:port");
        ConnectionConfig {
            id: Uuid::new_v4(),
            driver,
            host: host.to_string(),
            port: port.parse().expect("a port"),
            username: username.to_string(),
            password: password.to_string(),
            database: (!database.is_empty()).then(|| database.to_string()),
            ssl_mode: if driver == DatabaseDriver::Redshift {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        }
    }

    async fn connected(driver: DatabaseDriver) -> Arc<PostgresProvider> {
        Arc::new(
            PostgresProvider::connect(&config_of(driver))
                .await
                .expect("connect"),
        )
    }

    async fn run(provider: &PostgresProvider, sql: &str) -> Vec<Vec<Option<String>>> {
        provider
            .execute_query("public", sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
            .rows
    }

    /// A table with a key, a moment, an exact number and a text, made the way each
    /// database wants its tables.
    async fn create_probe(provider: &PostgresProvider, driver: DatabaseDriver) -> String {
        let table = format!("zdbt_{}", Uuid::new_v4().simple());
        let statements = match driver {
            DatabaseDriver::TimescaleDb => vec![
                format!(
                    "CREATE TABLE {table} (id bigint, ts timestamptz NOT NULL, \
                     price numeric(20,6), note text, body bytea, PRIMARY KEY (id, ts))"
                ),
                format!("SELECT create_hypertable('{table}', by_range('ts', INTERVAL '1 day'))"),
                format!(
                    "SELECT add_retention_policy('{table}', drop_after => INTERVAL '900 days')"
                ),
            ],
            DatabaseDriver::YugabyteDb => vec![format!(
                "CREATE TABLE {table} (id bigint, ts timestamptz, price numeric(20,6), \
                 note text, body bytea, PRIMARY KEY (id HASH, ts ASC)) SPLIT INTO 3 TABLETS"
            )],
            DatabaseDriver::Greenplum => vec![format!(
                "CREATE TABLE {table} (id bigint, ts timestamptz, price numeric(20,6), \
                 note text, body bytea, PRIMARY KEY (id, ts)) DISTRIBUTED BY (id)"
            )],
            DatabaseDriver::QuestDb => vec![format!(
                "CREATE TABLE {table} (id LONG, ts TIMESTAMP, price DOUBLE, note VARCHAR, \
                 side SYMBOL INDEX) TIMESTAMP(ts) PARTITION BY DAY WAL DEDUP UPSERT KEYS(ts, id)"
            )],
            _ => vec![format!(
                "CREATE TABLE {table} (id bigint NOT NULL, ts timestamptz NOT NULL, \
                 price numeric(20,6), note varchar(200), body varbyte(20), \
                 PRIMARY KEY (id, ts)) DISTKEY (id) SORTKEY (ts)"
            )],
        };
        for statement in statements {
            run(provider, &statement).await;
        }
        table
    }

    async fn drop_probe(provider: &PostgresProvider, table: &str) {
        provider.drop_table("public", table).await.expect("drop");
    }

    /// QuestDB answers a write before a read can see it.
    async fn wait_for(provider: &PostgresProvider, sql: &str, expected: &str) {
        for _ in 0..50 {
            let rows = run(provider, sql).await;
            if rows.first().and_then(|row| row.first()?.as_deref()) == Some(expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!(
            "{sql} never said {expected}: {:?}",
            run(provider, sql).await
        );
    }

    async fn connects_and_knows_the_server(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        provider.ping().await.expect("ping");
        assert_eq!(provider.server.driver, driver);

        let mut config = config_of(driver);
        config.driver = DatabaseDriver::PostgreSQL;
        let provider = PostgresProvider::connect(&config)
            .await
            .expect("connect as PostgreSQL");
        assert_eq!(provider.server.driver, driver, "whatever it was saved as");

        // The images of Greenplum trust everyone.
        if driver != DatabaseDriver::Greenplum {
            let mut config = config_of(driver);
            config.password = "certainly not this one".to_string();
            let error = PostgresProvider::connect(&config)
                .await
                .err()
                .expect("a wrong password is refused");
            assert!(
                format!("{error:#}").contains(&driver.to_string()),
                "{error:#}"
            );
        }
    }

    async fn shows_its_tables(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        let table = create_probe(&provider, driver).await;

        let schemas = provider.list_databases().await.expect("schemas");
        assert!(schemas.iter().any(|schema| schema.name == "public"));
        for schema in &schemas {
            assert!(
                !schema.name.starts_with("pg_")
                    && !schema.name.starts_with("_timescaledb")
                    && schema.name != "information_schema"
                    && schema.name != "gp_toolkit",
                "{schema:?} belongs to the server"
            );
        }
        let tables = provider.list_tables("public").await.expect("tables");
        assert!(
            tables
                .iter()
                .any(|found| found.name == table && matches!(found.kind, TableKind::Table)),
            "{tables:?}"
        );

        let columns = provider
            .describe_table("public", &table)
            .await
            .expect("columns");
        let column = |name: &str| {
            columns
                .iter()
                .find(|column| column.name == name)
                .unwrap_or_else(|| panic!("{name} is not in {columns:?}"))
        };
        assert_eq!(columns.len(), 5);
        let has_an_enforced_key =
            !matches!(driver, DatabaseDriver::Redshift | DatabaseDriver::QuestDb);
        let key = has_an_enforced_key.then_some("PRI");
        assert_eq!(column("id").column_key.as_deref(), key);
        assert_eq!(column("ts").column_key.as_deref(), key);
        assert_eq!(column("note").column_key, None);
        assert!(column("note").is_nullable);
        let ddl = provider
            .get_table_ddl("public", &table)
            .await
            .expect("the definition");
        let expected: &[&str] = match driver {
            DatabaseDriver::TimescaleDb => {
                assert!(
                    column("ts").extra.contains("chunks of 1 day"),
                    "{columns:?}"
                );
                assert_eq!(column("price").data_type, "numeric(20,6)");
                &[
                    "create_hypertable",
                    "INTERVAL '1 day'",
                    "add_retention_policy",
                ]
            }
            DatabaseDriver::YugabyteDb => &["SPLIT INTO 3 TABLETS", "HASH"],
            DatabaseDriver::Greenplum => {
                assert!(
                    column("id").extra.contains("distribution key"),
                    "{columns:?}"
                );
                &["DISTRIBUTED BY (id)", "PRIMARY KEY"]
            }
            DatabaseDriver::QuestDb => {
                assert!(column("ts").extra.contains("designated timestamp"));
                let indexes = provider
                    .list_indexes("public", &table)
                    .await
                    .expect("indexes");
                assert_eq!(indexes.len(), 1, "{indexes:?}");
                &["PARTITION BY DAY", "DEDUP UPSERT KEYS"]
            }
            _ => {
                assert!(column("id").extra.contains("not enforced"), "{columns:?}");
                assert_eq!(column("price").data_type, "numeric(20,6)");
                &["ENCODE", "SORTKEY"]
            }
        };
        for part in expected {
            assert!(ddl.contains(part), "{part} is not in {ddl}");
        }

        let all = provider
            .describe_database("public", std::slice::from_ref(&table))
            .await
            .expect("every column at once");
        assert_eq!(all.get(&table).map(Vec::len), Some(5));
        for list in [
            provider.list_triggers("public", &table).await.map(|_| ()),
            provider
                .list_foreign_keys("public", &table)
                .await
                .map(|_| ()),
            provider
                .list_check_constraints("public", &table)
                .await
                .map(|_| ()),
            provider.list_indexes("public", &table).await.map(|_| ()),
            provider.list_procedures("public").await.map(|_| ()),
            provider.list_sequences("public").await.map(|_| ()),
        ] {
            list.expect("every branch of the tree is answered");
        }

        let renamed = format!("{table}_b");
        provider
            .rename_table("public", &table, &renamed)
            .await
            .expect("rename");
        drop_probe(&provider, &renamed).await;
    }

    async fn reads_what_was_written(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        let table = create_probe(&provider, driver).await;
        let is_questdb = driver == DatabaseDriver::QuestDb;

        let empty = provider
            .execute_query("public", &format!("SELECT * FROM {table}"))
            .await
            .expect("an empty table");
        assert_eq!(empty.columns.len(), 5, "{:?}", empty.columns);

        let last = match driver {
            DatabaseDriver::QuestDb => "'buy'",
            DatabaseDriver::Redshift => "from_hex('00ff')",
            _ => "'\\x00ff'",
        };
        for (id, price, note) in [
            (1, "1234.500000", "'Zo\u{eb} \u{6771}\u{4eac} it''s'"),
            (2, "NULL", "NULL"),
            (3, "0.25", "''"),
        ] {
            run(
                &provider,
                &format!(
                    "INSERT INTO {table} VALUES ({id}, '2026-08-02T16:28:50.123456Z', {price}, {note}, {last})"
                ),
            )
            .await;
        }
        let count = format!("SELECT count(*) FROM {table}");
        wait_for(&provider, &count, "3").await;

        let rows = run(&provider, &format!("SELECT * FROM {table} ORDER BY id")).await;
        assert_eq!(
            rows[0][3].as_deref(),
            Some("Zo\u{eb} \u{6771}\u{4eac} it's")
        );
        assert!(
            rows[0][1]
                .as_deref()
                .is_some_and(|moment| moment.starts_with("2026-08-02 16:28:50.123456")),
            "{rows:?}"
        );
        assert_eq!(rows[1][2], None);
        assert_eq!(rows[1][3], None);
        assert_eq!(rows[2][3].as_deref(), Some(""));
        if !is_questdb {
            assert_eq!(rows[0][2].as_deref(), Some("1234.500000"));
        }

        let page = driver
            .page_query(&format!("SELECT id FROM {table} ORDER BY id DESC"), 2, 1)
            .expect("a page");
        let ids: Vec<_> = run(&provider, &page).await.into_iter().flatten().collect();
        assert_eq!(ids, [Some("2".to_string()), Some("1".to_string())]);

        run(
            &provider,
            &format!("UPDATE {table} SET note = 'changed' WHERE id = 3"),
        )
        .await;
        wait_for(
            &provider,
            &format!("SELECT note FROM {table} WHERE id = 3"),
            "changed",
        )
        .await;

        let plan = driver
            .explain_query(&format!("SELECT * FROM {table} WHERE id = 3"))
            .expect("a plan");
        assert!(!run(&provider, &plan).await.is_empty());
        if let Some(plan) = driver.explain_analyze_query(&format!("SELECT * FROM {table}")) {
            assert!(!run(&provider, &plan).await.is_empty());
        }

        provider
            .truncate_table("public", &table)
            .await
            .expect("truncate");
        wait_for(&provider, &count, "0").await;
        drop_probe(&provider, &table).await;
    }

    async fn holds_a_transaction_or_says_that_it_cannot(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        let patience = Some(Duration::from_secs(600));
        if driver == DatabaseDriver::QuestDb {
            assert!(!provider.holds_transactions());
            let error = provider
                .begin_transaction("public", patience)
                .await
                .expect_err("it has none");
            assert!(error.to_string().contains("no transactions"), "{error:#}");
            return;
        }
        let table = create_probe(&provider, driver).await;
        provider
            .begin_transaction("public", patience)
            .await
            .expect("begin");
        run(
            &provider,
            &format!("INSERT INTO {table} (id, ts) VALUES (1, '2026-08-02')"),
        )
        .await;
        let count = format!("SELECT count(*) FROM {table}");
        assert_eq!(run(&provider, &count).await, [[Some("1".to_string())]]);
        provider.rollback_transaction().await.expect("roll back");
        assert_eq!(run(&provider, &count).await, [[Some("0".to_string())]]);
        drop_probe(&provider, &table).await;
    }

    async fn a_read_only_connection_writes_nothing(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        let table = create_probe(&provider, driver).await;
        let read = format!("SELECT count(*) FROM {table}");
        for answer in [
            provider.execute_guarded("public", &read).await,
            provider.execute_read_only("public", &read).await,
        ] {
            assert_eq!(answer.expect("a read runs").rows, [[Some("0".to_string())]]);
        }
        for write in [
            format!("INSERT INTO {table} (id, ts) VALUES (1, '2026-08-02')"),
            format!("TRUNCATE TABLE {table}"),
            format!("DROP TABLE {table}"),
        ] {
            provider
                .execute_guarded("public", &write)
                .await
                .expect_err("a write is refused");
            provider
                .execute_read_only("public", &write)
                .await
                .expect_err("here as well");
        }
        assert_eq!(run(&provider, &read).await, [[Some("0".to_string())]]);
        drop_probe(&provider, &table).await;
    }

    #[derive(Default)]
    struct CountedRows(usize);

    impl RowSink for CountedRows {
        fn write_columns(&mut self, _columns: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        fn write_row(&mut self, _row: &[Option<String>]) -> anyhow::Result<()> {
            self.0 += 1;
            Ok(())
        }
    }

    async fn an_export_has_no_grid_cap(driver: DatabaseDriver) {
        let provider = connected(driver).await;
        let sql = match driver {
            DatabaseDriver::QuestDb => "SELECT x FROM long_sequence(1200)",
            DatabaseDriver::Redshift => {
                "SELECT a.attnum FROM pg_attribute a, pg_attribute b LIMIT 1200"
            }
            _ => "SELECT generate_series(1, 1200)",
        };
        let mut sink = CountedRows::default();
        let streamed = provider
            .execute_query_streaming("public", sql, &mut sink)
            .await
            .expect("an export");
        assert_eq!((streamed, sink.0), (1200, 1200));
    }

    async fn a_long_query_is_stopped(driver: DatabaseDriver) {
        let sql = match driver {
            DatabaseDriver::QuestDb => {
                "SELECT count() FROM long_sequence(1000000000000) WHERE rnd_double() < 0.5"
            }
            DatabaseDriver::Redshift => {
                "SELECT count(*) FROM pg_attribute a, pg_attribute b, pg_attribute c, pg_attribute d"
            }
            _ => "SELECT pg_sleep(120)",
        };
        let provider = connected(driver).await;
        let running = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("public", sql).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("the request is sent"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("the statement ended soon after")
            .expect("the task ran")
            .expect_err("a stopped statement is an error");
        assert!(is_interruption(&error), "{error:#}");
        assert_eq!(
            run(&provider, "SELECT 41 + 1").await,
            [[Some("42".to_string())]]
        );
    }

    macro_rules! tests_of {
        ($database:ident, $driver:expr) => {
            mod $database {
                use crate::DatabaseDriver;

                #[tokio::test]
                #[ignore]
                async fn connects_and_knows_the_server() {
                    super::connects_and_knows_the_server($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn shows_its_tables() {
                    super::shows_its_tables($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn reads_what_was_written() {
                    super::reads_what_was_written($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn holds_a_transaction_or_says_that_it_cannot() {
                    super::holds_a_transaction_or_says_that_it_cannot($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn a_read_only_connection_writes_nothing() {
                    super::a_read_only_connection_writes_nothing($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn an_export_has_no_grid_cap() {
                    super::an_export_has_no_grid_cap($driver).await;
                }

                #[tokio::test]
                #[ignore]
                async fn a_long_query_is_stopped() {
                    super::a_long_query_is_stopped($driver).await;
                }
            }
        };
    }

    tests_of!(timescaledb, DatabaseDriver::TimescaleDb);
    tests_of!(yugabytedb, DatabaseDriver::YugabyteDb);
    tests_of!(greenplum, DatabaseDriver::Greenplum);
    tests_of!(questdb, DatabaseDriver::QuestDb);
    tests_of!(redshift, DatabaseDriver::Redshift);

    #[tokio::test]
    #[ignore]
    async fn a_continuous_aggregate_is_a_view_with_a_definition_of_its_own() {
        let provider = connected(DatabaseDriver::TimescaleDb).await;
        let table = create_probe(&provider, DatabaseDriver::TimescaleDb).await;
        let view = format!("{table}_daily");
        run(
            &provider,
            &format!(
                "CREATE MATERIALIZED VIEW {view} WITH (timescaledb.continuous) AS \
                 SELECT time_bucket('1 day', ts) AS day, count(*) FROM {table} GROUP BY 1 \
                 WITH NO DATA"
            ),
        )
        .await;
        let views = provider.list_views("public").await.expect("views");
        assert!(views.contains(&view), "{views:?}");
        let ddl = provider
            .get_table_ddl("public", &view)
            .await
            .expect("the definition");
        assert!(ddl.contains("timescaledb.continuous"), "{ddl}");
        run(&provider, &format!("DROP MATERIALIZED VIEW {view}")).await;
        drop_probe(&provider, &table).await;
    }

    #[tokio::test]
    #[ignore]
    async fn partitions_of_greenplum_are_in_the_definition_and_not_in_the_tree() {
        let provider = connected(DatabaseDriver::Greenplum).await;
        let table = format!("zdbt_{}", Uuid::new_v4().simple());
        run(
            &provider,
            &format!(
                "CREATE TABLE {table} (id int, day date) WITH (appendonly=true, orientation=column) \
                 DISTRIBUTED BY (id) PARTITION BY RANGE (day) \
                 (START (date '2026-01-01') END (date '2026-04-01') EVERY (INTERVAL '1 month'))"
            ),
        )
        .await;
        let tables = provider.list_tables("public").await.expect("tables");
        let related: Vec<&str> = tables
            .iter()
            .map(|found| found.name.as_str())
            .filter(|name| name.starts_with(&table))
            .collect();
        assert_eq!(related, [table.as_str()]);
        let ddl = provider
            .get_table_ddl("public", &table)
            .await
            .expect("the definition");
        assert!(ddl.contains("PARTITION BY"), "{ddl}");
        assert!(ddl.contains("DISTRIBUTED BY (id)"), "{ddl}");

        let external = format!("{table}_ext");
        run(
            &provider,
            &format!(
                "CREATE EXTERNAL WEB TABLE {external} (a int) EXECUTE 'echo 1' ON SEGMENT 0 FORMAT 'TEXT'"
            ),
        )
        .await;
        let ddl = provider
            .get_table_ddl("public", &external)
            .await
            .expect("the definition of an external table");
        assert!(ddl.contains("EXTERNAL WEB TABLE"), "{ddl}");
        assert!(ddl.contains("echo 1"), "{ddl}");
        run(&provider, &format!("DROP EXTERNAL TABLE {external}")).await;
        drop_probe(&provider, &table).await;
    }

    #[tokio::test]
    #[ignore]
    async fn the_name_of_a_questdb_table_is_a_query_and_its_views_are_views() {
        let provider = connected(DatabaseDriver::QuestDb).await;
        let table = create_probe(&provider, DatabaseDriver::QuestDb).await;
        run(
            &provider,
            &format!("INSERT INTO {table} (id, ts, side) VALUES (1, '2026-08-02', 'buy')"),
        )
        .await;
        let latest = format!("{table} LATEST ON ts PARTITION BY side");
        for _ in 0..50 {
            if !run(&provider, &latest).await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(run(&provider, &latest).await.len(), 1);

        let view = format!("{table}_hourly");
        run(
            &provider,
            &format!(
                "CREATE MATERIALIZED VIEW {view} AS (SELECT ts, count() AS trades FROM {table} \
                 SAMPLE BY 1h) PARTITION BY DAY"
            ),
        )
        .await;
        let views = provider.list_views("public").await.expect("views");
        assert!(views.contains(&view), "{views:?}");
        let ddl = provider
            .get_table_ddl("public", &view)
            .await
            .expect("the definition");
        assert!(ddl.contains("MATERIALIZED VIEW"), "{ddl}");
        run(&provider, &format!("DROP MATERIALIZED VIEW {view}")).await;
        drop_probe(&provider, &table).await;
    }
}
