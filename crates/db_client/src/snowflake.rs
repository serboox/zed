use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::dialect::TableName;
use crate::document_rows::{CollectedRows, cell_text};
use crate::epoch_time::{date_text, time_text, timestamp_text};
use crate::http_api::{base_url, build_client, expand_home, is_loopback, or_cancelled, read_body};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::rsa_token::TokenSigner;
use crate::schema::{
    ColumnInfo, DatabaseInfo, ProcedureInfo, ProcedureKind, QueryResult, SequenceInfo, TableInfo,
    TableKind, UNENFORCED_KEY, add_note,
};
use crate::{DEFAULT_APPLICATION_NAME, MAX_RESULT_ROWS};

const HOST_SUFFIX: &str = ".snowflakecomputing.com";
const TOKEN_TYPE_HEADER: &str = "X-Snowflake-Authorization-Token-Type";
const KEY_PAIR_TOKEN: &str = "KEYPAIR_JWT";
const ACCESS_TOKEN: &str = "PROGRAMMATIC_ACCESS_TOKEN";

/// The server takes a token for an hour at most, whatever the token itself says.
const TOKEN_LIFETIME: Duration = Duration::from_secs(59 * 60);
/// A token is made anew this long before its end, for clocks that disagree.
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

/// The rows are there, but not all of them.
const RESULT_TOO_LARGE: &str = "391908";

const FIRST_WAIT: Duration = Duration::from_millis(100);
const LONGEST_WAIT: Duration = Duration::from_secs(2);
const MAX_ATTEMPTS: u32 = 6;

/// Only the server knows the time zone of the session, so it writes these itself.
/// Every other value it sends as a number, from which nothing is lost.
const LOCAL_TIMESTAMP_FORMAT: &str = "YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM";

/// `SHOW` leaves out whatever is past this many objects and does not say so.
const SHOW_LIMIT: usize = 10_000;

const INFORMATION_SCHEMA: &str = "INFORMATION_SCHEMA";

/// The entry of the tree for one schema. Snowflake has databases, and schemas in
/// them, where the tree has one level. The names are written the way SQL takes
/// them: without quotes only where the server would read them back the same.
pub(crate) fn schema_name(database: &str, schema: &str) -> String {
    format!("{}.{}", written_name(database), written_name(schema))
}

fn written_name(name: &str) -> String {
    let is_plain = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_uppercase() || first == '_')
        && name.chars().all(|character| {
            character.is_ascii_uppercase()
                || character.is_ascii_digit()
                || matches!(character, '_' | '$')
        });
    if is_plain {
        name.to_string()
    } else {
        DatabaseDriver::Snowflake.quote_identifier(name)
    }
}

/// The database of an entry and its schema. A name typed by hand may be a database
/// alone, and in lower case: outside quotes the server has only upper case.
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
            if in_quotes {
                part.push(character);
            } else {
                part.extend(character.to_uppercase());
            }
        }
    }
    let schema = (parts.len() > 1).then(|| parts.pop()).flatten();
    let database = parts.pop().unwrap_or_default();
    (database, schema.filter(|schema| !schema.is_empty()))
}

/// A name from the form, the way the server keeps it. The service compares these
/// with their case.
fn setting_name(name: &Option<String>) -> Option<String> {
    let name = name.as_deref()?.trim();
    let quoted = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'));
    let name = match quoted {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => name.to_uppercase(),
    };
    Some(name).filter(|name| !name.is_empty())
}

/// The address of an account: `myorg-myaccount`, an old locator with its region
/// (`xy12345.eu-central-1`), or a whole host, which a private link needs.
fn account_host(account: &str) -> String {
    let account = account
        .trim()
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let is_a_host = is_loopback(account)
        || account
            .to_ascii_lowercase()
            .contains(HOST_SUFFIX.trim_end_matches(".com"));
    if is_a_host {
        account.to_string()
    } else {
        // An underscore cannot stand in the name of a host that TLS is checked for,
        // and the service answers to a hyphen as well.
        format!("{}{HOST_SUFFIX}", account.replace('_', "-"))
    }
}

/// The account as a token names it: without the region, and in upper case.
fn account_in_token(host: &str) -> String {
    let account = host.split('.').next().unwrap_or_default();
    let is_global = host.to_ascii_lowercase().contains(".global.");
    match account.split_once('-') {
        // The address of a replicated account ends in an identifier of its own.
        Some((name, _)) if is_global => name.to_uppercase(),
        _ => account.to_uppercase(),
    }
}

enum Credentials {
    KeyPair {
        signer: TokenSigner,
        account_and_user: String,
        fingerprint: String,
        current: Mutex<Option<(String, SystemTime)>>,
    },
    AccessToken(String),
}

impl Credentials {
    fn token(&self) -> Result<(String, &'static str)> {
        let (signer, account_and_user, fingerprint, current) = match self {
            Self::AccessToken(token) => return Ok((token.clone(), ACCESS_TOKEN)),
            Self::KeyPair {
                signer,
                account_and_user,
                fingerprint,
                current,
            } => (signer, account_and_user, fingerprint, current),
        };
        let now = SystemTime::now();
        let mut current = current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((token, ends_at)) = current.as_ref()
            && now + TOKEN_MARGIN < *ends_at
        {
            return Ok((token.clone(), KEY_PAIR_TOKEN));
        }
        let issued_at = now
            .duration_since(UNIX_EPOCH)
            .context("The clock is set before 1970")?
            .as_secs();
        let token = signer.sign(
            None,
            &json!({
                "iss": format!("{account_and_user}.{fingerprint}"),
                "sub": account_and_user,
                "iat": issued_at,
                "exp": issued_at + TOKEN_LIFETIME.as_secs(),
            }),
        )?;
        *current = Some((token.clone(), now + TOKEN_LIFETIME));
        Ok((token, KEY_PAIR_TOKEN))
    }
}

#[derive(Debug)]
struct Column {
    name: String,
    kind: String,
    scale: usize,
}

impl Column {
    fn from_reply(column: &Value) -> Self {
        Self {
            name: text_field(column, "name").to_string(),
            kind: text_field(column, "type").to_ascii_lowercase(),
            scale: column
                .get("scale")
                .and_then(Value::as_u64)
                .and_then(|scale| usize::try_from(scale).ok())
                .unwrap_or(0),
        }
    }

    /// The value as the server's own tools would show it. What does not look as it
    /// is documented to is left as it came.
    fn text_of(&self, value: String) -> String {
        let shown = match self.kind.as_str() {
            "date" => value.parse().ok().map(date_text),
            "time" => moment(&value)
                .map(|(seconds, nanoseconds)| time_text(seconds, nanoseconds, self.scale)),
            "timestamp_ntz" => moment(&value)
                .map(|(seconds, nanoseconds)| timestamp_text(seconds, nanoseconds, self.scale)),
            "timestamp_tz" => self.with_its_own_zone(&value),
            "timestamp_ltz" => match moment(&value) {
                Some((seconds, nanoseconds)) => Some(format!(
                    "{} +00:00",
                    timestamp_text(seconds, nanoseconds, self.scale)
                )),
                None => self.without_extra_digits(&value),
            },
            _ => None,
        };
        shown.unwrap_or(value)
    }

