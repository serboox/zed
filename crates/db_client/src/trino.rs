use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value};

use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::dialect::TableName;
use crate::document_rows::{CollectedRows, cell_text};
use crate::http_api::{base_url, build_client, or_cancelled};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};
use crate::{DEFAULT_APPLICATION_NAME, MAX_RESULT_ROWS};

const USER_HEADER: &str = "X-Trino-User";
const SOURCE_HEADER: &str = "X-Trino-Source";
const CATALOG_HEADER: &str = "X-Trino-Catalog";
const SCHEMA_HEADER: &str = "X-Trino-Schema";
const TRACE_TOKEN_HEADER: &str = "X-Trino-Trace-Token";
const TRANSACTION_HEADER: &str = "X-Trino-Transaction-Id";
const CAPABILITIES_HEADER: &str = "X-Trino-Client-Capabilities";
const STARTED_TRANSACTION_HEADER: &str = "X-Trino-Started-Transaction-Id";

/// Without it the server rounds every timestamp to milliseconds.
const CAPABILITIES: &str = "PARAMETRIC_DATETIME";
/// Says that the client knows about transactions and has none.
const NO_TRANSACTION: &str = "NONE";
/// The server lets nobody in without a name, and with no authentication any
/// name will do.
const DEFAULT_USER: &str = "zed";

const INFORMATION_SCHEMA: &str = "information_schema";
/// Schemas are asked for from this many catalogs at a time: each is a database
/// of its own, and one that is down answers only after its timeout.
const CATALOGS_AT_A_TIME: usize = 4;

const MAX_ATTEMPTS: u32 = 8;
const BETWEEN_ATTEMPTS: Duration = Duration::from_millis(100);
const LONGEST_RETRY_AFTER: Duration = Duration::from_secs(10);

/// The entry of the tree for one schema. Trino has catalogs, and schemas in
/// them, where the tree has one level. A pair is what a query runs in (the
/// protocol sends both), so the pair is the entry: `hive.sales`.
pub(crate) fn schema_name(catalog: &str, schema: &str) -> String {
    let part = |name: &str| {
        if name.contains(['.', '"']) {
            DatabaseDriver::Trino.quote_identifier(name)
        } else {
            name.to_string()
        }
    };
    format!("{}.{}", part(catalog), part(schema))
}

/// The catalog of an entry and its schema. A name typed by hand may be a catalog
/// alone.
pub(crate) fn split_schema_name(name: &str) -> (String, Option<String>) {
    let mut parts = vec![String::new()];
    let mut in_quotes = false;
    let mut characters = name.trim().chars().peekable();
    while let Some(character) = characters.next() {
        let is_escaped_quote = in_quotes && character == '"' && characters.peek() == Some(&'"');
        if is_escaped_quote {
            characters.next();
        } else if character == '"' {
            in_quotes = !in_quotes;
            continue;
        } else if character == '.' && !in_quotes && parts.len() == 1 {
            parts.push(String::new());
            continue;
        }
        if let Some(part) = parts.last_mut() {
            part.push(character);
        }
    }
    let schema = (parts.len() > 1).then(|| parts.pop()).flatten();
    let catalog = parts.pop().unwrap_or_default();
    (catalog, schema.filter(|schema| !schema.is_empty()))
}

#[derive(Debug)]
struct Column {
    name: String,
    signature: Value,
}

/// One reply of the server: a piece of the result and where the next one is.
#[derive(Debug, Default)]
struct Page {
    columns: Option<Vec<Column>>,
    rows: Vec<Value>,
    next: Option<String>,
    error: Option<QueryError>,
    update_count: Option<u64>,
}

impl Page {
    fn from_reply(mut reply: Value) -> Result<Self> {
        let error = reply.get("error").and_then(QueryError::from_reply);
        let columns = match reply.get_mut("columns").map(Value::take) {
            Some(Value::Array(columns)) => Some(
                columns
                    .into_iter()
                    .map(|mut column| Column {
                        name: column
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        signature: column
                            .get_mut("typeSignature")
                            .map(Value::take)
                            .unwrap_or_default(),
                    })
                    .collect(),
            ),
            _ => None,
        };
        let rows = match reply.get_mut("data").map(Value::take) {
            Some(Value::Array(rows)) => rows,
            None | Some(Value::Null) => Vec::new(),
            Some(_) => {
                anyhow::bail!("Trino sent the rows in an encoding that was not asked for")
            }
        };
        Ok(Self {
            columns,
            rows,
            next: reply
                .get("nextUri")
                .and_then(Value::as_str)
                .map(str::to_string),
            error,
            update_count: reply.get("updateCount").and_then(Value::as_u64),
        })
    }
}

#[derive(Debug)]
struct QueryError {
    message: String,
    name: String,
    place: Option<(u64, u64)>,
}

impl QueryError {
    fn from_reply(error: &Value) -> Option<Self> {
        let error = error.as_object()?;
        let text = |name: &str| {
            error
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let place = error.get("errorLocation").and_then(|place| {
            Some((
                place.get("lineNumber")?.as_u64()?,
                place.get("columnNumber")?.as_u64()?,
            ))
        });
        Some(Self {
            message: text("message"),
            name: text("errorName"),
            place,
        })
    }
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)?;
        // The server writes the place into most messages itself.
        if let Some((line, column)) = self.place
            && !self.message.starts_with("line ")
        {
            write!(formatter, " at line {line}, column {column}")?;
        }
        if !self.name.is_empty() {
            write!(formatter, " ({})", self.name)?;
        }
        Ok(())
    }
}

impl std::error::Error for QueryError {}

