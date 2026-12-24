use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::dialect::{TableName, split_backticked_path};
use crate::document_rows::{CollectedRows, cell_text};
use crate::http_api::{base_url, build_client, is_loopback, or_cancelled, read_body};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::schema::{
    ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, ProcedureInfo, ProcedureKind, QueryResult,
    TableInfo, TableKind, UNENFORCED_KEY, add_note,
};
use crate::{DEFAULT_APPLICATION_NAME, MAX_RESULT_ROWS};

const STATEMENTS_PATH: &str = "/api/2.0/sql/statements";
const WAREHOUSES_PATH: &str = "/api/2.0/sql/warehouses";
const TOKEN_PATH: &str = "/oidc/v1/token";
/// A token is asked for anew this long before its end.
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

const FIRST_WAIT: Duration = Duration::from_millis(100);
const LONGEST_WAIT: Duration = Duration::from_secs(2);
const MAX_ATTEMPTS: u32 = 6;
const LONGEST_RETRY_AFTER: Duration = Duration::from_secs(10);

/// How long a statement may wait for its warehouse. A serverless one starts in
/// seconds, a classic one in minutes, and either may have a queue.
const WAREHOUSE_PATIENCE: Duration = Duration::from_secs(15 * 60);
const BETWEEN_WAREHOUSE_LOOKS: Duration = Duration::from_secs(5);

const INFORMATION_SCHEMA: &str = "information_schema";
/// Catalogs from before Unity Catalog, which have no description of themselves.
const LEGACY_CATALOGS: &[&str] = &["hive_metastore", "spark_catalog"];
const CATALOGS_AT_A_TIME: usize = 4;
const MOST_NOTES_KEPT: usize = 32;

const INLINE_LIMIT_HINT: &str = "Databricks answers a query with 25 MiB at most. Ask for fewer rows or columns, or export the result to a file";

/// The entry of the tree for one schema: `main.sales`. A name with a dot in it is
/// quoted, for the two to be told apart again.
pub(crate) fn schema_name(catalog: &str, schema: &str) -> String {
    let part = |name: &str| {
        if name.contains(['.', '`']) {
            DatabaseDriver::Databricks.quote_identifier(name)
        } else {
            name.to_string()
        }
    };
    format!("{}.{}", part(catalog), part(schema))
}

/// The catalog of an entry and its schema. A name typed by hand may be a catalog alone.
fn split_schema_name(name: &str) -> (String, Option<String>) {
    let mut parts = split_backticked_path(name).into_iter();
    (parts.next().unwrap_or_default(), parts.next())
}

/// The id of a warehouse, out of the HTTP path that the workspace shows for it.
fn warehouse_id(setting: &str) -> &str {
    let setting = setting.trim().trim_end_matches('/');
    setting.rsplit('/').next().unwrap_or(setting)
}

fn workspace_host(host: &str) -> &str {
    let host = host.trim();
    let host = host.strip_prefix("https://").unwrap_or(host);
    host.split(['/', '?']).next().unwrap_or(host)
}

enum Credentials {
    Token(String),
    ServicePrincipal {
        client_id: String,
        secret: String,
        current: Mutex<Option<(String, SystemTime)>>,
    },
}

impl Credentials {
    /// A service principal is written as `client id:secret`. Its id is a UUID, which no
    /// token begins with.
    fn from_password(password: &str) -> Result<Self> {
        let password = password.trim();
        if password.is_empty() {
            anyhow::bail!(
                "Databricks needs an access token, or `client id:secret` of a service principal"
            );
        }
        Ok(match password.split_once(':') {
            Some((client_id, secret)) if uuid::Uuid::parse_str(client_id).is_ok() => {
                Self::ServicePrincipal {
                    client_id: client_id.to_string(),
                    secret: secret.to_string(),
                    current: Mutex::new(None),
                }
            }
            _ => Self::Token(password.to_string()),
        })
    }
}

#[derive(Debug)]
struct ServiceError {
    message: String,
    code: String,
    state: String,
}

impl ServiceError {
    /// The service names the fields of an error in two ways: `error_code` in the answer
    /// to a request, and in the status of a statement beside an `sql_state`.
    fn from_reply(status: StatusCode, reply: &Value) -> Self {
        let message = text_field(reply, "message");
        Self {
            message: if message.is_empty() {
                format!("Databricks answered with {status}")
            } else {
                message.to_string()
            },
            code: text_field(reply, "error_code").to_string(),
            state: text_field(reply, "sql_state").to_string(),
        }
    }

    /// The service gives up a statement whose result does not fit in its answers. It
    /// has no code of its own for that.
    fn is_about_the_size(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        [
            "inline",
            "external_links",
            "byte limit",
            "25 mib",
            "26214400",
        ]
        .iter()
        .any(|mark| message.contains(mark))
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)?;
        // Most messages say both already.
        let missing: Vec<String> = [
            (self.code.as_str(), String::new()),
            (self.state.as_str(), "SQLSTATE ".to_string()),
        ]
        .into_iter()
        .filter(|(text, _)| !text.is_empty() && !self.message.contains(*text))
        .map(|(text, label)| format!("{label}{text}"))
        .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            write!(formatter, " ({})", missing.join(", "))
        }
    }
}

impl std::error::Error for ServiceError {}

fn text_field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Numbers of 64 bits come as strings from some versions of the service.
fn number_field(value: &Value, name: &str) -> Option<u64> {
    let number = value.get(name)?;
    number
        .as_u64()
        .or_else(|| number.as_str().and_then(|text| text.parse().ok()))
}

fn column_names(manifest: &Value) -> Vec<String> {
    manifest
        .pointer("/schema/columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|column| text_field(column, "name").to_string())
        .collect()
}

fn take_rows(result: &mut Value) -> Vec<Value> {
    match result.get_mut("data_array").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

fn row_cells(row: Value) -> Vec<Option<String>> {
    match row {
        Value::Array(values) => values.into_iter().map(cell_text).collect(),
        value => vec![cell_text(value)],
    }
}

/// How the service hands a result over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Delivery {
    #[default]
    Inline,
    /// As files in the storage of the workspace, under addresses that are secrets by
    /// themselves. There is no limit worth naming, but the storage may not be reachable
    /// from here.
    Files,
}

/// Where a statement runs, and how.
#[derive(Default)]
struct Surroundings<'a> {
    catalog: Option<String>,
    schema: Option<String>,
    tag: Option<&'a str>,
    limit: Option<u64>,
    delivery: Delivery,
}

#[derive(Debug, Default)]
struct Outcome {
    written: u64,
    changed: Option<u64>,
    /// What the statement waited for, where the wait was a long one.
    waited: Option<String>,
    /// There are more rows than were written.
    was_cut: bool,
}

pub struct DatabricksProvider {
    client: reqwest::Client,
    base_url: String,
    warehouse: String,
    credentials: Credentials,
    /// What the connection's settings name: a catalog, or a schema in one.
    default_database: String,
    /// What the console is running, so that it can be stopped from outside the call
    /// that runs it.
    statements: StatementTracker,
    /// The server's id of each running statement, by the statement's tag.
    running_ids: Mutex<HashMap<String, String>>,
    /// What a statement had to wait for, by the statement.
    notes: Mutex<Vec<(String, String)>>,
}

