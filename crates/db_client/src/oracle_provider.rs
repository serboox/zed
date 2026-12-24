use std::cell::Cell;
use std::collections::HashMap;
use std::io::{ErrorKind as IoErrorKind, Read as _};
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::future::{Either, select};
use oracledb::{
    DB_TYPE_BFILE, DB_TYPE_BINARY_DOUBLE, DB_TYPE_BINARY_FLOAT, DB_TYPE_BINARY_INTEGER,
    DB_TYPE_BLOB, DB_TYPE_BOOLEAN, DB_TYPE_CLOB, DB_TYPE_CURSOR, DB_TYPE_DATE, DB_TYPE_INTERVAL_DS,
    DB_TYPE_INTERVAL_YM, DB_TYPE_JSON, DB_TYPE_LONG_RAW, DB_TYPE_NCLOB, DB_TYPE_NUMBER,
    DB_TYPE_OBJECT, DB_TYPE_RAW, DB_TYPE_TIMESTAMP, DB_TYPE_TIMESTAMP_LTZ, DB_TYPE_TIMESTAMP_TZ,
    DB_TYPE_VARCHAR, DB_TYPE_VECTOR, ErrorKind, JsonValue, Lob, OracleIntervalDS, OracleIntervalYM,
    OracleNumber, OracleTimestamp, Row, ToDbValue, Vector, VectorData,
};
use smol::channel::{Receiver, Sender};
use smol::lock::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

use crate::connection::{ConnectionConfig, SslMode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    StatementCancelled, StatementTracker, tag_comment,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{Language, check_console_statement};
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, IndexInfo, ProcedureInfo, ProcedureKind,
    QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
};
use crate::sql_script::{self, Code, CodeKind, ScriptDialect};
use crate::{MAX_RESULT_ROWS, QUERY_TIMEOUT};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// The driver interrupts a call that has been silent for this long, which also
/// bounds the life of a thread whose session was given up.
const CATALOGUE_CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// How long an unused console connection is trusted before it is asked whether
/// it is still there.
const TRUSTED_WHILE_IDLE: Duration = Duration::from_secs(30);

/// How long a statement that is only sending rows gets to notice it was stopped,
/// where the server could not be asked to stop it.
const TIME_TO_STOP_READING: Duration = Duration::from_secs(1);

/// Rows are handed over in batches, and the reading waits when this many batches
/// are not taken yet.
const ROWS_IN_A_BATCH: usize = 100;
const BATCHES_IN_FLIGHT: usize = 4;

const ROWS_IN_A_ROUND_TRIP: u32 = 200;

/// What a grid shows of a large object: characters of a CLOB, bytes of a BLOB.
const LARGE_OBJECT_PREVIEW: usize = 256 * 1024;

/// Sources of a schema are read with its list of routines up to this many lines.
/// A schema of a packaged application has millions.
const MOST_SOURCE_LINES: i64 = 20_000;

/// The interface sends dates as text, and the server reads text by the format of
/// the session, which is otherwise the one of its installation.
const CONSOLE_SESSION_SETTINGS: &str = "ALTER SESSION SET \
    NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' \
    NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF' \
    NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF TZH:TZM' \
    NLS_NUMERIC_CHARACTERS = '. '";

const AMBIGUOUS_COLUMN: usize = 918;
const NO_SUCH_TABLE: usize = 942;
const CANCELLED: usize = 1013;
const MISSING_RIGHT: usize = 1031;
const NO_SUCH_USER: usize = 1435;
const NO_SUCH_SESSION: &[usize] = &[26, 30];
const MARKED_FOR_KILL: usize = 31;
const ANOTHER_STATEMENT_RUNS: &[usize] = &[13, 56];

/// `ALTER SYSTEM CANCEL SQL` came with this release.
const FIRST_RELEASE_THAT_CANCELS: usize = 18;

/// What the interface looks for to leave a column out of a generated `INSERT`.
const EXTRA_IDENTITY: &str = "auto_increment";
const EXTRA_GENERATED: &str = "GENERATED ALWAYS";

type Cells = Vec<Option<String>>;

pub struct OracleProvider {
    settings: Settings,
    /// Schema browsing has a connection of its own, so it neither waits for the
    /// console's statement nor joins its transaction.
    catalogue: AsyncMutex<Option<Session>>,
    console: AsyncMutex<Option<Session>>,
    statements: StatementTracker,
    interruptible: InterruptibleStatement,
    /// Outside the async mutex, which a running statement holds for as long as
    /// it takes: whoever shows the transaction's age must not wait for it.
    transaction_opened_at: Mutex<Option<Instant>>,
}

#[derive(Clone)]
struct Settings {
    config: ConnectionConfig,
    password: String,
}

/// An error the server reported, without the driver's wrapping.
#[derive(Debug)]
struct ServerError {
    code: usize,
    message: String,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

fn server_code(error: &anyhow::Error) -> Option<usize> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ServerError>())
        .map(|error| error.code)
}

/// Gives the caller a lost connection as an I/O error: `is_transport_error`
/// recognises a dead connection by the type.
fn driver_error(error: oracledb::Error) -> anyhow::Error {
    match error.kind() {
        ErrorKind::DbError(reported) => ServerError {
            code: reported.code(),
            message: reported.message().trim_end().to_string(),
        }
        .into(),
        ErrorKind::DeadConnection | ErrorKind::NotConnected | ErrorKind::UnableToRecover => {
            std::io::Error::new(IoErrorKind::ConnectionReset, error.to_string()).into()
        }
        ErrorKind::NotImplemented(feature) if feature.contains("Native Network Encryption") => {
            anyhow::anyhow!(
                "The server demands Oracle's Native Network Encryption, which this client does \
                 not have. Connect over TLS instead, or ask for SQLNET.ENCRYPTION_SERVER to be \
                 ACCEPTED or REQUESTED on the server"
            )
        }
        ErrorKind::UnsupportedDbType(kind) if kind.name() == "DB_TYPE_XMLTYPE" => {
            anyhow::anyhow!(
                "The driver cannot read a column of XMLTYPE. Select it as text: \
                 XMLSERIALIZE(CONTENT column_name AS CLOB)"
            )
        }
        ErrorKind::TlsOperation => anyhow::Error::new(error).context(
            "The TLS connection to Oracle failed. The driver always checks the certificate and \
             the host name of the server: name the certificate of its authority where it is not \
             a public one",
        ),
        _ => anyhow::Error::new(error),
    }
}

/// Whether the session can take another call after `error`. An answer that could
/// not be read may have left part of itself on the way.
fn leaves_the_session_usable(error: &oracledb::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::DbError(_)
            | ErrorKind::CallTimeoutExceeded
            | ErrorKind::EmptyStatement
            | ErrorKind::InvalidBindName(_)
            | ErrorKind::InvalidColumnIndex(_)
            | ErrorKind::MissingBindValue(_)
            | ErrorKind::NoDataFound
            | ErrorKind::ParseError(_, _)
            | ErrorKind::UnsupportedConversion(_, _)
            | ErrorKind::ValueWasNull
            | ErrorKind::WrongNumPositionalBinds(_, _)
    )
}

fn connection_is_gone() -> anyhow::Error {
    std::io::Error::new(
        IoErrorKind::ConnectionReset,
        "the connection to Oracle is closed",
    )
    .into()
}

struct Outcome<T> {
    result: Result<T>,
    is_usable: bool,
}

/// Where the server knows a session by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionAddress {
    session_id: usize,
    serial_number: usize,
    instance: usize,
}

impl SessionAddress {
    fn cancel_statement(self, sql_id: Option<&str>) -> String {
        let sql_id = sql_id
            .filter(|sql_id| sql_id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .map(|sql_id| format!(", {sql_id}"))
            .unwrap_or_default();
        format!(
            "ALTER SYSTEM CANCEL SQL '{}, {}, @{}{sql_id}'",
            self.session_id, self.serial_number, self.instance
        )
    }

    fn kill_statement(self) -> String {
        format!(
            "ALTER SYSTEM KILL SESSION '{},{},@{}' IMMEDIATE",
            self.session_id, self.serial_number, self.instance
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Console,
    Catalogue,
    /// Opened to stop something, and closed at once.
    Control,
}

type Job = Box<dyn FnOnce(&mut Worker) + Send>;

/// One connection, on a thread of its own: the driver blocks.
///
/// Dropping it never blocks. The thread closes the connection as soon as the call
/// it is in returns.
struct Session {
    jobs: std::sync::mpsc::Sender<Job>,
    given_up: Arc<AtomicBool>,
    address: SessionAddress,
    last_used: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.given_up.store(true, Ordering::SeqCst);
    }
}

struct Worker {
    connection: oracledb::Connection,
    /// The schema the session was switched to, where that is known.
    current_schema: Option<String>,
    /// The service or the SID the connection was made to.
    service: String,
    given_up: Arc<AtomicBool>,
    /// Cleared by the first error after which the driver and the server no longer
    /// agree on what comes next.
    is_usable: Cell<bool>,
}

impl Session {
    async fn open(settings: Settings, purpose: Purpose) -> Result<Self> {
        let (jobs, incoming) = std::sync::mpsc::channel::<Job>();
        let (ready, opened) = smol::channel::bounded(1);
        let given_up = Arc::new(AtomicBool::new(false));
        std::thread::Builder::new()
            .name("oracle-session".to_string())
            .spawn({
                let given_up = given_up.clone();
                move || serve(&settings, purpose, given_up, &incoming, &ready)
            })
            .context("Failed to start a thread for the connection to Oracle")?;
        let address = tokio::time::timeout(CONNECT_TIMEOUT, opened.recv())
            .await
            .context("Timed out connecting to Oracle")?
            .map_err(|_| connection_is_gone())?
            .context("Failed to connect to Oracle")?;
        Ok(Self {
            jobs,
            given_up,
            address,
            last_used: Instant::now(),
        })
    }

    async fn run<T, W>(&self, work: W) -> Result<T>
    where
        T: Send + 'static,
        W: FnOnce(&mut Worker) -> T + Send + 'static,
    {
        let (answer, answered) = smol::channel::bounded(1);
        let job: Job = Box::new(move |worker: &mut Worker| {
            if answer.try_send(work(worker)).is_err() {
                log::debug!("nobody waited for an answer of Oracle");
            }
        });
        self.jobs.send(job).map_err(|_| connection_is_gone())?;
        answered.recv().await.map_err(|_| connection_is_gone())
    }

    async fn fetch(&self, sql: String, parameters: Vec<String>) -> Result<Outcome<Vec<Cells>>> {
        self.run(move |worker| worker.outcome(worker.fetch(&sql, &parameters)))
            .await
    }

    async fn execute(&self, sql: String) -> Result<Outcome<()>> {
        self.run(move |worker| worker.outcome(worker.execute(&sql).map(|_| ())))
            .await
    }
}

fn serve(
    settings: &Settings,
    purpose: Purpose,
    given_up: Arc<AtomicBool>,
    incoming: &std::sync::mpsc::Receiver<Job>,
    ready: &Sender<Result<SessionAddress>>,
) {
    let (mut worker, address) = match Worker::connect(settings, purpose, given_up) {
        Ok(opened) => opened,
        Err(error) => {
            if let Err(unsent) = ready.try_send(Err(error)) {
                log::debug!("nobody waited for a connection to Oracle: {unsent}");
            }
            return;
        }
    };
    if ready.try_send(Ok(address)).is_err() {
        return;
    }
    while let Ok(job) = incoming.recv() {
        if worker.given_up.load(Ordering::SeqCst) {
            break;
        }
        job(&mut worker);
    }
}

/// How a user signs in: `SYS` may only do so with one of these after its name.
const ADMINISTRATOR_SUFFIXES: &[(&str, u8)] = &[
    (" AS SYSDBA", oracledb::AUTH_MODE_SYSDBA),
    (" AS SYSOPER", oracledb::AUTH_MODE_SYSOPER),
];

fn user_and_mode(username: &str) -> (&str, u8) {
    let username = username.trim();
    ADMINISTRATOR_SUFFIXES
        .iter()
        .find_map(|(suffix, mode)| {
            let split = username.len().checked_sub(suffix.len())?;
            let end = username.get(split..)?;
            end.eq_ignore_ascii_case(suffix)
                .then(|| (username[..split].trim_end(), *mode))
        })
        .unwrap_or((username, oracledb::AUTH_MODE_DEFAULT))
}

/// The driver takes a host name for a TLS connection on trust and panics on one
/// that cannot be in a certificate.
fn check_host(host: &str) -> Result<()> {
    let is_a_name = !host.is_empty()
        && host.len() <= 253
        && host.trim_end_matches('.').split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        });
    anyhow::ensure!(
        is_a_name || host.parse::<std::net::IpAddr>().is_ok(),
        "`{host}` is not a host name or an address"
    );
    Ok(())
}

/// The service, or the SID where the name starts with a colon.
fn connect_descriptor(config: &ConnectionConfig) -> Result<String> {
    let host = config
        .host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    check_host(host)?;
    let database = config.database.as_deref().unwrap_or_default().trim();
    let (key, name) = match database.strip_prefix(':') {
        Some(sid) => ("SID", sid.trim()),
        None => ("SERVICE_NAME", database),
    };
    anyhow::ensure!(
        !name.is_empty(),
        "Name the service of the Oracle database to connect to, for example FREEPDB1, or its SID \
         after a colon, as in :ORCL"
    );
    anyhow::ensure!(
        !name.contains(|character: char| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '(' | ')' | '=' | '"' | '\'' | '\\')
        }),
        "`{name}` is not a name of a service or a SID"
    );
    let protocol = match config.ssl_mode {
        SslMode::Disabled => "tcp",
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => "tcps",
    };
    Ok(format!(
        "(DESCRIPTION=(ADDRESS=(PROTOCOL={protocol})(HOST={host})(PORT={}))\
         (CONNECT_DATA=({key}={name})))",
        config.port
    ))
}

/// The driver reads certificates from one file with a fixed name in a directory.
/// The client's own certificate has to come first in it.
fn write_wallet(config: &ConnectionConfig, directory: &Path) -> Result<bool> {
    let mut wallet = String::new();
    for path in [
        &config.ssl_client_cert_path,
        &config.ssl_client_key_path,
        &config.ssl_ca_path,
    ]
    .into_iter()
    .flatten()
    .filter(|path| !path.is_empty())
    {
        let part =
            std::fs::read_to_string(path).with_context(|| format!("Failed to read {path}"))?;
        wallet.push_str(part.trim_end());
        wallet.push('\n');
    }
    if wallet.is_empty() {
        return Ok(false);
    }
    std::fs::write(directory.join("ewallet.pem"), wallet)
        .context("Failed to prepare the certificates for the connection to Oracle")?;
    Ok(true)
}

impl Worker {
    fn connect(
        settings: &Settings,
        purpose: Purpose,
        given_up: Arc<AtomicBool>,
    ) -> Result<(Self, SessionAddress)> {
        let config = &settings.config;
        let (user, mode) = user_and_mode(&config.username);
        let mut driver = oracledb::Config::default()
            .set_credentials(user, &settings.password)
            .set_auth_mode(mode)
            .set_transport_connect_timeout(Some(SOCKET_CONNECT_TIMEOUT))
            .set_connect_string(&connect_descriptor(config)?)
            .and_then(|driver| driver.set_program(crate::DEFAULT_APPLICATION_NAME))
            .map_err(driver_error)?;
        // Holds a private key, so it goes away with this function.
        let wallet = tempfile::tempdir()
            .context("Failed to prepare the certificates for the connection to Oracle")?;
        if config.ssl_mode != SslMode::Disabled && write_wallet(config, wallet.path())? {
            driver = driver.set_wallet_location(wallet.path().to_string_lossy());
        }
        let connection = oracledb::connect(driver).map_err(driver_error)?;

        let address = SessionAddress {
            session_id: connection.session_id().map_err(driver_error)?,
            serial_number: connection.serial_num().map_err(driver_error)?,
            instance: connection.instance_id().map_err(driver_error)?,
        };
        let timeout = match purpose {
            Purpose::Console => QUERY_TIMEOUT,
            Purpose::Catalogue => CATALOGUE_CALL_TIMEOUT,
            Purpose::Control => CONTROL_TIMEOUT,
        };
        connection
            .set_call_timeout(Some(timeout))
            .map_err(driver_error)?;
        let worker = Self {
            connection,
            current_schema: None,
            service: config
                .database
                .as_deref()
                .unwrap_or_default()
                .trim_start_matches(':')
                .trim()
                .to_string(),
            given_up,
            is_usable: Cell::new(true),
        };
        if purpose == Purpose::Console {
            worker
                .execute(CONSOLE_SESSION_SETTINGS)
                .context("Failed to set up the session")?;
            if let Err(error) = worker.execute("BEGIN DBMS_OUTPUT.ENABLE(NULL); END;") {
                log::info!("the output of blocks will not be shown: {error:#}");
            }
        }
        Ok((worker, address))
    }