    /// `1616173619.000000000 1500`: the moment, and the offset of the zone in
    /// minutes with 1440 added to it.
    fn with_its_own_zone(&self, value: &str) -> Option<String> {
        let (at, zone) = value.split_once(' ')?;
        let (seconds, nanoseconds) = moment(at)?;
        let offset = zone.trim().parse::<i64>().ok()?.checked_sub(1_440)?;
        let sign = if offset < 0 { '-' } else { '+' };
        Some(format!(
            "{} {sign}{:02}:{:02}",
            timestamp_text(
                seconds.checked_add(offset.checked_mul(60)?)?,
                nanoseconds,
                self.scale
            ),
            offset.abs() / 60,
            offset.abs() % 60
        ))
    }

    /// Cuts the nine digits that [`LOCAL_TIMESTAMP_FORMAT`] asks for to those that
    /// the column has.
    fn without_extra_digits(&self, value: &str) -> Option<String> {
        let (before, after) = value.split_once('.')?;
        let (digits, zone) = after.split_once(' ')?;
        Some(if self.scale == 0 {
            format!("{before} {zone}")
        } else {
            format!("{before}.{} {zone}", digits.get(..self.scale)?)
        })
    }
}

/// Reads seconds since 1970 with a fraction, without the rounding of a float.
fn moment(value: &str) -> Option<(i64, u32)> {
    const NANOSECONDS: i128 = 1_000_000_000;
    let (is_negative, value) = match value.strip_prefix('-') {
        Some(value) => (true, value),
        None => (false, value),
    };
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    let are_digits = |text: &str| text.chars().all(|digit| digit.is_ascii_digit());
    if seconds.is_empty() || !are_digits(seconds) || !are_digits(fraction) || fraction.len() > 9 {
        return None;
    }
    let fraction: i128 = format!("{fraction:0<9}").parse().ok()?;
    let total = seconds.parse::<i64>().ok()? as i128 * NANOSECONDS + fraction;
    let total = if is_negative { -total } else { total };
    Some((
        i64::try_from(total.div_euclid(NANOSECONDS)).ok()?,
        u32::try_from(total.rem_euclid(NANOSECONDS)).ok()?,
    ))
}

#[derive(Debug)]
struct StatementError {
    message: String,
    code: String,
    state: String,
}

impl std::fmt::Display for StatementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)?;
        match (self.code.is_empty(), self.state.is_empty()) {
            (false, false) => write!(formatter, " ({}, SQLSTATE {})", self.code, self.state),
            (false, true) => write!(formatter, " ({})", self.code),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for StatementError {}

fn text_field<'a>(reply: &'a Value, name: &str) -> &'a str {
    reply.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn list_field<'a>(reply: &'a Value, name: &str) -> &'a [Value] {
    reply
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// What the service said about a statement.
enum Reply {
    StillRunning { handle: String },
    Finished(Value),
}

/// Where a statement runs, and how.
#[derive(Default)]
struct Surroundings<'a> {
    database: Option<String>,
    schema: Option<String>,
    tag: Option<&'a str>,
    limit: Option<u64>,
    is_a_transaction: bool,
}

#[derive(Debug, Default)]
struct Outcome {
    written: u64,
    changed: Option<u64>,
}

pub struct SnowflakeProvider {
    client: reqwest::Client,
    base_url: String,
    credentials: Credentials,
    /// What the connection's settings name: a database, or a schema in one.
    default_database: String,
    warehouse: Option<String>,
    role: Option<String>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// The server's handle of each running statement, by the statement's tag.
    handles: Mutex<HashMap<String, String>>,
}