impl DatabricksProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let host = workspace_host(&config.host);
        if host.is_empty() {
            anyhow::bail!(
                "Databricks needs the host of the workspace, such as adb-1234567890123456.7.azuredatabricks.net"
            );
        }
        if config.ssl_mode == SslMode::Disabled && !is_loopback(host) {
            anyhow::bail!("Databricks is reached over TLS only. Choose another SSL mode");
        }
        let warehouse = warehouse_id(&config.username);
        if warehouse.is_empty() {
            anyhow::bail!(
                "Databricks needs a SQL warehouse to run queries: put in its id or its HTTP path, /sql/1.0/warehouses/..."
            );
        }
        let config = ConnectionConfig {
            host: host.to_string(),
            ..config.clone()
        };
        let provider = Self {
            client: build_client(&config)?,
            base_url: base_url(&config),
            warehouse: warehouse.to_string(),
            credentials: Credentials::from_password(&config.password)?,
            default_database: config.database.clone().unwrap_or_default(),
            statements: StatementTracker::new(),
            running_ids: Mutex::new(HashMap::new()),
            notes: Mutex::new(Vec::new()),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to Databricks")?;
        Ok(provider)
    }

    fn lock_notes(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        self.notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_ids(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.running_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn surroundings(&self, database: &str) -> Surroundings<'static> {
        let (catalog, schema) = split_schema_name(self.database_of(database));
        Surroundings {
            catalog: Some(catalog).filter(|catalog| !catalog.is_empty()),
            schema,
            ..Surroundings::default()
        }
    }

    fn database_of<'a>(&'a self, database: &'a str) -> &'a str {
        if database.trim().is_empty() {
            &self.default_database
        } else {
            database
        }
    }

    async fn token(&self) -> Result<String> {
        let (client_id, secret, current) = match &self.credentials {
            Credentials::Token(token) => return Ok(token.clone()),
            Credentials::ServicePrincipal {
                client_id,
                secret,
                current,
            } => (client_id, secret, current),
        };
        let known = current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some((token, ends_at)) = known
            && SystemTime::now() + TOKEN_MARGIN < ends_at
        {
            return Ok(token);
        }
        let response = self
            .client
            .post(format!("{}{TOKEN_PATH}", self.base_url))
            .basic_auth(client_id, Some(secret))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("grant_type=client_credentials&scope=all-apis")
            .send()
            .await
            .context("Failed to ask Databricks for an access token")?;
        let status = response.status();
        let reply: Value = serde_json::from_slice(&read_body(response).await?).unwrap_or_default();
        let token = text_field(&reply, "access_token").to_string();
        if !status.is_success() || token.is_empty() {
            let reason = [
                text_field(&reply, "error_description"),
                text_field(&reply, "error"),
            ]
            .into_iter()
            .find(|reason| !reason.is_empty())
            .map_or_else(|| status.to_string(), str::to_string);
            anyhow::bail!("Databricks gave the service principal no access token: {reason}");
        }
        let lifetime = Duration::from_secs(number_field(&reply, "expires_in").unwrap_or(0));
        *current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((token.clone(), SystemTime::now() + lifetime));
        Ok(token)
    }

    /// Sends a request until the service itself has answered it. A statement is sent
    /// again only where the service says that it took none: it may have begun to run
    /// before a gateway gave up.
    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self
                .client
                .request(method.clone(), format!("{}{path}", self.base_url))
                .bearer_auth(self.token().await?)
                .header(reqwest::header::USER_AGENT, DEFAULT_APPLICATION_NAME);
            if let Some(body) = body {
                request = request
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.to_string());
            }
            let response = request
                .send()
                .await
                .context("HTTP request to Databricks failed")?;
            let status = response.status();
            let asked_to_wait = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse().ok())
                .map(Duration::from_secs);
            let reply = read_body(response).await?;
            let may_repeat = status == StatusCode::TOO_MANY_REQUESTS
                || (method == Method::GET
                    && matches!(
                        status,
                        StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    ));
            if may_repeat && attempt < MAX_ATTEMPTS {
                let wait = asked_to_wait.unwrap_or(FIRST_WAIT * 2u32.pow(attempt));
                tokio::time::sleep(wait.min(LONGEST_RETRY_AFTER)).await;
                continue;
            }
            let reply: Option<Value> = serde_json::from_slice(&reply).ok();
            if status.is_success() {
                return reply.with_context(|| {
                    format!("Databricks answered with {status} and no JSON. Is this the host of a workspace?")
                });
            }
            let error = ServiceError::from_reply(status, &reply.unwrap_or_default());
            return Err(match status {
                StatusCode::UNAUTHORIZED => {
                    anyhow::Error::new(error).context("Databricks refused the access token")
                }
                _ => error.into(),
            });
        }
    }

    /// The name of the warehouse and what it is doing: `STARTING`, `RUNNING`, `STOPPED`.
    async fn warehouse_state(&self) -> Result<(String, String)> {
        let reply = self
            .call(
                Method::GET,
                &format!("{WAREHOUSES_PATH}/{}", self.warehouse),
                None,
            )
            .await?;
        Ok((
            text_field(&reply, "name").to_string(),
            text_field(&reply, "state").to_string(),
        ))
    }

    /// What a statement that has not begun is waiting for.
    async fn why_it_waits(&self) -> String {
        match self.warehouse_state().await {
            Ok((name, state)) => match state.as_str() {
                "RUNNING" => format!("the warehouse {name} is busy with other queries"),
                "STARTING" | "STOPPED" | "STOPPING" => {
                    format!("the warehouse {name} is starting")
                }
                _ => format!("the warehouse {name} is {}", state.to_lowercase()),
            },
            // To run queries on a warehouse is one right and to look at it another.
            Err(_) => "the warehouse is starting or busy".to_string(),
        }
    }

    async fn cancel(&self, id: &str) -> Result<()> {
        self.call(
            Method::POST,
            &format!("{STATEMENTS_PATH}/{id}/cancel"),
            Some(&json!({})),
        )
        .await?;
        Ok(())
    }

    /// Asked not to wait, the service answers at once with the id of the statement,
    /// without which it could not be stopped.
    fn statement_body(&self, sql: &str, surroundings: &Surroundings<'_>) -> Value {
        let mut body = json!({
            "warehouse_id": self.warehouse,
            "statement": sql,
            "wait_timeout": "0s",
            "format": "JSON_ARRAY",
            "disposition": match surroundings.delivery {
                Delivery::Inline => "INLINE",
                Delivery::Files => "EXTERNAL_LINKS",
            },
        });
        for (name, value) in [
            ("catalog", &surroundings.catalog),
            ("schema", &surroundings.schema),
        ] {
            if let Some(value) = value {
                body[name] = value.as_str().into();
            }
        }
        if let Some(limit) = surroundings.limit {
            body["row_limit"] = limit.into();
        }
        body
    }

    async fn run(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let outcome = self.run_to_the_end(sql, surroundings, running, sink).await;
        if let Some(tag) = surroundings.tag {
            self.lock_ids().remove(tag);
        }
        outcome
    }

    /// Runs a statement and writes its rows as they come, one chunk at a time.
    async fn run_to_the_end(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let was_cancelled = || running.is_some_and(|running| running.was_cancelled());
        let body = self.statement_body(sql, surroundings);
        let mut reply = self
            .call(Method::POST, STATEMENTS_PATH, Some(&body))
            .await?;
        let id = text_field(&reply, "statement_id").to_string();
        if id.is_empty() {
            anyhow::bail!("Databricks did not say which statement it started");
        }
        if let Some(tag) = surroundings.tag {
            self.lock_ids().insert(tag.to_string(), id.clone());
        }
        let sent_at = Instant::now();
        let mut looked_at = sent_at;
        let mut waited = None;
        let mut wait = FIRST_WAIT;
        loop {
            let status = reply.get("status").cloned().unwrap_or_default();
            let state = text_field(&status, "state");
            match state {
                "SUCCEEDED" => break,
                "PENDING" | "RUNNING" => {}
                "CANCELED" if was_cancelled() => return Err(StatementCancelled.into()),
                "CLOSED" => {
                    anyhow::bail!("Databricks no longer has the result of the statement")
                }
                _ => {
                    let reported = status.get("error").cloned().unwrap_or_default();
                    let mut error = ServiceError::from_reply(StatusCode::OK, &reported);
                    if text_field(&reported, "message").is_empty() {
                        error.message = format!("The statement ended as {state}");
                    }
                    if error.state.is_empty() {
                        error.state = text_field(&status, "sql_state").to_string();
                    }
                    return Err(error.into());
                }
            }
            if was_cancelled() {
                // The request to stop may have come before there was an id to stop the
                // statement by.
                if let Err(error) = self.cancel(&id).await {
                    log::warn!("could not stop a Databricks statement: {error:#}");
                }
                return Err(StatementCancelled.into());
            }
            if state == "PENDING" {
                if sent_at.elapsed() >= WAREHOUSE_PATIENCE {
                    let reason = self.why_it_waits().await;
                    if let Err(error) = self.cancel(&id).await {
                        log::warn!("could not stop a Databricks statement: {error:#}");
                    }
                    anyhow::bail!(
                        "The statement did not begin in {} minutes: {reason}. Try again a little later",
                        WAREHOUSE_PATIENCE.as_secs() / 60
                    );
                }
                if looked_at.elapsed() >= BETWEEN_WAREHOUSE_LOOKS {
                    looked_at = Instant::now();
                    let reason = self.why_it_waits().await;
                    log::info!("a Databricks statement is waiting: {reason}");
                    waited = Some(reason);
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT);
            reply = self
                .call(Method::GET, &format!("{STATEMENTS_PATH}/{id}"), None)
                .await?;
        }

        let manifest = reply
            .get_mut("manifest")
            .map(Value::take)
            .unwrap_or_default();
        let columns = column_names(&manifest);
        sink.write_columns(&columns)?;
        let mut outcome = Outcome {
            waited: waited.map(|reason| {
                format!(
                    "The statement took {} seconds to finish, because {reason}",
                    sent_at.elapsed().as_secs()
                )
            }),
            ..Outcome::default()
        };
        let mut result = reply.get_mut("result").map(Value::take).unwrap_or_default();
        loop {
            let (rows, next) = match surroundings.delivery {
                Delivery::Inline => (
                    take_rows(&mut result),
                    number_field(&result, "next_chunk_index"),
                ),
                Delivery::Files => self.rows_of_files(&result).await?,
            };
            for row in rows {
                if surroundings
                    .limit
                    .is_some_and(|limit| outcome.written >= limit)
                {
                    outcome.was_cut = true;
                    return Ok(outcome);
                }
                let cells = row_cells(row);
                if outcome.written == 0
                    && columns
                        .first()
                        .is_some_and(|name| name == "num_affected_rows")
                {
                    outcome.changed = cells
                        .first()
                        .and_then(|cell| cell.as_deref())
                        .and_then(|cell| cell.parse().ok());
                }
                sink.write_row(&cells)?;
                outcome.written += 1;
            }
            let Some(next) = next else {
                break;
            };
            if was_cancelled() {
                return Err(StatementCancelled.into());
            }
            result = self
                .call(
                    Method::GET,
                    &format!("{STATEMENTS_PATH}/{id}/result/chunks/{next}"),
                    None,
                )
                .await
                .with_context(|| format!("Failed to read part {next} of the result"))?;
        }
        outcome.was_cut = manifest.get("truncated").and_then(Value::as_bool) == Some(true)
            || number_field(&manifest, "total_row_count")
                .is_some_and(|total| total > outcome.written);
        if surroundings.limit.is_none() && outcome.was_cut {
            anyhow::bail!(
                "Databricks cut the result: the rows after row {} are missing",
                outcome.written
            );
        }
        Ok(outcome)
    }

    /// The rows of the files that a part of the result names, and the number of the next
    /// part.
    async fn rows_of_files(&self, result: &Value) -> Result<(Vec<Value>, Option<u64>)> {
        let mut rows = Vec::new();
        let mut next = None;
        for link in result
            .get("external_links")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            next = number_field(link, "next_chunk_index");
            // The address carries a permission of its own, and the token is no business
            // of whoever keeps the file.
            let response = self
                .client
                .get(text_field(link, "external_link"))
                .send()
                .await
                .map_err(reqwest::Error::without_url)
                .context("Failed to reach the storage where Databricks left the result")?;
            let status = response.status();
            if !status.is_success() {
                anyhow::bail!(
                    "The storage where Databricks left the result answered with {status}"
                );
            }
            let part: Vec<Value> = serde_json::from_slice(&read_body(response).await?)
                .context("A part of the result is not JSON")?;
            rows.extend(part);
        }
        Ok((rows, next))
    }

    async fn run_for_the_grid(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let statement = one_statement(sql)?;
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let mut collected = CollectedRows::default();
        let surroundings = Surroundings {
            tag: Some(running.tag()),
            limit: Some(MAX_RESULT_ROWS as u64),
            ..self.surroundings(database)
        };
        let outcome = self
            .run(statement, &surroundings, Some(&running), &mut collected)
            .await;
        let outcome = or_cancelled(outcome, &running).map_err(|error| {
            if is_too_large(&error) {
                error.context(INLINE_LIMIT_HINT)
            } else {
                error
            }
        })?;
        let cut = outcome.was_cut.then(|| {
            format!(
                "Databricks has more rows than the {} shown here: ask for the others with LIMIT and OFFSET, or export the result.",
                outcome.written
            )
        });
        let new_notes: Vec<String> = [outcome.waited, cut].into_iter().flatten().collect();
        if !new_notes.is_empty() {
            let mut notes = self.lock_notes();
            notes.extend(new_notes.into_iter().map(|note| (sql.to_string(), note)));
            let surplus = notes.len().saturating_sub(MOST_NOTES_KEPT);
            notes.drain(..surplus);
        }
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected: outcome.changed.unwrap_or(outcome.written),
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    async fn stream(&self, database: &str, sql: &str, sink: &mut dyn RowSink) -> Result<u64> {
        let running = self.statements.start(self.statements.arrive())?;
        let mut surroundings = Surroundings {
            tag: Some(running.tag()),
            ..self.surroundings(database)
        };
        let mut outcome = self.run(sql, &surroundings, Some(&running), sink).await;
        // Nothing has been written yet: the service gives a result up as a whole. Only a
        // read is run once more.
        if outcome.as_ref().is_err_and(is_too_large)
            && read_only::check_statement(sql, Language::Databricks).is_ok()
        {
            surroundings.delivery = Delivery::Files;
            outcome = self.run(sql, &surroundings, Some(&running), sink).await;
        }
        Ok(or_cancelled(outcome, &running)?.written)
    }

    /// The whole result of a query of our own.
    async fn rows(&self, database: &str, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut collected = CollectedRows::default();
        self.run(sql, &self.surroundings(database), None, &mut collected)
            .await?;
        Ok(collected.rows)
    }

    fn schema_of(&self, database: &str) -> Result<(String, String)> {
        let surroundings = self.surroundings(database);
        surroundings
            .catalog
            .zip(surroundings.schema)
            .with_context(|| {
                format!("`{database}` does not name a schema; write it as `catalog.schema`")
            })
    }

    fn quoted_schema(&self, database: &str) -> Result<String> {
        let (catalog, schema) = self.schema_of(database)?;
        let driver = DatabaseDriver::Databricks;
        Ok(format!(
            "{}.{}",
            driver.quote_identifier(&catalog),
            driver.quote_identifier(&schema)
        ))
    }

    fn table(&self, database: &str, table: &str) -> Result<String> {
        let (catalog, schema) = self.schema_of(database)?;
        Ok(DatabaseDriver::Databricks
            .quote_qualified_table(TableName::new(&schema_name(&catalog, &schema), table)))
    }

    /// The catalog's own description of itself, or `None` where it has none.
    fn information_schema(&self, database: &str) -> Result<Option<(String, String)>> {
        let (catalog, schema) = self.schema_of(database)?;
        if LEGACY_CATALOGS.contains(&catalog.as_str()) {
            return Ok(None);
        }
        let driver = DatabaseDriver::Databricks;
        Ok(Some((
            format!("{}.{INFORMATION_SCHEMA}", driver.quote_identifier(&catalog)),
            driver.quote_string(&schema),
        )))
    }

    /// The columns of one table, or of all in the schema, each with its table's name.
    async fn columns(
        &self,
        database: &str,
        table: Option<&str>,
    ) -> Result<Vec<(String, ColumnInfo)>> {
        let Some((catalog, schema)) = self.information_schema(database)? else {
            let table = table.context("The tables of this catalog are described one by one")?;
            let rows = self
                .rows(
                    database,
                    &format!("DESCRIBE TABLE {}", self.table(database, table)?),
                )
                .await?;
            return Ok(described_columns(&rows)
                .into_iter()
                .map(|column| (table.to_string(), column))
                .collect());
        };
        let only = |alias: &str| {
            table.map_or_else(String::new, |table| {
                format!(
                    " AND {alias}.table_name = {}",
                    DatabaseDriver::Databricks.quote_string(table)
                )
            })
        };
        let columns = format!(
            "SELECT c.table_name, c.column_name, c.full_data_type, c.is_nullable, c.column_default, c.comment FROM {catalog}.columns AS c WHERE c.table_schema = {schema}{} ORDER BY c.table_name, c.ordinal_position",
            only("c")
        );
        let keys = format!(
            "SELECT k.table_name, k.column_name FROM {catalog}.key_column_usage AS k JOIN {catalog}.table_constraints AS t ON t.constraint_catalog = k.constraint_catalog AND t.constraint_schema = k.constraint_schema AND t.constraint_name = k.constraint_name WHERE t.constraint_type = 'PRIMARY KEY' AND k.table_schema = {schema}{}",
            only("k")
        );
        let (columns, keys) =
            futures::join!(self.rows(database, &columns), self.rows(database, &keys));
        let columns = columns?;
        // A key is worth less than the columns: some catalogs from outside have no list
        // of them.
        let keys = keys.unwrap_or_else(|error| {
            log::warn!("Databricks did not list the primary keys of {database}: {error:#}");
            Vec::new()
        });
        let keys: HashSet<(&str, &str)> = keys
            .iter()
            .filter_map(|key| cell(key, 0).zip(cell(key, 1)))
            .collect();
        Ok(columns
            .iter()
            .filter_map(|row| {
                let (table, name) = cell(row, 0).zip(cell(row, 1))?;
                let mut extra = cell(row, 5).unwrap_or_default().to_string();
                if keys.contains(&(table, name)) {
                    add_note(&mut extra, UNENFORCED_KEY);
                }
                Some((
                    table.to_string(),
                    ColumnInfo {
                        name: name.to_string(),
                        data_type: cell(row, 2).unwrap_or_default().to_string(),
                        is_nullable: cell(row, 3) != Some("NO"),
                        column_key: None,
                        default_value: cell(row, 4).map(str::to_string),
                        extra,
                    },
                ))
            })
            .collect())
    }

    /// The names of the views in a schema of a catalog from before Unity Catalog.
    async fn legacy_views(&self, database: &str) -> Result<HashSet<String>> {
        let query = format!("SHOW VIEWS IN {}", self.quoted_schema(database)?);
        Ok(self
            .rows(database, &query)
            .await?
            .iter()
            .filter_map(|row| cell(row, 1))
            .map(str::to_string)
            .collect())
    }

    /// The words that `DROP` and `ALTER` call this kind of table by.
    async fn kind_of(&self, database: &str, table: &str) -> Result<&'static str> {
        let Some((catalog, schema)) = self.information_schema(database)? else {
            let views = self.legacy_views(database).await?;
            return Ok(if views.contains(table) {
                "VIEW"
            } else {
                "TABLE"
            });
        };
        let query = format!(
            "SELECT t.table_type FROM {catalog}.tables AS t WHERE t.table_schema = {schema} AND t.table_name = {}",
            DatabaseDriver::Databricks.quote_string(table)
        );
        let rows = self.rows(database, &query).await?;
        Ok(match rows.first().and_then(|row| cell(row, 0)) {
            Some("VIEW") => "VIEW",
            Some("MATERIALIZED_VIEW") => "MATERIALIZED VIEW",
            _ => "TABLE",
        })
    }

    async fn schemas_of(&self, catalog: &str) -> Result<Vec<String>> {
        let query = format!(
            "SHOW SCHEMAS IN {}",
            DatabaseDriver::Databricks.quote_identifier(catalog)
        );
        // Where the query runs is left out: the catalog that the connection names may
        // be another.
        let mut collected = CollectedRows::default();
        self.run(&query, &Surroundings::default(), None, &mut collected)
            .await?;
        Ok(collected
            .rows
            .iter()
            .filter_map(|row| cell(row, 0))
            .filter(|schema| *schema != INFORMATION_SCHEMA)
            .map(str::to_string)
            .collect())
    }
}

