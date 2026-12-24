use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use smol::lock::Mutex as AsyncMutex;
use sqlx::AssertSqlSafe;
use sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlPoolOptions, MySqlSslMode};
use sqlx::{Column as _, Connection as _, Row as _, TypeInfo as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::MAX_RESULT_ROWS;

use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker, is_interruption, tag_comment,
};
use crate::mysql_family::{self, NamedRow, RunningThread, Server, ServerSession};
use crate::provider::DbProvider;
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, EventInfo, FkInfo, ForeignKey, IndexInfo,
    ProcedureInfo, ProcedureKind, QueryResult, QueryTiming, SequenceInfo, TableInfo, TableKind,
    TriggerInfo, UserInfo,
};

/// A transaction being held open, and the connection it lives on.
struct HeldTransaction {
    connection: sqlx::MySqlConnection,
    /// The database this connection was switched to. Kept apart from the
    /// provider's `current_database`, which describes the pool's connection:
    /// these are two different connections and each remembers its own.
    database: String,
}

/// What a statement does to a transaction, read from the statement itself.
///
/// Read from the text because the reader types these by hand -- `START
/// TRANSACTION;` in the console is the ordinary way to open one, not a menu
/// item. A transaction the editor did not notice being opened is the worst of
/// the possible states: it holds locks, nothing shows it, and nothing will
/// ever close it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhatItDoesToTheTransaction {
    Opens,
    Finishes,
    /// A savepoint, a rollback to one, or a commit that chains straight into
    /// the next transaction: each of these belongs inside the transaction and
    /// must reach the held connection, and none of them leaves the connection
    /// free to be let go of.
    Inside,
    Nothing,
}

/// Reads a statement's effect on the transaction.
///
/// `SET autocommit` counts as opening one: turning autocommit off means every
/// following statement is staged until a commit, which is a transaction in
/// everything but name, and one nothing would otherwise be watching.
fn what_it_does_to_the_transaction(sql: &str) -> WhatItDoesToTheTransaction {
    let words = words_of(sql);
    if matches!(
        words.as_str(),
        // The last two are TiDB's.
        "BEGIN" | "BEGIN WORK" | "BEGIN PESSIMISTIC" | "BEGIN OPTIMISTIC"
    ) || starts_the_statement(&words, "START TRANSACTION")
        || turns_this_session_autocommit_off(&words)
    {
        return WhatItDoesToTheTransaction::Opens;
    }
    // These read as endings but leave the connection inside a transaction, so
    // they are answered before the plain forms below rather than after them.
    // `COMMIT AND CHAIN` ends one transaction and begins the next on the same
    // connection with no idle moment between them, so letting the connection
    // go on it would abandon a live transaction. `ROLLBACK TO SAVEPOINT`
    // undoes part of a transaction that carries on -- and MySQL spells it
    // `ROLLBACK [WORK] TO [SAVEPOINT] name`, so the `WORK` form has to be
    // recognised too or it reads as a plain rollback and ends the wrong thing.
    if chains_into_the_next_transaction(&words)
        || rolls_back_to_a_savepoint(&words)
        || starts_the_statement(&words, "SAVEPOINT")
        || starts_the_statement(&words, "RELEASE SAVEPOINT")
    {
        return WhatItDoesToTheTransaction::Inside;
    }
    if starts_the_statement(&words, "COMMIT") || starts_the_statement(&words, "ROLLBACK") {
        return WhatItDoesToTheTransaction::Finishes;
    }
    WhatItDoesToTheTransaction::Nothing
}

/// The statement as upper-case words separated by one space each, with any
/// comments in front of it and any trailing semicolons gone.
///
/// Classification reads the first keyword, and a reader who writes a note
/// above `START TRANSACTION;` would otherwise hide that keyword behind it --
/// leaving a transaction open that nothing is watching, which is the one
/// state this whole mechanism exists to prevent.
fn words_of(sql: &str) -> String {
    let statement = without_leading_comments(sql).trim().trim_end_matches(';');
    statement
        .to_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `words` is `keyword` exactly, or `keyword` followed by arguments.
///
/// Not a plain `starts_with`, which also matches a statement whose first word
/// merely begins with the keyword -- `COMMITTED` is not a `COMMIT`.
fn starts_the_statement(words: &str, keyword: &str) -> bool {
    words == keyword
        || words
            .strip_prefix(keyword)
            .is_some_and(|rest| rest.starts_with(' '))
}

/// Whether the statement ends the current transaction and opens the next one
/// on the same connection. `AND NO CHAIN` says the opposite and must not match.
fn chains_into_the_next_transaction(words: &str) -> bool {
    (starts_the_statement(words, "COMMIT") || starts_the_statement(words, "ROLLBACK"))
        && words.contains(" AND CHAIN")
}

/// Whether the statement rolls back to a savepoint rather than ending the
/// transaction. MySQL spells it `ROLLBACK [WORK] TO [SAVEPOINT] name`.
fn rolls_back_to_a_savepoint(words: &str) -> bool {
    words.starts_with("ROLLBACK TO ") || words.starts_with("ROLLBACK WORK TO ")
}

/// Whether the statement turns autocommit off for *this* session.
///
/// Scope decides it. `SET GLOBAL autocommit = 0` and the `PERSIST` forms
/// change what later sessions start with and leave this one exactly as it was,
/// so nothing is opened here and nothing has to be held.
fn turns_this_session_autocommit_off(words: &str) -> bool {
    let Some(rest) = words.strip_prefix("SET ") else {
        return false;
    };
    let rest = ["SESSION ", "LOCAL "]
        .iter()
        .find_map(|scope| rest.strip_prefix(scope))
        .unwrap_or(rest);
    // `@@SESSION.` and `@@LOCAL.` before the bare `@@`, which is the same
    // session scope written shorter.
    let rest = ["@@SESSION.", "@@LOCAL.", "@@"]
        .iter()
        .find_map(|scope| rest.strip_prefix(scope))
        .unwrap_or(rest);
    let Some(value) = rest.strip_prefix("AUTOCOMMIT") else {
        return false;
    };
    let Some(value) = value.trim_start().strip_prefix('=') else {
        return false;
    };
    matches!(value.trim(), "0" | "OFF" | "FALSE")
}

/// The statement with any comments in front of it removed.
fn without_leading_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        let after = if let Some(after) = rest.strip_prefix("--") {
            // MySQL reads `--` as a comment only when whitespace follows it;
            // without that it is the subtraction operator written twice.
            if !after.starts_with([' ', '\t', '\r', '\n']) {
                return rest;
            }
            after.split_once('\n').map_or("", |(_, tail)| tail)
        } else if let Some(after) = rest.strip_prefix('#') {
            after.split_once('\n').map_or("", |(_, tail)| tail)
        } else if let Some(after) = rest.strip_prefix("/*") {
            after.split_once("*/").map_or("", |(_, tail)| tail)
        } else {
            return rest;
        };
        rest = after.trim_start();
    }
}

/// Whether the statement answers with rows, and so has to be streamed rather
/// than executed for a count of rows it changed.
fn is_a_read_query(sql: &str) -> bool {
    let words = words_of(sql);
    let first_word = words.split(' ').next().unwrap_or_default();
    matches!(
        first_word,
        // `ANALYZE` answers with rows both as `ANALYZE TABLE` and as MariaDB's
        // way to run a query and describe how it went.
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH" | "ANALYZE"
    )
}

pub struct MySqlProvider {
    /// What the connection was saved as.
    driver: DatabaseDriver,
    /// What answers on it, which need not be the same.
    server: Server,
    /// Where the pool's connection is, for a server whose list of running statements
    /// may leave out the comment that marks one.
    pool_session: Arc<Mutex<Option<ServerSession>>>,
    /// The same of the connection a transaction is held on.
    held_session: Mutex<Option<ServerSession>>,
    pool: RwLock<MySqlPool>,
    connect_options: MySqlConnectOptions,
    // Serializes every DB operation on the provider. The pool is already
    // `max_connections(1)`, so all physical access was serialized on that one
    // permit anyway; taking this lock first adds no real serialization cost.
    // What it buys: the health probe in `ensure_live_pool` never competes for
    // the connection with a legitimately long-running query issued by another
    // concurrent caller (which would otherwise make the probe time out and
    // trigger a spurious reconnect), and `reconnect` is inherently
    // single-flight -- two callers can never build and swap in two
    // replacement pools at once.
    op_lock: AsyncMutex<()>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// The transaction this connection is holding open, if any, and the one
    /// physical connection it lives on.
    ///
    /// Kept outside the pool on purpose. The pool closes a connection that has
    /// been idle for its idle timeout and retires one that reaches its maximum
    /// lifetime, and either would end a transaction mid-way with nothing said
    /// -- the reader's next statement would then run outside the transaction
    /// they believed they were in, and a commit would report success over work
    /// the server had already discarded.
    /// Lock order is `op_lock` first, then this, and never the other way
    /// round: an operation already inside `op_lock` may go on to take this
    /// one, so a caller holding this and waiting for `op_lock` would wedge
    /// the provider for good.
    held: AsyncMutex<Option<HeldTransaction>>,
    /// When the held transaction was opened, or nothing where none is.
    ///
    /// A plain lock rather than a field of `HeldTransaction` because
    /// `transaction_open_since` is synchronous -- whatever draws the reader's
    /// badge cannot await -- while `held` is an async lock that stays taken
    /// for as long as a statement inside the transaction is running. Reading
    /// `held` through `try_lock` would answer "nothing open" for the whole of
    /// a slow statement, which is exactly when the reader most needs to be
    /// told otherwise. Written only while `held` is taken, so the two cannot
    /// come to disagree.
    transaction_opened_at: Mutex<Option<Instant>>,
    /// The database this connection was last switched to. The switch is a round
    /// trip of its own, and on a distant server that costs as much as the query
    /// it precedes, so it is not repeated for a database already current.
    /// Cleared whenever the pool is replaced: a fresh connection has had no
    /// `USE` applied to it.
    current_database: Mutex<Option<String>>,
    /// Whether the session on the pool's connection was told to refuse writes.
    /// Cleared together with `current_database`.
    session_refuses_writes: AtomicBool,
    /// How long a transaction here may sit idle before it is given up on, or
    /// nothing where the reader asked for no limit.
    ///
    /// Read from the connection's own settings at connect time and kept, so
    /// that a transaction the reader opens by typing the statement themselves
    /// is guarded by the same number as one opened through the editor. Two
    /// numbers for the same thing is how a guard ends up meaning nothing.
    transaction_idle_limit: Option<Duration>,
    /// How long a result may go without a row before this connection gives up
    /// on it, or nothing where the reader asked for no limit.
    ///
    /// The reader's number, not this file's: a warehouse behind a tunnel may
    /// think for minutes before the first row, and a minute is the right
    /// answer only for a server that is close.
    row_stall_limit: Option<Duration>,
}

/// Bounds how long a silently dead physical connection can stall a caller
/// before this provider gives up on it and opens a replacement -- see
/// `ensure_live_pool` and `lend_a_connection`.
///
/// `max_connections(1)` means the pool has exactly one physical connection.
/// sqlx's own health checks (`test_before_acquire`, and the ping run when a
/// connection is handed back to the pool) have no timeout of their own, and
/// the connection-return bookkeeping after every query runs in a detached
/// background task. So when the connection goes silently dead -- a frozen
/// SSH tunnel, a laptop sleep/resume, a dropped VPN: no FIN/RST, packets
/// just stop flowing -- that background task's health check blocks on a
/// socket read that will never return, forever holding the pool's only
/// connection permit. Cancelling the caller that triggered it does not
/// help, because that background task isn't tied to the caller's future.
/// From then on every later call on the pool blocks forever too, since
/// there is no second connection to fall back to. This was reproduced with
/// an integration test that freezes the TCP path (via SIGSTOP on a proxy)
/// right after a successful query and observes every later query hang
/// indefinitely -- see `test_query_recovers_after_connection_silently_freezes`.
///
/// This bound bounds a `SELECT 1` round trip on a connection that is
/// already open -- no new TCP handshake, TLS negotiation, or MySQL auth
/// exchange, just one packet each way -- so it stays tight no matter how
/// far away the server is. It must NOT also bound the full `reconnect`
/// that runs when the probe fails; that op is a fundamentally heavier one
/// with its own, more generous budget -- see `RECONNECT_TIMEOUT`.
///
/// The probe that uses this runs while holding `op_lock`, so it can never
/// lose a race for the single connection to a concurrent legitimate query
/// and thus never mistakes "busy" for "dead".
const CONNECTION_HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds how long `reconnect` may take to open a brand-new physical
/// connection -- a fresh TCP handshake, TLS negotiation (when enabled), and
/// a full MySQL auth exchange -- once `ensure_live_pool`'s probe (bounded by
/// `CONNECTION_HEALTH_TIMEOUT`) has decided the current connection is dead.
///
/// This must be more generous than the health-check probe: the probe only
/// needs one round trip on a socket that is already open, while this builds
/// an entire connection from scratch. Over a real corporate network or VPN
/// path to a remote host, DNS resolution, TCP setup, TLS negotiation, and
/// MySQL's own greeting/auth round trips can legitimately add up to several
/// seconds even though the destination is perfectly healthy -- nothing like
/// the near-instant setup against a local Docker container. Reusing
/// `CONNECTION_HEALTH_TIMEOUT` (10s) for this used to make a slow-but-alive
/// remote host fail with "Timed out reconnecting to MySQL" even though it
/// would have connected fine given a little more time. 30 seconds gives that
/// legitimate case enough room while still failing within a bounded time
/// against a truly unreachable host.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds how long a caller waits for the NEXT row (or end-of-stream) once a
/// query is already streaming results. `CONNECTION_HEALTH_TIMEOUT` only
/// bounds a trivial `SELECT 1` on an otherwise-idle connection -- it never
/// runs concurrently with the caller's own query, since both are serialized
/// behind `op_lock` -- so it cannot catch a connection that goes silently
/// dead *while rows are still arriving*. Without a bound here,
/// `stream.try_next().await` blocked forever on exactly that stall, and
/// since `op_lock` is held for the whole call, every later call on this
/// provider -- including the next `ensure_live_pool`'s own reconnect attempt
/// -- then hung forever too, just trying to acquire that same permit.
/// Reproduced live against a real remote host with occasional network
/// flakiness.
///
/// Applied per-row rather than to the whole query, so a legitimately
/// large/slow result (`execute_query_streaming` has no row-count cap, for
/// "execute to file" exports) is never penalized as long as rows keep
/// arriving -- only a genuine stall trips it.
const ROW_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

fn mysql_ssl_mode(mode: SslMode) -> MySqlSslMode {
    match mode {
        SslMode::Disabled => MySqlSslMode::Disabled,
        SslMode::Require => MySqlSslMode::Required,
        SslMode::VerifyCa => MySqlSslMode::VerifyCa,
        SslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
    }
}

pub(crate) fn mysql_connect_options(config: &ConnectionConfig) -> MySqlConnectOptions {
    let mut opts = MySqlConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .username(&config.username)
        .database(config.database.as_deref().unwrap_or(""))
        .ssl_mode(mysql_ssl_mode(config.ssl_mode));
    // An empty password is still one to the driver, and the server refuses it for a
    // user that has none.
    if !config.password.is_empty() {
        opts = opts.password(&config.password);
    }
    if let Some(ca_path) = &config.ssl_ca_path {
        opts = opts.ssl_ca(ca_path);
    }
    if let Some(cert_path) = &config.ssl_client_cert_path {
        opts = opts.ssl_client_cert(cert_path);
    }
    if let Some(key_path) = &config.ssl_client_key_path {
        opts = opts.ssl_client_key(key_path);
    }
    opts
}

/// Codes of a refusal that has to do with who connects and to what, and nothing with
/// the settings sent on connecting. Trying again would only count as a failed login.
const REFUSED_FOR_GOOD: &[u16] = &[1040, 1044, 1045, 1049, 1129, 1130, 1203, 1226, 1862];

/// How long the server may take to say what it is.
const IDENTIFICATION_TIMEOUT: Duration = Duration::from_secs(10);

fn pool_options(server: Server, session: &Arc<Mutex<Option<ServerSession>>>) -> MySqlPoolOptions {
    let options = MySqlPoolOptions::new().max_connections(1);
    if server != Server::SingleStore {
        return options;
    }
    let session = session.clone();
    options.after_connect(move |connection, _| {
        let session = session.clone();
        Box::pin(async move {
            let opened = settle_a_singlestore_session(connection).await;
            *session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = opened;
            Ok(())
        })
    })
}

/// Has vectors sent as text, which they are not by default, and asks where the session
/// is. A server too old for either is used without.
async fn settle_a_singlestore_session(
    connection: &mut sqlx::MySqlConnection,
) -> Option<ServerSession> {
    if let Err(error) = sqlx::raw_sql("SET vector_type_project_format = JSON")
        .execute(&mut *connection)
        .await
    {
        log::debug!("the server does not say vectors as text: {error:#}");
    }
    match sqlx::raw_sql("SELECT AGGREGATOR_ID(), CONNECTION_ID()")
        .fetch_one(&mut *connection)
        .await
    {
        Ok(row) => Some(ServerSession {
            node: cell_text(&row, 0)?,
            id: cell_text(&row, 1)?,
        }),
        Err(error) => {
            log::debug!("the server does not say which session this is: {error:#}");
            None
        }
    }
}

/// Asks the server what it is. `None` where it is MySQL or MariaDB or does not say.
///
/// `resembles_mysql_only` is for a server that refused what MySQL takes: only then are
/// questions asked that MySQL answers with an error.
async fn which_server(pool: &MySqlPool, resembles_mysql_only: bool) -> Option<Server> {
    let answer = |sql: &'static str| async move {
        match tokio::time::timeout(IDENTIFICATION_TIMEOUT, sqlx::raw_sql(sql).fetch_one(pool)).await
        {
            Ok(Ok(row)) => Some(row),
            Ok(Err(error)) => {
                log::debug!("asking the server what it is with `{sql}`: {error:#}");
                None
            }
            Err(_) => None,
        }
    };
    let (version, comment) = match answer("SELECT VERSION(), @@version_comment").await {
        Some(row) => (
            cell_text(&row, 0).unwrap_or_default(),
            cell_text(&row, 1).unwrap_or_default(),
        ),
        None => Default::default(),
    };
    if let Some(server) = Server::from_version(&version, &comment) {
        return Some(server);
    }
    for server in [Server::StarRocks, Server::SingleStore] {
        let is_worth_asking = resembles_mysql_only
            || (server == Server::StarRocks && Server::may_be_a_build_of_starrocks(&comment));
        if is_worth_asking
            && let Some(question) = server.telling_question()
            && answer(question).await.is_some()
        {
            return Some(server);
        }
    }
    None
}

/// Whether the server refused something other than the login itself.
fn refused_the_settings(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(database) = error else {
        return false;
    };
    database
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .is_none_or(|error| !REFUSED_FOR_GOOD.contains(&error.number()))
}

/// Opens the pool with the settings that suit the server at the other end, which a
/// connection saved as MySQL need not say.
async fn open_the_pool(
    options: MySqlConnectOptions,
    expected: Server,
    session: &Arc<Mutex<Option<ServerSession>>>,
) -> sqlx::Result<(MySqlPool, MySqlConnectOptions, Server)> {
    let open = |server: Server| {
        let settled = server.session_settings(options.clone());
        async move {
            let pool = pool_options(server, session)
                .connect_with(settled.clone())
                .await?;
            Ok::<_, sqlx::Error>((pool, settled))
        }
    };
    let (opened_for, pool, settled, found) = match open(expected).await {
        Ok((pool, settled)) => {
            let found = which_server(&pool, false).await.unwrap_or(expected);
            (expected, pool, settled, found)
        }
        Err(error) if expected.takes_the_settings_of_mysql() && refused_the_settings(&error) => {
            let opened_for = Server::StarRocks;
            let Ok((pool, settled)) = open(opened_for).await else {
                return Err(error);
            };
            match which_server(&pool, true).await {
                Some(found) if !found.takes_the_settings_of_mysql() => {
                    (opened_for, pool, settled, found)
                }
                _ => {
                    pool.close().await;
                    return Err(error);
                }
            }
        }
        Err(error) => return Err(error),
    };
    if found != expected {
        log::info!("the server behind a connection saved as {expected:?} is {found:?}");
    }
    let needs_no_other_session = found != Server::SingleStore
        && found.takes_the_settings_of_mysql() == opened_for.takes_the_settings_of_mysql();
    if found == opened_for || needs_no_other_session {
        return Ok((pool, settled, found));
    }
    pool.close().await;
    let (pool, settled) = open(found).await?;
    Ok((pool, settled, found))
}