impl SnowflakeProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        if config.host.trim().is_empty() {
            anyhow::bail!("Snowflake needs the identifier of the account, such as myorg-myaccount");
        }
        let host = account_host(&config.host);
        if config.ssl_mode == SslMode::Disabled && !is_loopback(&host) {
            anyhow::bail!("Snowflake is reached over TLS only. Choose another SSL mode");
        }
        let key_path = config
            .credentials_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let credentials = match key_path {
            Some(path) => {
                let user = config.username.trim();
                if user.is_empty() {
                    anyhow::bail!("A private key needs the name of its user");
                }
                let path = expand_home(path);
                let pem = std::fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read {}", path.display()))?;
                let signer = TokenSigner::from_pem(&pem, &config.password)?;
                Credentials::KeyPair {
                    fingerprint: signer.public_key_fingerprint()?,
                    signer,
                    account_and_user: format!(
                        "{}.{}",
                        account_in_token(&host),
                        user.to_uppercase()
                    ),
                    current: Mutex::new(None),
                }
            }
            None if config.password.trim().is_empty() => anyhow::bail!(
                "Snowflake needs a private key file or a programmatic access token; its API takes no passwords"
            ),
            None => Credentials::AccessToken(config.password.trim().to_string()),
        };
        let config = ConnectionConfig {
            host,
            ..config.clone()
        };
        let provider = Self {
            client: build_client(&config)?,
            base_url: base_url(&config),
            credentials,
            default_database: config.database.clone().unwrap_or_default(),
            warehouse: setting_name(&config.warehouse),
            role: setting_name(&config.role),
            statements: StatementTracker::new(),
            handles: Mutex::new(HashMap::new()),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to Snowflake")?;
        Ok(provider)
    }

    fn lock_handles(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn surroundings(&self, database: &str) -> Surroundings<'static> {
        let database = if database.trim().is_empty() {
            &self.default_database
        } else {
            database
        };
        let (database, schema) = split_schema_name(database);
        Surroundings {
            database: Some(database).filter(|database| !database.is_empty()),
            schema,
            ..Surroundings::default()
        }
    }

    fn headers(&self) -> Result<HeaderMap> {
        let (token, token_type) = self.credentials.token()?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("The access token has characters that cannot be sent in a header")?;
        authorization.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, authorization);
        headers.insert(TOKEN_TYPE_HEADER, HeaderValue::from_static(token_type));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        // The service refuses a request without one.
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(DEFAULT_APPLICATION_NAME),
        );
        Ok(headers)
    }

    /// Sends a request until the service itself has answered it. `path` tells the
    /// attempts apart, because a statement that is sent again has to say so.
    async fn exchange(
        &self,
        method: Method,
        path: impl Fn(u32) -> String,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut attempt = 0;
        loop {
            let mut request = self
                .client
                .request(
                    method.clone(),
                    format!("{}/api/v2/statements{}", self.base_url, path(attempt)),
                )
                .headers(self.headers()?);
            if method == Method::POST {
                // An empty body as well, for its length to be sent.
                request = request.body(body.map(Value::to_string).unwrap_or_default());
            }
            attempt += 1;
            let response = request
                .send()
                .await
                .context("HTTP request to Snowflake failed")?;
            let status = response.status();
            let reply = read_body(response).await?;
            let reply: Option<Value> = serde_json::from_slice(&reply).ok();
            let is_busy = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );
            // With a handle in it, the answer is about the statement.
            let is_about_a_statement = reply
                .as_ref()
                .is_some_and(|reply| !text_field(reply, "statementHandle").is_empty());
            if is_busy && !is_about_a_statement && attempt < MAX_ATTEMPTS {
                tokio::time::sleep((FIRST_WAIT * 2u32.pow(attempt)).min(LONGEST_WAIT)).await;
                continue;
            }
            return match reply {
                Some(reply) => Ok((status, reply)),
                None => anyhow::bail!("Snowflake answered with {status} and no JSON"),
            };
        }
    }

    fn read_reply(status: StatusCode, reply: Value) -> Result<Reply> {
        let handle = text_field(&reply, "statementHandle");
        match status {
            StatusCode::OK => Ok(Reply::Finished(reply)),
            StatusCode::ACCEPTED | StatusCode::TOO_MANY_REQUESTS if !handle.is_empty() => {
                Ok(Reply::StillRunning {
                    handle: handle.to_string(),
                })
            }
            _ => {
                let message = text_field(&reply, "message");
                Err(StatementError {
                    message: if message.is_empty() {
                        format!("Snowflake answered with {status}")
                    } else {
                        message.to_string()
                    },
                    code: text_field(&reply, "code").to_string(),
                    state: text_field(&reply, "sqlState").to_string(),
                }
                .into())
            }
        }
    }

    /// Asked to run it on its own, the service answers at once with the handle of
    /// the statement, without which it could not be stopped for 45 seconds.
    async fn start(&self, sql: &str, surroundings: &Surroundings<'_>) -> Result<Reply> {
        let mut body = json!({
            "statement": sql,
            "parameters": {
                "timestamp_ltz_output_format": LOCAL_TIMESTAMP_FORMAT,
                // The server refuses a second statement unless it is told to expect
                // one.
                "multi_statement_count": if surroundings.is_a_transaction { "0" } else { "1" },
                "query_tag": DEFAULT_APPLICATION_NAME,
            },
        });
        for (name, value) in [
            ("database", &surroundings.database),
            ("schema", &surroundings.schema),
            ("warehouse", &self.warehouse),
            ("role", &self.role),
        ] {
            if let Some(value) = value {
                body[name] = value.as_str().into();
            }
        }
        let request_id = uuid::Uuid::new_v4();
        let path = |attempt: u32| {
            let again = if attempt > 0 { "&retry=true" } else { "" };
            format!("?async=true&requestId={request_id}{again}")
        };
        let (status, reply) = self.exchange(Method::POST, path, Some(&body)).await?;
        Self::read_reply(status, reply)
    }

    async fn cancel(&self, handle: &str) -> Result<()> {
        let (status, reply) = self
            .exchange(Method::POST, |_| format!("/{handle}/cancel"), None)
            .await?;
        // A statement that has ended by itself in the meantime is not found.
        if status == StatusCode::OK || status == StatusCode::UNPROCESSABLE_ENTITY {
            return Ok(());
        }
        Self::read_reply(status, reply).map(|_| ())
    }

    /// Runs a statement and writes its rows as they come, one partition at a time.
    async fn run(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let outcome = self.run_to_the_end(sql, surroundings, running, sink).await;
        if let Some(tag) = surroundings.tag {
            self.lock_handles().remove(tag);
        }
        outcome
    }

    async fn run_to_the_end(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let was_cancelled = || running.is_some_and(|running| running.was_cancelled());
        let mut reply = self.start(sql, surroundings).await?;
        let mut wait = FIRST_WAIT;
        let mut finished = loop {
            let handle = match reply {
                Reply::Finished(finished) => break finished,
                Reply::StillRunning { handle } => handle,
            };
            if let Some(tag) = surroundings.tag {
                self.lock_handles().insert(tag.to_string(), handle.clone());
            }
            if was_cancelled() {
                // The request to stop may have come before there was a handle to
                // stop the statement by.
                if let Err(error) = self.cancel(&handle).await {
                    log::warn!("could not stop a Snowflake statement: {error:#}");
                }
                return Err(StatementCancelled.into());
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT);
            let (status, answer) = self
                .exchange(Method::GET, |_| format!("/{handle}"), None)
                .await?;
            reply = Self::read_reply(status, answer)?;
        };

        let handle = text_field(&finished, "statementHandle").to_string();
        let description = finished
            .get_mut("resultSetMetaData")
            .map(Value::take)
            .unwrap_or_default();
        let columns: Vec<Column> = list_field(&description, "rowType")
            .iter()
            .map(Column::from_reply)
            .collect();
        let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
        sink.write_columns(&names)?;

        let mut outcome = Outcome {
            written: 0,
            changed: changed_rows(&description, &finished),
        };
        let partitions = list_field(&description, "partitionInfo").len().max(1);
        let mut rows = take_rows(&mut finished);
        for partition in 0..partitions {
            if partition > 0 {
                if was_cancelled() {
                    return Err(StatementCancelled.into());
                }
                let (status, answer) = self
                    .exchange(
                        Method::GET,
                        |_| format!("/{handle}?partition={partition}"),
                        None,
                    )
                    .await?;
                let Reply::Finished(mut answer) = Self::read_reply(status, answer)? else {
                    anyhow::bail!("Snowflake did not give part {partition} of the result");
                };
                rows = take_rows(&mut answer);
            }
            for row in std::mem::take(&mut rows) {
                if surroundings
                    .limit
                    .is_some_and(|limit| outcome.written >= limit)
                {
                    return Ok(outcome);
                }
                sink.write_row(&row_cells(row, &columns))?;
                outcome.written += 1;
            }
        }
        if text_field(&finished, "code") == RESULT_TOO_LARGE {
            anyhow::bail!(
                "The result is too large for Snowflake's API, which left out the rows after row {}",
                outcome.written
            );
        }
        Ok(outcome)
    }

    async fn run_for_the_grid(
        &self,
        database: &str,
        sql: &str,
        is_a_transaction: bool,
    ) -> Result<QueryResult> {
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let mut collected = CollectedRows::default();
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            limit: Some(MAX_RESULT_ROWS as u64),
            is_a_transaction,
            ..self.surroundings(database)
        };
        let outcome = self
            .run(sql, &surroundings, Some(&running), &mut collected)
            .await;
        let outcome = or_cancelled(outcome, &running)?;
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected: outcome.changed.unwrap_or(outcome.written),
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// The whole result of a query of our own.
    async fn rows(&self, database: &str, sql: &str) -> Result<NamedRows> {
        let mut collected = CollectedRows::default();
        self.run(sql, &self.surroundings(database), None, &mut collected)
            .await?;
        Ok(NamedRows(collected))
    }

    fn schema_of(&self, database: &str) -> Result<(String, String)> {
        let surroundings = self.surroundings(database);
        surroundings
            .database
            .zip(surroundings.schema)
            .with_context(|| {
                format!("`{database}` does not name a schema; write it as `database.schema`")
            })
    }

    fn quoted_schema(&self, database: &str) -> Result<String> {
        let (database, schema) = self.schema_of(database)?;
        let driver = DatabaseDriver::Snowflake;
        Ok(format!(
            "{}.{}",
            driver.quote_identifier(&database),
            driver.quote_identifier(&schema)
        ))
    }

    fn table(&self, database: &str, table: &str) -> Result<String> {
        let (database, schema) = self.schema_of(database)?;
        Ok(DatabaseDriver::Snowflake
            .quote_qualified_table(TableName::new(&schema_name(&database, &schema), table)))
    }

    async fn is_a_view(&self, database: &str, table: &str) -> Result<bool> {
        let query = format!(
            "SHOW TERSE OBJECTS IN SCHEMA {} STARTS WITH {}",
            self.quoted_schema(database)?,
            DatabaseDriver::Snowflake.quote_string(table)
        );
        let objects = self.rows(database, &query).await?;
        Ok(objects.iter().any(|object| {
            object.text("name") == Some(table)
                && object
                    .text("kind")
                    .is_some_and(|kind| kind.contains("VIEW"))
        }))
    }

    async fn ddl(&self, database: &str, kind: &str, name: &str) -> Result<String> {
        let driver = DatabaseDriver::Snowflake;
        let rows = self
            .rows(
                database,
                &format!(
                    "SELECT GET_DDL({}, {}, TRUE)",
                    driver.quote_string(kind),
                    driver.quote_string(name)
                ),
            )
            .await?;
        let ddl = rows
            .0
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .context("Snowflake gave no definition")?;
        Ok(format!("{}\n", ddl.trim_end()))
    }

    async fn routines(&self, database: &str, kind: ProcedureKind) -> Result<Vec<ProcedureInfo>> {
        let what = match kind {
            ProcedureKind::Procedure => "PROCEDURES",
            ProcedureKind::Function => "FUNCTIONS",
        };
        let query = format!(
            "SHOW USER {what} IN SCHEMA {}",
            self.quoted_schema(database)?
        );
        Ok(self
            .rows(database, &query)
            .await?
            .iter()
            .filter_map(|routine| {
                Some(ProcedureInfo {
                    name: routine.text("name")?.to_string(),
                    kind: kind.clone(),
                    definition: None,
                })
            })
            .collect())
    }
}