fn is_too_large(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<ServiceError>())
        .any(ServiceError::is_about_the_size)
}

/// The foreign keys from and to the tables of a schema, with a line for every column.
fn keys_between_tables_query(catalog: &str, schema: &str) -> String {
    format!(
        "SELECT k.constraint_name, k.table_catalog, k.table_schema, k.table_name, k.column_name, u.table_catalog, u.table_schema, u.table_name, u.column_name FROM {catalog}.referential_constraints AS r JOIN {catalog}.key_column_usage AS k ON k.constraint_catalog = r.constraint_catalog AND k.constraint_schema = r.constraint_schema AND k.constraint_name = r.constraint_name JOIN {catalog}.key_column_usage AS u ON u.constraint_catalog = r.unique_constraint_catalog AND u.constraint_schema = r.unique_constraint_schema AND u.constraint_name = r.unique_constraint_name AND u.ordinal_position = k.position_in_unique_constraint WHERE k.table_schema = {schema} OR u.table_schema = {schema} ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
    )
}

fn cell(row: &[Option<String>], position: usize) -> Option<&str> {
    row.get(position)?.as_deref()
}

/// The answer of `DESCRIBE TABLE`: the columns, and after them, under a line that begins
/// with `#`, how the table is partitioned.
fn described_columns(rows: &[Vec<Option<String>>]) -> Vec<ColumnInfo> {
    rows.iter()
        .map_while(|row| {
            let name = cell(row, 0).filter(|name| !name.is_empty() && !name.starts_with('#'))?;
            Some(ColumnInfo {
                name: name.to_string(),
                data_type: cell(row, 1).unwrap_or_default().to_string(),
                is_nullable: true,
                column_key: None,
                default_value: None,
                extra: cell(row, 2).unwrap_or_default().to_string(),
            })
        })
        .collect()
}