/// Puts the names of the fields back into a `row(...)` value, which arrives as a
/// bare list of values, wherever in the value it is.
fn with_field_names(value: Value, signature: &Value) -> Value {
    let arguments = signature.get("arguments").and_then(Value::as_array);
    let Some(arguments) = arguments.filter(|arguments| !arguments.is_empty()) else {
        return value;
    };
    let argument = |position: usize| arguments.get(position)?.get("value");
    match (signature.get("rawType").and_then(Value::as_str), value) {
        (Some("row"), Value::Array(values)) if values.len() == arguments.len() => {
            let mut fields = Map::new();
            for (position, value) in values.into_iter().enumerate() {
                let field = argument(position);
                let name = field
                    .and_then(|field| field.get("fieldName")?.get("name")?.as_str())
                    .filter(|name| !fields.contains_key(*name))
                    .map_or_else(|| format!("field{position}"), str::to_string);
                let value = match field.and_then(|field| field.get("typeSignature")) {
                    Some(signature) => with_field_names(value, signature),
                    None => value,
                };
                fields.insert(name, value);
            }
            Value::Object(fields)
        }
        (Some("array"), Value::Array(values)) => match argument(0) {
            Some(signature) => values
                .into_iter()
                .map(|value| with_field_names(value, signature))
                .collect(),
            None => Value::Array(values),
        },
        (Some("map"), Value::Object(entries)) => match argument(1) {
            Some(signature) => Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, with_field_names(value, signature)))
                    .collect(),
            ),
            None => Value::Object(entries),
        },
        (_, value) => value,
    }
}

fn row_cells(row: Value, columns: &[Column]) -> Vec<Option<String>> {
    let Value::Array(values) = row else {
        return vec![cell_text(row)];
    };
    values
        .into_iter()
        .enumerate()
        .map(|(position, value)| {
            cell_text(match columns.get(position) {
                Some(column) => with_field_names(value, &column.signature),
                None => value,
            })
        })
        .collect()
}

/// What the server asked the client to remember and to send back with every
/// query, the way a browser keeps cookies. The values stay encoded as they came.
#[derive(Debug, Default)]
struct Session {
    properties: BTreeMap<String, String>,
    roles: BTreeMap<String, String>,
    prepared_statements: BTreeMap<String, String>,
}

impl Session {
    fn remember(&mut self, headers: &HeaderMap) {
        let values = |name: &str| -> Vec<String> {
            headers
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .map(|value| value.trim().to_string())
                .collect()
        };
        let put = |entries: &mut BTreeMap<String, String>, assignments: Vec<String>| {
            for assignment in assignments {
                if let Some((name, value)) = assignment.split_once('=') {
                    entries.insert(name.trim().to_string(), value.trim().to_string());
                }
            }
        };
        put(&mut self.properties, values("X-Trino-Set-Session"));
        put(&mut self.roles, values("X-Trino-Set-Role"));
        put(
            &mut self.prepared_statements,
            values("X-Trino-Added-Prepare"),
        );
        for name in values("X-Trino-Clear-Session") {
            self.properties.remove(&name);
        }
        for name in values("X-Trino-Deallocated-Prepare") {
            self.prepared_statements.remove(&name);
        }
    }

    fn write_to(&self, headers: &mut HeaderMap) -> Result<()> {
        for (header, entries) in [
            ("x-trino-session", &self.properties),
            ("x-trino-role", &self.roles),
            ("x-trino-prepared-statement", &self.prepared_statements),
        ] {
            for (name, value) in entries {
                headers.append(header, header_value(&format!("{name}={value}"))?);
            }
        }
        Ok(())
    }
}

fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value)
        .with_context(|| format!("`{value}` has characters that cannot be sent in a header"))
}

/// Where a query runs, and how.
struct Surroundings<'a> {
    catalog: Option<String>,
    schema: Option<String>,
    transaction: Option<&'a str>,
    tag: Option<&'a str>,
    limit: Option<u64>,
}

#[derive(Debug, Default)]
struct Outcome {
    written: u64,
    update_count: Option<u64>,
    started_transaction: Option<String>,
}

pub struct TrinoProvider {
    client: reqwest::Client,
    base_url: String,
    user: String,
    password: Option<String>,
    /// What the connection's settings name: a catalog, or a schema in one.
    default_database: String,
    session: Mutex<Session>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// Where the next piece of each running statement is, by the statement's tag.
    /// A `DELETE` of it ends the query.
    next_of_running: Mutex<HashMap<String, String>>,
}

