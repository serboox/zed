use std::collections::HashMap;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use base64::Engine as _;
use futures::future::{Either, select};
use hdbconnect_async::{
    Connection, ConnectionConfiguration, HdbError, HdbResponse, HdbReturnValue, HdbValue,
    ServerCerts, Severity,
};
use smol::channel::{Receiver, Sender};
use smol::lock::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, SslMode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{Language, check_console_statement};
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, IndexInfo, ProcedureInfo,
    ProcedureKind, QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
};
use crate::sql_script::{self, ScriptDialect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an unused console connection is trusted before it is asked whether
/// it is still there.
const TRUSTED_WHILE_IDLE: Duration = Duration::from_secs(30);

/// How long a statement that is only sending rows gets to notice it was stopped,
/// where the server could not be asked to stop it.
const TIME_TO_STOP_READING: Duration = Duration::from_secs(1);

/// SAP HANA Cloud is reached here, and only over TLS.
const CLOUD_PORT: u16 = 443;

const ROWS_IN_A_ROUND_TRIP_OF_AN_EXPORT: u32 = 2_000;
const ROWS_BETWEEN_LOOKS_AT_THE_SINK: u64 = 100;

/// What a grid shows of a large object: characters of an NCLOB, bytes of a BLOB.
const LARGE_OBJECT_PREVIEW: u32 = 256 * 1024;

const AUTHENTICATION_FAILED: i32 = 10;
const CANCELLED: i32 = 139;
const MISSING_RIGHT: i32 = 258;
const NO_SUCH_COLUMN: i32 = 260;
const NO_SUCH_SCHEMA: i32 = 362;

/// What the interface looks for to leave a column out of a generated `INSERT`.
const EXTRA_IDENTITY: &str = "auto_increment";
const EXTRA_GENERATED: &str = "GENERATED ALWAYS";

type Cells = Vec<Option<String>>;

const MOST_NOTES_KEPT: usize = 32;

pub struct SapHanaProvider {
    config: ConnectionConfig,
    password: String,
    /// Schema browsing has a connection of its own, so it neither waits for the
    /// console's statement nor joins its transaction.
    catalogue: AsyncMutex<Option<Session>>,
    console: AsyncMutex<Option<Session>>,
    statements: StatementTracker,
    interruptible: InterruptibleStatement,
    /// Outside the async mutex, which a running statement holds for as long as
    /// it takes: whoever shows the transaction's age must not wait for it.
    transaction_opened_at: Mutex<Option<Instant>>,
    /// What there is to say about results, by the statement they belong to.
    notes: Mutex<Vec<(String, String)>>,
}

/// An error the server reported, without the driver's wrapping.
#[derive(Debug)]
struct ServerError {
    code: i32,
    message: String,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} (error {})", self.message, self.code)
    }
}

impl std::error::Error for ServerError {}

fn server_code(error: &anyhow::Error) -> Option<i32> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ServerError>())
        .map(|error| error.code)
}

fn driver_error(error: HdbError) -> anyhow::Error {
    match error {
        HdbError::DbError { source } => ServerError {
            code: source.code(),
            message: source.text().trim_end().to_string(),
        }
        .into(),
        HdbError::Authentication { source } => {
            driver_error(*source).context("Authentication failed")
        }
        HdbError::Io { source } => source.into(),
        HdbError::ConnectionBroken { .. } | HdbError::SessionClosingTransactionError => {
            std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "the connection to SAP HANA is closed",
            )
            .into()
        }
        other => anyhow::Error::new(other),
    }
}

/// Whether the session can take another statement after `error`. An answer that
/// could not be read may have left part of itself on the way.
fn leaves_the_session_usable(error: &HdbError) -> bool {
    match error {
        HdbError::DbError { source } => *source.severity() != Severity::Fatal,
        HdbError::ExecutionResults(_) | HdbError::Usage(_) | HdbError::Evaluation(_) => true,
        _ => false,
    }
}

struct Session {
    /// Empty only while the session is being dropped.
    connection: Option<Connection>,
    /// The driver says goodbye to the server in a task of its own when a connection
    /// is dropped, and panics where there is no runtime to start it on. The
    /// interface drops providers on its own thread.
    runtime: tokio::runtime::Handle,
    /// The number the server knows the session by.
    connection_id: u32,
    /// The schema the session was switched to, where that is known.
    current_schema: Option<String>,
    last_used: Instant,
    is_usable: AtomicBool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _entered = self.runtime.enter();
        self.connection = None;
    }
}

struct Outcome {
    result: Result<Answer>,
    is_usable: bool,
}

/// What came back beside the rows.
#[derive(Debug, Default)]
struct Answer {
    rows_affected: u64,
    /// The number of columns of the result that is shown.
    width: Option<usize>,
    results_left_out: usize,
}

impl Answer {
    /// Whether a result that begins with `columns` is the one to show: a procedure may
    /// return several, which have columns of their own, and the first one is shown.
    fn shows(&mut self, columns: &[String], sink: &mut dyn RowSink) -> Result<bool> {
        if self.width.is_some() {
            self.results_left_out += 1;
            return Ok(false);
        }
        sink.write_columns(columns)?;
        self.width = Some(columns.len());
        Ok(true)
    }

    fn note(&self) -> Option<String> {
        let more = match self.results_left_out {
            0 => return None,
            1 => "1 more result, which is".to_string(),
            count => format!("{count} more results, which are"),
        };
        Some(format!(
            "This is the first result. The statement returned {more} not shown"
        ))
    }
}

/// The certificates of a PEM file one by one, the way the driver takes them.
fn certificates_of(pem: &str) -> Result<Vec<Vec<u8>>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certificates = Vec::new();
    let mut rest = pem;
    while let Some((_, begun)) = rest.split_once(BEGIN) {
        let (body, after) = begun
            .split_once(END)
            .context("a certificate in the file has no end")?;
        let body: String = body.split_whitespace().collect();
        certificates.push(
            base64::engine::general_purpose::STANDARD
                .decode(body)
                .context("a certificate in the file is damaged")?,
        );
        rest = after;
    }
    Ok(certificates)
}

/// Writes the certificates of an authority where the driver looks for them: it
/// reads a whole directory, one certificate in a file.
fn write_certificates(path: &str, directory: &std::path::Path) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("Failed to read {path}"))?;
    let certificates = match std::str::from_utf8(&bytes) {
        Ok(text) if text.contains("-----BEGIN") => certificates_of(text)?,
        _ => vec![bytes],
    };
    anyhow::ensure!(!certificates.is_empty(), "{path} holds no certificate");
    for (index, certificate) in certificates.iter().enumerate() {
        std::fs::write(directory.join(format!("{index}.cer")), certificate)
            .context("Failed to prepare the certificates for the connection to SAP HANA")?;
    }
    Ok(())
}

impl Session {
    async fn open(config: &ConnectionConfig, password: &str) -> Result<Self> {
        tokio::time::timeout(CONNECT_TIMEOUT, Self::connect(config, password))
            .await
            .context("Timed out connecting to SAP HANA")?
            .context("Failed to connect to SAP HANA")
    }

    async fn connect(config: &ConnectionConfig, password: &str) -> Result<Self> {
        anyhow::ensure!(
            config.ssl_client_cert_path.is_none(),
            "the driver for SAP HANA cannot show a client certificate"
        );
        let mut parameters = hdbconnect_async::ConnectParamsBuilder::new();
        parameters
            .hostname(config.host.trim())
            .port(config.port)
            .dbuser(&config.username)
            .password(password);
        if let Some(database) = tenant(config) {
            parameters.dbname(database);
        }
        // Read by the driver while it connects, and not after.
        let certificates = tempfile::tempdir()
            .context("Failed to prepare the certificates for the connection to SAP HANA")?;
        if config.ssl_mode != SslMode::Disabled {
            // Settles which cryptography the process uses, without which the
            // driver would not know what to choose.
            http_client_tls::tls_config();
        }
        match config.ssl_mode {
            SslMode::Disabled => {}
            SslMode::Require => {
                parameters.tls_without_server_verification();
            }
            // The driver has no check of the certificate without the host name.
            SslMode::VerifyCa | SslMode::VerifyFull => {
                match config
                    .ssl_ca_path
                    .as_deref()
                    .filter(|path| !path.is_empty())
                {
                    Some(path) => {
                        write_certificates(path, certificates.path())?;
                        parameters.tls_with(ServerCerts::Directory(
                            certificates.path().to_string_lossy().into_owned(),
                        ));
                    }
                    None => {
                        parameters.tls_with(ServerCerts::RootCertificates);
                    }
                }
            }
        }
        let connection = Connection::with_configuration(
            parameters.build().map_err(driver_error)?,
            &ConnectionConfiguration::default().with_fetch_size(MAX_RESULT_ROWS as u32),
        )
        .await
        .map_err(|error| {
            let error = driver_error(error);
            if config.ssl_mode == SslMode::Disabled
                && config.port == CLOUD_PORT
                && server_code(&error) != Some(AUTHENTICATION_FAILED)
            {
                error.context("SAP HANA Cloud takes connections over TLS only, and it is off here")
            } else {
                error
            }
        })?;
        connection
            .set_application(crate::DEFAULT_APPLICATION_NAME)
            .await;
        Ok(Self {
            connection_id: connection.id().await,
            connection: Some(connection),
            runtime: tokio::runtime::Handle::current(),
            current_schema: None,
            last_used: Instant::now(),
            is_usable: AtomicBool::new(true),
        })
    }

    fn connection(&self) -> Result<&Connection> {
        self.connection
            .as_ref()
            .context("the connection to SAP HANA is closed")
    }

    fn checked<T>(&self, answer: Result<T, HdbError>) -> Result<T> {
        answer.map_err(|error| {
            if !leaves_the_session_usable(&error) {
                self.is_usable.store(false, Ordering::SeqCst);
            }
            driver_error(error)
        })
    }