impl MySqlProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        // Single connection: `execute_query` relies on `USE` staying applied
        // for the query that follows it, which only holds when both run on the
        // same physical connection. The metadata queries are fully qualified,
        // so serializing them through one connection is acceptable for a
        // single-user GUI client.
        let pool_session = Arc::new(Mutex::new(None));
        let (pool, connect_options, server) = open_the_pool(
            mysql_connect_options(config),
            Server::of_driver(config.driver),
            &pool_session,
        )
        .await
        .with_context(|| format!("Failed to connect to {}", config.driver))?;
        Ok(Self {
            driver: config.driver,
            server,
            pool_session,
            held_session: Mutex::new(None),
            pool: RwLock::new(pool),
            connect_options,
            op_lock: AsyncMutex::new(()),
            statements: StatementTracker::new(),
            held: AsyncMutex::new(None),
            transaction_opened_at: Mutex::new(None),
            current_database: Mutex::new(None),
            session_refuses_writes: AtomicBool::new(false),
            transaction_idle_limit: config.transaction_idle_limit(),
            row_stall_limit: config.row_stall_limit(),
        })
    }

    fn default_value(&self, stored: Option<Vec<u8>>) -> Option<String> {
        let stored = stored.map(bytes_to_string);
        if self.driver == DatabaseDriver::MariaDb {
            stored.and_then(mariadb_default_value)
        } else {
            stored
        }
    }

    /// Returns a cheap clone of the pool currently in use, without probing
    /// that its connection is actually alive. The metadata/schema calls use
    /// this directly (they are always small, fast, well-known statements) and
    /// skip the liveness probe to keep schema browsing snappy on remote or
    /// tunneled connections. They still self-heal: the next `execute_query`,
    /// `execute_query_streaming`, or `ping` probes the connection and, on a
    /// silent death, swaps in a fresh pool via `reconnect`, after which this
    /// returns that fresh pool. A metadata call that lands on a
    /// silently-dead connection is bounded two ways so it can never hang
    /// forever holding `op_lock`: a connection dead *before* acquire is
    /// bounded by sqlx's acquire timeout, and one that dies *mid-fetch* is
    /// bounded by `bounded_metadata` (`ROW_FETCH_TIMEOUT`). Either way the
    /// call errors rather than wedging the provider, and the next probe-based
    /// call reconnects.
    /// Says the connection no longer has any database selected. Called whenever
    /// the pool is replaced.
    fn forget_the_current_database(&self) {
        *self
            .current_database
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.session_refuses_writes.store(false, Ordering::Relaxed);
    }

    fn the_current_database(&self) -> Option<String> {
        self.current_database
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Switches the connection's database, unless it is already the one asked
    /// for. Must be called while holding `op_lock`, which is what makes the
    /// remembered name true of the one physical connection.
    async fn switch_to(
        &self,
        connection: &mut sqlx::MySqlConnection,
        database: &str,
    ) -> Result<()> {
        if !needs_a_switch(self.the_current_database().as_deref(), database) {
            return Ok(());
        }
        // Must use the text protocol; MySQL rejects `USE` in the
        // prepared-statement protocol (error 1295).
        let use_stmt = format!("USE {}", self.server.quoted_database(database));
        within_a_round_trip(
            sqlx::raw_sql(AssertSqlSafe(use_stmt.as_str())).execute(&mut *connection),
        )
        .await
        .context("Failed to switch database")?;
        *self
            .current_database
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(database.to_string());
        Ok(())
    }

    /// Switches the database on the held connection, unless it is already the
    /// one asked for.
    ///
    /// Deliberately does not touch `current_database`. That memo describes the
    /// pool's one connection, and writing the held connection's database into
    /// it would make the next pooled query skip a `USE` it still needs and run
    /// against whatever database the pool was last left on.
    async fn switch_the_held_connection_to(
        &self,
        transaction: &mut HeldTransaction,
        database: &str,
    ) -> Result<()> {
        if !needs_a_switch(Some(transaction.database.as_str()), database) {
            return Ok(());
        }
        let use_stmt = format!("USE {}", self.server.quoted_database(database));
        tokio::time::timeout(
            ROW_FETCH_TIMEOUT,
            sqlx::raw_sql(AssertSqlSafe(use_stmt.as_str())).execute(&mut transaction.connection),
        )
        .await
        .context("Timed out switching database -- the connection stalled")?
        .context("Failed to switch database")?;
        transaction.database = database.to_string();
        Ok(())
    }

    /// Opens a transaction on a connection of its own and keeps hold of it.
    ///
    /// `opening_statement` is the SQL that opens it, so the reader's own
    /// wording survives: `START TRANSACTION WITH CONSISTENT SNAPSHOT` and
    /// `SET autocommit = 0` do not mean the same thing as a bare `START
    /// TRANSACTION` and must not be quietly replaced by one.
    ///
    /// Called with `op_lock` and then `held` already taken, in that order.
    async fn open_a_held_transaction(
        &self,
        held: &mut Option<HeldTransaction>,
        database: &str,
        abandoned_after: Option<Duration>,
        opening_statement: &str,
        tag: Option<&str>,
    ) -> Result<QueryResult> {
        if held.is_some() {
            anyhow::bail!(
                "A transaction is already open on this connection -- commit or roll it back \
                 before opening another."
            );
        }
        // A connection of its own, never one from the pool. The pool is
        // `max_connections(1)` and sqlx 0.9 defaults to closing a connection
        // idle for 10 minutes and retiring one that reaches 30 minutes of
        // life, both enforced on the connection once it is back in the pool.
        // A transaction staged while the reader reads over their own diff
        // would be closed underneath them and rolled back by the server with
        // nothing said: the next statement would run outside the transaction
        // they believe they are in, and the commit after it would report
        // success over work that no longer existed.
        let mut connection =
            <sqlx::MySqlConnection as sqlx::Connection>::connect_with(&self.connect_options)
                .await
                .context("Failed to open a connection for the transaction")?;
        if self.server == Server::SingleStore {
            let session = settle_a_singlestore_session(&mut connection).await;
            self.remember_the_held_session(session);
        }

        // The one guard that survives the editor being killed. MySQL upstream
        // has no idle-transaction killer of its own -- `kill_idle_transaction`
        // is Percona's -- so the honest tool is to have the server close the
        // connection when it goes silent, which is what makes InnoDB roll the
        // transaction back. `wait_timeout` and not `interactive_timeout`
        // because sqlx does not send the `CLIENT_INTERACTIVE` capability flag
        // on connect (its client capability set is built in
        // `MySqlStream::with_socket`), and it is that flag which would make
        // the server seed this session's wait from `interactive_timeout`
        // instead. The unit is seconds, and MySQL accepts 1..=31536000.
        // Nothing is set where no limit was asked for: the reader stepping
        // through a migration by hand has said they want none, and a value
        // invented here would close their connection under them. SingleStore knows
        // the variable and does nothing with it.
        if let Some(abandoned_after) = abandoned_after {
            let seconds = abandoned_after.as_secs().clamp(1, 31_536_000);
            sqlx::raw_sql(AssertSqlSafe(
                format!("SET SESSION wait_timeout = {seconds}").as_str(),
            ))
            .execute(&mut connection)
            .await
            .context("Failed to set the transaction's abandonment guard")?;
        }

        let mut transaction = HeldTransaction {
            connection,
            database: String::new(),
        };
        self.switch_the_held_connection_to(&mut transaction, database)
            .await?;
        let answer = run_the_statement(
            &mut transaction.connection,
            self.server,
            opening_statement,
            0,
            self.row_stall_limit,
            tag,
        )
        .await?;
        self.remember_the_transaction_opened(Some(Instant::now()));
        *held = Some(transaction);
        Ok(answer)
    }

    /// Takes the held transaction out and lets its connection go.
    ///
    /// Dropping the connection is what ends the transaction on the server:
    /// the socket closing makes InnoDB roll back whatever was still open on
    /// it, so nothing is left half-applied even when the statement that was
    /// supposed to end it failed.
    fn release_the_transaction(&self, held: &mut Option<HeldTransaction>) {
        *held = None;
        self.remember_the_transaction_opened(None);
    }

    fn remember_the_held_session(&self, session: Option<ServerSession>) {
        *self
            .held_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = session;
    }

    /// The session a statement of the console runs on: that of the open transaction, or
    /// the pool's.
    fn running_session(&self) -> Option<ServerSession> {
        let of = |session: &Mutex<Option<ServerSession>>| {
            session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        };
        if self.transaction_open_since().is_some() {
            of(&self.held_session)
        } else {
            of(&self.pool_session)
        }
    }

    /// What an error means to whoever waits for the statement.
    ///
    /// The servers that only resemble MySQL word the end of a stopped statement as they
    /// like, some of them as a failure of the query, so there any refusal that follows
    /// the request to stop is taken for its answer.
    fn explained(&self, error: anyhow::Error, running: &RunningGuard<'_>) -> anyhow::Error {
        let error = running.explained(error);
        if !self.server.has_a_catalog_of_its_own()
            || !running.was_cancelled()
            || is_interruption(&error)
        {
            return error;
        }
        let was_refused = error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::Database(_))
            )
        });
        if !was_refused {
            return error;
        }
        log::debug!("the statement was stopped on request: {error:#}");
        StatementCancelled.into()
    }

    fn remember_the_transaction_opened(&self, at: Option<Instant>) {
        *self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = at;
    }

    /// Takes the pool's connection, with `database` current on it.
    ///
    /// The pool pings a connection before it lends it, and on one that died in
    /// silence it waits for the answer as long as its own limit of 30 seconds.
    /// With [`RECONNECT_TIMEOUT`] on top of that the caller would wait a minute,
    /// so the ping gets the time a round trip deserves. A new connection that
    /// takes longer to open gets its full time in `reconnect`.
    async fn lend_a_connection(
        &self,
        pool: &MySqlPool,
        database: &str,
    ) -> Result<sqlx::pool::PoolConnection<sqlx::MySql>> {
        let mut connection = within_a_round_trip(pool.acquire())
            .await
            .context("Failed to take a connection for the query")?;
        self.switch_to(&mut connection, database).await?;
        Ok(connection)
    }

    /// Opens the transaction a statement of a read-only connection runs in, where
    /// the server refuses whatever writes.
    ///
    /// The session is told as well as the transaction: DDL ends the transaction
    /// it finds and would then run outside it. Dropped rather than ended by
    /// whoever asked for it: sqlx then rolls it back before the connection is
    /// used again, which costs the reader no round trip.
    async fn begin_read_only<'connection>(
        &self,
        connection: &'connection mut sqlx::MySqlConnection,
    ) -> Result<sqlx::Transaction<'connection, sqlx::MySql>> {
        self.session_refuses_writes.store(true, Ordering::Relaxed);
        within_a_round_trip(
            connection.begin_with("SET SESSION TRANSACTION READ ONLY; START TRANSACTION READ ONLY"),
        )
        .await
        .context("Failed to open a read-only transaction")
    }

    /// Checks a statement of a read-only connection. Where the server refuses writes when
    /// asked to, only what it would let through is refused here; where it does not, the
    /// words of the statement are all there is to go by.
    fn access_to_read_only(&self, sql: &str) -> Result<Access> {
        if self.server.refuses_writes_when_asked() {
            crate::read_only::check_statement(sql, crate::read_only::Language::MySql)?;
            Ok(Access::ReadOnly)
        } else {
            self.server.check_reads_only(sql)?;
            Ok(Access::ReadAndWrite)
        }
    }

    /// Undoes what [`Self::begin_read_only`] left on the session.
    async fn allow_writes(&self, connection: &mut sqlx::MySqlConnection) -> Result<()> {
        if !self.session_refuses_writes.load(Ordering::Relaxed) {
            return Ok(());
        }
        within_a_round_trip(
            sqlx::raw_sql(AssertSqlSafe("SET SESSION TRANSACTION READ WRITE"))
                .execute(&mut *connection),
        )
        .await
        .context("Failed to allow writes on the session again")?;
        self.session_refuses_writes.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// One attempt at the caller's SQL on the pool.
    async fn run_the_query(
        &self,
        pool: &MySqlPool,
        database: &str,
        sql: &str,
        access: Access,
        tag: Option<&str>,
    ) -> Result<QueryResult> {
        let asked_at = Instant::now();
        let mut connection = self.lend_a_connection(pool, database).await?;
        let pool_wait_ms = asked_at.elapsed().as_millis() as u64;
        let limit = self.row_stall_limit;
        match access {
            Access::ReadAndWrite => {
                self.allow_writes(&mut connection).await?;
                run_the_statement(&mut connection, self.server, sql, pool_wait_ms, limit, tag).await
            }
            Access::ReadOnly => {
                let mut transaction = self.begin_read_only(&mut connection).await?;
                run_the_statement(&mut transaction, self.server, sql, pool_wait_ms, limit, tag)
                    .await
            }
        }
    }

    /// Runs a statement of the console outside any held transaction. Must be
    /// called while holding `op_lock`.
    async fn run_on_the_pool(
        &self,
        database: &str,
        sql: &str,
        access: Access,
        running: &RunningGuard<'_>,
    ) -> Result<QueryResult> {
        // The connection is not probed first. A probe is a round trip of its
        // own, and on a distant server it costs as much as the query it guards
        // -- measured against a stage server over a corporate link, a `SELECT 1`
        // and the query after it cost 195 ms each. So the query is sent straight
        // away, and only a failure meaning the connection died is answered by
        // reconnecting and sending it once more. A statement the server rejected
        // is never sent twice, and neither is one that may have half-applied.
        let pool = self.current_pool();
        let tag = Some(running.tag());
        match self.run_the_query(&pool, database, sql, access, tag).await {
            Err(error) if the_connection_died(&error) => {
                // A session that was ended on purpose to stop this statement is
                // not a dead connection: sending the statement again on a new
                // one would run what the reader had just stopped.
                if running.was_cancelled() {
                    return Err(StatementCancelled.into());
                }
                let fresh = self.reconnect().await?;
                self.run_the_query(&fresh, database, sql, access, tag).await
            }
            answer => answer,
        }
        .map_err(|error| self.explained(error, running))
    }

    async fn export_from_the_pool(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn crate::provider::RowSink,
        access: Access,
        running: &RunningGuard<'_>,
    ) -> Result<u64> {
        let pool = self.ensure_live_pool().await?;
        let mut connection = self.lend_a_connection(&pool, database).await?;
        let limit = self.row_stall_limit;
        let tag = Some(running.tag());
        let answer = match access {
            Access::ReadAndWrite => {
                self.allow_writes(&mut connection).await?;
                stream_into_the_sink(&mut connection, sql, sink, limit, tag).await
            }
            Access::ReadOnly => {
                let mut transaction = self.begin_read_only(&mut connection).await?;
                stream_into_the_sink(&mut transaction, sql, sink, limit, tag).await
            }
        };
        answer.map_err(|error| self.explained(error, running))
    }

    fn current_pool(&self) -> MySqlPool {
        self.pool
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Bounds a small, well-known metadata/catalog query by `ROW_FETCH_TIMEOUT`
    /// so a connection that silently dies mid-fetch cannot hang forever while
    /// `op_lock` is held. These statements are always fast, so the bound never
    /// fires on a healthy connection -- it only turns a wedged connection into
    /// a prompt error instead of a permanent hang. Not used for arbitrary
    /// user SQL or data-affecting DDL, which can legitimately run long and
    /// must not be cut off client-side while still executing server-side.
    /// Asks the catalogue one question and hands back the answer's second
    /// column, which is where `SHOW CREATE ...` puts the text.
    ///
    /// On a connection of its own when the shared one is busy. This provider
    /// holds a single physical connection and serialises everything on it, so
    /// a question asked while a result is still streaming waits for that result
    /// and then gives up -- and the reader, who only clicked a table to read
    /// its shape, is told the DDL could not be got. Reading a definition takes
    /// nothing away from the query that is running, so it does not have to
    /// queue behind it.
    async fn show_create(&self, sql: String, failure_context: &'static str) -> Result<String> {
        let row = match self.op_lock.try_lock() {
            Some(_guard) => {
                let pool = self.current_pool();
                let query = sqlx::query(AssertSqlSafe(sql.as_str())).fetch_one(&pool);
                Self::bounded_metadata(query, failure_context).await?
            }
            None => {
                use sqlx::Connection as _;
                let mut side = Self::bounded_metadata(
                    sqlx::MySqlConnection::connect_with(&self.connect_options),
                    failure_context,
                )
                .await?;
                let asked = sqlx::query(AssertSqlSafe(sql.as_str())).fetch_one(&mut side);
                let row = Self::bounded_metadata(asked, failure_context).await;
                // Closed here rather than dropped: a connection dropped mid-flight
                // leaves the server holding it until its own timeout.
                let _ = side.close().await;
                row?
            }
        };
        row.try_get::<Vec<u8>, _>(1)
            .map(bytes_to_string)
            .or_else(|_| row.try_get::<String, _>(1))
            .context("Failed to read the definition from the result")
    }

    async fn bounded_metadata<T>(
        future: impl std::future::Future<Output = sqlx::Result<T>>,
        failure_context: &'static str,
    ) -> Result<T> {
        tokio::time::timeout(ROW_FETCH_TIMEOUT, future)
            .await
            .with_context(|| format!("{failure_context} -- the connection stalled"))?
            .context(failure_context)
    }

    /// Asks a server that only resembles MySQL about itself, in plain text: it takes
    /// parameters for few statements or for none. Must be called while holding
    /// `op_lock`.
    async fn ask(
        &self,
        sql: &str,
        failure_context: &'static str,
    ) -> Result<Vec<sqlx::mysql::MySqlRow>> {
        let pool = self.current_pool();
        let rows = sqlx::raw_sql(AssertSqlSafe(sql)).fetch_all(&pool);
        Self::bounded_metadata(rows, failure_context).await
    }

    async fn ask_the_catalog(
        &self,
        query: &str,
        values: &[&str],
        failure_context: &'static str,
    ) -> Result<Vec<NamedRow>> {
        let sql = self.server.catalog_query(query, values);
        let rows = self.ask(&sql, failure_context).await?;
        Ok(rows.iter().map(named_row).collect())
    }

    /// The databases of StarRocks and Doris: those of the internal catalog, and those of
    /// every external one as `catalog.database`.
    ///
    /// An external catalog is a request to another system, which may be slow or down, so
    /// each has its own time on a connection of its own, and one that does not answer is
    /// left out and written to the log.
    async fn databases_of_the_catalogs(&self, internal: &str) -> Result<Vec<DatabaseInfo>> {
        let of_the_catalog = |catalog: &str| {
            format!(
                "SHOW DATABASES FROM {}",
                self.server.driver().quote_identifier(catalog)
            )
        };
        let rows = self
            .ask(&of_the_catalog(internal), "Failed to list databases")
            .await?;
        let mut databases: Vec<String> = rows.iter().filter_map(|row| cell_text(row, 0)).collect();

        // A connection saved as MySQL writes its queries for a server without catalogs.
        if Server::of_driver(self.driver) == self.server {
            let catalogs: Vec<String> =
                match self.ask("SHOW CATALOGS", "Failed to list catalogs").await {
                    Ok(rows) => rows
                        .iter()
                        .map(named_row)
                        .filter_map(|row| {
                            let name = row.get("catalog").or(row.get("catalogname"))?;
                            (name != internal).then(|| name.to_string())
                        })
                        .collect(),
                    Err(error) => {
                        log::warn!("external catalogs are not listed: {error:#}");
                        Vec::new()
                    }
                };
            if !catalogs.is_empty() {
                databases.extend(self.databases_of_external(&catalogs, of_the_catalog).await);
            }
        }
        Ok(databases
            .into_iter()
            .filter(|name| !self.server.hides_database(name))
            .map(|name| DatabaseInfo { name })
            .collect())
    }

    async fn databases_of_external(
        &self,
        catalogs: &[String],
        of_the_catalog: impl Fn(&str) -> String,
    ) -> Vec<String> {
        let answers = catalogs.iter().map(|catalog| {
            let sql = of_the_catalog(catalog);
            tokio::time::timeout(CONTROL_TIMEOUT, async move {
                let mut side = sqlx::MySqlConnection::connect_with(&self.connect_options).await?;
                let rows = sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
                    .fetch_all(&mut side)
                    .await?;
                side.close().await?;
                Ok::<_, sqlx::Error>(rows)
            })
        });
        let answers = futures::future::join_all(answers).await;
        let mut databases = Vec::new();
        for (catalog, listed) in catalogs.iter().zip(answers) {
            match listed {
                Ok(Ok(rows)) => databases.extend(
                    rows.iter()
                        .filter_map(|row| cell_text(row, 0))
                        .filter(|database| !database.eq_ignore_ascii_case("information_schema"))
                        .map(|database| format!("{catalog}.{database}")),
                ),
                Ok(Err(error)) => {
                    log::warn!("the catalog {catalog} does not list its databases: {error:#}")
                }
                Err(_) => log::warn!("the catalog {catalog} did not list its databases in time"),
            }
        }
        databases
    }

    async fn tables_from_the_catalog(&self, database: &str) -> Result<Vec<TableInfo>> {
        const FAILED: &str = "Failed to list tables";
        let rows = match self.server.split_database(database) {
            (Some(_), _) => {
                let sql = format!(
                    "SHOW FULL TABLES FROM {}",
                    self.server.quoted_database(database)
                );
                self.ask(&sql, FAILED).await?
            }
            (None, name) => {
                let sql = self
                    .server
                    .catalog_query(mysql_family::TABLES_QUERY, &[name]);
                self.ask(&sql, FAILED).await?
            }
        };
        Ok(rows
            .iter()
            .filter_map(|row| {
                mysql_family::table_from_row(
                    cell_text(row, 0).as_deref(),
                    cell_text(row, 1).as_deref(),
                )
            })
            .collect())
    }

    /// The columns of `table`, or of every table of the database.
    async fn columns_from_the_catalog(
        &self,
        database: &str,
        table: Option<&str>,
    ) -> Result<std::collections::HashMap<String, Vec<ColumnInfo>>> {
        const FAILED: &str = "Failed to describe the tables";
        let (_, name) = self.server.split_database(database);
        let rows = match table {
            Some(table) => {
                self.ask_the_catalog(mysql_family::TABLE_COLUMNS_QUERY, &[name, table], FAILED)
                    .await?
            }
            None => {
                self.ask_the_catalog(mysql_family::COLUMNS_QUERY, &[name], FAILED)
                    .await?
            }
        };
        let mut tables: std::collections::HashMap<String, Vec<ColumnInfo>> =
            std::collections::HashMap::new();
        for row in &rows {
            let Some(table) = row.get("tablename") else {
                continue;
            };
            tables
                .entry(table.to_string())
                .or_default()
                .push(mysql_family::column_from_catalog(row));
        }
        for columns in tables.values_mut() {
            self.server.settle_the_key(columns);
        }
        if self.server == Server::TiDb {
            let random = self
                .ask_the_catalog(mysql_family::TIDB_AUTO_RANDOM_QUERY, &[name], FAILED)
                .await?;
            for row in &random {
                if let Some(columns) = row.get("tablename").and_then(|table| tables.get_mut(table))
                {
                    mysql_family::mark_the_random_key(columns);
                }
            }
        }
        Ok(tables)
    }

    async fn columns_of_an_external_table(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<ColumnInfo>> {
        let sql = format!(
            "SHOW FULL COLUMNS FROM {}",
            self.server.quoted_table(database, table)
        );
        let rows = self.ask(&sql, "Failed to describe table").await?;
        Ok(rows
            .iter()
            .filter_map(|row| mysql_family::column_from_show(&named_row(row)))
            .collect())
    }

    async fn columns_of_one_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        if self.server.split_database(database).0.is_some() {
            return self.columns_of_an_external_table(database, table).await;
        }
        let mut tables = self.columns_from_the_catalog(database, Some(table)).await?;
        let columns = tables.remove(table);
        // Asked for by a name in other letters than the server's own.
        Ok(columns
            .or_else(|| tables.into_values().next())
            .unwrap_or_default())
    }

    async fn indexes_from_the_catalog(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<IndexInfo>> {
        const FAILED: &str = "Failed to list indexes";
        let query = match self.server {
            Server::TiDb => mysql_family::TIDB_INDEXES_QUERY,
            Server::StarRocks | Server::Doris => {
                // The tables of an external catalog have no indexes to these servers.
                if self.server.split_database(database).0.is_some() {
                    return Ok(Vec::new());
                }
                let sql = format!(
                    "SHOW INDEX FROM {}",
                    self.server.quoted_table(database, table)
                );
                let rows = self.ask(&sql, FAILED).await?;
                let rows: Vec<NamedRow> = rows.iter().map(named_row).collect();
                let mut indexes = mysql_family::indexes_from_rows(self.server, &rows);
                if !indexes.iter().any(|index| index.name == "PRIMARY") {
                    let columns = self.model_columns(database, table).await?;
                    if let Some(key) = mysql_family::key_of_the_model(&columns) {
                        indexes.insert(0, key);
                    }
                }
                return Ok(indexes);
            }
            Server::MySql | Server::MariaDb | Server::SingleStore => mysql_family::INDEXES_QUERY,
        };
        let rows = self
            .ask_the_catalog(query, &[database, table], FAILED)
            .await?;
        Ok(mysql_family::indexes_from_rows(self.server, &rows))
    }

    /// The columns with their keys as the server calls them.
    async fn model_columns(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let (_, name) = self.server.split_database(database);
        let rows = self
            .ask_the_catalog(
                mysql_family::TABLE_COLUMNS_QUERY,
                &[name, table],
                "Failed to read the key of the table",
            )
            .await?;
        Ok(rows.iter().map(mysql_family::column_from_catalog).collect())
    }

    /// The functions written by users: these servers list them apart from their catalog,
    /// and have no procedures there.
    async fn functions_from_the_list(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        if self.server.split_database(database).0.is_some() {
            return Ok(Vec::new());
        }
        // The one statement that takes no catalog in front of the database.
        let sql = format!(
            "SHOW FULL FUNCTIONS FROM {}",
            self.server.driver().quote_identifier(database)
        );
        let rows = self.ask(&sql, "Failed to list functions").await?;
        Ok(rows
            .iter()
            .map(named_row)
            .filter_map(|row| {
                Some(ProcedureInfo {
                    name: row.get("signature")?.to_string(),
                    kind: ProcedureKind::Function,
                    definition: row.get("properties").map(str::to_string),
                })
            })
            .collect())
    }

    async fn ddl_from_the_server(&self, database: &str, table: &str) -> Result<String> {
        const FAILED: &str = "Failed to get table DDL";
        let ddl = self
            .definition(&self.server.ddl_queries(database, table), FAILED)
            .await?;
        if self.server != Server::TiDb {
            return Ok(ddl);
        }
        let Some(_guard) = self.op_lock.try_lock() else {
            return Ok(ddl);
        };
        let replica = self
            .ask_the_catalog(mysql_family::TIDB_TIFLASH_QUERY, &[database, table], FAILED)
            .await?;
        let name = self.server.quoted_table(database, table);
        Ok(
            match replica
                .first()
                .and_then(|replica| mysql_family::tiflash_statement(&name, replica))
            {
                Some(statement) => format!("{};\n\n{statement}\n", ddl.trim_end_matches(';')),
                None => ddl,
            },
        )
    }

    /// The second column of the first of `queries` that the server answers, on a
    /// connection of its own when the shared one is busy, for the reason given on
    /// [`Self::show_create`].
    async fn definition(
        &self,
        queries: &[String],
        failure_context: &'static str,
    ) -> Result<String> {
        let mut refusal = None;
        let guard = self.op_lock.try_lock();
        let mut side = match guard {
            Some(_) => None,
            None => Some(
                Self::bounded_metadata(
                    sqlx::MySqlConnection::connect_with(&self.connect_options),
                    failure_context,
                )
                .await?,
            ),
        };
        let mut definition = None;
        for query in queries {
            let statement = sqlx::raw_sql(AssertSqlSafe(query.as_str()));
            let answer = match &mut side {
                Some(side) => {
                    Self::bounded_metadata(statement.fetch_one(&mut *side), failure_context).await
                }
                None => {
                    let pool = self.current_pool();
                    Self::bounded_metadata(statement.fetch_one(&pool), failure_context).await
                }
            };
            match answer {
                Ok(row) => {
                    definition = cell_text(&row, 1);
                    break;
                }
                // The first refusal is the one that says what is wrong with a table.
                Err(error) => {
                    refusal.get_or_insert(error);
                }
            }
        }
        if let Some(side) = side
            && let Err(error) = side.close().await
        {
            log::warn!("closing a connection that read a definition: {error:#}");
        }
        match (definition, refusal) {
            (Some(definition), _) => Ok(definition),
            (None, Some(refusal)) => Err(refusal),
            (None, None) => {
                Err(anyhow::anyhow!("the server printed nothing").context(failure_context))
            }
        }
    }

    async fn users_from_the_server(&self) -> Result<Vec<UserInfo>> {
        const FAILED: &str = "Failed to list users";
        if self.server == Server::Doris {
            let rows = self.ask("SHOW ALL GRANTS", FAILED).await?;
            return Ok(rows
                .iter()
                .map(named_row)
                .filter_map(|row| {
                    let (name, host) = mysql_family::split_user(row.get("useridentity")?);
                    let grants = mysql_family::doris_grants(&row);
                    Some(UserInfo { name, host, grants })
                })
                .collect());
        }
        let accounts: Vec<(String, String)> = match self.server {
            Server::StarRocks => {
                let rows = self.ask("SHOW USERS", FAILED).await?;
                rows.iter()
                    .filter_map(|row| Some(mysql_family::split_user(&cell_text(row, 0)?)))
                    .collect()
            }
            Server::SingleStore => {
                self.accounts(
                    "-- name: ListUsers :many\n\
                     SELECT USER, HOST FROM information_schema.users ORDER BY USER, HOST",
                )
                .await?
            }
            _ => {
                self.accounts(
                    "-- name: ListUsers :many\n\
                     SELECT User, Host FROM mysql.user ORDER BY User, Host",
                )
                .await?
            }
        };
        let mut users = Vec::with_capacity(accounts.len());
        for (name, host) in accounts {
            let driver = self.server.driver();
            let sql = format!(
                "SHOW GRANTS FOR {}@{}",
                driver.quote_string(&name),
                driver.quote_string(&host)
            );
            let grants = match self.ask(&sql, "Failed to read grants").await {
                Ok(rows) => rows
                    .iter()
                    .filter_map(|row| match named_row(row).get("grants") {
                        Some(grant) => Some(grant.to_string()),
                        None => cell_text(row, 0),
                    })
                    .collect(),
                Err(error) => {
                    log::warn!("the grants of a user are not listed: {error:#}");
                    Vec::new()
                }
            };
            users.push(UserInfo { name, host, grants });
        }
        Ok(users)
    }

    async fn accounts(&self, sql: &str) -> Result<Vec<(String, String)>> {
        let rows = self.ask(sql, "Failed to list users").await?;
        Ok(rows
            .iter()
            .filter_map(|row| Some((cell_text(row, 0)?, cell_text(row, 1).unwrap_or_default())))
            .collect())
    }

    /// Opens a brand-new pool against the original connection options and
    /// swaps it in for future calls.
    ///
    /// The stale pool is simply dropped, never closed: `Pool::close()` waits
    /// for every outstanding connection permit to be released, which a
    /// wedged pool (see `CONNECTION_HEALTH_TIMEOUT`) will never do. Dropping
    /// it leaks the one stuck background task/socket for the life of the
    /// process, which is an acceptable trade against hanging every future
    /// query on this connection forever.
    async fn reconnect(&self) -> Result<MySqlPool> {
        let fresh = tokio::time::timeout(
            RECONNECT_TIMEOUT,
            pool_options(self.server, &self.pool_session)
                .connect_with(self.connect_options.clone()),
        )
        .await
        .with_context(|| format!("Timed out reconnecting to {}", self.driver))?
        .with_context(|| format!("Failed to reconnect to {}", self.driver))?;
        self.forget_the_current_database();
        *self
            .pool
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh.clone();
        Ok(fresh)
    }

    /// Confirms the current pool's connection is actually responsive within
    /// `CONNECTION_HEALTH_TIMEOUT`, transparently reconnecting (bounded by
    /// the separate, more generous `RECONNECT_TIMEOUT`) if not. Used by
    /// callers -- `ping`, `execute_query`, `execute_query_streaming` --
    /// where hanging forever on a silently dead connection is exactly the
    /// bug being guarded against; the probe itself never runs the caller's
    /// own (possibly long-running) SQL, so a legitimately slow query is
    /// never mistaken for a dead connection.
    ///
    /// Must be called while holding `op_lock`. That guarantees no other query
    /// is using the single connection, so the probe reflects the connection's
    /// real liveness rather than losing a race for the permit against a
    /// concurrent long query (which would otherwise cause a spurious
    /// reconnect and briefly break the single-connection invariant).
    async fn ensure_live_pool(&self) -> Result<MySqlPool> {
        let pool = self.current_pool();
        let probe = tokio::time::timeout(
            CONNECTION_HEALTH_TIMEOUT,
            sqlx::raw_sql("SELECT 1").execute(&pool),
        )
        .await;
        match probe {
            Ok(Ok(_)) => Ok(pool),
            _ => self.reconnect().await,
        }
    }

    /// Reads the grant statements for a single account. SHOW GRANTS does not
    /// accept bind parameters, so the account is quoted inline; single quotes
    /// are escaped to keep the statement well-formed. A backslash means
    /// different things in a string in different sessions and nothing in
    /// backticks, which cannot hold the empty name of an anonymous account.
    async fn show_grants(&self, user: &str, host: &str) -> Result<Vec<String>> {
        let quoted = |name: &str| {
            if name.contains('\\') {
                self.driver.quote_identifier(name)
            } else {
                format!("'{}'", name.replace('\'', "''"))
            }
        };
        let sql = format!("SHOW GRANTS FOR {}@{}", quoted(user), quoted(host));
        let pool = self.current_pool();
        let query = sqlx::query(AssertSqlSafe(sql.as_str())).fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to read grants").await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                row.try_get::<Vec<u8>, _>(0)
                    .ok()
                    .map(bytes_to_string)
                    .or_else(|| row.try_get::<String, _>(0).ok())
            })
            .collect())
    }
}