/// A result whose columns are looked up by name: the server adds columns to the
/// answers of `SHOW` from release to release.
struct NamedRows(CollectedRows);

struct NamedRow<'a> {
    columns: &'a [String],
    cells: &'a [Option<String>],
}

impl NamedRows {
    fn iter(&self) -> impl Iterator<Item = NamedRow<'_>> {
        self.0.rows.iter().map(|cells| NamedRow {
            columns: &self.0.columns,
            cells,
        })
    }

    fn len(&self) -> usize {
        self.0.rows.len()
    }
}

impl<'a> NamedRow<'a> {
    fn text(&self, name: &str) -> Option<&'a str> {
        let position = self.columns.iter().position(|column| column == name)?;
        self.cells.get(position)?.as_deref()
    }

    fn filled(&self, name: &str) -> Option<String> {
        self.text(name)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    }
}

fn take_rows(reply: &mut Value) -> Vec<Value> {
    match reply.get_mut("data").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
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
            let text = cell_text(value)?;
            Some(match columns.get(position) {
                Some(column) => column.text_of(text),
                None => text,
            })
        })
        .collect()
}

/// The documentation puts the numbers next to the description of the result in one
/// place, and inside it in another.
fn changed_rows(description: &Value, reply: &Value) -> Option<u64> {
    let stats = [reply, description]
        .into_iter()
        .find_map(|place| place.get("stats").filter(|stats| stats.is_object()))?;
    let count = |name: &str| {
        let value = stats.get(name)?;
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    };
    Some(
        ["numRowsInserted", "numRowsUpdated", "numRowsDeleted"]
            .into_iter()
            .filter_map(count)
            .sum(),
    )
}

/// The type of a column as DDL writes it, from the JSON that `SHOW COLUMNS` gives.
fn type_name(description: &str) -> (String, bool) {
    let Ok(description) = serde_json::from_str::<Value>(description) else {
        return (description.to_string(), true);
    };
    let number = |name: &str| description.get(name).and_then(Value::as_u64);
    let kind = text_field(&description, "type");
    let name = match (kind, number("precision"), number("scale"), number("length")) {
        ("FIXED", Some(precision), Some(scale), _) => format!("NUMBER({precision},{scale})"),
        ("FIXED", ..) => "NUMBER".to_string(),
        ("REAL", ..) => "FLOAT".to_string(),
        ("TEXT", _, _, Some(length)) => format!("VARCHAR({length})"),
        ("TEXT", ..) => "VARCHAR".to_string(),
        ("BINARY", _, _, Some(length)) => format!("BINARY({length})"),
        ("TIME" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ", _, Some(scale), _) => {
            format!("{kind}({scale})")
        }
        _ => kind.to_string(),
    };
    let is_nullable = description
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (name, is_nullable)
}

/// The statement as the service takes it: one, and with no `;` after it, or a whole
/// transaction. There is no session, so what would only change one is refused here
/// with a better reason than the server's.
fn one_statement(sql: &str) -> Result<(&str, bool)> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let first = sql
        .split(';')
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_uppercase)
        .collect::<Vec<_>>();
    let first: Vec<&str> = first.iter().map(String::as_str).collect();
    let opens_a_transaction = matches!(
        first.as_slice(),
        ["BEGIN"] | ["BEGIN" | "START", "TRANSACTION"] | ["BEGIN", "WORK"]
    );
    if opens_a_transaction && sql.contains(';') {
        return Ok((sql, true));
    }
    if opens_a_transaction || matches!(first.as_slice(), ["COMMIT" | "ROLLBACK", ..]) {
        anyhow::bail!(
            "Snowflake's API keeps no transaction open between requests. Send it whole: BEGIN; ...; COMMIT;"
        );
    }
    if first.first() == Some(&"USE") {
        anyhow::bail!(
            "`USE` has no effect here: every query is sent with the schema chosen for the console, and with the warehouse and the role of the connection"
        );
    }
    Ok((sql, false))
}