    async fn send(&self, sql: &str) -> Result<HdbResponse> {
        let answer = self.connection()?.statement(sql).await;
        self.checked(answer)
    }

    async fn execute(&self, sql: &str) -> Result<()> {
        self.send(sql).await?;
        Ok(())
    }

    /// Reads the first result of a query of ours, whole.
    async fn fetch(&self, sql: &str) -> Result<Vec<Cells>> {
        let mut rows = Rows::default();
        let response = self.send(sql).await?;
        self.hand_over(
            response,
            &Limits::none(),
            &AtomicBool::new(false),
            &mut rows,
        )
        .await?;
        Ok(rows.0)
    }

    /// Names without a schema are looked up in `schema` from here on.
    async fn switch_schema(&mut self, schema: &str, tenant: Option<&str>) -> Result<()> {
        if schema.is_empty() || self.current_schema.as_deref() == Some(schema) {
            return Ok(());
        }
        match self
            .execute(&format!("SET SCHEMA {}", quoted(schema)))
            .await
        {
            Ok(()) => {
                self.current_schema = Some(schema.to_string());
                Ok(())
            }
            // The connection's own `database` is a tenant, not a schema.
            Err(error)
                if server_code(&error) == Some(NO_SUCH_SCHEMA)
                    && tenant.is_some_and(|tenant| tenant.eq_ignore_ascii_case(schema)) =>
            {
                Ok(())
            }
            Err(error) => Err(error).with_context(|| format!("Failed to switch to {schema}")),
        }
    }

    async fn run(&mut self, request: &Request<'_>, sink: &mut dyn RowSink) -> Outcome {
        let mut result = self.try_statement(request, sink).await;
        // The driver connects anew by itself inside a transaction, and sends the
        // statement again there: what came before it is lost, and what comes after
        // would be committed without it.
        if request.in_a_transaction
            && self.is_usable.load(Ordering::SeqCst)
            && let Ok(connection) = self.connection()
            && connection.id().await != self.connection_id
        {
            self.is_usable.store(false, Ordering::SeqCst);
            if let Err(error) = self.execute("ROLLBACK").await {
                log::warn!("rolling back what was repeated on a new connection: {error:#}");
            }
            result = Err(anyhow::anyhow!(
                "the connection was lost while the statement ran, and the server has rolled \
                 back the transaction"
            ));
        }
        if request.may_switch_the_schema {
            self.current_schema = None;
        }
        Outcome {
            result,
            is_usable: self.is_usable.load(Ordering::SeqCst),
        }
    }