/// What a statement on the pool's connection may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    ReadAndWrite,
    ReadOnly,
}

/// Bounds one exchange that comes before the caller's statement. One that takes
/// too long reads as a connection that died, and since nothing of the caller's
/// was sent over it yet, the statement may be tried on another.
async fn within_a_round_trip<T>(
    exchange: impl std::future::Future<Output = sqlx::Result<T>>,
) -> sqlx::Result<T> {
    tokio::time::timeout(CONNECTION_HEALTH_TIMEOUT, exchange)
        .await
        .unwrap_or(Err(sqlx::Error::PoolTimedOut))
}

/// Runs one statement and reads back whatever it answers with.
///
/// Generic over the executor rather than written once per executor: the pool
/// and the connection a transaction is held on are two different executors,
/// and the row streaming and cell capping below are delicate enough that a
/// second copy of them would drift away from this one.
///
/// The executor is taken by value and used exactly once, because that is the
/// shape both callers can satisfy -- `&MySqlPool` is `Copy` but the held
/// connection arrives as `&mut MySqlConnection`, which is not -- so the
/// database switch has to have happened before this is called.
///
/// Everything the reader types goes over the text protocol, reads and writes
/// alike. MySQL permits only a fixed list of statements as prepared
/// statements and rejects the rest with error 1295; `START TRANSACTION`,
/// `USE`, `SAVEPOINT` and stored-program DDL are all absent from that list,
/// so a driver that prepares user SQL fails on them one keyword at a time and
/// every such failure reads to the reader as their own SQL being wrong.
/// Chasing the list with a predicate is a game that cannot be won, and the
/// prepared protocol buys nothing here anyway: console SQL carries its values
/// inline and binds no parameters. One protocol for all of it is the only
/// version that cannot be incomplete.
/// Takes the connection itself rather than something to run on, because the
/// read below needs two turns on it: the rows, and then -- only when there
/// were none -- what columns the statement would have returned. It has to be
/// the same connection: a table created inside the reader's transaction does
/// not exist for any other.
async fn run_the_statement(
    connection: &mut sqlx::MySqlConnection,
    server: Server,
    sql: &str,
    pool_wait_ms: u64,
    row_stall_limit: Option<Duration>,
    tag: Option<&str>,
) -> Result<QueryResult> {
    let start = Instant::now();
    let prefixed = format!(
        "{}{}{}",
        crate::application_name_comment(crate::DEFAULT_APPLICATION_NAME),
        tag_comment(tag),
        sql
    );

    if is_a_read_query(sql) {
        return stream_the_rows(connection, &prefixed, start, pool_wait_ms, row_stall_limit).await;
    }
    if server == Server::SingleStore && mysql_family::profiles_a_statement(&words_of(sql)) {
        sqlx::raw_sql(AssertSqlSafe(prefixed.as_str()))
            .execute(&mut *connection)
            .await
            .context("Query execution failed")?;
        return stream_the_rows(
            connection,
            "SHOW PROFILE JSON",
            start,
            pool_wait_ms,
            row_stall_limit,
        )
        .await;
    }
    if server.has_a_catalog_of_its_own() {
        return collect_whatever_comes(connection, &prefixed, start, pool_wait_ms).await;
    }

    let result = sqlx::raw_sql(AssertSqlSafe(prefixed.as_str()))
        .execute(&mut *connection)
        .await
        .context("Query execution failed")?;
    let execution_time_ms = start.elapsed().as_millis() as u64;
    Ok(QueryResult {
        raw_documents: None,
        columns: vec![],
        rows: vec![],
        rows_affected: result.rows_affected(),
        execution_time_ms,
        timing: Some(QueryTiming {
            pool_wait_ms,
            execute_ms: execution_time_ms,
            streaming_ms: None,
        }),
    })
}

/// Runs a statement that may answer with rows or with a count. The servers that resemble
/// MySQL have statements of their own that answer with rows: `ADMIN SHOW DDL`, `TRACE`,
/// `SPLIT TABLE`, `REFRESH MATERIALIZED VIEW`, `CALL`, `ECHO`.
async fn collect_whatever_comes(
    connection: &mut sqlx::MySqlConnection,
    prefixed: &str,
    start: Instant,
    pool_wait_ms: u64,
) -> Result<QueryResult> {
    let mut answers = sqlx::raw_sql(AssertSqlSafe(prefixed)).fetch_many(&mut *connection);
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut rows_affected = 0;
    while let Some(answer) = answers.try_next().await.context("Query execution failed")? {
        match answer {
            sqlx::Either::Left(done) => rows_affected += done.rows_affected(),
            sqlx::Either::Right(row) => {
                if columns.is_empty() {
                    columns = row
                        .columns()
                        .iter()
                        .map(|column| column.name().to_string())
                        .collect();
                }
                // A script may answer with rows of different shapes, and the grid has
                // one: that of the first.
                if rows.len() < MAX_RESULT_ROWS && row.columns().len() == columns.len() {
                    rows.push(
                        (0..columns.len())
                            .map(|index| cell_to_string(&row, index))
                            .collect(),
                    );
                }
            }
        }
    }
    let execution_time_ms = start.elapsed().as_millis() as u64;
    if !rows.is_empty() {
        rows_affected = rows.len() as u64;
    }
    Ok(QueryResult {
        raw_documents: None,
        columns,
        rows,
        rows_affected,
        execution_time_ms,
        timing: Some(QueryTiming {
            pool_wait_ms,
            execute_ms: execution_time_ms,
            streaming_ms: None,
        }),
    })
}

/// Asks the server to stop the statement that carries `tag`, over a connection
/// of its own, since the one the statement runs on is busy.
///
/// The statement is found in the server's list of what it is running by the
/// comment in front of its text rather than by a connection number remembered
/// from earlier, which would be stale after a reconnect and wrong for a
/// transaction held on a connection of its own.
async fn kill_the_statement(
    options: &MySqlConnectOptions,
    server: Server,
    session: Option<ServerSession>,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let mut control = tokio::time::timeout(
        CONTROL_TIMEOUT,
        sqlx::MySqlConnection::connect_with(options),
    )
    .await
    .context("Timed out opening a connection to stop the statement")?
    .context("Failed to open a connection to stop the statement")?;
    let answer = find_and_kill(&mut control, server, session, statements, tag, how).await;
    match tokio::time::timeout(CONTROL_TIMEOUT, control.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            log::warn!("closing the connection that stopped a statement: {error:#}")
        }
        Err(_) => log::warn!("closing the connection that stopped a statement timed out"),
    }
    answer
}

/// The aggregator a statement runs on, where a balancer put `control` on another one.
async fn aggregator_elsewhere(
    control: &mut sqlx::MySqlConnection,
    session: Option<&ServerSession>,
) -> Option<String> {
    let session = session?;
    let here = settle_a_singlestore_session(control).await?;
    (here.node != session.node && session.node.chars().all(|digit| digit.is_ascii_digit()))
        .then(|| session.node.clone())
}

/// What the server is running, by the first of `queries` that it answers.
async fn running_threads(
    control: &mut sqlx::MySqlConnection,
    queries: &[String],
) -> Result<Vec<RunningThread>> {
    let mut refusal = anyhow::anyhow!("the server has no list of what it is running");
    for query in queries {
        let answer = tokio::time::timeout(
            CONTROL_TIMEOUT,
            sqlx::raw_sql(AssertSqlSafe(query.as_str())).fetch_all(&mut *control),
        )
        .await
        .context("Timed out listing the statements the server is running")?;
        match answer {
            Ok(rows) => {
                return Ok(rows
                    .iter()
                    .filter_map(|row| RunningThread::read(&named_row(row)))
                    .collect());
            }
            Err(error) => refusal = error.into(),
        }
    }
    Err(refusal).context("Failed to list the statements the server is running")
}

async fn find_and_kill(
    control: &mut sqlx::MySqlConnection,
    server: Server,
    session: Option<ServerSession>,
    statements: &StatementTracker,
    tag: &str,
    how: Interrupt,
) -> Result<Interrupted> {
    let elsewhere = aggregator_elsewhere(control, session.as_ref()).await;
    let queries = server.process_list_queries(elsewhere.as_deref());
    let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
    loop {
        let threads = running_threads(control, &queries).await?;
        let target = threads
            .iter()
            .find(|thread| thread.runs(tag, session.as_ref()));
        if let Some(thread) = target {
            if how == Interrupt::Session {
                statements.session_is_being_ended(tag);
            }
            let mut answer = Ok(());
            for request in server.stop_requests(thread, elsewhere.as_deref(), how) {
                answer = tokio::time::timeout(
                    CONTROL_TIMEOUT,
                    sqlx::raw_sql(AssertSqlSafe(request.as_str())).execute(&mut *control),
                )
                .await
                .context("Timed out asking the server to stop the statement")?
                .map(|_| ());
                if answer.is_ok() {
                    break;
                }
            }
            if answer.is_err() {
                statements.session_was_kept(tag);
            }
            answer.context("The server refused to stop the statement")?;
            return Ok(Interrupted::Requested);
        }
        if Instant::now() >= deadline {
            return Ok(Interrupted::NothingRunning);
        }
        tokio::time::sleep(BETWEEN_LOOKS).await;
    }
}

/// Streams a read query's rows into a `QueryResult`, stopping at
/// `MAX_RESULT_ROWS`.
///
/// Rows are streamed rather than buffered: each one is decoded and its cells
/// capped before the next is read, so a huge result -- many rows, or a single
/// multi-megabyte BLOB cell -- cannot be pulled into memory all at once and
/// freeze the client.
/// The next row, waiting no longer than the connection was told to.
///
/// Measured between rows rather than over the whole result: a query that takes
/// an hour is never cut short as long as rows keep arriving, and only a
/// connection that has gone quiet trips it. No limit means waiting as long as
/// it takes, which is what a reader asks for by setting the limit to zero.
async fn next_row<'a>(
    stream: &mut (impl futures::Stream<Item = Result<sqlx::mysql::MySqlRow, sqlx::Error>> + Unpin + 'a),
    row_stall_limit: Option<Duration>,
) -> Result<Option<sqlx::mysql::MySqlRow>> {
    let waited = match row_stall_limit {
        None => stream.try_next().await,
        Some(limit) => match tokio::time::timeout(limit, stream.try_next()).await {
            Ok(waited) => waited,
            Err(_elapsed) => anyhow::bail!(
                "Query results stopped streaming after {limit:?} — the database \
                 connection stalled mid-result. Raise or clear \"stop waiting \
                 for a row after\" in this connection's settings if the server \
                 needs longer."
            ),
        },
    };
    waited.context("Query execution failed")
}

async fn stream_the_rows(
    connection: &mut sqlx::MySqlConnection,
    prefixed: &str,
    start: Instant,
    pool_wait_ms: u64,
    row_stall_limit: Option<Duration>,
) -> Result<QueryResult> {
    let mut stream = sqlx::raw_sql(AssertSqlSafe(prefixed)).fetch(&mut *connection);
    let mut columns: Vec<String> = Vec::new();
    let mut result_rows: Vec<Vec<Option<String>>> = Vec::new();
    // Set once the first row (or end-of-stream) arrives, splitting
    // `execute_ms` (submit the query, wait for the server to start answering)
    // from `streaming_ms` (pull and decode the rest).
    let mut execute_ms: Option<u64> = None;
    let mut first_row_at: Option<Instant> = None;

    loop {
        // Bound each row fetch so a connection that goes silently dead
        // mid-result cannot block forever while `op_lock` is held; the guard
        // then drops on return and the next query can reconnect.
        let row = match next_row(&mut stream, row_stall_limit).await? {
            Some(row) => row,
            None => {
                if execute_ms.is_none() {
                    execute_ms = Some(start.elapsed().as_millis() as u64);
                }
                break;
            }
        };
        if execute_ms.is_none() {
            execute_ms = Some(start.elapsed().as_millis() as u64);
            first_row_at = Some(Instant::now());
        }
        if columns.is_empty() {
            columns = row
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect();
        }

        let decoded: Vec<Option<String>> = (0..columns.len())
            .map(|index| cell_to_string(&row, index))
            .collect();
        result_rows.push(decoded);

        if result_rows.len() >= MAX_RESULT_ROWS {
            break;
        }
    }

    drop(stream);
    if columns.is_empty() {
        columns = the_columns_the_statement_returns(connection, prefixed).await;
    }

    let execution_time_ms = start.elapsed().as_millis() as u64;
    let rows_affected = result_rows.len() as u64;
    let streaming_ms = first_row_at.map(|instant| instant.elapsed().as_millis() as u64);
    Ok(QueryResult {
        raw_documents: None,
        columns,
        rows: result_rows,
        rows_affected,
        execution_time_ms,
        timing: Some(QueryTiming {
            pool_wait_ms,
            execute_ms: execute_ms.unwrap_or(execution_time_ms),
            streaming_ms,
        }),
    })
}

/// The column names a statement would return, asked of the server rather than
/// read off a row.
///
/// A result with no rows has no row to take the names from, and a grid with no
/// columns is not an empty result -- it is a table the reader cannot see the
/// shape of, and cannot add a row to. So the columns are asked for separately,
/// and only in that case: it is one more round trip, and a round trip to a
/// distant server costs as much as the query did.
///
/// Best effort on purpose. A statement the server will describe but not
/// execute, or one it cannot describe at all, leaves the grid as it was rather
/// than turning an empty result into an error.
async fn the_columns_the_statement_returns(
    connection: &mut sqlx::MySqlConnection,
    prefixed: &str,
) -> Vec<String> {
    use sqlx::{Executor as _, SqlSafeStr as _, Statement as _};

    // Prepared rather than described: `describe` is hidden behind a feature
    // meant for the query macros, while preparing a statement is a public way
    // to ask the same thing and gives the columns it would return.
    let statement = AssertSqlSafe(prefixed.to_string()).into_sql_str();
    match (&mut *connection).prepare(statement).await {
        Ok(prepared) => prepared
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect(),
        // A statement the server will describe but not execute, or one it
        // cannot describe at all, leaves the grid as it was rather than
        // turning an empty result into an error.
        Err(_) => Vec::new(),
    }
}

/// Pushes a read query's rows straight into `sink`, with no cap on how many.
///
/// Shares the executor shape of [`run_the_statement`] for the same reason and
/// sends user SQL over the same one protocol. Unlike `stream_the_rows` this
/// never breaks at `MAX_RESULT_ROWS`: the whole point of an export is result
/// sets too large for the grid. Cells are still capped against a single
/// multi-megabyte BLOB, but the row count itself is unbounded.
async fn stream_into_the_sink(
    connection: &mut sqlx::MySqlConnection,
    sql: &str,
    sink: &mut dyn crate::provider::RowSink,
    row_stall_limit: Option<Duration>,
    tag: Option<&str>,
) -> Result<u64> {
    let prefixed = format!(
        "{}{}{}",
        crate::application_name_comment(crate::DEFAULT_APPLICATION_NAME),
        tag_comment(tag),
        sql
    );

    if !is_a_read_query(sql) {
        sqlx::raw_sql(AssertSqlSafe(prefixed.as_str()))
            .execute(&mut *connection)
            .await
            .context("Query execution failed")?;
        return Ok(0);
    }

    let mut stream = sqlx::raw_sql(AssertSqlSafe(prefixed.as_str())).fetch(&mut *connection);
    let mut columns: Vec<String> = Vec::new();
    let mut row_count: u64 = 0;

    loop {
        let Some(row) = next_row(&mut stream, row_stall_limit).await? else {
            break;
        };
        if columns.is_empty() {
            columns = row
                .columns()
                .iter()
                .map(|column| column.name().to_string())
                .collect();
            sink.write_columns(&columns)?;
        }

        let decoded: Vec<Option<String>> = (0..columns.len())
            .map(|index| cell_to_string(&row, index))
            .collect();
        sink.write_row(&decoded)?;
        row_count += 1;
    }

    if columns.is_empty() {
        // The same reason the grid gets its columns asked for: a file whose
        // header row is missing does not say the result was empty, it says
        // nothing at all about what was exported.
        drop(stream);
        let asked = the_columns_the_statement_returns(connection, &prefixed).await;
        sink.write_columns(&asked)?;
    }
    Ok(row_count)
}

/// Renders one cell as the text a reader sees, which is the text the `mysql`
/// client shows for the same value.
///
/// Rows arrive over the text protocol -- the one that client uses -- so the
/// server has already rendered every value: a `decimal` keeps the digits it was
/// declared with, a `double` comes as `1e30`, a moment comes as
/// `2026-08-02 16:28:50`. Read as text, that is exactly right, and it needs no
/// per-type formatting here to go wrong. It is read *unchecked* because sqlx
/// otherwise refuses the string on the column's declared type -- deliberately,
/// since decoding a `decimal` into a float would lose digits -- and every one of
/// those refusals used to leave the cell reading as absent.
fn cell_to_string(row: &sqlx::mysql::MySqlRow, index: usize) -> Option<String> {
    // A column of bytes is not a column of characters, and the client prints its
    // bytes as hex: read as text, an md5 comes out as mojibake.
    if holds_bytes(column_type_name(row, index)) {
        return cell_bytes(row, index).map(|bytes| written_hex(&bytes));
    }

    row.try_get_unchecked::<Option<String>, _>(index)
        .ok()
        .flatten()
        .or_else(|| cell_bytes(row, index).map(|bytes| written_bytes_or_text(&bytes)))
}

fn cell_bytes(row: &sqlx::mysql::MySqlRow, index: usize) -> Option<Vec<u8>> {
    row.try_get_unchecked::<Option<Vec<u8>>, _>(index)
        .ok()
        .flatten()
}

/// The columns that certainly hold bytes rather than characters: a fixed-width
/// one holds a hash or an id, and a bit string is bits.
///
/// The client decides this by the value's character set -- hex when that set is
/// the binary one -- but sqlx keeps the set to itself and names the type from the
/// column's binary *flag*, which MySQL also sets for a perfectly ordinary text
/// column declared with a `_bin` collation. Going by the name alone therefore
/// turns a name like `--crypto` in a `varchar(512) collate utf8mb4_bin` into hex,
/// so only the fixed-width kinds are decided here and the rest are decided by
/// what their bytes turn out to be.
fn holds_bytes(type_name: &str) -> bool {
    matches!(type_name, "BINARY" | "BIT")
}