impl TrinoProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let user = config.username.trim();
        let password = Some(config.password.clone()).filter(|password| !password.is_empty());
        if password.is_some() && config.ssl_mode == SslMode::Disabled {
            anyhow::bail!(
                "Trino takes a password only over TLS. Choose an SSL mode, or leave the password empty"
            );
        }
        let provider = Self {
            client: build_client(config)?,
            base_url: base_url(config),
            user: if user.is_empty() { DEFAULT_USER } else { user }.to_string(),
            password,
            default_database: config.database.clone().unwrap_or_default(),
            session: Mutex::new(Session::default()),
            statements: StatementTracker::new(),
            next_of_running: Mutex::new(HashMap::new()),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to Trino")?;
        Ok(provider)
    }

    fn surroundings(&self, database: &str) -> Surroundings<'static> {
        let database = if database.trim().is_empty() {
            &self.default_database
        } else {
            database
        };
        let (catalog, schema) = split_schema_name(database);
        Surroundings {
            catalog: Some(catalog).filter(|catalog| !catalog.is_empty()),
            schema,
            transaction: None,
            tag: None,
            limit: None,
        }
    }

    fn lock_session(&self) -> MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_next(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.next_of_running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn first_headers(&self, surroundings: &Surroundings<'_>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        headers.insert(
            SOURCE_HEADER,
            HeaderValue::from_static(DEFAULT_APPLICATION_NAME),
        );
        headers.insert(CAPABILITIES_HEADER, HeaderValue::from_static(CAPABILITIES));
        for (header, value) in [
            (CATALOG_HEADER, surroundings.catalog.as_deref()),
            (SCHEMA_HEADER, surroundings.schema.as_deref()),
            (TRANSACTION_HEADER, surroundings.transaction),
            (TRACE_TOKEN_HEADER, surroundings.tag),
        ] {
            if let Some(value) = value {
                headers.insert(header, header_value(value)?);
            }
        }
        self.lock_session().write_to(&mut headers)?;
        Ok(headers)
    }

    /// Sends a request until the server itself has answered it: a gateway in
    /// front of it may be busy for a moment, which says nothing about the query.
    async fn exchange(&self, request: reqwest::RequestBuilder) -> Result<(Page, HeaderMap)> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let response = request
                .try_clone()
                .context("The request cannot be repeated")?
                .send()
                .await
                .context("HTTP request to Trino failed")?;
            let status = response.status();
            let headers = response.headers().clone();
            let is_busy = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );
            if is_busy && attempt < MAX_ATTEMPTS {
                let asked = headers
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse().ok())
                    .map(Duration::from_secs);
                tokio::time::sleep(
                    asked
                        .unwrap_or(BETWEEN_ATTEMPTS * attempt)
                        .min(LONGEST_RETRY_AFTER),
                )
                .await;
                continue;
            }
            let body = response
                .text()
                .await
                .context("Failed to read the reply of Trino")?;
            if status != StatusCode::OK {
                let shown: String = body.trim().chars().take(500).collect();
                anyhow::bail!("Trino answered with {status}: {shown}");
            }
            let reply = serde_json::from_str(&body).context("The reply of Trino is not JSON")?;
            return Ok((Page::from_reply(reply)?, headers));
        }
    }

    async fn start(&self, sql: &str, surroundings: &Surroundings<'_>) -> Result<(Page, HeaderMap)> {
        let mut request = self
            .client
            .post(format!("{}/v1/statement", self.base_url))
            .header(USER_HEADER, header_value(&self.user)?)
            .headers(self.first_headers(surroundings)?)
            .body(sql.to_string());
        if let Some(password) = &self.password {
            request = request.basic_auth(&self.user, Some(password));
        }
        self.exchange(request).await
    }

    /// The address is the server's to choose and may be on another host. It
    /// carries a secret of the query's own, so the password is not sent there.
    fn follow(&self, method: Method, address: &str) -> Result<reqwest::RequestBuilder> {
        Ok(self
            .client
            .request(method, address)
            .header(USER_HEADER, header_value(&self.user)?))
    }

    async fn end_query(&self, address: &str) -> Result<()> {
        let response = self
            .follow(Method::DELETE, address)?
            .send()
            .await
            .context("HTTP request to Trino failed")?;
        let status = response.status();
        // The query may have ended by itself in the meantime.
        if status.is_success() || matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Ok(());
        }
        anyhow::bail!("Trino answered with {status}")
    }

    /// Runs a statement and writes its rows as they come, a page at a time.
    async fn run(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let mut next = None;
        let outcome = self
            .run_pages(sql, surroundings, running, sink, &mut next)
            .await;
        if let Some(tag) = surroundings.tag {
            self.lock_next().remove(tag);
        }
        if let Some(address) = next
            && let Err(error) = self.end_query(&address).await
        {
            log::warn!("could not end a Trino query, the server will give it up: {error:#}");
        }
        outcome
    }

    /// Leaves in `next` what is still open on the server when it returns.
    async fn run_pages(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
        next: &mut Option<String>,
    ) -> Result<Outcome> {
        let mut outcome = Outcome::default();
        let mut columns: Option<Vec<Column>> = None;
        let (mut page, mut headers) = self.start(sql, surroundings).await?;
        loop {
            *next = page.next.take();
            if let (Some(tag), Some(address)) = (surroundings.tag, next.as_ref()) {
                self.lock_next().insert(tag.to_string(), address.clone());
            }
            self.lock_session().remember(&headers);
            if let Some(started) = headers
                .get(STARTED_TRANSACTION_HEADER)
                .and_then(|value| value.to_str().ok())
            {
                outcome.started_transaction = Some(started.to_string());
            }
            if let Some(error) = page.error {
                return Err(error.into());
            }
            outcome.update_count = page.update_count.or(outcome.update_count);
            if columns.is_none()
                && let Some(found) = page.columns
            {
                let names: Vec<String> = found.iter().map(|column| column.name.clone()).collect();
                sink.write_columns(&names)?;
                columns = Some(found);
            }
            for row in page.rows {
                if surroundings
                    .limit
                    .is_some_and(|limit| outcome.written >= limit)
                {
                    return Ok(outcome);
                }
                sink.write_row(&row_cells(row, columns.as_deref().unwrap_or_default()))?;
                outcome.written += 1;
            }
            let Some(address) = next.as_deref() else {
                if columns.is_none() {
                    sink.write_columns(&[])?;
                }
                return Ok(outcome);
            };
            if running.is_some_and(|running| running.was_cancelled()) {
                return Err(StatementCancelled.into());
            }
            let request = self.follow(Method::GET, address)?;
            (page, headers) = self.exchange(request).await?;
        }
    }

    /// The whole result of a query of our own.
    async fn rows(&self, database: &str, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut collected = CollectedRows::default();
        self.run(sql, &self.surroundings(database), None, &mut collected)
            .await?;
        Ok(collected.rows)
    }

    async fn run_for_the_grid(
        &self,
        database: &str,
        sql: &str,
        read_only: bool,
    ) -> Result<QueryResult> {
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let mut collected = CollectedRows::default();
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            limit: Some(MAX_RESULT_ROWS as u64),
            ..self.surroundings(database)
        };
        let outcome = if read_only {
            self.run_in_a_read_only_transaction(sql, surroundings, &running, &mut collected)
                .await
        } else {
            self.run(sql, &surroundings, Some(&running), &mut collected)
                .await
        };
        let outcome = or_cancelled(outcome, &running)?;
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected: outcome.update_count.unwrap_or(outcome.written),
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// The server refuses every write in such a transaction, whatever the text
    /// looked like to the check that let it through.
    async fn run_in_a_read_only_transaction(
        &self,
        sql: &str,
        surroundings: Surroundings<'_>,
        running: &RunningGuard<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let transaction = self
            .run(
                "START TRANSACTION READ ONLY",
                &Surroundings {
                    transaction: Some(NO_TRANSACTION),
                    ..self.surroundings("")
                },
                Some(running),
                &mut CollectedRows::default(),
            )
            .await
            .context("Failed to open a read-only transaction")?
            .started_transaction
            .context("Trino did not say which transaction it opened")?;
        let outcome = self
            .run(
                sql,
                &Surroundings {
                    transaction: Some(&transaction),
                    ..surroundings
                },
                Some(running),
                sink,
            )
            .await;
        let closed = self
            .run(
                "ROLLBACK",
                &Surroundings {
                    transaction: Some(&transaction),
                    ..self.surroundings("")
                },
                None,
                &mut CollectedRows::default(),
            )
            .await;
        if let Err(error) = closed {
            log::info!("could not close a read-only transaction, it will expire: {error:#}");
        }
        outcome
    }

    fn table(&self, database: &str, table: &str) -> String {
        DatabaseDriver::Trino
            .quote_qualified_table(TableName::new(&self.schema_of(database), table))
    }

    fn schema_of(&self, database: &str) -> String {
        if database.trim().is_empty() {
            self.default_database.clone()
        } else {
            database.to_string()
        }
    }

    /// The start of a query on the catalog's own description of itself.
    fn from_information_schema(
        &self,
        database: &str,
        what: &str,
        relation: &str,
    ) -> Result<String> {
        let (catalog, schema) = split_schema_name(&self.schema_of(database));
        let schema = schema.with_context(|| {
            format!("`{database}` does not name a schema; write it as `catalog.schema`")
        })?;
        Ok(format!(
            "SELECT {what} FROM {}.{INFORMATION_SCHEMA}.{relation} WHERE table_schema = {}",
            DatabaseDriver::Trino.quote_identifier(&catalog),
            DatabaseDriver::Trino.quote_string(&schema),
        ))
    }

    async fn is_a_view(&self, database: &str, table: &str) -> Result<bool> {
        let query = format!(
            "{} AND table_name = {}",
            self.from_information_schema(database, "table_type", "tables")?,
            DatabaseDriver::Trino.quote_string(table)
        );
        let rows = self.rows(database, &query).await?;
        Ok(cell(rows.first(), 0) == Some("VIEW"))
    }

    async fn schemas_of(&self, catalog: &str) -> Result<Vec<String>> {
        let query = format!(
            "SHOW SCHEMAS FROM {}",
            DatabaseDriver::Trino.quote_identifier(catalog)
        );
        Ok(self
            .rows(catalog, &query)
            .await?
            .iter()
            .filter_map(|row| cell(Some(row), 0))
            .filter(|schema| *schema != INFORMATION_SCHEMA)
            .map(str::to_string)
            .collect())
    }
}

