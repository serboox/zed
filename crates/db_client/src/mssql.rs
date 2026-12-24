use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::future::{Either, select};
use smol::channel::{Receiver, Sender};
use smol::lock::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use tiberius::numeric::Numeric;
use tiberius::time::{DateTime, DateTime2, DateTimeOffset, SmallDateTime};
use tiberius::{
    AuthMethod, Client, Column, ColumnData, ColumnType, Config, EncryptionLevel, QueryItem,
    QueryStream, Row, ToSql,
};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, SslMode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    StatementCancelled, StatementTracker, tag_comment,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{Language, NotARead, check_sql};
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, IndexInfo, ProcedureInfo,
    ProcedureKind, QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
};

type SqlClient = Client<Compat<TcpStream>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Azure SQL answers a login with the address of the node that really serves
/// the database. One hop is usual; more than a few is a loop.
const MAX_REDIRECTS: usize = 4;

/// How long an unused console connection is trusted before it is asked whether
/// it is still there. The question costs a round trip, and a statement sent into
/// a dead socket cannot be told from one that ran.
const TRUSTED_WHILE_IDLE: Duration = Duration::from_secs(30);

/// How long the driver is left alone with a read before the statement is
/// interrupted. An attention sent while half a row is decoded leaves the driver
/// unable to find the server's answer to it.
const ATTENTION_GRACE: Duration = Duration::from_millis(250);

/// How long rows nobody wants are read and thrown away before the server is
/// asked to stop sending them. A short tail is over sooner than the request.
const DISCARD_FOR: Duration = Duration::from_secs(1);

/// Catalogue reads wait on the locks of a transaction that changed the schema,
/// the console's own included. This makes them fail instead of hang.
const CATALOGUE_SESSION_SETTINGS: &str = "SET LOCK_TIMEOUT 15000";

/// `KILL` answered that the session does not exist.
const NOT_AN_ACTIVE_SESSION: u32 = 6106;

/// From this severity on, the server closes the connection after the error.
const FATAL_SEVERITY: u8 = 20;

/// What the interface looks for to leave a column out of a generated `INSERT`.
const EXTRA_IDENTITY: &str = "auto_increment";
const EXTRA_GENERATED: &str = "GENERATED ALWAYS";

/// The type the server fills in itself, under its catalogue name.
const ROW_VERSION_TYPE: &str = "timestamp";

/// Days from 0001-01-01, where `date` counts from, to 1900-01-01, where
/// `datetime` does.
const DAYS_TO_1900: i64 = 693_595;

pub struct MssqlProvider {
    config: ConnectionConfig,
    password: String,
    /// Schema browsing has a connection of its own, so it neither waits for the
    /// console's statement nor joins its transaction.
    catalogue: AsyncMutex<Option<ServerConnection>>,
    /// The console keeps one session: temporary tables, `SET` options, `USE` and
    /// an open transaction all live on it.
    console: AsyncMutex<Option<ServerConnection>>,
    statements: StatementTracker,
    interruptible: InterruptibleStatement,
    /// Outside the async mutex, which a running statement holds for as long as
    /// it takes: whoever shows the transaction's age must not wait for it.
    transaction_opened_at: Mutex<Option<Instant>>,
}

struct ServerConnection {
    client: SqlClient,
    session_id: i64,
    last_used: Instant,
    /// `SET IMPLICIT_TRANSACTIONS ON` makes even a `SELECT` open a transaction.
    implicit_transactions: bool,
}

/// An error the server reported, without the driver's wrapping.
#[derive(Debug)]
struct ServerError {
    code: u32,
    severity: u8,
    state: u8,
    line: u32,
    message: String,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} (Msg {}, Level {}, State {}, Line {})",
            self.message, self.code, self.severity, self.state, self.line
        )
    }
}

impl std::error::Error for ServerError {}

/// Gives the caller an I/O error as one: `is_transport_error` recognises a dead
/// connection by the type.
fn driver_error(error: tiberius::error::Error) -> anyhow::Error {
    match error {
        tiberius::error::Error::Server(token) => ServerError {
            code: token.code(),
            severity: token.class(),
            state: token.state(),
            line: token.line(),
            message: token.message().to_string(),
        }
        .into(),
        tiberius::error::Error::Io { kind, message } => std::io::Error::new(kind, message).into(),
        other => other.into(),
    }
}

/// Whether the connection can take another statement after `error`. A value that
/// could not be decoded leaves the rest of the answer unread, and the driver
/// skips that before it sends anything.
fn leaves_the_connection_usable(error: &tiberius::error::Error) -> bool {
    match error {
        tiberius::error::Error::Server(token) => token.class() < FATAL_SEVERITY,
        tiberius::error::Error::Encoding(_)
        | tiberius::error::Error::Conversion(_)
        | tiberius::error::Error::Utf8
        | tiberius::error::Error::Utf16 => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopRequest {
    /// Ask the server to stop the statement and keep the session.
    Attention,
    /// Give the connection up without waiting for the server.
    Abandon,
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
    session_id: i64,
    stop: Sender<StopRequest>,
}

struct Registration<'a> {
    statement: &'a InterruptibleStatement,
    tag: String,
    requests: Receiver<StopRequest>,
}

impl InterruptibleStatement {
    fn register(&self, tag: &str, session_id: i64) -> Registration<'_> {
        let (stop, requests) = smol::channel::unbounded();
        *self.lock() = Some(StopTarget {
            tag: tag.to_string(),
            session_id,
            stop,
        });
        Registration {
            statement: self,
            tag: tag.to_string(),
            requests,
        }
    }

    /// The session running the statement that carries `tag`, and no other: a
    /// session number on its own may already belong to the next statement.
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

fn kill_statement(session_id: i64) -> String {
    format!("KILL {session_id}")
}

enum Waited<T> {
    Finished(T),
    /// It finished shortly after a stop was asked for, so the driver is between
    /// two tokens of the answer.
    FinishedAfterStop(T),
    Stopped,
    Abandoned,
}

async fn next_request(requests: &Receiver<StopRequest>) -> StopRequest {
    match requests.recv().await {
        Ok(request) => request,
        Err(_) => std::future::pending().await,
    }
}

async fn abandon_requested(requests: &Receiver<StopRequest>) {
    while next_request(requests).await != StopRequest::Abandon {}
}

async fn wait_or_stop<T>(
    work: impl Future<Output = T>,
    requests: &Receiver<StopRequest>,
) -> Waited<T> {
    let mut work = pin!(work);
    let request = {
        let request = pin!(next_request(requests));
        // The request comes first: rows that keep arriving would otherwise never
        // let it be looked at.
        match select(request, work.as_mut()).await {
            Either::Left((request, _)) => request,
            Either::Right((output, _)) => return Waited::Finished(output),
        }
    };
    if request == StopRequest::Abandon {
        return Waited::Abandoned;
    }
    match tokio::time::timeout(ATTENTION_GRACE, work).await {
        Ok(output) => Waited::FinishedAfterStop(output),
        Err(_) => Waited::Stopped,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Appetite {
    More,
    Full,
}

/// Takes what a batch returns, one piece at a time.
trait BatchConsumer: Send {
    fn result_set(&mut self, columns: &[Column]) -> Result<()>;
    fn row(&mut self, row: &Row) -> Result<Appetite>;
}

/// Collects rows for the grid. Rows of every result set go under the columns of
/// the first, as they do for the other databases.
#[derive(Default)]
struct GridRows {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

impl BatchConsumer for GridRows {
    fn result_set(&mut self, columns: &[Column]) -> Result<()> {
        if self.columns.is_empty() {
            self.columns = column_names(columns);
        }
        Ok(())
    }

    fn row(&mut self, row: &Row) -> Result<Appetite> {
        if self.rows.len() < MAX_RESULT_ROWS {
            self.rows.push(row_cells(row, self.columns.len()));
        }
        Ok(if self.rows.len() < MAX_RESULT_ROWS {
            Appetite::More
        } else {
            Appetite::Full
        })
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

struct ExportedRows<'a> {
    sink: &'a mut dyn RowSink,
    width: usize,
    row_count: u64,
}

impl BatchConsumer for ExportedRows<'_> {
    fn result_set(&mut self, columns: &[Column]) -> Result<()> {
        if self.width == 0 && !columns.is_empty() {
            self.sink.write_columns(&column_names(columns))?;
            self.width = columns.len();
        }
        Ok(())
    }

    fn row(&mut self, row: &Row) -> Result<Appetite> {
        self.sink.write_row(&row_cells(row, self.width))?;
        self.row_count += 1;
        Ok(Appetite::More)
    }
}

fn column_names(columns: &[Column]) -> Vec<String> {
    columns
        .iter()
        .map(|column| match column.name() {
            "" => "(No column name)".to_string(),
            name => name.to_string(),
        })
        .collect()
}

fn row_cells(row: &Row, width: usize) -> Vec<Option<String>> {
    let mut cells: Vec<Option<String>> = row
        .cells()
        .take(width)
        .map(|(column, value)| cell_text(column.column_type(), value))
        .collect();
    cells.resize(width, None);
    cells
}

struct BatchEnd {
    result: Result<()>,
    connection_is_usable: bool,
}

enum Ending {
    Complete,
    Failed(tiberius::error::Error),
    /// The consumer has all it wanted, and the server is still sending.
    Enough,
    /// The consumer failed, and the server is still sending.
    Rejected(anyhow::Error),
    /// The consumer failed on the last of the answer.
    RejectedAtTheEnd(anyhow::Error),
    Stopped,
    Abandoned,
}

/// Runs `batch` as it stands and hands over what comes back.
///
/// Sent as a batch rather than through `sp_executesql`, which would drop the
/// console's temporary tables, `USE` and `SET` as soon as the statement ended.
async fn run_batch(
    client: &mut SqlClient,
    batch: &str,
    requests: &Receiver<StopRequest>,
    may_cut_short: bool,
    consumer: &mut dyn BatchConsumer,
) -> BatchEnd {
    match read_batch(client, batch, requests, may_cut_short, consumer).await {
        Ending::Complete => BatchEnd {
            result: Ok(()),
            connection_is_usable: true,
        },
        Ending::Failed(error) => BatchEnd {
            connection_is_usable: leaves_the_connection_usable(&error),
            result: Err(driver_error(error)),
        },
        Ending::Enough => BatchEnd {
            result: Ok(()),
            connection_is_usable: stop_sending(client).await,
        },
        Ending::Rejected(error) => BatchEnd {
            result: Err(error),
            connection_is_usable: stop_sending(client).await,
        },
        Ending::RejectedAtTheEnd(error) => BatchEnd {
            result: Err(error),
            connection_is_usable: true,
        },
        Ending::Stopped => BatchEnd {
            result: Err(StatementCancelled.into()),
            connection_is_usable: stop_running(client, requests).await,
        },
        Ending::Abandoned => BatchEnd {
            result: Err(StatementCancelled.into()),
            connection_is_usable: false,
        },
    }
}

async fn read_batch(
    client: &mut SqlClient,
    batch: &str,
    requests: &Receiver<StopRequest>,
    may_cut_short: bool,
    consumer: &mut dyn BatchConsumer,
) -> Ending {
    let mut stream = match wait_or_stop(client.simple_query(batch), requests).await {
        Waited::Finished(Ok(stream)) => stream,
        Waited::FinishedAfterStop(Ok(mut stream)) => {
            return match discard(&mut stream, ATTENTION_GRACE).await {
                Discarded::Ended {
                    lost_something: false,
                } => Ending::Complete,
                Discarded::Ended {
                    lost_something: true,
                } => Ending::RejectedAtTheEnd(StatementCancelled.into()),
                Discarded::Failed(error) => Ending::Failed(error),
                Discarded::StillSending => Ending::Stopped,
            };
        }
        Waited::Finished(Err(error)) | Waited::FinishedAfterStop(Err(error)) => {
            return Ending::Failed(error);
        }
        Waited::Stopped => return Ending::Stopped,
        Waited::Abandoned => return Ending::Abandoned,
    };

    loop {
        let item = match wait_or_stop(stream.next(), requests).await {
            Waited::Finished(Some(Ok(item))) => item,
            Waited::Finished(None) | Waited::FinishedAfterStop(None) => return Ending::Complete,
            Waited::Finished(Some(Err(error))) | Waited::FinishedAfterStop(Some(Err(error))) => {
                return Ending::Failed(error);
            }
            Waited::FinishedAfterStop(Some(Ok(_))) => {
                return match discard(&mut stream, ATTENTION_GRACE).await {
                    Discarded::Ended { .. } => Ending::RejectedAtTheEnd(StatementCancelled.into()),
                    Discarded::Failed(error) => Ending::Failed(error),
                    Discarded::StillSending => Ending::Stopped,
                };
            }
            Waited::Stopped => return Ending::Stopped,
            Waited::Abandoned => return Ending::Abandoned,
        };
        let taken = match item {
            QueryItem::Metadata(metadata) => consumer
                .result_set(metadata.columns())
                .map(|()| Appetite::More),
            QueryItem::Row(row) => consumer.row(&row),
        };
        match taken {
            Ok(Appetite::Full) if may_cut_short => {
                return match discard(&mut stream, DISCARD_FOR).await {
                    Discarded::Ended { .. } => Ending::Complete,
                    Discarded::Failed(error) => Ending::Failed(error),
                    Discarded::StillSending => Ending::Enough,
                };
            }
            Ok(Appetite::More | Appetite::Full) => {}
            Err(error) => {
                return match discard(&mut stream, DISCARD_FOR).await {
                    Discarded::Ended { .. } => Ending::RejectedAtTheEnd(error),
                    Discarded::Failed(failure) => {
                        log::warn!("handing over a statement's rows: {error:#}");
                        Ending::Failed(failure)
                    }
                    Discarded::StillSending => Ending::Rejected(error),
                };
            }
        }
    }
}

enum Discarded {
    /// The answer is over. `lost_something` where part of it was thrown away.
    Ended {
        lost_something: bool,
    },
    Failed(tiberius::error::Error),
    StillSending,
}

/// Reads on without keeping anything. An attention must not follow an answer
/// that has already been read to its end: the driver would take the server's
/// reply to it for the answer to the next statement.
async fn discard(stream: &mut QueryStream<'_>, limit: Duration) -> Discarded {
    let deadline = Instant::now() + limit;
    let mut lost_something = false;
    loop {
        match tokio::time::timeout(ATTENTION_GRACE, stream.next()).await {
            Ok(Some(Ok(_))) if Instant::now() < deadline => lost_something = true,
            Ok(Some(Ok(_))) | Err(_) => return Discarded::StillSending,
            Ok(Some(Err(error))) => return Discarded::Failed(error),
            Ok(None) => return Discarded::Ended { lost_something },
        }
    }
}

async fn stop_sending(client: &mut SqlClient) -> bool {
    match tokio::time::timeout(CONTROL_TIMEOUT, client.cancel_query()).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            log::warn!("asking the server to stop sending rows: {error:#}");
            false
        }
        Err(_) => {
            log::warn!("the server did not stop sending rows in time");
            false
        }
    }
}

/// Interrupts the statement and waits for the server to say it has stopped,
/// which includes undoing what the statement had done and may take long. Only a
/// request to end the session cuts the wait short.
async fn stop_running(client: &mut SqlClient, requests: &Receiver<StopRequest>) -> bool {
    let cancelling = pin!(client.cancel_query());
    let abandoned = pin!(abandon_requested(requests));
    match select(cancelling, abandoned).await {
        Either::Left((Ok(()), _)) => true,
        Either::Left((Err(error), _)) => {
            log::warn!("interrupting a statement: {error:#}");
            false
        }
        Either::Right(_) => false,
    }
}

async fn fetch(
    client: &mut SqlClient,
    sql: &str,
    parameters: &[&dyn ToSql],
) -> tiberius::Result<Vec<Row>> {
    let stream = if parameters.is_empty() {
        client.simple_query(sql).await?
    } else {
        client.query(sql, parameters).await?
    };
    stream.into_first_result().await
}

struct SessionStatus {
    rows_affected: u64,
    transaction_is_open: bool,
    implicit_transactions: bool,
}

/// Asks the session itself what the last statement left behind, instead of
/// guessing it from the text: a procedure or an `IF` can open or end a
/// transaction, and the driver does not pass on the row count of a batch.
///
/// `None` where the session does not run what it is sent, as after
/// `SET SHOWPLAN_XML ON`.
async fn read_status(client: &mut SqlClient) -> tiberius::Result<Option<SessionStatus>> {
    let rows = fetch(
        client,
        "SELECT ROWCOUNT_BIG(), @@TRANCOUNT, @@OPTIONS & 2",
        &[],
    )
    .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let (Some(rows_affected), Some(transactions), Some(implicit)) =
        (number_at(row, 0), number_at(row, 1), number_at(row, 2))
    else {
        return Ok(None);
    };
    Ok(Some(SessionStatus {
        rows_affected: u64::try_from(rows_affected).unwrap_or(0),
        transaction_is_open: transactions > 0,
        implicit_transactions: implicit != 0,
    }))
}

async fn close(connection: ServerConnection) {
    match tokio::time::timeout(CONTROL_TIMEOUT, connection.client.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::warn!("closing a connection to SQL Server: {error:#}"),
        Err(_) => log::warn!("closing a connection to SQL Server timed out"),
    }
}

/// The console's connection while one call uses it. A connection that is not put
/// back is gone, and whatever transaction it held is gone with it.
struct ConsoleLoan<'a> {
    provider: &'a MssqlProvider,
    slot: AsyncMutexGuard<'a, Option<ServerConnection>>,
}

impl ConsoleLoan<'_> {
    async fn take(&mut self) -> Result<ServerConnection> {
        if let Some(mut connection) = self.slot.take() {
            if connection.last_used.elapsed() < TRUSTED_WHILE_IDLE {
                return Ok(connection);
            }
            let probe = fetch(&mut connection.client, "SELECT 1", &[]);
            if matches!(
                tokio::time::timeout(CONTROL_TIMEOUT, probe).await,
                Ok(Ok(_))
            ) {
                return Ok(connection);
            }
            let held_a_transaction = self.provider.transaction_open_since().is_some();
            self.provider.note_transaction(false);
            anyhow::ensure!(
                !held_a_transaction,
                "the connection was lost, and the server has rolled back the transaction that \
                 was open on it"
            );
        }
        self.provider.open_connection().await
    }

    fn put_back(&mut self, mut connection: ServerConnection) {
        connection.last_used = Instant::now();
        *self.slot = Some(connection);
    }
}