    fn outcome<T>(&self, result: Result<T>) -> Outcome<T> {
        Outcome {
            result,
            is_usable: self.is_usable.get(),
        }
    }

    fn checked<T>(&self, answer: Result<T, oracledb::Error>) -> Result<T> {
        answer.map_err(|error| {
            if !leaves_the_session_usable(&error) {
                self.is_usable.set(false);
            }
            driver_error(error)
        })
    }

    fn commit(&self) -> Result<()> {
        self.checked(self.connection.commit())
    }

    fn rollback(&self) -> Result<()> {
        self.checked(self.connection.rollback())
    }

    fn execute(&self, sql: &str) -> Result<u64> {
        let run = || -> Result<u64, oracledb::Error> {
            let mut statement = self
                .connection
                .statement(sql)?
                .exclude_from_cache()
                .build()?;
            Ok(statement.execute(&[])?.rows_affected())
        };
        self.checked(run())
    }

    fn fetch(&self, sql: &str, parameters: &[String]) -> Result<Vec<Cells>> {
        self.checked(self.read_cells(sql, parameters))
    }

    /// Reads text and numbers of the catalogue.
    fn read_cells(&self, sql: &str, parameters: &[String]) -> Result<Vec<Cells>, oracledb::Error> {
        let bound: Vec<&dyn ToDbValue> = parameters
            .iter()
            .map(|parameter| parameter as &dyn ToDbValue)
            .collect();
        let cursor = self
            .connection
            .statement(sql)?
            .prefetch_rows(ROWS_IN_A_ROUND_TRIP)
            .fetch_array_size(ROWS_IN_A_ROUND_TRIP)
            .build()?
            .query(&bound)?;
        let mut rows = Vec::new();
        for row in cursor {
            let row = row?;
            let mut cells = Vec::with_capacity(row.columns().len());
            for index in 0..row.columns().len() {
                let cell: Option<String> = row.get(index)?;
                cells.push(cell);
            }
            rows.push(cells);
        }
        Ok(rows)
    }

    /// Names without a schema are looked up in `schema` from here on.
    fn switch_schema(&mut self, schema: &str) -> Result<()> {
        if schema.is_empty() || self.current_schema.as_deref() == Some(schema) {
            return Ok(());
        }
        let switch = format!("ALTER SESSION SET CURRENT_SCHEMA = {}", quoted(schema));
        match self.execute(&switch) {
            Ok(_) => {
                self.current_schema = Some(schema.to_string());
                Ok(())
            }
            // The connection's own `database` is a service, not a schema.
            Err(error)
                if server_code(&error) == Some(NO_SUCH_USER)
                    && schema
                        .trim_start_matches(':')
                        .eq_ignore_ascii_case(&self.service) =>
            {
                Ok(())
            }
            Err(error) => Err(error).with_context(|| format!("Failed to switch to {schema}")),
        }
    }

    fn run_statement(&mut self, request: &Request, events: &Sender<Event>) -> Outcome<u64> {
        let result = match self.try_statement(request, events) {
            Ok(rows_affected) => match request.after {
                After::Commit => self
                    .commit()
                    .context("The statement ran, and its work could not be committed"),
                After::RollBack => self.rollback(),
                After::Nothing => Ok(()),
            }
            .map(|()| rows_affected),
            Err(error) => {
                if self.is_usable.get()
                    && request.after != After::Nothing
                    && let Err(rollback) = self.rollback()
                {
                    log::warn!("rolling back a failed statement: {rollback:#}");
                }
                Err(error)
            }
        };
        if request.may_switch_the_schema {
            self.current_schema = None;
        }
        self.outcome(result)
    }

    fn try_statement(&mut self, request: &Request, events: &Sender<Event>) -> Result<u64> {
        self.switch_schema(&request.schema)?;
        if request.reads_only {
            self.execute("SET TRANSACTION READ ONLY")
                .context("Failed to open a read-only transaction")?;
        }
        match &request.kind {
            StatementKind::Query => self.run_query(request, events),
            StatementKind::Explain(statement) => self.explain(request, statement, events),
            StatementKind::Block => {
                self.execute(&request.text)?;
                self.send_output(events);
                Ok(0)
            }
            StatementKind::CreateRoutine(routine) => {
                self.execute(&request.text)?;
                self.check_it_compiles(routine)?;
                Ok(0)
            }
            StatementKind::Definition
            | StatementKind::EndOfTransaction
            | StatementKind::SessionSetting
            | StatementKind::Other => self.execute(&request.text),
        }
    }

    fn run_query(&self, request: &Request, events: &Sender<Event>) -> Result<u64> {
        let answer = self.send_rows(&request.text, 0, request.row_limit, request, events);
        // A page is cut by numbering the rows of an inline view, where two columns
        // must not have one name. The page is then cut here.
        if let Err(error) = &answer
            && server_code(error) == Some(AMBIGUOUS_COLUMN)
            && let Some(page) = split_page(&request.text)
        {
            let limit = request
                .row_limit
                .map_or(page.limit, |limit| limit.min(page.limit));
            return self.send_rows(page.query, page.offset, Some(limit), request, events);
        }
        answer
    }

    fn open_cursor(&self, sql: &str) -> Result<oracledb::Cursor, oracledb::Error> {
        self.connection
            .statement(sql)?
            .exclude_from_cache()
            .fetch_lobs()
            .prefetch_rows(ROWS_IN_A_ROUND_TRIP)
            .fetch_array_size(ROWS_IN_A_ROUND_TRIP)
            .build()?
            .query(&[])
    }

    fn send_rows(
        &self,
        sql: &str,
        skip: usize,
        limit: Option<usize>,
        request: &Request,
        events: &Sender<Event>,
    ) -> Result<u64> {
        let cursor = self.checked(self.open_cursor(sql))?;
        let columns = cursor
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect();
        if events.send_blocking(Event::Columns(columns)).is_err() {
            return Ok(0);
        }
        let mut row_count = 0;
        let mut batch = Vec::new();
        for (index, row) in cursor.enumerate() {
            let mut row = self.checked(row)?;
            if self.given_up.load(Ordering::SeqCst) || request.stop.load(Ordering::SeqCst) {
                return Err(StatementCancelled.into());
            }
            if index < skip {
                continue;
            }
            batch.push(self.checked(cells_of(&mut row, request.large_object_limit))?);
            row_count += 1;
            if batch.len() == ROWS_IN_A_BATCH
                && events
                    .send_blocking(Event::Rows(std::mem::take(&mut batch)))
                    .is_err()
            {
                return Ok(row_count as u64);
            }
            if limit.is_some_and(|limit| row_count >= limit) {
                break;
            }
        }
        if !batch.is_empty() && events.send_blocking(Event::Rows(batch)).is_err() {
            log::debug!("nobody waited for the last rows");
        }
        Ok(row_count as u64)
    }

    /// Asks for the plan of `statement`, which goes through a table: the rows put
    /// there are taken back, whatever transaction this is in.
    fn explain(&self, request: &Request, statement: &str, events: &Sender<Event>) -> Result<u64> {
        const SAVEPOINT: &str = "zed_explain";
        self.execute(&format!("SAVEPOINT {SAVEPOINT}"))?;
        let plan = self.read_plan(&request.plan_name, statement);
        let undone = self.execute(&format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"));
        let lines = plan?;
        undone.context("Failed to clean up after the plan was read")?;
        send_table(events, &["PLAN_TABLE_OUTPUT"], lines);
        Ok(0)
    }

    fn read_plan(&self, name: &str, statement: &str) -> Result<Vec<Cells>> {
        self.execute(&format!(
            "EXPLAIN PLAN SET STATEMENT_ID = '{name}' FOR {statement}"
        ))?;
        self.fetch(
            "-- name: ReadPlan :many
             SELECT plan_table_output FROM TABLE(DBMS_XPLAN.DISPLAY(NULL, :1, 'TYPICAL'))",
            &[name.to_string()],
        )
    }

    /// Sends what a block printed. One call brings as many lines as fit in the
    /// driver's string, and the first that does not fit comes apart from them. The
    /// end of a line longer than that string is lost.
    fn send_output(&self, events: &Sender<Event>) {
        let mut lines: Vec<Cells> = Vec::new();
        while lines.len() < MAX_RESULT_ROWS {
            let (overflow, gathered, is_over) = match self.checked(self.take_lines()) {
                Ok(taken) => taken,
                Err(error) => {
                    log::warn!("reading what a block printed: {error:#}");
                    break;
                }
            };
            if let Some(gathered) = gathered {
                let gathered = gathered.strip_suffix('\n').unwrap_or(&gathered);
                let gathered = gathered.split('\n');
                lines.extend(gathered.map(|line| vec![Some(line.to_string())]));
            }
            lines.extend(overflow.map(|line| vec![Some(line)]));
            if is_over != Some(0) {
                break;
            }
        }
        if lines.len() >= MAX_RESULT_ROWS {
            lines.truncate(MAX_RESULT_ROWS);
            // What is not taken would come out with the next block.
            if let Err(error) =
                self.execute("BEGIN DBMS_OUTPUT.DISABLE; DBMS_OUTPUT.ENABLE(NULL); END;")
            {
                log::warn!("throwing away the rest of what a block printed: {error:#}");
            }
        }
        if !lines.is_empty() {
            send_table(events, &["DBMS_OUTPUT"], lines);
        }
    }

    fn take_lines(&self) -> Result<(Option<String>, Option<String>, Option<i64>), oracledb::Error> {
        const TAKE_LINES: &str = "DECLARE
            line_text VARCHAR2(32767);
            line_status INTEGER;
            gathered VARCHAR2(32767);
        BEGIN
            :overflow := NULL;
            LOOP
                DBMS_OUTPUT.GET_LINE(line_text, line_status);
                EXIT WHEN line_status <> 0;
                IF NVL(LENGTHB(gathered), 0) + NVL(LENGTHB(line_text), 0) >= 4000 THEN
                    :overflow := SUBSTRB(line_text, 1, 4000);
                    EXIT;
                END IF;
                gathered := gathered || line_text || CHR(10);
            END LOOP;
            :gathered := gathered;
            :is_over := line_status;
        END;";
        let mut statement = self.connection.statement(TAKE_LINES)?.build()?;
        let mut answer = statement.execute_named(&[
            ("overflow", &DB_TYPE_VARCHAR),
            ("gathered", &DB_TYPE_VARCHAR),
            ("is_over", &DB_TYPE_NUMBER),
        ])?;
        let row = answer.out_bind_data();
        Ok((
            row.get("overflow")?,
            row.get("gathered")?,
            row.get("is_over")?,
        ))
    }

    /// The server stores a routine that does not compile and calls that a success.
    fn check_it_compiles(&self, routine: &Routine) -> Result<()> {
        let (owner, mut parameters) = match &routine.owner {
            Some(owner) => (":1", vec![owner.clone()]),
            None => ("SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')", Vec::new()),
        };
        let first = parameters.len() + 1;
        parameters.extend([routine.name.clone(), routine.kind.clone()]);
        let sql = format!(
            "-- name: ListCompilationErrors :many
             SELECT line, position, text
             FROM all_errors
             WHERE owner = {owner} AND name = :{first} AND type = :{}
               AND attribute = 'ERROR'
             ORDER BY sequence",
            first + 1
        );
        let errors = self.fetch(&sql, &parameters)?;
        if errors.is_empty() {
            return Ok(());
        }
        let list: Vec<String> = errors
            .iter()
            .map(|row| {
                format!(
                    "{}:{} {}",
                    text_at(row, 0),
                    text_at(row, 1),
                    text_at(row, 2).trim_end()
                )
            })
            .collect();
        anyhow::bail!(
            "{} {} was created, but it does not compile:\n{}",
            routine.kind,
            routine.name,
            list.join("\n")
        )
    }
}

fn send_table(events: &Sender<Event>, columns: &[&str], rows: Vec<Cells>) {
    let columns = columns.iter().map(|column| column.to_string()).collect();
    if events.send_blocking(Event::Columns(columns)).is_err()
        || events.send_blocking(Event::Rows(rows)).is_err()
    {
        log::debug!("nobody waited for the answer of a statement");
    }
}

enum Event {
    Columns(Vec<String>),
    Rows(Vec<Cells>),
}

/// What is done with the transaction once the statement is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Commit,
    RollBack,
    Nothing,
}