/// The statement as the service takes it: one, and with no `;` after it. Every request is
/// a session of its own, so what would only change one is refused here with a better
/// reason than the server's.
fn one_statement(sql: &str) -> Result<&str> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let mut words = sql
        .split_whitespace()
        .map(|word| word.trim_end_matches(';').to_ascii_uppercase());
    let first = words.next().unwrap_or_default();
    let second = words.next().unwrap_or_default();
    match (first.as_str(), second.as_str()) {
        ("BEGIN" | "START", "TRANSACTION") | ("COMMIT" | "ROLLBACK", _) => anyhow::bail!(
            "Databricks keeps no transaction open between requests. Send it whole: BEGIN ATOMIC ...; ...; END"
        ),
        ("USE", _) => anyhow::bail!(
            "`USE` has no effect here: every query is sent with the schema chosen for the console. Choose another one there, or write the table as catalog.schema.table"
        ),
        _ => Ok(sql),
    }
}

#[async_trait]
impl DbProvider for DatabricksProvider {
    /// Looks at the warehouse without waking it, which would cost. Whoever may only run
    /// queries on it is not allowed to look, and runs one.
    async fn ping(&self) -> Result<()> {
        match self.warehouse_state().await {
            Ok((name, state)) if state.starts_with("DELET") => {
                anyhow::bail!("The warehouse {name} is deleted")
            }
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .chain()
                    .filter_map(|cause| cause.downcast_ref::<ServiceError>())
                    .any(|error| error.code == "PERMISSION_DENIED") =>
            {
                self.rows("", "SELECT 1").await?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Every schema of every catalog, or of the one the connection names. A catalog whose
    /// own source is down is left out rather than hiding the rest.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let (catalog, _) = split_schema_name(&self.default_database);
        let catalogs: Vec<String> = if catalog.is_empty() {
            self.rows("", "SHOW CATALOGS")
                .await
                .context("Failed to list the catalogs")?
                .iter()
                .filter_map(|row| cell(row, 0))
                .filter(|catalog| !catalog.starts_with("__"))
                .map(str::to_string)
                .collect()
        } else {
            vec![catalog]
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
        let info = |name: &str, is_a_view: bool| TableInfo {
            name: name.to_string(),
            kind: if is_a_view {
                TableKind::View
            } else {
                TableKind::Table
            },
        };
        let Some((catalog, schema)) = self.information_schema(database)? else {
            let query = format!("SHOW TABLES IN {}", self.quoted_schema(database)?);
            let (tables, views) =
                futures::join!(self.rows(database, &query), self.legacy_views(database));
            let tables = tables.context("Failed to list the tables")?;
            let views = views.context("Failed to list the views")?;
            return Ok(tables
                .iter()
                .filter(|row| cell(row, 2) != Some("true"))
                .filter_map(|row| cell(row, 1))
                .map(|name| info(name, views.contains(name)))
                .collect());
        };
        let query = format!(
            "SELECT t.table_name, t.table_type FROM {catalog}.tables AS t WHERE t.table_schema = {schema} ORDER BY t.table_name"
        );
        Ok(self
            .rows(database, &query)
            .await
            .context("Failed to list the tables")?
            .iter()
            .filter_map(|row| {
                Some(info(
                    cell(row, 0)?,
                    cell(row, 1).is_some_and(|kind| kind.ends_with("VIEW")),
                ))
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
        Ok(self
            .columns(database, Some(table))
            .await
            .with_context(|| format!("Failed to describe {table}"))?
            .into_iter()
            .map(|(_, column)| column)
            .collect())
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let mut described: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        if self.information_schema(database)?.is_none() {
            for table in tables {
                let columns = self.describe_table(database, table).await?;
                described.insert(table.clone(), columns);
            }
            return Ok(described);
        }
        let wanted: HashSet<&str> = tables.iter().map(String::as_str).collect();
        for (table, column) in self
            .columns(database, None)
            .await
            .context("Failed to describe the tables")?
        {
            if wanted.contains(table.as_str()) {
                described.entry(table).or_default().push(column);
            }
        }
        Ok(described)
    }

    /// Only a catalog with a description of itself has keys at all.
    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        let Some((catalog, schema)) = self.information_schema(database)? else {
            return Ok(Vec::new());
        };
        let query = format!(
            "SELECT k.constraint_name, k.column_name, u.table_name, u.column_name FROM {catalog}.referential_constraints AS r JOIN {catalog}.key_column_usage AS k ON k.constraint_catalog = r.constraint_catalog AND k.constraint_schema = r.constraint_schema AND k.constraint_name = r.constraint_name JOIN {catalog}.key_column_usage AS u ON u.constraint_catalog = r.unique_constraint_catalog AND u.constraint_schema = r.unique_constraint_schema AND u.constraint_name = r.unique_constraint_name AND u.ordinal_position = k.position_in_unique_constraint WHERE k.table_schema = {schema} AND k.table_name = {} ORDER BY k.constraint_name, k.ordinal_position",
            DatabaseDriver::Databricks.quote_string(table)
        );
        Ok(self
            .rows(database, &query)
            .await
            .context("Failed to list the foreign keys")?
            .iter()
            .filter_map(|row| {
                Some(FkInfo {
                    name: cell(row, 0)?.to_string(),
                    from_column: cell(row, 1)?.to_string(),
                    to_table: cell(row, 2)?.to_string(),
                    to_column: cell(row, 3)?.to_string(),
                })
            })
            .collect())
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let Some((catalog, schema)) = self.information_schema(database)? else {
            return Ok(Vec::new());
        };
        let own = self.schema_of(database)?;
        // The entry that was asked about keeps the name it was asked by.
        let entry = |catalog: &str, schema: &str| {
            if (catalog, schema) == (own.0.as_str(), own.1.as_str()) {
                database.to_string()
            } else {
                schema_name(catalog, schema)
            }
        };
        let rows = self
            .rows(database, &keys_between_tables_query(&catalog, &schema))
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(ForeignKey::from_lines(rows.iter().filter_map(|row| {
            Some(ForeignKey {
                name: cell(row, 0)?.to_string(),
                from_database: entry(cell(row, 1)?, cell(row, 2)?),
                from_table: cell(row, 3)?.to_string(),
                to_database: entry(cell(row, 5)?, cell(row, 6)?),
                to_table: cell(row, 7)?.to_string(),
                columns: vec![(cell(row, 4)?.to_string(), cell(row, 8)?.to_string())],
            })
        })))
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let Some((catalog, schema)) = self.information_schema(database)? else {
            return Ok(Vec::new());
        };
        let query = format!(
            "SELECT r.routine_name, r.routine_type, r.routine_definition FROM {catalog}.routines AS r WHERE r.routine_schema = {schema} ORDER BY r.routine_name"
        );
        Ok(self
            .rows(database, &query)
            .await
            .context("Failed to list the functions")?
            .iter()
            .filter_map(|row| {
                Some(ProcedureInfo {
                    name: cell(row, 0)?.to_string(),
                    kind: if cell(row, 1) == Some("PROCEDURE") {
                        ProcedureKind::Procedure
                    } else {
                        ProcedureKind::Function
                    },
                    definition: cell(row, 2).map(str::to_string),
                })
            })
            .collect())
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(database, sql)
            .await
            .context("Query execution failed")
    }

    /// The check of the text is what keeps a write out. The service has no read-only
    /// mode; all that it enforces itself is what the token's owner is not granted.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::Databricks)?;
        self.run_for_the_grid(database, query).await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        read_only::check_console_statement(sql, Language::Databricks)?;
        self.run_for_the_grid(database, sql)
            .await
            .context("Query execution failed")
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_console_statement(sql, Language::Databricks)?;
        self.stream(database, one_statement(sql)?, sink).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream(database, one_statement(sql)?, sink).await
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

    /// There is no session on the server, so both kinds of request do the same.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            let id = self.lock_ids().get(&running.tag).cloned();
            if let Some(id) = id {
                tokio::time::timeout(CONTROL_TIMEOUT, self.cancel(&id))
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
        let rows = self
            .rows(
                database,
                &format!("SHOW CREATE TABLE {}", self.table(database, table)?),
            )
            .await
            .with_context(|| format!("Failed to read the definition of {table}"))?;
        let ddl = rows
            .first()
            .and_then(|row| cell(row, 0))
            .context("Databricks gave no definition")?;
        Ok(format!("{};\n", ddl.trim_end().trim_end_matches(';')))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        Ok(format!(
            "CREATE SCHEMA {};\n",
            self.quoted_schema(database)?
        ))
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let query = format!("TRUNCATE TABLE {}", self.table(database, table)?);
        self.rows(database, &query)
            .await
            .with_context(|| format!("Failed to truncate {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let kind = self.kind_of(database, table).await?;
        let query = format!("DROP {kind} {}", self.table(database, table)?);
        self.rows(database, &query)
            .await
            .with_context(|| format!("Failed to drop {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let kind = self.kind_of(database, old_name).await?;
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

    #[test]
    fn keys_are_read_for_a_whole_schema_with_their_columns_in_pairs() {
        let query = keys_between_tables_query("`main`.information_schema", "'sales'");
        for part in [
            "FROM `main`.information_schema.referential_constraints AS r",
            "u.ordinal_position = k.position_in_unique_constraint",
            "WHERE k.table_schema = 'sales' OR u.table_schema = 'sales'",
        ] {
            assert!(query.contains(part), "{part} is not in {query}");
        }
    }

    const ID: &str = "01eef1da-5b89-1df5-9e7f-7f2b6d0a0001";
    const CLIENT_ID: &str = "2f3a7c1e-0000-4000-8000-000000000001";

    #[test]
    fn a_schema_is_named_with_its_catalog() {
        for (catalog, schema, name) in [
            ("main", "sales", "main.sales"),
            ("my.lake", "a`b", "`my.lake`.`a``b`"),
        ] {
            assert_eq!(schema_name(catalog, schema), name);
            assert_eq!(
                split_schema_name(name),
                (catalog.to_string(), Some(schema.to_string()))
            );
        }
        assert_eq!(split_schema_name("main"), ("main".to_string(), None));
        assert_eq!(split_schema_name(""), (String::new(), None));
    }

    #[test]
    fn a_warehouse_and_a_host_are_taken_as_the_workspace_shows_them() {
        for setting in [
            "abc123",
            " /sql/1.0/warehouses/abc123 ",
            "/sql/1.0/warehouses/abc123/",
        ] {
            assert_eq!(warehouse_id(setting), "abc123");
        }
        for host in [
            "dbc-1.cloud.databricks.com",
            "https://dbc-1.cloud.databricks.com/?o=12",
        ] {
            assert_eq!(workspace_host(host), "dbc-1.cloud.databricks.com");
        }
    }

    #[test]
    fn a_service_principal_is_told_from_a_token() {
        let principal = format!("{CLIENT_ID}:the:secret");
        assert!(matches!(
            Credentials::from_password(&principal).expect("it is read"),
            Credentials::ServicePrincipal { secret, .. } if secret == "the:secret"
        ));
        assert!(matches!(
            Credentials::from_password(" token:x ").expect("it is read"),
            Credentials::Token(token) if token == "token:x"
        ));
        assert!(Credentials::from_password("  ").is_err());
    }

    #[test]
    fn what_would_only_change_a_session_is_refused_with_a_reason() {
        for sql in ["USE main.sales", "BEGIN TRANSACTION", "COMMIT;", "rollback"] {
            assert!(one_statement(sql).is_err(), "{sql}");
        }
        let block = "BEGIN ATOMIC\nDELETE FROM t WHERE a = 1;\nEND";
        assert_eq!(
            one_statement(&format!("{block};")).expect("it is sent"),
            block
        );
        assert_eq!(
            one_statement(" SELECT 1 ; ").expect("it is sent"),
            "SELECT 1"
        );
    }

    #[test]
    fn an_error_names_its_code_once() {
        let error = |message: &str| {
            ServiceError {
                message: message.to_string(),
                code: "BAD_REQUEST".to_string(),
                state: "42P01".to_string(),
            }
            .to_string()
        };
        assert_eq!(error("no table"), "no table (BAD_REQUEST, SQLSTATE 42P01)");
        assert_eq!(
            error("no table. SQLSTATE: 42P01"),
            "no table. SQLSTATE: 42P01 (BAD_REQUEST)"
        );
    }

    #[test]
    fn a_description_ends_where_the_partitions_begin() {
        let row = |cells: [&str; 3]| cells.map(|cell| Some(cell.to_string())).to_vec();
        let columns = described_columns(&[
            row(["id", "bigint", "the key"]),
            row(["day", "date", ""]),
            row(["# Partition Information", "", ""]),
            row(["# col_name", "data_type", "comment"]),
            row(["day", "date", ""]),
        ]);
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, ["id", "day"]);
        assert_eq!(columns[0].extra, "the key");
    }

    fn running(state: &str) -> Value {
        json!({ "statement_id": ID, "status": { "state": state } })
    }

    fn finished(columns: &[(&str, &str)], rows: Value) -> Value {
        let columns: Vec<Value> = columns
            .iter()
            .enumerate()
            .map(|(position, (name, kind))| {
                json!({ "name": name, "position": position, "type_name": kind, "type_text": kind })
            })
            .collect();
        let count = rows.as_array().map_or(0, Vec::len);
        json!({
            "statement_id": ID,
            "status": { "state": "SUCCEEDED" },
            "manifest": {
                "format": "JSON_ARRAY",
                "schema": { "column_count": columns.len(), "columns": columns },
                "total_chunk_count": 1,
                "total_row_count": count,
                "truncated": false
            },
            "result": { "chunk_index": 0, "row_offset": 0, "row_count": count, "data_array": rows }
        })
    }

    fn is_a_look_at_the_warehouse(received: &Received) -> bool {
        received.line == "GET /api/2.0/sql/warehouses/abc123"
    }

    async fn provider(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (DatabricksProvider, Log) {
        let (config, log) = serve(DatabaseDriver::Databricks, move |received| {
            if is_a_look_at_the_warehouse(received) {
                return Some(Answer::json(
                    200,
                    json!({ "id": "abc123", "name": "Small", "state": "STOPPED" }),
                ));
            }
            answer(received)
        })
        .await;
        let provider = DatabricksProvider::connect(&ConnectionConfig {
            username: "/sql/1.0/warehouses/abc123".to_string(),
            password: "dapi-test".to_string(),
            database: Some("main.sales".to_string()),
            ..config
        })
        .await
        .expect("it connects");
        (provider, log)
    }

    #[tokio::test]
    async fn connecting_does_not_wake_the_warehouse() {
        let (_provider, log) = provider(|_| Some(Answer::json(500, json!({})))).await;
        assert_eq!(lines(&log), ["GET /api/2.0/sql/warehouses/abc123"]);
        assert_eq!(
            log.lock().expect("the log")[0].header("authorization"),
            Some("Bearer dapi-test")
        );
    }

    #[tokio::test]
    async fn a_refused_token_is_told_as_one() {
        let (config, _log) = serve(DatabaseDriver::Databricks, |_| {
            Some(Answer::json(
                401,
                json!({ "error_code": "UNAUTHENTICATED", "message": "Invalid access token." }),
            ))
        })
        .await;
        let error = DatabricksProvider::connect(&ConnectionConfig {
            username: "abc123".to_string(),
            password: "wrong".to_string(),
            ..config
        })
        .await
        .err()
        .expect("it is refused");
        let error = format!("{error:#}");
        assert!(error.contains("refused the access token"), "{error}");
        assert!(error.contains("Invalid access token."), "{error}");
    }

    #[tokio::test]
    async fn a_statement_waits_for_its_warehouse_and_is_read_to_the_end() {
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let (provider, log) = provider(move |received| {
            Some(match received.line.as_str() {
                "POST /api/2.0/sql/statements" => Answer::json(200, running("PENDING")),
                line if line.ends_with("/result/chunks/1") => Answer::json(
                    200,
                    json!({ "chunk_index": 1, "row_offset": 2, "row_count": 1,
                            "data_array": [["3", "2024-02-29", "{\"a\":1}"]] }),
                ),
                _ => match looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Answer::json(200, running("PENDING")),
                    1 => Answer::json(200, running("RUNNING")),
                    _ => {
                        let mut reply = finished(
                            &[("id", "LONG"), ("day", "DATE"), ("extra", "STRUCT")],
                            json!([["1", "2024-01-01", null], ["2", null, "{}"]]),
                        );
                        reply["manifest"]["total_row_count"] = json!(3);
                        reply["result"]["next_chunk_index"] = json!(1);
                        Answer::json(200, reply)
                    }
                },
            })
        })
        .await;
        let result = provider
            .execute_query("", "SELECT * FROM orders;")
            .await
            .expect("it runs");
        assert_eq!(result.columns, ["id", "day", "extra"]);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0][2], None);
        assert_eq!(result.rows[2][2].as_deref(), Some("{\"a\":1}"));
        let sent = log.lock().expect("the log")[1].json();
        assert_eq!(sent["statement"], "SELECT * FROM orders");
        assert_eq!(sent["warehouse_id"], "abc123");
        assert_eq!(sent["catalog"], "main");
        assert_eq!(sent["schema"], "sales");
        assert_eq!(sent["wait_timeout"], "0s");
        assert_eq!(sent["row_limit"], 500);
    }

    #[tokio::test]
    async fn a_failed_statement_says_why() {
        let (provider, _log) = provider(|_| {
            Some(Answer::json(
                200,
                json!({ "statement_id": ID, "status": {
                    "state": "FAILED",
                    "sql_state": "42P01",
                    "error": { "error_code": "BAD_REQUEST",
                               "message": "[TABLE_OR_VIEW_NOT_FOUND] The table `t` cannot be found." } } }),
            ))
        })
        .await;
        let error = provider
            .execute_query("", "SELECT * FROM t")
            .await
            .expect_err("it fails");
        let error = format!("{error:#}");
        assert!(error.contains("TABLE_OR_VIEW_NOT_FOUND"), "{error}");
        assert!(error.contains("SQLSTATE 42P01"), "{error}");
    }

    #[tokio::test]
    async fn the_changed_rows_are_counted_and_not_the_row_that_counts_them() {
        let (provider, _log) = provider(|_| {
            Some(Answer::json(
                200,
                finished(
                    &[("num_affected_rows", "LONG"), ("num_inserted_rows", "LONG")],
                    json!([["42", "42"]]),
                ),
            ))
        })
        .await;
        let result = provider
            .execute_query("", "INSERT INTO t SELECT * FROM s")
            .await
            .expect("it runs");
        assert_eq!(result.rows_affected, 42);
    }

    #[tokio::test]
    async fn an_export_too_large_for_an_answer_is_read_from_files_without_the_token() {
        let (provider, log) = provider(|received| {
            let address = received.address();
            let sent = received.json();
            Some(match received.line.as_str() {
                "POST /api/2.0/sql/statements" if sent["disposition"] == "INLINE" => Answer::json(
                    200,
                    json!({ "statement_id": ID, "status": { "state": "FAILED", "error": {
                        "error_code": "BAD_REQUEST",
                        "message": "Inline byte limit exceeded. Statements executed with disposition=INLINE can have a result size of at most 26214400 bytes." } } }),
                ),
                "POST /api/2.0/sql/statements" => {
                    let mut reply = finished(&[("id", "LONG")], json!([]));
                    reply["manifest"]["total_row_count"] = json!(3);
                    reply["result"] = json!({ "external_links": [
                        { "chunk_index": 0, "external_link": format!("{address}/file/0?sig=a"), "next_chunk_index": 1 } ] });
                    Answer::json(200, reply)
                }
                "GET /file/0?sig=a" => Answer::json(200, json!([["1"], ["2"]])),
                "GET /file/1?sig=b" => Answer::json(200, json!([["3"]])),
                _ => Answer::json(
                    200,
                    json!({ "external_links": [
                        { "chunk_index": 1, "external_link": format!("{address}/file/1?sig=b") } ] }),
                ),
            })
        })
        .await;
        let mut collected = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "SELECT id FROM big", &mut collected)
            .await
            .expect("it is exported");
        assert_eq!(count, 3);
        assert_eq!(collected.rows.len(), 3);
        let log = log.lock().expect("the log");
        for received in log
            .iter()
            .filter(|received| received.line.contains("/file/"))
        {
            assert_eq!(received.header("authorization"), None);
        }
    }

    #[tokio::test]
    async fn a_cut_result_in_the_grid_says_so() {
        let (provider, _log) = provider(|received| {
            let mut reply = finished(&[("id", "LONG")], json!([["1"], ["2"]]));
            reply["manifest"]["truncated"] = json!(received.body.contains("everything"));
            Some(Answer::json(200, reply))
        })
        .await;
        for (sql, count) in [("SELECT 1", 0), ("SELECT * FROM everything", 1)] {
            let result = provider.execute_query("", sql).await.expect("it runs");
            assert_eq!(result.rows.len(), 2);
            let notes = provider.take_notes(sql);
            assert_eq!(notes.len(), count, "{notes:?}");
            assert!(
                notes
                    .iter()
                    .all(|note| note.contains("more rows than the 2"))
            );
        }
    }

    #[tokio::test]
    async fn a_key_that_nothing_checks_is_told_about_and_finds_no_row() {
        let (provider, _log) = provider(|received| {
            let is_about_keys = received.body.contains("key_column_usage");
            let rows = if is_about_keys {
                json!([["orders", "id"]])
            } else {
                json!([
                    ["orders", "id", "bigint", "NO", null, "the number"],
                    ["orders", "note", "string", "YES", null, null]
                ])
            };
            Some(Answer::json(200, finished(&[("a", "STRING")], rows)))
        })
        .await;
        let columns = provider
            .describe_table("main.sales", "orders")
            .await
            .expect("it is described");
        assert!(columns.iter().all(|column| column.column_key.is_none()));
        assert_eq!(columns[0].extra, "the number, primary key, not enforced");
        assert_eq!(columns[1].extra, "");
    }

    #[tokio::test]
    async fn a_cut_export_is_an_error() {
        let (provider, _log) = provider(|_| {
            let mut reply = finished(&[("id", "LONG")], json!([["1"]]));
            reply["manifest"]["total_row_count"] = json!(9);
            Some(Answer::json(200, reply))
        })
        .await;
        let error = provider
            .execute_query_streaming("", "SELECT id FROM t", &mut CollectedRows::default())
            .await
            .expect_err("rows are missing");
        assert!(error.to_string().contains("after row 1"), "{error}");
    }

    #[tokio::test]
    async fn a_running_statement_is_stopped_from_outside() {
        let (provider, log) = provider(|received| {
            Some(if received.line.ends_with("/cancel") {
                Answer::json(200, json!({}))
            } else {
                Answer::json(200, running("RUNNING"))
            })
        })
        .await;
        let provider = std::sync::Arc::new(provider);
        let statement = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", "SELECT 1").await }
        });
        wait_for(&log, |received| {
            received.line == format!("GET {STATEMENTS_PATH}/{ID}")
        })
        .await;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("it is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        let error = statement
            .await
            .expect("the task ends")
            .expect_err("it was stopped");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        assert!(lines(&log).contains(&format!("POST {STATEMENTS_PATH}/{ID}/cancel")));
    }

    #[tokio::test]
    async fn a_statement_is_not_sent_twice_when_a_gateway_gives_up() {
        let (provider, log) =
            provider(|_| Some(Answer::json(503, json!({ "message": "busy" })))).await;
        provider
            .execute_query("", "INSERT INTO t VALUES (1)")
            .await
            .expect_err("it fails");
        let sent = lines(&log)
            .iter()
            .filter(|line| line.starts_with("POST"))
            .count();
        assert_eq!(sent, 1);
    }

    #[tokio::test]
    async fn a_service_principal_gets_one_token_for_many_requests() {
        let (config, log) = serve(DatabaseDriver::Databricks, |received| {
            Some(if received.line == format!("POST {TOKEN_PATH}") {
                Answer::json(
                    200,
                    json!({ "access_token": "short-lived", "token_type": "Bearer", "expires_in": 3600 }),
                )
            } else {
                Answer::json(200, json!({ "name": "Small", "state": "RUNNING" }))
            })
        })
        .await;
        let provider = DatabricksProvider::connect(&ConnectionConfig {
            username: "abc123".to_string(),
            password: format!("{CLIENT_ID}:secret"),
            ..config
        })
        .await
        .expect("it connects");
        provider.ping().await.expect("it answers");
        let log = log.lock().expect("the log");
        assert_eq!(log.len(), 3);
        assert_eq!(log[0].body, "grant_type=client_credentials&scope=all-apis");
        assert!(
            log[0]
                .header("authorization")
                .is_some_and(|header| header.starts_with("Basic "))
        );
        assert_eq!(log[2].header("authorization"), Some("Bearer short-lived"));
    }

    #[tokio::test]
    async fn a_read_only_connection_sends_no_write() {
        let (provider, log) = provider(|_| Some(Answer::json(200, finished(&[], json!([]))))).await;
        for sql in [
            "DELETE FROM t",
            "WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a",
            "SELECT 1; DROP TABLE t",
        ] {
            provider
                .execute_guarded("", sql)
                .await
                .expect_err("it is refused");
        }
        assert_eq!(lines(&log).len(), 1, "only the look at the warehouse");
        provider
            .execute_guarded("", "-- a note\nSELECT 1")
            .await
            .expect("it runs");
    }

    #[tokio::test]
    async fn an_old_catalog_is_read_without_an_information_schema() {
        let (provider, log) = provider(|received| {
            let sql = received.json()["statement"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let columns = &[("a", "STRING"), ("b", "STRING"), ("c", "STRING")];
            let rows = if sql.starts_with("SHOW TABLES") {
                json!([
                    ["old", "orders", "false"],
                    ["old", "recent", "false"],
                    ["", "tmp", "true"]
                ])
            } else if sql.starts_with("SHOW VIEWS") {
                json!([["old", "recent", "false"]])
            } else {
                json!([["id", "bigint", null], ["", "", ""]])
            };
            Some(Answer::json(200, finished(columns, rows)))
        })
        .await;
        let tables = provider
            .list_tables("hive_metastore.old")
            .await
            .expect("they are listed");
        let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, ["orders", "recent"]);
        assert!(matches!(tables[1].kind, TableKind::View));
        let columns = provider
            .describe_table("hive_metastore.old", "orders")
            .await
            .expect("it is described");
        assert_eq!(columns.len(), 1);
        let log = log.lock().expect("the log");
        assert!(
            log.iter()
                .all(|received| !received.body.contains(INFORMATION_SCHEMA))
        );
    }
}

/// Set DATABRICKS_TEST_HOST, DATABRICKS_TEST_WAREHOUSE, DATABRICKS_TEST_TOKEN and
/// DATABRICKS_TEST_SCHEMA (`catalog.schema`, where tables may be created), then use
/// `cargo test -p db_client databricks -- --include-ignored` to execute.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::sync::Arc;

    fn variable(name: &str) -> String {
        std::env::var(name)
            .unwrap_or_else(|_| panic!("{name} env var required for integration tests"))
    }

    fn config() -> ConnectionConfig {
        ConnectionConfig {
            driver: DatabaseDriver::Databricks,
            host: variable("DATABRICKS_TEST_HOST"),
            port: 443,
            username: variable("DATABRICKS_TEST_WAREHOUSE"),
            password: variable("DATABRICKS_TEST_TOKEN"),
            database: Some(variable("DATABRICKS_TEST_SCHEMA")),
            ssl_mode: SslMode::VerifyFull,
            ..ConnectionConfig::default()
        }
    }

    async fn connected() -> Arc<DatabricksProvider> {
        Arc::new(
            DatabricksProvider::connect(&config())
                .await
                .expect("Failed to connect"),
        )
    }

    #[tokio::test]
    #[ignore = "requires a Databricks workspace"]
    async fn databricks_refuses_a_wrong_token() {
        let config = ConnectionConfig {
            password: "not the token".to_string(),
            ..config()
        };
        assert!(DatabricksProvider::connect(&config).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires a Databricks workspace"]
    async fn databricks_reads_and_changes_a_table() {
        let provider = connected().await;
        let schema = variable("DATABRICKS_TEST_SCHEMA");
        let table = format!("zdbt_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query(
                &schema,
                &format!(
                    "CREATE TABLE {table} (id BIGINT NOT NULL, amount DECIMAL(20,4), day DATE, at TIMESTAMP, raw BINARY, person STRUCT<name: STRING>, tags ARRAY<STRING>, note STRING, CONSTRAINT {table}_pk PRIMARY KEY (id))"
                ),
            )
            .await
            .expect("Failed to create the scratch table");
        let outcome = check_the_table(&provider, &schema, &table).await;
        provider
            .drop_table(&schema, &table)
            .await
            .expect("Failed to clean up the scratch table");
        outcome.expect("Test assertions failed");
    }

    async fn check_the_table(
        provider: &DatabricksProvider,
        schema: &str,
        table: &str,
    ) -> Result<()> {
        let written = provider
            .execute_query(
                schema,
                &format!(
                    "INSERT INTO {table} VALUES (1, 1234567890123456.7891, DATE'2024-02-29', TIMESTAMP'2024-02-29 12:30:00.123456', X'00FF', named_struct('name', 'Zoë'), array('a', 'b'), {}), (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
                    DatabaseDriver::Databricks.quote_string("it's \\ ë")
                ),
            )
            .await?;
        anyhow::ensure!(written.rows_affected == 2, "{written:?}");
        let listed = provider.list_tables(schema).await?;
        anyhow::ensure!(listed.iter().any(|found| found.name == table), "{listed:?}");
        let columns = provider.describe_table(schema, table).await?;
        anyhow::ensure!(columns.len() == 8, "{columns:?}");
        anyhow::ensure!(
            columns.iter().any(|column| column.name == "id"
                && column.column_key.is_none()
                && column.extra.contains(UNENFORCED_KEY)),
            "{columns:?}"
        );
        let read = provider
            .execute_query(schema, &format!("SELECT * FROM {table} ORDER BY id"))
            .await?;
        anyhow::ensure!(
            read.rows
                .first()
                .and_then(|row| row.get(1))
                .and_then(|cell| cell.as_deref())
                == Some("1234567890123456.7891"),
            "{read:?}"
        );
        anyhow::ensure!(
            read.rows
                .first()
                .and_then(|row| row.last())
                .and_then(|cell| cell.as_deref())
                == Some("it's \\ ë"),
            "{read:?}"
        );
        anyhow::ensure!(
            read.rows
                .last()
                .is_some_and(|row| row.iter().skip(1).all(Option::is_none)),
            "{read:?}"
        );
        let page = DatabaseDriver::Databricks
            .page_query(&format!("SELECT id FROM {table} ORDER BY id"), 1, 1)
            .context("a page can be asked for")?;
        let page = provider.execute_query(schema, &page).await?;
        anyhow::ensure!(page.rows == [[Some("2".to_string())]], "{page:?}");
        let ddl = provider.get_table_ddl(schema, table).await?;
        anyhow::ensure!(ddl.contains(table), "{ddl}");
        provider
            .execute_guarded(schema, &format!("DELETE FROM {table}"))
            .await
            .err()
            .context("a write is refused")?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a Databricks workspace"]
    async fn databricks_exports_more_than_one_answer_holds() {
        let mut collected = CollectedRows::default();
        let count = connected()
            .await
            .execute_query_streaming(
                "",
                "SELECT id, repeat('x', 1000) AS text FROM range(40000)",
                &mut collected,
            )
            .await
            .expect("it is exported");
        assert_eq!(count, 40_000);
    }

    #[tokio::test]
    #[ignore = "requires a Databricks workspace"]
    async fn databricks_stops_a_long_query() {
        let provider = connected().await;
        let statement = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query(
                        "",
                        "SELECT count(*) FROM range(1000000000) AS a CROSS JOIN range(1000000) AS b WHERE a.id % 7 = b.id % 5",
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("it is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        let error = tokio::time::timeout(Duration::from_secs(60), statement)
            .await
            .expect("it ends soon")
            .expect("the task ends")
            .expect_err("it was stopped");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
    }
}