impl Drop for ConsoleLoan<'_> {
    fn drop(&mut self) {
        if self.slot.is_none() {
            self.provider.note_transaction(false);
        }
    }
}

/// What the connection's SSL mode asks of the transport, and whether the
/// server's certificate is taken as it is.
///
/// `Disabled` still encrypts the login, which every server can do and which
/// keeps the password off the wire. The driver has no check of the certificate
/// without the host name, so `VerifyCa` is held to the stricter `VerifyFull`.
fn transport_security(mode: SslMode) -> (EncryptionLevel, bool) {
    match mode {
        SslMode::Disabled => (EncryptionLevel::Off, true),
        SslMode::Require => (EncryptionLevel::Required, true),
        SslMode::VerifyCa | SslMode::VerifyFull => (EncryptionLevel::Required, false),
    }
}

fn driver_config(config: &ConnectionConfig, password: &str) -> Config {
    let mut driver = Config::new();
    driver.host(&config.host);
    driver.port(config.port);
    if let Some(database) = config.database.as_deref().filter(|name| !name.is_empty()) {
        driver.database(database);
    }
    driver.authentication(AuthMethod::sql_server(&config.username, password));
    driver.application_name(crate::DEFAULT_APPLICATION_NAME);
    driver.handshake_timeout(Some(CONNECT_TIMEOUT));
    // The driver gives up after 30 seconds of silence by default, which a long
    // query easily needs. `QUERY_TIMEOUT` bounds the call, and the reader can
    // stop it.
    driver.command_timeout(None);
    // One broken character in one cell must not cost the whole result.
    driver.lossy_utf16_decoding(true);

    let (encryption, trust_the_certificate) = transport_security(config.ssl_mode);
    driver.encryption(encryption);
    if trust_the_certificate {
        driver.trust_cert();
    } else if let Some(path) = &config.ssl_ca_path {
        driver.trust_cert_ca(path);
    }
    if let (Some(certificate), Some(key)) =
        (&config.ssl_client_cert_path, &config.ssl_client_key_path)
    {
        driver.client_certificate(certificate, key);
    }
    driver
}

fn quoted(identifier: &str) -> String {
    format!("[{}]", identifier.replace(']', "]]"))
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quoted(schema), quoted(name))
}

fn prefixed_statement(sql: &str, tag: Option<&str>) -> String {
    format!(
        "{}{}{}",
        crate::application_name_comment(crate::DEFAULT_APPLICATION_NAME),
        tag_comment(tag),
        sql
    )
}

/// The statement behind `EXPLAIN`, a word Transact-SQL does not have. SQL Server
/// describes a statement only when the session is switched to that first, so the
/// word stands for the three batches this takes.
fn explained_statement(sql: &str) -> Option<&str> {
    const KEYWORD: &str = "EXPLAIN";
    let sql = sql.trim_start();
    let keyword = sql.get(..KEYWORD.len())?;
    let rest = sql.get(KEYWORD.len()..)?;
    (keyword.eq_ignore_ascii_case(KEYWORD) && rest.starts_with(char::is_whitespace))
        .then(|| rest.trim_start())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comments {
    Keep,
    Drop,
}

/// Refused on top of what the shared check refuses. Statements here need no `;`
/// between them, so any of these could follow a `SELECT` unseen.
const REFUSED_WORDS: &[&str] = &[
    "OPENROWSET",
    "OPENQUERY",
    "OPENDATASOURCE",
    "BULK",
    "DBCC",
    "WAITFOR",
    "WHILE",
    "GOTO",
    "BACKUP",
    "RESTORE",
    "RECONFIGURE",
    "DENY",
    "ENABLE",
    "DISABLE",
    "WRITETEXT",
    "UPDATETEXT",
    "SAVE",
    "TRAN",
    "TRANSACTION",
    "REVERT",
    "SETUSER",
    "SEND",
    "RECEIVE",
    "CONVERSATION",
    "RAISERROR",
    "THROW",
];

const READ_STARTERS: &[&str] = &["SELECT", "WITH"];

fn refusal(message: impl Into<String>) -> anyhow::Error {
    NotARead(message.into()).into()
}

/// The code of a query, with stand-ins for its quoted names and strings.
fn without_quoted_parts(query: &str, comments: Comments) -> Result<String> {
    let mut text = String::with_capacity(query.len());
    let mut word = String::new();
    let mut previous_word = String::new();
    let mut characters = query.chars().peekable();
    while let Some(character) = characters.next() {
        if character.is_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }
        finish_word(&mut word, &mut previous_word, &mut text);
        match (character, characters.peek().copied()) {
            ('[', _) => {
                skip_to_closing(']', &mut characters)?;
                text.push_str(" x ");
            }
            ('"', _) => {
                skip_to_closing('"', &mut characters)?;
                text.push_str(" x ");
            }
            ('\'', _) => {
                skip_to_closing('\'', &mut characters)?;
                text.push_str(" '' ");
            }
            ('-', Some('-')) if comments == Comments::Drop => {
                while let Some(skipped) = characters.next_if(|character| *character != '\n') {
                    if skipped == '\r' && characters.peek() != Some(&'\n') {
                        return Err(refusal("a comment with a bare carriage return is refused"));
                    }
                }
                text.push(' ');
            }
            ('/', Some('*')) if comments == Comments::Drop => {
                characters.next();
                skip_block_comment(&mut characters)?;
                text.push(' ');
            }
            _ => text.push(character),
        }
    }
    finish_word(&mut word, &mut previous_word, &mut text);
    Ok(text)
}

/// `APPLY` ends a batch in Cassandra and is refused for that; after `CROSS` or
/// `OUTER` it is an ordinary join.
fn finish_word(word: &mut String, previous_word: &mut String, text: &mut String) {
    if word.is_empty() {
        return;
    }
    let is_a_join = word.eq_ignore_ascii_case("APPLY")
        && ["CROSS", "OUTER"]
            .iter()
            .any(|join| previous_word.eq_ignore_ascii_case(join));
    text.push_str(if is_a_join { "x" } else { word.as_str() });
    *previous_word = std::mem::take(word);
}