/// One statement on its way to the thread of a session.
struct Request {
    schema: String,
    text: String,
    kind: StatementKind,
    after: After,
    reads_only: bool,
    row_limit: Option<usize>,
    large_object_limit: Option<usize>,
    may_switch_the_schema: bool,
    /// Tells the rows of this plan from others in the table of plans.
    plan_name: String,
    /// Looked at between two rows.
    stop: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Routine {
    kind: String,
    owner: Option<String>,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatementKind {
    Query,
    Explain(String),
    /// An anonymous block or a `CALL`.
    Block,
    CreateRoutine(Routine),
    /// Commits whatever is open before it and after it.
    Definition,
    /// `COMMIT` or `ROLLBACK`, but not to a savepoint.
    EndOfTransaction,
    /// `ALTER SESSION` and `ALTER SYSTEM`, which commit nothing.
    SessionSetting,
    Other,
}

const DEFINITION_STARTERS: &[&str] = &[
    "ALTER",
    "ANALYZE",
    "ASSOCIATE",
    "AUDIT",
    "COMMENT",
    "CREATE",
    "DISASSOCIATE",
    "DROP",
    "FLASHBACK",
    "GRANT",
    "NOAUDIT",
    "PURGE",
    "RENAME",
    "REVOKE",
    "TRUNCATE",
];

impl StatementKind {
    fn of(sql: &str) -> Self {
        let reading = sql_script::read(sql, ScriptDialect::Oracle);
        let code: Vec<&Code<'_>> = reading
            .code
            .iter()
            .skip_while(|code| code.is_symbol('('))
            .collect();
        let Some(first) = code.first() else {
            return Self::Other;
        };
        let second = code.get(1);
        let second_is = |words: &[&str]| second.is_some_and(|code| code.is_any(words));
        if first.is_any(&["SELECT", "WITH"]) {
            Self::Query
        } else if first.is_any(&["BEGIN", "DECLARE", "CALL"]) || first.is_symbol('<') {
            Self::Block
        } else if first.is("EXPLAIN") {
            explained_statement(sql).map_or(Self::Other, |statement| {
                Self::Explain(statement.to_string())
            })
        } else if first.is("COMMIT") {
            Self::EndOfTransaction
        } else if first.is("ROLLBACK") {
            if code.iter().any(|code| code.is("TO")) {
                Self::Other
            } else {
                Self::EndOfTransaction
            }
        } else if first.is("ALTER") && second_is(&["SESSION", "SYSTEM"]) {
            Self::SessionSetting
        } else if first.is("CREATE")
            && let Some(routine) = created_routine(&code)
        {
            Self::CreateRoutine(routine)
        } else if first.is_any(DEFINITION_STARTERS) {
            Self::Definition
        } else {
            Self::Other
        }
    }

    fn commits_by_itself(&self) -> bool {
        matches!(self, Self::Definition | Self::CreateRoutine(_))
    }
}

/// What `EXPLAIN` or `EXPLAIN PLAN FOR` is about. `None` where the reader names
/// the table or the plan, and so wants the statement as it is.
fn explained_statement(sql: &str) -> Option<&str> {
    let reading = sql_script::read(sql, ScriptDialect::Oracle);
    let mut code = reading.code.iter();
    code.next().filter(|first| first.is("EXPLAIN"))?;
    let mut next = code.next()?;
    if next.is("PLAN") {
        code.next().filter(|word| word.is("FOR"))?;
        next = code.next()?;
    }
    sql.get(next.start..)
}

fn created_routine(code: &[&Code<'_>]) -> Option<Routine> {
    let mut index = code.iter().position(|code| {
        code.is_any(&[
            "PROCEDURE",
            "FUNCTION",
            "PACKAGE",
            "TRIGGER",
            "TYPE",
            "TABLE",
            "VIEW",
            "INDEX",
        ])
    })?;
    let mut kind = code.get(index)?.text.to_uppercase();
    if matches!(kind.as_str(), "TABLE" | "VIEW" | "INDEX") {
        return None;
    }
    index += 1;
    if code.get(index)?.is("BODY") {
        kind.push_str(" BODY");
        index += 1;
    }
    if code.get(index)?.is("IF") {
        index += 3;
    }
    let first = stored_name(code.get(index)?)?;
    let second = code
        .get(index + 1)
        .filter(|code| code.is_symbol('.'))
        .and_then(|_| stored_name(code.get(index + 2)?));
    Some(match second {
        Some(name) => Routine {
            kind,
            owner: Some(first),
            name,
        },
        None => Routine {
            kind,
            owner: None,
            name: first,
        },
    })
}

/// A name the way the catalogue keeps it.
fn stored_name(code: &Code<'_>) -> Option<String> {
    match code.kind {
        CodeKind::Word => Some(code.text.to_uppercase()),
        CodeKind::QuotedName => Some(code.text.trim_matches('"').to_string()),
        CodeKind::Text | CodeKind::Symbol(_) => None,
    }
}

struct Page<'a> {
    query: &'a str,
    offset: usize,
    limit: usize,
}

/// Takes off the page that [`page_clause`] put at the end of a query.
fn split_page(sql: &str) -> Option<Page<'_>> {
    let (query, clause) = sql.rsplit_once('\n')?;
    let rest = clause.strip_prefix("OFFSET ")?;
    let (offset, rest) = rest.split_once(" ROWS FETCH NEXT ")?;
    let limit = rest.strip_suffix(" ROWS ONLY")?;
    Some(Page {
        query,
        offset: offset.parse().ok()?,
        limit: limit.parse().ok()?,
    })
}

pub(crate) fn page_clause(limit: usize, offset: usize) -> String {
    format!("\nOFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")
}

/// Refuses what is not one query, and queries that do more than read. The server
/// runs what passes in a read-only transaction. A function may open a transaction
/// of its own in there, which nothing can tell from the text of the query.
fn check_reads_only(sql: &str) -> Result<()> {
    check_console_statement(sql, Language::Oracle)
}

/// Whether not committing after `sql` leaves nothing open. A query over a link
/// opens a transaction on both sides.
fn leaves_no_transaction(sql: &str) -> bool {
    check_reads_only(sql).is_ok() && !sql.contains('@')
}

fn cells_of(row: &mut Row, large_object_limit: Option<usize>) -> Result<Cells, oracledb::Error> {
    (0..row.columns().len())
        .map(|index| cell_text(row, index, large_object_limit))
        .collect()
}

/// The text of one value, in the form the session's settings read it back in.
fn cell_text(
    row: &mut Row,
    index: usize,
    large_object_limit: Option<usize>,
) -> Result<Option<String>, oracledb::Error> {
    let Some(kind) = row.columns().get(index).map(|column| column.db_type()) else {
        return Ok(None);
    };
    let is_one_of = |kinds: &[&oracledb::DbType]| kinds.contains(&kind);
    if is_one_of(&[DB_TYPE_NUMBER, DB_TYPE_BINARY_INTEGER]) {
        let value: Option<OracleNumber> = row.get(index)?;
        return Ok(value.map(|value| value.to_string()));
    }
    if is_one_of(&[
        DB_TYPE_DATE,
        DB_TYPE_TIMESTAMP,
        DB_TYPE_TIMESTAMP_TZ,
        DB_TYPE_TIMESTAMP_LTZ,
    ]) {
        let value: Option<OracleTimestamp> = row.get(index)?;
        return Ok(value.map(|value| moment_text(&value)));
    }
    if is_one_of(&[DB_TYPE_RAW, DB_TYPE_LONG_RAW]) {
        let value: Option<Vec<u8>> = row.get(index)?;
        return Ok(value.map(|value| hex_text(&value)));
    }
    if is_one_of(&[DB_TYPE_BINARY_FLOAT]) {
        let value: Option<f32> = row.get(index)?;
        return Ok(value.map(|value| value.to_string()));
    }
    if is_one_of(&[DB_TYPE_BINARY_DOUBLE]) {
        let value: Option<f64> = row.get(index)?;
        return Ok(value.map(|value| value.to_string()));
    }
    if is_one_of(&[DB_TYPE_BOOLEAN]) {
        let value: Option<bool> = row.get(index)?;
        return Ok(value.map(|value| if value { "TRUE" } else { "FALSE" }.to_string()));
    }
    if is_one_of(&[DB_TYPE_INTERVAL_DS]) {
        let value: Option<OracleIntervalDS> = row.get(index)?;
        return Ok(value.map(|value| day_interval_text(&value)));
    }
    if is_one_of(&[DB_TYPE_INTERVAL_YM]) {
        let value: Option<OracleIntervalYM> = row.get(index)?;
        return Ok(value.map(|value| year_interval_text(&value)));
    }
    if is_one_of(&[DB_TYPE_CLOB, DB_TYPE_NCLOB, DB_TYPE_BLOB]) {
        let value: Option<Lob> = row.take(index)?;
        return value
            .map(|value| large_object_text(value, large_object_limit))
            .transpose();
    }
    if is_one_of(&[DB_TYPE_JSON]) {
        let value: Option<JsonValue> = row.get(index)?;
        return Ok(value.map(|value| json_text(&value)));
    }
    if is_one_of(&[DB_TYPE_VECTOR]) {
        let value: Option<Vector> = row.get(index)?;
        return Ok(value.map(|value| vector_text(&value)));
    }
    if is_one_of(&[DB_TYPE_BFILE]) {
        let value: Option<Lob> = row.take(index)?;
        return Ok(value.map(|_| "(a file on the server)".to_string()));
    }
    if is_one_of(&[DB_TYPE_CURSOR]) {
        let value: Option<oracledb::Cursor> = row.take(index)?;
        return Ok(value.map(|_| "(a nested result)".to_string()));
    }
    if is_one_of(&[DB_TYPE_OBJECT]) {
        let name = row
            .columns()
            .get(index)
            .and_then(|column| column.db_object_type())
            .map_or_else(|| "OBJECT".to_string(), |object| object.fqn());
        return Ok(Some(format!("({name})")));
    }
    row.get(index)
}

fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

/// `2026-08-02 16:28:50.125`. The driver gives a moment with a time zone in UTC,
/// and which zone it was written in is lost.
fn moment_text(value: &OracleTimestamp) -> String {
    let zone = if value.is_utc() { " +00:00" } else { "" };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}{}{zone}",
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
        fraction_text(value.nanoseconds())
    )
}

fn fraction_text(nanoseconds: u32) -> String {
    if nanoseconds == 0 {
        return String::new();
    }
    let digits = format!("{nanoseconds:09}");
    format!(".{}", digits.trim_end_matches('0'))
}

/// `+01 02:03:04.5`, the way the server writes and reads an interval.
fn day_interval_text(value: &OracleIntervalDS) -> String {
    let is_negative = value.days() < 0
        || value.hours() < 0
        || value.minutes() < 0
        || value.seconds() < 0
        || value.nanoseconds() < 0;
    format!(
        "{}{:02} {:02}:{:02}:{:02}{}",
        if is_negative { '-' } else { '+' },
        value.days().unsigned_abs(),
        value.hours().unsigned_abs(),
        value.minutes().unsigned_abs(),
        value.seconds().unsigned_abs(),
        fraction_text(value.nanoseconds().unsigned_abs())
    )
}

fn year_interval_text(value: &OracleIntervalYM) -> String {
    let is_negative = value.years() < 0 || value.months() < 0;
    format!(
        "{}{:02}-{:02}",
        if is_negative { '-' } else { '+' },
        value.years().unsigned_abs(),
        value.months().unsigned_abs()
    )
}

/// The characters of a CLOB or the bytes of a BLOB in hexadecimal digits, each up
/// to `limit`, and how much there is where that cuts it short.
fn large_object_text(mut value: Lob, limit: Option<usize>) -> Result<String, oracledb::Error> {
    let size = value.get_size()?;
    let wanted = limit.map_or(size, |limit| limit.min(size));
    let is_text = value.db_type() != DB_TYPE_BLOB;
    let mut text = if wanted == 0 {
        String::new()
    } else if is_text {
        read_characters(&mut value, wanted)?
    } else {
        let mut bytes = vec![0; wanted];
        value.read_exact(&mut bytes)?;
        hex_text(&bytes)
    };
    if wanted < size {
        let unit = if is_text { "characters" } else { "bytes" };
        text.push_str(&format!(" … (the first {wanted} of {size} {unit})"));
    }
    Ok(text)
}

/// The driver counts in units of UTF-16 and asks for room for three bytes each. A
/// cut inside a surrogate pair cannot be decoded, and one unit less can.
fn read_characters(value: &mut Lob, wanted: usize) -> std::io::Result<String> {
    let mut text = Vec::with_capacity(wanted);
    let mut taken = 0;
    while taken < wanted {
        let mut buffer = vec![0; (wanted - taken).saturating_mul(3)];
        let length = match value.read(&mut buffer) {
            Err(error) if error.kind() == IoErrorKind::InvalidData && wanted - taken > 1 => {
                buffer.truncate((wanted - taken - 1) * 3);
                value.read(&mut buffer)?
            }
            read => read?,
        };
        if length == 0 {
            break;
        }
        buffer.truncate(length);
        taken += String::from_utf8_lossy(&buffer).encode_utf16().count();
        text.append(&mut buffer);
        if taken + 1 == wanted {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn json_text(value: &JsonValue) -> String {
    let mut text = String::new();
    write_json(value, &mut text);
    text
}

fn write_json(value: &JsonValue, text: &mut String) {
    let in_quotes = |content: &str| serde_json::Value::from(content).to_string();
    match value {
        JsonValue::Null => text.push_str("null"),
        JsonValue::Boolean(value) => text.push_str(if *value { "true" } else { "false" }),
        JsonValue::Number(value) => text.push_str(&value.to_string()),
        JsonValue::BinaryDouble(value) if value.is_finite() => text.push_str(&value.to_string()),
        JsonValue::BinaryDouble(value) => text.push_str(&in_quotes(&value.to_string())),
        JsonValue::BinaryFloat(value) if value.is_finite() => text.push_str(&value.to_string()),
        JsonValue::BinaryFloat(value) => text.push_str(&in_quotes(&value.to_string())),
        JsonValue::String(value) => text.push_str(&in_quotes(value)),
        JsonValue::JsonId(value) | JsonValue::Raw(value) => {
            text.push_str(&in_quotes(&hex_text(value)));
        }
        JsonValue::Timestamp(value) => text.push_str(&in_quotes(&value.to_string())),
        JsonValue::IntervalDS(value) => text.push_str(&in_quotes(&value.to_string())),
        JsonValue::IntervalYM(value) => text.push_str(&in_quotes(&value.to_string())),
        JsonValue::Vector(value) => text.push_str(&vector_text(value)),
        JsonValue::JsonArray(items) => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write_json(item, text);
            }
            text.push(']');
        }
        JsonValue::JsonObject(fields) => {
            // The driver keeps them in no order, and a cell must not change by itself.
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(name, _)| *name);
            text.push('{');
            for (index, (name, field)) in fields.into_iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                text.push_str(&in_quotes(name));
                text.push(':');
                write_json(field, text);
            }
            text.push('}');
        }
    }
}

fn vector_text(value: &Vector) -> String {
    fn list<T: std::fmt::Display>(values: &[T]) -> String {
        let values: Vec<String> = values.iter().map(T::to_string).collect();
        format!("[{}]", values.join(","))
    }
    let numbers = |data: &VectorData| match data {
        VectorData::Float32(values) => list(values),
        VectorData::Float64(values) => list(values),
        VectorData::Int8(values) => list(values),
        VectorData::Binary(values) => list(values),
    };
    match value {
        Vector::Dense(data) => numbers(data),
        Vector::Sparse(sparse) => format!(
            "[{},{},{}]",
            sparse.num_dimensions(),
            list(sparse.indices()),
            numbers(sparse.values())
        ),
    }
}

/// The foreign keys from and to the tables of a schema, with a line for every column.
const KEYS_BETWEEN_TABLES_QUERY: &str = "-- name: ListKeysBetweenTables :many
             SELECT constraint_.constraint_name, constraint_.owner, constraint_.table_name,
                    column_.column_name, target.owner, target.table_name, target.column_name
             FROM all_constraints constraint_
             JOIN all_cons_columns column_
               ON column_.owner = constraint_.owner
              AND column_.constraint_name = constraint_.constraint_name
             JOIN all_cons_columns target
               ON target.owner = constraint_.r_owner
              AND target.constraint_name = constraint_.r_constraint_name
              AND target.position = column_.position
             WHERE constraint_.constraint_type = 'R'
               AND (constraint_.owner = :1 OR constraint_.r_owner = :2)
             ORDER BY constraint_.owner, constraint_.table_name, constraint_.constraint_name,
                      column_.position";

fn key_between_tables(row: &[Option<String>]) -> crate::schema::ForeignKey {
    let text = |index| text_at(row, index).to_string();
    crate::schema::ForeignKey {
        name: text(0),
        from_database: text(1),
        from_table: text(2),
        to_database: text(4),
        to_table: text(5),
        columns: vec![(text(3), text(6))],
    }
}

fn text_at(row: &[Option<String>], index: usize) -> &str {
    cell_at(row, index).unwrap_or_default()
}

fn cell_at(row: &[Option<String>], index: usize) -> Option<&str> {
    row.get(index).and_then(|cell| cell.as_deref())
}

fn number_at(row: &[Option<String>], index: usize) -> Option<i64> {
    cell_at(row, index)?.parse().ok()
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quoted(schema), quoted(name))
}

fn quoted_list(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| quoted(name)).collect();
    names.join(", ")
}

fn quoted_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A column's type as the catalogue keeps it: the name in one place, the length
/// and the digits in others.
#[derive(Debug, Clone, Default)]
struct StoredType {
    name: String,
    owner: Option<String>,
    length_in_bytes: Option<i64>,
    length_in_characters: Option<i64>,
    counts_characters: bool,
    precision: Option<i64>,
    scale: Option<i64>,
}

impl StoredType {
    fn render(&self) -> String {
        if let Some(owner) = self.owner.as_deref().filter(|owner| *owner != "PUBLIC") {
            return qualified(owner, &self.name);
        }
        let name = self.name.as_str();
        match name {
            "CHAR" | "VARCHAR2" => match (self.length_in_characters, self.length_in_bytes) {
                (Some(length), _) if self.counts_characters => format!("{name}({length} CHAR)"),
                (_, Some(length)) => format!("{name}({length} BYTE)"),
                _ => name.to_string(),
            },
            "NCHAR" | "NVARCHAR2" => match self.length_in_characters {
                Some(length) => format!("{name}({length})"),
                None => name.to_string(),
            },
            "RAW" => match self.length_in_bytes {
                Some(length) => format!("{name}({length})"),
                None => name.to_string(),
            },
            "NUMBER" => match (self.precision, self.scale) {
                (Some(precision), Some(0) | None) => format!("{name}({precision})"),
                (Some(precision), Some(scale)) => format!("{name}({precision},{scale})"),
                (None, Some(scale)) => format!("{name}(*,{scale})"),
                (None, None) => name.to_string(),
            },
            "FLOAT" => match self.precision {
                Some(precision) => format!("{name}({precision})"),
                None => name.to_string(),
            },
            _ => name.to_string(),
        }
    }
}

fn describe_columns_query(name: &str, only_one_table: bool) -> String {
    let and_the_table = if only_one_table {
        "AND table_name = :2"
    } else {
        ""
    };
    format!(
        "-- name: {name} :many
             SELECT table_name, column_name, data_type, data_type_owner, data_length, char_length,
                    char_used, data_precision, data_scale, nullable, identity_column,
                    virtual_column, data_default
             FROM all_tab_cols
             WHERE owner = :1 AND hidden_column = 'NO' {and_the_table}
             ORDER BY table_name, column_id"
    )
}

fn list_key_columns_query(name: &str, only_one_table: bool) -> String {
    let and_the_table = if only_one_table {
        "AND constraint_.table_name = :2"
    } else {
        ""
    };
    format!(
        "-- name: {name} :many
             SELECT constraint_.table_name, column_.column_name, constraint_.constraint_type,
                    COUNT(*) OVER (PARTITION BY constraint_.constraint_name)
             FROM all_constraints constraint_
             JOIN all_cons_columns column_
               ON column_.owner = constraint_.owner
              AND column_.constraint_name = constraint_.constraint_name
             WHERE constraint_.owner = :1
               AND constraint_.constraint_type IN ('P', 'U')
               AND constraint_.status = 'ENABLED'
               AND constraint_.validated = 'VALIDATED'
               {and_the_table}"
    )
}

/// The key each column belongs to, by table and column. A unique constraint over
/// several columns makes none of them unique.
fn key_columns(rows: &[Cells]) -> HashMap<(String, String), &'static str> {
    let mut keys = HashMap::new();
    for row in rows {
        let place = (text_at(row, 0).to_string(), text_at(row, 1).to_string());
        if text_at(row, 2) == "P" {
            keys.insert(place, "PRI");
        } else if number_at(row, 3) == Some(1) {
            keys.entry(place).or_insert("UNI");
        }
    }
    keys
}