/// Bytes from a column that may hold either. Text reads as text, which is what
/// the client does for every character column whatever its collation; anything
/// that is not text reads as hex, which is what it does for bytes.
///
/// The one place this parts company with the client: a variable-width binary
/// column holding text -- a `varbinary` with a word in it -- reads as that word
/// here and as hex there. Unreadable names in the grid are the worse error.
fn written_bytes_or_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => written_hex(bytes),
    }
}

/// Hex in the form the client uses, `0x` and upper case, so a value can be
/// compared with what that client prints and pasted back into a query.
fn written_hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    format!("0x{digits}")
}

/// A cell of the server's own lists. Always text there, whatever type and character set
/// the server gives it.
fn cell_text(row: &sqlx::mysql::MySqlRow, index: usize) -> Option<String> {
    cell_bytes(row, index).map(bytes_to_string)
}

fn named_row(row: &sqlx::mysql::MySqlRow) -> NamedRow {
    NamedRow::new(
        row.columns()
            .iter()
            .enumerate()
            .map(|(index, column)| (column.name().to_string(), cell_text(row, index))),
    )
}

fn column_type_name(row: &sqlx::mysql::MySqlRow, index: usize) -> &str {
    row.columns()
        .get(index)
        .map_or("", |column| column.type_info().name())
}

// MySQL reports string columns from SHOW/information_schema with a binary
// collation on some servers, so sqlx types them as VARBINARY and a direct
// String decode fails. Reading the raw bytes works for both VARCHAR and
// VARBINARY; convert lossily so non-UTF-8 bytes never abort a query.
fn bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod dead_connection_tests {
    use super::*;

    /// A server that takes a connection and never says a word, which is what a
    /// dropped VPN looks like from here. The clock is the runtime's own and
    /// jumps from one timeout to the next.
    #[tokio::test(start_paused = true)]
    async fn a_query_on_a_silent_connection_fails_within_the_promised_time() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let config = ConnectionConfig {
            driver: DatabaseDriver::MySQL,
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().expect("an address").port(),
            ..Default::default()
        };
        let connect_options = mysql_connect_options(&config);
        let provider = MySqlProvider {
            driver: config.driver,
            server: Server::MySql,
            pool_session: Arc::default(),
            held_session: Mutex::new(None),
            pool: RwLock::new(
                MySqlPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy_with(connect_options.clone()),
            ),
            connect_options,
            op_lock: AsyncMutex::new(()),
            statements: StatementTracker::new(),
            held: AsyncMutex::new(None),
            transaction_opened_at: Mutex::new(None),
            current_database: Mutex::new(None),
            session_refuses_writes: AtomicBool::new(false),
            transaction_idle_limit: None,
            row_stall_limit: None,
        };

        let promised = CONNECTION_HEALTH_TIMEOUT + RECONNECT_TIMEOUT;
        for database in ["", "shop"] {
            let started = tokio::time::Instant::now();
            provider
                .execute_query(database, "SELECT 1")
                .await
                .expect_err("nobody answers");
            let waited = started.elapsed();
            assert!(
                waited <= promised + Duration::from_secs(1),
                "waited {waited:?}, and {promised:?} was promised"
            );
        }
    }
}

#[cfg(test)]
mod connect_options_tests {
    use super::{mysql_connect_options, needs_a_switch, the_connection_died};
    use crate::connection::{ConnectionConfig, SslMode};
    use sqlx::mysql::MySqlSslMode;

    fn base_config() -> ConnectionConfig {
        ConnectionConfig {
            driver: crate::connection::DatabaseDriver::MySQL,
            host: "db.example.com".to_string(),
            port: 3306,
            username: "root".to_string(),
            password: "secret".to_string(),
            ..Default::default()
        }
    }

    /// The switch to a database is a round trip, and on a distant server it
    /// costs as much as the query it precedes. It is worth doing once.
    #[test]
    fn a_database_already_current_is_not_switched_to_again() {
        assert!(needs_a_switch(None, "shop"), "nothing selected yet");
        assert!(needs_a_switch(Some("other"), "shop"), "a different one");
        assert!(
            !needs_a_switch(Some("shop"), "shop"),
            "the one already current must not be switched to again"
        );
        assert!(
            !needs_a_switch(None, ""),
            "a caller that named no database is asking for no switch"
        );
        assert!(
            !needs_a_switch(Some("shop"), ""),
            "and still is when one is current"
        );
    }

    /// Only a connection that died is worth sending a statement to twice. One
    /// the server rejected would be rejected again, and one that may have
    /// half-applied must never be repeated.
    #[test]
    fn only_a_dead_connection_is_worth_a_second_attempt() {
        let died = anyhow::Error::new(sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "gone",
        )));
        assert!(the_connection_died(&died));
        assert!(the_connection_died(&anyhow::Error::new(
            sqlx::Error::PoolClosed
        )));
        assert!(the_connection_died(&anyhow::Error::new(
            sqlx::Error::PoolTimedOut
        )));
        // A plain message carries no failure to read, so nothing is repeated.
        assert!(!the_connection_died(&anyhow::anyhow!(
            "syntax error near ')'"
        )));
        assert!(!the_connection_died(&anyhow::Error::new(
            sqlx::Error::RowNotFound
        )));
        // The context the query path adds must not hide the failure underneath.
        assert!(the_connection_died(
            &anyhow::Error::new(sqlx::Error::PoolClosed).context("Failed to run the query")
        ));
    }

    #[test]
    fn ssl_mode_disabled_by_default() {
        let opts = mysql_connect_options(&base_config());
        assert!(matches!(opts.get_ssl_mode(), MySqlSslMode::Disabled));
    }

    #[test]
    fn ssl_mode_require_maps_to_required() {
        let mut config = base_config();
        config.ssl_mode = SslMode::Require;
        let opts = mysql_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), MySqlSslMode::Required));
    }

    #[test]
    fn ssl_mode_verify_ca_maps_to_verify_ca() {
        let mut config = base_config();
        config.ssl_mode = SslMode::VerifyCa;
        config.ssl_ca_path = Some("/tmp/ca.pem".to_string());
        let opts = mysql_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), MySqlSslMode::VerifyCa));
    }

    #[test]
    fn ssl_mode_verify_full_maps_to_verify_identity() {
        let mut config = base_config();
        config.ssl_mode = SslMode::VerifyFull;
        let opts = mysql_connect_options(&config);
        assert!(matches!(opts.get_ssl_mode(), MySqlSslMode::VerifyIdentity));
    }
}

#[cfg(test)]
mod transaction_statement_tests {
    use super::{
        WhatItDoesToTheTransaction as Effect, is_a_read_query, what_it_does_to_the_transaction,
        without_leading_comments,
    };

    fn effect(sql: &str) -> Effect {
        what_it_does_to_the_transaction(sql)
    }

    /// The reader types these by hand, in whatever case and spacing they
    /// like, and a transaction the editor failed to notice being opened is
    /// the one state this whole mechanism exists to prevent.
    #[test]
    fn the_statements_that_open_a_transaction_are_recognised_however_they_are_written() {
        assert_eq!(effect("BEGIN"), Effect::Opens);
        assert_eq!(effect("begin"), Effect::Opens);
        assert_eq!(effect("  Begin ;  "), Effect::Opens);
        assert_eq!(effect("BEGIN WORK"), Effect::Opens);
        assert_eq!(effect("begin   work ;"), Effect::Opens);
        assert_eq!(effect("START TRANSACTION"), Effect::Opens);
        assert_eq!(effect("start transaction;"), Effect::Opens);
        assert_eq!(effect("  start    TRANSACTION  ; "), Effect::Opens);
        assert_eq!(
            effect("START TRANSACTION WITH CONSISTENT SNAPSHOT"),
            Effect::Opens
        );
        assert_eq!(
            effect("start transaction with consistent snapshot, read only;"),
            Effect::Opens
        );
        assert_eq!(effect("START TRANSACTION READ ONLY"), Effect::Opens);
    }

    /// Turning autocommit off stages every statement after it until a commit,
    /// which is a transaction in everything but name.
    #[test]
    fn turning_this_sessions_autocommit_off_opens_a_transaction() {
        assert_eq!(effect("SET autocommit = 0"), Effect::Opens);
        assert_eq!(effect("set autocommit=0"), Effect::Opens);
        assert_eq!(effect("SET   AUTOCOMMIT   =   0 ;"), Effect::Opens);
        assert_eq!(effect("SET SESSION autocommit = 0"), Effect::Opens);
        assert_eq!(effect("set session autocommit=0;"), Effect::Opens);
        assert_eq!(effect("SET LOCAL autocommit = 0"), Effect::Opens);
        assert_eq!(effect("SET @@autocommit = 0"), Effect::Opens);
        assert_eq!(effect("SET @@session.autocommit = 0"), Effect::Opens);
        assert_eq!(effect("SET @@local.autocommit=0"), Effect::Opens);
        // MySQL takes any of these three as off for a boolean variable.
        assert_eq!(effect("SET autocommit = OFF"), Effect::Opens);
        assert_eq!(effect("SET autocommit = false"), Effect::Opens);
    }

    /// A global or persisted setting changes what later sessions start with
    /// and leaves this one exactly as it was, so there is nothing here to
    /// hold a connection open for.
    #[test]
    fn autocommit_off_for_other_sessions_opens_nothing_here() {
        assert_eq!(effect("SET GLOBAL autocommit = 0"), Effect::Nothing);
        assert_eq!(effect("SET @@global.autocommit = 0"), Effect::Nothing);
        assert_eq!(effect("SET PERSIST autocommit = 0"), Effect::Nothing);
        assert_eq!(effect("SET autocommit = 1"), Effect::Nothing);
        assert_eq!(effect("SET autocommit = ON"), Effect::Nothing);
    }

    #[test]
    fn the_statements_that_end_a_transaction_are_recognised() {
        assert_eq!(effect("COMMIT"), Effect::Finishes);
        assert_eq!(effect("commit;"), Effect::Finishes);
        assert_eq!(effect("  COMMIT  WORK ; "), Effect::Finishes);
        assert_eq!(effect("COMMIT AND NO CHAIN"), Effect::Finishes);
        assert_eq!(effect("COMMIT RELEASE"), Effect::Finishes);
        assert_eq!(effect("ROLLBACK"), Effect::Finishes);
        assert_eq!(effect("rollback ;"), Effect::Finishes);
        assert_eq!(effect("ROLLBACK WORK"), Effect::Finishes);
        assert_eq!(effect("ROLLBACK AND NO CHAIN"), Effect::Finishes);
    }

    /// `COMMIT AND CHAIN` ends one transaction and begins the next on the
    /// same connection with no idle moment between them. Reading it as an
    /// ending would let the connection go while a live transaction sat on it.
    #[test]
    fn a_commit_that_chains_keeps_the_connection_inside_a_transaction() {
        assert_eq!(effect("COMMIT AND CHAIN"), Effect::Inside);
        assert_eq!(effect("commit work and chain;"), Effect::Inside);
        assert_eq!(effect("ROLLBACK AND CHAIN"), Effect::Inside);
        assert_eq!(effect("rollback  and  chain"), Effect::Inside);
    }

    /// A rollback to a savepoint reads as a rollback but ends nothing, and
    /// MySQL spells it `ROLLBACK [WORK] TO [SAVEPOINT] name` -- so the `WORK`
    /// form has to be recognised too or the connection is let go of while the
    /// transaction is still open on it.
    #[test]
    fn a_rollback_to_a_savepoint_ends_nothing() {
        assert_eq!(effect("ROLLBACK TO SAVEPOINT sp1"), Effect::Inside);
        assert_eq!(effect("rollback to sp1;"), Effect::Inside);
        assert_eq!(effect("ROLLBACK WORK TO SAVEPOINT sp1"), Effect::Inside);
        assert_eq!(effect("rollback  work  to  sp1 ;"), Effect::Inside);
        assert_eq!(effect("SAVEPOINT sp1"), Effect::Inside);
        assert_eq!(effect("savepoint sp1;"), Effect::Inside);
        assert_eq!(effect("RELEASE SAVEPOINT sp1"), Effect::Inside);
        assert_eq!(effect("release   savepoint   sp1 ;"), Effect::Inside);
    }

    #[test]
    fn ordinary_statements_touch_no_transaction() {
        assert_eq!(effect("SELECT 1"), Effect::Nothing);
        assert_eq!(
            effect("select * from orders where id = 1;"),
            Effect::Nothing
        );
        assert_eq!(
            effect("INSERT INTO orders (id) VALUES (1)"),
            Effect::Nothing
        );
        assert_eq!(effect("UPDATE orders SET total = 2"), Effect::Nothing);
        assert_eq!(effect("DELETE FROM orders"), Effect::Nothing);
        assert_eq!(effect("SET @x = 1"), Effect::Nothing);
        assert_eq!(effect("SET NAMES utf8"), Effect::Nothing);
        assert_eq!(effect("SET SESSION sql_mode = ''"), Effect::Nothing);
        assert_eq!(effect("CREATE TABLE t (id INT)"), Effect::Nothing);
        assert_eq!(effect(""), Effect::Nothing);
        assert_eq!(effect("   "), Effect::Nothing);
    }

    /// A keyword is only a keyword when it is the whole first word. A plain
    /// prefix match reads `COMMITTED` as a commit.
    #[test]
    fn a_word_that_merely_starts_with_a_keyword_is_not_that_keyword() {
        assert_eq!(
            effect("SELECT * FROM committed_orders"),
            Effect::Nothing,
            "a table name is not a COMMIT"
        );
        assert_eq!(effect("COMMITTED"), Effect::Nothing);
        assert_eq!(effect("BEGINNING"), Effect::Nothing);
        assert_eq!(effect("SAVEPOINTS"), Effect::Nothing);
        assert_eq!(effect("ROLLBACKS"), Effect::Nothing);
    }

    /// A note written above the statement must not hide the keyword under it:
    /// the statement would then run on the pool and open a transaction that
    /// nothing is holding and nothing will ever close.
    #[test]
    fn a_comment_in_front_does_not_hide_the_statement() {
        assert_eq!(
            effect("-- staging the price fix\nSTART TRANSACTION;"),
            Effect::Opens
        );
        assert_eq!(effect("# staging the price fix\nBEGIN;"), Effect::Opens);
        assert_eq!(effect("/* staging */ START TRANSACTION;"), Effect::Opens);
        assert_eq!(
            effect("/* one */ -- two\n/* three */ COMMIT;"),
            Effect::Finishes
        );
        assert_eq!(
            effect("/* ApplicationName=Zed */ ROLLBACK"),
            Effect::Finishes
        );
        // `--` is only a comment when whitespace follows it; otherwise it is
        // the subtraction operator written twice.
        assert_eq!(without_leading_comments("--1+2"), "--1+2");
        assert_eq!(without_leading_comments("-- a\nSELECT 1"), "SELECT 1");
        assert_eq!(without_leading_comments("SELECT 1"), "SELECT 1");
        // An unterminated comment leaves no statement, rather than reading
        // the comment's own text as one.
        assert_eq!(without_leading_comments("/* never closed"), "");
    }

    /// Which branch a statement takes decides whether its rows are read back
    /// at all -- a read query sent down the write branch answers with an
    /// empty grid.
    #[test]
    fn read_queries_are_told_apart_from_the_rest() {
        assert!(is_a_read_query("SELECT 1"));
        assert!(is_a_read_query("  select 1 ;"));
        assert!(is_a_read_query("SHOW DATABASES"));
        assert!(is_a_read_query("DESCRIBE orders"));
        assert!(is_a_read_query("DESC orders"));
        assert!(is_a_read_query("EXPLAIN SELECT 1"));
        assert!(is_a_read_query("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(
            is_a_read_query("/* ApplicationName=Zed */ SELECT 1"),
            "a comment in front must not send a read query down the write branch"
        );
        assert!(is_a_read_query("ANALYZE FORMAT=JSON SELECT 1"));
        assert!(!is_a_read_query("INSERT INTO orders (id) VALUES (1)"));
        assert!(!is_a_read_query("START TRANSACTION"));
        assert!(!is_a_read_query("COMMIT"));
        assert!(!is_a_read_query("SELECTION"), "not the whole first word");
        assert!(!is_a_read_query(""));
    }
}

/// Whether a query for `wanted` has to switch the connection's database first.
///
/// The switch is a round trip, and on a distant server it costs as much as the
/// query after it, so it is worth not repeating for a database that is already
/// current. An empty name means the caller did not ask for one.
fn needs_a_switch(current: Option<&str>, wanted: &str) -> bool {
    !wanted.is_empty() && current != Some(wanted)
}

/// Whether this failure means the connection died rather than the statement
/// being wrong.
///
/// Only these are worth running again: a statement the server rejected will be
/// rejected the same way a second time, and one that may have half-applied must
/// never be sent twice. A connection that died carried nothing to the server.
fn the_connection_died(error: &anyhow::Error) -> bool {
    let Some(sqlx_error) = error.downcast_ref::<sqlx::Error>() else {
        return false;
    };
    match sqlx_error {
        sqlx::Error::Io(_) | sqlx::Error::PoolClosed | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => true,
        sqlx::Error::Database(database) => matches!(
            database.code().as_deref(),
            // Server gone away, connection lost during the query, the server
            // shutting down, and the client being killed.
            Some("2006" | "2013" | "1053" | "1317")
        ),
        _ => false,
    }
}

#[async_trait]
impl DbProvider for MySqlProvider {
    async fn ping(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        self.ensure_live_pool().await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let _guard = self.op_lock.lock().await;
        if let Some(internal) = self.server.internal_catalog() {
            return self.databases_of_the_catalogs(internal).await;
        }
        let pool = self.current_pool();
        let query = sqlx::raw_sql("SHOW DATABASES").fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list databases").await?;
        Ok(rows
            .iter()
            .filter_map(|row| cell_text(row, 0))
            .filter(|name| !self.server.hides_database(name))
            .map(|name| DatabaseInfo { name })
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            return self.tables_from_the_catalog(database).await;
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(
            "SELECT TABLE_NAME, TABLE_TYPE \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? \
             ORDER BY TABLE_NAME",
        )
        .bind(database)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list tables").await?;

        Ok(rows
            .into_iter()
            .map(|(name, table_type)| (name, bytes_to_string(table_type)))
            .filter(|(_, table_type)| table_type != MARIADB_SEQUENCE)
            .map(|(name, table_type)| TableInfo {
                name: bytes_to_string(name),
                kind: if table_type == "VIEW" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn list_views(&self, database: &str) -> Result<Vec<String>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            let tables = self.tables_from_the_catalog(database).await?;
            return Ok(tables
                .into_iter()
                .filter(|table| matches!(table.kind, TableKind::View))
                .map(|table| table.name)
                .collect());
        }
        let pool = self.current_pool();
        // SHOW FULL TABLES IN <db> does not support bind params.
        let escaped = database.replace('`', "``");
        let sql = format!(
            "-- name: ListViews :many\n\
             SHOW FULL TABLES IN `{escaped}` WHERE Table_type = 'VIEW'"
        );
        let query = sqlx::query(AssertSqlSafe(sql.as_str())).fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list views").await?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                row.try_get::<Vec<u8>, _>(0)
                    .ok()
                    .map(bytes_to_string)
                    .or_else(|| row.try_get::<String, _>(0).ok())
            })
            .collect())
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            // The others have none, or keep what is written of them and never look at it.
            if self.server != Server::TiDb {
                return Ok(Vec::new());
            }
            let rows = self
                .ask_the_catalog(
                    mysql_family::TIDB_FOREIGN_KEYS_QUERY,
                    &[database, table],
                    "Failed to list foreign keys",
                )
                .await?;
            return Ok(rows
                .iter()
                .filter_map(|row| {
                    Some(FkInfo {
                        name: row.get("constraintname")?.to_string(),
                        from_column: row.get("columnname")?.to_string(),
                        to_table: row.get("referencedtablename")?.to_string(),
                        to_column: row.get("referencedcolumnname")?.to_string(),
                    })
                })
                .collect());
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>)>(
            "-- name: ListForeignKeys :many
             SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME
             FROM information_schema.KEY_COLUMN_USAGE
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL
             ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list foreign keys").await?;

        Ok(rows
            .into_iter()
            .map(|(name, from_col, to_table, to_col)| FkInfo {
                name: bytes_to_string(name),
                from_column: bytes_to_string(from_col),
                to_table: bytes_to_string(to_table),
                to_column: bytes_to_string(to_col),
            })
            .collect())
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        const FAILURE: &str = "Failed to list the foreign keys of the database";

        let _guard = self.op_lock.lock().await;
        let rows: Vec<NamedRow> = if self.server == Server::TiDb {
            let query = mysql_family::TIDB_KEYS_BETWEEN_TABLES_QUERY;
            self.ask_the_catalog(query, &[database], FAILURE).await?
        } else if self.server.has_a_catalog_of_its_own() {
            // The others have none, or keep what is written of them and never look at it.
            return Ok(Vec::new());
        } else {
            let pool = self.current_pool();
            let query = sqlx::query(mysql_family::KEYS_BETWEEN_TABLES_QUERY)
                .bind(database)
                .fetch_all(&pool);
            let rows = Self::bounded_metadata(query, FAILURE).await?;
            rows.iter().map(named_row).collect()
        };
        Ok(ForeignKey::from_lines(
            rows.iter().filter_map(mysql_family::key_between_tables),
        ))
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            if self.server != Server::TiDb {
                return Ok(Vec::new());
            }
            let rows = self
                .ask_the_catalog(
                    mysql_family::TIDB_CHECKS_QUERY,
                    &[database, table],
                    "Failed to list check constraints",
                )
                .await?;
            return Ok(rows
                .iter()
                .filter_map(|row| {
                    Some(CheckConstraintInfo {
                        name: row.get("constraintname")?.to_string(),
                        expression: row.get("checkclause")?.to_string(),
                    })
                })
                .collect());
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(check_constraints_query(self.driver))
            .bind(database)
            .bind(table)
            .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list check constraints").await?;

        Ok(rows
            .into_iter()
            .map(|(name, expression)| CheckConstraintInfo {
                name: bytes_to_string(name),
                expression: bytes_to_string(expression),
            })
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            return self.columns_of_one_table(database, table).await;
        }
        let pool = self.current_pool();
        let query =
            sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Option<Vec<u8>>, Vec<u8>)>(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT, EXTRA \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
             ORDER BY ORDINAL_POSITION",
            )
            .bind(database)
            .bind(table)
            .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to describe table").await?;

        Ok(rows
            .into_iter()
            .map(|(name, data_type, nullable, key, default_value, extra)| {
                let key = bytes_to_string(key);
                ColumnInfo {
                    name: bytes_to_string(name),
                    data_type: bytes_to_string(data_type),
                    is_nullable: bytes_to_string(nullable) == "YES",
                    column_key: if key.is_empty() { None } else { Some(key) },
                    default_value: self.default_value(default_value),
                    extra: bytes_to_string(extra),
                }
            })
            .collect())
    }