fn cell(row: Option<&Vec<Option<String>>>, position: usize) -> Option<&str> {
    row?.get(position)?.as_deref()
}

fn column_info(row: &[Option<String>]) -> ColumnInfo {
    let text = |position: usize| row.get(position).cloned().flatten();
    ColumnInfo {
        name: text(0).unwrap_or_default(),
        data_type: text(1).unwrap_or_default(),
        is_nullable: text(2).as_deref() != Some("NO"),
        column_key: None,
        default_value: text(3),
        extra: String::new(),
    }
}

/// The statement as the server takes it: one, and with no `;` after it.
fn one_statement(sql: &str) -> Result<&str> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let first_word = sql.split_whitespace().next().unwrap_or_default();
    if first_word.eq_ignore_ascii_case("USE") {
        anyhow::bail!(
            "`USE` has no effect here: every query is sent with the schema chosen for the console. Choose another one there, or write the table as catalog.schema.table"
        );
    }
    Ok(sql)
}

const COLUMN_FIELDS: &str = "column_name, data_type, is_nullable, column_default";

#[async_trait]
impl DbProvider for TrinoProvider {
    async fn ping(&self) -> Result<()> {
        self.rows("", "SELECT 1").await?;
        Ok(())
    }

    /// Every schema of every catalog, or of the one the connection names. A
    /// catalog whose own server is down is left out rather than hiding the rest.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let catalogs: Vec<String> = match split_schema_name(&self.default_database) {
            (catalog, None) if !catalog.is_empty() => vec![catalog],
            _ => self
                .rows("", "SHOW CATALOGS")
                .await
                .context("Failed to list the catalogs")?
                .into_iter()
                .filter_map(|row| row.into_iter().next().flatten())
                .collect(),
        };
        let answers: Vec<(String, Result<Vec<String>>)> = futures::stream::iter(catalogs)
            .map(|catalog| async move {
                let schemas = self.schemas_of(&catalog).await;
                (catalog, schemas)
            })
            .buffered(CATALOGS_AT_A_TIME)
            .collect()
            .await;
        let mut databases = Vec::new();
        let mut first_problem = None;
        for (catalog, schemas) in answers {
            match schemas {
                Ok(schemas) => databases.extend(schemas.iter().map(|schema| DatabaseInfo {
                    name: schema_name(&catalog, schema),
                })),
                Err(error) => {
                    log::warn!("the catalog {catalog} did not list its schemas: {error:#}");
                    first_problem.get_or_insert(
                        error.context(format!("Failed to list the schemas of {catalog}")),
                    );
                }
            }
        }
        match first_problem {
            Some(problem) if databases.is_empty() => Err(problem),
            _ => Ok(databases),
        }
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let query = format!(
            "{} ORDER BY table_name",
            self.from_information_schema(database, "table_name, table_type", "tables")?
        );
        Ok(self
            .rows(database, &query)
            .await
            .context("Failed to list the tables")?
            .iter()
            .filter_map(|row| {
                Some(TableInfo {
                    name: cell(Some(row), 0)?.to_string(),
                    kind: if cell(Some(row), 1) == Some("VIEW") {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                })
            })
            .collect())
    }

    async fn list_views(&self, database: &str) -> Result<Vec<String>> {
        Ok(self
            .list_tables(database)
            .await?
            .into_iter()
            .filter(|table| matches!(table.kind, TableKind::View))
            .map(|table| table.name)
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let query = format!(
            "{} AND table_name = {} ORDER BY ordinal_position",
            self.from_information_schema(database, COLUMN_FIELDS, "columns")?,
            DatabaseDriver::Trino.quote_string(table)
        );
        Ok(self
            .rows(database, &query)
            .await
            .with_context(|| format!("Failed to describe {table}"))?
            .iter()
            .map(|row| column_info(row))
            .collect())
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let query = format!(
            "{} ORDER BY table_name, ordinal_position",
            self.from_information_schema(
                database,
                &format!("{COLUMN_FIELDS}, table_name"),
                "columns"
            )?
        );
        let wanted: HashSet<&str> = tables.iter().map(String::as_str).collect();
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in self
            .rows(database, &query)
            .await
            .context("Failed to describe the tables")?
        {
            if let Some(table) = cell(Some(&row), 4).filter(|table| wanted.contains(table)) {
                columns
                    .entry(table.to_string())
                    .or_default()
                    .push(column_info(&row));
            }
        }
        Ok(columns)
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(database, one_statement(sql)?, false)
            .await
            .context("Query execution failed")
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::Trino)?;
        self.run_for_the_grid(database, one_statement(query)?, true)
            .await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        read_only::check_statement(sql, Language::Trino)?;
        self.run_for_the_grid(database, one_statement(sql)?, true)
            .await
            .context("Query execution failed")
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_statement(sql, Language::Trino)?;
        let sql = one_statement(sql)?;
        let running = self.statements.start(self.statements.arrive())?;
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            ..self.surroundings(database)
        };
        let outcome = self
            .run_in_a_read_only_transaction(sql, surroundings, &running, sink)
            .await;
        Ok(or_cancelled(outcome, &running)?.written)
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let sql = one_statement(sql)?;
        let running = self.statements.start(self.statements.arrive())?;
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            ..self.surroundings(database)
        };
        let outcome = self.run(sql, &surroundings, Some(&running), sink).await;
        Ok(or_cancelled(outcome, &running)?.written)
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// There is no session on the server, so both kinds of request do the same.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            let address = self.lock_next().get(&running.tag).cloned();
            if let Some(address) = address {
                tokio::time::timeout(CONTROL_TIMEOUT, self.end_query(&address))
                    .await
                    .context("Timed out asking the server to stop the query")?
                    .context("The server refused to stop the query")?;
                return Ok(Interrupted::Requested);
            }
            if self.statements.running().as_ref() != Some(&running) || Instant::now() >= deadline {
                return Ok(Interrupted::NothingRunning);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let name = self.table(database, table);
        let mut first_problem = None;
        // The catalog lists a materialized view as a table, so the kind is found
        // out by asking.
        for kind in ["TABLE", "VIEW", "MATERIALIZED VIEW"] {
            match self
                .rows(database, &format!("SHOW CREATE {kind} {name}"))
                .await
            {
                Ok(rows) => {
                    let ddl = cell(rows.first(), 0).context("Trino gave no definition")?;
                    return Ok(format!("{ddl};\n"));
                }
                Err(error) => {
                    first_problem.get_or_insert(error);
                }
            }
        }
        Err(first_problem
            .context("Trino gave no definition")?
            .context(format!("Failed to read the definition of {table}")))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let (catalog, schema) = split_schema_name(&self.schema_of(database));
        let driver = DatabaseDriver::Trino;
        let Some(schema) = schema else {
            return Ok(format!(
                "-- The catalog {catalog} comes from the server's configuration.\n"
            ));
        };
        let query = format!(
            "SHOW CREATE SCHEMA {}.{}",
            driver.quote_identifier(&catalog),
            driver.quote_identifier(&schema)
        );
        let rows = self
            .rows(database, &query)
            .await
            .with_context(|| format!("Failed to read the definition of {database}"))?;
        let ddl = cell(rows.first(), 0).context("Trino gave no definition")?;
        Ok(format!("{ddl};\n"))
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let name = self.table(database, table);
        self.rows(database, &format!("TRUNCATE TABLE {name}"))
            .await
            .with_context(|| format!("Failed to truncate {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let kind = if self.is_a_view(database, table).await? {
            "VIEW"
        } else {
            "TABLE"
        };
        let name = self.table(database, table);
        self.rows(database, &format!("DROP {kind} {name}"))
            .await
            .with_context(|| format!("Failed to drop {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let kind = if self.is_a_view(database, old_name).await? {
            "VIEW"
        } else {
            "TABLE"
        };
        let query = format!(
            "ALTER {kind} {} RENAME TO {}",
            self.table(database, old_name),
            self.table(database, new_name)
        );
        self.rows(database, &query)
            .await
            .with_context(|| format!("Failed to rename {old_name}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_schema_is_named_with_its_catalog() {
        for (catalog, schema, name) in [
            ("hive", "sales", "hive.sales"),
            ("my.lake", "a\"b", "\"my.lake\".\"a\"\"b\""),
            ("hive", "with.dot", "hive.\"with.dot\""),
        ] {
            assert_eq!(schema_name(catalog, schema), name);
            assert_eq!(
                split_schema_name(name),
                (catalog.to_string(), Some(schema.to_string()))
            );
        }
        assert_eq!(split_schema_name("hive"), ("hive".to_string(), None));
        assert_eq!(split_schema_name(""), (String::new(), None));
        assert_eq!(split_schema_name("hive."), ("hive".to_string(), None));
    }

    #[test]
    fn a_page_is_read() {
        let page = Page::from_reply(json!({
            "id": "q",
            "nextUri": "http://localhost:8080/v1/statement/executing/q/s/1",
            "columns": [{ "name": "a", "type": "bigint", "typeSignature": { "rawType": "bigint", "arguments": [] } }],
            "data": [[1], [null]],
            "updateCount": 2
        }))
        .expect("a page");
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.update_count, Some(2));
        assert!(page.next.is_some() && page.error.is_none());
        assert_eq!(page.columns.expect("columns")[0].name, "a");

        let last = Page::from_reply(json!({ "id": "q" })).expect("a page");
        assert!(last.columns.is_none() && last.rows.is_empty() && last.next.is_none());
        assert!(
            Page::from_reply(json!({ "data": { "encoding": "json+zstd", "segments": [] } }))
                .is_err()
        );
    }

    #[test]
    fn an_error_says_where_it_is() {
        let error = |message: &str| {
            QueryError::from_reply(&json!({
                "message": message, "errorName": "SYNTAX_ERROR",
                "errorLocation": { "lineNumber": 1, "columnNumber": 8 }
            }))
            .expect("an error")
            .to_string()
        };
        assert_eq!(
            error("no such column"),
            "no such column at line 1, column 8 (SYNTAX_ERROR)"
        );
        assert_eq!(
            error("line 1:8: mismatched input"),
            "line 1:8: mismatched input (SYNTAX_ERROR)"
        );
    }

    #[test]
    fn the_fields_of_a_row_get_their_names_at_any_depth() {
        let bigint = json!({ "rawType": "bigint", "arguments": [] });
        let row = json!({ "rawType": "row", "arguments": [
            { "kind": "NAMED_TYPE", "value": { "fieldName": { "name": "x" }, "typeSignature": bigint } },
            { "kind": "NAMED_TYPE", "value": { "typeSignature": bigint } }
        ] });
        let list = json!({ "rawType": "array", "arguments": [{ "kind": "TYPE", "value": row }] });
        let map = json!({ "rawType": "map", "arguments": [
            { "kind": "TYPE", "value": { "rawType": "varchar", "arguments": [] } },
            { "kind": "TYPE", "value": list }
        ] });
        assert_eq!(
            with_field_names(json!({ "k": [[1, 2], null] }), &map),
            json!({ "k": [{ "x": 1, "field1": 2 }, null] })
        );
        assert_eq!(with_field_names(json!([1, 2, 3]), &row), json!([1, 2, 3]));
        assert_eq!(with_field_names(json!("text"), &Value::Null), json!("text"));

        let columns = [
            Column {
                name: "r".to_string(),
                signature: row,
            },
            Column {
                name: "b".to_string(),
                signature: Value::Null,
            },
        ];
        assert_eq!(
            row_cells(json!([[1, 2], null]), &columns),
            [Some("{\"x\":1,\"field1\":2}".to_string()), None]
        );
    }

    #[test]
    fn the_session_is_kept_the_way_the_server_asks() {
        let mut session = Session::default();
        let mut headers = HeaderMap::new();
        headers.append(
            "x-trino-set-session",
            HeaderValue::from_static("query_max_run_time=1h"),
        );
        headers.append(
            "x-trino-set-session",
            HeaderValue::from_static("hive.a=b%2Cc"),
        );
        headers.append(
            "x-trino-added-prepare",
            HeaderValue::from_static("mine=SELECT+1"),
        );
        session.remember(&headers);
        let mut sent = HeaderMap::new();
        session.write_to(&mut sent).expect("plain text");
        let values: Vec<&HeaderValue> = sent.get_all("x-trino-session").iter().collect();
        assert_eq!(values, ["hive.a=b%2Cc", "query_max_run_time=1h"]);
        assert_eq!(sent["x-trino-prepared-statement"], "mine=SELECT+1");

        let mut headers = HeaderMap::new();
        headers.append("x-trino-clear-session", HeaderValue::from_static("hive.a"));
        headers.append(
            "x-trino-deallocated-prepare",
            HeaderValue::from_static("mine"),
        );
        session.remember(&headers);
        assert_eq!(session.properties.len(), 1);
        assert!(session.prepared_statements.is_empty());
    }

    #[test]
    fn a_statement_is_sent_without_its_semicolon_and_use_is_explained() {
        assert_eq!(one_statement(" SELECT 1 ; ").expect("a query"), "SELECT 1");
        assert!(one_statement("use hive.sales").is_err());
        assert!(one_statement("SELECT 'use'").is_ok());
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve, wait_for};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const FIRST: &str = "POST /v1/statement";

    fn page(columns: &[&str], rows: Value, next: Option<String>) -> Answer {
        let columns: Vec<Value> = columns
            .iter()
            .map(|name| json!({ "name": name, "type": "varchar", "typeSignature": { "rawType": "varchar", "arguments": [] } }))
            .collect();
        let mut reply = json!({ "id": "q", "columns": columns, "data": rows });
        if let Some(next) = next {
            reply["nextUri"] = json!(next);
        }
        Answer::json(200, reply)
    }

    /// Answers the question asked on connecting, and leaves the rest to `answer`.
    async fn server(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (Arc<TrinoProvider>, Log) {
        let (mut config, log) = serve(DatabaseDriver::Trino, move |received| {
            if received.line == FIRST && received.body == "SELECT 1" {
                Some(page(&["_col0"], json!([[1]]), None))
            } else {
                answer(received)
            }
        })
        .await;
        config.username = "ann".to_string();
        let provider = TrinoProvider::connect(&config).await.expect("it connects");
        (Arc::new(provider), log)
    }

    #[tokio::test]
    async fn a_result_is_followed_to_its_last_page() {
        let (provider, log) = server(|received| {
            let next = |number: usize| {
                Some(format!(
                    "{}/v1/statement/executing/q/s/{number}",
                    received.address()
                ))
            };
            Some(match received.line.as_str() {
                FIRST => Answer::json(200, json!({ "id": "q", "nextUri": next(1) }))
                    .with_header("X-Trino-Set-Session", "a=b"),
                "GET /v1/statement/executing/q/s/1" => {
                    page(&["x", "y"], json!([["1", null], ["2", "b"]]), next(2))
                }
                "GET /v1/statement/executing/q/s/2" => Answer::text(503, "busy"),
                other => Answer::text(400, other),
            })
        })
        .await;
        // The second page is refused a few times and then never comes.
        let error = provider
            .execute_query_streaming(
                "hive.sales",
                "SELECT * FROM t;",
                &mut CollectedRows::default(),
            )
            .await
            .expect_err("a gateway that stays busy is an error in the end");
        assert!(format!("{error:#}").contains("503"), "{error:#}");
        {
            let log = log.lock().expect("the log");
            let first = log
                .iter()
                .find(|received| received.body == "SELECT * FROM t")
                .expect("the query was sent without its semicolon");
            assert_eq!(first.header("x-trino-user"), Some("ann"));
            assert_eq!(first.header("x-trino-catalog"), Some("hive"));
            assert_eq!(first.header("x-trino-schema"), Some("sales"));
            assert_eq!(first.header("authorization"), None);
            let asked = log
                .iter()
                .filter(|received| received.line.ends_with("/q/s/2"))
                .count();
            assert_eq!(asked, MAX_ATTEMPTS as usize + 1, "and one DELETE");
        }
        provider
            .execute_query("", "SELECT 1")
            .await
            .expect("it runs");
        let log = log.lock().expect("the log");
        assert_eq!(
            log.last()
                .and_then(|received| received.header("x-trino-session")),
            Some("a=b"),
            "the session is sent back"
        );
    }

    #[tokio::test]
    async fn a_long_result_is_cut_for_the_grid_and_ended_on_the_server() {
        let (provider, log) = server(|received| {
            let next = Some(format!(
                "{}/v1/statement/executing/q/s/1",
                received.address()
            ));
            Some(match received.line.as_str() {
                FIRST | "GET /v1/statement/executing/q/s/1" => {
                    let rows: Vec<Value> =
                        (0..300).map(|number| json!([number.to_string()])).collect();
                    page(&["x"], Value::Array(rows), next)
                }
                "DELETE /v1/statement/executing/q/s/1" => Answer::text(204, ""),
                other => Answer::text(400, other),
            })
        })
        .await;
        let result = provider
            .execute_query("hive.sales", "SELECT * FROM t")
            .await
            .expect("it runs");
        assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
        assert_eq!(
            lines(&log).last().map(String::as_str),
            Some("DELETE /v1/statement/executing/q/s/1")
        );
    }

    #[tokio::test]
    async fn a_read_only_query_runs_where_the_server_refuses_writes() {
        let (provider, log) = server(|received| {
            Some(match received.body.as_str() {
                "START TRANSACTION READ ONLY" => Answer::json(200, json!({ "id": "q" }))
                    .with_header("X-Trino-Started-Transaction-Id", "tx-1"),
                "SELECT 2 AS x" => page(&["x"], json!([[2]]), None),
                "ROLLBACK" => Answer::json(200, json!({ "id": "q" })),
                other => Answer::text(400, other),
            })
        })
        .await;
        let result = provider
            .execute_read_only("hive.sales", "SELECT 2 AS x;")
            .await
            .expect("a read runs");
        assert_eq!(result.rows, [[Some("2".to_string())]]);
        let error = provider
            .execute_read_only("hive.sales", "DELETE FROM t")
            .await
            .expect_err("a write is refused");
        assert!(read_only::is_refusal(&error), "{error:#}");
        let log = log.lock().expect("the log");
        let sent: Vec<(&str, Option<&str>)> = log
            .iter()
            .skip(1)
            .map(|received| {
                (
                    received.body.as_str(),
                    received.header("x-trino-transaction-id"),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("START TRANSACTION READ ONLY", Some("NONE")),
                ("SELECT 2 AS x", Some("tx-1")),
                ("ROLLBACK", Some("tx-1")),
            ]
        );
    }

    #[tokio::test]
    async fn a_read_only_connection_exports_where_the_server_refuses_writes() {
        const QUERY: &str = "-- the total\nSELECT 2 AS x";
        let (provider, log) = server(|received| {
            Some(match received.body.as_str() {
                "START TRANSACTION READ ONLY" => Answer::json(200, json!({ "id": "q" }))
                    .with_header("X-Trino-Started-Transaction-Id", "tx-1"),
                QUERY => page(&["x"], json!([[2]]), None),
                "ROLLBACK" => Answer::json(200, json!({ "id": "q" })),
                other => Answer::text(400, other),
            })
        })
        .await;
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_guarded_streaming("hive.sales", QUERY, &mut sink)
            .await
            .expect("a read runs");
        assert_eq!((count, sink.rows.len()), (1, 1));
        let passthrough = "SELECT * FROM TABLE(pg.system.query(query => 'DELETE FROM t'))";
        let error = provider
            .execute_guarded_streaming("hive.sales", passthrough, &mut sink)
            .await
            .expect_err("what another database is told to do is not known");
        assert!(read_only::is_refusal(&error), "{error:#}");
        let sent: Vec<String> = log
            .lock()
            .expect("the log")
            .iter()
            .skip(1)
            .map(|received| received.body.clone())
            .collect();
        assert_eq!(sent, ["START TRANSACTION READ ONLY", QUERY, "ROLLBACK"]);
    }

    #[tokio::test]
    async fn a_catalog_that_is_down_does_not_hide_the_others() {
        let (provider, _) = server(|received| {
            Some(match received.body.as_str() {
                "SHOW CATALOGS" => page(&["Catalog"], json!([["broken"], ["tpch"]]), None),
                "SHOW SCHEMAS FROM \"tpch\"" => page(
                    &["Schema"],
                    json!([["information_schema"], ["tiny"]]),
                    None,
                ),
                "SHOW SCHEMAS FROM \"broken\"" => Answer::json(
                    200,
                    json!({ "id": "q", "error": { "message": "no connection", "errorName": "JDBC_ERROR" } }),
                ),
                other => Answer::text(400, other),
            })
        })
        .await;
        let names: Vec<String> = provider
            .list_databases()
            .await
            .expect("the ones that answer")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert_eq!(names, ["tpch.tiny"]);
    }

    #[tokio::test]
    async fn a_running_query_is_ended_at_its_next_address() {
        let ended = Arc::new(AtomicBool::new(false));
        let polls = Arc::new(AtomicUsize::new(0));
        let (provider, log) = server({
            let polls = polls.clone();
            move |received| {
                let next = format!("{}/v1/statement/executing/q/s/1", received.address());
                if received.line.starts_with("DELETE") {
                    ended.store(true, Ordering::SeqCst);
                    return Some(Answer::text(204, ""));
                }
                if received.line.starts_with("GET") {
                    polls.fetch_add(1, Ordering::SeqCst);
                }
                Some(if ended.load(Ordering::SeqCst) {
                    Answer::json(200, json!({ "id": "q", "error": { "message": "Query was canceled", "errorName": "USER_CANCELED" } }))
                } else {
                    Answer::json(200, json!({ "id": "q", "nextUri": next }))
                })
            }
        })
        .await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("nothing to do"),
            Interrupted::NothingRunning
        );
        let query = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", "SELECT count(*) FROM t").await }
        });
        wait_for(&log, |received| received.line.starts_with("GET")).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("the request is sent"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(10), query)
            .await
            .expect("it ends soon")
            .expect("the task ran")
            .expect_err("a cancelled query is an error");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        assert!(polls.load(Ordering::SeqCst) > 0);
        assert!(provider.lock_next().is_empty());
    }

    #[tokio::test]
    async fn a_password_is_never_sent_in_the_clear() {
        let (mut config, log) =
            serve(DatabaseDriver::Trino, |_| Some(Answer::text(200, "{}"))).await;
        config.password = "secret".to_string();
        assert!(TrinoProvider::connect(&config).await.is_err());
        assert!(lines(&log).is_empty());
    }
}

/// Integration tests against a real server.
///
/// Set TRINO_TEST_URL, for example `http://admin@localhost:8080`, then use
/// `cargo test -p db_client -- --include-ignored` to execute. They need the
/// `tpch` and `memory` catalogs, which the server's own container image has.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::http_api::percent_decode;
    use reqwest::Url;
    use std::sync::Arc;
    use uuid::Uuid;

    async fn provider_from_env() -> Arc<TrinoProvider> {
        let url = std::env::var("TRINO_TEST_URL")
            .unwrap_or_else(|_| panic!("TRINO_TEST_URL env var required for integration tests"));
        let url = Url::parse(&url).expect("the variable is a URL");
        let config = ConnectionConfig {
            driver: DatabaseDriver::Trino,
            host: url.host_str().unwrap_or("localhost").to_string(),
            port: url.port().unwrap_or(8080),
            username: percent_decode(url.username()),
            password: percent_decode(url.password().unwrap_or_default()),
            ssl_mode: if url.scheme() == "https" {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        };
        Arc::new(
            TrinoProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    #[tokio::test]
    #[ignore = "requires a Trino server (set TRINO_TEST_URL)"]
    async fn trino_lists_and_describes_tables() {
        let provider = provider_from_env().await;
        let databases: Vec<String> = provider
            .list_databases()
            .await
            .expect("the schemas")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert!(
            databases.contains(&"tpch.tiny".to_string()),
            "{databases:?}"
        );
        let tables = provider.list_tables("tpch.tiny").await.expect("the tables");
        assert!(tables.iter().any(|table| table.name == "orders"));
        let columns = provider
            .describe_table("tpch.tiny", "nation")
            .await
            .expect("the columns");
        assert_eq!(columns[0].name, "nationkey");
        assert_eq!(columns[0].data_type, "bigint");
        let all = provider
            .describe_database("tpch.tiny", &["nation".to_string(), "region".to_string()])
            .await
            .expect("both tables");
        assert_eq!(all.len(), 2);
        let ddl = provider
            .get_table_ddl("tpch.tiny", "nation")
            .await
            .expect("the definition");
        assert!(ddl.starts_with("CREATE TABLE"), "{ddl}");
    }

    #[tokio::test]
    #[ignore = "requires a Trino server (set TRINO_TEST_URL)"]
    async fn trino_runs_cuts_and_streams_queries() {
        let provider = provider_from_env().await;
        let grid = provider
            .execute_query("tpch.tiny", "SELECT * FROM orders")
            .await
            .expect("it runs");
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("tpch.tiny", "SELECT orderkey FROM orders", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 15_000);
        assert_eq!(sink.rows.len(), 15_000);
        let values = provider
            .execute_query(
                "tpch.tiny",
                "SELECT CAST(ROW(1, 'a') AS ROW(x bigint, y varchar)) AS r, TIMESTAMP '2026-01-02 03:04:05.123456' AS t, DECIMAL '1.10' AS d",
            )
            .await
            .expect("it runs");
        assert_eq!(
            values.rows[0],
            [
                Some("{\"x\":1,\"y\":\"a\"}".to_string()),
                Some("2026-01-02 03:04:05.123456".to_string()),
                Some("1.10".to_string())
            ]
        );
        let paged = DatabaseDriver::Trino
            .page_query("SELECT nationkey FROM nation ORDER BY nationkey DESC", 2, 3)
            .expect("a page");
        let paged = provider
            .execute_query("tpch.tiny", &paged)
            .await
            .expect("the page runs");
        assert_eq!(
            paged.rows,
            [[Some("21".to_string())], [Some("20".to_string())]]
        );
    }

    #[tokio::test]
    #[ignore = "requires a Trino server (set TRINO_TEST_URL)"]
    async fn trino_itself_refuses_a_write_in_a_read_only_transaction() {
        let provider = provider_from_env().await;
        let table = format!("zdbt_{}", Uuid::new_v4().simple());
        provider
            .execute_query(
                "memory.default",
                &format!("CREATE TABLE {table} (a bigint)"),
            )
            .await
            .expect("Failed to create the scratch table");
        let written = provider
            .execute_query(
                "memory.default",
                &format!("INSERT INTO {table} VALUES 1, 2"),
            )
            .await;
        // Past the check of the text, straight to the guard of the server.
        let refused = provider
            .run_for_the_grid(
                "memory.default",
                &format!("INSERT INTO {table} VALUES 3"),
                true,
            )
            .await;
        let read = provider
            .execute_read_only("memory.default", &format!("SELECT count(*) FROM {table}"))
            .await;
        let renamed = provider
            .rename_table("memory.default", &table, &format!("{table}_new"))
            .await;
        provider
            .drop_table("memory.default", &format!("{table}_new"))
            .await
            .expect("Failed to clean up the scratch table");
        assert_eq!(written.expect("the insert runs").rows_affected, 2);
        let refused = refused.expect_err("the server refuses it");
        assert!(format!("{refused:#}").contains("read-only"), "{refused:#}");
        assert_eq!(read.expect("a read runs").rows, [[Some("2".to_string())]]);
        renamed.expect("it is renamed");
    }

    #[tokio::test]
    #[ignore = "requires a Trino server (set TRINO_TEST_URL)"]
    async fn trino_running_query_is_stopped_from_outside() {
        let provider = provider_from_env().await;
        let running = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query(
                        "tpch.sf1000",
                        "SELECT count(*) FROM lineitem a CROSS JOIN lineitem b WHERE a.comment < b.comment",
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("the server is asked"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .expect("it ends soon")
            .expect("the task ran")
            .expect_err("a cancelled query is an error");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
    }
}