fn described_column(
    row: &[Option<String>],
    keys: &HashMap<(String, String), &'static str>,
) -> (String, ColumnInfo) {
    let stored = StoredType {
        name: text_at(row, 2).to_string(),
        owner: cell_at(row, 3).map(str::to_string),
        length_in_bytes: number_at(row, 4),
        length_in_characters: number_at(row, 5),
        counts_characters: text_at(row, 6) == "C",
        precision: number_at(row, 7),
        scale: number_at(row, 8),
    };
    let table = text_at(row, 0).to_string();
    let name = text_at(row, 1).to_string();
    let is_identity = text_at(row, 10) == "YES";
    let is_virtual = text_at(row, 11) == "YES";
    let extra = if is_identity {
        EXTRA_IDENTITY
    } else if is_virtual {
        EXTRA_GENERATED
    } else {
        ""
    };
    let column = ColumnInfo {
        data_type: stored.render(),
        is_nullable: text_at(row, 9) == "Y",
        column_key: keys
            .get(&(table.clone(), name.clone()))
            .map(|key| key.to_string()),
        // For an identity column it is a sequence the server made up.
        default_value: cell_at(row, 12)
            .filter(|_| !is_identity)
            .map(|default| default.trim().to_string()),
        extra: extra.to_string(),
        name,
    };
    (table, column)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ForeignKey {
    name: String,
    columns: Vec<String>,
    to_schema: String,
    to_table: String,
    to_columns: Vec<String>,
    delete_rule: String,
}

/// What the catalogue says about a table, for the times the server does not write
/// its definition out itself.
#[derive(Debug, Default)]
struct TableDefinition {
    schema: String,
    name: String,
    columns: Vec<ColumnInfo>,
    /// Name, `P` or `U`, and the columns.
    keys: Vec<(String, String, Vec<String>)>,
    foreign_keys: Vec<ForeignKey>,
    checks: Vec<CheckConstraintInfo>,
}

fn render_table_ddl(table: &TableDefinition) -> String {
    let mut lines: Vec<String> = table
        .columns
        .iter()
        .map(|column| {
            let mut line = format!("{} {}", quoted(&column.name), column.data_type);
            match (column.extra.as_str(), &column.default_value) {
                (EXTRA_IDENTITY, _) => line.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
                (EXTRA_GENERATED, Some(expression)) => {
                    line.push_str(&format!(" GENERATED ALWAYS AS ({expression})"));
                }
                (_, Some(expression)) => line.push_str(&format!(" DEFAULT {expression}")),
                (_, None) => {}
            }
            if !column.is_nullable {
                line.push_str(" NOT NULL");
            }
            line
        })
        .collect();
    for (name, kind, columns) in &table.keys {
        let kind = if kind == "P" { "PRIMARY KEY" } else { "UNIQUE" };
        lines.push(format!(
            "CONSTRAINT {} {kind} ({})",
            quoted(name),
            quoted_list(columns)
        ));
    }
    for key in &table.foreign_keys {
        let on_delete = match key.delete_rule.as_str() {
            "" | "NO ACTION" => String::new(),
            rule => format!(" ON DELETE {rule}"),
        };
        lines.push(format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){on_delete}",
            quoted(&key.name),
            quoted_list(&key.columns),
            qualified(&key.to_schema, &key.to_table),
            quoted_list(&key.to_columns)
        ));
    }
    for check in &table.checks {
        lines.push(format!(
            "CONSTRAINT {} CHECK ({})",
            quoted(&check.name),
            check.expression
        ));
    }
    format!(
        "CREATE TABLE {} (\n    {}\n);\n",
        qualified(&table.schema, &table.name),
        lines.join(",\n    ")
    )
}

/// `"NAME" IS NOT NULL`, which is how the catalogue keeps `NOT NULL`.
fn only_forbids_null(expression: &str) -> bool {
    let expression = expression.trim();
    expression.starts_with('"')
        && expression.matches('"').count() == 2
        && expression.ends_with("\" IS NOT NULL")
}

fn routine_kind(object_type: &str) -> ProcedureKind {
    if object_type == "FUNCTION" {
        ProcedureKind::Function
    } else {
        ProcedureKind::Procedure
    }
}

/// The statement the console is running, as something that can be stopped from
/// outside the call that runs it.
#[derive(Default)]
struct InterruptibleStatement {
    current: Mutex<Option<StopTarget>>,
}

#[derive(Debug, Clone)]
struct StopTarget {
    tag: String,
    address: SessionAddress,
    /// Ends the reading of rows.
    stop: Arc<AtomicBool>,
    /// Ends the wait for the statement, whatever becomes of it.
    abandon: Sender<()>,
}

struct Registration<'a> {
    statement: &'a InterruptibleStatement,
    tag: String,
    stop: Arc<AtomicBool>,
    abandoned: Receiver<()>,
}

impl InterruptibleStatement {
    fn register(&self, tag: &str, address: SessionAddress) -> Registration<'_> {
        let (abandon, abandoned) = smol::channel::bounded(1);
        let stop = Arc::new(AtomicBool::new(false));
        *self.lock() = Some(StopTarget {
            tag: tag.to_string(),
            address,
            stop: stop.clone(),
            abandon,
        });
        Registration {
            statement: self,
            tag: tag.to_string(),
            stop,
            abandoned,
        }
    }

    /// The session running the statement that carries `tag`, and no other: it may
    /// already be running the next statement.
    fn find(&self, tag: &str) -> Option<StopTarget> {
        self.lock()
            .as_ref()
            .filter(|target| target.tag == tag)
            .cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<StopTarget>> {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut current = self.statement.lock();
        if current
            .as_ref()
            .is_some_and(|target| target.tag == self.tag)
        {
            *current = None;
        }
    }
}

/// Collects rows for the grid.
#[derive(Default)]
struct GridRows {
    columns: Vec<String>,
    rows: Vec<Cells>,
}

impl RowSink for GridRows {
    fn write_columns(&mut self, columns: &[String]) -> Result<()> {
        self.columns = columns.to_vec();
        self.rows.clear();
        Ok(())
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        if self.rows.len() < MAX_RESULT_ROWS {
            self.rows.push(row.to_vec());
        }
        Ok(())
    }
}

impl GridRows {
    fn into_result(self, rows_affected: u64, start: Instant) -> QueryResult {
        let rows_affected = if self.columns.is_empty() {
            rows_affected
        } else {
            self.rows.len() as u64
        };
        QueryResult {
            columns: self.columns,
            rows: self.rows,
            rows_affected,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        }
    }
}

/// Counts the rows on their way to a file, and says whether there was a result.
struct Exported<'a> {
    sink: &'a mut dyn RowSink,
    has_columns: bool,
    row_count: u64,
}

impl RowSink for Exported<'_> {
    fn write_columns(&mut self, columns: &[String]) -> Result<()> {
        self.has_columns = true;
        self.sink.write_columns(columns)
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        self.sink.write_row(row)?;
        self.row_count += 1;
        Ok(())
    }

    fn ready_for_more(&mut self) -> futures::future::BoxFuture<'_, Result<()>> {
        self.sink.ready_for_more()
    }
}

async fn pass_on(events: Receiver<Event>, sink: &mut dyn RowSink) -> Result<()> {
    while let Ok(event) = events.recv().await {
        match event {
            Event::Columns(columns) => sink.write_columns(&columns)?,
            Event::Rows(rows) => {
                for row in &rows {
                    sink.write_row(row)?;
                }
                sink.ready_for_more().await?;
            }
        }
    }
    Ok(())
}

/// Runs one statement on `session` and hands its rows over. What the reader of the
/// rows says about them counts for more than the end of the statement, which it
/// brought about.
async fn drive(
    session: &Session,
    request: Request,
    sink: &mut dyn RowSink,
) -> Result<Outcome<u64>> {
    let (events, incoming) = smol::channel::bounded(BATCHES_IN_FLIGHT);
    let running = session.run(move |worker| worker.run_statement(&request, &events));
    let (passed_on, end) = futures::join!(pass_on(incoming, sink), running);
    let mut end = end?;
    if let Err(error) = passed_on {
        end.result = Err(error);
    }
    Ok(end)
}

/// The console's connection while one call uses it. A connection that is not put
/// back is gone, and whatever transaction it held is gone with it.
struct ConsoleLoan<'a> {
    provider: &'a OracleProvider,
    slot: AsyncMutexGuard<'a, Option<Session>>,
}

impl ConsoleLoan<'_> {
    async fn take(&mut self) -> Result<Session> {
        if let Some(session) = self.slot.take() {
            if session.last_used.elapsed() < TRUSTED_WHILE_IDLE {
                return Ok(session);
            }
            let probe = session.run(|worker| worker.connection.ping().is_ok());
            if matches!(
                tokio::time::timeout(CONTROL_TIMEOUT, probe).await,
                Ok(Ok(true))
            ) {
                return Ok(session);
            }
            let held_a_transaction = self.provider.transaction_open_since().is_some();
            self.provider.note_transaction(false);
            anyhow::ensure!(
                !held_a_transaction,
                "the connection was lost, and the server has rolled back the transaction that \
                 was open on it"
            );
        }
        self.provider.open_session(Purpose::Console).await
    }

    fn put_back(&mut self, mut session: Session) {
        session.last_used = Instant::now();
        *self.slot = Some(session);
    }
}

impl Drop for ConsoleLoan<'_> {
    fn drop(&mut self) {
        if self.slot.is_none() {
            self.provider.note_transaction(false);
        }
    }
}

const RUNNING_STATEMENT: &str = "-- name: FindRunningStatement :one
             SELECT status, sql_id
             FROM gv$session
             WHERE inst_id = :1 AND sid = :2 AND serial# = :3";