    /// Every table's columns in one exchange. MySQL keeps them all in one
    /// table of its own, so one query answers for a whole schema -- where asking
    /// table by table is a round trip each, and a schema has hundreds of them.
    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ColumnInfo>>> {
        let _guard = self.op_lock.lock().await;
        if self.server.split_database(database).0.is_some() {
            let mut columns = std::collections::HashMap::new();
            for table in tables {
                match self.columns_of_an_external_table(database, table).await {
                    Ok(found) => {
                        columns.insert(table.clone(), found);
                    }
                    Err(error) => log::warn!("{table} is not described: {error:#}"),
                }
            }
            return Ok(columns);
        }
        if self.server.has_a_catalog_of_its_own() {
            return self.columns_from_the_catalog(database, None).await;
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<
            _,
            (
                Vec<u8>,
                Vec<u8>,
                Vec<u8>,
                Vec<u8>,
                Vec<u8>,
                Option<Vec<u8>>,
                Vec<u8>,
            ),
        >(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, \
                    COLUMN_DEFAULT, EXTRA \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? \
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
        )
        .bind(database)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to describe the schema").await?;

        let mut columns: std::collections::HashMap<String, Vec<ColumnInfo>> =
            std::collections::HashMap::new();
        for (table, name, data_type, nullable, key, default_value, extra) in rows {
            let key = bytes_to_string(key);
            columns
                .entry(bytes_to_string(table))
                .or_default()
                .push(ColumnInfo {
                    name: bytes_to_string(name),
                    data_type: bytes_to_string(data_type),
                    is_nullable: bytes_to_string(nullable) == "YES",
                    column_key: if key.is_empty() { None } else { Some(key) },
                    default_value: self.default_value(default_value),
                    extra: bytes_to_string(extra),
                });
        }
        Ok(columns)
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        if self.server.has_a_catalog_of_its_own() {
            return self.ddl_from_the_server(database, table).await;
        }
        self.show_create(
            format!(
                "SHOW CREATE TABLE `{}`.`{}`",
                database.replace('`', "``"),
                table.replace('`', "``")
            ),
            "Failed to get table DDL",
        )
        .await
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        const FAILED: &str = "Failed to get database DDL";
        let driver = self.server.driver();
        match self.server {
            // It prints everything but a database.
            Server::SingleStore => {
                return Ok(format!(
                    "CREATE DATABASE {};\n",
                    driver.quote_identifier(database)
                ));
            }
            Server::StarRocks | Server::Doris => {
                let query = match self.server.split_database(database) {
                    // A database of another system is not theirs to create.
                    (Some(catalog), _) => {
                        format!("SHOW CREATE CATALOG {}", driver.quote_identifier(catalog))
                    }
                    (None, name) => {
                        format!("SHOW CREATE DATABASE {}", driver.quote_identifier(name))
                    }
                };
                return self.definition(&[query], FAILED).await;
            }
            Server::MySql | Server::MariaDb | Server::TiDb => {}
        }
        self.show_create(
            format!("SHOW CREATE DATABASE `{}`", database.replace('`', "``")),
            FAILED,
        )
        .await
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let translated = self.server.translated_explain(self.driver, sql);
        let sql = translated.as_deref().unwrap_or(sql);
        // Taken before waiting, so that a cancel that comes while this waits for
        // the connection reaches it.
        let arrival = self.statements.arrive();
        // Lock order is `op_lock` then `held`, the same way round everywhere
        // -- see the note on the `held` field.
        let _guard = self.op_lock.lock().await;
        let mut held = self.held.lock().await;
        let running = self.statements.start(arrival)?;
        let effect = what_it_does_to_the_transaction(sql);
        if !self.server.holds_transactions() {
            let opens_one = effect == WhatItDoesToTheTransaction::Opens;
            self.server
                .check_no_transaction(opens_one, &words_of(sql))?;
        }

        // The console's own statements are the only ones routed onto the held
        // connection, because that connection is the only place they would be
        // inside the transaction. The metadata and schema calls deliberately
        // never reach here: they go on using the pool, so browsing the tree
        // while work is staged never joins the reader's transaction, never
        // waits on its locks and never shows its uncommitted rows as though
        // they were the schema.
        if let Some(transaction) = held.as_mut() {
            if effect == WhatItDoesToTheTransaction::Opens {
                // MySQL would implicitly commit the open transaction here.
                // Committing staged work because the reader typed `START
                // TRANSACTION` a second time is the worst outcome available,
                // so this refuses and leaves the choice with them.
                anyhow::bail!(
                    "A transaction is already open on this connection -- commit or roll it back \
                     before opening another."
                );
            }
            self.switch_the_held_connection_to(transaction, database)
                .await?;
            // No reconnect-and-retry on this path, unlike the pooled one
            // below. A connection that died under an open transaction took
            // the transaction with it, and sending the statement again on a
            // fresh connection would run it outside the transaction the
            // reader still believes they are in.
            let answer = run_the_statement(
                &mut transaction.connection,
                self.server,
                sql,
                0,
                self.row_stall_limit,
                Some(running.tag()),
            )
            .await;
            if effect == WhatItDoesToTheTransaction::Finishes && answer.is_ok() {
                self.release_the_transaction(&mut held);
            }
            return answer.map_err(|error| self.explained(error, &running));
        }

        if effect == WhatItDoesToTheTransaction::Opens {
            return self
                .open_a_held_transaction(
                    &mut held,
                    database,
                    self.transaction_idle_limit,
                    sql,
                    Some(running.tag()),
                )
                .await;
        }
        drop(held);

        self.run_on_the_pool(database, sql, Access::ReadAndWrite, &running)
            .await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let translated = self.server.translated_explain(self.driver, sql);
        let sql = translated.as_deref().unwrap_or(sql);
        let access = self.access_to_read_only(sql)?;
        let arrival = self.statements.arrive();
        let _guard = self.op_lock.lock().await;
        let running = self.statements.start(arrival)?;
        self.run_on_the_pool(database, sql, access, &running).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn crate::provider::RowSink,
    ) -> Result<u64> {
        let access = self.access_to_read_only(sql)?;
        let arrival = self.statements.arrive();
        let _guard = self.op_lock.lock().await;
        let running = self.statements.start(arrival)?;
        self.export_from_the_pool(database, sql, sink, access, &running)
            .await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn crate::provider::RowSink,
    ) -> Result<u64> {
        let arrival = self.statements.arrive();
        let _guard = self.op_lock.lock().await;
        let mut held = self.held.lock().await;
        let running = self.statements.start(arrival)?;

        // Transaction control is refused here rather than routed. This path
        // exists to write a result set to a file, and a `COMMIT` sent down it
        // has no rows to write while quietly ending the transaction the
        // console is still showing as open.
        if matches!(
            what_it_does_to_the_transaction(sql),
            WhatItDoesToTheTransaction::Opens | WhatItDoesToTheTransaction::Finishes
        ) {
            anyhow::bail!(
                "Transaction control belongs in the console rather than in an export -- run \
                 this as a query instead."
            );
        }

        // Routed the same way as `execute_query`, and for the same reason: an
        // export taken while work is staged must see that work, so it has to
        // run inside the transaction rather than beside it.
        if let Some(transaction) = held.as_mut() {
            self.switch_the_held_connection_to(transaction, database)
                .await?;
            return stream_into_the_sink(
                &mut transaction.connection,
                sql,
                sink,
                self.row_stall_limit,
                Some(running.tag()),
            )
            .await
            .map_err(|error| self.explained(error, &running));
        }
        drop(held);

        self.export_from_the_pool(database, sql, sink, Access::ReadAndWrite, &running)
            .await
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        crate::read_only::check_sql(query, crate::read_only::Language::MySql)?;
        let mut options = self.connect_options.clone();
        if !database.is_empty() {
            options = options.database(database);
        }
        // A connection of its own: the pooled one may be inside the console's
        // open transaction, or carry a `USE` or session setting of theirs.
        let mut connection = sqlx::MySqlConnection::connect_with(&options)
            .await
            .with_context(|| format!("Failed to open a read-only connection to {}", self.driver))?;
        if !self.server.refuses_writes_when_asked() {
            if self.server == Server::SingleStore {
                settle_a_singlestore_session(&mut connection).await;
            }
            let limit = self.row_stall_limit;
            let answer =
                run_the_statement(&mut connection, self.server, query, 0, limit, None).await;
            if let Err(error) = connection.close().await {
                log::warn!("closing a read-only connection: {error:#}");
            }
            return answer;
        }
        // The session as well as the transaction: a statement that commits
        // implicitly would end a read-only transaction, and the one after it
        // must still be refused its write.
        for statement in [
            "SET SESSION TRANSACTION READ ONLY",
            "START TRANSACTION READ ONLY",
        ] {
            sqlx::raw_sql(AssertSqlSafe(statement))
                .execute(&mut connection)
                .await
                .with_context(|| format!("Failed to run `{statement}`"))?;
        }
        let limit = self.row_stall_limit;
        let answer = run_the_statement(&mut connection, self.server, query, 0, limit, None).await;
        if let Err(error) = sqlx::raw_sql(AssertSqlSafe("ROLLBACK"))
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

    fn can_interrupt(&self) -> bool {
        true
    }

    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        kill_the_statement(
            &self.connect_options,
            self.server,
            self.running_session(),
            &self.statements,
            &running.tag,
            how,
        )
        .await
    }

    fn holds_transactions(&self) -> bool {
        self.server.holds_transactions()
    }

    async fn begin_transaction(
        &self,
        database: &str,
        abandoned_after: Option<Duration>,
    ) -> Result<()> {
        self.server.check_no_transaction(true, "")?;
        let _guard = self.op_lock.lock().await;
        let mut held = self.held.lock().await;
        self.open_a_held_transaction(
            &mut held,
            database,
            abandoned_after,
            "START TRANSACTION",
            None,
        )
        .await?;
        Ok(())
    }

    async fn commit_transaction(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let mut held = self.held.lock().await;
        let Some(mut transaction) = held.take() else {
            anyhow::bail!("No transaction is open on this connection.");
        };
        // Taken out before the commit is even attempted, and its connection
        // let go of on the way out either way. A commit that fails leaves
        // nothing to carry on with -- the connection closing rolls back
        // whatever was still open on it -- and a `held` entry kept over a
        // transaction that is gone would route the next statement onto a
        // connection with nothing staged on it at all.
        self.remember_the_transaction_opened(None);
        sqlx::raw_sql("COMMIT")
            .execute(&mut transaction.connection)
            .await
            .context("Failed to commit the transaction")?;
        Ok(())
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let mut held = self.held.lock().await;
        // Nothing open is not a failure. This is what every failure path
        // reaches for -- a window closing, a connection being edited, an idle
        // transaction reaching its limit -- and none of them can check and
        // then act without a gap in between, so it has to be safe to call
        // over a transaction that already ended.
        let Some(mut transaction) = held.take() else {
            return Ok(());
        };
        self.remember_the_transaction_opened(None);
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut transaction.connection)
            .await
            .context("Failed to roll the transaction back")?;
        Ok(())
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        *self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            return self.indexes_from_the_catalog(database, table).await;
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, i64, Vec<u8>)>(
            "-- name: ListIndexes :many
             SELECT INDEX_NAME,
                    GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX SEPARATOR ','),
                    MAX(CAST(NON_UNIQUE = 0 AS SIGNED)),
                    MAX(INDEX_TYPE)
             FROM information_schema.STATISTICS
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
             GROUP BY INDEX_NAME",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list indexes").await?;

        Ok(rows
            .into_iter()
            .map(|(name, cols_concat, unique_flag, index_type)| IndexInfo {
                name: bytes_to_string(name),
                columns: bytes_to_string(cols_concat)
                    .split(',')
                    .map(|s| s.to_string())
                    .collect(),
                unique: unique_flag == 1,
                index_type: bytes_to_string(index_type),
            })
            .collect())
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            if self.server.has_catalogs() {
                return self.functions_from_the_list(database).await;
            }
            // TiDB runs no stored programs: its list of them is always empty.
            if self.server != Server::SingleStore {
                return Ok(Vec::new());
            }
            let rows = self
                .ask_the_catalog(
                    mysql_family::ROUTINES_QUERY,
                    &[database],
                    "Failed to list procedures",
                )
                .await?;
            return Ok(rows
                .iter()
                .filter_map(|row| {
                    Some(ProcedureInfo {
                        name: row.get("routinename")?.to_string(),
                        kind: if row.get("routinetype") == Some("FUNCTION") {
                            ProcedureKind::Function
                        } else {
                            ProcedureKind::Procedure
                        },
                        definition: row.get("routinedefinition").map(str::to_string),
                    })
                })
                .collect());
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Option<Vec<u8>>)>(
            "-- name: ListProcedures :many
             SELECT ROUTINE_NAME, ROUTINE_TYPE, ROUTINE_DEFINITION
             FROM information_schema.ROUTINES
             WHERE ROUTINE_SCHEMA = ?
             ORDER BY ROUTINE_TYPE, ROUTINE_NAME",
        )
        .bind(database)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list procedures").await?;

        Ok(rows
            .into_iter()
            .map(|(name, routine_type, definition)| ProcedureInfo {
                name: bytes_to_string(name),
                kind: if bytes_to_string(routine_type) == "FUNCTION" {
                    ProcedureKind::Function
                } else {
                    ProcedureKind::Procedure
                },
                definition: definition.map(bytes_to_string),
            })
            .collect())
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        // None of them has triggers.
        if self.server.has_a_catalog_of_its_own() {
            return Ok(Vec::new());
        }
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>)>(
            "-- name: ListTriggers :many
             SELECT TRIGGER_NAME, EVENT_MANIPULATION, ACTION_TIMING, EVENT_OBJECT_TABLE, ACTION_STATEMENT
             FROM information_schema.TRIGGERS
             WHERE TRIGGER_SCHEMA = ? AND EVENT_OBJECT_TABLE = ?
             ORDER BY TRIGGER_NAME",
        )
        .bind(database)
        .bind(table)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list triggers").await?;

        Ok(rows
            .into_iter()
            .map(
                |(name, event, timing, table_name, definition)| TriggerInfo {
                    name: bytes_to_string(name),
                    event: bytes_to_string(event),
                    timing: bytes_to_string(timing),
                    table_name: bytes_to_string(table_name),
                    definition: Some(bytes_to_string(definition)),
                },
            )
            .collect())
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        if self.server == Server::TiDb {
            let _guard = self.op_lock.lock().await;
            let rows = self
                .ask_the_catalog(
                    mysql_family::TIDB_SEQUENCES_QUERY,
                    &[database],
                    "Failed to list sequences",
                )
                .await?;
            return Ok(rows
                .iter()
                .filter_map(|row| {
                    Some(SequenceInfo {
                        name: row.get("sequencename")?.to_string(),
                        current_value: None,
                        increment: row.get("increment").and_then(|step| step.parse().ok()),
                    })
                })
                .collect());
        }
        if self.server != Server::MariaDb {
            return Ok(Vec::new());
        }
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>,)>(
            "-- name: ListSequences :many
             SELECT TABLE_NAME
             FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'SEQUENCE'
             ORDER BY TABLE_NAME",
        )
        .bind(database)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list sequences").await?;

        // The numbers are in the sequence itself, a query each.
        Ok(rows
            .into_iter()
            .map(|(name,)| SequenceInfo {
                name: bytes_to_string(name),
                current_value: None,
                increment: None,
            })
            .collect())
    }

    async fn list_events(&self, database: &str) -> Result<Vec<EventInfo>> {
        // None of them has a scheduler for events.
        if self.server.has_a_catalog_of_its_own() {
            return Ok(Vec::new());
        }
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Option<Vec<u8>>)>(
            "-- name: ListEvents :many
             SELECT EVENT_NAME, STATUS, EVENT_DEFINITION
             FROM information_schema.EVENTS
             WHERE EVENT_SCHEMA = ?
             ORDER BY EVENT_NAME",
        )
        .bind(database)
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list events").await?;

        Ok(rows
            .into_iter()
            .map(|(name, status, definition)| EventInfo {
                name: bytes_to_string(name),
                status: Some(bytes_to_string(status)),
                definition: definition.map(bytes_to_string),
            })
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        // `show_grants` deliberately does not take `op_lock`; it is a private
        // helper invoked only from here, already under this guard.
        let _guard = self.op_lock.lock().await;
        if self.server.has_a_catalog_of_its_own() {
            return self.users_from_the_server().await;
        }
        let pool = self.current_pool();
        let query = sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(
            "-- name: ListUsers :many
             SELECT User, Host FROM mysql.user ORDER BY User, Host",
        )
        .fetch_all(&pool);
        let rows = Self::bounded_metadata(query, "Failed to list users").await?;

        let mut users = Vec::with_capacity(rows.len());
        for (name, host) in rows {
            let name = bytes_to_string(name);
            let host = bytes_to_string(host);
            let grants = self.show_grants(&name, &host).await.unwrap_or_default();
            users.push(UserInfo { name, host, grants });
        }
        Ok(users)
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        let sql = format!(
            "TRUNCATE TABLE {}",
            self.server.quoted_table(database, table)
        );
        sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
            .execute(&pool)
            .await
            .context("Failed to truncate table")?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        let sql = format!("DROP TABLE {}", self.server.quoted_table(database, table));
        sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
            .execute(&pool)
            .await
            .context("Failed to drop table")?;
        Ok(())
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let pool = self.current_pool();
        sqlx::raw_sql(AssertSqlSafe(
            self.server.rename_table_sql(database, old_name, new_name),
        ))
        .execute(&pool)
        .await
        .context("Failed to rename table")?;
        Ok(())
    }
}

/// How MariaDB lists a sequence among the tables.
const MARIADB_SEQUENCE: &str = "SEQUENCE";

/// MariaDB names an unnamed check `CONSTRAINT_1` in every table that has one, so
/// there the name alone would bring in the checks of other tables. MySQL keeps
/// the names unique in a database and has no `TABLE_NAME` to compare.
fn check_constraints_query(driver: DatabaseDriver) -> &'static str {
    if driver == DatabaseDriver::MariaDb {
        "-- name: ListCheckConstraints :many
             SELECT cc.CONSTRAINT_NAME, cc.CHECK_CLAUSE
             FROM information_schema.CHECK_CONSTRAINTS cc
             WHERE cc.CONSTRAINT_SCHEMA = ? AND cc.TABLE_NAME = ?
             ORDER BY cc.CONSTRAINT_NAME"
    } else {
        "-- name: ListCheckConstraints :many
             SELECT cc.CONSTRAINT_NAME, cc.CHECK_CLAUSE
             FROM information_schema.CHECK_CONSTRAINTS cc
             JOIN information_schema.TABLE_CONSTRAINTS tc
               ON tc.CONSTRAINT_SCHEMA = cc.CONSTRAINT_SCHEMA
              AND tc.CONSTRAINT_NAME = cc.CONSTRAINT_NAME
             WHERE tc.TABLE_SCHEMA = ? AND tc.TABLE_NAME = ? AND tc.CONSTRAINT_TYPE = 'CHECK'
             ORDER BY cc.CONSTRAINT_NAME"
    }
}

/// MariaDB writes a column's default the way it stands in the DDL: text in
/// quotes, and the word `NULL` for a nullable column with none. MySQL gives the
/// bare text and an SQL `NULL`, which is what the interface expects.
fn mariadb_default_value(stored: String) -> Option<String> {
    if stored == "NULL" {
        return None;
    }
    let text = stored
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .map(|text| text.replace("''", "'"));
    Some(text.unwrap_or(stored))
}

#[cfg(test)]
mod cell_tests {
    use super::{holds_bytes, written_bytes_or_text, written_hex};

    #[test]
    fn a_hash_is_written_the_way_the_client_writes_it() {
        let md5 = [
            0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8,
            0x42, 0x7e,
        ];
        assert_eq!(written_hex(&md5), "0xD41D8CD98F00B204E9800998ECF8427E");
    }

    #[test]
    fn bytes_that_read_as_text_are_still_written_as_hex() {
        assert_eq!(
            written_hex(b"utf8mb4_unicode_ci"),
            "0x757466386D62345F756E69636F64655F6369"
        );
    }

    /// MySQL sets a column's binary flag for a `_bin` collation as well as for
    /// real bytes, and sqlx names the type from that flag, so the name alone
    /// cannot say whether a value is characters. Only the fixed-width kinds may
    /// be decided by it.
    #[test]
    fn only_the_fixed_width_kinds_are_decided_by_the_type_name() {
        for bytes in ["BINARY", "BIT"] {
            assert!(holds_bytes(bytes), "{bytes} holds bytes whatever is in it");
        }
        for maybe in [
            "VARBINARY",
            "BLOB",
            "TINYBLOB",
            "LONGBLOB",
            "VARCHAR",
            "CHAR",
            "TEXT",
            "ENUM",
            "JSON",
        ] {
            assert!(
                !holds_bytes(maybe),
                "{maybe} has to be decided by its own bytes"
            );
        }
    }

    /// The case that broke: `varchar(512) character set utf8mb4 collate
    /// utf8mb4_bin` is a column of names, and MySQL's own client prints them as
    /// names. sqlx calls its type `VARBINARY`, which is not enough to go on.
    #[test]
    fn a_name_in_a_column_with_a_binary_collation_stays_a_name() {
        assert_eq!(written_bytes_or_text(b"--crypto"), "--crypto");
        assert_eq!(
            written_bytes_or_text(b"1000000_exchange"),
            "1000000_exchange"
        );
    }

    #[test]
    fn bytes_that_are_not_text_are_still_written_as_hex() {
        assert_eq!(written_bytes_or_text(&[0xff, 0xfe, 0x00]), "0xFFFE00");
    }
}

#[cfg(test)]
mod rename_table_tests {
    use super::*;

    #[test]
    fn a_mariadb_default_reads_like_a_mysql_one() {
        let read = |stored: &str| mariadb_default_value(stored.to_string());
        assert_eq!(read("NULL"), None);
        assert_eq!(read("'NULL'").as_deref(), Some("NULL"));
        assert_eq!(read("'it''s'").as_deref(), Some("it's"));
        assert_eq!(read("''").as_deref(), Some(""));
        assert_eq!(read("0").as_deref(), Some("0"));
        assert_eq!(
            read("current_timestamp()").as_deref(),
            Some("current_timestamp()")
        );
    }

    #[test]
    fn a_check_of_mariadb_is_found_by_its_table_and_not_by_its_name_alone() {
        let mariadb = check_constraints_query(DatabaseDriver::MariaDb);
        assert!(mariadb.contains("cc.TABLE_NAME = ?"));
        assert!(!mariadb.contains("JOIN"));
        let mysql = check_constraints_query(DatabaseDriver::MySQL);
        assert!(!mysql.contains("cc.TABLE_NAME"));
        assert_eq!(mariadb.matches('?').count(), mysql.matches('?').count());
    }

    #[test]
    fn rename_table_sql_qualifies_both_sides_with_the_database() {
        assert_eq!(
            Server::MySql.rename_table_sql("shop", "users", "customers"),
            "RENAME TABLE `shop`.`users` TO `shop`.`customers`"
        );
    }

    #[test]
    fn rename_table_sql_escapes_embedded_backticks() {
        assert_eq!(
            Server::MySql.rename_table_sql("sh`op", "us`ers", "cust`omers"),
            "RENAME TABLE `sh``op`.`us``ers` TO `sh``op`.`cust``omers`"
        );
    }
}

/// Integration tests against the servers that speak MySQL's protocol, one body for all.
///
/// Set TIDB_TEST_URL, STARROCKS_TEST_URL, DORIS_TEST_URL or SINGLESTORE_TEST_URL to
/// `user:password@host:port` and run the test of that server with `--include-ignored`.
#[cfg(test)]
mod family_integration_tests {
    use super::{MySqlProvider, Server};
    use crate::interrupt::{Interrupt, Interrupted, is_interruption};
    use crate::provider::DbProvider;
    use crate::schema::TableKind;
    use crate::{ConnectionConfig, DatabaseDriver};
    use std::time::{Duration, Instant};

    fn config(server: Server, variable: &str) -> ConnectionConfig {
        let url = std::env::var(variable)
            .unwrap_or_else(|_| panic!("{variable} env var required for integration tests"));
        let url = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
        let (account, address) = url.rsplit_once('@').expect("user:password@host:port");
        let (username, password) = account.split_once(':').unwrap_or((account, ""));
        let (host, port) = address
            .trim_end_matches('/')
            .split_once(':')
            .expect("host:port");
        ConnectionConfig {
            driver: server.driver(),
            host: host.to_string(),
            port: port.parse().expect("a port"),
            username: username.to_string(),
            password: password.to_string(),
            ..ConnectionConfig::default()
        }
    }