fn skip_to_closing(
    closing: char,
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<()> {
    while let Some(character) = characters.next() {
        if character == closing && characters.next_if_eq(&closing).is_none() {
            return Ok(());
        }
    }
    Err(refusal(format!("a `{closing}` is missing")))
}

/// Block comments nest in Transact-SQL.
fn skip_block_comment(characters: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Result<()> {
    let mut depth = 1;
    while let Some(character) = characters.next() {
        if character == '*' && characters.next_if_eq(&'/').is_some() {
            depth -= 1;
            if depth == 0 {
                return Ok(());
            }
        } else if character == '/' && characters.next_if_eq(&'*').is_some() {
            depth += 1;
        }
    }
    Err(refusal("a comment is left open"))
}

/// The shared check has no Transact-SQL. PostgreSQL's rules fit what is left of
/// the query once its quoted parts are gone.
fn check_reads_only(query: &str, comments: Comments) -> Result<()> {
    let code = without_quoted_parts(query, comments)?;
    let is_one_of =
        |word: &str, list: &[&str]| list.iter().any(|listed| word.eq_ignore_ascii_case(listed));
    let mut words = code
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
        .peekable();
    match words.peek() {
        None => return Err(refusal("there is no statement to run")),
        Some(first) if !is_one_of(first, READ_STARTERS) => {
            return Err(refusal(format!(
                "only reads can be run here, and `{first}` does not start one (allowed: {})",
                READ_STARTERS.join(", ")
            )));
        }
        Some(_) => {}
    }
    if let Some(refused) = words.find(|word| is_one_of(word, REFUSED_WORDS)) {
        return Err(refusal(format!(
            "`{refused}` is not part of a read, so it is refused in a read-only query"
        )));
    }
    check_sql(&code, Language::Postgres)
}

/// The words that start a statement which changes something. Those that are also
/// the names of ordinary columns are only here where a statement needs them.
const WRITING_STATEMENTS: &[&str] = &[
    "ALTER",
    "BEGIN",
    "CHECKPOINT",
    "COMMIT",
    "CREATE",
    "DELETE",
    "DROP",
    "EXEC",
    "EXECUTE",
    "GRANT",
    "INSERT",
    "INTO",
    "KILL",
    "MERGE",
    "REVOKE",
    "ROLLBACK",
    "SET",
    "SHUTDOWN",
    "TRUNCATE",
    "UPDATE",
];

/// The check for a console of a read-only connection, which takes comments,
/// `FOR JSON` and columns named like keywords of other databases.
///
/// A batch needs no `;` between its statements, so whatever changes something is
/// looked for everywhere and not only at the start. A procedure can be called
/// without `EXEC` in the first statement alone, which has to start as a read.
pub(crate) fn check_console_reads_only(sql: &str) -> Result<()> {
    let code = without_quoted_parts(explained_statement(sql).unwrap_or(sql), Comments::Drop)?;
    let words: Vec<String> = code
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_uppercase)
        .collect();
    match words.first() {
        None => return Err(refusal("there is no statement to run")),
        Some(first) if first != "USE" && !READ_STARTERS.contains(&first.as_str()) => {
            return Err(refusal(format!(
                "only reads can be run here, and `{first}` does not start one (allowed: {})",
                READ_STARTERS.join(", ")
            )));
        }
        Some(_) => {}
    }
    if let Some(refused) = words.iter().find(|word| {
        REFUSED_WORDS.contains(&word.as_str()) || WRITING_STATEMENTS.contains(&word.as_str())
    }) {
        return Err(refusal(format!(
            "`{refused}` is not part of a read, so it is refused on a read-only connection"
        )));
    }
    if words
        .windows(3)
        .any(|words| words == ["NEXT", "VALUE", "FOR"])
    {
        return Err(refusal(
            "`NEXT VALUE FOR` moves a sequence, so it is refused on a read-only connection",
        ));
    }
    Ok(())
}

/// Whether cutting `sql` short, or not asking what it left behind, loses
/// nothing.
fn is_a_plain_read(sql: &str) -> bool {
    check_reads_only(sql, Comments::Drop).is_ok()
}

/// The text of one value, in the form SQL Server takes it back in.
fn cell_text(column_type: ColumnType, value: &ColumnData<'_>) -> Option<String> {
    match value {
        ColumnData::U8(value) => value.map(|value| value.to_string()),
        ColumnData::I16(value) => value.map(|value| value.to_string()),
        ColumnData::I32(value) => value.map(|value| value.to_string()),
        ColumnData::I64(value) => value.map(|value| value.to_string()),
        ColumnData::F32(value) => value.map(|value| {
            if reads_better_with_an_exponent(f64::from(value)) {
                format!("{value:e}")
            } else {
                value.to_string()
            }
        }),
        ColumnData::F64(value) => value.map(|value| match column_type {
            ColumnType::Money | ColumnType::Money4 => money_text(value),
            _ if reads_better_with_an_exponent(value) => format!("{value:e}"),
            _ => value.to_string(),
        }),
        ColumnData::Bit(value) => value.map(|value| if value { "1" } else { "0" }.to_string()),
        ColumnData::String(value) => value.as_ref().map(|value| value.to_string()),
        ColumnData::Guid(value) => value.map(|value| value.to_string().to_uppercase()),
        ColumnData::Binary(value) => value.as_ref().map(|value| hex_text(value)),
        ColumnData::Numeric(value) => value.map(numeric_text),
        ColumnData::Xml(value) => value.as_ref().map(|value| value.to_string()),
        ColumnData::DateTime(value) => value.map(datetime_text),
        ColumnData::SmallDateTime(value) => value.map(small_datetime_text),
        ColumnData::Time(value) => value.map(|value| clock_text(value.increments(), value.scale())),
        ColumnData::Date(value) => value.map(|value| date_text(i64::from(value.days()))),
        ColumnData::DateTime2(value) => value.map(datetime2_text),
        ColumnData::DateTimeOffset(value) => value.map(datetime_offset_text),
    }
}

fn reads_better_with_an_exponent(value: f64) -> bool {
    let magnitude = value.abs();
    magnitude != 0.0 && !(1e-5..1e17).contains(&magnitude)
}

/// The driver hands `money` over as a float, though the server sent a whole
/// number of ten-thousandths. Below 2^51 of them that number comes back exactly.
/// Above, it is lost, and the value is written with the digits the float has
/// rather than with four decimals that would be made up.
fn money_text(value: f64) -> String {
    const EXACT_BELOW: f64 = (1_u64 << 51) as f64;
    let ten_thousandths = (value * 10_000.0).round();
    if ten_thousandths.abs() >= EXACT_BELOW {
        return value.to_string();
    }
    scaled_text(ten_thousandths as i128, 4)
}

fn numeric_text(value: Numeric) -> String {
    scaled_text(value.value(), usize::from(value.scale()))
}

fn scaled_text(value: i128, scale: usize) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let digits = format!("{:0>width$}", value.unsigned_abs(), width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

fn hex_text(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    format!("0x{digits}")
}

/// The calendar date `days` after 0001-01-01. Counts in years that begin in
/// March, which puts the leap day last.
fn date_text(days: i64) -> String {
    const DAYS_FROM_MARCH_OF_YEAR_ZERO: i64 = 306;
    const DAYS_IN_400_YEARS: i64 = 146_097;
    let days = days + DAYS_FROM_MARCH_OF_YEAR_ZERO;
    let era = days.div_euclid(DAYS_IN_400_YEARS);
    let day_of_era = days.rem_euclid(DAYS_IN_400_YEARS);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let (month, next_year) = if month_from_march < 10 {
        (month_from_march + 3, 0)
    } else {
        (month_from_march - 9, 1)
    };
    let year = year_of_era + era * 400 + next_year;
    format!("{year:04}-{month:02}-{day:02}")
}

fn units_per_second(scale: u8) -> u64 {
    10_u64.pow(u32::from(scale.min(9)))
}

fn clock_text(increments: u64, scale: u8) -> String {
    let units = units_per_second(scale);
    let seconds = increments / units;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    );
    if scale == 0 {
        return clock;
    }
    format!(
        "{clock}.{:0width$}",
        increments % units,
        width = usize::from(scale.min(9))
    )
}

/// `datetime` counts in three-hundredths of a second, shown as milliseconds.
fn datetime_text(value: DateTime) -> String {
    let milliseconds = (u64::from(value.seconds_fragments()) * 1_000 + 150) / 300;
    format!(
        "{} {}",
        date_text(DAYS_TO_1900 + i64::from(value.days())),
        clock_text(milliseconds, 3)
    )
}

/// The driver calls the time of a `smalldatetime` fragments of a second; it is
/// minutes since midnight.
fn small_datetime_text(value: SmallDateTime) -> String {
    format!(
        "{} {}",
        date_text(DAYS_TO_1900 + i64::from(value.days())),
        clock_text(u64::from(value.seconds_fragments()) * 60, 0)
    )
}

fn datetime2_text(value: DateTime2) -> String {
    format!(
        "{} {}",
        date_text(i64::from(value.date().days())),
        clock_text(value.time().increments(), value.time().scale())
    )
}

/// The moment arrives in UTC with the offset beside it, and is shown as the
/// local time it was written in.
fn datetime_offset_text(value: DateTimeOffset) -> String {
    let moment = value.datetime2();
    let scale = moment.time().scale();
    let units = i128::from(units_per_second(scale));
    let offset_minutes = value.offset();
    let units_per_day = units * 86_400;
    let local = i128::from(moment.date().days()) * units_per_day
        + i128::from(moment.time().increments())
        + i128::from(offset_minutes) * 60 * units;
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let offset = offset_minutes.unsigned_abs();
    format!(
        "{} {} {sign}{:02}:{:02}",
        date_text(local.div_euclid(units_per_day) as i64),
        clock_text(local.rem_euclid(units_per_day) as u64, scale),
        offset / 60,
        offset % 60
    )
}

fn text_at(row: &Row, index: usize) -> Option<String> {
    match row.get_column_data(index) {
        Ok(ColumnData::String(value)) => value.as_ref().map(|value| value.to_string()),
        _ => None,
    }
}

fn name_at(row: &Row, index: usize) -> String {
    text_at(row, index).unwrap_or_default()
}

fn number_at(row: &Row, index: usize) -> Option<i64> {
    match row.get_column_data(index) {
        Ok(ColumnData::U8(value)) => value.map(i64::from),
        Ok(ColumnData::I16(value)) => value.map(i64::from),
        Ok(ColumnData::I32(value)) => value.map(i64::from),
        Ok(ColumnData::I64(value)) => *value,
        _ => None,
    }
}

fn flag_at(row: &Row, index: usize) -> bool {
    match row.get_column_data(index) {
        Ok(ColumnData::Bit(value)) => value.unwrap_or(false),
        _ => number_at(row, index).is_some_and(|value| value != 0),
    }
}

/// A column's type as the catalogue keeps it: the name in one place, the length
/// in bytes and the digits in others.
#[derive(Debug, Clone, Default)]
struct StoredType {
    name: String,
    /// Set for a type somebody created, which has a schema and no arguments.
    schema: Option<String>,
    max_length: i64,
    precision: i64,
    scale: i64,
}

impl StoredType {
    fn read(row: &Row, first: usize) -> Self {
        Self {
            name: name_at(row, first),
            schema: text_at(row, first + 1),
            max_length: number_at(row, first + 2).unwrap_or_default(),
            precision: number_at(row, first + 3).unwrap_or_default(),
            scale: number_at(row, first + 4).unwrap_or_default(),
        }
    }

    fn render(&self) -> String {
        if let Some(schema) = &self.schema {
            return qualified(schema, &self.name);
        }
        let name = self.name.as_str();
        match name {
            "char" | "varchar" | "binary" | "varbinary" if self.max_length == -1 => {
                format!("{name}(max)")
            }
            "nvarchar" if self.max_length == -1 => format!("{name}(max)"),
            "char" | "varchar" | "binary" | "varbinary" => format!("{name}({})", self.max_length),
            "nchar" | "nvarchar" => format!("{name}({})", self.max_length / 2),
            "decimal" | "numeric" => format!("{name}({}, {})", self.precision, self.scale),
            "datetime2" | "datetimeoffset" | "time" => format!("{name}({})", self.scale),
            _ => name.to_string(),
        }
    }
}

/// The five columns [`StoredType::read`] takes, for a query that has `column_`,
/// `type_` and `type_schema` in it.
const TYPE_COLUMNS: &str = "type_.name,
                    CASE WHEN type_.is_user_defined = 1 THEN type_schema.name END,
                    CAST(column_.max_length AS int),
                    CAST(column_.precision AS int),
                    CAST(column_.scale AS int)";

fn describe_columns_query(name: &str, only_one_table: bool) -> String {
    let and_the_table = if only_one_table {
        "AND object_.name = @P2"
    } else {
        ""
    };
    format!(
        "-- name: {name} :many
             SELECT object_.name,
                    column_.name,
                    {TYPE_COLUMNS},
                    column_.is_nullable,
                    column_.is_identity,
                    column_.is_computed,
                    default_.definition,
                    computed.definition,
                    CASE WHEN EXISTS (
                             SELECT 1
                             FROM sys.index_columns part
                             JOIN sys.indexes index_
                               ON index_.object_id = part.object_id
                              AND index_.index_id = part.index_id
                             WHERE part.object_id = column_.object_id
                               AND part.column_id = column_.column_id
                               AND part.key_ordinal > 0
                               AND index_.is_primary_key = 1
                         ) THEN 'PRI'
                         WHEN EXISTS (
                             SELECT 1
                             FROM sys.index_columns part
                             JOIN sys.indexes index_
                               ON index_.object_id = part.object_id
                              AND index_.index_id = part.index_id
                             WHERE part.object_id = column_.object_id
                               AND part.column_id = column_.column_id
                               AND part.key_ordinal > 0
                               AND index_.is_unique = 1
                               AND index_.has_filter = 0
                               AND NOT EXISTS (
                                     SELECT 1
                                     FROM sys.index_columns other_part
                                     WHERE other_part.object_id = part.object_id
                                       AND other_part.index_id = part.index_id
                                       AND other_part.key_ordinal > 1
                                   )
                         ) THEN 'UNI'
                    END
             FROM sys.columns column_
             JOIN sys.objects object_ ON object_.object_id = column_.object_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             JOIN sys.types type_ ON type_.user_type_id = column_.user_type_id
             JOIN sys.schemas type_schema ON type_schema.schema_id = type_.schema_id
             LEFT JOIN sys.default_constraints default_
                    ON default_.object_id = column_.default_object_id
             LEFT JOIN sys.computed_columns computed
                    ON computed.object_id = column_.object_id
                   AND computed.column_id = column_.column_id
             WHERE schema_.name = @P1
               AND object_.type IN ('U', 'V')
               {and_the_table}
             ORDER BY object_.name, column_.column_id"
    )
}

fn described_column(row: &Row) -> (String, ColumnInfo) {
    let stored = StoredType::read(row, 2);
    let is_identity = flag_at(row, 8);
    let is_computed = flag_at(row, 9);
    let is_row_version = stored.schema.is_none() && stored.name == ROW_VERSION_TYPE;
    let extra = if is_identity {
        EXTRA_IDENTITY
    } else if is_computed || is_row_version {
        EXTRA_GENERATED
    } else {
        ""
    };
    let column = ColumnInfo {
        name: name_at(row, 1),
        data_type: stored.render(),
        is_nullable: flag_at(row, 7),
        column_key: text_at(row, 12),
        default_value: text_at(row, 10).or_else(|| text_at(row, 11)),
        extra: extra.to_string(),
    };
    (name_at(row, 0), column)
}

/// The parts of a table the server keeps apart, for [`render_table_ddl`]. A
/// constraint has a name here only where a person gave it one: a name the server
/// made up is unique to the database it was made up in.
#[derive(Debug, Default)]
struct TableDefinition {
    schema: String,
    name: String,
    columns: Vec<ColumnDefinition>,
    indexes: Vec<IndexDefinition>,
    foreign_keys: Vec<ForeignKeyDefinition>,
    checks: Vec<(Option<String>, String)>,
}

#[derive(Debug, Default)]
struct ColumnDefinition {
    name: String,
    data_type: String,
    /// Set where it differs from the database's own.
    collation: Option<String>,
    is_nullable: bool,
    /// Seed and increment.
    identity: Option<(String, String)>,
    computed: Option<String>,
    is_persisted: bool,
    default: Option<(Option<String>, String)>,
    is_sparse: bool,
    is_row_guid: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum IndexRole {
    PrimaryKey,
    UniqueConstraint,
    #[default]
    Index,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum IndexStructure {
    Clustered,
    #[default]
    Nonclustered,
    ClusteredColumnstore,
    NonclusteredColumnstore,
    Other,
}

impl IndexStructure {
    fn from_catalogue(index_type: i64) -> Self {
        match index_type {
            1 => Self::Clustered,
            2 => Self::Nonclustered,
            5 => Self::ClusteredColumnstore,
            6 => Self::NonclusteredColumnstore,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Default)]
struct IndexDefinition {
    id: i64,
    name: String,
    constraint_name: Option<String>,
    role: IndexRole,
    structure: IndexStructure,
    type_name: String,
    is_unique: bool,
    filter: Option<String>,
    /// Column and whether it is descending.
    keys: Vec<(String, bool)>,
    included: Vec<String>,
}

/// The foreign keys from and to the tables of a schema, with a line for every column.
const KEYS_BETWEEN_TABLES_QUERY: &str = "-- name: ListKeysBetweenTables :many
             SELECT key_.name,
                    from_schema.name,
                    from_table.name,
                    from_column.name,
                    to_schema.name,
                    to_table.name,
                    to_column.name
             FROM sys.foreign_keys key_
             JOIN sys.foreign_key_columns part ON part.constraint_object_id = key_.object_id
             JOIN sys.objects from_table ON from_table.object_id = part.parent_object_id
             JOIN sys.schemas from_schema ON from_schema.schema_id = from_table.schema_id
             JOIN sys.columns from_column
               ON from_column.object_id = part.parent_object_id
              AND from_column.column_id = part.parent_column_id
             JOIN sys.objects to_table ON to_table.object_id = part.referenced_object_id
             JOIN sys.schemas to_schema ON to_schema.schema_id = to_table.schema_id
             JOIN sys.columns to_column
               ON to_column.object_id = part.referenced_object_id
              AND to_column.column_id = part.referenced_column_id
             WHERE @P1 IN (from_schema.name, to_schema.name)
             ORDER BY from_schema.name, from_table.name, key_.name, part.constraint_column_id";

#[derive(Debug, Default)]
struct ForeignKeyDefinition {
    id: i64,
    name: String,
    is_system_named: bool,
    columns: Vec<String>,
    to_schema: String,
    to_table: String,
    to_columns: Vec<String>,
    on_delete: String,
    on_update: String,
}

fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| quoted(name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn key_list(keys: &[(String, bool)]) -> String {
    keys.iter()
        .map(|(name, is_descending)| {
            let direction = if *is_descending { "DESC" } else { "ASC" };
            format!("{} {direction}", quoted(name))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn constraint_prefix(name: Option<&str>) -> String {
    name.map(|name| format!("CONSTRAINT {} ", quoted(name)))
        .unwrap_or_default()
}

fn render_column(column: &ColumnDefinition) -> String {
    let name = quoted(&column.name);
    if let Some(expression) = &column.computed {
        let mut line = format!("{name} AS {expression}");
        if column.is_persisted {
            line.push_str(" PERSISTED");
            if !column.is_nullable {
                line.push_str(" NOT NULL");
            }
        }
        return line;
    }
    let mut line = format!("{name} {}", column.data_type);
    if let Some(collation) = &column.collation {
        line.push_str(&format!(" COLLATE {collation}"));
    }
    if column.is_sparse {
        line.push_str(" SPARSE");
    }
    if let Some((seed, increment)) = &column.identity {
        line.push_str(&format!(" IDENTITY({seed},{increment})"));
    }
    line.push_str(if column.is_nullable {
        " NULL"
    } else {
        " NOT NULL"
    });
    if column.is_row_guid {
        line.push_str(" ROWGUIDCOL");
    }
    if let Some((name, expression)) = &column.default {
        line.push_str(&format!(
            " {}DEFAULT {expression}",
            constraint_prefix(name.as_deref())
        ));
    }
    line
}

fn render_foreign_key(key: &ForeignKeyDefinition) -> String {
    let name = (!key.is_system_named).then_some(key.name.as_str());
    let mut line = format!(
        "{}FOREIGN KEY ({}) REFERENCES {} ({})",
        constraint_prefix(name),
        quoted_list(&key.columns),
        qualified(&key.to_schema, &key.to_table),
        quoted_list(&key.to_columns)
    );
    for (event, action) in [("DELETE", &key.on_delete), ("UPDATE", &key.on_update)] {
        if !action.is_empty() && action != "NO_ACTION" {
            line.push_str(&format!(" ON {event} {}", action.replace('_', " ")));
        }
    }
    line
}

/// The statement for an index that stands on its own, or a comment saying there
/// is one that is not written out.
fn render_index(table: &str, index: &IndexDefinition) -> String {
    let name = quoted(&index.name);
    let filter = index
        .filter
        .as_ref()
        .map(|filter| format!(" WHERE {filter}"))
        .unwrap_or_default();
    match index.structure {
        IndexStructure::Clustered | IndexStructure::Nonclustered => {
            let unique = if index.is_unique { "UNIQUE " } else { "" };
            let included = if index.included.is_empty() {
                String::new()
            } else {
                format!(" INCLUDE ({})", quoted_list(&index.included))
            };
            format!(
                "CREATE {unique}{} INDEX {name} ON {table} ({}){included}{filter};",
                index.type_name,
                key_list(&index.keys)
            )
        }
        IndexStructure::ClusteredColumnstore => {
            format!("CREATE CLUSTERED COLUMNSTORE INDEX {name} ON {table};")
        }
        IndexStructure::NonclusteredColumnstore => format!(
            "CREATE NONCLUSTERED COLUMNSTORE INDEX {name} ON {table} ({}){filter};",
            quoted_list(&index.included)
        ),
        IndexStructure::Other => format!(
            "-- Not written out: index {} ({})",
            name.replace(['\r', '\n'], " "),
            index.type_name
        ),
    }
}

/// Puts the pieces the catalogue gave back together. Kept apart from the reading
/// so that what it writes can be checked without a server.
fn render_table_ddl(table: &TableDefinition) -> String {
    let qualified_name = qualified(&table.schema, &table.name);
    let mut lines: Vec<String> = table.columns.iter().map(render_column).collect();
    for index in &table.indexes {
        let kind = match index.role {
            IndexRole::PrimaryKey => "PRIMARY KEY",
            IndexRole::UniqueConstraint => "UNIQUE",
            IndexRole::Index => continue,
        };
        lines.push(format!(
            "{}{kind} {} ({})",
            constraint_prefix(index.constraint_name.as_deref()),
            index.type_name,
            key_list(&index.keys)
        ));
    }
    lines.extend(table.foreign_keys.iter().map(render_foreign_key));
    for (name, expression) in &table.checks {
        lines.push(format!(
            "{}CHECK {expression}",
            constraint_prefix(name.as_deref())
        ));
    }

    let mut ddl = format!(
        "CREATE TABLE {qualified_name} (\n  {}\n);\n",
        lines.join(",\n  ")
    );
    let standalone: Vec<String> = table
        .indexes
        .iter()
        .filter(|index| index.role == IndexRole::Index)
        .map(|index| render_index(&qualified_name, index))
        .collect();
    if !standalone.is_empty() {
        ddl.push('\n');
        ddl.push_str(&standalone.join("\n"));
        ddl.push('\n');
    }
    ddl
}

fn grant_text(state: &str, permission: &str, class: &str, target: Option<&str>) -> String {
    let (verb, suffix) = match state {
        "GRANT_WITH_GRANT_OPTION" => ("GRANT", " WITH GRANT OPTION"),
        other => (other, ""),
    };
    let target = match (class, target) {
        ("DATABASE", _) => String::new(),
        ("OBJECT_OR_COLUMN", Some(target)) => format!(" ON {target}"),
        (class, Some(target)) => format!(" ON {class}::{target}"),
        (class, None) => format!(" ON {class}"),
    };
    format!("{verb} {permission}{target}{suffix}")
}

fn truncate_table_sql(schema: &str, table: &str) -> String {
    format!(
        "-- name: TruncateTable :exec\nTRUNCATE TABLE {}",
        qualified(schema, table)
    )
}

fn drop_table_sql(schema: &str, table: &str) -> String {
    format!(
        "-- name: DropTable :exec\nDROP TABLE {}",
        qualified(schema, table)
    )
}

impl MssqlProvider {
    /// A provider that connects when it is first asked something. `password`
    /// replaces the one in `config`.
    pub fn new(config: ConnectionConfig, password: Option<String>) -> Self {
        let password = password.unwrap_or_else(|| config.password.clone());
        Self {
            config,
            password,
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

    async fn open_connection(&self) -> Result<ServerConnection> {
        let mut driver = driver_config(&self.config, &self.password);
        let mut host = self.config.host.clone();
        let mut port = self.config.port;
        for _ in 0..=MAX_REDIRECTS {
            let socket =
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
                    .await
                    .context("Timed out connecting to SQL Server")?
                    .context("Failed to connect to SQL Server")?;
            socket
                .set_nodelay(true)
                .context("Failed to set up the connection to SQL Server")?;
            match Client::connect(driver.clone(), socket.compat_write()).await {
                Ok(mut client) => {
                    let rows = fetch(&mut client, "SELECT @@SPID", &[])
                        .await
                        .map_err(driver_error)
                        .context("Failed to read the session's number")?;
                    let session_id = rows
                        .first()
                        .and_then(|row| number_at(row, 0))
                        .context("The server did not tell the session's number")?;
                    return Ok(ServerConnection {
                        client,
                        session_id,
                        last_used: Instant::now(),
                        implicit_transactions: false,
                    });
                }
                Err(tiberius::error::Error::Routing {
                    host: next_host,
                    port: next_port,
                }) => {
                    // The address may name an instance after a backslash; the
                    // port already leads to it.
                    host = match next_host.split_once('\\') {
                        Some((machine, _)) => machine.to_string(),
                        None => next_host,
                    };
                    port = next_port;
                    driver.host(&host);
                    driver.port(port);
                }
                Err(error) => {
                    return Err(driver_error(error)).context("Failed to connect to SQL Server");
                }
            }
        }
        anyhow::bail!("SQL Server kept redirecting the connection to another address")
    }

    async fn open_catalogue_connection(&self) -> Result<ServerConnection> {
        let mut connection = self.open_connection().await?;
        fetch(&mut connection.client, CATALOGUE_SESSION_SETTINGS, &[])
            .await
            .map_err(driver_error)
            .context("Failed to set up the connection to SQL Server")?;
        Ok(connection)
    }

    /// Reads the catalogue, once more on a new connection where the kept one
    /// turns out to be dead.
    async fn read_catalogue(&self, sql: &str, parameters: &[&dyn ToSql]) -> Result<Vec<Row>> {
        let mut slot = self.catalogue.lock().await;
        if let Some(mut connection) = slot.take() {
            match fetch(&mut connection.client, sql, parameters).await {
                Ok(rows) => {
                    *slot = Some(connection);
                    return Ok(rows);
                }
                Err(error) if leaves_the_connection_usable(&error) => {
                    *slot = Some(connection);
                    return Err(driver_error(error));
                }
                Err(error) => log::info!("reconnecting to SQL Server: {error:#}"),
            }
        }
        let mut connection = self.open_catalogue_connection().await?;
        let answer = fetch(&mut connection.client, sql, parameters).await;
        if answer
            .as_ref()
            .err()
            .is_none_or(leaves_the_connection_usable)
        {
            *slot = Some(connection);
        }
        answer.map_err(driver_error)
    }

    /// Runs a statement that changes something, and so must not be sent twice.
    /// The connection is asked to answer first instead.
    async fn change_schema(&self, sql: &str, parameters: &[&dyn ToSql]) -> Result<()> {
        self.ping().await?;
        let mut slot = self.catalogue.lock().await;
        let mut connection = match slot.take() {
            Some(connection) => connection,
            None => self.open_catalogue_connection().await?,
        };
        let answer = fetch(&mut connection.client, sql, parameters).await;
        if answer
            .as_ref()
            .err()
            .is_none_or(leaves_the_connection_usable)
        {
            *slot = Some(connection);
        }
        answer.map_err(driver_error)?;
        Ok(())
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

    /// Asks the session what it was left with and remembers it. Answers how many
    /// rows the last statement touched, or nothing where the connection is gone.
    async fn settle(&self, connection: &mut ServerConnection) -> Option<u64> {
        match tokio::time::timeout(CONTROL_TIMEOUT, read_status(&mut connection.client)).await {
            Ok(Ok(Some(status))) => {
                connection.implicit_transactions = status.implicit_transactions;
                self.note_transaction(status.transaction_is_open);
                Some(status.rows_affected)
            }
            Ok(Ok(None)) => Some(0),
            Ok(Err(error)) => {
                log::warn!("reading the state of the session: {error:#}");
                None
            }
            Err(_) => {
                log::warn!("reading the state of the session timed out");
                None
            }
        }
    }

    /// Runs the reader's own statement on the console's session, and answers how
    /// many rows it touched.
    async fn run_in_console(&self, sql: &str, consumer: &mut dyn BatchConsumer) -> Result<u64> {
        let arrival = self.statements.arrive();
        let mut console = self.lend_console().await;
        let running = self.statements.start(arrival)?;
        let mut connection = console.take().await?;
        let registration = self
            .interruptible
            .register(running.tag(), connection.session_id);
        // A cancel that came while the connection was being opened found no
        // session to stop, so the statement must not be sent at all.
        if running.was_cancelled() {
            console.put_back(connection);
            return Err(StatementCancelled.into());
        }

        let had_a_transaction = self.transaction_open_since().is_some();
        let explained = explained_statement(sql);
        let is_a_plain_read = is_a_plain_read(sql);
        let mut end = match explained {
            Some(statement) => {
                let batch = prefixed_statement(statement, Some(running.tag()));
                explain(
                    &mut connection.client,
                    &batch,
                    &registration.requests,
                    consumer,
                )
                .await
            }
            None => {
                // Interrupting ends the session where it goes wrong, which is
                // not worth risking a transaction for: its rows are read out.
                let may_cut_short = is_a_plain_read && !had_a_transaction;
                let batch = prefixed_statement(sql, Some(running.tag()));
                run_batch(
                    &mut connection.client,
                    &batch,
                    &registration.requests,
                    may_cut_short,
                    consumer,
                )
                .await
            }
        };

        let left_no_trace =
            end.result.is_ok() && is_a_plain_read && !connection.implicit_transactions;
        let mut rows_affected = 0;
        if end.connection_is_usable && !left_no_trace {
            match self.settle(&mut connection).await {
                Some(count) => rows_affected = count,
                None => end.connection_is_usable = false,
            }
        }
        let lost_the_transaction = had_a_transaction && !end.connection_is_usable;
        if end.connection_is_usable {
            console.put_back(connection);
        }

        match end.result {
            Ok(()) => Ok(rows_affected),
            Err(error) => {
                let error = if running.was_cancelled() {
                    StatementCancelled.into()
                } else {
                    error
                };
                Err(if lost_the_transaction {
                    error.context(
                        "The connection was closed, and the open transaction was rolled back",
                    )
                } else {
                    error
                })
            }
        }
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

    async fn end_session(&self, target: &StopTarget) -> Result<Interrupted> {
        let answer = self.kill(target).await;
        if matches!(answer, Ok(Interrupted::NothingRunning)) {
            return answer;
        }
        if target.stop.try_send(StopRequest::Abandon).is_err() {
            log::debug!("the statement ended while its session was being ended");
        }
        answer.context(
            "The server did not end the session, so its connection was closed instead. The \
             server may go on with the statement until it notices",
        )
    }

    async fn kill(&self, target: &StopTarget) -> Result<Interrupted> {
        let mut control = tokio::time::timeout(CONTROL_TIMEOUT, self.open_connection())
            .await
            .context("Timed out opening a connection to end the session")?
            .context("Failed to open a connection to end the session")?;
        // Opening it took time, and the session may have gone on to something
        // else since.
        if self.interruptible.find(&target.tag).is_none() {
            close(control).await;
            return Ok(Interrupted::NothingRunning);
        }
        let kill = kill_statement(target.session_id);
        let answer =
            tokio::time::timeout(CONTROL_TIMEOUT, fetch(&mut control.client, &kill, &[])).await;
        close(control).await;
        match answer.context("Timed out asking the server to end the session")? {
            Ok(_) => Ok(Interrupted::Requested),
            Err(error) if error.code() == Some(NOT_AN_ACTIVE_SESSION) => {
                Ok(Interrupted::NothingRunning)
            }
            Err(error) => Err(driver_error(error)).context(
                "Ending a session needs the ALTER ANY CONNECTION permission, or KILL DATABASE \
                 CONNECTION on Azure SQL Database",
            ),
        }
    }

    async fn read_columns(&self, schema: &str, table: &str) -> Result<Vec<ColumnDefinition>> {
        let sql = format!(
            "-- name: GetTableColumnsForDDL :many
             SELECT column_.name,
                    {TYPE_COLUMNS},
                    CASE WHEN type_.is_user_defined = 0
                          AND column_.collation_name <>
                              CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128))
                         THEN column_.collation_name END,
                    column_.is_nullable,
                    CAST(identity_.seed_value AS nvarchar(50)),
                    CAST(identity_.increment_value AS nvarchar(50)),
                    computed.definition,
                    computed.is_persisted,
                    CASE WHEN default_.is_system_named = 0 THEN default_.name END,
                    default_.definition,
                    column_.is_sparse,
                    column_.is_rowguidcol
             FROM sys.columns column_
             JOIN sys.objects object_ ON object_.object_id = column_.object_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             JOIN sys.types type_ ON type_.user_type_id = column_.user_type_id
             JOIN sys.schemas type_schema ON type_schema.schema_id = type_.schema_id
             LEFT JOIN sys.identity_columns identity_
                    ON identity_.object_id = column_.object_id
                   AND identity_.column_id = column_.column_id
             LEFT JOIN sys.computed_columns computed
                    ON computed.object_id = column_.object_id
                   AND computed.column_id = column_.column_id
             LEFT JOIN sys.default_constraints default_
                    ON default_.object_id = column_.default_object_id
             WHERE schema_.name = @P1 AND object_.name = @P2 AND object_.type = 'U'
             ORDER BY column_.column_id"
        );
        let rows = self
            .read_catalogue(&sql, &[&schema, &table])
            .await
            .context("Failed to read the table's columns")?;
        Ok(rows
            .iter()
            .map(|row| ColumnDefinition {
                name: name_at(row, 0),
                data_type: StoredType::read(row, 1).render(),
                collation: text_at(row, 6),
                is_nullable: flag_at(row, 7),
                identity: text_at(row, 8).zip(text_at(row, 9)),
                computed: text_at(row, 10),
                is_persisted: flag_at(row, 11),
                default: text_at(row, 13).map(|definition| (text_at(row, 12), definition)),
                is_sparse: flag_at(row, 14),
                is_row_guid: flag_at(row, 15),
            })
            .collect())
    }

    async fn read_indexes(&self, schema: &str, table: &str) -> Result<Vec<IndexDefinition>> {
        let rows = self
            .read_catalogue(
                "-- name: GetTableIndexes :many
             SELECT CAST(index_.index_id AS int),
                    index_.name,
                    CASE WHEN key_.is_system_named = 0 THEN key_.name END,
                    index_.is_primary_key,
                    index_.is_unique_constraint,
                    CAST(index_.type AS int),
                    index_.type_desc,
                    index_.is_unique,
                    index_.filter_definition,
                    column_.name,
                    CAST(part.key_ordinal AS int),
                    part.is_descending_key,
                    part.is_included_column
             FROM sys.indexes index_
             JOIN sys.objects object_ ON object_.object_id = index_.object_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             LEFT JOIN sys.key_constraints key_
                    ON key_.parent_object_id = index_.object_id
                   AND key_.unique_index_id = index_.index_id
             LEFT JOIN sys.index_columns part
                    ON part.object_id = index_.object_id
                   AND part.index_id = index_.index_id
             LEFT JOIN sys.columns column_
                    ON column_.object_id = part.object_id
                   AND column_.column_id = part.column_id
             WHERE schema_.name = @P1
               AND object_.name = @P2
               AND index_.type > 0
               AND index_.is_hypothetical = 0
             ORDER BY index_.index_id, part.key_ordinal, part.index_column_id",
                &[&schema, &table],
            )
            .await
            .context("Failed to read the table's indexes")?;

        let mut indexes: Vec<IndexDefinition> = Vec::new();
        for row in &rows {
            let id = number_at(row, 0).unwrap_or_default();
            if indexes.last().is_none_or(|index| index.id != id) {
                indexes.push(IndexDefinition {
                    id,
                    name: name_at(row, 1),
                    constraint_name: text_at(row, 2),
                    role: if flag_at(row, 3) {
                        IndexRole::PrimaryKey
                    } else if flag_at(row, 4) {
                        IndexRole::UniqueConstraint
                    } else {
                        IndexRole::Index
                    },
                    structure: IndexStructure::from_catalogue(
                        number_at(row, 5).unwrap_or_default(),
                    ),
                    type_name: name_at(row, 6),
                    is_unique: flag_at(row, 7),
                    filter: text_at(row, 8),
                    keys: Vec::new(),
                    included: Vec::new(),
                });
            }
            let (Some(index), Some(column)) = (indexes.last_mut(), text_at(row, 9)) else {
                continue;
            };
            if number_at(row, 10).unwrap_or_default() > 0 {
                index.keys.push((column, flag_at(row, 11)));
            } else if flag_at(row, 12) || index.structure == IndexStructure::Other {
                index.included.push(column);
            }
        }
        Ok(indexes)
    }

    async fn read_foreign_keys(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ForeignKeyDefinition>> {
        let rows = self
            .read_catalogue(
                "-- name: GetTableForeignKeys :many
             SELECT key_.object_id,
                    key_.name,
                    key_.is_system_named,
                    from_column.name,
                    to_schema.name,
                    to_table.name,
                    to_column.name,
                    key_.delete_referential_action_desc,
                    key_.update_referential_action_desc
             FROM sys.foreign_keys key_
             JOIN sys.objects object_ ON object_.object_id = key_.parent_object_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             JOIN sys.foreign_key_columns part ON part.constraint_object_id = key_.object_id
             JOIN sys.columns from_column
               ON from_column.object_id = part.parent_object_id
              AND from_column.column_id = part.parent_column_id
             JOIN sys.objects to_table ON to_table.object_id = part.referenced_object_id
             JOIN sys.schemas to_schema ON to_schema.schema_id = to_table.schema_id
             JOIN sys.columns to_column
               ON to_column.object_id = part.referenced_object_id
              AND to_column.column_id = part.referenced_column_id
             WHERE schema_.name = @P1 AND object_.name = @P2
             ORDER BY key_.name, part.constraint_column_id",
                &[&schema, &table],
            )
            .await
            .context("Failed to read the table's foreign keys")?;

        let mut keys: Vec<ForeignKeyDefinition> = Vec::new();
        for row in &rows {
            let id = number_at(row, 0).unwrap_or_default();
            if keys.last().is_none_or(|key| key.id != id) {
                keys.push(ForeignKeyDefinition {
                    id,
                    name: name_at(row, 1),
                    is_system_named: flag_at(row, 2),
                    to_schema: name_at(row, 4),
                    to_table: name_at(row, 5),
                    on_delete: name_at(row, 7),
                    on_update: name_at(row, 8),
                    ..ForeignKeyDefinition::default()
                });
            }
            if let Some(key) = keys.last_mut() {
                key.columns.push(name_at(row, 3));
                key.to_columns.push(name_at(row, 6));
            }
        }
        Ok(keys)
    }

    /// Name, expression, and whether the server made the name up.
    async fn read_checks(&self, schema: &str, table: &str) -> Result<Vec<(String, String, bool)>> {
        let rows = self
            .read_catalogue(
                "-- name: GetTableCheckConstraints :many
             SELECT check_.name, check_.definition, check_.is_system_named
             FROM sys.check_constraints check_
             JOIN sys.objects object_ ON object_.object_id = check_.parent_object_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             WHERE schema_.name = @P1 AND object_.name = @P2
             ORDER BY check_.name",
                &[&schema, &table],
            )
            .await
            .context("Failed to read the table's check constraints")?;
        Ok(rows
            .iter()
            .map(|row| (name_at(row, 0), name_at(row, 1), flag_at(row, 2)))
            .collect())
    }
}

/// Asks how `batch` would run, without running it. The session must not be left
/// describing statements: the reader's next one would silently do nothing.
async fn explain(
    client: &mut SqlClient,
    batch: &str,
    requests: &Receiver<StopRequest>,
    consumer: &mut dyn BatchConsumer,
) -> BatchEnd {
    if let Err(error) = fetch(client, "SET SHOWPLAN_XML ON", &[]).await {
        return BatchEnd {
            connection_is_usable: leaves_the_connection_usable(&error),
            result: Err(driver_error(error)),
        };
    }
    let mut end = run_batch(client, batch, requests, false, consumer).await;
    if end.connection_is_usable
        && let Err(error) = fetch(client, "SET SHOWPLAN_XML OFF", &[]).await
    {
        log::warn!("leaving the mode that describes statements: {error:#}");
        end.connection_is_usable = false;
    }
    end
}

#[async_trait]
impl DbProvider for MssqlProvider {
    async fn ping(&self) -> Result<()> {
        self.read_catalogue("SELECT 1", &[])
            .await
            .context("Ping failed")?;
        Ok(())
    }

    /// The schemas of the connected database, as for PostgreSQL: a name written
    /// `[schema].[table]` then means the same to the interface and to the server.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListSchemas :many
             SELECT schema_.name
             FROM sys.schemas schema_
             WHERE schema_.name NOT IN (
                       'sys', 'INFORMATION_SCHEMA', 'guest',
                       'db_owner', 'db_accessadmin', 'db_securityadmin', 'db_ddladmin',
                       'db_backupoperator', 'db_datareader', 'db_datawriter',
                       'db_denydatareader', 'db_denydatawriter'
                   )
             ORDER BY schema_.name",
                &[],
            )
            .await
            .context("Failed to list schemas")?;
        Ok(rows
            .iter()
            .map(|row| DatabaseInfo {
                name: name_at(row, 0),
            })
            .collect())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListTables :many
             SELECT object_.name, CASE WHEN object_.type = 'V' THEN 1 ELSE 0 END
             FROM sys.objects object_
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             WHERE schema_.name = @P1
               AND object_.type IN ('U', 'V')
               AND object_.is_ms_shipped = 0
             ORDER BY object_.name",
                &[&schema],
            )
            .await
            .context("Failed to list tables")?;
        Ok(rows
            .iter()
            .map(|row| TableInfo {
                name: name_at(row, 0),
                kind: if flag_at(row, 1) {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn describe_table(&self, schema: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let rows = self
            .read_catalogue(
                &describe_columns_query("DescribeTable", true),
                &[&schema, &table],
            )
            .await
            .context("Failed to describe table")?;
        Ok(rows
            .iter()
            .map(|row| {
                let (_, column) = described_column(row);
                column
            })
            .collect())
    }

    async fn describe_database(
        &self,
        schema: &str,
        _tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let rows = self
            .read_catalogue(&describe_columns_query("DescribeSchema", false), &[&schema])
            .await
            .context("Failed to describe the schema")?;
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in &rows {
            let (table, column) = described_column(row);
            columns.entry(table).or_default().push(column);
        }
        Ok(columns)
    }

    /// The schema is not used: SQL Server has no setting that makes a session
    /// look names up in another schema, so the statement has to spell it out.
    async fn execute_query(&self, _schema: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = self.run_in_console(sql, &mut grid).await?;
        Ok(grid.into_result(rows_affected, start))
    }

    /// SQL Server has no read-only transaction. What passes the check runs in a
    /// transaction that is never committed, on a connection of its own.
    async fn execute_read_only(&self, _schema: &str, query: &str) -> Result<QueryResult> {
        check_reads_only(query, Comments::Keep)?;
        let mut connection = self
            .open_connection()
            .await
            .context("Failed to open a read-only connection to SQL Server")?;
        fetch(&mut connection.client, "BEGIN TRANSACTION", &[])
            .await
            .map_err(driver_error)
            .context("Failed to open the transaction for a read-only query")?;

        let start = Instant::now();
        let mut grid = GridRows::default();
        let (_never_stopped, requests) = smol::channel::unbounded();
        let end = run_batch(
            &mut connection.client,
            &prefixed_statement(query, None),
            &requests,
            true,
            &mut grid,
        )
        .await;
        if end.connection_is_usable {
            // Dropping the connection rolls back as well, so a failure here
            // leaves nothing behind.
            let rollback = fetch(
                &mut connection.client,
                "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
                &[],
            )
            .await;
            match rollback {
                Ok(_) => close(connection).await,
                Err(error) => log::warn!("rolling back a read-only query: {error:#}"),
            }
        }
        end.result?;
        Ok(grid.into_result(0, start))
    }

    /// The check of the text is the guard: SQL Server has nothing read-only to run
    /// a statement in, and a sequence keeps its new value whatever is rolled back.
    async fn execute_guarded(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        check_console_reads_only(sql)?;
        self.execute_query(schema, sql).await
    }

    async fn execute_guarded_streaming(
        &self,
        schema: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        check_console_reads_only(sql)?;
        self.execute_query_streaming(schema, sql, sink).await
    }

    async fn execute_query_streaming(
        &self,
        _schema: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut exported = ExportedRows {
            sink,
            width: 0,
            row_count: 0,
        };
        self.run_in_console(sql, &mut exported).await?;
        if exported.width == 0 {
            exported.sink.write_columns(&[])?;
        }
        Ok(exported.row_count)
    }

    fn holds_transactions(&self) -> bool {
        true
    }

    /// `abandoned_after` has nothing to go to: SQL Server has no limit on how
    /// long a session may sit in a transaction. It does roll one back when its
    /// connection closes, which is what happens when the editor dies.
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
        let mut connection = console.take().await?;
        match fetch(&mut connection.client, "BEGIN TRANSACTION", &[]).await {
            Ok(_) => {
                self.note_transaction(true);
                console.put_back(connection);
                Ok(())
            }
            Err(error) => {
                if leaves_the_connection_usable(&error) {
                    console.put_back(connection);
                }
                Err(driver_error(error)).context("Failed to begin the transaction")
            }
        }
    }

    async fn commit_transaction(&self) -> Result<()> {
        let mut console = self.lend_console().await;
        anyhow::ensure!(
            self.transaction_open_since().is_some(),
            "no transaction is open on this connection"
        );
        let mut connection = console.take().await?;
        // Transactions only count up when nested. A single `COMMIT` over two
        // `BEGIN`s keeps nothing yet.
        let commit = "WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION";
        match fetch(&mut connection.client, commit, &[]).await {
            Ok(_) => {
                self.note_transaction(false);
                console.put_back(connection);
                Ok(())
            }
            Err(error) => {
                if leaves_the_connection_usable(&error)
                    && self.settle(&mut connection).await.is_some()
                {
                    console.put_back(connection);
                }
                Err(driver_error(error)).context("Failed to commit the transaction")
            }
        }
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let mut console = self.lend_console().await;
        if self.transaction_open_since().is_none() {
            return Ok(());
        }
        // A connection that is gone took the transaction with it, which is all
        // that was asked for.
        let Ok(mut connection) = console.take().await else {
            return Ok(());
        };
        let rollback = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION";
        match fetch(&mut connection.client, rollback, &[]).await {
            Ok(_) => {
                self.note_transaction(false);
                console.put_back(connection);
            }
            Err(error) => {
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

    /// The first request is an attention on the statement's own connection,
    /// which needs no permission. The second is a `KILL`, which does: an account
    /// without it gets an error, and the connection is closed instead.
    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let Some(target) = self.session_running(&running.tag).await else {
            return Ok(Interrupted::NothingRunning);
        };
        match how {
            Interrupt::Statement => Ok(match target.stop.try_send(StopRequest::Attention) {
                Ok(()) => Interrupted::Requested,
                Err(_) => Interrupted::NothingRunning,
            }),
            Interrupt::Session => self.end_session(&target).await,
        }
    }

    async fn get_table_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let rows = self
            .read_catalogue(
                "-- name: FindTableForDDL :one
             SELECT schema_.name,
                    object_.name,
                    CASE WHEN object_.type = 'V' THEN 1 ELSE 0 END,
                    module.definition
             FROM sys.objects object_
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             LEFT JOIN sys.sql_modules module ON module.object_id = object_.object_id
             WHERE schema_.name = @P1 AND object_.name = @P2 AND object_.type IN ('U', 'V')",
                &[&schema, &table],
            )
            .await
            .context("Failed to look up the table")?;
        let Some(found) = rows.first() else {
            anyhow::bail!(
                "there is no table {} in this database",
                qualified(schema, table)
            );
        };
        let (stored_schema, stored_name) = (name_at(found, 0), name_at(found, 1));
        if flag_at(found, 2) {
            let definition = text_at(found, 3).with_context(|| {
                format!(
                    "the server does not show the definition of {}: it is encrypted, or the \
                     account lacks the VIEW DEFINITION permission",
                    qualified(&stored_schema, &stored_name)
                )
            })?;
            return Ok(format!("{}\n", definition.trim_end()));
        }

        let definition = TableDefinition {
            columns: self.read_columns(&stored_schema, &stored_name).await?,
            indexes: self.read_indexes(&stored_schema, &stored_name).await?,
            foreign_keys: self.read_foreign_keys(&stored_schema, &stored_name).await?,
            checks: self
                .read_checks(&stored_schema, &stored_name)
                .await?
                .into_iter()
                .map(|(name, expression, is_system_named)| {
                    ((!is_system_named).then_some(name), expression)
                })
                .collect(),
            schema: stored_schema,
            name: stored_name,
        };
        Ok(render_table_ddl(&definition))
    }

    async fn get_database_ddl(&self, schema: &str) -> Result<String> {
        let rows = self
            .read_catalogue(
                "-- name: GetSchemaOwner :one
             SELECT schema_.name, owner_.name
             FROM sys.schemas schema_
             LEFT JOIN sys.database_principals owner_
                    ON owner_.principal_id = schema_.principal_id
             WHERE schema_.name = @P1",
                &[&schema],
            )
            .await
            .context("Failed to query schema metadata")?;
        let Some(found) = rows.first() else {
            anyhow::bail!("there is no schema {} in this database", quoted(schema));
        };
        let authorization = text_at(found, 1)
            .map(|owner| format!(" AUTHORIZATION {}", quoted(&owner)))
            .unwrap_or_default();
        Ok(format!(
            "CREATE SCHEMA {}{authorization};\n",
            quoted(&name_at(found, 0))
        ))
    }

    async fn list_views(&self, schema: &str) -> Result<Vec<String>> {
        let rows = self
            .read_catalogue(
                "-- name: ListViews :many
             SELECT view_.name
             FROM sys.views view_
             JOIN sys.schemas schema_ ON schema_.schema_id = view_.schema_id
             WHERE schema_.name = @P1 AND view_.is_ms_shipped = 0
             ORDER BY view_.name",
                &[&schema],
            )
            .await
            .context("Failed to list views")?;
        Ok(rows.iter().map(|row| name_at(row, 0)).collect())
    }

    async fn list_indexes(&self, schema: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let mut indexes: Vec<IndexInfo> = self
            .read_indexes(schema, table)
            .await?
            .into_iter()
            .map(|index| IndexInfo {
                name: index.name,
                columns: if index.keys.is_empty() {
                    index.included
                } else {
                    index.keys.into_iter().map(|(column, _)| column).collect()
                },
                unique: index.is_unique,
                index_type: index.type_name,
            })
            .collect();
        indexes.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(indexes)
    }

    async fn list_foreign_keys(&self, schema: &str, table: &str) -> Result<Vec<FkInfo>> {
        let keys = self.read_foreign_keys(schema, table).await?;
        Ok(keys
            .into_iter()
            .flat_map(|key| {
                let to_table = if key.to_schema.eq_ignore_ascii_case(schema) {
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

    async fn list_keys_between_tables(&self, schema: &str) -> Result<Vec<ForeignKey>> {
        let rows = self
            .read_catalogue(KEYS_BETWEEN_TABLES_QUERY, &[&schema])
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(ForeignKey::from_lines(rows.iter().map(|row| ForeignKey {
            name: name_at(row, 0),
            from_database: name_at(row, 1),
            from_table: name_at(row, 2),
            to_database: name_at(row, 4),
            to_table: name_at(row, 5),
            columns: vec![(name_at(row, 3), name_at(row, 6))],
        })))
    }

    async fn list_check_constraints(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        Ok(self
            .read_checks(schema, table)
            .await?
            .into_iter()
            .map(|(name, expression, _)| CheckConstraintInfo { name, expression })
            .collect())
    }

    async fn list_procedures(&self, schema: &str) -> Result<Vec<ProcedureInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListProcedures :many
             SELECT object_.name,
                    CASE WHEN object_.type IN ('P', 'PC') THEN 1 ELSE 0 END,
                    module.definition
             FROM sys.objects object_
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             LEFT JOIN sys.sql_modules module ON module.object_id = object_.object_id
             WHERE schema_.name = @P1
               AND object_.type IN ('P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT', 'AF')
               AND object_.is_ms_shipped = 0
             ORDER BY 2, object_.name",
                &[&schema],
            )
            .await
            .context("Failed to list procedures")?;
        Ok(rows
            .iter()
            .map(|row| ProcedureInfo {
                name: name_at(row, 0),
                kind: if flag_at(row, 1) {
                    ProcedureKind::Procedure
                } else {
                    ProcedureKind::Function
                },
                definition: text_at(row, 2),
            })
            .collect())
    }

    async fn list_triggers(&self, schema: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListTriggers :many
             SELECT trigger_.name,
                    event_.type_desc,
                    trigger_.is_instead_of_trigger,
                    object_.name,
                    module.definition
             FROM sys.triggers trigger_
             JOIN sys.objects object_ ON object_.object_id = trigger_.parent_id
             JOIN sys.schemas schema_ ON schema_.schema_id = object_.schema_id
             JOIN sys.trigger_events event_ ON event_.object_id = trigger_.object_id
             LEFT JOIN sys.sql_modules module ON module.object_id = trigger_.object_id
             WHERE schema_.name = @P1 AND object_.name = @P2
             ORDER BY trigger_.name, event_.type",
                &[&schema, &table],
            )
            .await
            .context("Failed to list triggers")?;

        let mut triggers: Vec<TriggerInfo> = Vec::new();
        for row in &rows {
            let name = name_at(row, 0);
            let event = name_at(row, 1);
            if let Some(trigger) = triggers.last_mut()
                && trigger.name == name
            {
                trigger.event.push_str(", ");
                trigger.event.push_str(&event);
                continue;
            }
            triggers.push(TriggerInfo {
                name,
                event,
                timing: if flag_at(row, 2) {
                    "INSTEAD OF"
                } else {
                    "AFTER"
                }
                .to_string(),
                table_name: name_at(row, 3),
                definition: text_at(row, 4),
            });
        }
        Ok(triggers)
    }

    async fn list_sequences(&self, schema: &str) -> Result<Vec<SequenceInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListSequences :many
             SELECT sequence_.name,
                    TRY_CAST(sequence_.current_value AS bigint),
                    TRY_CAST(sequence_.increment AS bigint)
             FROM sys.sequences sequence_
             JOIN sys.schemas schema_ ON schema_.schema_id = sequence_.schema_id
             WHERE schema_.name = @P1
             ORDER BY sequence_.name",
                &[&schema],
            )
            .await
            .context("Failed to list sequences")?;
        Ok(rows
            .iter()
            .map(|row| SequenceInfo {
                name: name_at(row, 0),
                current_value: number_at(row, 1),
                increment: number_at(row, 2),
            })
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let users = self
            .read_catalogue(
                "-- name: ListUsers :many
             SELECT principal.name
             FROM sys.database_principals principal
             WHERE principal.type NOT IN ('R', 'A')
               AND principal.name NOT IN ('sys', 'INFORMATION_SCHEMA')
             ORDER BY principal.name",
                &[],
            )
            .await
            .context("Failed to list users")?;
        let roles = self
            .read_catalogue(
                "-- name: ListRoleMembers :many
             SELECT member.name, role_.name
             FROM sys.database_role_members membership
             JOIN sys.database_principals member
               ON member.principal_id = membership.member_principal_id
             JOIN sys.database_principals role_
               ON role_.principal_id = membership.role_principal_id
             ORDER BY member.name, role_.name",
                &[],
            )
            .await
            .context("Failed to list the users' roles")?;
        let permissions = self
            .read_catalogue(
                "-- name: ListUserPermissions :many
             SELECT principal.name,
                    permission_.state_desc,
                    permission_.permission_name,
                    permission_.class_desc,
                    CASE permission_.class
                         WHEN 1 THEN QUOTENAME(OBJECT_SCHEMA_NAME(permission_.major_id)) + '.'
                                     + QUOTENAME(OBJECT_NAME(permission_.major_id))
                         WHEN 3 THEN QUOTENAME(SCHEMA_NAME(permission_.major_id))
                    END
             FROM sys.database_permissions permission_
             JOIN sys.database_principals principal
               ON principal.principal_id = permission_.grantee_principal_id
             WHERE principal.type NOT IN ('R', 'A')
             ORDER BY principal.name, permission_.class, permission_.permission_name",
                &[],
            )
            .await
            .context("Failed to list the users' permissions")?;

        let mut grants: HashMap<String, Vec<String>> = HashMap::new();
        for row in &roles {
            let member = name_at(row, 0);
            let grant = format!(
                "ALTER ROLE {} ADD MEMBER {}",
                quoted(&name_at(row, 1)),
                quoted(&member)
            );
            grants.entry(member).or_default().push(grant);
        }
        for row in &permissions {
            let grant = grant_text(
                &name_at(row, 1),
                &name_at(row, 2),
                &name_at(row, 3),
                text_at(row, 4).as_deref(),
            );
            grants.entry(name_at(row, 0)).or_default().push(grant);
        }
        Ok(users
            .iter()
            .map(|row| {
                let name = name_at(row, 0);
                UserInfo {
                    grants: grants.remove(&name).unwrap_or_default(),
                    name,
                    host: String::new(),
                }
            })
            .collect())
    }

    async fn truncate_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(&truncate_table_sql(schema, table), &[])
            .await
            .context("Failed to truncate table")
    }

    async fn drop_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(&drop_table_sql(schema, table), &[])
            .await
            .context("Failed to drop table")
    }

    async fn rename_table(&self, schema: &str, old_name: &str, new_name: &str) -> Result<()> {
        // The old name is parsed as SQL would be, so it is quoted. The new one is
        // taken literally: brackets would become part of it.
        let old_name = qualified(schema, old_name);
        self.change_schema(
            "-- name: RenameTable :exec
             EXEC sys.sp_rename @objname = @P1, @newname = @P2, @objtype = 'OBJECT'",
            &[&old_name, &new_name],
        )
        .await
        .context("Failed to rename table")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_only::is_refusal;
    use tiberius::Uuid;
    use tiberius::time::{Date, Time};

    #[test]
    fn keys_are_read_for_a_whole_schema_with_their_columns_in_pairs() {
        for part in [
            "@P1 IN (from_schema.name, to_schema.name)",
            "from_column.column_id = part.parent_column_id",
            "to_column.column_id = part.referenced_column_id",
        ] {
            assert!(KEYS_BETWEEN_TABLES_QUERY.contains(part), "{part}");
        }
    }

    fn refuses(query: &str) -> bool {
        match check_reads_only(query, Comments::Keep) {
            Ok(()) => false,
            Err(error) => {
                assert!(is_refusal(&error), "{error:#}");
                true
            }
        }
    }

    fn shown(value: ColumnData<'static>) -> Option<String> {
        cell_text(ColumnType::Null, &value)
    }

    fn key(name: &str) -> (String, bool) {
        (name.to_string(), false)
    }

    #[test]
    fn a_closing_bracket_in_a_name_cannot_end_the_quoting() {
        assert_eq!(quoted("orders"), "[orders]");
        assert_eq!(quoted("a[b"), "[a[b]");
        assert_eq!(quoted("x]; DROP TABLE t --"), "[x]]; DROP TABLE t --]");
        assert_eq!(qualified("s]1", "t"), "[s]]1].[t]");
    }

    #[test]
    fn statements_on_a_table_quote_both_names() {
        assert_eq!(
            truncate_table_sql("sales", "or]ders"),
            "-- name: TruncateTable :exec\nTRUNCATE TABLE [sales].[or]]ders]"
        );
        assert_eq!(
            drop_table_sql("sales", "orders"),
            "-- name: DropTable :exec\nDROP TABLE [sales].[orders]"
        );
    }

    #[test]
    fn plain_reads_pass_the_guard() {
        for query in [
            "SELECT TOP (5) * FROM [dbo].[update]",
            "select 1;",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "SELECT 'DROP TABLE t; --' AS note",
            "SELECT 'C:\\temp' AS path",
            "SELECT [it's], [a]]b] FROM t",
            "SELECT * FROM a CROSS APPLY b(a.id)",
            "SELECT * FROM a OUTER APPLY (SELECT 1 AS n) x",
        ] {
            assert!(!refuses(query), "refused: {query}");
        }
    }

    #[test]
    fn whatever_is_not_a_read_is_refused() {
        for query in [
            "",
            "INSERT INTO t VALUES (1)",
            "EXEC sp_who",
            "sp_who",
            "SELECT 1 EXEC xp_cmdshell 'dir'",
            "SELECT * INTO copy FROM t",
            "SELECT 1; DROP TABLE t",
            "SELECT 1 DROP TABLE t",
            "SELECT 1 COMMIT",
            "SELECT 1 SAVE TRANSACTION x",
            "SELECT 1 BEGIN TRAN",
            "SELECT 1 WHILE 1 = 1 SELECT 2",
            "SELECT 1 RAISERROR('x', 16, 1) WITH LOG",
            "SELECT NEXT VALUE FOR order_ids",
            "SELECT * FROM OPENROWSET('x', 'y', 'z')",
            "SELECT * FROM OPENQUERY(other, 'DELETE FROM t')",
            "SELECT 1 -- hidden",
            "SELECT /* hidden */ 1",
            "SELECT [open FROM t",
            "SELECT 'open",
            "SELECT 1 APPLY",
        ] {
            assert!(refuses(query), "let through: {query}");
        }
    }

    #[test]
    fn a_quote_inside_a_bracketed_name_does_not_hide_the_code_after_it() {
        assert!(refuses("SELECT 1 AS [a'b] DROP TABLE t SELECT 1 AS [c'd]"));
        assert!(refuses("SELECT 1 AS \"a'b\" COMMIT SELECT 1 AS \"c'd\""));
    }

    #[test]
    fn a_read_only_console_reads_freely_and_moves_no_sequence() {
        for query in [
            "-- a note\nSELECT 1 /* why */;",
            "SELECT [it's], comment, [update] FROM t FOR JSON PATH",
            "SELECT 'NEXT VALUE FOR a' AS note",
            "SELECT next, value FROM t",
            "SELECT NAME LIKE 'a\\' FROM t",
            "EXPLAIN SELECT 1",
            "WITH a AS (SELECT 1 AS b) SELECT * FROM a",
        ] {
            assert!(check_console_reads_only(query).is_ok(), "refused: {query}");
        }
        for query in [
            "",
            "SELECT NEXT VALUE FOR dbo.order_ids",
            "SELECT next /* why */ value\nfor [dbo].[order_ids]",
            "SELECT * FROM OPENROWSET(BULK 'a', SINGLE_CLOB) AS a",
            "SELECT * FROM OPENQUERY(other, 'DELETE FROM t')",
            "SELECT 1 DELETE FROM t",
            "SELECT 'C:\\' DELETE FROM t WHERE a = 'x'",
            "SELECT 1 -- a\rDELETE FROM t",
            "SELECT * INTO copy FROM t",
            "SELECT 1 EXEC xp_cmdshell 'dir'",
            "BEGIN TRANSACTION",
            "sp_rename 'a', 'b'",
            "EXPLAIN DELETE FROM t",
        ] {
            let error = check_console_reads_only(query).expect_err(query);
            assert!(is_refusal(&error), "{query}: {error:#}");
        }
    }

    #[test]
    fn a_plain_read_may_carry_comments_and_nothing_else() {
        assert!(is_a_plain_read("-- the orders\nSELECT * FROM orders"));
        assert!(is_a_plain_read("/* a /* nested */ one */ SELECT 1"));
        assert!(!is_a_plain_read("/* a */ DELETE FROM t"));
        assert!(!is_a_plain_read("/* a /* nested */ SELECT 1"));
        assert!(!is_a_plain_read("SELECT 1 -- x\nDELETE FROM t"));
        assert!(!is_a_plain_read("SELECT * FROM t; UPDATE t SET a = 1"));
    }

    #[test]
    fn explain_is_a_word_of_its_own() {
        assert_eq!(explained_statement(" explain  SELECT 1"), Some("SELECT 1"));
        assert_eq!(explained_statement("EXPLAIN\nSELECT 1"), Some("SELECT 1"));
        assert_eq!(explained_statement("EXPLAINED"), None);
        assert_eq!(explained_statement("SELECT 1"), None);
        assert_eq!(explained_statement("приве"), None);
    }

    #[test]
    fn a_statement_carries_its_tag_in_front() {
        assert_eq!(
            prefixed_statement("SELECT 1", Some("zed-run-1")),
            format!(
                "/* ApplicationName={} */ /* zed-run-1 */ SELECT 1",
                crate::DEFAULT_APPLICATION_NAME
            )
        );
    }

    #[test]
    fn only_the_statement_with_the_same_tag_can_be_stopped() {
        let statement = InterruptibleStatement::default();
        assert!(statement.find("first").is_none());

        let first = statement.register("first", 51);
        assert_eq!(
            statement.find("first").map(|found| found.session_id),
            Some(51)
        );
        assert!(statement.find("second").is_none());

        let second = statement.register("second", 52);
        drop(first);
        let target = statement.find("second").expect("the later one stays");
        assert_eq!(kill_statement(target.session_id), "KILL 52");
        assert!(target.stop.try_send(StopRequest::Attention).is_ok());
        assert_eq!(
            second.requests.try_recv().ok(),
            Some(StopRequest::Attention)
        );

        drop(second);
        assert!(statement.find("second").is_none());
        assert!(
            target.stop.try_send(StopRequest::Abandon).is_err(),
            "nobody listens once the statement has ended"
        );
    }

    #[tokio::test]
    async fn waiting_ends_the_way_it_was_asked_to() {
        let (stop, requests) = smol::channel::unbounded();
        assert!(matches!(
            wait_or_stop(async { 1 }, &requests).await,
            Waited::Finished(1)
        ));

        stop.try_send(StopRequest::Attention).expect("sent");
        assert!(matches!(
            wait_or_stop(std::future::pending::<()>(), &requests).await,
            Waited::Stopped
        ));

        stop.try_send(StopRequest::Attention).expect("sent");
        let soon = tokio::time::sleep(Duration::from_millis(20));
        assert!(matches!(
            wait_or_stop(soon, &requests).await,
            Waited::FinishedAfterStop(())
        ));

        stop.try_send(StopRequest::Abandon).expect("sent");
        assert!(matches!(
            wait_or_stop(std::future::pending::<()>(), &requests).await,
            Waited::Abandoned
        ));
    }

    #[test]
    fn every_ssl_mode_encrypts_the_login() {
        assert!(matches!(
            transport_security(SslMode::Disabled),
            (EncryptionLevel::Off, true)
        ));
        assert!(matches!(
            transport_security(SslMode::Require),
            (EncryptionLevel::Required, true)
        ));
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            assert!(matches!(
                transport_security(mode),
                (EncryptionLevel::Required, false)
            ));
        }
    }

    #[test]
    fn a_dead_connection_is_told_from_a_refused_statement() {
        let lost = driver_error(tiberius::error::Error::Io {
            kind: std::io::ErrorKind::ConnectionReset,
            message: "reset".to_string(),
        });
        assert!(crate::is_transport_error(&lost));
        assert!(!leaves_the_connection_usable(&tiberius::error::Error::Io {
            kind: std::io::ErrorKind::ConnectionReset,
            message: "reset".to_string(),
        }));
        assert!(leaves_the_connection_usable(
            &tiberius::error::Error::Encoding("bad character".into())
        ));
    }

    #[test]
    fn whole_numbers_text_and_flags_read_as_they_are() {
        assert_eq!(shown(ColumnData::U8(Some(255))).as_deref(), Some("255"));
        assert_eq!(shown(ColumnData::I16(Some(-7))).as_deref(), Some("-7"));
        assert_eq!(
            shown(ColumnData::I64(Some(i64::MIN))).as_deref(),
            Some("-9223372036854775808")
        );
        assert_eq!(shown(ColumnData::Bit(Some(true))).as_deref(), Some("1"));
        assert_eq!(shown(ColumnData::Bit(Some(false))).as_deref(), Some("0"));
        assert_eq!(
            shown(ColumnData::String(Some("naïve".into()))).as_deref(),
            Some("naïve")
        );
        assert_eq!(
            shown(ColumnData::String(Some("".into()))).as_deref(),
            Some("")
        );
    }

    #[test]
    fn an_absent_value_of_any_type_reads_as_absent() {
        for value in [
            ColumnData::I32(None),
            ColumnData::F64(None),
            ColumnData::Bit(None),
            ColumnData::String(None),
            ColumnData::Guid(None),
            ColumnData::Binary(None),
            ColumnData::Numeric(None),
            ColumnData::Xml(None),
            ColumnData::DateTime2(None),
            ColumnData::DateTimeOffset(None),
        ] {
            assert_eq!(shown(value), None);
        }
    }

    #[test]
    fn floats_keep_their_digits_and_extremes_get_an_exponent() {
        assert_eq!(shown(ColumnData::F64(Some(0.1))).as_deref(), Some("0.1"));
        assert_eq!(shown(ColumnData::F64(Some(0.0))).as_deref(), Some("0"));
        assert_eq!(shown(ColumnData::F64(Some(1e30))).as_deref(), Some("1e30"));
        assert_eq!(
            shown(ColumnData::F64(Some(-2.5e-9))).as_deref(),
            Some("-2.5e-9")
        );
        assert_eq!(shown(ColumnData::F32(Some(0.1))).as_deref(), Some("0.1"));
        assert_eq!(shown(ColumnData::F32(Some(1e30))).as_deref(), Some("1e30"));
    }

    #[test]
    fn decimals_are_written_without_going_through_a_float() {
        let decimal = |value, scale| numeric_text(Numeric::new_with_scale(value, scale));
        assert_eq!(
            decimal(99_999_999_999_999_999_999_999_999_999_999_999_999, 0),
            "99999999999999999999999999999999999999"
        );
        assert_eq!(
            decimal(12_345_678_901_234_567_890, 6),
            "12345678901234.567890"
        );
        assert_eq!(decimal(-5, 2), "-0.05");
        assert_eq!(decimal(0, 3), "0.000");
        assert_eq!(decimal(1, 37), format!("0.{}1", "0".repeat(36)));
    }

    #[test]
    fn money_keeps_four_decimals_as_long_as_they_are_known() {
        let money = |value| cell_text(ColumnType::Money, &ColumnData::F64(Some(value)));
        assert_eq!(money(1234.5).as_deref(), Some("1234.5000"));
        assert_eq!(money(-0.0001).as_deref(), Some("-0.0001"));
        assert_eq!(money(214_748.3647).as_deref(), Some("214748.3647"));

        let largest_exact = (1_i64 << 51) - 1;
        assert_eq!(
            money(largest_exact as f64 / 1e4).as_deref(),
            Some(scaled_text(i128::from(largest_exact), 4).as_str())
        );
        let largest = money(i64::MAX as f64 / 1e4).expect("a value");
        let (_, decimals) = largest.split_once('.').expect("decimals");
        assert!(decimals.len() < 4, "made up decimals: {largest}");
    }

    #[test]
    fn identifiers_and_bytes_read_the_way_the_server_writes_them() {
        let id = Uuid::parse_str("0b4bd6cb-2b8f-4b0a-9d4c-6d5f1a2b3c4d").expect("valid");
        assert_eq!(
            shown(ColumnData::Guid(Some(id))).as_deref(),
            Some("0B4BD6CB-2B8F-4B0A-9D4C-6D5F1A2B3C4D")
        );
        assert_eq!(
            shown(ColumnData::Binary(Some(vec![0x00_u8, 0xde, 0x0f].into()))).as_deref(),
            Some("0x00DE0F")
        );
        assert_eq!(
            shown(ColumnData::Binary(Some(Vec::<u8>::new().into()))).as_deref(),
            Some("0x")
        );
    }

    #[test]
    fn days_are_counted_from_the_first_of_january_of_year_one() {
        assert_eq!(date_text(0), "0001-01-01");
        assert_eq!(date_text(58), "0001-02-28");
        assert_eq!(date_text(59), "0001-03-01");
        assert_eq!(date_text(DAYS_TO_1900), "1900-01-01");
        assert_eq!(date_text(719_162), "1970-01-01");
        assert_eq!(date_text(730_178), "2000-02-29");
        assert_eq!(date_text(3_652_058), "9999-12-31");
    }

    #[test]
    fn moments_keep_the_precision_of_their_type() {
        // 16:28:50.1234567
        let increments = (16 * 3_600 + 28 * 60 + 50) * 10_000_000 + 1_234_567;
        let day = Date::new(719_162);
        let moment = DateTime2::new(day, Time::new(increments, 7));
        assert_eq!(datetime2_text(moment), "1970-01-01 16:28:50.1234567");
        assert_eq!(clock_text(59_330, 0), "16:28:50");
        assert_eq!(clock_text(5, 3), "00:00:00.005");

        assert_eq!(
            datetime_text(DateTime::new(0, 1)),
            "1900-01-01 00:00:00.003"
        );
        assert_eq!(
            datetime_text(DateTime::new(0, 2)),
            "1900-01-01 00:00:00.007"
        );
        assert_eq!(
            datetime_text(DateTime::new(-1, 0)),
            "1899-12-31 00:00:00.000"
        );
        assert_eq!(
            small_datetime_text(SmallDateTime::new(1, 61)),
            "1900-01-02 01:01:00"
        );
    }

    #[test]
    fn a_moment_with_an_offset_is_shown_in_its_own_local_time() {
        let at = |increments, offset| {
            let moment = DateTime2::new(Date::new(719_162), Time::new(increments, 0));
            datetime_offset_text(DateTimeOffset::new(moment, offset))
        };
        assert_eq!(at(0, 0), "1970-01-01 00:00:00 +00:00");
        assert_eq!(at(23 * 3_600, 180), "1970-01-02 02:00:00 +03:00");
        assert_eq!(at(3_600, -330), "1969-12-31 19:30:00 -05:30");
    }

    #[test]
    fn types_are_written_the_way_they_were_declared() {
        let stored = |name: &str, max_length, precision, scale| {
            StoredType {
                name: name.to_string(),
                schema: None,
                max_length,
                precision,
                scale,
            }
            .render()
        };
        assert_eq!(stored("int", 4, 10, 0), "int");
        assert_eq!(stored("varchar", 50, 0, 0), "varchar(50)");
        assert_eq!(stored("nvarchar", 100, 0, 0), "nvarchar(50)");
        assert_eq!(stored("nvarchar", -1, 0, 0), "nvarchar(max)");
        assert_eq!(stored("varbinary", -1, 0, 0), "varbinary(max)");
        assert_eq!(stored("xml", -1, 0, 0), "xml");
        assert_eq!(stored("decimal", 9, 18, 4), "decimal(18, 4)");
        assert_eq!(stored("datetime2", 8, 27, 7), "datetime2(7)");
        assert_eq!(
            StoredType {
                name: "Phone".to_string(),
                schema: Some("dbo".to_string()),
                max_length: 40,
                ..StoredType::default()
            }
            .render(),
            "[dbo].[Phone]"
        );
    }

    #[test]
    fn a_table_is_put_together_from_its_parts() {
        let table = TableDefinition {
            schema: "sales".to_string(),
            name: "or]ders".to_string(),
            columns: vec![
                ColumnDefinition {
                    name: "id".to_string(),
                    data_type: "int".to_string(),
                    identity: Some(("1".to_string(), "5".to_string())),
                    ..ColumnDefinition::default()
                },
                ColumnDefinition {
                    name: "note".to_string(),
                    data_type: "nvarchar(50)".to_string(),
                    collation: Some("Latin1_General_BIN2".to_string()),
                    is_nullable: true,
                    default: Some((Some("DF_note".to_string()), "(N'')".to_string())),
                    ..ColumnDefinition::default()
                },
                ColumnDefinition {
                    name: "made".to_string(),
                    data_type: "datetime2(7)".to_string(),
                    default: Some((None, "(getdate())".to_string())),
                    ..ColumnDefinition::default()
                },
                ColumnDefinition {
                    name: "double".to_string(),
                    computed: Some("([id]*(2))".to_string()),
                    is_persisted: true,
                    ..ColumnDefinition::default()
                },
            ],
            indexes: vec![
                IndexDefinition {
                    name: "PK_orders".to_string(),
                    constraint_name: Some("PK_orders".to_string()),
                    role: IndexRole::PrimaryKey,
                    structure: IndexStructure::Clustered,
                    type_name: "CLUSTERED".to_string(),
                    is_unique: true,
                    keys: vec![key("id")],
                    ..IndexDefinition::default()
                },
                IndexDefinition {
                    name: "UQ__orders__1234".to_string(),
                    role: IndexRole::UniqueConstraint,
                    type_name: "NONCLUSTERED".to_string(),
                    is_unique: true,
                    keys: vec![key("note")],
                    ..IndexDefinition::default()
                },
                IndexDefinition {
                    name: "IX_made".to_string(),
                    type_name: "NONCLUSTERED".to_string(),
                    filter: Some("([note] IS NOT NULL)".to_string()),
                    keys: vec![("made".to_string(), true), key("id")],
                    included: vec!["note".to_string()],
                    ..IndexDefinition::default()
                },
                IndexDefinition {
                    name: "XML_\nx".to_string(),
                    structure: IndexStructure::Other,
                    type_name: "XML".to_string(),
                    ..IndexDefinition::default()
                },
            ],
            foreign_keys: vec![ForeignKeyDefinition {
                name: "FK_client".to_string(),
                columns: vec!["id".to_string()],
                to_schema: "crm".to_string(),
                to_table: "clients".to_string(),
                to_columns: vec!["id".to_string()],
                on_delete: "SET_NULL".to_string(),
                on_update: "NO_ACTION".to_string(),
                ..ForeignKeyDefinition::default()
            }],
            checks: vec![
                (Some("CK_id".to_string()), "([id]>(0))".to_string()),
                (None, "([id]<(9))".to_string()),
            ],
        };
        assert_eq!(
            render_table_ddl(&table),
            "CREATE TABLE [sales].[or]]ders] (\n  \
               [id] int IDENTITY(1,5) NOT NULL,\n  \
               [note] nvarchar(50) COLLATE Latin1_General_BIN2 NULL CONSTRAINT [DF_note] DEFAULT (N''),\n  \
               [made] datetime2(7) NOT NULL DEFAULT (getdate()),\n  \
               [double] AS ([id]*(2)) PERSISTED NOT NULL,\n  \
               CONSTRAINT [PK_orders] PRIMARY KEY CLUSTERED ([id] ASC),\n  \
               UNIQUE NONCLUSTERED ([note] ASC),\n  \
               CONSTRAINT [FK_client] FOREIGN KEY ([id]) REFERENCES [crm].[clients] ([id]) ON DELETE SET NULL,\n  \
               CONSTRAINT [CK_id] CHECK ([id]>(0)),\n  \
               CHECK ([id]<(9))\n\
             );\n\n\
             CREATE NONCLUSTERED INDEX [IX_made] ON [sales].[or]]ders] ([made] DESC, [id] ASC) \
             INCLUDE ([note]) WHERE ([note] IS NOT NULL);\n\
             -- Not written out: index [XML_ x] (XML)\n"
        );
    }

    #[test]
    fn columnstore_indexes_have_a_form_of_their_own() {
        let index = |structure, included: &[&str]| IndexDefinition {
            name: "CS".to_string(),
            structure,
            included: included.iter().map(|name| name.to_string()).collect(),
            ..IndexDefinition::default()
        };
        assert_eq!(
            render_index(
                "[s].[t]",
                &index(IndexStructure::ClusteredColumnstore, &["a"])
            ),
            "CREATE CLUSTERED COLUMNSTORE INDEX [CS] ON [s].[t];"
        );
        assert_eq!(
            render_index(
                "[s].[t]",
                &index(IndexStructure::NonclusteredColumnstore, &["a", "b"])
            ),
            "CREATE NONCLUSTERED COLUMNSTORE INDEX [CS] ON [s].[t] ([a], [b]);"
        );
    }

    #[test]
    fn a_permission_reads_as_the_statement_that_gave_it() {
        assert_eq!(
            grant_text("GRANT", "CONNECT", "DATABASE", None),
            "GRANT CONNECT"
        );
        assert_eq!(
            grant_text(
                "GRANT_WITH_GRANT_OPTION",
                "SELECT",
                "OBJECT_OR_COLUMN",
                Some("[dbo].[t]")
            ),
            "GRANT SELECT ON [dbo].[t] WITH GRANT OPTION"
        );
        assert_eq!(
            grant_text("DENY", "INSERT", "SCHEMA", Some("[dbo]")),
            "DENY INSERT ON SCHEMA::[dbo]"
        );
    }
}

/// Set MSSQL_TEST_URL=mssql://user:password@host:port/database before running,
/// then use `cargo test -p db_client -- --include-ignored` to execute. The user
/// must be allowed to create schemas and to end sessions; `sa` is.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::interrupt::is_interruption;
    use std::sync::Arc;
    use uuid::Uuid;

    fn test_config_from_env() -> Option<ConnectionConfig> {
        let url = std::env::var("MSSQL_TEST_URL").ok()?;
        let url = url.strip_prefix("mssql://")?;
        let (userinfo, hostpart) = url.rsplit_once('@')?;
        let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, database) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "1433"));

        Some(ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            host: host.to_string(),
            port: port.parse().unwrap_or(1433),
            username: username.to_string(),
            password: password.to_string(),
            database: (!database.is_empty()).then(|| database.to_string()),
            auto_connect: false,
            ssl_mode: SslMode::Require,
            ..ConnectionConfig::default()
        })
    }

    async fn connected() -> Arc<MssqlProvider> {
        let config =
            test_config_from_env().expect("MSSQL_TEST_URL env var required for integration tests");
        Arc::new(
            MssqlProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    async fn run(provider: &MssqlProvider, sql: &str) -> QueryResult {
        provider
            .execute_query("dbo", sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
    }

    async fn count(provider: &MssqlProvider, table: &str) -> String {
        run(provider, &format!("SELECT COUNT(*) FROM {table}"))
            .await
            .rows[0][0]
            .clone()
            .expect("a count")
    }

    async fn with_scratch_schema<F, Fut, T>(provider: Arc<MssqlProvider>, body: F) -> T
    where
        F: FnOnce(Arc<MssqlProvider>, String) -> Fut,
        Fut: Future<Output = T>,
    {
        let schema = format!("zdbt_{}", Uuid::new_v4().simple());
        run(&provider, &format!("CREATE SCHEMA [{schema}]")).await;
        let result = body(provider.clone(), schema.clone()).await;
        run(
            &provider,
            &format!(
                "DECLARE @keys nvarchar(max) = N'', @objects nvarchar(max) = N'',
                         @tables nvarchar(max) = N'', @sequences nvarchar(max) = N'';
                 SELECT @keys += N'ALTER TABLE [{schema}].' + QUOTENAME(OBJECT_NAME(parent_object_id))
                               + N' DROP CONSTRAINT ' + QUOTENAME(name) + N';'
                 FROM sys.foreign_keys WHERE schema_id = SCHEMA_ID('{schema}');
                 SELECT @objects += N'DROP ' + CASE type WHEN 'V' THEN N'VIEW' WHEN 'P' THEN N'PROCEDURE'
                                                         ELSE N'FUNCTION' END
                                  + N' [{schema}].' + QUOTENAME(name) + N';'
                 FROM sys.objects
                 WHERE schema_id = SCHEMA_ID('{schema}') AND type IN ('V', 'P', 'FN', 'IF', 'TF');
                 SELECT @tables += N'DROP TABLE [{schema}].' + QUOTENAME(name) + N';'
                 FROM sys.tables WHERE schema_id = SCHEMA_ID('{schema}');
                 SELECT @sequences += N'DROP SEQUENCE [{schema}].' + QUOTENAME(name) + N';'
                 FROM sys.sequences WHERE schema_id = SCHEMA_ID('{schema}');
                 EXEC(@keys); EXEC(@objects); EXEC(@tables); EXEC(@sequences);
                 DROP SCHEMA [{schema}];"
            ),
        )
        .await;
        result
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping_and_list_schemas() {
        let provider = connected().await;
        provider.ping().await.expect("Ping failed");
        let schemas = provider.list_databases().await.expect("Failed to list");
        assert!(schemas.iter().any(|schema| schema.name == "dbo"));
        assert!(!schemas.iter().any(|schema| schema.name == "sys"));
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_wrong_password_is_reported_by_the_server() {
        let config =
            test_config_from_env().expect("MSSQL_TEST_URL env var required for integration tests");
        let provider = MssqlProvider::new(config, Some("not the password".to_string()));
        let error = provider.ping().await.expect_err("it must be refused");
        assert!(format!("{error:#}").contains("Login failed"), "{error:#}");
    }

    #[tokio::test]
    #[ignore]
    async fn test_every_type_reads_the_way_the_server_writes_it() {
        let provider = connected().await;
        let result = run(
            &provider,
            "SELECT CAST('2026-08-02 16:28:50.1234567' AS datetime2(7)) AS a_moment,
                    CAST('2026-08-02 16:28:50.123 +03:00' AS datetimeoffset(3)) AS somewhere,
                    CAST('2026-08-02' AS date) AS a_day,
                    CAST('16:28:50' AS time(0)) AS an_hour,
                    CAST('2026-08-02 16:28:50.997' AS datetime) AS older,
                    CAST('2026-08-02 16:28:00' AS smalldatetime) AS small,
                    CAST('12345678901234567890.123456' AS decimal(38, 6)) AS exact,
                    CAST(1234.5 AS money) AS amount,
                    CAST(-0.0001 AS smallmoney) AS small_amount,
                    CAST('0b4bd6cb-2b8f-4b0a-9d4c-6d5f1a2b3c4d' AS uniqueidentifier) AS an_id,
                    CAST(0x00DE0F AS varbinary(max)) AS bytes,
                    CAST('<a>1</a>' AS xml) AS markup,
                    CAST(1 AS bit) AS yes,
                    CAST(N'каталог' AS nvarchar(max)) AS words,
                    CAST('plain' AS varchar(10)) AS narrow,
                    CAST(1e30 AS float) AS large,
                    CAST(9223372036854775807 AS bigint) AS big,
                    CAST(NULL AS int) AS nothing",
        )
        .await;
        let shown: Vec<&str> = result.rows[0]
            .iter()
            .map(|cell| cell.as_deref().unwrap_or("<absent>"))
            .collect();
        assert_eq!(
            shown,
            [
                "2026-08-02 16:28:50.1234567",
                "2026-08-02 16:28:50.123 +03:00",
                "2026-08-02",
                "16:28:50",
                "2026-08-02 16:28:50.997",
                "2026-08-02 16:28:00",
                "12345678901234567890.123456",
                "1234.5000",
                "-0.0001",
                "0B4BD6CB-2B8F-4B0A-9D4C-6D5F1A2B3C4D",
                "0x00DE0F",
                "<a>1</a>",
                "1",
                "каталог",
                "plain",
                "1e30",
                "9223372036854775807",
                "<absent>",
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_an_empty_result_still_has_its_columns() {
        let provider = connected().await;
        let result = run(&provider, "SELECT 1 AS id, 2 WHERE 1 = 0").await;
        assert_eq!(result.columns, ["id", "(No column name)"]);
        assert!(result.rows.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_several_result_sets_go_under_the_first_header() {
        let provider = connected().await;
        let result = run(&provider, "SELECT 1 AS a, 2 AS b; SELECT 3 AS c").await;
        assert_eq!(result.columns, ["a", "b"]);
        assert_eq!(
            result.rows,
            [
                [Some("1".to_string()), Some("2".to_string())],
                [Some("3".to_string()), None]
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_the_grid_is_capped_and_the_session_stays_usable() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #kept (a int)").await;
        for row_count in [501, 2_000_000] {
            let result = run(
                &provider,
                &format!(
                    "SELECT TOP ({row_count}) a.object_id FROM sys.all_columns a \
                     CROSS JOIN sys.all_columns b"
                ),
            )
            .await;
            assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
            // A temporary table lives as long as its session does.
            assert_eq!(count(&provider, "#kept").await, "0");
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_write_after_a_long_read_in_one_batch_still_happens() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #kept (a int)").await;
        run(
            &provider,
            "SELECT TOP (5000) object_id FROM sys.all_columns; INSERT INTO #kept VALUES (1)",
        )
        .await;
        assert_eq!(count(&provider, "#kept").await, "1");
    }

    #[derive(Default)]
    struct Collected {
        columns: Vec<String>,
        row_count: usize,
        refuse_after: Option<usize>,
    }

    impl RowSink for Collected {
        fn write_columns(&mut self, columns: &[String]) -> Result<()> {
            self.columns = columns.to_vec();
            Ok(())
        }

        fn write_row(&mut self, _row: &[Option<String>]) -> Result<()> {
            anyhow::ensure!(
                self.refuse_after.is_none_or(|limit| self.row_count < limit),
                "enough"
            );
            self.row_count += 1;
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_an_export_is_not_capped_and_can_be_given_up() {
        let provider = connected().await;
        let mut sink = Collected::default();
        let row_count = provider
            .execute_query_streaming(
                "dbo",
                "SELECT TOP (5000) a.object_id AS id FROM sys.all_columns a \
                 CROSS JOIN sys.all_columns b",
                &mut sink,
            )
            .await
            .expect("Failed to export");
        assert_eq!((row_count, sink.row_count), (5000, 5000));
        assert_eq!(sink.columns, ["id"]);

        let mut sink = Collected {
            refuse_after: Some(10),
            ..Collected::default()
        };
        let error = provider
            .execute_query_streaming(
                "dbo",
                "SELECT a.object_id FROM sys.all_columns a CROSS JOIN sys.all_columns b",
                &mut sink,
            )
            .await
            .expect_err("the sink gave up");
        assert!(format!("{error:#}").contains("enough"), "{error:#}");
        assert_eq!(run(&provider, "SELECT 1").await.rows.len(), 1);
    }

    #[tokio::test]
    #[ignore]
    async fn test_writes_report_how_many_rows_they_touched() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #counted (a int)").await;
        let inserted = run(&provider, "INSERT INTO #counted VALUES (1), (2), (3)").await;
        assert_eq!(inserted.rows_affected, 3);
        assert!(inserted.columns.is_empty());
        let updated = run(&provider, "UPDATE #counted SET a = 0 WHERE a > 1").await;
        assert_eq!(updated.rows_affected, 2);
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_server_error_keeps_its_number_and_the_session() {
        let provider = connected().await;
        let error = provider
            .execute_query("dbo", "SELECT * FROM no_such_table")
            .await
            .expect_err("there is no such table");
        assert!(format!("{error:#}").contains("Msg 208"), "{error:#}");
        assert!(!crate::is_transport_error(&error));
        assert_eq!(run(&provider, "SELECT 1").await.rows.len(), 1);
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_table_is_listed_described_and_written_out() {
        with_scratch_schema(connected().await, |provider, schema| async move {
            run(
                &provider,
                &format!("CREATE TABLE [{schema}].clients (id int CONSTRAINT PK_clients PRIMARY KEY)"),
            )
            .await;
            run(
                &provider,
                &format!(
                    "CREATE TABLE [{schema}].[or]]ders] (
                         id int IDENTITY(1, 5) NOT NULL CONSTRAINT PK_orders PRIMARY KEY,
                         client_id int NOT NULL
                             CONSTRAINT FK_client REFERENCES [{schema}].clients (id) ON DELETE CASCADE,
                         sku nvarchar(50) NOT NULL CONSTRAINT UQ_sku UNIQUE,
                         price decimal(18, 4) NULL CONSTRAINT DF_price DEFAULT (0),
                         whole_price AS (CAST(price AS int)) PERSISTED,
                         version rowversion,
                         CONSTRAINT CK_price CHECK (price >= 0)
                     )"
                ),
            )
            .await;
            run(
                &provider,
                &format!(
                    "CREATE INDEX IX_price ON [{schema}].[or]]ders] (price DESC) INCLUDE (sku) \
                     WHERE price IS NOT NULL"
                ),
            )
            .await;
            run(
                &provider,
                &format!("CREATE VIEW [{schema}].cheap AS SELECT id FROM [{schema}].[or]]ders]"),
            )
            .await;

            let tables = provider.list_tables(&schema).await.expect("tables");
            let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
            assert_eq!(names, ["cheap", "clients", "or]ders"]);
            assert!(matches!(tables[0].kind, TableKind::View));
            assert_eq!(provider.list_views(&schema).await.expect("views"), ["cheap"]);

            let columns = provider
                .describe_table(&schema, "or]ders")
                .await
                .expect("columns");
            let described: Vec<(&str, &str, Option<&str>, &str)> = columns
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
                described,
                [
                    ("id", "int", Some("PRI"), EXTRA_IDENTITY),
                    ("client_id", "int", None, ""),
                    ("sku", "nvarchar(50)", Some("UNI"), ""),
                    ("price", "decimal(18, 4)", None, ""),
                    ("whole_price", "int", None, EXTRA_GENERATED),
                    ("version", "timestamp", None, EXTRA_GENERATED),
                ]
            );
            assert_eq!(columns[3].default_value.as_deref(), Some("((0))"));
            assert!(columns[3].is_nullable && !columns[2].is_nullable);

            let whole_schema = provider
                .describe_database(&schema, &[])
                .await
                .expect("the schema");
            assert_eq!(whole_schema.len(), 3);
            assert_eq!(whole_schema["or]ders"].len(), columns.len());

            let indexes = provider.list_indexes(&schema, "or]ders").await.expect("indexes");
            let index_names: Vec<&str> = indexes.iter().map(|index| index.name.as_str()).collect();
            assert_eq!(index_names, ["IX_price", "PK_orders", "UQ_sku"]);
            assert_eq!(indexes[0].columns, ["price"]);
            assert!(indexes[1].unique && !indexes[0].unique);

            let keys = provider
                .list_foreign_keys(&schema, "or]ders")
                .await
                .expect("foreign keys");
            assert_eq!(keys.len(), 1);
            assert_eq!(
                (keys[0].from_column.as_str(), keys[0].to_table.as_str()),
                ("client_id", "clients")
            );

            let checks = provider
                .list_check_constraints(&schema, "or]ders")
                .await
                .expect("checks");
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "CK_price");

            let ddl = provider.get_table_ddl(&schema, "or]ders").await.expect("DDL");
            let view = provider.get_table_ddl(&schema, "cheap").await.expect("view");
            assert!(view.contains("CREATE VIEW"), "{view}");

            // What was written out has to build the same table again.
            run(&provider, &format!("DROP VIEW [{schema}].cheap")).await;
            run(&provider, &format!("DROP TABLE [{schema}].[or]]ders]")).await;
            run(&provider, &ddl).await;
            let again = provider.get_table_ddl(&schema, "or]ders").await.expect("DDL");
            assert_eq!(ddl, again);
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_procedures_triggers_and_sequences_are_listed() {
        with_scratch_schema(connected().await, |provider, schema| async move {
            for sql in [
                format!("CREATE TABLE [{schema}].t (a int)"),
                format!("CREATE PROCEDURE [{schema}].do_it AS SELECT 1"),
                format!("CREATE FUNCTION [{schema}].twice(@a int) RETURNS int AS BEGIN RETURN @a * 2 END"),
                format!("CREATE TRIGGER [{schema}].watch ON [{schema}].t AFTER INSERT, DELETE AS RETURN"),
                format!("CREATE SEQUENCE [{schema}].ids AS bigint START WITH 7 INCREMENT BY 3"),
            ] {
                run(&provider, &sql).await;
            }

            let procedures = provider.list_procedures(&schema).await.expect("procedures");
            assert_eq!(procedures.len(), 2);
            assert_eq!(procedures[0].name, "twice");
            assert_eq!(procedures[0].kind, ProcedureKind::Function);
            assert_eq!(procedures[1].name, "do_it");
            assert!(
                procedures[1]
                    .definition
                    .as_deref()
                    .is_some_and(|definition| definition.contains("SELECT 1"))
            );

            let triggers = provider.list_triggers(&schema, "t").await.expect("triggers");
            assert_eq!(triggers.len(), 1);
            assert_eq!(triggers[0].event, "INSERT, DELETE");
            assert_eq!(triggers[0].timing, "AFTER");

            let sequences = provider.list_sequences(&schema).await.expect("sequences");
            assert_eq!(sequences.len(), 1);
            assert_eq!(sequences[0].current_value, Some(7));
            assert_eq!(sequences[0].increment, Some(3));
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_users_come_with_their_grants_and_the_schema_with_its_owner() {
        let provider = connected().await;
        let users = provider.list_users().await.expect("users");
        let owner = users
            .iter()
            .find(|user| user.name == "dbo")
            .expect("every database has dbo");
        assert!(
            owner
                .grants
                .iter()
                .any(|grant| grant.contains("[db_owner]")),
            "{:?}",
            owner.grants
        );
        assert_eq!(
            provider.get_database_ddl("dbo").await.expect("DDL"),
            "CREATE SCHEMA [dbo] AUTHORIZATION [dbo];\n"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_table_is_truncated_renamed_and_dropped() {
        with_scratch_schema(connected().await, |provider, schema| async move {
            run(
                &provider,
                &format!("CREATE TABLE [{schema}].[a.b] (id int)"),
            )
            .await;
            run(
                &provider,
                &format!("INSERT INTO [{schema}].[a.b] VALUES (1), (2)"),
            )
            .await;

            provider
                .truncate_table(&schema, "a.b")
                .await
                .expect("truncated");
            assert_eq!(count(&provider, &format!("[{schema}].[a.b]")).await, "0");

            provider
                .rename_table(&schema, "a.b", "c]d")
                .await
                .expect("renamed");
            assert_eq!(count(&provider, &format!("[{schema}].[c]]d]")).await, "0");

            provider.drop_table(&schema, "c]d").await.expect("dropped");
            assert!(
                provider
                    .list_tables(&schema)
                    .await
                    .expect("tables")
                    .is_empty()
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_read_only_query_reads_and_leaves_no_mark() {
        with_scratch_schema(connected().await, |provider, schema| async move {
            run(&provider, &format!("CREATE TABLE [{schema}].t (a int)")).await;
            let result = provider
                .execute_read_only(&schema, &format!("SELECT COUNT(*) AS n FROM [{schema}].t"))
                .await
                .expect("a read passes");
            assert_eq!(result.rows, [[Some("0".to_string())]]);
            for query in [
                format!("INSERT INTO [{schema}].t VALUES (1)"),
                format!("SELECT 1 AS [a'b] INSERT INTO [{schema}].t VALUES (1) SELECT 1 AS [c'd]"),
                "EXEC sp_who".to_string(),
            ] {
                let error = provider
                    .execute_read_only(&schema, &query)
                    .await
                    .expect_err("a write is refused");
                assert!(crate::read_only::is_refusal(&error), "{error:#}");
            }
            assert_eq!(count(&provider, &format!("[{schema}].t")).await, "0");
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_transaction_stages_work_until_it_is_committed() {
        with_scratch_schema(connected().await, |provider, schema| async move {
            let table = format!("[{schema}].t");
            run(&provider, &format!("CREATE TABLE {table} (a int)")).await;
            let insert = format!("INSERT INTO {table} VALUES (1)");

            provider
                .begin_transaction(&schema, None)
                .await
                .expect("begun");
            assert!(provider.transaction_open_since().is_some());
            assert!(provider.begin_transaction(&schema, None).await.is_err());
            run(&provider, &insert).await;
            provider.rollback_transaction().await.expect("rolled back");
            assert!(provider.transaction_open_since().is_none());
            assert_eq!(count(&provider, &table).await, "0");

            provider
                .begin_transaction(&schema, None)
                .await
                .expect("begun");
            run(&provider, &insert).await;
            provider.commit_transaction().await.expect("committed");
            assert!(provider.transaction_open_since().is_none());
            assert_eq!(count(&provider, &table).await, "1");

            provider
                .rollback_transaction()
                .await
                .expect("harmless with nothing open");
            assert!(provider.commit_transaction().await.is_err());
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_transaction_typed_by_hand_is_noticed() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #t (a int)").await;
        run(&provider, "BEGIN TRAN; INSERT INTO #t VALUES (1)").await;
        assert!(provider.transaction_open_since().is_some());
        run(&provider, "SAVE TRANSACTION here").await;
        run(&provider, "ROLLBACK TRANSACTION here").await;
        assert!(provider.transaction_open_since().is_some());
        run(&provider, "IF 1 = 1 COMMIT").await;
        assert!(provider.transaction_open_since().is_none());

        run(&provider, "SET IMPLICIT_TRANSACTIONS ON").await;
        assert!(provider.transaction_open_since().is_none());
        run(&provider, "SELECT * FROM #t").await;
        assert!(provider.transaction_open_since().is_some());
        provider.rollback_transaction().await.expect("rolled back");
        assert!(provider.transaction_open_since().is_none());
    }

    #[tokio::test]
    #[ignore]
    async fn test_explain_describes_a_statement_without_running_it() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #t (a int)").await;
        let plan = run(&provider, "EXPLAIN INSERT INTO #t VALUES (1)").await;
        let text = plan.rows[0][0].as_deref().expect("a plan");
        assert!(text.starts_with("<ShowPlanXML"), "{text}");
        assert_eq!(count(&provider, "#t").await, "0");
    }

    const A_LONG_WAIT: &str = "WAITFOR DELAY '00:02:00'";

    fn run_in_the_background(
        provider: &Arc<MssqlProvider>,
        sql: &str,
    ) -> tokio::task::JoinHandle<Result<QueryResult>> {
        let provider = provider.clone();
        let sql = sql.to_string();
        tokio::spawn(async move { provider.execute_query("dbo", &sql).await })
    }

    async fn stopped(running: tokio::task::JoinHandle<Result<QueryResult>>) {
        let error = tokio::time::timeout(Duration::from_secs(15), running)
            .await
            .expect("the statement ended soon after")
            .expect("the task ran")
            .expect_err("a stopped statement is an error");
        assert!(is_interruption(&error), "{error:#}");
    }

    #[tokio::test]
    #[ignore]
    async fn a_running_statement_is_stopped_and_its_transaction_survives() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #t (a int)").await;
        provider
            .begin_transaction("dbo", None)
            .await
            .expect("begun");
        run(&provider, "INSERT INTO #t VALUES (1)").await;

        let running = run_in_the_background(&provider, A_LONG_WAIT);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("sent"),
            Interrupted::Requested
        );
        stopped(running).await;

        assert!(provider.transaction_open_since().is_some());
        assert_eq!(count(&provider, "#t").await, "1");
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
    async fn a_statement_that_is_sending_rows_is_stopped_too() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #kept (a int)").await;
        // Not a plain read, so the grid reads it to the end instead of cutting
        // it short.
        let running = run_in_the_background(
            &provider,
            "SELECT a.object_id FROM sys.all_columns a CROSS JOIN sys.all_columns b; PRINT 'x'; \
             INSERT INTO #kept VALUES (1)",
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("sent"),
            Interrupted::Requested
        );
        stopped(running).await;
        assert_eq!(count(&provider, "#kept").await, "0");
    }

    #[tokio::test]
    #[ignore]
    async fn a_statement_waiting_for_the_connection_does_not_start_after_a_cancel() {
        let provider = connected().await;
        run(&provider, "CREATE TABLE #queue (a int)").await;
        let running = run_in_the_background(&provider, A_LONG_WAIT);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waiting = run_in_the_background(&provider, "INSERT INTO #queue VALUES (1)");
        tokio::time::sleep(Duration::from_millis(300)).await;
        provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("sent");
        stopped(running).await;
        stopped(waiting).await;
        assert_eq!(count(&provider, "#queue").await, "0");
    }

    #[tokio::test]
    #[ignore]
    async fn a_session_is_ended_and_the_next_statement_gets_a_new_one() {
        let provider = connected().await;
        let session = |result: QueryResult| result.rows[0][0].clone();
        run(&provider, "CREATE TABLE #gone (a int)").await;
        provider
            .begin_transaction("dbo", None)
            .await
            .expect("begun");
        let running = run_in_the_background(&provider, A_LONG_WAIT);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            provider.interrupt(Interrupt::Session).await.expect("ended"),
            Interrupted::Requested
        );
        stopped(running).await;
        assert!(provider.transaction_open_since().is_none());

        let after = run(&provider, "SELECT OBJECT_ID('tempdb..#gone')").await;
        assert_eq!(
            session(after),
            None,
            "the temporary table went with its session"
        );
    }
}