impl OracleProvider {
    /// A provider that connects when it is first asked something. `password`
    /// replaces the one in `config`.
    pub fn new(config: ConnectionConfig, password: Option<String>) -> Self {
        let password = password.unwrap_or_else(|| config.password.clone());
        Self {
            settings: Settings { config, password },
            catalogue: AsyncMutex::new(None),
            console: AsyncMutex::new(None),
            statements: StatementTracker::new(),
            interruptible: InterruptibleStatement::default(),
            transaction_opened_at: Mutex::new(None),
        }
    }

    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let provider = Self::new(config.clone(), None);
        provider.ping().await?;
        Ok(provider)
    }

    async fn open_session(&self, purpose: Purpose) -> Result<Session> {
        Session::open(self.settings.clone(), purpose).await
    }

    /// Reads the catalogue, once more on a new connection where the kept one turns
    /// out to be dead.
    async fn read_catalogue(&self, sql: &str, parameters: &[&str]) -> Result<Vec<Cells>> {
        let parameters: Vec<String> = parameters.iter().map(|text| text.to_string()).collect();
        let mut slot = self.catalogue.lock().await;
        if let Some(session) = slot.take() {
            match session.fetch(sql.to_string(), parameters.clone()).await {
                Ok(outcome) if outcome.is_usable => {
                    *slot = Some(session);
                    return outcome.result;
                }
                Ok(outcome) => {
                    if let Err(error) = outcome.result {
                        log::info!("reconnecting to Oracle: {error:#}");
                    }
                }
                Err(error) => log::info!("reconnecting to Oracle: {error:#}"),
            }
        }
        let session = self.open_session(Purpose::Catalogue).await?;
        let outcome = session.fetch(sql.to_string(), parameters).await?;
        if outcome.is_usable {
            *slot = Some(session);
        }
        outcome.result
    }

    /// Runs a statement that changes something, and so must not be sent twice. The
    /// connection is asked to answer first instead.
    async fn change_schema(&self, sql: String) -> Result<()> {
        self.ping().await?;
        let mut slot = self.catalogue.lock().await;
        let session = match slot.take() {
            Some(session) => session,
            None => self.open_session(Purpose::Catalogue).await?,
        };
        let outcome = session.execute(sql).await?;
        if outcome.is_usable {
            *slot = Some(session);
        }
        outcome.result
    }

    async fn lend_console(&self) -> ConsoleLoan<'_> {
        ConsoleLoan {
            provider: self,
            slot: self.console.lock().await,
        }
    }

    fn note_transaction(&self, is_open: bool) {
        let mut opened_at = self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !is_open {
            *opened_at = None;
        } else if opened_at.is_none() {
            *opened_at = Some(Instant::now());
        }
    }

    /// Runs the reader's own statement on the console's session, and answers how
    /// many rows it touched.
    async fn run_in_console(
        &self,
        schema: &str,
        sql: &str,
        reads_only: bool,
        limits: Limits,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let text = sql_script::as_the_server_takes_it(sql, ScriptDialect::Oracle);
        anyhow::ensure!(!text.trim().is_empty(), "there is no statement to run");
        let kind = StatementKind::of(&text);
        let arrival = self.statements.arrive();
        let mut console = self.lend_console().await;
        let running = self.statements.start(arrival)?;
        anyhow::ensure!(
            self.transaction_open_since().is_none() || !kind.commits_by_itself(),
            "Oracle commits the open transaction before and after a statement like this one. \
             Commit it or roll it back first, and then run the statement"
        );
        let session = console.take().await?;
        let registration = self.interruptible.register(running.tag(), session.address);
        // A cancel that came while the connection was being opened found no session
        // to stop, so the statement must not be sent at all.
        if running.was_cancelled() {
            console.put_back(session);
            return Err(StatementCancelled.into());
        }

        let had_a_transaction = self.transaction_open_since().is_some();
        let ends_the_transaction = kind == StatementKind::EndOfTransaction;
        let request = Request::new(
            schema,
            &text,
            kind,
            Circumstances {
                in_a_transaction: had_a_transaction,
                reads_only,
            },
            limits,
            running.tag(),
            registration.stop.clone(),
        );
        let ended = {
            let abandoned = pin!(registration.abandoned.recv());
            let work = pin!(drive(&session, request, sink));
            match select(abandoned, work).await {
                Either::Left(_) => None,
                Either::Right((ended, _)) => Some(ended),
            }
        };
        let (result, is_usable) = match ended {
            None => (Err(StatementCancelled.into()), false),
            Some(Err(error)) => (Err(error), false),
            Some(Ok(end)) => (end.result, end.is_usable),
        };
        if is_usable {
            if ends_the_transaction && result.is_ok() {
                self.note_transaction(false);
            }
            console.put_back(session);
        }
        result.map_err(|error| {
            let was_stopped = running.was_cancelled()
                && (!is_usable
                    || server_code(&error) == Some(CANCELLED)
                    || registration.stop.load(Ordering::SeqCst));
            let error = if was_stopped {
                StatementCancelled.into()
            } else {
                error
            };
            if had_a_transaction && !is_usable {
                error.context("The connection was closed, and the open transaction was rolled back")
            } else {
                error
            }
        })
    }

    /// Finds the session running the statement that carries `tag`. The statement
    /// may still be waiting for its connection to open.
    async fn session_running(&self, tag: &str) -> Option<StopTarget> {
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            if let Some(target) = self.interruptible.find(tag) {
                return Some(target);
            }
            let is_still_running = self
                .statements
                .running()
                .is_some_and(|statement| statement.tag == tag);
            if !is_still_running || Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    async fn open_control_session(&self) -> Result<Session> {
        tokio::time::timeout(CONTROL_TIMEOUT, self.open_session(Purpose::Control))
            .await
            .context("Timed out opening a connection to stop the statement")?
            .context("Failed to open a connection to stop the statement")
    }

    /// Cancels the statement by its own number where that can be looked up. A
    /// request that names only an idle session cancels whatever it runs next.
    async fn cancel_statement(&self, target: &StopTarget) -> Result<Interrupted> {
        const MOST_ATTEMPTS: usize = 3;
        let control = self.open_control_session().await?;
        let release = control
            .run(|worker| worker.connection.version().map(|version| version.0))
            .await?
            .map_err(driver_error)?;
        anyhow::ensure!(
            release >= FIRST_RELEASE_THAT_CANCELS,
            "Oracle {release} cannot cancel a statement of another session. Stop it once more to \
             end its session"
        );
        let address = target.address;
        let place = vec![
            address.instance.to_string(),
            address.session_id.to_string(),
            address.serial_number.to_string(),
        ];
        for _ in 0..MOST_ATTEMPTS {
            let found = control
                .fetch(RUNNING_STATEMENT.to_string(), place.clone())
                .await?
                .result;
            if self.interruptible.find(&target.tag).is_none() {
                return Ok(Interrupted::NothingRunning);
            }
            let sql_id = match found {
                Ok(rows) => match rows.first() {
                    None => return Ok(Interrupted::NothingRunning),
                    // Between two round trips for rows, and told not to make the
                    // next one.
                    Some(row) if text_at(row, 0) != "ACTIVE" => {
                        return Ok(Interrupted::Requested);
                    }
                    Some(row) => cell_at(row, 1).map(str::to_string),
                },
                Err(error)
                    if matches!(server_code(&error), Some(NO_SUCH_TABLE | MISSING_RIGHT)) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            let cancel = address.cancel_statement(sql_id.as_deref());
            match control.execute(cancel).await?.result {
                Ok(()) => return Ok(Interrupted::Requested),
                Err(error) => match server_code(&error) {
                    Some(code) if NO_SUCH_SESSION.contains(&code) => {
                        return Ok(Interrupted::NothingRunning);
                    }
                    // A block goes from one statement to the next.
                    Some(code) if ANOTHER_STATEMENT_RUNS.contains(&code) => {}
                    Some(MISSING_RIGHT) => {
                        return Err(error).context(
                            "Oracle lets only an account with the ALTER SYSTEM privilege cancel a \
                             statement. Stop it once more to give up its connection: the server \
                             goes on with the statement until it is over",
                        );
                    }
                    _ => return Err(error).context("The server did not cancel the statement"),
                },
            }
        }
        anyhow::bail!(
            "The block kept going on to another statement. Stop it once more to end its session"
        )
    }

    async fn end_session(&self, target: &StopTarget) -> Result<Interrupted> {
        let answer = self.kill(target).await;
        if matches!(answer, Ok(Interrupted::NothingRunning)) {
            return answer;
        }
        if target.abandon.try_send(()).is_err() {
            log::debug!("the statement ended while its session was being ended");
        }
        answer.context(
            "The server did not end the session, so its connection was given up instead. The \
             server goes on with the statement until it is over, and then rolls it back",
        )
    }

    async fn kill(&self, target: &StopTarget) -> Result<Interrupted> {
        let control = self.open_control_session().await?;
        // Opening it took time, and the session may have gone on to something else
        // since.
        if self.interruptible.find(&target.tag).is_none() {
            return Ok(Interrupted::NothingRunning);
        }
        match control
            .execute(target.address.kill_statement())
            .await?
            .result
        {
            Ok(()) => Ok(Interrupted::Requested),
            Err(error) => match server_code(&error) {
                Some(MARKED_FOR_KILL) => Ok(Interrupted::Requested),
                Some(code) if NO_SUCH_SESSION.contains(&code) => Ok(Interrupted::NothingRunning),
                Some(MISSING_RIGHT) => {
                    Err(error).context("Ending a session needs the ALTER SYSTEM privilege")
                }
                _ => Err(error),
            },
        }
    }

    async fn read_columns(&self, schema: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let keys = self
            .read_catalogue(
                &list_key_columns_query("ListKeyColumnsOfTable", true),
                &[schema, table],
            )
            .await
            .context("Failed to list the keys of the table")?;
        let keys = key_columns(&keys);
        let rows = self
            .read_catalogue(
                &describe_columns_query("DescribeTable", true),
                &[schema, table],
            )
            .await
            .context("Failed to describe table")?;
        Ok(rows
            .iter()
            .map(|row| {
                let (_, column) = described_column(row, &keys);
                column
            })
            .collect())
    }

    async fn read_foreign_keys(&self, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
        let rows = self
            .read_catalogue(
                "-- name: ListForeignKeys :many
             SELECT constraint_.constraint_name, column_.column_name, target.owner,
                    target.table_name, target.column_name, constraint_.delete_rule
             FROM all_constraints constraint_
             JOIN all_cons_columns column_
               ON column_.owner = constraint_.owner
              AND column_.constraint_name = constraint_.constraint_name
             JOIN all_cons_columns target
               ON target.owner = constraint_.r_owner
              AND target.constraint_name = constraint_.r_constraint_name
              AND target.position = column_.position
             WHERE constraint_.constraint_type = 'R'
               AND constraint_.owner = :1
               AND constraint_.table_name = :2
             ORDER BY constraint_.constraint_name, column_.position",
                &[schema, table],
            )
            .await
            .context("Failed to list foreign keys")?;
        let mut keys: Vec<ForeignKey> = Vec::new();
        for row in &rows {
            let name = text_at(row, 0);
            if keys.last().is_none_or(|key| key.name != name) {
                keys.push(ForeignKey {
                    name: name.to_string(),
                    to_schema: text_at(row, 2).to_string(),
                    to_table: text_at(row, 3).to_string(),
                    delete_rule: text_at(row, 5).to_string(),
                    ..ForeignKey::default()
                });
            }
            if let Some(key) = keys.last_mut() {
                key.columns.push(text_at(row, 1).to_string());
                key.to_columns.push(text_at(row, 4).to_string());
            }
        }
        Ok(keys)
    }

    async fn read_checks(&self, schema: &str, table: &str) -> Result<Vec<CheckConstraintInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListCheckConstraints :many
             SELECT constraint_name, search_condition
             FROM all_constraints
             WHERE constraint_type = 'C' AND owner = :1 AND table_name = :2
             ORDER BY constraint_name",
                &[schema, table],
            )
            .await
            .context("Failed to list check constraints")?;
        Ok(rows
            .iter()
            .filter(|row| !only_forbids_null(text_at(row, 1)))
            .map(|row| CheckConstraintInfo {
                name: text_at(row, 0).to_string(),
                expression: text_at(row, 1).to_string(),
            })
            .collect())
    }

    async fn read_keys(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<(String, String, Vec<String>)>> {
        let rows = self
            .read_catalogue(
                "-- name: ListKeyConstraints :many
             SELECT constraint_.constraint_name, constraint_.constraint_type, column_.column_name
             FROM all_constraints constraint_
             JOIN all_cons_columns column_
               ON column_.owner = constraint_.owner
              AND column_.constraint_name = constraint_.constraint_name
             WHERE constraint_.constraint_type IN ('P', 'U')
               AND constraint_.owner = :1
               AND constraint_.table_name = :2
             ORDER BY constraint_.constraint_type, constraint_.constraint_name, column_.position",
                &[schema, table],
            )
            .await
            .context("Failed to list the keys of the table")?;
        let mut keys: Vec<(String, String, Vec<String>)> = Vec::new();
        for row in &rows {
            let name = text_at(row, 0);
            if keys.last().is_none_or(|(last, _, _)| last != name) {
                keys.push((name.to_string(), text_at(row, 1).to_string(), Vec::new()));
            }
            if let Some((_, _, columns)) = keys.last_mut() {
                columns.push(text_at(row, 2).to_string());
            }
        }
        Ok(keys)
    }

    /// `TABLE`, `VIEW` or `MATERIALIZED VIEW`, whichever goes by the name.
    async fn object_type(&self, schema: &str, table: &str) -> Result<String> {
        let rows = self
            .read_catalogue(
                "-- name: FindObjectType :many
             SELECT object_type
             FROM all_objects
             WHERE owner = :1 AND object_name = :2
               AND object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW')
             ORDER BY object_type",
                &[schema, table],
            )
            .await
            .context("Failed to look up the table")?;
        // A materialized view is listed a second time as the table that holds it.
        rows.first()
            .map(|row| text_at(row, 0).to_string())
            .with_context(|| {
                format!(
                    "there is no table {} that this account may see",
                    qualified(schema, table)
                )
            })
    }

    async fn written_out_by_the_server(
        &self,
        object_type: &str,
        schema: &str,
        name: &str,
    ) -> Result<String> {
        // Settings of the session, sent along each time because it may be a new one.
        self.change_metadata_settings().await?;
        let rows = self
            .read_catalogue(
                "-- name: GetDefinition :one
             SELECT DBMS_METADATA.GET_DDL(:1, :2, :3) FROM dual",
                &[&object_type.replace(' ', "_"), name, schema],
            )
            .await?;
        let definition = rows
            .first()
            .and_then(|row| cell_at(row, 0))
            .context("the server wrote an empty definition")?;
        Ok(format!("{}\n", definition.trim()))
    }

    async fn change_metadata_settings(&self) -> Result<()> {
        let settings = [
            ("SQLTERMINATOR", "TRUE"),
            ("SEGMENT_ATTRIBUTES", "FALSE"),
            ("EMIT_SCHEMA", "TRUE"),
        ];
        let calls: String = settings
            .iter()
            .map(|(name, value)| {
                format!(
                    "BEGIN DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, \
                     '{name}', {value}); EXCEPTION WHEN OTHERS THEN NULL; END; "
                )
            })
            .collect();
        self.change_schema(format!("BEGIN {calls} END;")).await
    }

    async fn view_definition(&self, object_type: &str, schema: &str, name: &str) -> Result<String> {
        let is_materialized = object_type == "MATERIALIZED VIEW";
        let sql = if is_materialized {
            "-- name: GetMaterializedViewQuery :one
             SELECT query FROM all_mviews WHERE owner = :1 AND mview_name = :2"
        } else {
            "-- name: GetViewQuery :one
             SELECT text FROM all_views WHERE owner = :1 AND view_name = :2"
        };
        let rows = self.read_catalogue(sql, &[schema, name]).await?;
        let query = rows
            .first()
            .and_then(|row| cell_at(row, 0))
            .context("the server does not show the query of the view")?;
        let create = if is_materialized {
            "CREATE MATERIALIZED VIEW"
        } else {
            "CREATE OR REPLACE VIEW"
        };
        Ok(format!(
            "{create} {} AS\n{};\n",
            qualified(schema, name),
            query.trim_end()
        ))
    }

    /// Indexes that no constraint brings along, and comments: the server keeps
    /// them out of the definition of a table.
    async fn definition_of_what_belongs_to(&self, schema: &str, table: &str) -> Result<String> {
        let mut text = String::new();
        let keys: Vec<String> = self
            .read_keys(schema, table)
            .await?
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        for index in self.list_indexes(schema, table).await? {
            if keys.contains(&index.name) || index.columns.is_empty() {
                continue;
            }
            let unique = if index.unique { "UNIQUE " } else { "" };
            let bitmap = if index.index_type.contains("BITMAP") {
                "BITMAP "
            } else {
                ""
            };
            // An expression comes as code, and a column as a bare name.
            let columns: Vec<String> = index
                .columns
                .iter()
                .map(|column| {
                    if column.contains(['(', '"', ' ']) {
                        column.clone()
                    } else {
                        quoted(column)
                    }
                })
                .collect();
            text.push_str(&format!(
                "CREATE {unique}{bitmap}INDEX {} ON {} ({});\n",
                qualified(schema, &index.name),
                qualified(schema, table),
                columns.join(", ")
            ));
        }
        let comments = self
            .read_catalogue(
                "-- name: ListComments :many
             SELECT NULL, comments, 0 FROM all_tab_comments
             WHERE owner = :1 AND table_name = :2 AND comments IS NOT NULL
             UNION ALL
             SELECT column_name, comments, 1 FROM all_col_comments
             WHERE owner = :3 AND table_name = :4 AND comments IS NOT NULL
             ORDER BY 3, 1",
                &[schema, table, schema, table],
            )
            .await
            .context("Failed to read the comments")?;
        for row in &comments {
            let target = match cell_at(row, 0) {
                Some(column) => {
                    format!("COLUMN {}.{}", qualified(schema, table), quoted(column))
                }
                None => format!("TABLE {}", qualified(schema, table)),
            };
            text.push_str(&format!(
                "COMMENT ON {target} IS {};\n",
                quoted_text(text_at(row, 1))
            ));
        }
        Ok(text)
    }

    async fn sources(&self, schema: &str) -> Result<HashMap<String, String>> {
        const COUNT_LINES: &str = "-- name: CountSourceLines :one
             SELECT COUNT(*) FROM all_source
             WHERE owner = :1
               AND type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE', 'PACKAGE BODY')";
        const READ_LINES: &str = "-- name: ListSourceLines :many
             SELECT name, type, line, text FROM all_source
             WHERE owner = :1
               AND type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE', 'PACKAGE BODY')
             ORDER BY name, type, line";
        let count = self.read_catalogue(COUNT_LINES, &[schema]).await?;
        if count
            .first()
            .and_then(|row| number_at(row, 0))
            .is_none_or(|count| count > MOST_SOURCE_LINES)
        {
            return Ok(HashMap::new());
        }
        let lines = self.read_catalogue(READ_LINES, &[schema]).await?;
        let mut sources: HashMap<String, String> = HashMap::new();
        for row in &lines {
            let source = sources.entry(text_at(row, 0).to_string()).or_default();
            if number_at(row, 2) == Some(1) {
                if !source.is_empty() {
                    source.truncate(source.trim_end().len());
                    source.push_str("\n/\n\n");
                }
                source.push_str("CREATE OR REPLACE ");
            }
            source.push_str(text_at(row, 3));
        }
        for source in sources.values_mut() {
            source.truncate(source.trim_end().len());
            source.push_str("\n/\n");
        }
        Ok(sources)
    }
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    rows: Option<usize>,
    large_object: Option<usize>,
}

const GRID_LIMITS: Limits = Limits {
    rows: Some(MAX_RESULT_ROWS),
    large_object: Some(LARGE_OBJECT_PREVIEW),
};

const EXPORT_LIMITS: Limits = Limits {
    rows: None,
    large_object: None,
};

#[derive(Debug, Clone, Copy)]
struct Circumstances {
    in_a_transaction: bool,
    reads_only: bool,
}

impl Request {
    fn new(
        schema: &str,
        text: &str,
        kind: StatementKind,
        circumstances: Circumstances,
        limits: Limits,
        tag: &str,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let Circumstances {
            in_a_transaction,
            reads_only,
        } = circumstances;
        let is_a_plan = matches!(kind, StatementKind::Explain(_));
        let after = if in_a_transaction || kind == StatementKind::SessionSetting {
            After::Nothing
        } else if reads_only || is_a_plan {
            After::RollBack
        } else if kind == StatementKind::Query && leaves_no_transaction(text) {
            After::Nothing
        } else {
            After::Commit
        };
        // The number at the end of a tag is what differs between two statements.
        let number = tag.rsplit('-').next().unwrap_or_default();
        Self {
            schema: schema.to_string(),
            text: format!(
                "{}{}{text}",
                crate::application_name_comment(crate::DEFAULT_APPLICATION_NAME),
                tag_comment(Some(tag)),
            ),
            may_switch_the_schema: matches!(
                kind,
                StatementKind::SessionSetting | StatementKind::Block
            ),
            kind,
            after,
            // The table of plans cannot be written in a read-only transaction, and
            // what is explained does not run.
            reads_only: reads_only && !in_a_transaction && !is_a_plan,
            row_limit: limits.rows,
            large_object_limit: limits.large_object,
            plan_name: format!("zed_{}", number.chars().take(20).collect::<String>()),
            stop,
        }
    }
}

#[async_trait]
impl DbProvider for OracleProvider {
    async fn ping(&self) -> Result<()> {
        self.read_catalogue("SELECT 1 FROM dual", &[])
            .await
            .context("Ping failed")?;
        Ok(())
    }