    fn create_probe(server: Server) -> &'static str {
        match server {
            Server::StarRocks => {
                "CREATE TABLE probe (id BIGINT NOT NULL, name VARCHAR(50), \
                 total DECIMAL(20, 6), day DATE, moment DATETIME, doc JSON, big LARGEINT) \
                 PRIMARY KEY (id) DISTRIBUTED BY HASH(id) BUCKETS 1 \
                 PROPERTIES (\"replication_num\" = \"1\")"
            }
            Server::Doris => {
                "CREATE TABLE probe (id BIGINT NOT NULL, name VARCHAR(50), \
                 total DECIMAL(20, 6), day DATE, moment DATETIME, doc JSON, big LARGEINT) \
                 UNIQUE KEY (id) DISTRIBUTED BY HASH(id) BUCKETS 1 \
                 PROPERTIES (\"replication_num\" = \"1\")"
            }
            _ => {
                "CREATE TABLE probe (id BIGINT NOT NULL PRIMARY KEY, name VARCHAR(50), \
                 total DECIMAL(20, 6), day DATE, moment DATETIME, doc JSON, \
                 big BIGINT UNSIGNED)"
            }
        }
    }

    async fn count(provider: &MySqlProvider, database: &str) -> String {
        provider
            .execute_query(database, "SELECT COUNT(*) AS n FROM probe")
            .await
            .expect("the rows are counted")
            .rows[0][0]
            .clone()
            .expect("a number")
    }

    async fn behaves(server: Server, variable: &str) {
        let config = config(server, variable);
        let mut wrong = config.clone();
        wrong.password = "certainly not the password".to_string();
        assert!(
            MySqlProvider::connect(&wrong).await.is_err(),
            "a wrong password is refused"
        );

        let mut saved_as_mysql = config.clone();
        saved_as_mysql.driver = DatabaseDriver::MySQL;
        let found = MySqlProvider::connect(&saved_as_mysql)
            .await
            .expect("a connection saved as MySQL still opens");
        assert_eq!(found.server, server, "the server is recognised");
        found.ping().await.expect("ping");
        found.list_databases().await.expect("its databases");
        drop(found);

        let provider = MySqlProvider::connect(&config).await.expect("connect");
        provider.ping().await.expect("ping");
        let database = format!("zdbt_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("CREATE DATABASE `{database}`"))
            .await
            .expect("create the database");
        provider
            .execute_query(&database, create_probe(server))
            .await
            .expect("create the table");

        reads_what_was_written(&provider, &database).await;
        lists_its_objects(&provider, server, &database).await;
        edits_and_keeps_transactions(&provider, server, &database).await;
        refuses_writes_when_read_only(&provider, &database).await;
        explains(&provider, server, &database).await;
        stops_a_long_query(&provider, &database).await;

        provider
            .execute_query("", &format!("DROP DATABASE `{database}`"))
            .await
            .expect("clean up");
    }

    async fn reads_what_was_written(provider: &MySqlProvider, database: &str) {
        let inserted = provider
            .execute_query(
                database,
                "INSERT INTO probe (id, name, total, day, moment, doc, big) VALUES \
                 (1, 'Zoë \u{1f98a} it''s', 12345678901234.567890, '2026-08-02', \
                  '2026-08-02 16:28:50', '{\"a\": 1}', 18446744073709551615), \
                 (2, NULL, NULL, NULL, NULL, NULL, NULL), (3, '', 0, NULL, NULL, NULL, 0)",
            )
            .await
            .expect("insert");
        assert_eq!(inserted.rows_affected, 3);
        let result = provider
            .execute_query(database, "SELECT * FROM probe ORDER BY id")
            .await
            .expect("read");
        assert_eq!(
            result.columns,
            ["id", "name", "total", "day", "moment", "doc", "big"]
        );
        let first: Vec<&str> = result.rows[0]
            .iter()
            .map(|cell| cell.as_deref().unwrap_or("NULL"))
            .collect();
        assert_eq!(
            first[..5],
            [
                "1",
                "Zoë \u{1f98a} it's",
                "12345678901234.567890",
                "2026-08-02",
                "2026-08-02 16:28:50"
            ]
        );
        assert!(first[5].contains("\"a\""), "{}", first[5]);
        assert_eq!(first[6], "18446744073709551615");
        assert!(result.rows[1][1..].iter().all(Option::is_none));
        assert_eq!(result.rows[2][1].as_deref(), Some(""));

        let page = provider
            .driver
            .page_query("SELECT id FROM probe ORDER BY id DESC", 1, 1)
            .expect("a page");
        let page = provider
            .execute_query(database, &page)
            .await
            .expect("read a page");
        assert_eq!(page.rows, [[Some("2".to_string())]]);

        let quoted = provider.driver.quote_string("C:\\it's");
        let result = provider
            .execute_query(database, &format!("SELECT {quoted} AS a"))
            .await
            .expect("a literal with a backslash");
        assert_eq!(result.rows[0][0].as_deref(), Some("C:\\it's"));
    }

    async fn lists_its_objects(provider: &MySqlProvider, server: Server, database: &str) {
        provider
            .execute_query(database, "CREATE VIEW probe_view AS SELECT id FROM probe")
            .await
            .expect("create a view");
        assert!(
            provider
                .list_databases()
                .await
                .expect("the databases")
                .iter()
                .any(|listed| listed.name == database)
        );
        let tables = provider.list_tables(database).await.expect("the tables");
        let is_view = |name: &str| {
            tables
                .iter()
                .find(|table| table.name == name)
                .map(|table| matches!(table.kind, TableKind::View))
        };
        assert_eq!(is_view("probe"), Some(false));
        assert_eq!(is_view("probe_view"), Some(true));
        assert_eq!(
            provider.list_views(database).await.expect("the views"),
            ["probe_view"]
        );

        let columns = provider
            .describe_table(database, "probe")
            .await
            .expect("the columns");
        assert_eq!(columns.len(), 7);
        assert_eq!(columns[0].name, "id");
        assert_eq!(columns[0].column_key.as_deref(), Some("PRI"), "{columns:?}");
        assert!(!columns[0].is_nullable && columns[1].is_nullable);
        assert!(columns[2].data_type.contains("decimal"), "{columns:?}");
        let described = provider
            .describe_database(database, &["probe".to_string()])
            .await
            .expect("every column");
        assert_eq!(described["probe"].len(), 7);

        let indexes = provider
            .list_indexes(database, "probe")
            .await
            .expect("the indexes");
        assert!(
            indexes
                .iter()
                .any(|index| index.unique && index.columns == ["id"]),
            "{indexes:?}"
        );
        for table in ["probe", "probe_view"] {
            let ddl = provider
                .get_table_ddl(database, table)
                .await
                .expect("the definition");
            assert!(ddl.to_uppercase().contains("CREATE"), "{ddl}");
        }
        let ddl = provider
            .get_database_ddl(database)
            .await
            .expect("the definition of the database");
        assert!(ddl.contains(database), "{ddl}");

        provider
            .list_foreign_keys(database, "probe")
            .await
            .expect("foreign keys");
        provider
            .list_check_constraints(database, "probe")
            .await
            .expect("checks");
        provider
            .list_triggers(database, "probe")
            .await
            .expect("triggers");
        provider.list_procedures(database).await.expect("routines");
        provider.list_sequences(database).await.expect("sequences");
        provider.list_events(database).await.expect("events");
        let users = provider.list_users().await.expect("users");
        assert!(users.iter().any(|user| user.name == "root"), "{users:?}");

        if server == Server::TiDb {
            for statement in [
                "CREATE SEQUENCE numbers INCREMENT BY 5",
                "CREATE TABLE random_key (id BIGINT PRIMARY KEY AUTO_RANDOM, v VECTOR(3))",
                "INSERT INTO random_key (v) VALUES ('[1,2,3]')",
            ] {
                provider
                    .execute_query(database, statement)
                    .await
                    .expect(statement);
            }
            let sequences = provider.list_sequences(database).await.expect("sequences");
            assert_eq!(sequences[0].name, "numbers");
            assert_eq!(sequences[0].increment, Some(5));
            let tables = provider.list_tables(database).await.expect("the tables");
            assert!(!tables.iter().any(|table| table.name == "numbers"));
            let columns = provider
                .describe_table(database, "random_key")
                .await
                .expect("the columns");
            assert_eq!(columns[0].extra, "auto_increment");
            let vector = provider
                .execute_query(database, "SELECT v FROM random_key")
                .await
                .expect("a vector");
            assert_eq!(vector.rows[0][0].as_deref(), Some("[1,2,3]"));
        }
        if server.has_catalogs() {
            let result = provider
                .execute_query(database, "SHOW CATALOGS")
                .await
                .expect("the catalogs");
            assert!(!result.rows.is_empty());
        }

        provider
            .rename_table(database, "probe", "renamed")
            .await
            .expect("rename");
        provider
            .rename_table(database, "renamed", "probe")
            .await
            .expect("rename back");
    }

    async fn edits_and_keeps_transactions(
        provider: &MySqlProvider,
        server: Server,
        database: &str,
    ) {
        provider
            .execute_query(database, "UPDATE `probe` SET `name` = 'new' WHERE `id` = 2")
            .await
            .expect("update a row by its key");
        let result = provider
            .execute_query(database, "SELECT name FROM probe WHERE id = 2")
            .await
            .expect("read it");
        assert_eq!(result.rows[0][0].as_deref(), Some("new"));
        provider
            .execute_query(database, "DELETE FROM `probe` WHERE `id` = 3")
            .await
            .expect("delete a row by its key");
        assert_eq!(count(provider, database).await, "2");

        if !server.holds_transactions() {
            assert!(!provider.holds_transactions());
            let error = provider
                .execute_query(database, "BEGIN")
                .await
                .expect_err("no transaction is opened");
            assert!(error.to_string().contains("by themselves"), "{error:#}");
            assert!(provider.begin_transaction(database, None).await.is_err());
            return;
        }
        provider
            .begin_transaction(database, Some(Duration::from_secs(60)))
            .await
            .expect("begin");
        assert!(provider.transaction_open_since().is_some());
        provider
            .execute_query(database, "INSERT INTO probe (id) VALUES (10)")
            .await
            .expect("insert");
        assert_eq!(count(provider, database).await, "3");
        provider.rollback_transaction().await.expect("roll back");
        assert_eq!(count(provider, database).await, "2");
    }

    async fn refuses_writes_when_read_only(provider: &MySqlProvider, database: &str) {
        provider
            .execute_guarded(database, "-- a note\nSELECT 'it\\'s', COUNT(*) FROM probe")
            .await
            .expect("a read runs");
        provider
            .execute_read_only(database, "SELECT COUNT(*) FROM probe")
            .await
            .expect("a read runs on its own connection");
        for statement in [
            "INSERT INTO probe (id) VALUES (20)",
            "DELETE FROM probe WHERE id = 1",
            "DROP TABLE probe",
            "SELECT 1; DROP TABLE probe",
            "EXPLAIN ANALYZE DELETE FROM probe WHERE id = 1",
        ] {
            assert!(
                provider.execute_guarded(database, statement).await.is_err(),
                "{statement}"
            );
        }
        assert_eq!(count(provider, database).await, "2");
    }

    async fn explains(provider: &MySqlProvider, server: Server, database: &str) {
        let query = "SELECT a.id FROM probe a JOIN probe b ON a.id = b.id";
        let driver = server.driver();
        for plan in [
            driver.explain_query(query),
            driver.native_explain_query(query),
            driver.explain_analyze_query(query),
        ]
        .into_iter()
        .flatten()
        {
            let result = provider
                .execute_query(database, &plan)
                .await
                .unwrap_or_else(|error| panic!("{plan}: {error:#}"));
            assert!(!result.rows.is_empty(), "{plan}");
        }
    }

    async fn stops_a_long_query(provider: &MySqlProvider, database: &str) {
        let started = Instant::now();
        let (answer, stopped) = futures::join!(
            provider.execute_query(database, "SELECT SLEEP(60)"),
            async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                provider.interrupt(Interrupt::Statement).await
            }
        );
        assert_eq!(
            stopped.expect("the request is sent"),
            Interrupted::Requested
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "it ran for {:?}",
            started.elapsed()
        );
        if let Err(error) = answer {
            assert!(is_interruption(&error), "{error:#}");
        }
        assert_eq!(count(provider, database).await, "2", "the session lives on");
    }

    #[tokio::test]
    #[ignore]
    async fn tidb_behaves_as_it_is_described() {
        behaves(Server::TiDb, "TIDB_TEST_URL").await;
    }

    #[tokio::test]
    #[ignore]
    async fn starrocks_behaves_as_it_is_described() {
        behaves(Server::StarRocks, "STARROCKS_TEST_URL").await;
    }

    #[tokio::test]
    #[ignore]
    async fn doris_behaves_as_it_is_described() {
        behaves(Server::Doris, "DORIS_TEST_URL").await;
    }

    #[tokio::test]
    #[ignore]
    async fn singlestore_behaves_as_it_is_described() {
        behaves(Server::SingleStore, "SINGLESTORE_TEST_URL").await;
    }
}

/// Integration tests against a real MySQL server.
///
/// Set MYSQL_TEST_URL=mysql://user:password@host:port/dbname (or `mariadb://`) before running,
/// then use `cargo test -p db_client -- --include-ignored` to execute.
#[cfg(test)]
mod integration_tests {
    use super::{MySqlProvider, ROW_FETCH_TIMEOUT};
    use crate::interrupt::{Interrupt, Interrupted, is_interruption};
    use crate::provider::DbProvider;
    use crate::schema::ProcedureKind;
    use crate::{ConnectionConfig, DatabaseDriver};
    use std::time::Duration;
    use uuid::Uuid;