    async fn try_statement(
        &mut self,
        request: &Request<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<Answer> {
        self.switch_schema(request.schema, request.tenant).await?;
        self.connection()?
            .set_fetch_size(request.limits.rows_in_a_round_trip)
            .await;
        if let StatementKind::Explain(statement) = &request.kind {
            self.explain(statement, sink).await?;
            return Ok(Answer::default());
        }
        if !request.reads_only || request.in_a_transaction {
            let response = self.send(request.text).await?;
            return self
                .hand_over(response, &request.limits, &request.stop, sink)
                .await;
        }
        self.connection()?.set_auto_commit(false).await;
        let answer = self.read_in_a_transaction(request, sink).await;
        let ended = self.execute("ROLLBACK").await;
        self.connection()?.set_auto_commit(true).await;
        if let Err(error) = ended {
            log::warn!("ending a read-only transaction: {error:#}");
            self.is_usable.store(false, Ordering::SeqCst);
        }
        answer
    }

    async fn read_in_a_transaction(
        &self,
        request: &Request<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<Answer> {
        self.execute("SET TRANSACTION READ ONLY")
            .await
            .context("Failed to open a read-only transaction")?;
        let response = self.send(request.text).await?;
        self.hand_over(response, &request.limits, &request.stop, sink)
            .await
    }

    /// Hands the rows of the first result over, and counts the others.
    async fn hand_over(
        &self,
        response: HdbResponse,
        limits: &Limits,
        stop: &AtomicBool,
        sink: &mut dyn RowSink,
    ) -> Result<Answer> {
        let mut answer = Answer::default();
        let mut row_count = 0;
        for value in response {
            match value {
                HdbReturnValue::ResultSet(mut result) => {
                    let columns: Vec<String> = result
                        .metadata()
                        .iter()
                        .map(|column| column.displayname().to_string())
                        .collect();
                    if !answer.shows(&columns, sink)? {
                        continue;
                    }
                    while limits.rows.is_none_or(|limit| row_count < limit)
                        && let Some(mut row) = self.checked(result.next_row().await)?
                    {
                        if stop.load(Ordering::SeqCst) {
                            return Err(StatementCancelled.into());
                        }
                        let mut cells = Vec::with_capacity(columns.len());
                        while let Some(value) = row.next_value() {
                            cells.push(self.cell_text(value, limits.large_object).await?);
                        }
                        cells.resize(columns.len(), None);
                        sink.write_row(&cells)?;
                        row_count += 1;
                        if row_count % ROWS_BETWEEN_LOOKS_AT_THE_SINK == 0 {
                            sink.ready_for_more().await?;
                        }
                    }
                }
                HdbReturnValue::AffectedRows(counts) => {
                    answer.rows_affected += counts.into_iter().sum::<usize>() as u64;
                }
                HdbReturnValue::OutputParameters(parameters) => {
                    let (descriptors, values) = parameters.into_descriptors_and_values();
                    let columns: Vec<String> = descriptors
                        .iter()
                        .map(|parameter| parameter.name().unwrap_or("(no name)").to_string())
                        .collect();
                    if !answer.shows(&columns, sink)? {
                        continue;
                    }
                    let mut cells = Vec::with_capacity(columns.len());
                    for value in values {
                        cells.push(self.cell_text(value, limits.large_object).await?);
                    }
                    cells.resize(columns.len(), None);
                    sink.write_row(&cells)?;
                    row_count += 1;
                }
                _ => {}
            }
        }
        Ok(answer)
    }

    /// The text of one value, in the form SAP HANA takes it back in.
    async fn cell_text(
        &self,
        value: HdbValue<'static>,
        large_object_limit: Option<u32>,
    ) -> Result<Option<String>> {
        let text = match value {
            HdbValue::ASYNC_NCLOB(mut value) => {
                let size = value.total_char_length();
                match large_object_limit.filter(|limit| size > u64::from(*limit)) {
                    Some(limit) => {
                        let slice = self.checked(value.read_slice(0, limit).await)?;
                        cut_short(slice.data, limit, size, "characters")
                    }
                    None => self.checked(value.into_string().await)?,
                }
            }
            HdbValue::ASYNC_CLOB(mut value) => {
                let size = value.total_byte_length();
                match large_object_limit.filter(|limit| size > u64::from(*limit)) {
                    Some(limit) => {
                        let slice = self.checked(value.read_slice(0, limit).await)?;
                        cut_short(slice.data, limit, size, "bytes")
                    }
                    None => self.checked(value.into_string().await)?,
                }
            }
            HdbValue::ASYNC_BLOB(mut value) => {
                let size = value.total_byte_length();
                match large_object_limit.filter(|limit| size > u64::from(*limit)) {
                    Some(limit) => {
                        let slice = self.checked(value.read_slice(0, limit).await)?;
                        cut_short(hex_text(&slice), limit, size, "bytes")
                    }
                    None => hex_text(&self.checked(value.into_bytes().await)?),
                }
            }
            other => return Ok(plain_text(&other)),
        };
        Ok(Some(text))
    }

    /// Asks for the plan of `statement`, which goes through a table shared by all:
    /// the rows put there are deleted again.
    async fn explain(&self, statement: &str, sink: &mut dyn RowSink) -> Result<()> {
        let name = format!("zed_{}", uuid::Uuid::new_v4().simple());
        let explained = self
            .execute(&format!(
                "EXPLAIN PLAN SET STATEMENT_NAME = '{name}' FOR {statement}"
            ))
            .await;
        let plan = match explained {
            Ok(()) => self.fetch(&read_plan_query(&name)).await,
            Err(error) => return Err(error),
        };
        self.execute(&format!(
            "-- name: DeletePlan :exec
             DELETE FROM EXPLAIN_PLAN_TABLE WHERE STATEMENT_NAME = '{name}'"
        ))
        .await
        .context("Failed to clean up after the plan was read")?;
        sink.write_columns(&["EXPLAIN PLAN".to_string()])?;
        for row in plan? {
            sink.write_row(&[Some(plan_line(&row))])?;
        }
        Ok(())
    }
}

fn read_plan_query(name: &str) -> String {
    format!(
        "-- name: ReadPlan :many
             SELECT LEVEL, OPERATOR_NAME, OPERATOR_DETAILS, SCHEMA_NAME, TABLE_NAME, OUTPUT_SIZE,
                    SUBTREE_COST
             FROM EXPLAIN_PLAN_TABLE
             WHERE STATEMENT_NAME = '{name}'
             ORDER BY OPERATOR_ID"
    )
}

/// One operation of a plan, indented by its depth, with its estimates written the
/// way the reader of plans knows them.
fn plan_line(row: &[Option<String>]) -> String {
    let depth = number_at(row, 0).unwrap_or(1).max(1) as usize - 1;
    let mut line = format!("{}{}", "  ".repeat(depth), text_at(row, 1).trim());
    if let Some(table) = cell_at(row, 4) {
        let schema = cell_at(row, 3)
            .map(|schema| format!("{schema}."))
            .unwrap_or_default();
        line.push_str(&format!(" on {schema}{table}"));
    }
    if let Some(details) = cell_at(row, 2).filter(|details| !details.is_empty()) {
        line.push_str(&format!(": {}", details.replace(['\n', '\r'], " ")));
    }
    let estimates: Vec<String> = [("rows", 5), ("cost", 6)]
        .into_iter()
        .filter_map(|(name, index)| Some(format!("{name}={}", cell_at(row, index)?)))
        .collect();
    if !estimates.is_empty() {
        line.push_str(&format!(" ({})", estimates.join(" ")));
    }
    line
}

/// The tenant to go to, where the port is not already its own.
fn tenant(config: &ConnectionConfig) -> Option<&str> {
    config
        .database
        .as_deref()
        .map(str::trim)
        .filter(|database| !database.is_empty())
}

fn cut_short(text: String, limit: u32, size: u64, unit: &str) -> String {
    format!("{text} … (the first {limit} of {size} {unit})")
}

fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

/// `2026-08-02 16:28:50.125`: the driver puts a `T` in the middle, and always all
/// seven digits at the end.
fn moment_text(text: &str) -> String {
    let text = text.replacen('T', " ", 1);
    match text.split_once('.') {
        Some((seconds, fraction)) => match fraction.trim_end_matches('0') {
            "" => seconds.to_string(),
            fraction => format!("{seconds}.{fraction}"),
        },
        None => text,
    }
}

fn plain_text(value: &HdbValue<'static>) -> Option<String> {
    Some(match value {
        HdbValue::NULL => return None,
        HdbValue::DECIMAL(value) => value.to_plain_string(),
        HdbValue::BOOLEAN(value) => if *value { "TRUE" } else { "FALSE" }.to_string(),
        HdbValue::STRING(value) => value.clone(),
        HdbValue::DBSTRING(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        HdbValue::BINARY(bytes) | HdbValue::GEOMETRY(bytes) | HdbValue::POINT(bytes) => {
            hex_text(bytes)
        }
        HdbValue::LONGDATE(value) => moment_text(&value.to_string()),
        HdbValue::SECONDDATE(value) => moment_text(&value.to_string()),
        HdbValue::ARRAY(values) => {
            let values: Vec<String> = values
                .iter()
                .map(|value| plain_text(value).unwrap_or_else(|| "NULL".to_string()))
                .collect();
            format!("[{}]", values.join(", "))
        }
        other => other.to_string(),
    })
}

/// The foreign keys from and to the tables of a schema, with a line for every column.
fn keys_between_tables_query(schema: &str) -> String {
    let schema = literal(schema);
    format!(
        "-- name: ListKeysBetweenTables :many
             SELECT CONSTRAINT_NAME, SCHEMA_NAME, TABLE_NAME, COLUMN_NAME,
                    REFERENCED_SCHEMA_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME
             FROM SYS.REFERENTIAL_CONSTRAINTS
             WHERE SCHEMA_NAME = {schema} OR REFERENCED_SCHEMA_NAME = {schema}
             ORDER BY SCHEMA_NAME, TABLE_NAME, CONSTRAINT_NAME, POSITION"
    )
}

fn key_between_tables(row: &[Option<String>]) -> ForeignKey {
    let text = |index| text_at(row, index).to_string();
    ForeignKey {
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

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    rows: Option<u64>,
    large_object: Option<u32>,
    rows_in_a_round_trip: u32,
}

impl Limits {
    fn none() -> Self {
        Self {
            rows: None,
            large_object: None,
            rows_in_a_round_trip: ROWS_IN_A_ROUND_TRIP_OF_AN_EXPORT,
        }
    }

    fn of_a_grid() -> Self {
        Self {
            rows: Some(MAX_RESULT_ROWS as u64),
            large_object: Some(LARGE_OBJECT_PREVIEW),
            rows_in_a_round_trip: MAX_RESULT_ROWS as u32,
        }
    }
}

struct Request<'a> {
    schema: &'a str,
    tenant: Option<&'a str>,
    text: &'a str,
    kind: StatementKind,
    in_a_transaction: bool,
    reads_only: bool,
    may_switch_the_schema: bool,
    limits: Limits,
    /// Looked at between two rows.
    stop: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatementKind {
    Explain(String),
    /// Commits whatever is open before it and after it.
    Definition,
    /// `COMMIT` or `ROLLBACK`, but not to a savepoint.
    EndOfTransaction,
    /// Blocks, calls and `SET`, after which the session may be in another schema.
    MayChangeTheSession,
    Other,
}

const DEFINITION_STARTERS: &[&str] = &[
    "ALTER",
    "ANNOTATE",
    "COMMENT",
    "CREATE",
    "DROP",
    "GRANT",
    "IMPORT",
    "RECOMPILE",
    "REFRESH",
    "RENAME",
    "REVOKE",
    "TRUNCATE",
];

impl StatementKind {
    fn of(sql: &str) -> Self {
        let reading = sql_script::read(sql, ScriptDialect::SapHana);
        let Some(first) = reading.code.first() else {
            return Self::Other;
        };
        let second_is = |words: &[&str]| {
            reading
                .code
                .get(1)
                .is_some_and(|second| second.is_any(words))
        };
        if first.is("EXPLAIN") {
            explained_statement(sql).map_or(Self::Other, |statement| {
                Self::Explain(statement.to_string())
            })
        } else if first.is("COMMIT")
            || (first.is("ROLLBACK") && !reading.code.iter().any(|code| code.is("TO")))
        {
            Self::EndOfTransaction
        } else if first.is_any(&["SET", "DO", "BEGIN", "CALL", "CONNECT", "EXEC", "EXECUTE"])
            || (first.is("ALTER") && second_is(&["SYSTEM", "SESSION"]))
        {
            Self::MayChangeTheSession
        } else if first.is_any(DEFINITION_STARTERS) {
            Self::Definition
        } else {
            Self::Other
        }
    }
}

/// What `EXPLAIN` or `EXPLAIN PLAN FOR` is about. `None` where the reader names the
/// plan, and so wants the statement as it is.
fn explained_statement(sql: &str) -> Option<&str> {
    let reading = sql_script::read(sql, ScriptDialect::SapHana);
    let mut code = reading.code.iter();
    code.next().filter(|first| first.is("EXPLAIN"))?;
    let mut next = code.next()?;
    if next.is("PLAN") {
        code.next().filter(|word| word.is("FOR"))?;
        next = code.next()?;
    }
    sql.get(next.start..)
}

/// Refuses what is not one query. The server runs what passes in a read-only
/// transaction as well.
fn check_reads_only(sql: &str) -> Result<()> {
    check_console_statement(sql, Language::SapHana)
}

/// Collects the rows of a query of ours.
#[derive(Default)]
struct Rows(Vec<Cells>);

impl RowSink for Rows {
    fn write_columns(&mut self, _columns: &[String]) -> Result<()> {
        Ok(())
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        self.0.push(row.to_vec());
        Ok(())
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

/// The statement the console is running, as something that can be stopped from
/// outside the call that runs it.
#[derive(Default)]
struct InterruptibleStatement {
    current: Mutex<Option<StopTarget>>,
}

#[derive(Debug, Clone)]
struct StopTarget {
    tag: String,
    connection_id: u32,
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
    fn register(&self, tag: &str, connection_id: u32) -> Registration<'_> {
        let (abandon, abandoned) = smol::channel::bounded(1);
        let stop = Arc::new(AtomicBool::new(false));
        *self.lock() = Some(StopTarget {
            tag: tag.to_string(),
            connection_id,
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

fn cancel_statement(connection_id: u32) -> String {
    format!("ALTER SYSTEM CANCEL WORK IN SESSION '{connection_id}'")
}

fn disconnect_statement(connection_id: u32) -> String {
    format!("ALTER SYSTEM DISCONNECT SESSION '{connection_id}'")
}

/// The console's connection while one call uses it. A connection that is not put
/// back is gone, and whatever transaction it held is gone with it.
struct ConsoleLoan<'a> {
    provider: &'a SapHanaProvider,
    slot: AsyncMutexGuard<'a, Option<Session>>,
}

impl ConsoleLoan<'_> {
    async fn take(&mut self) -> Result<Session> {
        if let Some(session) = self.slot.take() {
            if session.last_used.elapsed() < TRUSTED_WHILE_IDLE {
                return Ok(session);
            }
            let is_alive = matches!(
                tokio::time::timeout(CONTROL_TIMEOUT, session.execute(ASK_IF_ALIVE)).await,
                Ok(Ok(()))
            );
            // The driver may have answered from a connection it has just made.
            if is_alive && session.connection()?.id().await == session.connection_id {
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
        self.provider.open_session().await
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

const ASK_IF_ALIVE: &str = "SELECT 1 FROM DUMMY";

/// A column's type as the catalogue keeps it: the name in one place, the length
/// and the digits in others.
fn column_type(name: &str, length: Option<i64>, scale: Option<i64>) -> String {
    match (name, length, scale) {
        ("DECIMAL", Some(length), Some(scale)) => format!("{name}({length},{scale})"),
        (
            "CHAR" | "VARCHAR" | "NCHAR" | "NVARCHAR" | "ALPHANUM" | "SHORTTEXT" | "BINARY"
            | "VARBINARY" | "REAL_VECTOR",
            Some(length),
            _,
        ) if length > 0 => format!("{name}({length})"),
        _ => name.to_string(),
    }
}

/// The columns of tables and of views, which the catalogue keeps apart.
fn describe_columns_query(name: &str, schema: &str, table: Option<&str>) -> String {
    let and_the = |column: &str| {
        table
            .map(|table| format!("AND {column} = {}", literal(table)))
            .unwrap_or_default()
    };
    let schema = literal(schema);
    format!(
        "-- name: {name} :many
             SELECT TABLE_NAME, COLUMN_NAME, DATA_TYPE_NAME, LENGTH, SCALE, IS_NULLABLE,
                    DEFAULT_VALUE, GENERATION_TYPE, POSITION
             FROM SYS.TABLE_COLUMNS
             WHERE SCHEMA_NAME = {schema} {}
             UNION ALL
             SELECT VIEW_NAME, COLUMN_NAME, DATA_TYPE_NAME, LENGTH, SCALE, IS_NULLABLE,
                    DEFAULT_VALUE, NULL, POSITION
             FROM SYS.VIEW_COLUMNS
             WHERE SCHEMA_NAME = {schema} {}
             ORDER BY 1, 9",
        and_the("TABLE_NAME"),
        and_the("VIEW_NAME")
    )
}

fn list_key_columns_query(name: &str, schema: &str, table: Option<&str>) -> String {
    let and_the_table = table
        .map(|table| format!("AND TABLE_NAME = {}", literal(table)))
        .unwrap_or_default();
    format!(
        "-- name: {name} :many
             SELECT TABLE_NAME, COLUMN_NAME, IS_PRIMARY_KEY, IS_UNIQUE_KEY, CONSTRAINT_NAME
             FROM SYS.CONSTRAINTS
             WHERE SCHEMA_NAME = {} {and_the_table}
             ORDER BY TABLE_NAME, CONSTRAINT_NAME, POSITION",
        literal(schema)
    )
}

/// The key each column belongs to, by table and column. A unique constraint over
/// several columns makes none of them unique.
fn key_columns(rows: &[Cells]) -> HashMap<(String, String), &'static str> {
    let mut widths: HashMap<(&str, &str), usize> = HashMap::new();
    for row in rows {
        *widths
            .entry((text_at(row, 0), text_at(row, 4)))
            .or_default() += 1;
    }
    let mut keys = HashMap::new();
    for row in rows {
        let place = (text_at(row, 0).to_string(), text_at(row, 1).to_string());
        if text_at(row, 2) == "TRUE" {
            keys.insert(place, "PRI");
        } else if text_at(row, 3) == "TRUE"
            && widths.get(&(text_at(row, 0), text_at(row, 4))) == Some(&1)
        {
            keys.entry(place).or_insert("UNI");
        }
    }
    keys
}

fn described_column(
    row: &[Option<String>],
    keys: &HashMap<(String, String), &'static str>,
) -> (String, ColumnInfo) {
    let table = text_at(row, 0).to_string();
    let name = text_at(row, 1).to_string();
    let generation = text_at(row, 7);
    let extra = if generation.contains("IDENTITY") {
        EXTRA_IDENTITY
    } else if generation.starts_with("ALWAYS") {
        EXTRA_GENERATED
    } else {
        ""
    };
    let column = ColumnInfo {
        data_type: column_type(text_at(row, 2), number_at(row, 3), number_at(row, 4)),
        is_nullable: text_at(row, 5) == "TRUE",
        column_key: keys
            .get(&(table.clone(), name.clone()))
            .map(|key| key.to_string()),
        default_value: cell_at(row, 6).map(str::to_string),
        extra: extra.to_string(),
        name,
    };
    (table, column)
}

impl SapHanaProvider {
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
            notes: Mutex::new(Vec::new()),
        }
    }

    fn lock_notes(&self) -> std::sync::MutexGuard<'_, Vec<(String, String)>> {
        self.notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Nobody asks for the notes of some statements, so only the last ones are kept.
    fn keep_note(&self, sql: &str, answer: &Answer) {
        let Some(note) = answer.note() else {
            return;
        };
        let mut notes = self.lock_notes();
        notes.push((sql.to_string(), note));
        let surplus = notes.len().saturating_sub(MOST_NOTES_KEPT);
        notes.drain(..surplus);
    }

    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let provider = Self::new(config.clone(), None);
        provider.ping().await?;
        Ok(provider)
    }

    async fn open_session(&self) -> Result<Session> {
        Session::open(&self.config, &self.password).await
    }

    /// Reads the catalogue, once more on a new connection where the kept one turns
    /// out to be dead.
    async fn read_catalogue(&self, sql: &str) -> Result<Vec<Cells>> {
        let mut slot = self.catalogue.lock().await;
        if let Some(session) = slot.take() {
            let answer = session.fetch(sql).await;
            if session.is_usable.load(Ordering::SeqCst) {
                *slot = Some(session);
                return answer;
            }
            if let Err(error) = answer {
                log::info!("reconnecting to SAP HANA: {error:#}");
            }
        }
        let session = self.open_session().await?;
        let answer = session.fetch(sql).await;
        if session.is_usable.load(Ordering::SeqCst) {
            *slot = Some(session);
        }
        answer
    }

    /// Runs a statement that changes something, and so must not be sent twice. The
    /// connection is asked to answer first instead.
    async fn change_schema(&self, sql: &str) -> Result<()> {
        self.ping().await?;
        let mut slot = self.catalogue.lock().await;
        let session = match slot.take() {
            Some(session) => session,
            None => self.open_session().await?,
        };
        let answer = session.execute(sql).await;
        if session.is_usable.load(Ordering::SeqCst) {
            *slot = Some(session);
        }
        answer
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
        let text = sql_script::as_the_server_takes_it(sql, ScriptDialect::SapHana);
        anyhow::ensure!(!text.trim().is_empty(), "there is no statement to run");
        let kind = StatementKind::of(&text);
        let arrival = self.statements.arrive();
        let mut console = self.lend_console().await;
        let running = self.statements.start(arrival)?;
        anyhow::ensure!(
            self.transaction_open_since().is_none() || kind != StatementKind::Definition,
            "SAP HANA commits the open transaction with a statement like this one. Commit it or \
             roll it back first, and then run the statement"
        );
        let mut session = console.take().await?;
        let registration = self
            .interruptible
            .register(running.tag(), session.connection_id);
        // A cancel that came while the connection was being opened found no session
        // to stop, so the statement must not be sent at all.
        if running.was_cancelled() {
            console.put_back(session);
            return Err(StatementCancelled.into());
        }

        let had_a_transaction = self.transaction_open_since().is_some();
        let ends_the_transaction = kind == StatementKind::EndOfTransaction;
        let request = Request {
            schema,
            tenant: tenant(&self.config),
            text: &text,
            may_switch_the_schema: kind == StatementKind::MayChangeTheSession,
            kind,
            in_a_transaction: had_a_transaction,
            reads_only,
            limits,
            stop: registration.stop.clone(),
        };
        let ended = {
            let abandoned = pin!(registration.abandoned.recv());
            let work = pin!(session.run(&request, sink));
            match select(abandoned, work).await {
                Either::Left(_) => None,
                Either::Right((ended, _)) => Some(ended),
            }
        };
        let Some(Outcome {
            result,
            mut is_usable,
        }) = ended
        else {
            return Err(if had_a_transaction {
                anyhow::Error::from(StatementCancelled)
                    .context("The connection was closed, and the open transaction was rolled back")
            } else {
                StatementCancelled.into()
            });
        };
        let was_rolled_back = result
            .as_ref()
            .err()
            .is_some_and(|error| server_code(error) == Some(CANCELLED));
        if is_usable
            && had_a_transaction
            && (was_rolled_back || (ends_the_transaction && result.is_ok()))
        {
            is_usable = self.leave_the_transaction(&session).await;
        }
        if is_usable {
            console.put_back(session);
        }
        if let Ok(answer) = &result {
            self.keep_note(sql, answer);
        }
        result.map(|answer| answer.rows_affected).map_err(|error| {
            let was_stopped = running.was_cancelled()
                && (!is_usable || was_rolled_back || registration.stop.load(Ordering::SeqCst));
            let error = if was_stopped {
                StatementCancelled.into()
            } else {
                error
            };
            if !had_a_transaction {
                error
            } else if !is_usable {
                error.context("The connection was closed, and the open transaction was rolled back")
            } else if was_rolled_back {
                error.context("SAP HANA rolled back the open transaction with the statement")
            } else {
                error
            }
        })
    }

    /// Goes back to committing each statement. `false` where the session cannot be
    /// used any more.
    async fn leave_the_transaction(&self, session: &Session) -> bool {
        self.note_transaction(false);
        match session.connection() {
            Ok(connection) => {
                connection.set_auto_commit(true).await;
                true
            }
            Err(error) => {
                log::warn!("leaving a transaction: {error:#}");
                false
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

    /// Asks the server for `request` over a connection of its own, unless the
    /// statement is over by then.
    async fn ask_about(&self, target: &StopTarget, request: &str) -> Result<Interrupted> {
        let control = tokio::time::timeout(CONTROL_TIMEOUT, self.open_session())
            .await
            .context("Timed out opening a connection to stop the statement")?
            .context("Failed to open a connection to stop the statement")?;
        // Opening it took time, and the session may have gone on to something else
        // since.
        if self.interruptible.find(&target.tag).is_none() {
            return Ok(Interrupted::NothingRunning);
        }
        tokio::time::timeout(CONTROL_TIMEOUT, control.execute(request))
            .await
            .context("Timed out asking the server to stop the statement")?
            .map_err(|error| {
                if server_code(&error) == Some(MISSING_RIGHT) {
                    error.context(
                        "SAP HANA did not let this account stop a session: that needs the \
                         SESSION ADMIN privilege",
                    )
                } else {
                    error
                }
            })?;
        Ok(Interrupted::Requested)
    }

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
        self.run_in_console(schema, sql, reads_only, Limits::none(), &mut exported)
            .await?;
        if !exported.has_columns {
            exported.sink.write_columns(&[])?;
        }
        Ok(exported.row_count)
    }
}

#[async_trait]
impl DbProvider for SapHanaProvider {
    async fn ping(&self) -> Result<()> {
        self.read_catalogue(ASK_IF_ALIVE)
            .await
            .context("Ping failed")?;
        Ok(())
    }

    /// The schemas the account may look into, its own first, and without those of
    /// the server.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .read_catalogue(
                "-- name: ListSchemas :many
             SELECT SCHEMA_NAME
             FROM SYS.SCHEMAS
             WHERE SCHEMA_NAME = CURRENT_USER
                OR (HAS_PRIVILEGES = 'TRUE'
                    AND SCHEMA_NAME <> 'SYS'
                    AND LEFT(SCHEMA_NAME, 4) <> '_SYS')
             ORDER BY CASE WHEN SCHEMA_NAME = CURRENT_USER THEN 0 ELSE 1 END, SCHEMA_NAME",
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
        let schema = literal(schema);
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListTables :many
             SELECT TABLE_NAME, 'TABLE' FROM SYS.TABLES WHERE SCHEMA_NAME = {schema}
             UNION ALL
             SELECT VIEW_NAME, 'VIEW' FROM SYS.VIEWS WHERE SCHEMA_NAME = {schema}
             ORDER BY 1"
            ))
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
        let keys = self
            .read_catalogue(&list_key_columns_query(
                "ListKeyColumnsOfTable",
                schema,
                Some(table),
            ))
            .await
            .context("Failed to list the keys of the table")?;
        let keys = key_columns(&keys);
        let rows = self
            .read_catalogue(&describe_columns_query(
                "DescribeTable",
                schema,
                Some(table),
            ))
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

    async fn describe_database(
        &self,
        schema: &str,
        _tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let keys = self
            .read_catalogue(&list_key_columns_query(
                "ListKeyColumnsOfSchema",
                schema,
                None,
            ))
            .await
            .context("Failed to list the keys of the schema")?;
        let keys = key_columns(&keys);
        let rows = self
            .read_catalogue(&describe_columns_query("DescribeSchema", schema, None))
            .await
            .context("Failed to describe the schema")?;
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in &rows {
            let (table, column) = described_column(row, &keys);
            columns.entry(table).or_default().push(column);
        }
        Ok(columns)
    }

    async fn execute_query(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = self
            .run_in_console(schema, sql, false, Limits::of_a_grid(), &mut grid)
            .await?;
        Ok(grid.into_result(rows_affected, start))
    }

    async fn execute_read_only(&self, schema: &str, query: &str) -> Result<QueryResult> {
        check_reads_only(query)?;
        let mut session = self
            .open_session()
            .await
            .context("Failed to open a read-only connection to SAP HANA")?;
        let text = sql_script::as_the_server_takes_it(query, ScriptDialect::SapHana);
        let request = Request {
            schema,
            tenant: tenant(&self.config),
            text: &text,
            kind: StatementKind::of(&text),
            in_a_transaction: false,
            reads_only: true,
            may_switch_the_schema: false,
            limits: Limits::of_a_grid(),
            stop: Arc::default(),
        };
        let start = Instant::now();
        let mut grid = GridRows::default();
        let answer = session.run(&request, &mut grid).await.result?;
        self.keep_note(query, &answer);
        Ok(grid.into_result(answer.rows_affected, start))
    }

    async fn execute_guarded(&self, schema: &str, sql: &str) -> Result<QueryResult> {
        check_reads_only(sql)?;
        let start = Instant::now();
        let mut grid = GridRows::default();
        let rows_affected = self
            .run_in_console(schema, sql, true, Limits::of_a_grid(), &mut grid)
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

    /// The server opens a transaction by itself once statements are not committed
    /// one by one. `abandoned_after` has nothing to go to: how long a session may sit
    /// idle is a setting of the server. It rolls back when the connection closes,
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
        session.connection()?.set_auto_commit(false).await;
        if self.config.read_only
            && let Err(error) = session.execute("SET TRANSACTION READ ONLY").await
        {
            if session.is_usable.load(Ordering::SeqCst) {
                session.connection()?.set_auto_commit(true).await;
                console.put_back(session);
            }
            return Err(error).context("Failed to begin the transaction");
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
        let answer = session.execute("COMMIT").await;
        // A connection made anew by the driver has nothing of the transaction.
        let is_the_same = session.connection()?.id().await == session.connection_id;
        if !session.is_usable.load(Ordering::SeqCst) || !is_the_same {
            answer.context("Failed to commit the transaction")?;
            anyhow::bail!(
                "the connection was lost before the commit, and the server has rolled back the \
                 transaction"
            );
        }
        if answer.is_err() || self.leave_the_transaction(&session).await {
            console.put_back(session);
        }
        answer.context("Failed to commit the transaction")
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
        match session.execute("ROLLBACK").await {
            Ok(()) => {
                if self.leave_the_transaction(&session).await {
                    console.put_back(session);
                }
            }
            Err(error) => log::warn!("rolling back by closing the connection: {error:#}"),
        }
        Ok(())
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        *self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take_notes(&self, sql: &str) -> Vec<String> {
        let mut taken = Vec::new();
        self.lock_notes().retain(|(statement, note)| {
            let is_wanted = statement == sql;
            if is_wanted {
                taken.push(note.clone());
            }
            !is_wanted
        });
        taken
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// Either request goes over another connection. The server rolls back the
    /// transaction of a statement it cancels.
    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let Some(target) = self.session_running(&running.tag).await else {
            return Ok(Interrupted::NothingRunning);
        };
        target.stop.store(true, Ordering::SeqCst);
        match how {
            Interrupt::Statement => {
                let refused = match self
                    .ask_about(&target, &cancel_statement(target.connection_id))
                    .await
                {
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
            Interrupt::Session => {
                let answer = self
                    .ask_about(&target, &disconnect_statement(target.connection_id))
                    .await;
                if matches!(answer, Ok(Interrupted::NothingRunning)) {
                    return answer;
                }
                if target.abandon.try_send(()).is_err() {
                    log::debug!("the statement ended while its session was being ended");
                }
                answer.context(
                    "The server did not end the session, so its connection was closed instead. \
                     The server may go on with the statement until it notices",
                )
            }
        }
    }

    async fn get_table_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let rows = self
            .read_catalogue(&format!(
                "CALL SYS.GET_OBJECT_DEFINITION({}, {})",
                literal(schema),
                literal(table)
            ))
            .await
            .with_context(|| {
                format!(
                    "Failed to read the definition of {}",
                    qualified(schema, table)
                )
            })?;
        // Schema, name, object identifier, type, and then the statement.
        let definition = rows
            .first()
            .and_then(|row| {
                row.iter()
                    .flatten()
                    .find(|cell| cell.trim_start().to_uppercase().starts_with("CREATE"))
            })
            .with_context(|| {
                format!(
                    "the server does not show the definition of {}",
                    qualified(schema, table)
                )
            })?;
        Ok(format!(
            "{};\n",
            definition.trim_end().trim_end_matches(';').trim_end()
        ))
    }

    async fn get_database_ddl(&self, schema: &str) -> Result<String> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: GetSchemaOwner :one
             SELECT SCHEMA_OWNER FROM SYS.SCHEMAS WHERE SCHEMA_NAME = {}",
                literal(schema)
            ))
            .await
            .context("Failed to query schema metadata")?;
        let row = rows
            .first()
            .with_context(|| format!("there is no schema {} in this database", quoted(schema)))?;
        let owner = cell_at(row, 0)
            .map(|owner| format!(" OWNED BY {}", quoted(owner)))
            .unwrap_or_default();
        Ok(format!("CREATE SCHEMA {}{owner};\n", quoted(schema)))
    }

    async fn list_views(&self, schema: &str) -> Result<Vec<String>> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListViews :many
             SELECT VIEW_NAME FROM SYS.VIEWS WHERE SCHEMA_NAME = {} ORDER BY VIEW_NAME",
                literal(schema)
            ))
            .await
            .context("Failed to list views")?;
        Ok(rows.iter().map(|row| text_at(row, 0).to_string()).collect())
    }

    async fn list_indexes(&self, schema: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListIndexes :many
             SELECT INDEX_.INDEX_NAME, INDEX_.INDEX_TYPE, INDEX_.CONSTRAINT, COLUMN_.COLUMN_NAME,
                    COLUMN_.ASCENDING_ORDER
             FROM SYS.INDEXES INDEX_
             JOIN SYS.INDEX_COLUMNS COLUMN_
               ON COLUMN_.SCHEMA_NAME = INDEX_.SCHEMA_NAME
              AND COLUMN_.TABLE_NAME = INDEX_.TABLE_NAME
              AND COLUMN_.INDEX_NAME = INDEX_.INDEX_NAME
             WHERE INDEX_.SCHEMA_NAME = {} AND INDEX_.TABLE_NAME = {}
             ORDER BY INDEX_.INDEX_NAME, COLUMN_.POSITION",
                literal(schema),
                literal(table)
            ))
            .await
            .context("Failed to list indexes")?;
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for row in &rows {
            let name = text_at(row, 0);
            if indexes.last().is_none_or(|index| index.name != name) {
                let constraint = text_at(row, 2);
                indexes.push(IndexInfo {
                    name: name.to_string(),
                    columns: Vec::new(),
                    unique: constraint.contains("UNIQUE") || constraint.contains("PRIMARY"),
                    index_type: text_at(row, 1).to_string(),
                });
            }
            let direction = if text_at(row, 4) == "FALSE" {
                " DESC"
            } else {
                ""
            };
            if let Some(index) = indexes.last_mut() {
                index
                    .columns
                    .push(format!("{}{direction}", text_at(row, 3)));
            }
        }
        Ok(indexes)
    }

    async fn list_foreign_keys(&self, schema: &str, table: &str) -> Result<Vec<FkInfo>> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListForeignKeys :many
             SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_SCHEMA_NAME, REFERENCED_TABLE_NAME,
                    REFERENCED_COLUMN_NAME
             FROM SYS.REFERENTIAL_CONSTRAINTS
             WHERE SCHEMA_NAME = {} AND TABLE_NAME = {}
             ORDER BY CONSTRAINT_NAME, POSITION",
                literal(schema),
                literal(table)
            ))
            .await
            .context("Failed to list foreign keys")?;
        Ok(rows
            .iter()
            .map(|row| {
                let (to_schema, to_table) = (text_at(row, 2), text_at(row, 3));
                FkInfo {
                    name: text_at(row, 0).to_string(),
                    from_column: text_at(row, 1).to_string(),
                    to_table: if to_schema == schema {
                        to_table.to_string()
                    } else {
                        format!("{to_schema}.{to_table}")
                    },
                    to_column: text_at(row, 4).to_string(),
                }
            })
            .collect())
    }

    async fn list_keys_between_tables(&self, schema: &str) -> Result<Vec<ForeignKey>> {
        let rows = self
            .read_catalogue(&keys_between_tables_query(schema))
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(ForeignKey::from_lines(
            rows.iter().map(|row| key_between_tables(row)),
        ))
    }

    /// Older releases do not show the condition in the catalogue, only in the
    /// definition of the table.
    async fn list_check_constraints(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let answer = self
            .read_catalogue(&format!(
                "-- name: ListCheckConstraints :many
             SELECT DISTINCT CONSTRAINT_NAME, CHECK_CONDITION
             FROM SYS.CONSTRAINTS
             WHERE SCHEMA_NAME = {} AND TABLE_NAME = {} AND CHECK_CONDITION IS NOT NULL
             ORDER BY CONSTRAINT_NAME",
                literal(schema),
                literal(table)
            ))
            .await;
        let rows = match answer {
            Err(error) if server_code(&error) == Some(NO_SUCH_COLUMN) => {
                log::info!("the catalogue has no conditions of constraints: {error:#}");
                return Ok(Vec::new());
            }
            answer => answer.context("Failed to list check constraints")?,
        };
        Ok(rows
            .iter()
            .map(|row| CheckConstraintInfo {
                name: text_at(row, 0).to_string(),
                expression: text_at(row, 1).to_string(),
            })
            .collect())
    }

    async fn list_procedures(&self, schema: &str) -> Result<Vec<ProcedureInfo>> {
        let schema = literal(schema);
        let mut routines = Vec::new();
        for (kind, sql) in [
            (
                ProcedureKind::Procedure,
                format!(
                    "-- name: ListProcedures :many
             SELECT PROCEDURE_NAME, DEFINITION FROM SYS.PROCEDURES
             WHERE SCHEMA_NAME = {schema} ORDER BY PROCEDURE_NAME"
                ),
            ),
            (
                ProcedureKind::Function,
                format!(
                    "-- name: ListFunctions :many
             SELECT FUNCTION_NAME, DEFINITION FROM SYS.FUNCTIONS
             WHERE SCHEMA_NAME = {schema} ORDER BY FUNCTION_NAME"
                ),
            ),
        ] {
            let rows = self
                .read_catalogue(&sql)
                .await
                .context("Failed to list procedures")?;
            routines.extend(rows.iter().map(|row| ProcedureInfo {
                name: text_at(row, 0).to_string(),
                kind: kind.clone(),
                definition: cell_at(row, 1).map(str::to_string),
            }));
        }
        Ok(routines)
    }

    async fn list_triggers(&self, schema: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListTriggers :many
             SELECT TRIGGER_NAME, TRIGGER_EVENT, TRIGGER_ACTION_TIME, SUBJECT_TABLE_NAME,
                    DEFINITION
             FROM SYS.TRIGGERS
             WHERE SUBJECT_TABLE_SCHEMA = {} AND SUBJECT_TABLE_NAME = {}
             ORDER BY TRIGGER_NAME",
                literal(schema),
                literal(table)
            ))
            .await
            .context("Failed to list triggers")?;
        Ok(rows
            .iter()
            .map(|row| TriggerInfo {
                name: text_at(row, 0).to_string(),
                event: text_at(row, 1).to_string(),
                timing: text_at(row, 2).to_string(),
                table_name: text_at(row, 3).to_string(),
                definition: cell_at(row, 4).map(str::to_string),
            })
            .collect())
    }

    /// Without the current value, which the server does not keep in its catalogue.
    async fn list_sequences(&self, schema: &str) -> Result<Vec<SequenceInfo>> {
        let rows = self
            .read_catalogue(&format!(
                "-- name: ListSequences :many
             SELECT SEQUENCE_NAME, INCREMENT_BY
             FROM SYS.SEQUENCES
             WHERE SCHEMA_NAME = {} AND LEFT(SEQUENCE_NAME, 5) <> '_SYS_'
             ORDER BY SEQUENCE_NAME",
                literal(schema)
            ))
            .await
            .context("Failed to list sequences")?;
        Ok(rows
            .iter()
            .map(|row| SequenceInfo {
                name: text_at(row, 0).to_string(),
                current_value: None,
                increment: number_at(row, 1),
            })
            .collect())
    }

    /// The server shows an account only what it may see of the others.
    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let users = self
            .read_catalogue(
                "-- name: ListUsers :many
             SELECT USER_NAME FROM SYS.USERS
             WHERE LEFT(USER_NAME, 4) <> '_SYS'
             ORDER BY USER_NAME",
            )
            .await
            .context("Failed to list users")?;
        let granted = self
            .read_catalogue(
                "-- name: ListGrantedRoles :many
             SELECT GRANTEE, ROLE_NAME FROM SYS.GRANTED_ROLES
             WHERE GRANTEE_TYPE = 'USER'
             ORDER BY GRANTEE, ROLE_NAME",
            )
            .await
            .context("Failed to list the users' roles")?;
        let mut grants: HashMap<&str, Vec<String>> = HashMap::new();
        for row in &granted {
            let grantee = text_at(row, 0);
            grants.entry(grantee).or_default().push(format!(
                "GRANT {} TO {}",
                quoted(text_at(row, 1)),
                quoted(grantee)
            ));
        }
        Ok(users
            .iter()
            .map(|row| {
                let name = text_at(row, 0);
                UserInfo {
                    grants: grants.remove(name).unwrap_or_default(),
                    name: name.to_string(),
                    host: String::new(),
                }
            })
            .collect())
    }

    async fn truncate_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(&format!("TRUNCATE TABLE {}", qualified(schema, table)))
            .await
            .context("Failed to truncate table")
    }

    async fn drop_table(&self, schema: &str, table: &str) -> Result<()> {
        self.change_schema(&format!("DROP TABLE {}", qualified(schema, table)))
            .await
            .context("Failed to drop table")
    }

    async fn rename_table(&self, schema: &str, old_name: &str, new_name: &str) -> Result<()> {
        self.change_schema(&format!(
            "RENAME TABLE {} TO {}",
            qualified(schema, old_name),
            quoted(new_name)
        ))
        .await
        .context("Failed to rename table")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_only::is_refusal;

    #[test]
    fn keys_are_read_for_a_whole_schema_with_their_columns_in_pairs() {
        let query = keys_between_tables_query("it's");
        assert!(query.contains("SCHEMA_NAME = 'it''s' OR REFERENCED_SCHEMA_NAME = 'it''s'"));
        assert!(query.ends_with("CONSTRAINT_NAME, POSITION"));
        let line = |column: &str, referenced: &str| {
            [
                "OF_ORDER", "SHOP", "ITEMS", column, "SALES", "ORDERS", referenced,
            ]
            .map(|cell| Some(cell.to_string()))
        };
        let keys = ForeignKey::from_lines(
            [line("ORDER_ID", "ID"), line("REGION", "AREA")]
                .iter()
                .map(|line| key_between_tables(line)),
        );
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].from_database, "SHOP");
        assert_eq!(keys[0].to_database, "SALES");
        assert_eq!(
            keys[0].columns,
            [
                ("ORDER_ID".to_string(), "ID".to_string()),
                ("REGION".to_string(), "AREA".to_string()),
            ]
        );
    }

    fn cells(row: &[&str]) -> Cells {
        row.iter()
            .map(|cell| (!cell.is_empty()).then(|| cell.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn the_first_of_several_results_is_shown_and_the_others_are_counted() {
        let columns =
            |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
        let mut grid = GridRows::default();
        let mut answer = Answer::default();
        let mut shown = Vec::new();
        for names in [&["A", "B"][..], &["C"], &["D", "E", "F"]] {
            shown.push(answer.shows(&columns(names), &mut grid).expect("taken"));
        }
        assert_eq!(shown, [true, false, false]);
        assert_eq!(grid.columns, ["A", "B"]);
        assert_eq!(answer.width, Some(2));

        let provider = SapHanaProvider::new(ConnectionConfig::default(), None);
        provider.keep_note("SELECT 1 FROM DUMMY", &Answer::default());
        assert!(provider.take_notes("SELECT 1 FROM DUMMY").is_empty());
        provider.keep_note("CALL P()", &answer);
        let notes = provider.take_notes("CALL P()");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("2 more results"), "{notes:?}");
        assert!(provider.take_notes("CALL P()").is_empty());
    }

    #[test]
    fn an_error_of_the_server_keeps_its_number_under_the_drivers_wrapping() {
        let refused = driver_error(HdbError::Io {
            source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        });
        assert!(crate::is_transport_error(&refused), "{refused:#}");
        let broken = driver_error(HdbError::Authentication {
            source: Box::new(HdbError::ConnectionBroken { source: None }),
        });
        assert!(crate::is_transport_error(&broken), "{broken:#}");
        assert_eq!(server_code(&broken), None);
        let wrapped = anyhow::Error::from(ServerError {
            code: CANCELLED,
            message: "current operation cancelled by request".to_string(),
        })
        .context("Failed to read");
        assert_eq!(server_code(&wrapped), Some(CANCELLED));
    }

    #[test]
    fn certificates_are_taken_out_of_a_pem_file_one_by_one() {
        let pem = "a comment\n-----BEGIN CERTIFICATE-----\nAQID\nBA==\n-----END CERTIFICATE-----\n\
                   -----BEGIN CERTIFICATE-----\nBQ==\n-----END CERTIFICATE-----\n";
        assert_eq!(
            certificates_of(pem).expect("two certificates"),
            [vec![1, 2, 3, 4], vec![5]]
        );
        assert!(certificates_of("-----BEGIN CERTIFICATE-----\nAQID").is_err());
        assert!(certificates_of("nothing").expect("none").is_empty());
    }

    #[test]
    fn a_tenant_is_named_only_where_there_is_one() {
        let config = |database: Option<&str>| ConnectionConfig {
            database: database.map(str::to_string),
            ..ConnectionConfig::default()
        };
        assert_eq!(tenant(&config(Some(" HXE "))), Some("HXE"));
        assert_eq!(tenant(&config(Some(""))), None);
        assert_eq!(tenant(&config(None)), None);
    }

    #[test]
    fn statements_are_told_apart_by_what_they_do_to_a_session() {
        assert_eq!(
            StatementKind::of("EXPLAIN PLAN FOR SELECT 1 FROM DUMMY"),
            StatementKind::Explain("SELECT 1 FROM DUMMY".to_string())
        );
        assert_eq!(
            StatementKind::of("EXPLAIN PLAN SET STATEMENT_NAME = 'a' FOR SELECT 1 FROM DUMMY"),
            StatementKind::Other
        );
        for (sql, kind) in [
            ("/* a */ SELECT 1 FROM DUMMY", StatementKind::Other),
            ("UPSERT t VALUES (1) WITH PRIMARY KEY", StatementKind::Other),
            (
                "CREATE COLUMN TABLE t (a INTEGER)",
                StatementKind::Definition,
            ),
            ("COMMIT", StatementKind::EndOfTransaction),
            ("ROLLBACK", StatementKind::EndOfTransaction),
            ("ROLLBACK TO SAVEPOINT a", StatementKind::Other),
            ("SET SCHEMA shop", StatementKind::MayChangeTheSession),
            ("DO BEGIN END;", StatementKind::MayChangeTheSession),
            (
                "ALTER SYSTEM CLEAR SQL PLAN CACHE",
                StatementKind::MayChangeTheSession,
            ),
        ] {
            assert_eq!(StatementKind::of(sql), kind, "{sql}");
        }
    }

    #[test]
    fn a_read_only_console_reads_and_does_nothing_else() {
        for query in [
            "SELECT TOP 5 * FROM t -- all",
            "WITH a AS (SELECT 1 AS x FROM DUMMY) SELECT x FROM a;",
            "EXPLAIN PLAN FOR SELECT 1 FROM DUMMY",
        ] {
            check_reads_only(query).unwrap_or_else(|error| panic!("{query}: {error:#}"));
        }
        for query in [
            "UPSERT t VALUES (1)",
            "SELECT 1 FROM DUMMY; DROP TABLE t",
            "DO BEGIN DELETE FROM t; END;",
            "CALL p()",
            "SELECT s.NEXTVAL FROM DUMMY",
        ] {
            let error = check_reads_only(query).expect_err(query);
            assert!(is_refusal(&error), "{query}: {error:#}");
        }
    }

    #[test]
    fn values_read_the_way_the_server_takes_them() {
        assert_eq!(plain_text(&HdbValue::NULL), None);
        for (value, text) in [
            (HdbValue::BOOLEAN(true), "TRUE"),
            (HdbValue::BIGINT(i64::MAX), "9223372036854775807"),
            (HdbValue::STRING("каталог".to_string()), "каталог"),
            (HdbValue::BINARY(vec![0, 222, 15]), "00DE0F"),
            (
                HdbValue::ARRAY(vec![HdbValue::INT(1), HdbValue::NULL]),
                "[1, NULL]",
            ),
        ] {
            assert_eq!(plain_text(&value).as_deref(), Some(text));
        }
        assert_eq!(
            moment_text("2026-08-02T16:28:50.1250000"),
            "2026-08-02 16:28:50.125"
        );
        assert_eq!(
            moment_text("2026-08-02T16:28:50.0000000"),
            "2026-08-02 16:28:50"
        );
        assert_eq!(moment_text("2026-08-02T16:28:50"), "2026-08-02 16:28:50");
    }

    #[test]
    fn types_are_written_the_way_they_were_declared() {
        assert_eq!(column_type("DECIMAL", Some(10), Some(2)), "DECIMAL(10,2)");
        assert_eq!(column_type("DECIMAL", Some(34), None), "DECIMAL");
        assert_eq!(column_type("NVARCHAR", Some(50), None), "NVARCHAR(50)");
        assert_eq!(column_type("INTEGER", Some(10), Some(0)), "INTEGER");
        assert_eq!(column_type("REAL_VECTOR", Some(0), None), "REAL_VECTOR");
    }

    #[test]
    fn a_column_is_put_together_from_the_catalogue() {
        let keys = key_columns(&[
            cells(&["T", "ID", "TRUE", "TRUE", "PK"]),
            cells(&["T", "CODE", "FALSE", "TRUE", "UQ1"]),
            cells(&["T", "A", "FALSE", "TRUE", "UQ2"]),
            cells(&["T", "B", "FALSE", "TRUE", "UQ2"]),
        ]);
        let described = |row: &[&str]| described_column(&cells(row), &keys).1;
        let id = described(&[
            "T",
            "ID",
            "INTEGER",
            "10",
            "0",
            "FALSE",
            "",
            "BY DEFAULT AS IDENTITY",
            "1",
        ]);
        assert_eq!(
            (id.column_key.as_deref(), id.extra.as_str(), id.is_nullable),
            (Some("PRI"), EXTRA_IDENTITY, false)
        );
        let code = described(&["T", "CODE", "NVARCHAR", "9", "", "TRUE", "x", "", "2"]);
        assert_eq!(code.column_key.as_deref(), Some("UNI"));
        assert_eq!(code.default_value.as_deref(), Some("x"));
        let part = described(&["T", "A", "DATE", "10", "", "TRUE", "", "ALWAYS AS", "3"]);
        assert_eq!(
            (part.column_key, part.extra.as_str()),
            (None, EXTRA_GENERATED)
        );
    }

    #[test]
    fn a_name_cannot_get_out_of_the_queries_of_the_catalogue() {
        let query = describe_columns_query("DescribeTable", "S'HOP", Some("O'R"));
        assert!(query.contains("SCHEMA_NAME = 'S''HOP' AND TABLE_NAME = 'O''R'"));
        assert!(query.contains("AND VIEW_NAME = 'O''R'"));
        assert_eq!(qualified("a\"b", "c"), "\"a\"\"b\".\"c\"");
    }

    #[test]
    fn a_plan_is_indented_by_the_depth_of_its_operations() {
        assert_eq!(
            plan_line(&cells(&["1", "PROJECT", "T.A", "", "", "10.0", "0.5"])),
            "PROJECT: T.A (rows=10.0 cost=0.5)"
        );
        assert_eq!(
            plan_line(&cells(&["2", "TABLE SCAN", "", "SHOP", "T", "10.0", ""])),
            "  TABLE SCAN on SHOP.T (rows=10.0)"
        );
    }

    #[test]
    fn a_session_is_stopped_by_its_number() {
        assert_eq!(
            cancel_statement(200_012),
            "ALTER SYSTEM CANCEL WORK IN SESSION '200012'"
        );
        assert_eq!(
            disconnect_statement(200_012),
            "ALTER SYSTEM DISCONNECT SESSION '200012'"
        );
        let interruptible = InterruptibleStatement::default();
        let registration = interruptible.register("first", 7);
        assert!(interruptible.find("second").is_none());
        let target = interruptible.find("first").expect("it is running");
        target.stop.store(true, Ordering::SeqCst);
        assert!(registration.stop.load(Ordering::SeqCst));
        drop(registration);
        assert!(interruptible.find("first").is_none());
    }

    #[tokio::test]
    async fn a_connection_nobody_answers_is_reported_as_lost() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().expect("an address").port();
        drop(listener);
        let provider = SapHanaProvider::new(
            ConnectionConfig {
                host: "127.0.0.1".to_string(),
                port,
                username: "SYSTEM".to_string(),
                ..ConnectionConfig::default()
            },
            Some("password".to_string()),
        );
        let error = provider.ping().await.expect_err("nobody listens there");
        assert!(crate::is_transport_error(&error), "{error:#}");
        assert!(
            format!("{error:#}").contains("Failed to connect to SAP HANA"),
            "{error:#}"
        );
    }
}