    /// The schemas, which are the users: the account's own first, and without those
    /// the server brings along.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListSchemas :many
             SELECT username
             FROM all_users
             WHERE oracle_maintained = 'N'
                OR username = SYS_CONTEXT('USERENV', 'SESSION_USER')
             ORDER BY CASE WHEN username = SYS_CONTEXT('USERENV', 'SESSION_USER')
                           THEN 0 ELSE 1 END,
                      username",
                &[],
            )
            .await
            .context("Failed to list schemas")?;
        Ok(rows
            .iter()
            .map(|row| DatabaseInfo {
                name: text_at(row, 0).to_string(),
            })
            .collect())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListTables :many
             SELECT table_.table_name, 'TABLE'
             FROM all_tables table_
             WHERE table_.owner = :1
               AND table_.nested = 'NO'
               AND table_.secondary = 'N'
               AND table_.dropped = 'NO'
               AND NOT EXISTS (
                     SELECT 1 FROM all_mviews mview
                     WHERE mview.owner = table_.owner AND mview.container_name = table_.table_name
                   )
             UNION ALL
             SELECT view_name, 'VIEW' FROM all_views WHERE owner = :2
             UNION ALL
             SELECT mview_name, 'VIEW' FROM all_mviews WHERE owner = :3
             ORDER BY 1",
                &[schema, schema, schema],
            )
            .await
            .context("Failed to list tables")?;
        Ok(rows
            .iter()
            .map(|row| TableInfo {
                name: text_at(row, 0).to_string(),
                kind: if text_at(row, 1) == "VIEW" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn describe_table(&self, schema: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        self.read_columns(schema, table).await
    }

    async fn describe_database(
        &self,
        schema: &str,
        _tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let keys = self
            .read_catalogue(
                &list_key_columns_query("ListKeyColumnsOfSchema", false),
                &[schema],
            )
            .await
            .context("Failed to list the keys of the schema")?;
        let keys = key_columns(&keys);
        let rows = self
            .read_catalogue(&describe_columns_query("DescribeSchema", false), &[schema])
            .await
            .context("Failed to describe the schema")?;
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in &rows {
            let (table, column) = described_column(row, &keys);
            columns.entry(table).or_default().push(column);
        }
        Ok(columns)
    }

    /// Outside a transaction each statement is committed as soon as it is over, as
    /// for the other databases. Oracle itself would leave its transaction open.
    async fn execute_query(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = self
            .run_in_console(schema, sql, false, GRID_LIMITS, &mut grid)
            .await?;
        Ok(grid.into_result(rows_affected, start))
    }

    async fn execute_read_only(&self, schema: &str, query: &str) -> Result<QueryResult> {
        check_reads_only(query)?;
        let session = self
            .open_session(Purpose::Console)
            .await
            .context("Failed to open a read-only connection to Oracle")?;
        let text = sql_script::as_the_server_takes_it(query, ScriptDialect::Oracle);
        let request = Request::new(
            schema,
            &text,
            StatementKind::of(&text),
            Circumstances {
                in_a_transaction: false,
                reads_only: true,
            },
            GRID_LIMITS,
            "read-only",
            Arc::new(AtomicBool::new(false)),
        );
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = drive(&session, request, &mut grid).await?.result?;
        Ok(grid.into_result(rows_affected, start))
    }

    async fn execute_guarded(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        check_reads_only(sql)?;
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = self
            .run_in_console(schema, sql, true, GRID_LIMITS, &mut grid)
            .await?;
        Ok(grid.into_result(rows_affected, start))
    }

    async fn execute_guarded_streaming(
        &self,
        schema: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        check_reads_only(sql)?;
        self.export(schema, sql, true, sink).await
    }

    async fn execute_query_streaming(
        &self,
        schema: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.export(schema, sql, false, sink).await
    }

    fn holds_transactions(&self) -> bool {
        true
    }

    /// Oracle opens a transaction with the first change, so nothing is sent here:
    /// what begins is that statements are no longer committed one by one.
    ///
    /// `abandoned_after` has nothing to go to: how long a session may sit idle is in
    /// the profile of the user. The server rolls back when the connection closes,
    /// which is what happens when the editor dies.
    async fn begin_transaction(
        &self,
        _schema: &str,
        _abandoned_after: Option<Duration>,
    ) -> Result<()> {
        let mut console = self.lend_console().await;
        anyhow::ensure!(
            self.transaction_open_since().is_none(),
            "a transaction is already open on this connection"
        );
        let session = console.take().await?;
        if self.settings.config.read_only {
            let outcome = session
                .execute("SET TRANSACTION READ ONLY".to_string())
                .await?;
            if let Err(error) = outcome.result {
                if outcome.is_usable {
                    console.put_back(session);
                }
                return Err(error).context("Failed to begin the transaction");
            }
        }
        self.note_transaction(true);
        console.put_back(session);
        Ok(())
    }

    async fn commit_transaction(&self) -> Result<()> {
        let mut console = self.lend_console().await;
        anyhow::ensure!(
            self.transaction_open_since().is_some(),
            "no transaction is open on this connection"
        );
        let session = console.take().await?;
        let outcome = session
            .run(|worker| worker.outcome(worker.commit()))
            .await?;
        if outcome.is_usable {
            if outcome.result.is_ok() {
                self.note_transaction(false);
            }
            console.put_back(session);
        }
        outcome.result.context("Failed to commit the transaction")
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let mut console = self.lend_console().await;
        if self.transaction_open_since().is_none() {
            return Ok(());
        }
        // A connection that is gone took the transaction with it, which is all that
        // was asked for.
        let Ok(session) = console.take().await else {
            return Ok(());
        };
        let rolled_back = session.run(|worker| worker.rollback()).await;
        match rolled_back {
            Ok(Ok(())) => {
                self.note_transaction(false);
                console.put_back(session);
            }
            Ok(Err(error)) | Err(error) => {
                log::warn!("rolling back by closing the connection: {error:#}");
            }
        }
        Ok(())
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        *self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// The driver has no way to interrupt a call from outside, so the server is
    /// asked over another connection, which needs the `ALTER SYSTEM` privilege.
    /// Without it only the reading of rows can be stopped, and the second request
    /// gives the connection up.
    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let Some(target) = self.session_running(&running.tag).await else {
            return Ok(Interrupted::NothingRunning);
        };
        target.stop.store(true, Ordering::SeqCst);
        if how == Interrupt::Session {
            return self.end_session(&target).await;
        }
        let refused = match self.cancel_statement(&target).await {
            Ok(interrupted) => return Ok(interrupted),
            Err(refused) => refused,
        };
        let deadline = Instant::now() + TIME_TO_STOP_READING;
        while Instant::now() < deadline {
            if self.interruptible.find(&target.tag).is_none() {
                return Ok(Interrupted::Requested);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
        Err(refused)
    }

    /// The definition the server writes itself, or one put together from the
    /// catalogue: another user's table needs `SELECT_CATALOG_ROLE` for the first.
    async fn get_table_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let object_type = self.object_type(schema, table).await?;
        let is_a_table = object_type == "TABLE";
        let mut definition = match self
            .written_out_by_the_server(&object_type, schema, table)
            .await
        {
            Ok(definition) => definition,
            Err(error) => {
                log::info!("writing out a definition without DBMS_METADATA: {error:#}");
                if is_a_table {
                    render_table_ddl(&TableDefinition {
                        schema: schema.to_string(),
                        name: table.to_string(),
                        columns: self.read_columns(schema, table).await?,
                        keys: self.read_keys(schema, table).await?,
                        foreign_keys: self.read_foreign_keys(schema, table).await?,
                        checks: self.read_checks(schema, table).await?,
                    })
                } else {
                    self.view_definition(&object_type, schema, table).await?
                }
            }
        };
        let rest = self.definition_of_what_belongs_to(schema, table).await?;
        if !rest.is_empty() {
            definition.push('\n');
            definition.push_str(&rest);
        }
        Ok(definition)
    }

    async fn get_database_ddl(&self, schema: &str) -> Result<String> {
        Ok(format!(
            "-- A schema of Oracle is what belongs to a user.\nCREATE USER {} NO AUTHENTICATION;\n",
            quoted(schema)
        ))
    }

    async fn list_views(&self, schema: &str) -> Result<Vec<String>> {
        let rows = self
            .read_catalogue(
                "-- name: ListViews :many
             SELECT view_name FROM all_views WHERE owner = :1
             UNION ALL
             SELECT mview_name FROM all_mviews WHERE owner = :2
             ORDER BY 1",
                &[schema, schema],
            )
            .await
            .context("Failed to list views")?;
        Ok(rows.iter().map(|row| text_at(row, 0).to_string()).collect())
    }

    async fn list_indexes(&self, schema: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let expressions = self
            .read_catalogue(
                "-- name: ListIndexExpressions :many
             SELECT index_name, column_position, column_expression
             FROM all_ind_expressions
             WHERE table_owner = :1 AND table_name = :2",
                &[schema, table],
            )
            .await
            .context("Failed to list the expressions of indexes")?;
        let expressions: HashMap<(&str, &str), &str> = expressions
            .iter()
            .map(|row| ((text_at(row, 0), text_at(row, 1)), text_at(row, 2)))
            .collect();
        let rows = self
            .read_catalogue(
                "-- name: ListIndexes :many
             SELECT index_.index_name, index_.uniqueness, index_.index_type,
                    column_.column_name, column_.column_position, column_.descend
             FROM all_indexes index_
             LEFT JOIN all_ind_columns column_
                    ON column_.index_owner = index_.owner
                   AND column_.index_name = index_.index_name
             WHERE index_.table_owner = :1 AND index_.table_name = :2
               AND index_.index_type <> 'LOB'
             ORDER BY index_.index_name, column_.column_position",
                &[schema, table],
            )
            .await
            .context("Failed to list indexes")?;
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for row in &rows {
            let name = text_at(row, 0);
            if indexes.last().is_none_or(|index| index.name != name) {
                indexes.push(IndexInfo {
                    name: name.to_string(),
                    columns: Vec::new(),
                    unique: text_at(row, 1) == "UNIQUE",
                    index_type: text_at(row, 2).to_string(),
                });
            }
            let Some(column) = cell_at(row, 3) else {
                continue;
            };
            let shown = expressions
                .get(&(name, text_at(row, 4)))
                .copied()
                .unwrap_or(column);
            let direction = if text_at(row, 5) == "DESC" {
                " DESC"
            } else {
                ""
            };
            if let Some(index) = indexes.last_mut() {
                index.columns.push(format!("{shown}{direction}"));
            }
        }
        Ok(indexes)
    }

    async fn list_foreign_keys(&self, schema: &str, table: &str) -> Result<Vec<FkInfo>> {
        let keys = self.read_foreign_keys(schema, table).await?;
        Ok(keys
            .into_iter()
            .flat_map(|key| {
                let to_table = if key.to_schema == schema {
                    key.to_table
                } else {
                    format!("{}.{}", key.to_schema, key.to_table)
                };
                let name = key.name;
                key.columns
                    .into_iter()
                    .zip(key.to_columns)
                    .map(move |(from_column, to_column)| FkInfo {
                        name: name.clone(),
                        from_column,
                        to_table: to_table.clone(),
                        to_column,
                    })
            })
            .collect())
    }

    async fn list_keys_between_tables(
        &self,
        schema: &str,
    ) -> Result<Vec<crate::schema::ForeignKey>> {
        let rows = self
            .read_catalogue(KEYS_BETWEEN_TABLES_QUERY, &[schema, schema])
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(crate::schema::ForeignKey::from_lines(
            rows.iter().map(|row| key_between_tables(row)),
        ))
    }

    async fn list_check_constraints(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        self.read_checks(schema, table).await
    }

    /// Procedures, functions and packages. A package is listed as a procedure: the
    /// interface has no kind of its own for it, and the source says what it is.
    async fn list_procedures(&self, schema: &str) -> Result<Vec<ProcedureInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListProcedures :many
             SELECT object_name, object_type
             FROM all_objects
             WHERE owner = :1 AND object_type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE')
             ORDER BY object_type DESC, object_name",
                &[schema],
            )
            .await
            .context("Failed to list procedures")?;
        let mut sources = if rows.is_empty() {
            HashMap::new()
        } else {
            self.sources(schema)
                .await
                .context("Failed to read the sources of procedures")?
        };
        Ok(rows
            .iter()
            .map(|row| ProcedureInfo {
                name: text_at(row, 0).to_string(),
                kind: routine_kind(text_at(row, 1)),
                definition: sources.remove(text_at(row, 0)),
            })
            .collect())
    }

    async fn list_triggers(&self, schema: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListTriggers :many
             SELECT trigger_name, triggering_event, trigger_type, table_name, description,
                    when_clause, trigger_body
             FROM all_triggers
             WHERE table_owner = :1 AND table_name = :2
             ORDER BY trigger_name",
                &[schema, table],
            )
            .await
            .context("Failed to list triggers")?;
        Ok(rows
            .iter()
            .map(|row| {
                let condition = cell_at(row, 5)
                    .map(|condition| format!("WHEN ({condition})\n"))
                    .unwrap_or_default();
                TriggerInfo {
                    name: text_at(row, 0).to_string(),
                    event: text_at(row, 1).trim().to_string(),
                    timing: text_at(row, 2).to_string(),
                    table_name: text_at(row, 3).to_string(),
                    definition: cell_at(row, 6).map(|body| {
                        format!(
                            "CREATE OR REPLACE TRIGGER {}\n{condition}{}\n/\n",
                            text_at(row, 4).trim_end(),
                            body.trim_end()
                        )
                    }),
                }
            })
            .collect())
    }

    async fn list_sequences(&self, schema: &str) -> Result<Vec<SequenceInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListSequences :many
             SELECT sequence_name, last_number, increment_by
             FROM all_sequences
             WHERE sequence_owner = :1 AND sequence_name NOT LIKE 'ISEQ$$%'
             ORDER BY sequence_name",
                &[schema],
            )
            .await
            .context("Failed to list sequences")?;
        Ok(rows
            .iter()
            .map(|row| SequenceInfo {
                name: text_at(row, 0).to_string(),
                current_value: number_at(row, 1),
                increment: number_at(row, 2),
            })
            .collect())
    }

    /// Everybody, with what they were granted where the account may see that, and
    /// otherwise with the account's own grants alone.
    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let users = self
            .read_catalogue(
                "-- name: ListUsers :many
             SELECT username FROM all_users
             WHERE oracle_maintained = 'N'
                OR username = SYS_CONTEXT('USERENV', 'SESSION_USER')
             ORDER BY username",
                &[],
            )
            .await
            .context("Failed to list users")?;
        let granted = self
            .read_catalogue(
                "-- name: ListGrants :many
             SELECT grantee, granted_role FROM dba_role_privs
             UNION ALL
             SELECT grantee, privilege FROM dba_sys_privs
             ORDER BY 1, 2",
                &[],
            )
            .await;
        let granted = match granted {
            Err(error) if matches!(server_code(&error), Some(NO_SUCH_TABLE | MISSING_RIGHT)) => {
                self.read_catalogue(
                    "-- name: ListOwnGrants :many
             SELECT username, granted_role FROM user_role_privs
             UNION ALL
             SELECT username, privilege FROM user_sys_privs
             ORDER BY 1, 2",
                    &[],
                )
                .await
            }
            granted => granted,
        }
        .context("Failed to list the users' grants")?;
        let mut grants: HashMap<String, Vec<String>> = HashMap::new();
        for row in &granted {
            let grantee = text_at(row, 0);
            grants.entry(grantee.to_string()).or_default().push(format!(
                "GRANT {} TO {}",
                text_at(row, 1),
                quoted(grantee)
            ));
        }
        Ok(users
            .iter()
            .map(|row| {
                let name = text_at(row, 0).to_string();
                UserInfo {
                    grants: grants.remove(&name).unwrap_or_default(),
                    name,
                    host: String::new(),
                }
            })
            .collect())
    }

    async fn truncate_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(format!("TRUNCATE TABLE {}", qualified(schema, table)))
            .await
            .context("Failed to truncate table")
    }

    async fn drop_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(format!("DROP TABLE {}", qualified(schema, table)))
            .await
            .context("Failed to drop table")
    }

    async fn rename_table(&self, schema: &str, old_name: &str, new_name: &str) -> Result<()> {
        self.change_schema(format!(
            "ALTER TABLE {} RENAME TO {}",
            qualified(schema, old_name),
            quoted(new_name)
        ))
        .await
        .context("Failed to rename table")
    }
}