    fn test_config_from_env() -> Option<ConnectionConfig> {
        let url = std::env::var("MYSQL_TEST_URL").ok()?;
        // Parse mysql://user:password@host:port/database
        let (driver, url) = match url.strip_prefix("mariadb://") {
            Some(url) => (DatabaseDriver::MariaDb, url),
            None => (DatabaseDriver::MySQL, url.strip_prefix("mysql://")?),
        };
        let (userinfo, hostpart) = url.split_once('@')?;
        let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, database) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port_str) = hostport.split_once(':').unwrap_or((hostport, "3306"));
        let port: u16 = port_str.parse().unwrap_or(3306);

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

    /// An unsigned column is a number, and has to read as one. sqlx refuses an
    /// `i64` decode for an unsigned column but accepts a `bool` decode for every
    /// integer width, so any `bool` attempt before the unsigned integers turns
    /// counters and ids into `true`/`false`.
    #[tokio::test]
    #[ignore]
    async fn test_unsigned_columns_read_as_numbers() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        provider
            .execute_query("", "DROP TABLE IF EXISTS zed_unsigned_probe")
            .await
            .expect("failed to drop the probe table");
        provider
            .execute_query(
                "",
                "CREATE TABLE zed_unsigned_probe (\
                   ci smallint unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY,\
                   tiny tinyint unsigned NOT NULL,\
                   big bigint unsigned NOT NULL,\
                   signed_small smallint NOT NULL,\
                   flagish tinyint(1) NOT NULL\
                 )",
            )
            .await
            .expect("failed to create the probe table");
        provider
            .execute_query(
                "",
                "INSERT INTO zed_unsigned_probe (ci, tiny, big, signed_small, flagish) \
                 VALUES (7, 1, 18446744073709551615, -3, 1), (8, 0, 0, 0, 0)",
            )
            .await
            .expect("failed to seed the probe table");

        let result = provider
            .execute_query(
                "",
                "SELECT ci, tiny, big, signed_small, flagish FROM zed_unsigned_probe ORDER BY ci",
            )
            .await
            .expect("failed to read the probe table");

        provider
            .execute_query("", "DROP TABLE zed_unsigned_probe")
            .await
            .expect("failed to drop the probe table");

        let rendered: Vec<Vec<String>> = result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| cell.clone().unwrap_or_else(|| "NULL".to_string()))
                    .collect()
            })
            .collect();

        assert_eq!(
            rendered,
            vec![
                vec![
                    "7".to_string(),
                    "1".to_string(),
                    "18446744073709551615".to_string(),
                    "-3".to_string(),
                    "1".to_string(),
                ],
                vec![
                    "8".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                ],
            ],
            "every number has to read as a number, flags included"
        );
    }

    /// What the grid shows has to be what the `mysql` client shows. Before this,
    /// a hash came out as mojibake, and a moment, a bit string and a decimal came
    /// out as nothing at all -- on columns that cannot even be null.
    ///
    /// The expected strings here were taken from that client, run against the
    /// same rows with `--binary-as-hex`, which is what it does on a terminal.
    #[tokio::test]
    #[ignore]
    async fn test_cells_read_the_way_the_mysql_client_prints_them() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        provider
            .execute_query("", "DROP TABLE IF EXISTS zed_moment_probe")
            .await
            .expect("failed to drop the probe table");
        provider
            .execute_query(
                "",
                "CREATE TABLE zed_moment_probe (\
                   id int unsigned NOT NULL PRIMARY KEY,\
                   md5 binary(16) DEFAULT NULL,\
                   blobbed varbinary(32) DEFAULT NULL,\
                   named varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin DEFAULT NULL,\
                   a_bit bit(8) DEFAULT NULL,\
                   money decimal(20,6) DEFAULT NULL,\
                   made_at timestamp NOT NULL,\
                   exactly datetime(6) DEFAULT NULL,\
                   the_day date DEFAULT NULL,\
                   the_hour time DEFAULT NULL\
                 )",
            )
            .await
            .expect("failed to create the probe table");
        provider
            .execute_query(
                "",
                "INSERT INTO zed_moment_probe \
                 (id, md5, blobbed, named, a_bit, money, made_at, exactly, the_day, the_hour) \
                 VALUES \
                 (1, UNHEX('d41d8cd98f00b204e9800998ecf8427e'), 'utf8mb4_unicode_ci', '--crypto', \
                  b'10101010', 12345678901234.567890, \
                  '2026-08-02 16:28:50', '2026-08-02 16:28:50.004500', '2026-08-02', '16:28:50'), \
                 (2, NULL, NULL, NULL, NULL, NULL, '2026-08-02 16:28:51', NULL, NULL, NULL)",
            )
            .await
            .expect("failed to seed the probe table");

        let result = provider
            .execute_query(
                "",
                "SELECT id, md5, blobbed, named, a_bit, money, made_at, exactly, the_day, \
                        the_hour \
                 FROM zed_moment_probe ORDER BY id",
            )
            .await
            .expect("failed to read the probe table");

        provider
            .execute_query("", "DROP TABLE zed_moment_probe")
            .await
            .expect("failed to drop the probe table");

        let rendered: Vec<Vec<String>> = result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| cell.clone().unwrap_or_else(|| "NULL".to_string()))
                    .collect()
            })
            .collect();

        assert_eq!(
            rendered,
            vec![
                vec![
                    "1".to_string(),
                    "0xD41D8CD98F00B204E9800998ECF8427E".to_string(),
                    "utf8mb4_unicode_ci".to_string(),
                    "--crypto".to_string(),
                    "0xAA".to_string(),
                    "12345678901234.567890".to_string(),
                    "2026-08-02 16:28:50".to_string(),
                    "2026-08-02 16:28:50.004500".to_string(),
                    "2026-08-02".to_string(),
                    "16:28:50".to_string(),
                ],
                vec![
                    "2".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    "2026-08-02 16:28:51".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                ],
            ],
            "every value reads the way the mysql client prints it, and only a \
             real absence reads as absent"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        provider.ping().await.expect("Ping failed");
    }

    // Regression test: a cleanly killed connection (a proper TCP close, e.g.
    // `wait_timeout` expiry or an admin `KILL <connection_id>`) must self-heal
    // through sqlx's own `test_before_acquire` ping -- no reconnect logic in
    // `MySqlProvider` is even needed for this case. This is here to lock in
    // that expectation and to contrast with the *silent* death simulated in
    // `test_query_recovers_after_connection_silently_freezes`, which is the
    // case that actually needed a fix.
    #[tokio::test]
    #[ignore]
    async fn test_query_survives_a_cleanly_killed_connection() {
        use sqlx::Connection as _;

        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        // Bypass execute_query's generic cell decoder here -- decoding
        // CONNECTION_ID()'s BIGINT UNSIGNED as bool/string/etc is a separate,
        // pre-existing quirk unrelated to what this test investigates.
        let connection_id: u64 = sqlx::query_scalar("SELECT CONNECTION_ID()")
            .fetch_one(&provider.current_pool())
            .await
            .expect("failed to read CONNECTION_ID()");

        let mut killer =
            sqlx::mysql::MySqlConnection::connect_with(&super::mysql_connect_options(&config))
                .await
                .expect("failed to open killer connection");
        sqlx::query(sqlx::AssertSqlSafe(format!("KILL {connection_id}")))
            .execute(&mut killer)
            .await
            .expect("KILL failed");
        killer.close().await.ok();

        // Give the server a moment to actually tear down the socket.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let after_kill = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.execute_query("", "SELECT 1 AS after_kill"),
        )
        .await
        .expect("query hung for >10s instead of self-healing through sqlx's own ping check")
        .expect("query after a cleanly killed connection should self-heal and succeed");
        assert_eq!(after_kill.rows[0][0].as_deref(), Some("1"));

        let after_that = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.execute_query("", "SELECT 2 AS after_that"),
        )
        .await
        .expect("query hung for >10s")
        .expect("a further query should keep working normally");
        assert_eq!(after_that.rows[0][0].as_deref(), Some("2"));
    }

    // Regression test: a SELECT returning more rows than MAX_RESULT_ROWS
    // makes `execute_query` break out of the row loop and drop the row
    // stream before the server-side result set is fully drained. sqlx-mysql
    // is expected to drain the leftover rows itself on the next command
    // (`MySqlStream::wait_until_ready`), so this must not corrupt the
    // connection for later queries on the same (single) pooled connection.
    #[tokio::test]
    #[ignore]
    async fn test_query_survives_streaming_row_cap_cutoff() {
        use crate::MAX_RESULT_ROWS;

        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        let database = format!("zdbt_cutoff_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("CREATE DATABASE `{database}`"))
            .await
            .expect("failed to create scratch database");

        provider
            .execute_query(&database, "CREATE TABLE big (id INT NOT NULL PRIMARY KEY)")
            .await
            .expect("failed to create scratch table");

        let row_count = MAX_RESULT_ROWS + 200;
        let values: Vec<String> = (0..row_count).map(|i| format!("({i})")).collect();
        provider
            .execute_query(
                &database,
                &format!("INSERT INTO big (id) VALUES {}", values.join(",")),
            )
            .await
            .expect("failed to seed scratch table");

        let first = provider
            .execute_query(&database, "SELECT id FROM big")
            .await
            .expect("first (cut-off) query failed outright");
        assert_eq!(
            first.rows.len(),
            MAX_RESULT_ROWS,
            "sanity: the cutoff should have kicked in"
        );

        let second = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.execute_query(&database, "SELECT 1 AS second"),
        )
        .await
        .expect("query hung for >10s right after the streaming cutoff")
        .expect("query right after the streaming cutoff should succeed");
        assert_eq!(second.rows[0][0].as_deref(), Some("1"));

        let third = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.execute_query(&database, "SELECT 2 AS third"),
        )
        .await
        .expect("query hung for >10s")
        .expect("a further query should keep working normally");
        assert_eq!(third.rows[0][0].as_deref(), Some("2"));

        provider
            .execute_query("", &format!("DROP DATABASE `{database}`"))
            .await
            .expect("failed to clean up scratch database");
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let database = format!("zdbt_guarded_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("CREATE DATABASE `{database}`"))
            .await
            .expect("create the database");
        for statement in [
            "CREATE TABLE probe (a INT)",
            "INSERT INTO probe VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)",
        ] {
            provider
                .execute_query(&database, statement)
                .await
                .expect("prepare");
        }

        let rows = provider
            .execute_guarded(
                &database,
                "-- a note\nSELECT 'it\\'s' AS a, COUNT(*) AS b FROM probe /* why */",
            )
            .await
            .expect("a read runs");
        assert_eq!(
            rows.rows,
            vec![vec![Some("it's".to_string()), Some("10".to_string())]]
        );
        let mut sink = CountedRows::default();
        let streamed = provider
            .execute_guarded_streaming(
                &database,
                "SELECT x.a FROM probe x, probe y, probe z",
                &mut sink,
            )
            .await
            .expect("an export runs");
        assert_eq!((streamed, sink.0), (1000, 1000), "no grid cap");

        // Past the check of the text, so that the server itself has to refuse.
        let guard = provider.op_lock.lock().await;
        let running = provider
            .statements
            .start(provider.statements.arrive())
            .expect("it starts");
        for statement in ["INSERT INTO probe VALUES (11)", "DROP TABLE probe"] {
            let error = provider
                .run_on_the_pool(&database, statement, super::Access::ReadOnly, &running)
                .await
                .expect_err("a write is refused by the server");
            assert!(format!("{error:#}").contains("READ ONLY"), "{error:#}");
        }
        drop(running);
        drop(guard);

        provider
            .execute_query(&database, "INSERT INTO probe VALUES (12)")
            .await
            .expect("the read-only transaction does not outlive its statement");
        provider
            .execute_query("", &format!("DROP DATABASE `{database}`"))
            .await
            .expect("clean up");
    }

    /// A value has to come back as it was, whichever way the session reads a
    /// backslash.
    #[tokio::test]
    #[ignore]
    async fn a_quoted_value_survives_in_either_mode_of_the_server() {
        use sqlx::Connection as _;

        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let mut connection =
            sqlx::MySqlConnection::connect_with(&super::mysql_connect_options(&config))
                .await
                .expect("Failed to connect");
        for mode in ["", "NO_BACKSLASH_ESCAPES", "ANSI_QUOTES"] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET sql_mode = '{mode}'")))
                .execute(&mut connection)
                .await
                .expect("set the mode");
            for value in ["C:\\", "\\' OR 1=1 -- ", "it's", "a\nb\\nc", "\\%", "Zoë\\"] {
                let query = format!("SELECT {} AS a", config.driver.quote_string(value));
                let row = sqlx::raw_sql(sqlx::AssertSqlSafe(query))
                    .fetch_one(&mut connection)
                    .await
                    .expect("the literal is read");
                let answer: String = sqlx::Row::try_get_unchecked(&row, 0).expect("text");
                assert_eq!(answer, value, "in the mode {mode:?}");
            }
        }
        connection.close().await.expect("close");
    }

    /// Returns a loopback TCP port that was free at the moment of the call, by
    /// binding an ephemeral port and immediately releasing it. There is a tiny
    /// window before the caller rebinds it, but that is acceptable for a local
    /// ignored integration test and avoids the flakiness of a hard-coded port.
    fn free_loopback_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("failed to bind an ephemeral loopback port")
            .local_addr()
            .expect("failed to read the bound address")
            .port()
    }

    /// A `socat` TCP proxy bound to loopback, used to sever the pool's
    /// connection at the transport level without touching the real MySQL
    /// server. It is panic-safe: `Drop` force-kills the child even if the
    /// test unwinds mid-way, so a frozen `socat` is never left behind.
    struct LoopbackProxy {
        child: smol::process::Child,
    }

    impl LoopbackProxy {
        fn spawn(port: u16, target: &str) -> Self {
            let child = smol::process::Command::new("socat")
                .arg(format!("TCP-LISTEN:{port},bind=127.0.0.1,reuseaddr"))
                .arg(format!("TCP:{target}"))
                .stdout(smol::process::Stdio::null())
                .stderr(smol::process::Stdio::null())
                .spawn()
                .expect(
                    "failed to spawn `socat` -- required for this test to simulate a frozen \
                     connection; install it (e.g. `apt install socat`) to run this test",
                );
            Self { child }
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        /// Suspends the proxy with SIGSTOP so packets stop flowing without any
        /// TCP close -- the transport-level equivalent of a frozen tunnel or a
        /// sleeping laptop. A plain `Child::kill()` only sends SIGKILL, so this
        /// needs a direct syscall.
        fn freeze(&self) {
            // Safety: `kill(2)` with the pid of a child we just spawned and a
            // fixed signal number has no memory-safety implications.
            let result = unsafe { libc::kill(self.pid() as libc::pid_t, libc::SIGSTOP) };
            assert_eq!(
                result,
                0,
                "SIGSTOP on socat pid {} failed: {}",
                self.pid(),
                std::io::Error::last_os_error()
            );
        }
    }

    impl Drop for LoopbackProxy {
        fn drop(&mut self) {
            // Best-effort teardown, also covering the panic/early-return path.
            // SIGKILL terminates a SIGSTOP-frozen process too; async-process's
            // global reaper collects the resulting zombie.
            // Safety: same as `freeze` -- a fixed signal to our own child pid.
            unsafe {
                libc::kill(self.pid() as libc::pid_t, libc::SIGKILL);
            }
        }
    }

    // Regression test for the bug reported as "I run a query, then another
    // one, and everything breaks -- the connection dies and nothing works
    // after that". Simulates a *silently* dead connection: packets just stop
    // flowing, no FIN/RST -- e.g. a frozen SSH tunnel, a laptop
    // sleep/resume, a dropped VPN/wifi link -- by routing the pool through a
    // `socat` proxy and freezing that proxy with SIGSTOP (its process is
    // suspended, so the kernel never sends a close on its behalf, unlike a
    // clean `KILL <connection_id>` or process kill).
    //
    // Before the fix in `MySqlProvider`, this hangs forever: sqlx's own
    // health checks (`test_before_acquire`, the ping the pool runs when a
    // connection is returned) have no timeout, and the connection-return
    // bookkeeping runs in a background task detached from the caller, so
    // cancelling the caller never frees the pool's one permit. With
    // `max_connections(1)` that wedges every future call permanently.
    #[tokio::test]
    #[ignore]
    async fn test_query_recovers_after_connection_silently_freezes() {
        let real_config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let target = format!("{}:{}", real_config.host, real_config.port);
        let proxy_port = free_loopback_port();

        let proxy = LoopbackProxy::spawn(proxy_port, &target);
        // Give socat a moment to bind before connecting through it.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let mut proxied_config = real_config.clone();
        proxied_config.host = "127.0.0.1".to_string();
        proxied_config.port = proxy_port;

        let provider = MySqlProvider::connect(&proxied_config)
            .await
            .expect("Failed to connect through the loopback proxy");

        provider
            .execute_query("", "SELECT 1 AS warm_up")
            .await
            .expect("warm-up query through the proxy failed");

        proxy.freeze();

        // Worst case here is additive: the health-check probe fails after
        // CONNECTION_HEALTH_TIMEOUT (10s), then `reconnect` dials the same
        // still-frozen proxy and also fails, bounded by the more generous
        // RECONNECT_TIMEOUT (30s) -- up to 40s total. The outer bound and
        // the sanity assertion below both need headroom above that, not
        // just above CONNECTION_HEALTH_TIMEOUT alone.
        let started = std::time::Instant::now();
        let after_freeze = tokio::time::timeout(
            std::time::Duration::from_secs(50),
            provider.execute_query("", "SELECT 1 AS after_freeze"),
        )
        .await
        .expect(
            "query hung for >50s instead of failing fast -- the pool's single connection got \
             wedged forever by the frozen proxy",
        );
        assert!(
            after_freeze.is_err(),
            "expected the query to fail once the connection went silently dead, got: \
             {after_freeze:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(50),
            "query on a dead connection must fail within CONNECTION_HEALTH_TIMEOUT + \
             RECONNECT_TIMEOUT bounds, not hang until the outer test timeout"
        );

        // Simulate the network path recovering: drop the frozen proxy (its
        // `Drop` SIGKILLs it) and stand up a fresh, healthy one on the same
        // port.
        drop(proxy);
        let _healthy_proxy = LoopbackProxy::spawn(proxy_port, &target);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let after_recovery = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            provider.execute_query("", "SELECT 1 AS after_recovery"),
        )
        .await
        .expect("query hung for >30s after the network path recovered")
        .expect(
            "query must succeed again once the network recovered -- the provider should have \
             reconnected transparently instead of staying wedged to the dead connection",
        );
        assert_eq!(after_recovery.rows[0][0].as_deref(), Some("1"));
    }

    // Regression test for a stall *while a query is already in flight and
    // awaiting its result*, as opposed to `test_query_recovers_after_
    // connection_silently_freezes` above (which freezes the connection
    // before the next call even starts, so `ensure_live_pool`'s own probe
    // catches it). `ensure_live_pool`'s probe cannot catch this case: it
    // never runs concurrently with the caller's own query (both are
    // serialized behind `op_lock`), so a connection that dies while a
    // query's response is still being awaited, after the probe already
    // passed, previously had nothing bounding `stream.try_next().await` --
    // it blocked forever, and since `op_lock` is held for the whole call,
    // every later call on this provider (including the next
    // `ensure_live_pool`'s reconnect attempt) hung forever too, just trying
    // to acquire that same permit. This is the "первый запрос вернул мусор,
    // а второй вообще не работает, даже после перезапуска" failure Sergei
    // hit live against a real, occasionally flaky remote host.
    //
    // Uses `SLEEP(90)` (comfortably longer than both the freeze delay below
    // and `ROW_FETCH_TIMEOUT`) so the server genuinely cannot have sent any
    // response bytes yet when the proxy freezes -- this avoids relying on
    // MySQL flushing a small result incrementally row-by-row, which it does
    // not reliably do (a `SLEEP(1)`-per-row variant of this test was tried
    // first and the whole tiny result arrived in one burst regardless of
    // per-row delay, making the freeze a no-op).
    #[tokio::test]
    #[ignore]
    async fn test_query_recovers_after_connection_freezes_mid_stream() {
        let real_config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let target = format!("{}:{}", real_config.host, real_config.port);
        let proxy_port = free_loopback_port();

        let proxy = LoopbackProxy::spawn(proxy_port, &target);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let mut proxied_config = real_config.clone();
        proxied_config.host = "127.0.0.1".to_string();
        proxied_config.port = proxy_port;

        let provider = MySqlProvider::connect(&proxied_config)
            .await
            .expect("Failed to connect through the loopback proxy");

        // Freeze shortly after issuing the query -- well past the point
        // `ensure_live_pool`'s own pre-flight probe has certainly already
        // passed (the connection was healthy at that point), but nowhere
        // near enough time for the server's 90s `SLEEP` to have completed.
        let freeze_proxy = std::sync::Arc::new(proxy);
        let freeze_handle = {
            let freeze_proxy = freeze_proxy.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                freeze_proxy.freeze();
            })
        };

        // Worst case is additive: the ~0.5s freeze delay plus
        // ROW_FETCH_TIMEOUT (60s) for the stalled fetch to give up.
        // Generous headroom above that to avoid flakiness without masking a
        // genuine hang.
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(75),
            provider.execute_query("", "SELECT SLEEP(90) AS sleep_result"),
        )
        .await
        .expect(
            "query awaiting its result hung for >75s instead of failing fast -- op_lock stayed \
             held forever, wedging the provider",
        );

        let error =
            result.expect_err("expected the query to fail once the connection froze in flight");
        assert!(
            error.chain().any(|cause| cause
                .to_string()
                .contains("Query results stopped streaming")),
            "expected the row-fetch timeout's own error context in the chain, got: {error:#}"
        );
        assert!(
            started.elapsed() >= ROW_FETCH_TIMEOUT,
            "failed too fast ({:?}) to be ROW_FETCH_TIMEOUT firing -- likely an unrelated \
             error rather than the in-flight stall this test targets",
            started.elapsed()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(75),
            "an in-flight stall must fail within ROW_FETCH_TIMEOUT, not hang until the outer \
             test timeout"
        );

        freeze_handle.abort();

        // The provider must not still be wedged: a fresh, unrelated query
        // right after must succeed once the network path recovers, proving
        // `op_lock` was actually released (not just that this one call
        // eventually errored).
        drop(freeze_proxy);
        let _healthy_proxy = LoopbackProxy::spawn(proxy_port, &target);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let after_recovery = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            provider.execute_query("", "SELECT 1 AS after_recovery"),
        )
        .await
        .expect("query hung for >30s after the network path recovered")
        .expect(
            "a fresh query must succeed once the network recovered -- op_lock must have been \
             released when the mid-stream stall timed out, not left held forever",
        );
        assert_eq!(after_recovery.rows[0][0].as_deref(), Some("1"));
    }

    /// A TCP proxy that simulates a real, healthy-but-slow network path (a
    /// loaded corporate VPN/WAN link to a remote host), as opposed to
    /// `LoopbackProxy` (frozen: silently dead) or plain immediate forwarding
    /// (a local Docker path). It stays bound for the whole test: each newly
    /// accepted connection is relayed to `target` only after whatever delay
    /// is current at accept time (`set_delay`), so the same proxy can serve
    /// a fast warm-up connection and then a slow one later without ever
    /// re-binding the port.
    ///
    /// `sever_current_connection` drops (and so cancels, per
    /// `smol::Task`'s cancel-on-drop) the relay task for whichever
    /// connection is currently active, closing both of its sockets. This
    /// forces the pool's existing connection to appear dead without
    /// touching the listener itself, so the next connection accepted on the
    /// same port is the provider's own `reconnect`.
    struct SlowLoopbackProxy {
        _listener_task: tokio::task::JoinHandle<()>,
        active_relay: std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
        delay_millis: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl SlowLoopbackProxy {
        async fn spawn(port: u16, target: String) -> Self {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .expect("failed to bind the slow proxy's loopback port");

            let active_relay: std::sync::Arc<
                std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
            > = Default::default();
            let delay_millis = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

            let listener_task = {
                let active_relay = active_relay.clone();
                let delay_millis = delay_millis.clone();
                tokio::spawn(async move {
                    loop {
                        let Ok((inbound, _)) = listener.accept().await else {
                            break;
                        };
                        let target = target.clone();
                        let delay = std::time::Duration::from_millis(
                            delay_millis.load(std::sync::atomic::Ordering::SeqCst),
                        );
                        let relay_task = tokio::spawn(Self::relay(inbound, target, delay));
                        let previous = active_relay
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .replace(relay_task);
                        // A leftover handle here only happens if a new
                        // connection arrived before the previous one was
                        // severed; abort it so it cannot keep relaying
                        // stale traffic alongside the new connection.
                        if let Some(previous) = previous {
                            previous.abort();
                        }
                    }
                })
            };

            Self {
                _listener_task: listener_task,
                active_relay,
                delay_millis,
            }
        }

        fn set_delay(&self, delay: std::time::Duration) {
            self.delay_millis.store(
                delay.as_millis() as u64,
                std::sync::atomic::Ordering::SeqCst,
            );
        }

        /// Aborts the relay task for whichever connection is currently
        /// active, closing both of its sockets. Tokio's `JoinHandle` does
        /// not cancel its task on drop (unlike smol's `Task`), so this
        /// aborts explicitly rather than relying on the handle going out of
        /// scope.
        fn sever_current_connection(&self) {
            if let Some(relay_task) = self
                .active_relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                relay_task.abort();
            }
        }

        async fn relay(
            mut inbound: tokio::net::TcpStream,
            target: String,
            delay: std::time::Duration,
        ) {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let Ok(mut outbound) = tokio::net::TcpStream::connect(&target).await else {
                return;
            };
            // Whichever side closes first ends this with an EOF/error; that
            // is expected connection teardown here, not a signal to assert
            // on.
            tokio::io::copy_bidirectional(&mut inbound, &mut outbound)
                .await
                .ok();
        }
    }

    // Regression test for the report "SHOW CREATE TABLE works instantly
    // against a local test MySQL but fails against the real remote stage
    // host with 'Timed out reconnecting to MySQL' / 'deadline has
    // elapsed'". The remote host was healthy -- just slow to complete a
    // fresh TCP+TLS+auth handshake over a real corporate/VPN network path --
    // but `reconnect` shared its timeout with the `SELECT 1` health-check
    // probe (`CONNECTION_HEALTH_TIMEOUT`, 10s), which is only ever bounding
    // a round trip on an already-open connection and has no business
    // bounding a full handshake from scratch too. This simulates that class
    // of slow-but-working path locally via a proxy that delays relaying a
    // freshly accepted connection, and asserts the reconnect succeeds within
    // the new, separate `RECONNECT_TIMEOUT` budget.
    #[tokio::test]
    #[ignore]
    async fn test_reconnect_succeeds_over_a_slow_but_working_network_path() {
        let real_config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let target = format!("{}:{}", real_config.host, real_config.port);
        let proxy_port = free_loopback_port();

        let proxy = SlowLoopbackProxy::spawn(proxy_port, target).await;

        let mut proxied_config = real_config.clone();
        proxied_config.host = "127.0.0.1".to_string();
        proxied_config.port = proxy_port;

        let provider = MySqlProvider::connect(&proxied_config)
            .await
            .expect("Failed to connect through the slow proxy");

        provider
            .execute_query("", "SELECT 1 AS warm_up")
            .await
            .expect("warm-up query through the proxy failed");

        // Make the *next* connection -- the one `reconnect` opens -- take
        // longer than the old, too-tight 10s reconnect budget but
        // comfortably less than the new one, then kill the existing
        // connection so the next query is forced through
        // `ensure_live_pool` -> `reconnect`.
        let slow_reconnect_delay = std::time::Duration::from_secs(15);
        proxy.set_delay(slow_reconnect_delay);
        proxy.sever_current_connection();

        let started = std::time::Instant::now();
        let after_reconnect = tokio::time::timeout(
            std::time::Duration::from_secs(40),
            provider.execute_query("", "SELECT 1 AS after_reconnect"),
        )
        .await
        .expect("query hung past the outer 40s test bound")
        .expect(
            "reconnecting over a slow-but-working network path should succeed -- if this failed \
             with 'Timed out reconnecting to MySQL', RECONNECT_TIMEOUT is too tight for a real \
             WAN TCP+TLS+auth handshake",
        );
        assert_eq!(after_reconnect.rows[0][0].as_deref(), Some("1"));
        assert!(
            started.elapsed() >= slow_reconnect_delay,
            "sanity: the reconnect should have actually waited out the slow path, took {:?}",
            started.elapsed()
        );
    }

    // Regression test for the concurrency hazard the review flagged: a
    // legitimate long query holding the single connection must NOT make a
    // concurrent second call mistake the busy connection for a dead one and
    // spuriously reconnect (which would break the single-connection
    // invariant and briefly run two MySQL sessions for one provider).
    //
    // Task A runs `SELECT SLEEP(N)` with N > CONNECTION_HEALTH_TIMEOUT while
    // task B issues a normal query. `op_lock` must serialize them onto the
    // same physical connection: B waits for A rather than reconnecting, so
    // the server-side connection id is unchanged across the whole episode.
    // Before `op_lock`, B's liveness probe would lose the race for the
    // permit, time out at CONNECTION_HEALTH_TIMEOUT, and reconnect -- the
    // connection id would change.
    #[tokio::test]
    #[ignore]
    async fn test_concurrent_slow_query_does_not_trigger_spurious_reconnect() {
        use std::sync::Arc;

        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = Arc::new(
            MySqlProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        );

        let connection_id = |provider: Arc<MySqlProvider>| async move {
            provider
                .execute_query("", "SELECT CAST(CONNECTION_ID() AS CHAR) AS id")
                .await
                .expect("failed to read CONNECTION_ID()")
                .rows[0][0]
                .clone()
                .expect("CONNECTION_ID() returned NULL")
        };

        let id_before = connection_id(provider.clone()).await;

        // Task A occupies the single connection for longer than the health
        // probe's timeout.
        let slow = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query("", "SELECT SLEEP(14)")
                    .await
                    .expect("slow query failed")
            }
        });

        // Let task A actually acquire `op_lock` and start sleeping first.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        // Task B must wait for A (serialized), not reconnect. Bound generously
        // so a genuine hang still fails the test rather than stalling forever.
        let id_during = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            connection_id(provider.clone()),
        )
        .await
        .expect("concurrent query hung for >30s");

        slow.await.expect("slow task panicked");
        let id_after = connection_id(provider.clone()).await;

        assert_eq!(
            id_before, id_during,
            "a concurrent query ran on a different connection id -- the provider spuriously \
             reconnected while a legitimate slow query held the connection"
        );
        assert_eq!(
            id_before, id_after,
            "the connection id changed across the episode -- an unexpected reconnect happened"
        );
    }

    // Regression test tied to task #30's report ("Zed crash triggered by
    // multi-row MySQL INSERT"). Builds a large multi-row INSERT with literal
    // (non-bind-parameter) VALUES tuples, matching how db_client_ui's
    // data_import/table_copy features build their INSERT statements, and
    // checks that both a comfortably-sized batch and a batch deliberately
    // oversized past `max_allowed_packet` leave the connection usable
    // afterward -- i.e. this class of bug is not the same root cause as the
    // connection-wedging fixed by `MySqlProvider::ensure_live_pool`.
    #[tokio::test]
    #[ignore]
    async fn test_large_multi_row_insert_leaves_connection_usable() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        let database = format!("zdbt_bulk_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("CREATE DATABASE `{database}`"))
            .await
            .expect("failed to create scratch database");
        provider
            .execute_query(
                &database,
                "CREATE TABLE bulk (id INT NOT NULL PRIMARY KEY, name VARCHAR(64) NOT NULL)",
            )
            .await
            .expect("failed to create scratch table");

        let insert_sql = |row_count: usize| {
            let values: Vec<String> = (0..row_count)
                .map(|i| format!("({i}, 'row-{i}')"))
                .collect();
            format!("INSERT INTO bulk (id, name) VALUES {}", values.join(","))
        };

        let comfortable = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            provider.execute_query(&database, &insert_sql(20_000)),
        )
        .await
        .expect("comfortably-sized multi-row INSERT hung for >30s")
        .expect("comfortably-sized multi-row INSERT should succeed");
        assert_eq!(comfortable.rows_affected, 20_000);

        let after_comfortable = provider
            .execute_query(&database, "SELECT COUNT(*) AS n FROM bulk")
            .await
            .expect("follow-up query after the comfortable INSERT should succeed");
        assert_eq!(after_comfortable.rows[0][0].as_deref(), Some("20000"));

        // ~85MB of SQL text, comfortably past the server's default 64MB
        // `max_allowed_packet` -- this must surface as a clean database
        // error, not hang or corrupt the connection.
        let oversized = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            provider.execute_query(&database, &insert_sql(3_500_000)),
        )
        .await
        .expect("oversized multi-row INSERT hung for >30s instead of erroring");
        assert!(
            oversized.is_err(),
            "an INSERT past max_allowed_packet should return a database error"
        );

        let after_oversized = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.execute_query(&database, "SELECT COUNT(*) AS n FROM bulk"),
        )
        .await
        .expect("follow-up query hung for >10s after the oversized INSERT error")
        .expect("follow-up query after the oversized INSERT's error should still succeed");
        assert_eq!(after_oversized.rows[0][0].as_deref(), Some("20000"));

        provider
            .execute_query("", &format!("DROP DATABASE `{database}`"))
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_databases() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let databases = provider
            .list_databases()
            .await
            .expect("Failed to list databases");
        assert!(!databases.is_empty(), "Expected at least one database");
        assert!(
            databases.iter().any(|db| db.name == "information_schema"),
            "information_schema should always be present"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_tables() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let tables = provider
            .list_tables("information_schema")
            .await
            .expect("Failed to list tables");
        assert!(!tables.is_empty(), "information_schema should have tables");
        assert!(
            tables.iter().any(|t| t.name == "TABLES"),
            "TABLES should exist in information_schema"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_describe_table() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let columns = provider
            .describe_table("information_schema", "TABLES")
            .await
            .expect("Failed to describe table");
        assert!(!columns.is_empty(), "TABLES should have columns");
        assert!(
            columns.iter().any(|c| c.name == "TABLE_NAME"),
            "TABLE_NAME column should exist"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_get_database_ddl() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let ddl = provider
            .get_database_ddl("information_schema")
            .await
            .expect("Failed to get database DDL");
        assert!(
            ddl.to_uppercase().contains("CREATE DATABASE"),
            "DDL should contain CREATE DATABASE, got: {ddl}"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_execute_select_query() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query(
                "information_schema",
                "SELECT 1 AS value, 'hello' AS greeting",
            )
            .await
            .expect("Failed to execute query");
        assert_eq!(result.columns, vec!["value", "greeting"]);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0][0].as_deref(), Some("1"));
        assert_eq!(result.rows[0][1].as_deref(), Some("hello"));
    }

    // Verifies the streaming decode bounds memory: an unbounded SELECT over a
    // very large table must stop at the hard row cap instead of pulling the
    // whole table. This is the regression guard for the "app freezes / OS
    // offers to kill it on a big query" report.
    #[tokio::test]
    #[ignore]
    async fn test_unbounded_select_is_bounded() {
        use crate::MAX_RESULT_ROWS;
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query("instruments", "SELECT * FROM company_owners")
            .await
            .expect("Failed to execute query");

        assert!(
            result.rows.len() <= MAX_RESULT_ROWS,
            "unbounded SELECT must stop at the hard row cap, got {} rows",
            result.rows.len()
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_users_populates_grants() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let users = provider.list_users().await.expect("Failed to list users");
        assert!(!users.is_empty(), "Expected at least one MySQL account");
        // A privileged test account should see grants for at least one user.
        assert!(
            users.iter().any(|user| !user.grants.is_empty()),
            "Expected SHOW GRANTS to populate grants for at least one account"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_execute_show_databases() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query("", "SHOW DATABASES")
            .await
            .expect("Failed to execute SHOW DATABASES");
        assert!(!result.columns.is_empty());
        assert!(!result.rows.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_execute_show_create_table() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let database = format!("zed_db_client_test_{}", Uuid::new_v4().simple());
        let table = "show_create_smoke";
        let quoted_database = format!("`{}`", database.replace('`', "``"));
        let quoted_table = format!("`{}`", table.replace('`', "``"));

        provider
            .execute_query("", &format!("CREATE DATABASE {quoted_database}"))
            .await
            .expect("Failed to create temporary database");

        let test_result = async {
            provider
                .execute_query(
                    &database,
                    &format!(
                        "CREATE TABLE {quoted_table} (
                            id INT NOT NULL PRIMARY KEY,
                            name VARCHAR(64) NULL
                        )"
                    ),
                )
                .await?;
            provider
                .execute_query(&database, &format!("SHOW CREATE TABLE {quoted_table}"))
                .await
        }
        .await;

        provider
            .execute_query("", &format!("DROP DATABASE {quoted_database}"))
            .await
            .expect("Failed to clean up temporary database");

        let result = test_result.expect("Failed to execute SHOW CREATE TABLE");
        assert!(result.columns.len() >= 2);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0][0].as_deref(), Some(table));
        assert!(
            result.rows[0].iter().flatten().any(|cell| {
                cell.contains("CREATE TABLE") && cell.contains(&format!("`{table}`"))
            }),
            "SHOW CREATE TABLE should return a DDL cell"
        );
    }

    // Regression test for the "this functionality requires a Tokio context"
    // panic: connecting from a non-Tokio executor (as GPUI does) must work
    // through RuntimeProvider. A plain #[test] with futures::executor::block_on
    // means there is no ambient Tokio runtime, mirroring the real call site.
    #[test]
    #[ignore]
    fn test_connect_from_non_tokio_executor() {
        let Some(config) = test_config_from_env() else {
            panic!("MYSQL_TEST_URL env var required for integration tests");
        };
        futures::executor::block_on(async move {
            let raw = crate::on_runtime(async move { MySqlProvider::connect(&config).await })
                .await
                .expect("connect via runtime");
            let provider = crate::RuntimeProvider::new(std::sync::Arc::new(raw));
            provider.ping().await.expect("ping via runtime");
            let result = provider
                .execute_query("", "SELECT 1 AS one")
                .await
                .expect("query via runtime");
            assert!(!result.columns.is_empty());
        });
    }

    // Regression test: `is_read_query` must recognize a CTE (`WITH ...
    // SELECT`) as a read query, matching db_client::is_read_only_query and
    // the Postgres provider's identical check — otherwise the query falls
    // into the non-streaming `.execute()` path and the grid silently shows
    // zero columns and zero rows even though the query succeeded.
    #[tokio::test]
    #[ignore]
    async fn test_with_cte_returns_rows() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query("", "WITH one AS (SELECT 1 AS n) SELECT n FROM one")
            .await
            .expect("Failed to execute query");

        assert_eq!(result.columns, vec!["n".to_string()]);
        assert_eq!(result.rows.len(), 1);
    }

    // Gates the "NULL decodes as 0" hypothesis from the grid UX audit for
    // MySQL specifically -- do not assume the fix SQLite needed applies here
    // without empirical proof, per that audit's own correction.
    #[tokio::test]
    #[ignore]
    async fn test_null_cells_decode_as_none() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let result = provider
            .execute_query(
                "",
                "SELECT CAST(NULL AS CHAR) AS text_col, CAST(NULL AS SIGNED) AS int_col",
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

    /// Runs `body` against a fresh scratch database, dropping the database
    /// afterward regardless of the outcome -- mirrors the cleanup pattern in
    /// `test_execute_show_create_table` so every CRUD test below gets its
    /// own isolated database without leaking one on failure.
    async fn with_scratch_database<'p, F, Fut, T>(provider: &'p MySqlProvider, body: F) -> T
    where
        F: FnOnce(&'p MySqlProvider, String) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let database = format!("zdbt_{}", Uuid::new_v4().simple());
        let quoted_database = format!("`{database}`");
        provider
            .execute_query("", &format!("CREATE DATABASE {quoted_database}"))
            .await
            .expect("Failed to create scratch database");

        let result = body(provider, database.clone()).await;

        provider
            .execute_query("", &format!("DROP DATABASE `{database}`"))
            .await
            .expect("Failed to clean up scratch database");

        result
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_alter_and_drop_table() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE widgets (id INT NOT NULL PRIMARY KEY, name VARCHAR(64) NOT NULL)",
                )
                .await
                .expect("Failed to create table");

            let columns_before = provider
                .describe_table(&database, "widgets")
                .await
                .expect("Failed to describe table");
            assert_eq!(columns_before.len(), 2);

            provider
                .execute_query(&database, "ALTER TABLE widgets ADD COLUMN weight INT NULL")
                .await
                .expect("Failed to alter table");

            let columns_after = provider
                .describe_table(&database, "widgets")
                .await
                .expect("Failed to describe table after ALTER");
            assert_eq!(columns_after.len(), 3);
            assert!(columns_after.iter().any(|c| c.name == "weight"));

            provider
                .drop_table(&database, "widgets")
                .await
                .expect("Failed to drop table");

            let tables = provider
                .list_tables(&database)
                .await
                .expect("Failed to list tables");
            assert!(
                !tables.iter().any(|t| t.name == "widgets"),
                "widgets must be gone after DROP TABLE"
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_and_drop_index() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE indexed_widgets (id INT NOT NULL PRIMARY KEY, sku VARCHAR(64) NOT NULL)",
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(
                    &database,
                    "CREATE UNIQUE INDEX sku_idx ON indexed_widgets (sku)",
                )
                .await
                .expect("Failed to create index");

            let indexes = provider
                .list_indexes(&database, "indexed_widgets")
                .await
                .expect("Failed to list indexes");
            let sku_index = indexes
                .iter()
                .find(|i| i.name == "sku_idx")
                .expect("sku_idx should be listed");
            assert!(sku_index.unique, "sku_idx was created as UNIQUE");
            assert_eq!(sku_index.columns, vec!["sku".to_string()]);

            provider
                .execute_query(&database, "DROP INDEX sku_idx ON indexed_widgets")
                .await
                .expect("Failed to drop index");

            let indexes_after = provider
                .list_indexes(&database, "indexed_widgets")
                .await
                .expect("Failed to list indexes after drop");
            assert!(!indexes_after.iter().any(|i| i.name == "sku_idx"));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_create_query_and_drop_a_view() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE items (id INT NOT NULL PRIMARY KEY, price INT NOT NULL)",
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(&database, "INSERT INTO items (id, price) VALUES (1, 150)")
                .await
                .expect("Failed to insert row");
            provider
                .execute_query(
                    &database,
                    "CREATE VIEW pricey_items AS SELECT * FROM items WHERE price > 100",
                )
                .await
                .expect("Failed to create view");

            let views = provider
                .list_views(&database)
                .await
                .expect("Failed to list views");
            assert!(views.iter().any(|v| v == "pricey_items"));

            let result = provider
                .execute_query(&database, "SELECT id, price FROM pricey_items")
                .await
                .expect("Failed to query the view");
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0][0].as_deref(), Some("1"));

            provider
                .execute_query(&database, "DROP VIEW pricey_items")
                .await
                .expect("Failed to drop view");
            let views_after = provider
                .list_views(&database)
                .await
                .expect("Failed to list views after drop");
            assert!(!views_after.iter().any(|v| v == "pricey_items"));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_insert_update_and_delete_row_lifecycle() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE accounts (id INT NOT NULL PRIMARY KEY, balance INT NOT NULL)",
                )
                .await
                .expect("Failed to create table");

            provider
                .execute_query(
                    &database,
                    "INSERT INTO accounts (id, balance) VALUES (1, 100)",
                )
                .await
                .expect("Failed to insert row");
            let after_insert = provider
                .execute_query(&database, "SELECT balance FROM accounts WHERE id = 1")
                .await
                .expect("Failed to select after insert");
            assert_eq!(after_insert.rows[0][0].as_deref(), Some("100"));

            provider
                .execute_query(&database, "UPDATE accounts SET balance = 250 WHERE id = 1")
                .await
                .expect("Failed to update row");
            let after_update = provider
                .execute_query(&database, "SELECT balance FROM accounts WHERE id = 1")
                .await
                .expect("Failed to select after update");
            assert_eq!(after_update.rows[0][0].as_deref(), Some("250"));

            provider
                .execute_query(&database, "DELETE FROM accounts WHERE id = 1")
                .await
                .expect("Failed to delete row");
            let after_delete = provider
                .execute_query(&database, "SELECT balance FROM accounts WHERE id = 1")
                .await
                .expect("Failed to select after delete");
            assert!(
                after_delete.rows.is_empty(),
                "row should be gone after DELETE"
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_upsert_via_on_duplicate_key_update() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE counters (name VARCHAR(64) NOT NULL PRIMARY KEY, hits INT NOT NULL)",
                )
                .await
                .expect("Failed to create table");

            let upsert_sql = "INSERT INTO counters (name, hits) VALUES ('clicks', 1) \
                 ON DUPLICATE KEY UPDATE hits = hits + 1";
            provider
                .execute_query(&database, upsert_sql)
                .await
                .expect("Failed first upsert (insert path)");
            provider
                .execute_query(&database, upsert_sql)
                .await
                .expect("Failed second upsert (update path)");

            let result = provider
                .execute_query(&database, "SELECT hits FROM counters WHERE name = 'clicks'")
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE authors (id INT NOT NULL PRIMARY KEY)",
                )
                .await
                .expect("Failed to create authors table");
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE posts (\
                         id INT NOT NULL PRIMARY KEY, \
                         author_id INT NOT NULL, \
                         CONSTRAINT fk_posts_author FOREIGN KEY (author_id) REFERENCES authors (id)\
                     )",
                )
                .await
                .expect("Failed to create posts table");

            let fks = provider
                .list_foreign_keys(&database, "posts")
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE products (\
                         id INT NOT NULL PRIMARY KEY, \
                         price INT NOT NULL, \
                         CONSTRAINT chk_price_positive CHECK (price > 0)\
                     )",
                )
                .await
                .expect("Failed to create products table");

            let checks = provider
                .list_check_constraints(&database, "products")
                .await
                .expect("Failed to list check constraints");
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "chk_price_positive");
            assert!(
                checks[0].expression.contains("price"),
                "expected the check expression to reference `price`, got {}",
                checks[0].expression
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_procedures_finds_a_created_procedure_and_function() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE PROCEDURE greet(IN who VARCHAR(64)) \
                     BEGIN SELECT CONCAT('Hello, ', who) AS greeting; END",
                )
                .await
                .expect("Failed to create procedure");
            provider
                .execute_query(
                    &database,
                    "CREATE FUNCTION double_it(n INT) RETURNS INT DETERMINISTIC \
                     BEGIN RETURN n * 2; END",
                )
                .await
                .expect("Failed to create function");

            let procedures = provider
                .list_procedures(&database)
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE audit_log (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, message VARCHAR(255))",
                )
                .await
                .expect("Failed to create audit_log table");
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE widgets (id INT NOT NULL PRIMARY KEY, name VARCHAR(64))",
                )
                .await
                .expect("Failed to create widgets table");
            provider
                .execute_query(
                    &database,
                    "CREATE TRIGGER widgets_after_insert AFTER INSERT ON widgets FOR EACH ROW \
                     INSERT INTO audit_log (message) VALUES ('widget inserted')",
                )
                .await
                .expect("Failed to create trigger");

            let triggers = provider
                .list_triggers(&database, "widgets")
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
    async fn test_list_events_finds_a_created_event() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE EVENT nightly_cleanup ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1",
                )
                .await
                .expect("Failed to create event");

            let events = provider
                .list_events(&database)
                .await
                .expect("Failed to list events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].name, "nightly_cleanup");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_list_users_finds_the_connected_root_user() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE crumbs (id INT NOT NULL PRIMARY KEY)",
                )
                .await
                .expect("Failed to create table");
            provider
                .execute_query(&database, "INSERT INTO crumbs (id) VALUES (1), (2), (3)")
                .await
                .expect("Failed to insert rows");

            provider
                .truncate_table(&database, "crumbs")
                .await
                .expect("Failed to truncate table");

            let tables = provider
                .list_tables(&database)
                .await
                .expect("Failed to list tables");
            assert!(
                tables.iter().any(|t| t.name == "crumbs"),
                "truncate must not drop the table itself"
            );
            let remaining = provider
                .execute_query(&database, "SELECT id FROM crumbs")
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
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        with_scratch_database(&provider, |provider, database| async move {
            provider
                .execute_query(
                    &database,
                    "CREATE TABLE old_name (id INT NOT NULL PRIMARY KEY)",
                )
                .await
                .expect("Failed to create table");

            provider
                .rename_table(&database, "old_name", "new_name")
                .await
                .expect("Failed to rename table");

            let tables = provider
                .list_tables(&database)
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

    /// Everything the reader does with a transaction, against a real server:
    /// open it, see staged work, roll it back and find it gone, then do the
    /// same and commit.
    ///
    /// The parts that only a real server can answer are the point. That
    /// `START TRANSACTION` is accepted at all -- it used to fail outright with
    /// 1295, because the statement went through the prepared-statement
    /// protocol, which does not carry it. That the statements after it land on
    /// the same connection, which is what makes the rollback able to undo
    /// them. And that the schema browser, which deliberately uses the pool,
    /// does not see the staged table -- if it did, the transaction would not
    /// be held anywhere in particular.
    #[tokio::test]
    #[ignore]
    async fn a_transaction_stages_work_that_a_rollback_undoes_and_a_commit_keeps() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let database = config
            .database
            .clone()
            .expect("MYSQL_TEST_URL must name a database");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        provider
            .execute_query(&database, "DROP TABLE IF EXISTS zed_transaction_probe")
            .await
            .expect("failed to clear the probe table");
        provider
            .execute_query(
                &database,
                "CREATE TABLE zed_transaction_probe (ticker VARCHAR(16)) ENGINE=InnoDB",
            )
            .await
            .expect("failed to create the probe table");

        async fn staged_rows(provider: &MySqlProvider, database: &str) -> usize {
            provider
                .execute_query(database, "SELECT ticker FROM zed_transaction_probe")
                .await
                .expect("failed to read the probe table")
                .rows
                .len()
        }

        // Rolled back.
        provider
            .execute_query(&database, "START TRANSACTION")
            .await
            .expect("START TRANSACTION must be accepted, not answered with 1295");
        assert!(
            provider.transaction_open_since().is_some(),
            "the transaction must be held after the reader opened it"
        );
        provider
            .execute_query(
                &database,
                "INSERT INTO zed_transaction_probe (ticker) VALUES ('AAPL')",
            )
            .await
            .expect("failed to insert inside the transaction");
        assert_eq!(
            staged_rows(&provider, &database).await,
            1,
            "the console must see its own staged row"
        );
        let listed = provider
            .list_tables(&database)
            .await
            .expect("failed to list tables");
        assert!(
            listed.iter().any(|t| t.name == "zed_transaction_probe"),
            "the table itself was committed before the transaction, so it is listed"
        );

        provider
            .execute_query(&database, "ROLLBACK")
            .await
            .expect("failed to roll back");
        assert_eq!(
            provider.transaction_open_since(),
            None,
            "a rollback must release the transaction"
        );
        assert_eq!(
            staged_rows(&provider, &database).await,
            0,
            "the staged row must be gone after the rollback"
        );

        // Committed.
        provider
            .execute_query(&database, "START TRANSACTION")
            .await
            .expect("failed to open the second transaction");
        provider
            .execute_query(
                &database,
                "INSERT INTO zed_transaction_probe (ticker) VALUES ('MSFT')",
            )
            .await
            .expect("failed to insert inside the second transaction");
        provider
            .execute_query(&database, "COMMIT")
            .await
            .expect("failed to commit");
        assert_eq!(
            provider.transaction_open_since(),
            None,
            "a commit must release the transaction"
        );
        assert_eq!(
            staged_rows(&provider, &database).await,
            1,
            "the committed row must still be there"
        );

        provider
            .execute_query(&database, "DROP TABLE zed_transaction_probe")
            .await
            .expect("failed to drop the probe table");
    }

    /// A savepoint rolled back to must not end the transaction.
    ///
    /// This is the case the statement text alone gets wrong: `ROLLBACK TO
    /// SAVEPOINT` reads like a rollback, and a reader of the text that treats
    /// it as one lets the connection go while the transaction is still live on
    /// it -- after which the reader's next statement is outside a transaction
    /// they can still see the badge for.
    #[tokio::test]
    #[ignore]
    async fn a_rollback_to_a_savepoint_keeps_the_transaction_open_on_a_real_server() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let database = config
            .database
            .clone()
            .expect("MYSQL_TEST_URL must name a database");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        provider
            .execute_query(&database, "DROP TABLE IF EXISTS zed_savepoint_probe")
            .await
            .expect("failed to clear the probe table");
        provider
            .execute_query(
                &database,
                "CREATE TABLE zed_savepoint_probe (ticker VARCHAR(16)) ENGINE=InnoDB",
            )
            .await
            .expect("failed to create the probe table");

        provider
            .execute_query(&database, "START TRANSACTION")
            .await
            .expect("failed to begin");
        provider
            .execute_query(
                &database,
                "INSERT INTO zed_savepoint_probe (ticker) VALUES ('KEPT')",
            )
            .await
            .expect("failed to insert the kept row");
        provider
            .execute_query(&database, "SAVEPOINT after_kept")
            .await
            .expect("SAVEPOINT must be accepted, not answered with 1295");
        provider
            .execute_query(
                &database,
                "INSERT INTO zed_savepoint_probe (ticker) VALUES ('UNDONE')",
            )
            .await
            .expect("failed to insert the row to be undone");
        provider
            .execute_query(&database, "ROLLBACK TO SAVEPOINT after_kept")
            .await
            .expect("failed to roll back to the savepoint");

        assert!(
            provider.transaction_open_since().is_some(),
            "rolling back to a savepoint must leave the transaction open"
        );
        let tickers: Vec<Option<String>> = provider
            .execute_query(&database, "SELECT ticker FROM zed_savepoint_probe")
            .await
            .expect("failed to read the probe table")
            .rows
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect();
        assert_eq!(
            tickers,
            vec![Some("KEPT".to_string())],
            "only the row after the savepoint is undone"
        );

        provider
            .execute_query(&database, "ROLLBACK")
            .await
            .expect("failed to roll back");
        provider
            .execute_query(&database, "DROP TABLE zed_savepoint_probe")
            .await
            .expect("failed to drop the probe table");
    }

    /// The guard that survives the editor being killed, proved against a real
    /// server: a transaction whose connection is told to give up after a
    /// second is gone a few seconds later, and its staged work with it.
    ///
    /// Nothing in the editor takes part. This is what protects everyone else's
    /// rows when the editor is not there to keep its own promises.
    #[tokio::test]
    #[ignore]
    async fn the_server_ends_a_transaction_the_editor_stopped_speaking_for() {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        let database = config
            .database
            .clone()
            .expect("MYSQL_TEST_URL must name a database");
        let provider = MySqlProvider::connect(&config)
            .await
            .expect("Failed to connect");

        provider
            .execute_query(&database, "DROP TABLE IF EXISTS zed_abandoned_probe")
            .await
            .expect("failed to clear the probe table");
        provider
            .execute_query(
                &database,
                "CREATE TABLE zed_abandoned_probe (ticker VARCHAR(16)) ENGINE=InnoDB",
            )
            .await
            .expect("failed to create the probe table");

        provider
            .begin_transaction(&database, Some(Duration::from_secs(1)))
            .await
            .expect("failed to begin");
        provider
            .execute_query(
                &database,
                "INSERT INTO zed_abandoned_probe (ticker) VALUES ('ABANDONED')",
            )
            .await
            .expect("failed to insert inside the transaction");

        tokio::time::sleep(Duration::from_secs(6)).await;

        // The statement is expected to fail: the server closed the connection
        // out from under it. What matters is what the row count says next.
        provider
            .execute_query(&database, "SELECT ticker FROM zed_abandoned_probe")
            .await
            .ok();
        provider.rollback_transaction().await.ok();

        let survivors = provider
            .execute_query(&database, "SELECT ticker FROM zed_abandoned_probe")
            .await
            .expect("failed to read the probe table after the server gave up")
            .rows
            .len();
        assert_eq!(
            survivors, 0,
            "the server must have rolled the abandoned transaction back"
        );

        provider
            .execute_query(&database, "DROP TABLE zed_abandoned_probe")
            .await
            .expect("failed to drop the probe table");
    }

    /// A table of a couple of thousand rows, and a query that joins it with
    /// itself three times. It runs for as long as anyone lets it, and, being a
    /// loop over rows, it notices a request to stop.
    async fn a_table_to_loop_over(provider: &MySqlProvider, table: &str) -> String {
        provider
            .execute_query("", &format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
        provider
            .execute_query("", &format!("CREATE TABLE {table} (n int) ENGINE=InnoDB"))
            .await
            .expect("create");
        provider
            .execute_query(
                "",
                &format!(
                    "INSERT INTO {table} SELECT ordinal_position FROM information_schema.columns LIMIT 2000"
                ),
            )
            .await
            .expect("fill");
        format!("SELECT SUM(a.n) FROM {table} a, {table} b, {table} c")
    }

    async fn connected() -> std::sync::Arc<MySqlProvider> {
        let config =
            test_config_from_env().expect("MYSQL_TEST_URL env var required for integration tests");
        std::sync::Arc::new(
            MySqlProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    fn run_in_the_background(
        provider: &std::sync::Arc<MySqlProvider>,
        sql: &str,
    ) -> tokio::task::JoinHandle<anyhow::Result<crate::schema::QueryResult>> {
        let provider = provider.clone();
        let sql = sql.to_string();
        tokio::spawn(async move { provider.execute_query("", &sql).await })
    }

    /// A statement that runs for a long time is stopped from outside, the
    /// server says so, and the connection it ran on is still good.
    #[tokio::test]
    #[ignore]
    async fn a_running_statement_is_stopped_and_the_session_survives() {
        let provider = connected().await;
        let long = a_table_to_loop_over(&provider, "zed_cancel_rows_one").await;
        let running = run_in_the_background(&provider, &long);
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
            .execute_query("", "SELECT 41 + 1")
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
        provider
            .execute_query("", "DROP TABLE zed_cancel_rows_one")
            .await
            .expect("drop");
    }

    /// The transaction the statement ran in is rolled back once the statement
    /// is stopped, and what it staged before is gone with it.
    #[tokio::test]
    #[ignore]
    async fn a_transaction_is_rolled_back_when_its_running_statement_is_stopped() {
        let provider = connected().await;
        provider
            .execute_query("", "DROP TABLE IF EXISTS zed_cancel_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "CREATE TABLE zed_cancel_probe (a int) ENGINE=InnoDB")
            .await
            .expect("create");

        let long = a_table_to_loop_over(&provider, "zed_cancel_rows_two").await;
        provider
            .begin_transaction("", None)
            .await
            .expect("the transaction opens");
        provider
            .execute_query("", "INSERT INTO zed_cancel_probe VALUES (1)")
            .await
            .expect("staged");
        let running = run_in_the_background(
            &provider,
            &format!("INSERT INTO zed_cancel_probe SELECT COUNT(*) FROM ({long}) x"),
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
            .execute_query("", "SELECT COUNT(*) FROM zed_cancel_probe")
            .await
            .expect("count");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("", "DROP TABLE zed_cancel_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "DROP TABLE zed_cancel_rows_two")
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
            .execute_query("", "DROP TABLE IF EXISTS zed_cancel_queue_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "CREATE TABLE zed_cancel_queue_probe (a int)")
            .await
            .expect("create");

        let long = a_table_to_loop_over(&provider, "zed_cancel_rows_three").await;
        let running = run_in_the_background(&provider, &long);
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
            .execute_query("", "SELECT COUNT(*) FROM zed_cancel_queue_probe")
            .await
            .expect("count");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("", "DROP TABLE zed_cancel_queue_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "DROP TABLE zed_cancel_rows_three")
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
            .execute_query("", "DROP TABLE IF EXISTS zed_cancel_session_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "CREATE TABLE zed_cancel_session_probe (a bigint)")
            .await
            .expect("create");

        let long = a_table_to_loop_over(&provider, "zed_cancel_rows_four").await;
        let running = run_in_the_background(
            &provider,
            &format!("INSERT INTO zed_cancel_session_probe SELECT COUNT(*) FROM ({long}) x"),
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
            .execute_query("", "SELECT COUNT(*) FROM zed_cancel_session_probe")
            .await
            .expect("the provider reconnects for the next statement");
        assert_eq!(rows.rows, vec![vec![Some("0".to_string())]]);
        provider
            .execute_query("", "DROP TABLE zed_cancel_session_probe")
            .await
            .expect("drop");
        provider
            .execute_query("", "DROP TABLE zed_cancel_rows_four")
            .await
            .expect("drop");
    }
}