/// Set SAP_HANA_TEST_URL=hana://user:password@host:port/tenant before running, then
/// use `cargo test -p db_client -- --include-ignored` to execute. The tenant may be
/// left out where the port is its own. Set SAP_HANA_TEST_TLS=1 for SAP HANA Cloud.
/// The user must be allowed to create schemas and to stop sessions; `SYSTEM` is.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::interrupt::is_interruption;
    use crate::read_only::is_refusal;
    use uuid::Uuid;

    fn test_config_from_env() -> ConnectionConfig {
        let url = std::env::var("SAP_HANA_TEST_URL")
            .expect("SAP_HANA_TEST_URL env var required for integration tests");
        let rest = url.strip_prefix("hana://").expect("hana://");
        let (userinfo, hostpart) = rest.rsplit_once('@').expect("user@host");
        let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (hostport, database) = hostpart.split_once('/').unwrap_or((hostpart, ""));
        let (host, port) = hostport.split_once(':').unwrap_or((hostport, "39013"));
        ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            host: host.to_string(),
            port: port.parse().expect("a port"),
            username: username.to_string(),
            password: password.to_string(),
            database: (!database.is_empty()).then(|| database.to_string()),
            auto_connect: false,
            ssl_mode: if std::env::var("SAP_HANA_TEST_TLS").is_ok() {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        }
    }

    async fn connected() -> Arc<SapHanaProvider> {
        Arc::new(
            SapHanaProvider::connect(&test_config_from_env())
                .await
                .expect("Failed to connect"),
        )
    }

    async fn run(provider: &SapHanaProvider, schema: &str, sql: &str) -> QueryResult {
        provider
            .execute_query(schema, sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
    }

    async fn cell(provider: &SapHanaProvider, schema: &str, sql: &str) -> Option<String> {
        run(provider, schema, sql).await.rows[0][0].clone()
    }

    async fn scratch_schema(provider: &SapHanaProvider) -> String {
        let schema = format!("ZDBT_{}", Uuid::new_v4().simple()).to_uppercase();
        run(provider, "", &format!("CREATE SCHEMA {schema}")).await;
        schema
    }

    async fn drop_schema(provider: &SapHanaProvider, schema: &str) {
        run(provider, "", &format!("DROP SCHEMA {schema} CASCADE")).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping_schemas_and_a_wrong_password() {
        let provider = connected().await;
        provider.ping().await.expect("Ping failed");
        let schema = scratch_schema(&provider).await;
        let schemas = provider.list_databases().await.expect("Failed to list");
        assert!(schemas.iter().any(|found| found.name == schema));
        assert!(!schemas.iter().any(|found| found.name == "SYS"));
        drop_schema(&provider, &schema).await;

        let provider = SapHanaProvider::new(test_config_from_env(), Some("wrong".to_string()));
        let error = provider.ping().await.expect_err("it must be refused");
        assert_eq!(
            server_code(&error),
            Some(AUTHENTICATION_FAILED),
            "{error:#}"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_every_type_reads_the_way_the_server_writes_it() {
        let provider = connected().await;
        let result = run(
            &provider,
            "",
            "SELECT TO_DATE('2026-08-02') AS A_DAY,
                    TO_TIME('16:28:50') AS AN_HOUR,
                    TO_SECONDDATE('2026-08-02 16:28:50') AS SECONDS_ONLY,
                    TO_TIMESTAMP('2026-08-02 16:28:50.125') AS A_MOMENT,
                    TO_DECIMAL('12345678901234567890.123456', 38, 6) AS EXACT,
                    TO_BIGINT('9223372036854775807') AS BIG,
                    TO_BOOLEAN('TRUE') AS YES,
                    TO_NVARCHAR('каталог') AS WORDS,
                    TO_NCLOB('длинный') AS LONG_TEXT,
                    TO_VARBINARY('AB') AS BYTES,
                    CAST(NULL AS INTEGER) AS NOTHING
             FROM DUMMY",
        )
        .await;
        let shown: Vec<&str> = result.rows[0]
            .iter()
            .map(|cell| cell.as_deref().unwrap_or("<absent>"))
            .collect();
        assert_eq!(
            shown,
            [
                "2026-08-02",
                "16:28:50",
                "2026-08-02 16:28:50",
                "2026-08-02 16:28:50.125",
                "12345678901234567890.123456",
                "9223372036854775807",
                "TRUE",
                "каталог",
                "длинный",
                "4142",
                "<absent>",
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_table_is_listed_described_and_written_out() {
        let provider = connected().await;
        let schema = scratch_schema(&provider).await;
        for sql in [
            "CREATE COLUMN TABLE OTHER (ID INTEGER PRIMARY KEY)",
            "CREATE COLUMN TABLE T (
                 ID INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                 CODE NVARCHAR(10) DEFAULT 'x' NOT NULL UNIQUE,
                 AMOUNT DECIMAL(12,2),
                 OTHER_ID INTEGER,
                 FOREIGN KEY (OTHER_ID) REFERENCES OTHER (ID))",
            "CREATE INDEX T_I ON T (AMOUNT DESC, CODE)",
            "CREATE VIEW V AS SELECT ID FROM T",
            "CREATE SEQUENCE S INCREMENT BY 5",
            "CREATE PROCEDURE P (IN A INTEGER) LANGUAGE SQLSCRIPT AS BEGIN SELECT :A FROM DUMMY; END;",
        ] {
            run(&provider, &schema, sql).await;
        }
        let tables = provider.list_tables(&schema).await.expect("tables");
        let names: Vec<(&str, bool)> = tables
            .iter()
            .map(|table| (table.name.as_str(), matches!(table.kind, TableKind::View)))
            .collect();
        assert_eq!(names, [("OTHER", false), ("T", false), ("V", true)]);
        let columns = provider
            .describe_table(&schema, "T")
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
                ("ID", "INTEGER", Some("PRI"), EXTRA_IDENTITY),
                ("CODE", "NVARCHAR(10)", Some("UNI"), ""),
                ("AMOUNT", "DECIMAL(12,2)", None, ""),
                ("OTHER_ID", "INTEGER", None, ""),
            ]
        );
        let whole = provider
            .describe_database(&schema, &[])
            .await
            .expect("the schema");
        assert_eq!(whole.get("V").map(Vec::len), Some(1));
        let keys = provider
            .list_foreign_keys(&schema, "T")
            .await
            .expect("keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].to_table, "OTHER");
        let indexes = provider.list_indexes(&schema, "T").await.expect("indexes");
        let index = indexes
            .iter()
            .find(|index| index.name == "T_I")
            .expect("the index");
        assert_eq!(index.columns, ["AMOUNT DESC", "CODE"]);
        let routines = provider.list_procedures(&schema).await.expect("routines");
        assert_eq!(routines.len(), 1);
        run(
            &provider,
            &schema,
            "CREATE PROCEDURE TWO () LANGUAGE SQLSCRIPT AS BEGIN SELECT 1 AS A, 2 AS B FROM DUMMY; SELECT 3 AS C FROM DUMMY; END;",
        )
        .await;
        let call = "CALL TWO()";
        let first = provider
            .execute_query(&schema, call)
            .await
            .expect("it runs");
        assert_eq!(first.columns, ["A", "B"]);
        assert_eq!(first.rows, [[Some("1".to_string()), Some("2".to_string())]]);
        assert_eq!(provider.take_notes(call).len(), 1);
        let sequences = provider.list_sequences(&schema).await.expect("sequences");
        assert_eq!(sequences[0].increment, Some(5));
        let definition = provider.get_table_ddl(&schema, "T").await.expect("DDL");
        assert!(definition.contains("CREATE COLUMN TABLE"), "{definition}");

        provider
            .rename_table(&schema, "OTHER", "RENAMED")
            .await
            .expect("renamed");
        provider.drop_table(&schema, "T").await.expect("dropped");
        drop_schema(&provider, &schema).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_statement_is_committed_unless_a_transaction_is_open() {
        let provider = connected().await;
        let other = connected().await;
        let schema = scratch_schema(&provider).await;
        let count = "SELECT COUNT(*) FROM T";
        run(&provider, &schema, "CREATE COLUMN TABLE T (A INTEGER)").await;
        let inserted = run(&provider, &schema, "INSERT INTO T VALUES (1);").await;
        assert_eq!(inserted.rows_affected, 1);
        assert_eq!(cell(&other, &schema, count).await.as_deref(), Some("1"));

        provider
            .begin_transaction(&schema, None)
            .await
            .expect("begun");
        run(&provider, &schema, "DELETE FROM T").await;
        assert_eq!(cell(&provider, &schema, count).await.as_deref(), Some("0"));
        assert_eq!(cell(&other, &schema, count).await.as_deref(), Some("1"));
        let error = provider
            .execute_query(&schema, "TRUNCATE TABLE T")
            .await
            .expect_err("it would commit the delete");
        assert!(format!("{error:#}").contains("commits"), "{error:#}");
        provider.rollback_transaction().await.expect("rolled back");
        assert_eq!(cell(&provider, &schema, count).await.as_deref(), Some("1"));

        provider
            .begin_transaction(&schema, None)
            .await
            .expect("begun");
        run(&provider, &schema, "UPDATE T SET A = 2").await;
        provider.commit_transaction().await.expect("committed");
        assert!(provider.transaction_open_since().is_none());
        assert_eq!(
            cell(&other, &schema, "SELECT A FROM T").await.as_deref(),
            Some("2")
        );
        drop_schema(&provider, &schema).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_a_read_only_query_cannot_write_and_a_plan_is_shown() {
        let provider = connected().await;
        let schema = scratch_schema(&provider).await;
        run(&provider, &schema, "CREATE COLUMN TABLE T (A INTEGER)").await;
        let error = provider
            .execute_guarded(&schema, "DELETE FROM T")
            .await
            .expect_err("a write");
        assert!(is_refusal(&error), "{error:#}");
        for query in [
            "SELECT COUNT(*) FROM T",
            "EXPLAIN PLAN FOR SELECT * FROM T WHERE A = 1",
        ] {
            let guarded = provider
                .execute_guarded(&schema, query)
                .await
                .expect("a read");
            assert!(!guarded.rows.is_empty(), "{query}");
            provider
                .execute_read_only(&schema, query)
                .await
                .expect("a read on a connection of its own");
        }
        assert_eq!(
            cell(
                &provider,
                &schema,
                "SELECT COUNT(*) FROM EXPLAIN_PLAN_TABLE WHERE LEFT(STATEMENT_NAME, 4) = 'zed_'"
            )
            .await
            .as_deref(),
            Some("0")
        );
        run(&provider, &schema, "INSERT INTO T VALUES (1)").await;
        drop_schema(&provider, &schema).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_the_grid_is_capped_and_an_export_is_not() {
        let provider = connected().await;
        let query = "SELECT GENERATED_PERIOD_START FROM SERIES_GENERATE_INTEGER(1, 0, 5000)";
        assert_eq!(run(&provider, "", query).await.rows.len(), MAX_RESULT_ROWS);
        let mut rows = Rows::default();
        let row_count = provider
            .execute_query_streaming("", query, &mut rows)
            .await
            .expect("exported");
        assert_eq!((row_count, rows.0.len()), (5000, 5000));
    }

    const A_LONG_WAIT: &str =
        "DO BEGIN USING SQLSCRIPT_SYNC AS SYNC; CALL SYNC:SLEEP_SECONDS(120); END;";

    async fn stop_after(how: Interrupt) -> (Arc<SapHanaProvider>, Result<QueryResult>) {
        let provider = connected().await;
        provider.begin_transaction("", None).await.expect("begun");
        let running = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", A_LONG_WAIT).await }
        });
        tokio::time::sleep(Duration::from_secs(2)).await;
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
    async fn test_a_running_statement_is_stopped_and_its_session_ended() {
        for how in [Interrupt::Statement, Interrupt::Session] {
            let (provider, ended) = stop_after(how).await;
            let error = ended.expect_err("a stopped statement is an error");
            assert!(is_interruption(&error), "{how:?}: {error:#}");
            assert!(provider.transaction_open_since().is_none(), "{how:?}");
            assert_eq!(
                cell(&provider, "", "SELECT 1 FROM DUMMY").await.as_deref(),
                Some("1")
            );
        }
    }
}