impl OracleProvider {
    async fn export(
        &self,
        schema: &str,
        sql: &str,
        reads_only: bool,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut exported = Exported {
            sink,
            has_columns: false,
            row_count: 0,
        };
        self.run_in_console(schema, sql, reads_only, EXPORT_LIMITS, &mut exported)
            .await?;
        if !exported.has_columns {
            exported.sink.write_columns(&[])?;
        }
        Ok(exported.row_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_only::is_refusal;

    #[test]
    fn keys_are_read_for_a_whole_schema_with_their_columns_in_pairs() {
        for part in [
            "(constraint_.owner = :1 OR constraint_.r_owner = :2)",
            "target.position = column_.position",
            "constraint_.constraint_type = 'R'",
        ] {
            assert!(KEYS_BETWEEN_TABLES_QUERY.contains(part), "{part}");
        }
        let row = [
            "OF_ORDER", "SHOP", "ITEMS", "ORDER_ID", "SALES", "ORDERS", "ID",
        ]
        .map(|cell| Some(cell.to_string()));
        assert_eq!(
            key_between_tables(&row),
            crate::schema::ForeignKey {
                name: "OF_ORDER".to_string(),
                from_database: "SHOP".to_string(),
                from_table: "ITEMS".to_string(),
                to_database: "SALES".to_string(),
                to_table: "ORDERS".to_string(),
                columns: vec![("ORDER_ID".to_string(), "ID".to_string())],
            }
        );
    }

    fn config(database: &str) -> ConnectionConfig {
        ConnectionConfig {
            host: "db.example.com".to_string(),
            port: 1521,
            database: Some(database.to_string()),
            ..ConnectionConfig::default()
        }
    }

    fn cells(row: &[&str]) -> Cells {
        row.iter()
            .map(|cell| (!cell.is_empty()).then(|| cell.to_string()))
            .collect()
    }

    #[test]
    fn a_key_that_is_switched_off_finds_no_row() {
        for only_one_table in [false, true] {
            let query = list_key_columns_query("ListKeys", only_one_table);
            assert!(query.contains("status = 'ENABLED'"), "{query}");
            assert!(query.contains("validated = 'VALIDATED'"), "{query}");
        }
    }

    #[test]
    fn a_service_and_a_sid_are_told_apart_by_a_colon() {
        assert_eq!(
            connect_descriptor(&config("FREEPDB1")).expect("a service"),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=tcp)(HOST=db.example.com)(PORT=1521))\
             (CONNECT_DATA=(SERVICE_NAME=FREEPDB1)))"
        );
        let over_tls = ConnectionConfig {
            ssl_mode: SslMode::Require,
            host: "[::1]".to_string(),
            ..config(":ORCL")
        };
        assert_eq!(
            connect_descriptor(&over_tls).expect("a SID"),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=tcps)(HOST=::1)(PORT=1521))\
             (CONNECT_DATA=(SID=ORCL)))"
        );
    }

    #[test]
    fn nothing_can_be_added_to_the_descriptor_through_a_name() {
        for database in ["", ":", "a)(SECURITY=x", "a b", "a=b"] {
            assert!(connect_descriptor(&config(database)).is_err(), "{database}");
        }
        for host in ["", "a)(PORT=1", "a..b", "-a", "a b"] {
            let config = ConnectionConfig {
                host: host.to_string(),
                ..config("FREE")
            };
            assert!(connect_descriptor(&config).is_err(), "{host}");
        }
    }

    #[test]
    fn an_administrator_signs_in_as_one() {
        assert_eq!(
            user_and_mode("sys as sysdba"),
            ("sys", oracledb::AUTH_MODE_SYSDBA)
        );
        assert_eq!(
            user_and_mode("sys AS SYSOPER"),
            ("sys", oracledb::AUTH_MODE_SYSOPER)
        );
        assert_eq!(
            user_and_mode("scott"),
            ("scott", oracledb::AUTH_MODE_DEFAULT)
        );
    }

    #[test]
    fn a_session_is_stopped_by_its_whole_address() {
        let address = SessionAddress {
            session_id: 20,
            serial_number: 4711,
            instance: 2,
        };
        assert_eq!(
            address.cancel_statement(Some("8vu7s907prbgr")),
            "ALTER SYSTEM CANCEL SQL '20, 4711, @2, 8vu7s907prbgr'"
        );
        assert_eq!(
            address.cancel_statement(None),
            "ALTER SYSTEM CANCEL SQL '20, 4711, @2'"
        );
        assert_eq!(
            address.kill_statement(),
            "ALTER SYSTEM KILL SESSION '20,4711,@2' IMMEDIATE"
        );
    }

    #[test]
    fn only_the_statement_with_the_same_tag_can_be_stopped() {
        let address = SessionAddress {
            session_id: 1,
            serial_number: 2,
            instance: 1,
        };
        let interruptible = InterruptibleStatement::default();
        let registration = interruptible.register("first", address);
        assert!(interruptible.find("second").is_none());
        let target = interruptible.find("first").expect("it is running");
        target.stop.store(true, Ordering::SeqCst);
        assert!(registration.stop.load(Ordering::SeqCst));
        drop(registration);
        assert!(interruptible.find("first").is_none());
    }

    #[test]
    fn statements_are_told_apart_by_what_they_do_to_a_transaction() {
        assert_eq!(
            StatementKind::of("/* a */ select 1 from dual"),
            StatementKind::Query
        );
        assert_eq!(
            StatementKind::of("(SELECT 1 FROM dual) UNION SELECT 2 FROM dual"),
            StatementKind::Query
        );
        assert_eq!(StatementKind::of("BEGIN NULL; END;"), StatementKind::Block);
        assert_eq!(StatementKind::of("CALL p(1)"), StatementKind::Block);
        assert_eq!(
            StatementKind::of("COMMIT WORK"),
            StatementKind::EndOfTransaction
        );
        assert_eq!(
            StatementKind::of("ROLLBACK"),
            StatementKind::EndOfTransaction
        );
        assert_eq!(
            StatementKind::of("ROLLBACK TO SAVEPOINT a"),
            StatementKind::Other
        );
        assert_eq!(
            StatementKind::of("UPDATE t SET a = 1"),
            StatementKind::Other
        );
        assert_eq!(
            StatementKind::of("ALTER SESSION SET CURRENT_SCHEMA = hr"),
            StatementKind::SessionSetting
        );
        for definition in [
            "CREATE TABLE t (a NUMBER)",
            "TRUNCATE TABLE t",
            "GRANT dba TO a",
        ] {
            let kind = StatementKind::of(definition);
            assert_eq!(kind, StatementKind::Definition, "{definition}");
            assert!(kind.commits_by_itself(), "{definition}");
        }
        assert!(!StatementKind::of("ALTER SYSTEM FLUSH SHARED_POOL").commits_by_itself());
    }

    #[test]
    fn a_created_routine_is_known_by_the_name_the_catalogue_keeps() {
        let routine = |sql: &str| match StatementKind::of(sql) {
            StatementKind::CreateRoutine(routine) => routine,
            other => panic!("{sql}: {other:?}"),
        };
        assert_eq!(
            routine("CREATE OR REPLACE EDITIONABLE PACKAGE BODY hr.\"Pay\" AS END;"),
            Routine {
                kind: "PACKAGE BODY".to_string(),
                owner: Some("HR".to_string()),
                name: "Pay".to_string(),
            }
        );
        assert_eq!(
            routine("CREATE PROCEDURE IF NOT EXISTS p IS BEGIN NULL; END;"),
            Routine {
                kind: "PROCEDURE".to_string(),
                owner: None,
                name: "P".to_string(),
            }
        );
    }

    #[test]
    fn explain_is_read_with_and_without_its_long_form() {
        assert_eq!(
            explained_statement("EXPLAIN PLAN FOR SELECT 1 FROM dual"),
            Some("SELECT 1 FROM dual")
        );
        assert_eq!(
            explained_statement("explain /* why */ DELETE FROM t"),
            Some("DELETE FROM t")
        );
        assert_eq!(
            explained_statement("EXPLAIN PLAN SET STATEMENT_ID = 'mine' FOR SELECT 1 FROM dual"),
            None
        );
        assert_eq!(explained_statement("SELECT 1 FROM dual"), None);
    }

    #[test]
    fn a_page_is_taken_off_the_way_it_was_put_on() {
        let query = "SELECT a.*, b.* FROM a, b\nORDER BY 1";
        let paged = format!("{query}{}", page_clause(500, 1000));
        assert_eq!(
            paged,
            format!("{query}\nOFFSET 1000 ROWS FETCH NEXT 500 ROWS ONLY")
        );
        let page = split_page(&paged).expect("a page");
        assert_eq!((page.query, page.offset, page.limit), (query, 1000, 500));
        assert!(split_page(query).is_none());
    }

    #[test]
    fn a_read_only_console_reads_and_does_nothing_else() {
        for query in [
            "SELECT * FROM t -- all of it",
            "SELECT 'NEXTVAL; DELETE' FROM dual;",
            "WITH a AS (SELECT 1 FROM dual) SELECT * FROM a",
            "SELECT q'[it's; DROP TABLE t]' FROM dual",
            "SELECT DBMS_LOB.SUBSTR(c, 10, 1), \"UPDATE\" FROM t",
            "EXPLAIN PLAN FOR SELECT * FROM t",
            "(SELECT 1 FROM dual) UNION ALL (SELECT 2 FROM dual)",
        ] {
            check_reads_only(query).unwrap_or_else(|error| panic!("{query}: {error:#}"));
        }
        for query in [
            "",
            "DELETE FROM t",
            "SELECT 1 FROM dual; DELETE FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SELECT s.NEXTVAL FROM dual",
            "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual",
            "SELECT UTL_HTTP.REQUEST('http://example.com') FROM dual",
            "SELECT HTTPURITYPE('http://example.com').GETCLOB() FROM dual",
            "SELECT \"DBMS_PIPE\".RECEIVE_MESSAGE('a', 5) FROM dual",
            "BEGIN NULL; END;",
            "EXPLAIN PLAN FOR DELETE FROM t",
            "COMMIT",
            "SELECT 'open FROM dual",
        ] {
            let error = check_reads_only(query).expect_err(query);
            assert!(is_refusal(&error), "{query}: {error:#}");
        }
    }

    #[test]
    fn what_follows_a_statement_depends_on_where_it_ran() {
        let after = |text: &str, in_a_transaction: bool, reads_only: bool| {
            let request = Request::new(
                "HR",
                text,
                StatementKind::of(text),
                Circumstances {
                    in_a_transaction,
                    reads_only,
                },
                GRID_LIMITS,
                "zed-run-a-7",
                Arc::default(),
            );
            assert_eq!(request.plan_name, "zed_7");
            (request.after, request.reads_only)
        };
        assert_eq!(
            after("SELECT 1 FROM dual", false, false),
            (After::Nothing, false)
        );
        assert_eq!(
            after("SELECT 1 FROM t@far", false, false),
            (After::Commit, false)
        );
        assert_eq!(after("DELETE FROM t", false, false), (After::Commit, false));
        assert_eq!(after("DELETE FROM t", true, false), (After::Nothing, false));
        assert_eq!(
            after("SELECT 1 FROM dual", false, true),
            (After::RollBack, true)
        );
        assert_eq!(
            after("SELECT 1 FROM dual", true, true),
            (After::Nothing, false)
        );
        assert_eq!(
            after("EXPLAIN SELECT 1 FROM dual", false, true),
            (After::RollBack, false)
        );
    }

    #[test]
    fn moments_and_intervals_read_the_way_the_session_takes_them() {
        let moment = |nanoseconds| {
            OracleTimestamp::new_timestamp(2026, 8, 2, 16, 28, 50, nanoseconds).expect("a moment")
        };
        assert_eq!(moment_text(&moment(0)), "2026-08-02 16:28:50");
        assert_eq!(moment_text(&moment(125_000_000)), "2026-08-02 16:28:50.125");
        let in_utc =
            OracleTimestamp::new_utc_timestamp(2026, 8, 2, 13, 28, 50, 1).expect("a moment");
        assert_eq!(moment_text(&in_utc), "2026-08-02 13:28:50.000000001 +00:00");
        assert_eq!(
            day_interval_text(&OracleIntervalDS::new(1, 2, 3, 4, 500_000_000)),
            "+01 02:03:04.5"
        );
        assert_eq!(
            day_interval_text(&OracleIntervalDS::new(0, -2, 0, 0, 0)),
            "-00 02:00:00"
        );
        assert_eq!(year_interval_text(&OracleIntervalYM::new(1, 6)), "+01-06");
        assert_eq!(year_interval_text(&OracleIntervalYM::new(-1, -6)), "-01-06");
    }

    #[test]
    fn documents_and_vectors_read_as_text() {
        let document = JsonValue::JsonObject(HashMap::from([
            (
                "b".to_string(),
                JsonValue::JsonArray(vec![JsonValue::Null, JsonValue::Boolean(true)]),
            ),
            ("a".to_string(), JsonValue::String("it \"is\"".to_string())),
        ]));
        assert_eq!(json_text(&document), r#"{"a":"it \"is\"","b":[null,true]}"#);
        assert_eq!(
            vector_text(&Vector::Dense(VectorData::Float32(vec![1.5, -2.0]))),
            "[1.5,-2]"
        );
        assert_eq!(hex_text(&[0, 222, 15]), "00DE0F");
    }

    #[test]
    fn types_are_written_the_way_they_were_declared() {
        let named = |name: &str| StoredType {
            name: name.to_string(),
            length_in_bytes: Some(40),
            length_in_characters: Some(10),
            ..StoredType::default()
        };
        let number = |precision, scale| {
            StoredType {
                name: "NUMBER".to_string(),
                precision,
                scale,
                ..StoredType::default()
            }
            .render()
        };
        assert_eq!(named("VARCHAR2").render(), "VARCHAR2(40 BYTE)");
        assert_eq!(
            StoredType {
                counts_characters: true,
                ..named("VARCHAR2")
            }
            .render(),
            "VARCHAR2(10 CHAR)"
        );
        assert_eq!(named("NVARCHAR2").render(), "NVARCHAR2(10)");
        assert_eq!(
            named("TIMESTAMP(6) WITH TIME ZONE").render(),
            "TIMESTAMP(6) WITH TIME ZONE"
        );
        assert_eq!(number(None, None), "NUMBER");
        assert_eq!(number(None, Some(0)), "NUMBER(*,0)");
        assert_eq!(number(Some(10), Some(0)), "NUMBER(10)");
        assert_eq!(number(Some(10), Some(2)), "NUMBER(10,2)");
        assert_eq!(
            StoredType {
                owner: Some("HR".to_string()),
                ..named("ADDRESS")
            }
            .render(),
            "\"HR\".\"ADDRESS\""
        );
    }

    #[test]
    fn a_column_is_put_together_from_the_catalogue() {
        let keys = key_columns(&[
            cells(&["T", "ID", "P", "1"]),
            cells(&["T", "CODE", "U", "1"]),
            cells(&["T", "A", "U", "2"]),
        ]);
        let described = |row: &[&str]| described_column(&cells(row), &keys).1;
        let id = described(&[
            "T",
            "ID",
            "NUMBER",
            "",
            "22",
            "0",
            "",
            "",
            "",
            "N",
            "YES",
            "NO",
            "\"HR\".\"ISEQ$$_1\".nextval",
        ]);
        assert_eq!(
            (
                id.column_key.as_deref(),
                id.extra.as_str(),
                id.default_value,
                id.is_nullable
            ),
            (Some("PRI"), EXTRA_IDENTITY, None, false)
        );
        let code = described(&[
            "T", "CODE", "VARCHAR2", "", "10", "10", "B", "", "", "Y", "NO", "NO", "'x' ",
        ]);
        assert_eq!(code.column_key.as_deref(), Some("UNI"));
        assert_eq!(code.default_value.as_deref(), Some("'x'"));
        let part = described(&[
            "T", "A", "DATE", "", "7", "0", "", "", "", "Y", "NO", "YES", "1",
        ]);
        assert_eq!(
            (part.column_key, part.extra.as_str()),
            (None, EXTRA_GENERATED)
        );
    }

    #[test]
    fn a_table_is_written_out_without_the_servers_help() {
        let column = |name: &str, data_type: &str, default: Option<&str>, extra: &str| ColumnInfo {
            name: name.to_string(),
            data_type: data_type.to_string(),
            is_nullable: default.is_none() && extra.is_empty(),
            column_key: None,
            default_value: default.map(str::to_string),
            extra: extra.to_string(),
        };
        let definition = render_table_ddl(&TableDefinition {
            schema: "HR".to_string(),
            name: "T".to_string(),
            columns: vec![
                column("ID", "NUMBER", None, EXTRA_IDENTITY),
                column("A", "NUMBER(10)", Some("0"), ""),
                column("B", "NUMBER", None, ""),
            ],
            keys: vec![("PK_T".to_string(), "P".to_string(), vec!["ID".to_string()])],
            foreign_keys: vec![ForeignKey {
                name: "FK_T".to_string(),
                columns: vec!["A".to_string()],
                to_schema: "HR".to_string(),
                to_table: "S".to_string(),
                to_columns: vec!["ID".to_string()],
                delete_rule: "CASCADE".to_string(),
            }],
            checks: vec![CheckConstraintInfo {
                name: "CK_T".to_string(),
                expression: "a > 0".to_string(),
            }],
        });
        assert_eq!(
            definition,
            "CREATE TABLE \"HR\".\"T\" (\n    \
             \"ID\" NUMBER GENERATED BY DEFAULT AS IDENTITY NOT NULL,\n    \
             \"A\" NUMBER(10) DEFAULT 0 NOT NULL,\n    \
             \"B\" NUMBER,\n    \
             CONSTRAINT \"PK_T\" PRIMARY KEY (\"ID\"),\n    \
             CONSTRAINT \"FK_T\" FOREIGN KEY (\"A\") REFERENCES \"HR\".\"S\" (\"ID\") \
             ON DELETE CASCADE,\n    \
             CONSTRAINT \"CK_T\" CHECK (a > 0)\n);\n"
        );
    }

    #[test]
    fn a_check_that_only_forbids_null_is_not_shown_as_one() {
        assert!(only_forbids_null("\"A\" IS NOT NULL"));
        assert!(!only_forbids_null("\"A\" > 1 AND \"B\" IS NOT NULL"));
        assert!(!only_forbids_null("a IS NOT NULL OR b = 1"));
    }

    #[tokio::test]
    async fn a_session_that_cannot_be_opened_says_so() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().expect("an address").port();
        drop(listener);
        let provider = OracleProvider::new(
            ConnectionConfig {
                host: "127.0.0.1".to_string(),
                port,
                ..config("FREE")
            },
            None,
        );
        let error = provider.ping().await.expect_err("nobody listens there");
        assert!(
            format!("{error:#}").contains("Failed to connect to Oracle"),
            "{error:#}"
        );
    }
}