#[async_trait]
impl DbProvider for SnowflakeProvider {
    async fn ping(&self) -> Result<()> {
        // It is answered without a warehouse, which would otherwise start and cost.
        self.rows("", "SELECT CURRENT_VERSION()").await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let place = match self.surroundings("").database {
            Some(database) => format!(
                "DATABASE {}",
                DatabaseDriver::Snowflake.quote_identifier(&database)
            ),
            None => "ACCOUNT".to_string(),
        };
        let schemas = self
            .rows("", &format!("SHOW TERSE SCHEMAS IN {place}"))
            .await
            .context("Failed to list the schemas")?;
        if schemas.len() >= SHOW_LIMIT {
            log::warn!(
                "Snowflake lists {SHOW_LIMIT} schemas at most: name a database in the connection"
            );
        }
        Ok(schemas
            .iter()
            .filter(|schema| schema.text("name") != Some(INFORMATION_SCHEMA))
            .filter_map(|schema| {
                Some(DatabaseInfo {
                    name: schema_name(schema.text("database_name")?, schema.text("name")?),
                })
            })
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let schema = self.quoted_schema(database)?;
        let mut tables: Vec<TableInfo> = Vec::new();
        loop {
            let from = tables.last().map(|table| {
                format!(
                    " FROM {}",
                    DatabaseDriver::Snowflake.quote_string(&table.name)
                )
            });
            let query = format!(
                "SHOW TERSE OBJECTS IN SCHEMA {schema} LIMIT {SHOW_LIMIT}{}",
                from.unwrap_or_default()
            );
            let objects = self
                .rows(database, &query)
                .await
                .context("Failed to list the tables")?;
            let known = tables.len();
            for object in objects.iter() {
                let Some(name) = object.text("name") else {
                    continue;
                };
                if tables.last().is_some_and(|last| last.name == name) {
                    continue;
                }
                tables.push(TableInfo {
                    name: name.to_string(),
                    kind: if object
                        .text("kind")
                        .is_some_and(|kind| kind.contains("VIEW"))
                    {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                });
            }
            if objects.len() < SHOW_LIMIT || tables.len() == known {
                return Ok(tables);
            }
        }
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
        let query = format!("DESCRIBE TABLE {}", self.table(database, table)?);
        Ok(self
            .rows(database, &query)
            .await
            .with_context(|| format!("Failed to describe {table}"))?
            .iter()
            .map(|column| {
                let mut extra = column.filled("expression").unwrap_or_default();
                if column.text("primary key") == Some("Y") {
                    add_note(&mut extra, UNENFORCED_KEY);
                }
                ColumnInfo {
                    name: column.text("name").unwrap_or_default().to_string(),
                    data_type: column.text("type").unwrap_or_default().to_string(),
                    is_nullable: column.text("null?") != Some("N"),
                    column_key: None,
                    default_value: column.filled("default"),
                    extra,
                }
            })
            .collect())
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let schema = self.quoted_schema(database)?;
        let columns = format!("SHOW COLUMNS IN SCHEMA {schema}");
        let keys = format!("SHOW PRIMARY KEYS IN SCHEMA {schema}");
        let (columns, keys) =
            futures::join!(self.rows(database, &columns), self.rows(database, &keys));
        let columns = columns.context("Failed to describe the tables")?;
        let keys = keys.context("Failed to read the primary keys")?;
        let keys: HashSet<(&str, &str)> = keys
            .iter()
            .filter_map(|key| key.text("table_name").zip(key.text("column_name")))
            .collect();
        let wanted: HashSet<&str> = tables.iter().map(String::as_str).collect();
        let mut described: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for column in columns.iter() {
            let Some((table, name)) = column.text("table_name").zip(column.text("column_name"))
            else {
                continue;
            };
            if !wanted.contains(table) {
                continue;
            }
            let (data_type, is_nullable) = type_name(column.text("data_type").unwrap_or_default());
            let mut extra = column.filled("autoincrement").unwrap_or_default();
            if keys.contains(&(table, name)) {
                add_note(&mut extra, UNENFORCED_KEY);
            }
            described
                .entry(table.to_string())
                .or_default()
                .push(ColumnInfo {
                    name: name.to_string(),
                    data_type,
                    is_nullable,
                    column_key: None,
                    default_value: column.filled("default"),
                    extra,
                });
        }
        if columns.len() >= SHOW_LIMIT {
            // The list was cut somewhere, perhaps in the middle of a table.
            if let Some(last) = columns
                .iter()
                .last()
                .and_then(|column| column.text("table_name"))
            {
                described.remove(last);
            }
            let missing: Vec<&String> = tables
                .iter()
                .filter(|table| !described.contains_key(*table))
                .collect();
            for table in missing {
                let columns = self.describe_table(database, table).await?;
                described.insert(table.clone(), columns);
            }
        }
        Ok(described)
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let (sql, is_a_transaction) = one_statement(sql)?;
        self.run_for_the_grid(database, sql, is_a_transaction)
            .await
            .context("Query execution failed")
    }

    /// The check of the text is what keeps a write out. The service has no read-only
    /// mode; all that it enforces itself is that there is only one statement, and
    /// whatever the connection's role is not granted.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::Snowflake)?;
        let (sql, _) = one_statement(query)?;
        self.run_for_the_grid(database, sql, false).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_sql(sql, Language::Snowflake)?;
        self.execute_query_streaming(database, sql, sink).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let (sql, is_a_transaction) = one_statement(sql)?;
        let running = self.statements.start(self.statements.arrive())?;
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            is_a_transaction,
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
            let handle = self.lock_handles().get(&running.tag).cloned();
            if let Some(handle) = handle {
                tokio::time::timeout(CONTROL_TIMEOUT, self.cancel(&handle))
                    .await
                    .context("Timed out asking the server to stop the statement")?
                    .context("The server refused to stop the statement")?;
                return Ok(Interrupted::Requested);
            }
            if self.statements.running().as_ref() != Some(&running) || Instant::now() >= deadline {
                return Ok(Interrupted::NothingRunning);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        // `TABLE` stands for a view as well.
        self.ddl(database, "TABLE", &self.table(database, table)?)
            .await
            .with_context(|| format!("Failed to read the definition of {table}"))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        self.ddl(database, "SCHEMA", &self.quoted_schema(database)?)
            .await
            .with_context(|| format!("Failed to read the definition of {database}"))
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let (procedures, functions) = futures::join!(
            self.routines(database, ProcedureKind::Procedure),
            self.routines(database, ProcedureKind::Function)
        );
        let mut routines = procedures.context("Failed to list the procedures")?;
        routines.extend(functions.context("Failed to list the functions")?);
        Ok(routines)
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        let query = format!("SHOW SEQUENCES IN SCHEMA {}", self.quoted_schema(database)?);
        Ok(self
            .rows(database, &query)
            .await
            .context("Failed to list the sequences")?
            .iter()
            .filter_map(|sequence| {
                Some(SequenceInfo {
                    name: sequence.text("name")?.to_string(),
                    current_value: sequence
                        .text("next_value")
                        .and_then(|value| value.parse().ok()),
                    increment: sequence
                        .text("interval")
                        .and_then(|value| value.parse().ok()),
                })
            })
            .collect())
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let query = format!("TRUNCATE TABLE {}", self.table(database, table)?);
        self.rows(database, &query)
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
        let query = format!("DROP {kind} {}", self.table(database, table)?);
        self.rows(database, &query)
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
            self.table(database, old_name)?,
            self.table(database, new_name)?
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
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve, wait_for};
    use crate::rsa_token::tests::{ENCRYPTED_KEY, FINGERPRINT, PASSPHRASE, verified_claims};

    const HANDLE: &str = "01b2c3d4-0000-0000-0000-000000000001";

    #[test]
    fn a_schema_is_named_with_its_database_and_quoted_only_where_it_has_to_be() {
        for (database, schema, name) in [
            ("SHOP", "PUBLIC", "SHOP.PUBLIC"),
            ("SHOP", "Mixed Case", "SHOP.\"Mixed Case\""),
            ("a.b", "c\"d", "\"a.b\".\"c\"\"d\""),
            ("SHOP", "2024", "SHOP.\"2024\""),
        ] {
            assert_eq!(schema_name(database, schema), name);
            assert_eq!(
                split_schema_name(name),
                (database.to_string(), Some(schema.to_string()))
            );
        }
        assert_eq!(split_schema_name(" shop "), ("SHOP".to_string(), None));
        assert_eq!(
            split_schema_name("shop.public"),
            ("SHOP".to_string(), Some("PUBLIC".to_string()))
        );
        assert_eq!(split_schema_name(""), (String::new(), None));
        for (typed, name) in [("load_wh", "LOAD_WH"), ("\"load.wh\"", "load.wh")] {
            assert_eq!(
                setting_name(&Some(typed.to_string())).as_deref(),
                Some(name)
            );
        }
        assert_eq!(setting_name(&Some(" ".to_string())), None);
    }

    #[test]
    fn an_account_becomes_a_host_and_a_name_for_the_token() {
        for (account, host, name) in [
            (
                "myorg-my_account",
                "myorg-my-account.snowflakecomputing.com",
                "MYORG-MY-ACCOUNT",
            ),
            (
                "xy12345.eu-central-1",
                "xy12345.eu-central-1.snowflakecomputing.com",
                "XY12345",
            ),
            (
                "https://myorg-acc.privatelink.snowflakecomputing.com/",
                "myorg-acc.privatelink.snowflakecomputing.com",
                "MYORG-ACC",
            ),
            (
                "acc-0123.global",
                "acc-0123.global.snowflakecomputing.com",
                "ACC",
            ),
        ] {
            assert_eq!(account_host(account), host);
            assert_eq!(account_in_token(host), name);
        }
        assert_eq!(account_host("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn a_value_is_shown_exactly_as_it_was_stored() {
        for (kind, scale, sent, shown) in [
            (
                "FIXED",
                2,
                "-12345678901234567890.10",
                "-12345678901234567890.10",
            ),
            ("DATE", 0, "17982", "2019-03-27"),
            ("TIME", 3, "82919.123000000", "23:01:59.123"),
            (
                "TIMESTAMP_NTZ",
                9,
                "1611871777.123456789",
                "2021-01-28 22:09:37.123456789",
            ),
            (
                "TIMESTAMP_NTZ",
                0,
                "1611871777.000000000",
                "2021-01-28 22:09:37",
            ),
            // Half a second before 1970.
            ("TIMESTAMP_NTZ", 1, "-0.500000000", "1969-12-31 23:59:59.5"),
            (
                "TIMESTAMP_TZ",
                0,
                "1616173619.000000000 1500",
                "2021-03-19 18:06:59 +01:00",
            ),
            (
                "TIMESTAMP_TZ",
                0,
                "1616173619.000000000 1110",
                "2021-03-19 11:36:59 -05:30",
            ),
            (
                "TIMESTAMP_LTZ",
                3,
                "2021-03-19 10:06:59.120000000 -07:00",
                "2021-03-19 10:06:59.120 -07:00",
            ),
            (
                "TIMESTAMP_LTZ",
                0,
                "2021-03-19 10:06:59.000000000 -07:00",
                "2021-03-19 10:06:59 -07:00",
            ),
            ("VARIANT", 0, "{\"a\":1}", "{\"a\":1}"),
            ("TEXT", 0, "17982", "17982"),
            ("DATE", 0, "03/27/2019", "03/27/2019"),
        ] {
            let column = Column::from_reply(&json!({ "name": "a", "type": kind, "scale": scale }));
            assert_eq!(column.text_of(sent.to_string()), shown, "{kind}({scale})");
        }
    }

    #[test]
    fn a_type_is_named_as_in_ddl() {
        for (description, name, is_nullable) in [
            (
                json!({ "type": "FIXED", "precision": 38, "scale": 2, "nullable": false }),
                "NUMBER(38,2)",
                false,
            ),
            (
                json!({ "type": "TEXT", "length": 50, "nullable": true }),
                "VARCHAR(50)",
                true,
            ),
            (
                json!({ "type": "TIMESTAMP_NTZ", "precision": 0, "scale": 9 }),
                "TIMESTAMP_NTZ(9)",
                true,
            ),
            (json!({ "type": "REAL" }), "FLOAT", true),
            (json!({ "type": "VARIANT" }), "VARIANT", true),
        ] {
            assert_eq!(
                type_name(&description.to_string()),
                (name.to_string(), is_nullable)
            );
        }
    }

    #[test]
    fn a_transaction_is_sent_whole_or_not_at_all() {
        let whole = "BEGIN;\nDELETE FROM t;\nCOMMIT;";
        assert_eq!(
            one_statement(whole).expect("it is whole"),
            ("BEGIN;\nDELETE FROM t;\nCOMMIT", true)
        );
        assert_eq!(
            one_statement("BEGIN LET a := 1; RETURN a; END;").expect("a block"),
            ("BEGIN LET a := 1; RETURN a; END", false)
        );
        for text in ["BEGIN;", "commit", "ROLLBACK;", "use schema a.b"] {
            assert!(one_statement(text).is_err(), "{text}");
        }
    }

    fn finished(row_type: Value, partitions: Value, data: Value) -> Answer {
        Answer::json(
            200,
            json!({
                "code": "090001",
                "statementHandle": HANDLE,
                "resultSetMetaData": { "rowType": row_type, "partitionInfo": partitions },
                "data": data,
            }),
        )
    }

    fn still_running() -> Answer {
        Answer::json(202, json!({ "code": "333334", "statementHandle": HANDLE }))
    }

    fn statement(received: &Received) -> String {
        received.json()["statement"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// What every connection asks first.
    fn version(received: &Received) -> Option<Answer> {
        (statement(received) == "SELECT CURRENT_VERSION()").then(|| {
            finished(
                json!([{ "name": "V", "type": "text" }]),
                json!([{ "rowCount": 1 }]),
                json!([["9.1"]]),
            )
        })
    }

    async fn connected(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (SnowflakeProvider, Log) {
        let (config, log) = serve(DatabaseDriver::Snowflake, move |received| {
            version(received).or_else(|| answer(received))
        })
        .await;
        let config = ConnectionConfig {
            password: "pat-secret".to_string(),
            database: Some("shop.public".to_string()),
            warehouse: Some("load_wh".to_string()),
            role: Some("reader".to_string()),
            ..config
        };
        let provider = SnowflakeProvider::connect(&config)
            .await
            .expect("the provider connects");
        (provider, log)
    }

    #[tokio::test]
    async fn a_result_is_waited_for_and_read_partition_by_partition() {
        let (provider, log) = connected(|received| {
            let row_type = json!([
                { "name": "ID", "type": "fixed", "precision": 38, "scale": 0 },
                { "name": "ON_DAY", "type": "date" },
            ]);
            let path = received.line.clone();
            if path.starts_with("POST ") {
                Some(still_running())
            } else if path.ends_with("?partition=1") {
                Some(Answer::json(200, json!({ "data": [["2", null]] })).gzip())
            } else if path.ends_with("?partition=2") {
                Some(Answer::json(200, json!({ "data": [["3", "1"]] })).gzip())
            } else {
                Some(finished(
                    row_type,
                    json!([{ "rowCount": 1 }, { "rowCount": 1 }, { "rowCount": 1 }]),
                    json!([["1", "0"]]),
                ))
            }
        })
        .await;
        let mut sink = CollectedRows::default();
        let written = provider
            .execute_query_streaming("", "SELECT * FROM T;", &mut sink)
            .await
            .expect("the rows come");
        assert_eq!(written, 3);
        assert_eq!(sink.columns, ["ID", "ON_DAY"]);
        let text = |value: &str| Some(value.to_string());
        assert_eq!(
            sink.rows,
            [
                [text("1"), text("1970-01-01")],
                [text("2"), None],
                [text("3"), text("1970-01-02")],
            ]
        );
        let log = log.lock().expect("the log");
        let sent = &log[1];
        assert!(
            sent.line
                .starts_with("POST /api/v2/statements?async=true&requestId=")
        );
        assert_eq!(sent.header("authorization"), Some("Bearer pat-secret"));
        assert_eq!(
            sent.header("x-snowflake-authorization-token-type"),
            Some(ACCESS_TOKEN)
        );
        let body = sent.json();
        assert_eq!(body["statement"], "SELECT * FROM T");
        assert_eq!(body["database"], "SHOP");
        assert_eq!(body["schema"], "PUBLIC");
        assert_eq!(body["warehouse"], "LOAD_WH");
        assert_eq!(body["role"], "READER");
        assert_eq!(body["parameters"]["multi_statement_count"], "1");
        assert!(provider.lock_handles().is_empty());
    }

    #[tokio::test]
    async fn the_grid_takes_no_partition_it_does_not_show() {
        let (provider, log) = connected(|_| {
            let rows: Vec<Value> = (0..600).map(|row| json!([row.to_string()])).collect();
            Some(finished(
                json!([{ "name": "ID", "type": "fixed" }]),
                json!([{ "rowCount": 600 }, { "rowCount": 600 }]),
                Value::Array(rows),
            ))
        })
        .await;
        let result = provider
            .execute_query("", "SELECT * FROM T")
            .await
            .expect("a result");
        assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
        assert!(lines(&log).iter().all(|line| !line.contains("partition=")));
    }

    #[tokio::test]
    async fn a_statement_sent_again_says_so() {
        let attempts = Mutex::new(0);
        let (provider, log) = connected(move |_| {
            let mut attempts = attempts.lock().expect("a count");
            *attempts += 1;
            Some(if *attempts == 1 {
                Answer::json(503, json!({ "message": "busy" }))
            } else {
                Answer::json(
                    200,
                    json!({
                        "statementHandle": HANDLE,
                        "resultSetMetaData": {
                            "rowType": [{ "name": "number of rows inserted", "type": "fixed" }],
                            "stats": { "numRowsInserted": 3 },
                        },
                        "data": [["3"]],
                    }),
                )
            })
        })
        .await;
        let result = provider
            .execute_query("", "INSERT INTO T SELECT 1")
            .await
            .expect("a result");
        assert_eq!(result.rows_affected, 3);
        let lines = lines(&log);
        let again = format!("{}&retry=true", lines[1]);
        assert_eq!(
            lines[2], again,
            "the same request, marked as a repeated one"
        );
    }

    #[tokio::test]
    async fn an_error_keeps_its_code() {
        let (provider, _) = connected(|_| {
            Some(Answer::json(
                422,
                json!({
                    "code": "000904",
                    "message": "invalid identifier 'AFAF'",
                    "sqlState": "42000",
                    "statementHandle": HANDLE,
                }),
            ))
        })
        .await;
        let error = provider
            .execute_query("", "SELECT afaf")
            .await
            .expect_err("the statement fails");
        assert!(
            format!("{error:#}").ends_with("invalid identifier 'AFAF' (000904, SQLSTATE 42000)"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_running_statement_is_stopped_by_its_handle() {
        let (provider, log) = connected(|received| {
            Some(if received.line.ends_with("/cancel") {
                Answer::json(200, json!({ "code": "000604" }))
            } else {
                still_running()
            })
        })
        .await;
        let provider = std::sync::Arc::new(provider);
        let query = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", "SELECT SYSTEM$WAIT(60)").await }
        });
        wait_for(&log, |received| received.line.starts_with("GET ")).await;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("the statement is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        let error = query
            .await
            .expect("the call ends")
            .expect_err("without a result");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        assert!(lines(&log).contains(&format!("POST /api/v2/statements/{HANDLE}/cancel")));
    }

    #[tokio::test]
    async fn a_write_is_refused_before_it_is_sent() {
        let (provider, log) = connected(|_| Some(still_running())).await;
        for text in [
            "DROP TABLE T",
            "SELECT 1; DROP TABLE T",
            "SHOW TABLES ->> SELECT 1",
            "SELECT * FROM TABLE(GETNEXTVAL(ORDER_IDS))",
        ] {
            let error = provider
                .execute_read_only("", text)
                .await
                .expect_err("a write is refused");
            assert!(read_only::is_refusal(&error), "{text}: {error:#}");
            let error = provider
                .execute_guarded_streaming("", text, &mut CollectedRows::default())
                .await
                .expect_err("a write is refused in an export");
            assert!(read_only::is_refusal(&error), "{text}: {error:#}");
        }
        assert_eq!(lines(&log).len(), 1, "only the first question was sent");
    }

    #[tokio::test]
    async fn the_tree_is_read_with_show_which_needs_no_warehouse() {
        let (provider, log) = connected(|received| {
            let table = |names: &[&str], rows: Value| {
                let columns: Vec<Value> = names
                    .iter()
                    .map(|name| json!({ "name": name, "type": "text" }))
                    .collect();
                finished(Value::Array(columns), json!([{ "rowCount": 1 }]), rows)
            };
            let sql = statement(received);
            Some(if sql.starts_with("SHOW TERSE SCHEMAS") {
                table(
                    &["created_on", "name", "kind", "database_name"],
                    json!([
                        ["1", "INFORMATION_SCHEMA", null, "SHOP"],
                        ["1", "PUBLIC", null, "SHOP"],
                        ["1", "raw data", null, "SHOP"],
                    ]),
                )
            } else if sql.starts_with("SHOW TERSE OBJECTS") {
                table(
                    &["name", "kind"],
                    json!([["ORDERS", "TABLE"], ["PAID", "VIEW"]]),
                )
            } else if sql.starts_with("SHOW COLUMNS") {
                table(
                    &["table_name", "column_name", "data_type", "default"],
                    json!([
                        [
                            "ORDERS",
                            "ID",
                            "{\"type\":\"FIXED\",\"precision\":38,\"scale\":0,\"nullable\":false}",
                            ""
                        ],
                        ["OTHER", "ID", "{\"type\":\"REAL\"}", ""],
                    ]),
                )
            } else if sql.starts_with("SHOW PRIMARY KEYS") {
                table(&["table_name", "column_name"], json!([["ORDERS", "ID"]]))
            } else {
                table(
                    &["DDL"],
                    json!([["create or replace TABLE T (ID NUMBER);"]]),
                )
            })
        })
        .await;
        let databases: Vec<String> = provider
            .list_databases()
            .await
            .expect("the schemas")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert_eq!(databases, ["SHOP.PUBLIC", "SHOP.\"raw data\""]);
        assert_eq!(
            provider.list_views("SHOP.PUBLIC").await.expect("the views"),
            ["PAID"]
        );
        let described = provider
            .describe_database("SHOP.PUBLIC", &["ORDERS".to_string()])
            .await
            .expect("the columns");
        assert_eq!(described.len(), 1);
        let id = &described["ORDERS"][0];
        assert_eq!(id.data_type, "NUMBER(38,0)");
        assert_eq!(id.column_key, None);
        assert_eq!(id.extra, UNENFORCED_KEY);
        assert!(!id.is_nullable && id.default_value.is_none());
        let ddl = provider
            .get_table_ddl("SHOP.\"raw data\"", "it's")
            .await
            .expect("the definition");
        assert_eq!(ddl, "create or replace TABLE T (ID NUMBER);\n");
        let log = log.lock().expect("the log");
        assert_eq!(
            statement(&log[1]),
            "SHOW TERSE SCHEMAS IN DATABASE \"SHOP\""
        );
        assert_eq!(
            statement(log.last().expect("the last question")),
            "SELECT GET_DDL('TABLE', '\"SHOP\".\"raw data\".\"it''s\"', TRUE)"
        );
    }

    #[tokio::test]
    async fn a_key_signs_a_token_for_its_user() {
        let key = tempfile::NamedTempFile::new().expect("a file");
        std::fs::write(key.path(), ENCRYPTED_KEY).expect("the key is written");
        let (config, log) = serve(DatabaseDriver::Snowflake, version).await;
        let config = ConnectionConfig {
            username: "loader".to_string(),
            password: PASSPHRASE.to_string(),
            credentials_path: Some(key.path().to_string_lossy().into_owned()),
            ..config
        };
        SnowflakeProvider::connect(&config)
            .await
            .expect("the provider connects");
        let log = log.lock().expect("the log");
        assert_eq!(
            log[0].header("x-snowflake-authorization-token-type"),
            Some(KEY_PAIR_TOKEN)
        );
        let token = log[0]
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .expect("a token");
        let claims = verified_claims(token);
        assert_eq!(claims["sub"], "127.LOADER");
        assert_eq!(claims["iss"], format!("127.LOADER.{FINGERPRINT}"));
        let lifetime =
            claims["exp"].as_u64().expect("an end") - claims["iat"].as_u64().expect("a beginning");
        assert_eq!(lifetime, TOKEN_LIFETIME.as_secs());
    }

    #[tokio::test]
    async fn a_connection_without_a_secret_or_without_tls_is_refused() {
        let connect =
            async |config: ConnectionConfig| match SnowflakeProvider::connect(&config).await {
                Ok(_) => panic!("the connection is refused"),
                Err(error) => error.to_string(),
            };
        let config = ConnectionConfig {
            driver: DatabaseDriver::Snowflake,
            host: "myorg-acc".to_string(),
            ssl_mode: SslMode::VerifyFull,
            ..ConnectionConfig::default()
        };
        assert!(
            connect(config.clone())
                .await
                .contains("programmatic access token")
        );
        assert!(
            connect(ConnectionConfig {
                ssl_mode: SslMode::Disabled,
                password: "secret".to_string(),
                ..config
            })
            .await
            .contains("over TLS only")
        );
    }

    /// `SNOWFLAKE_TEST_URL` is the account or its host. The user comes from
    /// `SNOWFLAKE_TEST_USER`; the secret from `SNOWFLAKE_TEST_KEY_PATH` with
    /// `SNOWFLAKE_TEST_PASSWORD` as its passphrase, or from the latter alone as an
    /// access token. `SNOWFLAKE_TEST_WAREHOUSE` and `SNOWFLAKE_TEST_DATABASE` are
    /// needed where the user has no defaults.
    #[tokio::test]
    #[ignore]
    async fn a_real_account_answers() {
        let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let config = ConnectionConfig {
            driver: DatabaseDriver::Snowflake,
            host: setting("SNOWFLAKE_TEST_URL").expect("SNOWFLAKE_TEST_URL is set"),
            port: 443,
            ssl_mode: SslMode::VerifyFull,
            username: setting("SNOWFLAKE_TEST_USER").unwrap_or_default(),
            password: setting("SNOWFLAKE_TEST_PASSWORD").unwrap_or_default(),
            credentials_path: setting("SNOWFLAKE_TEST_KEY_PATH"),
            warehouse: setting("SNOWFLAKE_TEST_WAREHOUSE"),
            database: setting("SNOWFLAKE_TEST_DATABASE"),
            ..ConnectionConfig::default()
        };
        let provider = SnowflakeProvider::connect(&config)
            .await
            .expect("the account lets the user in");
        let result = provider
            .execute_read_only(
                "",
                "SELECT 1.50::NUMBER(10,2) AS A, '2019-03-27'::DATE AS B, '23:01:59.123'::TIME(3) AS C, '2021-03-19 18:06:59 +01:00'::TIMESTAMP_TZ(0) AS D, '2021-01-28 22:09:37.123456789'::TIMESTAMP_NTZ AS E, '1969-12-31 23:59:59.5'::TIMESTAMP_NTZ(1) AS F, PARSE_JSON('{\"a\":1}') AS G, NULL AS H",
            )
            .await
            .expect("a result");
        let cells: Vec<Option<&str>> = result.rows[0].iter().map(Option::as_deref).collect();
        assert_eq!(
            cells[..6],
            [
                Some("1.50"),
                Some("2019-03-27"),
                Some("23:01:59.123"),
                Some("2021-03-19 18:06:59 +01:00"),
                Some("2021-01-28 22:09:37.123456789"),
                Some("1969-12-31 23:59:59.5"),
            ]
        );
        assert_eq!(cells[7], None);

        let mut sink = CollectedRows::default();
        let written = provider
            .execute_query_streaming(
                "",
                "SELECT SEQ8(), RANDSTR(200, RANDOM()) FROM TABLE(GENERATOR(ROWCOUNT => 100000))",
                &mut sink,
            )
            .await
            .expect("every partition comes");
        assert_eq!(written, 100_000);

        let databases = provider.list_databases().await.expect("the schemas");
        for database in databases.iter().take(3) {
            let tables = provider
                .list_tables(&database.name)
                .await
                .expect("the tables");
            let names: Vec<String> = tables.into_iter().map(|table| table.name).collect();
            let described = provider
                .describe_database(&database.name, &names)
                .await
                .expect("the columns");
            assert!(described.len() <= names.len());
        }
        let plan = provider
            .execute_query("", "EXPLAIN USING TEXT SELECT 1")
            .await
            .expect("a plan");
        assert!(!plan.rows.is_empty());
    }
}