/// Set ORACLE_TEST_URL=oracle://user:password@host:port/service before running,
/// then use `cargo test -p db_client -- --include-ignored` to execute. The user
/// needs CREATE SESSION, CREATE TABLE, CREATE VIEW, CREATE MATERIALIZED VIEW,
/// CREATE PROCEDURE, CREATE TRIGGER, CREATE SEQUENCE, a quota, and ALTER SYSTEM for
/// the tests that stop a statement.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::interrupt::is_interruption;
    use crate::read_only::is_refusal;
    use uuid::Uuid;

    fn test_config_from_env() -> ConnectionConfig {
        let url = std::env::var("ORACLE_TEST_URL")
            .expect("ORACLE_TEST_URL env var required for integration tests");
        let rest = url.strip_prefix("oracle://").expect("oracle://");
        let (userinfo, hostpart) = rest.rsplit_once('@').expect("user@host");
        let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, database) = hostpart.split_once('/').expect("host/service");
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "1521"));
        ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            host: host.to_string(),
            port: port.parse().expect("a port"),
            username: username.to_string(),
            password: password.to_string(),
            database: Some(database.to_string()),
            auto_connect: false,
            ..ConnectionConfig::default()
        }
    }

    async fn connected() -> (Arc<OracleProvider>, String) {
        let provider = OracleProvider::connect(&test_config_from_env())
            .await
            .expect("Failed to connect");
        let schemas = provider.list_databases().await.expect("schemas");
        let own = schemas.first().expect("the own schema").name.clone();
        (Arc::new(provider), own)
    }

    async fn run(provider: &OracleProvider, sql: &str) -> QueryResult {
        provider
            .execute_query("", sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
    }

    async fn cell(provider: &OracleProvider, sql: &str) -> Option<String> {
        run(provider, sql).await.rows[0][0].clone()
    }

    fn scratch_name() -> String {
        format!("ZDBT_{}", &Uuid::new_v4().simple().to_string()[..16]).to_uppercase()
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping_and_list_schemas() {
        let (provider, own) = connected().await;
        provider.ping().await.expect("Ping failed");
        let schemas = provider.list_databases().await.expect("Failed to list");
        assert!(schemas.iter().any(|schema| schema.name == own));
        assert!(!schemas.iter().any(|schema| schema.name == "XDB"));
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_wrong_password_and_a_wrong_service_are_reported() {
        let provider = OracleProvider::new(test_config_from_env(), Some("wrong".to_string()));
        let error = provider.ping().await.expect_err("it must be refused");
        assert!(format!("{error:#}").contains("ORA-01017"), "{error:#}");
        let config = ConnectionConfig {
            database: Some("NO_SUCH_SERVICE".to_string()),
            ..test_config_from_env()
        };
        let error = OracleProvider::connect(&config)
            .await
            .err()
            .expect("it must be refused");
        assert!(
            format!("{error:#}").contains("NO_SUCH_SERVICE"),
            "{error:#}"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_every_type_reads_the_way_the_session_writes_it() {
        let (provider, _) = connected().await;
        let result = run(
            &provider,
            "SELECT TO_DATE('2026-08-02 16:28:50') AS a_day,
                    TO_TIMESTAMP('2026-08-02 16:28:50.125') AS a_moment,
                    TO_TIMESTAMP_TZ('2026-08-02 16:28:50.125 +03:00') AS somewhere,
                    CAST('12345678901234567890123456789012345.123' AS NUMBER) AS exact,
                    CAST(-0.5 AS NUMBER(5,2)) AS small,
                    CAST(1.5 AS BINARY_DOUBLE) AS float_value,
                    NUMTODSINTERVAL(3661.5, 'SECOND') AS span,
                    NUMTOYMINTERVAL(18, 'MONTH') AS months,
                    HEXTORAW('00DE0F') AS bytes,
                    N'каталог' AS words,
                    TO_CLOB('длинный') AS long_text,
                    TO_BLOB(HEXTORAW('0A0B')) AS long_bytes,
                    '' AS empty_text,
                    CAST(NULL AS NUMBER) AS nothing
             FROM dual",
        )
        .await;
        assert_eq!(result.columns.first().map(String::as_str), Some("A_DAY"));
        let shown: Vec<&str> = result.rows[0]
            .iter()
            .map(|cell| cell.as_deref().unwrap_or("<absent>"))
            .collect();
        assert_eq!(
            shown,
            [
                "2026-08-02 16:28:50",
                "2026-08-02 16:28:50.125",
                "2026-08-02 13:28:50.125 +00:00",
                "12345678901234567890123456789012345.123",
                "-0.5",
                "1.5",
                "+00 01:01:01.5",
                "+01-06",
                "00DE0F",
                "каталог",
                "длинный",
                "0A0B",
                "<absent>",
                "<absent>",
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_statement_is_committed_unless_a_transaction_is_open() {
        let (provider, own) = connected().await;
        let (other, _) = connected().await;
        let table = scratch_name();
        run(
            &provider,
            &format!("CREATE TABLE {table} (a NUMBER, d DATE)"),
        )
        .await;
        let inserted = run(
            &provider,
            &format!("INSERT INTO {table} VALUES (1, '2026-08-02 00:00:00');"),
        )
        .await;
        assert_eq!(inserted.rows_affected, 1);
        let count = format!("SELECT COUNT(*) FROM {table}");
        assert_eq!(cell(&other, &count).await.as_deref(), Some("1"));

        provider.begin_transaction(&own, None).await.expect("begun");
        run(&provider, &format!("DELETE FROM {table}")).await;
        assert_eq!(cell(&provider, &count).await.as_deref(), Some("0"));
        assert_eq!(cell(&other, &count).await.as_deref(), Some("1"));
        let error = provider
            .execute_query("", &format!("TRUNCATE TABLE {table}"))
            .await
            .expect_err("it would commit the delete");
        assert!(format!("{error:#}").contains("commits"), "{error:#}");
        provider.rollback_transaction().await.expect("rolled back");
        assert_eq!(cell(&provider, &count).await.as_deref(), Some("1"));

        provider.begin_transaction(&own, None).await.expect("begun");
        run(&provider, &format!("UPDATE {table} SET a = 2")).await;
        provider.commit_transaction().await.expect("committed");
        assert!(provider.transaction_open_since().is_none());
        assert_eq!(
            cell(&other, &format!("SELECT a FROM {table}"))
                .await
                .as_deref(),
            Some("2")
        );
        provider.drop_table(&own, &table).await.expect("dropped");
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_table_is_listed_described_and_written_out() {
        let (provider, own) = connected().await;
        let table = scratch_name();
        let other = scratch_name();
        for sql in [
            format!("CREATE TABLE {other} (id NUMBER PRIMARY KEY)"),
            format!(
                "CREATE TABLE {table} (
                     id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                     code VARCHAR2(10 CHAR) DEFAULT 'x' NOT NULL UNIQUE,
                     amount NUMBER(12,2) CHECK (amount > 0),
                     twice NUMBER GENERATED ALWAYS AS (amount * 2) VIRTUAL,
                     other_id NUMBER REFERENCES {other} (id) ON DELETE CASCADE)"
            ),
            format!("CREATE INDEX {table}_I ON {table} (UPPER(code), amount DESC)"),
            format!("COMMENT ON TABLE {table} IS 'it''s a table'"),
            format!("CREATE VIEW {table}_V AS SELECT id FROM {table}"),
        ] {
            run(&provider, &sql).await;
        }
        let tables = provider.list_tables(&own).await.expect("tables");
        let kind = |name: &str| {
            tables
                .iter()
                .find(|table| table.name == name)
                .map(|table| matches!(table.kind, TableKind::View))
        };
        assert_eq!(kind(&table), Some(false));
        assert_eq!(kind(&format!("{table}_V")), Some(true));

        let columns = provider
            .describe_table(&own, &table)
            .await
            .expect("columns");
        let shown: Vec<(&str, &str, Option<&str>, &str)> = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.column_key.as_deref(),
                    column.extra.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("ID", "NUMBER", Some("PRI"), EXTRA_IDENTITY),
                ("CODE", "VARCHAR2(10 CHAR)", Some("UNI"), ""),
                ("AMOUNT", "NUMBER(12,2)", None, ""),
                ("TWICE", "NUMBER", None, EXTRA_GENERATED),
                ("OTHER_ID", "NUMBER", None, ""),
            ]
        );
        let whole = provider
            .describe_database(&own, &[])
            .await
            .expect("the schema");
        assert_eq!(whole.get(&table).map(Vec::len), Some(5));

        let keys = provider
            .list_foreign_keys(&own, &table)
            .await
            .expect("keys");
        assert_eq!(
            keys.iter()
                .map(|key| (key.from_column.as_str(), key.to_table.as_str()))
                .collect::<Vec<_>>(),
            [("OTHER_ID", other.as_str())]
        );
        let checks = provider
            .list_check_constraints(&own, &table)
            .await
            .expect("checks");
        assert_eq!(checks.len(), 1, "{checks:?}");
        let indexes = provider.list_indexes(&own, &table).await.expect("indexes");
        assert!(
            indexes.iter().any(|index| index.columns.len() == 2),
            "{indexes:?}"
        );

        let definition = provider.get_table_ddl(&own, &table).await.expect("DDL");
        for part in [
            "CREATE TABLE",
            "IDENTITY",
            "ON DELETE CASCADE",
            "INDEX",
            "it''s a table",
        ] {
            assert!(definition.contains(part), "{part}: {definition}");
        }
        let view = provider
            .get_table_ddl(&own, &format!("{table}_V"))
            .await
            .expect("DDL of the view");
        assert!(view.contains("VIEW"), "{view}");

        run(&provider, &format!("DROP VIEW {table}_V")).await;
        provider
            .rename_table(&own, &table, &format!("{table}_N"))
            .await
            .expect("renamed");
        provider
            .drop_table(&own, &format!("{table}_N"))
            .await
            .expect("dropped");
        provider.drop_table(&own, &other).await.expect("dropped");
    }

    #[tokio::test]
    #[ignore]
    async fn test_blocks_print_and_routines_say_when_they_do_not_compile() {
        let (provider, own) = connected().await;
        let printed = run(
            &provider,
            "BEGIN DBMS_OUTPUT.PUT_LINE('one'); DBMS_OUTPUT.PUT_LINE(RPAD('x', 5000, 'x')); \
             DBMS_OUTPUT.PUT_LINE('three'); END;\n/",
        )
        .await;
        assert_eq!(printed.columns, ["DBMS_OUTPUT"]);
        assert_eq!(printed.rows.len(), 3);
        assert_eq!(printed.rows[2][0].as_deref(), Some("three"));

        let name = scratch_name();
        run(
            &provider,
            &format!("CREATE PROCEDURE {name} (a IN OUT NUMBER) IS BEGIN a := a + 1; END;"),
        )
        .await;
        let error = provider
            .execute_query(
                "",
                &format!("CREATE OR REPLACE PROCEDURE {name} IS BEGIN nothing_like_it; END;"),
            )
            .await
            .expect_err("it does not compile");
        assert!(format!("{error:#}").contains("PLS-00201"), "{error:#}");
        let routines = provider.list_procedures(&own).await.expect("routines");
        assert!(routines.iter().any(|routine| {
            routine.name == name
                && routine
                    .definition
                    .as_deref()
                    .is_some_and(|definition| definition.contains("nothing_like_it"))
        }));
        run(&provider, &format!("DROP PROCEDURE {name}")).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_triggers_and_sequences_are_listed() {
        let (provider, own) = connected().await;
        let name = scratch_name();
        run(&provider, &format!("CREATE TABLE {name} (a NUMBER)")).await;
        run(
            &provider,
            &format!(
                "CREATE TRIGGER {name}_R BEFORE INSERT ON {name} FOR EACH ROW \
                 BEGIN :new.a := 1; END;"
            ),
        )
        .await;
        run(
            &provider,
            &format!("CREATE SEQUENCE {name}_S INCREMENT BY 5"),
        )
        .await;
        let triggers = provider.list_triggers(&own, &name).await.expect("triggers");
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].event, "INSERT");
        let sequences = provider.list_sequences(&own).await.expect("sequences");
        let sequence = sequences
            .iter()
            .find(|sequence| sequence.name == format!("{name}_S"))
            .expect("the sequence");
        assert_eq!(sequence.increment, Some(5));
        run(&provider, &format!("DROP SEQUENCE {name}_S")).await;
        provider.drop_table(&own, &name).await.expect("dropped");
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_page_of_two_columns_with_one_name_is_still_a_page() {
        let (provider, _) = connected().await;
        let query = "SELECT a.x, b.x FROM (SELECT LEVEL AS x FROM dual CONNECT BY LEVEL <= 30) a \
                     JOIN (SELECT LEVEL AS x FROM dual CONNECT BY LEVEL <= 30) b ON a.x = b.x \
                     ORDER BY a.x";
        let result = run(&provider, &format!("{query}{}", page_clause(10, 20))).await;
        assert_eq!(result.rows.len(), 10);
        assert_eq!(result.rows[0][0].as_deref(), Some("21"));
    }

    #[tokio::test]
    #[ignore]
    async fn test_the_grid_is_capped_and_an_export_is_not() {
        #[derive(Default)]
        struct Counted(usize);
        impl RowSink for Counted {
            fn write_columns(&mut self, _columns: &[String]) -> Result<()> {
                Ok(())
            }
            fn write_row(&mut self, _row: &[Option<String>]) -> Result<()> {
                self.0 += 1;
                Ok(())
            }
        }
        let (provider, _) = connected().await;
        let query = "SELECT LEVEL FROM dual CONNECT BY LEVEL <= 5000";
        assert_eq!(run(&provider, query).await.rows.len(), MAX_RESULT_ROWS);
        let mut sink = Counted::default();
        let row_count = provider
            .execute_query_streaming("", query, &mut sink)
            .await
            .expect("exported");
        assert_eq!((row_count, sink.0), (5000, 5000));
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_plan_is_shown_and_leaves_nothing_behind() {
        let (provider, _) = connected().await;
        for result in [
            run(&provider, "EXPLAIN PLAN FOR SELECT * FROM all_tables").await,
            provider
                .execute_guarded("", "EXPLAIN PLAN FOR SELECT * FROM dual")
                .await
                .expect("a plan on a read-only connection"),
        ] {
            assert_eq!(result.columns, ["PLAN_TABLE_OUTPUT"]);
            assert!(
                result.rows.iter().any(|row| row[0]
                    .as_deref()
                    .is_some_and(|line| line.contains("Operation"))),
                "{:?}",
                result.rows
            );
        }
        assert_eq!(
            cell(&provider, "SELECT COUNT(*) FROM plan_table")
                .await
                .as_deref(),
            Some("0")
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_read_only_query_cannot_write() {
        let (provider, own) = connected().await;
        let name = scratch_name();
        run(&provider, &format!("CREATE TABLE {name} (a NUMBER)")).await;
        // Nothing in the text of a query tells what this one does.
        run(
            &provider,
            &format!(
                "CREATE FUNCTION {name}_F RETURN NUMBER IS BEGIN \
                 INSERT INTO {name} VALUES (1); RETURN 1; END;"
            ),
        )
        .await;
        let error = provider
            .execute_guarded("", &format!("DELETE FROM {name}"))
            .await
            .expect_err("a write");
        assert!(is_refusal(&error), "{error:#}");
        let call = format!("SELECT {name}_F FROM dual");
        assert!(provider.execute_guarded("", &call).await.is_err());
        assert!(provider.execute_read_only("", &call).await.is_err());
        let count = format!("SELECT COUNT(*) FROM {name}");
        // For a few seconds after a table was made, a read-only transaction is
        // refused as older than the table.
        let mut guarded = provider.execute_guarded("", &count).await;
        for _ in 0..20 {
            let is_too_early = guarded
                .as_ref()
                .is_err_and(|error| format!("{error:#}").contains("ORA-01466"));
            if !is_too_early {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            guarded = provider.execute_guarded("", &count).await;
        }
        let guarded = guarded.expect("a read");
        assert_eq!(guarded.rows[0][0].as_deref(), Some("0"));
        run(&provider, &format!("DROP FUNCTION {name}_F")).await;
        provider.drop_table(&own, &name).await.expect("dropped");
    }

    /// Busy for a long time without sending a row, and with no privilege needed.
    const A_LONG_QUERY: &str = "SELECT COUNT(*) FROM \
        (SELECT LEVEL AS n FROM dual CONNECT BY LEVEL <= 20000) a, \
        (SELECT LEVEL AS n FROM dual CONNECT BY LEVEL <= 20000) b, \
        (SELECT LEVEL AS n FROM dual CONNECT BY LEVEL <= 2000) c \
        WHERE MOD(a.n + b.n + c.n, 7) = 3";

    async fn stop_after(how: Interrupt) -> (Arc<OracleProvider>, Result<QueryResult>) {
        let (provider, own) = connected().await;
        provider.begin_transaction(&own, None).await.expect("begun");
        let running = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", A_LONG_QUERY).await }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            provider.interrupt(how).await.expect("stopped"),
            Interrupted::Requested
        );
        let ended = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("it ended soon after")
            .expect("the task ran");
        (provider, ended)
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_running_statement_is_stopped_and_the_session_stays() {
        let (provider, ended) = stop_after(Interrupt::Statement).await;
        let error = ended.expect_err("a stopped statement is an error");
        assert!(is_interruption(&error), "{error:#}");
        assert!(provider.transaction_open_since().is_some());
        assert_eq!(
            cell(&provider, "SELECT 1 FROM dual").await.as_deref(),
            Some("1")
        );
        provider.rollback_transaction().await.expect("rolled back");
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("harmless"),
            Interrupted::NothingRunning
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_session_is_ended_and_the_next_statement_gets_a_new_one() {
        let (provider, ended) = stop_after(Interrupt::Session).await;
        let error = ended.expect_err("a stopped statement is an error");
        assert!(is_interruption(&error), "{error:#}");
        assert!(provider.transaction_open_since().is_none());
        assert_eq!(
            cell(&provider, "SELECT 1 FROM dual").await.as_deref(),
            Some("1")
        );
    }
}
