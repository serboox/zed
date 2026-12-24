use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::dialect::TableName;
use crate::document_rows::{CollectedRows, cell_text};
use crate::epoch_time::timestamp_text;
use crate::http_api::{
    base_url, build_client, expand_home, is_loopback, or_cancelled, percent_encode, read_body,
};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language, NotARead};
use crate::rsa_token::TokenSigner;
use crate::schema::{
    ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, ProcedureInfo, ProcedureKind, QueryResult,
    TableInfo, TableKind, UNENFORCED_KEY,
};
use crate::{DEFAULT_APPLICATION_NAME, MAX_RESULT_ROWS};

const TABLES_AT_A_TIME: usize = 8;
const TOKEN_ADDRESS: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
const TOKEN_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// A token is asked for anew this long before its end, for clocks that disagree.
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

const GIBIBYTE: u64 = 1 << 30;
const MEBIBYTE: u64 = 1 << 20;
/// The least that is billed for each table of a query, and for a query.
const LEAST_BILLED: u64 = 10 * MEBIBYTE;

/// The service answers this soon with the name of a job that goes on, without which
/// the job could not be stopped.
const FIRST_ANSWER_MILLISECONDS: u64 = 500;
const NEXT_ANSWER_MILLISECONDS: u64 = 10_000;
const MAX_ATTEMPTS: u32 = 6;
const FIRST_WAIT: Duration = Duration::from_millis(200);
const LONGEST_WAIT: Duration = Duration::from_secs(5);
/// Rows asked for at a time by an export. A reply is 10 MB at most in any case.
const ROWS_IN_A_PAGE: u64 = 10_000;
const NAMES_IN_A_PAGE: u32 = 1_000;

static NOTHING: Value = Value::Null;

/// The project of an entry of the tree and its dataset. A dataset of the project
/// that the queries run in is listed without the project. The name of a dataset has
/// no dots, and that of an old project may: `example.com:data`.
pub(crate) fn split_dataset_name(name: &str) -> (Option<&str>, &str) {
    match name.trim().rsplit_once('.') {
        Some((project, dataset)) if !project.is_empty() => (Some(project), dataset),
        _ => (None, name.trim()),
    }
}

/// What the form's one field names: a project, or a project and a dataset.
fn split_project_name(name: &str) -> (&str, Option<&str>) {
    let name = name.trim();
    let organization = name.find(':').map_or(0, |colon| colon + 1);
    match name
        .get(organization..)
        .and_then(|project| project.find('.'))
    {
        Some(dot) => {
            let (project, dataset) = name.split_at(organization + dot);
            (
                project,
                Some(dataset.trim_start_matches('.')).filter(|dataset| !dataset.is_empty()),
            )
        }
        None => (name, None),
    }
}

/// The JSON file that `gcloud` or the cloud console writes, whichever kind it is.
#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "type")]
    kind: String,
    project_id: Option<String>,
    quota_project_id: Option<String>,
    private_key_id: Option<String>,
    private_key: Option<String>,
    client_email: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    token_uri: Option<String>,
}

enum Identity {
    ServiceAccount {
        signer: TokenSigner,
        key_id: Option<String>,
        email: String,
    },
    User {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
}

struct Credentials {
    identity: Identity,
    token_address: String,
    project: Option<String>,
    /// The project that a user's own credentials count their requests against.
    quota_project: Option<String>,
}

impl Credentials {
    fn from_json(text: &str) -> Result<Self> {
        // The parser's own message would quote what stands in the file.
        let Ok(file) = serde_json::from_str::<CredentialsFile>(text) else {
            anyhow::bail!("The Google credentials are not the JSON that the cloud console gives");
        };
        let need = |value: Option<String>, name: &str| {
            value
                .filter(|value| !value.is_empty())
                .with_context(|| format!("The Google credentials have no `{name}`"))
        };
        let identity = match file.kind.as_str() {
            "service_account" => Identity::ServiceAccount {
                signer: TokenSigner::from_pem(&need(file.private_key, "private_key")?, "")?,
                key_id: file.private_key_id,
                email: need(file.client_email, "client_email")?,
            },
            "authorized_user" => Identity::User {
                client_id: need(file.client_id, "client_id")?,
                client_secret: need(file.client_secret, "client_secret")?,
                refresh_token: need(file.refresh_token, "refresh_token")?,
            },
            kind => anyhow::bail!(
                "Google credentials of the kind `{kind}` are not supported: use a service account key or the application-default credentials of a user"
            ),
        };
        let token_address = file.token_uri.unwrap_or_else(|| TOKEN_ADDRESS.to_string());
        let stays_here = token_address
            .strip_prefix("http://")
            .and_then(|address| address.split([':', '/']).next())
            .is_some_and(is_loopback);
        if !token_address.starts_with("https://") && !stays_here {
            anyhow::bail!("The Google credentials name an address without TLS: {token_address}");
        }
        Ok(Self {
            identity,
            token_address,
            project: file.project_id.or_else(|| file.quota_project_id.clone()),
            quota_project: file.quota_project_id,
        })
    }

    /// Where `gcloud auth application-default login` leaves its file.
    fn default_path() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS") {
            return Some(PathBuf::from(path));
        }
        let settings = if cfg!(windows) {
            PathBuf::from(std::env::var_os("APPDATA")?)
        } else {
            std::env::home_dir()?.join(".config")
        };
        Some(
            settings
                .join("gcloud")
                .join("application_default_credentials.json"),
        )
    }

    /// The key pasted into the form, then the file it names, then the default one.
    /// `None` for an emulator on this machine, which asks for nothing.
    fn of(config: &ConnectionConfig) -> Result<Option<Self>> {
        if !config.password.trim().is_empty() {
            return Self::from_json(&config.password).map(Some);
        }
        let named = config
            .credentials_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(expand_home);
        if named.is_none() && config.ssl_mode == SslMode::Disabled && is_loopback(&config.host) {
            return Ok(None);
        }
        let path = named.or_else(Self::default_path).context(
            "BigQuery needs the key of a service account or application-default credentials",
        )?;
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "Failed to read the Google credentials {}: name a file with a service account key, or run `gcloud auth application-default login`",
                path.display()
            )
        })?;
        Self::from_json(&text)
            .with_context(|| format!("Failed to use {}", path.display()))
            .map(Some)
    }

    fn token_request(&self) -> Result<String> {
        let fields = match &self.identity {
            Identity::ServiceAccount {
                signer,
                key_id,
                email,
            } => {
                let issued_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .context("The clock is set before 1970")?
                    .as_secs();
                let assertion = signer.sign(
                    key_id.as_deref(),
                    &json!({
                        "iss": email,
                        "scope": SCOPE,
                        "aud": self.token_address,
                        "iat": issued_at,
                        "exp": issued_at + TOKEN_LIFETIME.as_secs(),
                    }),
                )?;
                vec![
                    (
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:jwt-bearer".to_string(),
                    ),
                    ("assertion", assertion),
                ]
            }
            Identity::User {
                client_id,
                client_secret,
                refresh_token,
            } => vec![
                ("grant_type", "refresh_token".to_string()),
                ("client_id", client_id.clone()),
                ("client_secret", client_secret.clone()),
                ("refresh_token", refresh_token.clone()),
            ],
        };
        Ok(fields
            .iter()
            .map(|(name, value)| format!("{name}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&"))
    }
}

#[derive(Debug)]
struct ServiceError {
    message: String,
    reason: String,
}

impl ServiceError {
    fn from_reply(status: StatusCode, reply: &Value) -> Self {
        let error = reply.get("error").unwrap_or(reply);
        let message = text_field(error, "message");
        Self {
            message: if message.is_empty() {
                format!("BigQuery answered with {status}")
            } else {
                message.to_string()
            },
            reason: list_field(error, "errors")
                .first()
                .map(|error| text_field(error, "reason").to_string())
                .unwrap_or_default(),
        }
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)?;
        if self.message.contains("limit for bytes billed") {
            write!(
                formatter,
                ". Nothing was billed. The limit is the billing cap in the settings of the connection"
            )?;
        }
        if !self.reason.is_empty() {
            write!(formatter, " ({})", self.reason)?;
        }
        Ok(())
    }
}

impl std::error::Error for ServiceError {}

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

/// The service writes its 64-bit numbers as strings.
fn number_field(reply: &Value, name: &str) -> Option<u64> {
    let value = reply.get(name)?;
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// A column of a result or of a table, with the fields of a `STRUCT`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    #[serde(default)]
    name: String,
    #[serde(rename = "type")]
    kind: String,
    mode: Option<String>,
    #[serde(default)]
    fields: Vec<Field>,
    max_length: Option<String>,
    precision: Option<String>,
    scale: Option<String>,
    default_value_expression: Option<String>,
    range_element_type: Option<Box<Field>>,
}

impl Field {
    fn all_from(schema: &Value) -> Result<Vec<Self>> {
        list_field(schema, "fields")
            .iter()
            .map(|field| {
                Field::deserialize(field).context("BigQuery described a column in an unknown way")
            })
            .collect()
    }

    fn is_repeated(&self) -> bool {
        self.mode.as_deref() == Some("REPEATED")
    }

    /// The type as SQL writes it. The service uses the names of its old dialect.
    fn type_name(&self) -> String {
        let name = match self.kind.as_str() {
            "INTEGER" => "INT64",
            "FLOAT" => "FLOAT64",
            "BOOLEAN" => "BOOL",
            "RECORD" => "STRUCT",
            other => other,
        };
        let one = if name == "STRUCT" {
            let fields: Vec<String> = self
                .fields
                .iter()
                .map(|field| format!("{} {}", field.name, field.type_name()))
                .collect();
            format!("STRUCT<{}>", fields.join(", "))
        } else if let Some(element) = &self.range_element_type {
            format!("{name}<{}>", element.type_name())
        } else {
            match (&self.max_length, &self.precision, &self.scale) {
                (Some(length), _, _) => format!("{name}({length})"),
                (None, Some(precision), Some(scale)) => format!("{name}({precision}, {scale})"),
                (None, Some(precision), None) => format!("{name}({precision})"),
                _ => name.to_string(),
            }
        };
        if self.is_repeated() {
            format!("ARRAY<{one}>")
        } else {
            one
        }
    }

    /// Takes a value out of the `{"v": ...}` that the service wraps each one in.
    fn take_value(&self, mut wrapped: Value) -> Value {
        let value = wrapped.get_mut("v").map(Value::take).unwrap_or_default();
        match value {
            Value::Array(values) if self.is_repeated() => values
                .into_iter()
                .map(|mut value| {
                    self.one_value(value.get_mut("v").map(Value::take).unwrap_or_default())
                })
                .collect(),
            value => self.one_value(value),
        }
    }

    fn one_value(&self, mut value: Value) -> Value {
        match self.kind.as_str() {
            "RECORD" | "STRUCT" => {
                let Some(Value::Array(values)) = value.get_mut("f").map(Value::take) else {
                    return value;
                };
                let mut fields = Map::new();
                for (position, (field, value)) in self.fields.iter().zip(values).enumerate() {
                    // Two fields of one `STRUCT` may have the same name, or none.
                    let name = if field.name.is_empty() || fields.contains_key(&field.name) {
                        format!("_field_{}", position + 1)
                    } else {
                        field.name.clone()
                    };
                    fields.insert(name, field.take_value(value));
                }
                Value::Object(fields)
            }
            "TIMESTAMP" => match value.as_str().and_then(timestamp_of) {
                Some(text) => Value::String(text),
                None => value,
            },
            // Inside a document a number is written as one, where no digit is lost.
            "INTEGER" | "INT64" => match value.as_str().map(str::parse::<i64>) {
                Some(Ok(number)) => number.into(),
                _ => value,
            },
            "BOOLEAN" | "BOOL" => match value.as_str() {
                Some("true") => Value::Bool(true),
                Some("false") => Value::Bool(false),
                _ => value,
            },
            _ => value,
        }
    }
}

/// The service gives a moment in microseconds, which it was asked for: the default
/// is a float of seconds.
fn timestamp_of(microseconds: &str) -> Option<String> {
    let microseconds: i64 = microseconds.parse().ok()?;
    let fraction = u32::try_from(microseconds.rem_euclid(1_000_000)).ok()?;
    let scale = match fraction {
        0 => 0,
        fraction if fraction % 1_000 == 0 => 3,
        _ => 6,
    };
    Some(format!(
        "{} UTC",
        timestamp_text(microseconds.div_euclid(1_000_000), fraction * 1_000, scale)
    ))
}

fn row_cells(mut row: Value, fields: &[Field]) -> Vec<Option<String>> {
    let values = match row.get_mut("f").map(Value::take) {
        Some(Value::Array(values)) => values,
        _ => Vec::new(),
    };
    values
        .into_iter()
        .zip(fields)
        .map(|(value, field)| cell_text(field.take_value(value)))
        .collect()
}

fn take_rows(reply: &mut Value) -> Vec<Value> {
    match reply.get_mut("rows").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

/// Where a query that was started can be found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    project: String,
    id: String,
    location: Option<String>,
}

impl Job {
    fn from_reply(reply: &Value) -> Option<Self> {
        let reference = reply.get("jobReference")?;
        Some(Self {
            project: text_field(reference, "projectId").to_string(),
            id: text_field(reference, "jobId").to_string(),
            location: Some(text_field(reference, "location"))
                .filter(|location| !location.is_empty())
                .map(str::to_string),
        })
        .filter(|job| !job.id.is_empty())
    }

    /// Outside the multi-regions the service finds a job only by its location.
    fn location_parameter(&self, separator: char) -> String {
        match &self.location {
            Some(location) => format!("{separator}location={}", percent_encode(location)),
            None => String::new(),
        }
    }
}

/// The query of a grid that is read page by page, and the job that has its result.
#[derive(Debug, Clone)]
struct PagedJob {
    database: String,
    query: String,
    job: Job,
}

/// Where a query runs, and how.
#[derive(Default)]
struct Surroundings<'a> {
    database: &'a str,
    tag: Option<&'a str>,
    first_row: u64,
    limit: Option<u64>,
}

#[derive(Debug, Default)]
struct Outcome {
    written: u64,
    changed: Option<u64>,
    job: Option<Job>,
}

/// What a dry run says about a query.
struct Estimate {
    statement_type: String,
    bytes: u64,
    is_lower_bound: bool,
    tables: Vec<String>,
}

impl Estimate {
    /// By the list price: whole megabytes, and no fewer than ten for each table.
    fn billed(&self) -> u64 {
        if self.bytes == 0 {
            return 0;
        }
        let tables = u64::try_from(self.tables.len()).unwrap_or(1).max(1);
        self.bytes
            .div_ceil(MEBIBYTE)
            .saturating_mul(MEBIBYTE)
            .max(LEAST_BILLED.saturating_mul(tables))
    }

    fn plan(&self, cap: Option<u64>) -> Vec<String> {
        let at_least = if self.is_lower_bound { "at least " } else { "" };
        let mut lines = vec![
            format!("{} (dry run, nothing was executed)", self.statement_type),
            format!(
                "  would process {at_least}{} ({} bytes)",
                readable_size(self.bytes),
                self.bytes
            ),
            format!(
                "  would be billed {at_least}{} on demand ({} bytes)",
                readable_size(self.billed()),
                self.billed()
            ),
        ];
        lines.push(match cap {
            Some(cap) if self.billed() > cap => format!(
                "  would be refused: the connection's billing cap is {}",
                readable_size(cap)
            ),
            Some(cap) => format!(
                "  is within the connection's billing cap of {}",
                readable_size(cap)
            ),
            None => "  the connection has no billing cap".to_string(),
        });
        lines.extend(self.tables.iter().map(|table| format!("  reads {table}")));
        lines
    }
}

fn readable_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if size < 1024.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{size:.2} {unit}")
            };
        }
        size /= 1024.0;
    }
    format!("{size:.2} TiB")
}

pub struct BigQueryProvider {
    client: reqwest::Client,
    base_url: String,
    credentials: Option<Credentials>,
    token: Mutex<Option<(String, SystemTime)>>,
    /// The project whose datasets the tree shows.
    project: String,
    /// The one dataset of it to show, where the connection names one.
    dataset: Option<String>,
    /// The project the queries run in, which pays for them.
    billing_project: String,
    /// In bytes. `None` leaves it to the project's own limit.
    billing_cap: Option<u64>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// The job of each running statement, by the statement's tag.
    jobs: Mutex<HashMap<String, Job>>,
    paged: Mutex<Option<PagedJob>>,
}

impl BigQueryProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        if config.ssl_mode == SslMode::Disabled && !is_loopback(&config.host) {
            anyhow::bail!("BigQuery is reached over TLS only. Choose another SSL mode");
        }
        let credentials = Credentials::of(config)?;
        let from_credentials = credentials
            .as_ref()
            .and_then(|credentials| credentials.project.clone());
        let (project, dataset) = split_project_name(config.database.as_deref().unwrap_or_default());
        let billing_project = config
            .billing_project
            .as_deref()
            .map(str::trim)
            .filter(|project| !project.is_empty())
            .or(Some(project).filter(|project| !project.is_empty()))
            .map(str::to_string)
            .or(from_credentials)
            .context("BigQuery needs the identifier of a Google Cloud project")?;
        let provider = Self {
            client: build_client(config)?,
            base_url: format!("{}/bigquery/v2", base_url(config)),
            credentials,
            token: Mutex::new(None),
            project: if project.is_empty() {
                billing_project.clone()
            } else {
                project.to_string()
            },
            dataset: dataset.map(str::to_string),
            billing_project,
            billing_cap: (config.billing_cap_gibibytes > 0)
                .then(|| config.billing_cap_gibibytes.saturating_mul(GIBIBYTE)),
            statements: StatementTracker::new(),
            jobs: Mutex::new(HashMap::new()),
            paged: Mutex::new(None),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to BigQuery")?;
        Ok(provider)
    }

    fn lock_jobs(&self) -> MutexGuard<'_, HashMap<String, Job>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_paged(&self) -> MutexGuard<'_, Option<PagedJob>> {
        self.paged
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_token(&self) -> MutexGuard<'_, Option<(String, SystemTime)>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn token(&self) -> Result<Option<String>> {
        let Some(credentials) = &self.credentials else {
            return Ok(None);
        };
        if let Some((token, ends_at)) = self.lock_token().as_ref()
            && SystemTime::now() + TOKEN_MARGIN < *ends_at
        {
            return Ok(Some(token.clone()));
        }
        let response = self
            .client
            .post(&credentials.token_address)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(credentials.token_request()?)
            .send()
            .await
            .context("HTTP request for a Google access token failed")?;
        let status = response.status();
        let reply: Value = serde_json::from_slice(&read_body(response).await?).unwrap_or_default();
        let token = text_field(&reply, "access_token");
        if status != StatusCode::OK || token.is_empty() {
            let problem = [
                text_field(&reply, "error_description"),
                text_field(&reply, "error"),
            ]
            .into_iter()
            .find(|problem| !problem.is_empty())
            .unwrap_or("no reason was given");
            anyhow::bail!("Google gave no access token ({status}): {problem}");
        }
        let lifetime = number_field(&reply, "expires_in")
            .map(Duration::from_secs)
            .unwrap_or(TOKEN_LIFETIME);
        *self.lock_token() = Some((token.to_string(), SystemTime::now() + lifetime));
        Ok(Some(token.to_string()))
    }

    /// Sends a request until the service itself has answered it.
    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut attempt = 0;
        let mut token_was_renewed = false;
        loop {
            attempt += 1;
            let mut request = self
                .client
                .request(method.clone(), format!("{}{path}", self.base_url));
            if let Some(token) = self.token().await? {
                let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
                    .context("The access token has characters that cannot be sent in a header")?;
                authorization.set_sensitive(true);
                request = request.header(AUTHORIZATION, authorization);
            }
            let quota_project = self
                .credentials
                .as_ref()
                .and_then(|credentials| credentials.quota_project.as_ref());
            if let Some(project) = quota_project {
                request = request.header("x-goog-user-project", project);
            }
            if let Some(body) = body {
                request = request
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.to_string());
            } else if method == Method::POST {
                // The service wants the length of a body even where there is none.
                request = request.body(String::new());
            }
            let response = request
                .send()
                .await
                .context("HTTP request to BigQuery failed")?;
            let status = response.status();
            let reply = read_body(response).await?;
            if status == StatusCode::UNAUTHORIZED
                && !token_was_renewed
                && self.credentials.is_some()
            {
                token_was_renewed = true;
                *self.lock_token() = None;
                continue;
            }
            let is_busy = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );
            if is_busy && attempt < MAX_ATTEMPTS {
                tokio::time::sleep((FIRST_WAIT * 2u32.pow(attempt)).min(LONGEST_WAIT)).await;
                continue;
            }
            let reply = serde_json::from_slice::<Value>(&reply);
            if !status.is_success() {
                return Err(ServiceError::from_reply(status, &reply.unwrap_or_default()).into());
            }
            return reply.context("The reply of BigQuery is not JSON");
        }
    }

    /// The project and the dataset that an entry of the tree stands for. The name of
    /// the project itself, which the console starts with, has no dataset.
    fn dataset_of<'a>(&'a self, database: &'a str) -> (&'a str, Option<&'a str>) {
        let database = database.trim();
        if database.is_empty() || database == self.project {
            return (&self.project, self.dataset.as_deref());
        }
        let (project, dataset) = split_dataset_name(database);
        (project.unwrap_or(&self.project), Some(dataset))
    }

    fn need_dataset<'a>(&'a self, database: &'a str) -> Result<(&'a str, &'a str)> {
        let (project, dataset) = self.dataset_of(database);
        Ok((
            project,
            dataset.with_context(|| format!("`{database}` does not name a dataset"))?,
        ))
    }

    /// The foreign keys that the description of a table has. The table that one leads to
    /// may be in another dataset, or in another project.
    fn keys_of(&self, database: &str, table: &str, description: &Value) -> Vec<ForeignKey> {
        let keys = description
            .get("tableConstraints")
            .map(|constraints| list_field(constraints, "foreignKeys"))
            .unwrap_or_default();
        keys.iter()
            .filter_map(|key| {
                let referenced = key.get("referencedTable")?;
                let project = text_field(referenced, "projectId");
                let to_database = match text_field(referenced, "datasetId") {
                    "" => database.to_string(),
                    dataset if project.is_empty() || project == self.billing_project => {
                        dataset.to_string()
                    }
                    dataset => format!("{project}.{dataset}"),
                };
                Some(ForeignKey {
                    name: text_field(key, "name").to_string(),
                    from_database: database.to_string(),
                    from_table: table.to_string(),
                    to_database,
                    to_table: text_field(referenced, "tableId").to_string(),
                    columns: list_field(key, "columnReferences")
                        .iter()
                        .map(|columns| {
                            (
                                text_field(columns, "referencingColumn").to_string(),
                                text_field(columns, "referencedColumn").to_string(),
                            )
                        })
                        .collect(),
                })
            })
            .collect()
    }

    fn quoted_dataset(&self, database: &str) -> Result<String> {
        let (project, dataset) = self.need_dataset(database)?;
        let driver = DatabaseDriver::BigQuery;
        Ok(format!(
            "{}.{}",
            driver.quote_identifier(project),
            driver.quote_identifier(dataset)
        ))
    }

    fn table(&self, database: &str, table: &str) -> Result<String> {
        let (project, dataset) = self.need_dataset(database)?;
        Ok(DatabaseDriver::BigQuery
            .quote_qualified_table(TableName::new(&format!("{project}.{dataset}"), table)))
    }

    /// What every query is sent with, a dry run included.
    fn query_settings(&self, sql: &str, database: &str) -> Value {
        let mut settings = json!({ "query": sql, "useLegacySql": false });
        if let (project, Some(dataset)) = self.dataset_of(database) {
            settings["defaultDataset"] = json!({ "projectId": project, "datasetId": dataset });
        }
        settings
    }

    async fn refuse_unless_a_select(&self, database: &str, query: &str) -> Result<()> {
        let statement_type = self.estimate(query, database).await?.statement_type;
        if statement_type != "SELECT" {
            return Err(NotARead(format!(
                "BigQuery takes this for a statement of the kind `{statement_type}`, and only SELECT can be run here"
            ))
            .into());
        }
        Ok(())
    }

    async fn estimate(&self, sql: &str, database: &str) -> Result<Estimate> {
        let body = json!({
            "configuration": { "dryRun": true, "query": self.query_settings(sql, database) },
        });
        let path = format!("/projects/{}/jobs", percent_encode(&self.billing_project));
        let reply = self.call(Method::POST, &path, Some(&body)).await?;
        let statistics = reply
            .get("statistics")
            .context("BigQuery did not describe the query")?;
        let query = statistics.get("query").unwrap_or(&NOTHING);
        Ok(Estimate {
            statement_type: text_field(query, "statementType").to_string(),
            bytes: number_field(query, "totalBytesProcessed")
                .or_else(|| number_field(statistics, "totalBytesProcessed"))
                .unwrap_or(0),
            is_lower_bound: text_field(query, "totalBytesProcessedAccuracy") == "LOWER_BOUND",
            tables: list_field(query, "referencedTables")
                .iter()
                .map(|table| {
                    format!(
                        "{}.{}.{}",
                        text_field(table, "projectId"),
                        text_field(table, "datasetId"),
                        text_field(table, "tableId")
                    )
                })
                .collect(),
        })
    }

    async fn cancel(&self, job: &Job) -> Result<()> {
        let path = format!(
            "/projects/{}/jobs/{}/cancel{}",
            percent_encode(&job.project),
            percent_encode(&job.id),
            job.location_parameter('?')
        );
        self.call(Method::POST, &path, None).await?;
        Ok(())
    }

    /// Runs a query and writes its rows as they come, a page at a time.
    async fn run(
        &self,
        sql: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let mut body = self.query_settings(sql, surroundings.database);
        body["timeoutMs"] = FIRST_ANSWER_MILLISECONDS.into();
        body["maxResults"] = surroundings.limit.unwrap_or(ROWS_IN_A_PAGE).into();
        body["formatOptions"] = json!({ "useInt64Timestamp": true });
        // A request that is sent again after a lost answer does not run twice.
        body["requestId"] = uuid::Uuid::new_v4().to_string().into();
        body["labels"] = json!({ "application": DEFAULT_APPLICATION_NAME.to_lowercase() });
        if let Some(cap) = self.billing_cap {
            body["maximumBytesBilled"] = cap.to_string().into();
        }
        let path = format!(
            "/projects/{}/queries",
            percent_encode(&self.billing_project)
        );
        let reply = self.call(Method::POST, &path, Some(&body)).await?;
        let job = Job::from_reply(&reply);
        self.read_result(job, Some(reply), surroundings, running, sink)
            .await
    }

    /// Reads the result of a job, from its first page if that has already come.
    async fn read_result(
        &self,
        job: Option<Job>,
        first_page: Option<Value>,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        if let (Some(tag), Some(job)) = (surroundings.tag, &job) {
            self.lock_jobs().insert(tag.to_string(), job.clone());
        }
        let outcome = self
            .read_pages(job.as_ref(), first_page, surroundings, running, sink)
            .await;
        if let Some(tag) = surroundings.tag {
            self.lock_jobs().remove(tag);
        }
        Ok(Outcome { job, ..outcome? })
    }

    async fn read_pages(
        &self,
        job: Option<&Job>,
        first_page: Option<Value>,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let mut outcome = Outcome::default();
        let mut fields: Option<Vec<Field>> = None;
        let mut next_page: Option<String> = None;
        let mut page = first_page;
        loop {
            let mut reply = match page.take() {
                Some(reply) => reply,
                None => {
                    let job = job.context("BigQuery did not name the job of the query")?;
                    if running.is_some_and(|running| running.was_cancelled()) {
                        // The request to stop may have come before there was a job.
                        if let Err(error) = self.cancel(job).await {
                            log::warn!("could not stop a BigQuery job: {error:#}");
                        }
                        return Err(StatementCancelled.into());
                    }
                    let from = match &next_page {
                        Some(token) => format!("&pageToken={}", percent_encode(token)),
                        None => format!("&startIndex={}", surroundings.first_row),
                    };
                    let left = surroundings
                        .limit
                        .map(|limit| limit.saturating_sub(outcome.written))
                        .unwrap_or(ROWS_IN_A_PAGE);
                    let path = format!(
                        "/projects/{}/queries/{}?maxResults={left}&timeoutMs={NEXT_ANSWER_MILLISECONDS}&formatOptions.useInt64Timestamp=true{from}{}",
                        percent_encode(&job.project),
                        percent_encode(&job.id),
                        job.location_parameter('&')
                    );
                    self.call(Method::GET, &path, None).await?
                }
            };
            if reply.get("jobComplete").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            outcome.changed = number_field(&reply, "numDmlAffectedRows").or(outcome.changed);
            let columns = match fields.take() {
                Some(columns) => columns,
                None => {
                    let columns = Field::all_from(reply.get("schema").unwrap_or(&NOTHING))?;
                    let names: Vec<String> =
                        columns.iter().map(|field| field.name.clone()).collect();
                    sink.write_columns(&names)?;
                    columns
                }
            };
            for row in take_rows(&mut reply) {
                if surroundings
                    .limit
                    .is_some_and(|limit| outcome.written >= limit)
                {
                    return Ok(outcome);
                }
                sink.write_row(&row_cells(row, &columns))?;
                outcome.written += 1;
            }
            fields = Some(columns);
            next_page = Some(text_field(&reply, "pageToken"))
                .filter(|token| !token.is_empty())
                .map(str::to_string);
            let is_full = surroundings
                .limit
                .is_some_and(|limit| outcome.written >= limit);
            if next_page.is_none() || is_full {
                return Ok(outcome);
            }
        }
    }

    /// The first rows of a table, which are read without a query and so without a
    /// charge, where a query would be billed for the whole table whatever its
    /// `LIMIT`. `None` for what is not a table, such as a view.
    async fn read_table(
        &self,
        database: &str,
        path: &[String],
        limit: u64,
        sink: &mut dyn RowSink,
    ) -> Result<Option<Outcome>> {
        let (project, dataset, table) = match path {
            [table] => {
                let (project, dataset) = self.need_dataset(database)?;
                (project, dataset, table)
            }
            [dataset, table] => (self.billing_project.as_str(), dataset.as_str(), table),
            [project, dataset, table] => (project.as_str(), dataset.as_str(), table),
            _ => return Ok(None),
        };
        let path = table_path(project, dataset, table);
        let description = self.call(Method::GET, &path, None).await?;
        if !matches!(text_field(&description, "type"), "TABLE" | "SNAPSHOT") {
            return Ok(None);
        }
        let fields = Field::all_from(description.get("schema").unwrap_or(&NOTHING))?;
        let names: Vec<String> = fields.iter().map(|field| field.name.clone()).collect();
        sink.write_columns(&names)?;
        let mut outcome = Outcome::default();
        let mut next_page = String::new();
        while outcome.written < limit {
            let mut reply = self
                .call(
                    Method::GET,
                    &format!(
                        "{path}/data?maxResults={}&formatOptions.useInt64Timestamp=true{next_page}",
                        limit - outcome.written
                    ),
                    None,
                )
                .await?;
            for row in take_rows(&mut reply) {
                sink.write_row(&row_cells(row, &fields))?;
                outcome.written += 1;
            }
            match text_field(&reply, "pageToken") {
                "" => break,
                token => next_page = format!("&pageToken={}", percent_encode(token)),
            }
        }
        Ok(Some(outcome))
    }

    async fn run_for_the_grid(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let mut collected = CollectedRows::default();
        let outcome = self
            .run_or_read(database, sql, &running, &mut collected)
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

    async fn run_or_read(
        &self,
        database: &str,
        sql: &str,
        running: &RunningGuard<'_>,
        collected: &mut CollectedRows,
    ) -> Result<Outcome> {
        let most = MAX_RESULT_ROWS as u64;
        if let Some((path, limit)) = plain_table_read(sql) {
            match self
                .read_table(database, &path, limit.min(most), collected)
                .await
            {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => {}
                // A query says better what is wrong, and needs other rights.
                Err(error) => log::info!("could not read a BigQuery table directly: {error:#}"),
            }
            *collected = CollectedRows::default();
        }
        let surroundings = Surroundings {
            database,
            tag: Some(running.tag()),
            limit: Some(most),
            ..Surroundings::default()
        };
        let Some((query, limit, offset)) = split_page(sql) else {
            return self.run(sql, &surroundings, Some(running), collected).await;
        };
        // Each page as a query of its own would be billed for everything the query
        // reads. The result of one job is read page by page for nothing.
        let surroundings = Surroundings {
            first_row: offset,
            limit: Some(limit.min(most)),
            ..surroundings
        };
        let paged = self
            .lock_paged()
            .clone()
            .filter(|paged| paged.database == database && paged.query == query);
        if offset > 0 {
            let Some(paged) = paged else {
                return self.run(sql, &surroundings, Some(running), collected).await;
            };
            return self
                .read_result(
                    Some(paged.job),
                    None,
                    &surroundings,
                    Some(running),
                    collected,
                )
                .await;
        }
        let outcome = self
            .run(query, &surroundings, Some(running), collected)
            .await?;
        *self.lock_paged() = outcome.job.clone().map(|job| PagedJob {
            database: database.to_string(),
            query: query.to_string(),
            job,
        });
        Ok(outcome)
    }

    async fn explain(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let plan = self.estimate(sql, database).await?.plan(self.billing_cap);
        Ok(QueryResult {
            columns: vec!["QUERY PLAN".to_string()],
            rows_affected: plan.len() as u64,
            rows: plan.into_iter().map(|line| vec![Some(line)]).collect(),
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// The whole result of a query of our own.
    async fn rows(&self, database: &str, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut collected = CollectedRows::default();
        let surroundings = Surroundings {
            database,
            ..Surroundings::default()
        };
        self.run(sql, &surroundings, None, &mut collected).await?;
        Ok(collected.rows)
    }

    /// Every item of a list that the service gives in pages.
    async fn list(&self, path: &str, name: &str) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut next_page = String::new();
        loop {
            let mut reply = self
                .call(
                    Method::GET,
                    &format!("{path}?maxResults={NAMES_IN_A_PAGE}{next_page}"),
                    None,
                )
                .await?;
            if let Some(Value::Array(found)) = reply.get_mut(name).map(Value::take) {
                items.extend(found);
            }
            match text_field(&reply, "nextPageToken") {
                "" => return Ok(items),
                token => next_page = format!("&pageToken={}", percent_encode(token)),
            }
        }
    }

    async fn description_of(&self, database: &str, table: &str) -> Result<Value> {
        let (project, dataset) = self.need_dataset(database)?;
        self.call(Method::GET, &table_path(project, dataset, table), None)
            .await
            .with_context(|| format!("Failed to describe {table}"))
    }

    /// The words that `DROP` and `ALTER` call this kind of table by.
    async fn kind_of(&self, database: &str, table: &str) -> Result<&'static str> {
        let description = self.description_of(database, table).await?;
        Ok(match text_field(&description, "type") {
            "VIEW" => "VIEW",
            "MATERIALIZED_VIEW" => "MATERIALIZED VIEW",
            "EXTERNAL" => "EXTERNAL TABLE",
            "SNAPSHOT" => "SNAPSHOT TABLE",
            _ => "TABLE",
        })
    }
}

fn dataset_path(project: &str, dataset: &str) -> String {
    format!(
        "/projects/{}/datasets/{}",
        percent_encode(project),
        percent_encode(dataset)
    )
}

fn table_path(project: &str, dataset: &str, table: &str) -> String {
    format!(
        "{}/tables/{}",
        dataset_path(project, dataset),
        percent_encode(table)
    )
}

/// The table and the number of rows of a query that is exactly
/// ``SELECT * FROM `a`.`b` LIMIT n``, which is how the tree and the grid ask for a
/// table.
fn plain_table_read(sql: &str) -> Option<(Vec<String>, u64)> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let (table, limit) = sql
        .strip_prefix("SELECT * FROM `")?
        .rsplit_once("` LIMIT ")?;
    let path: Vec<String> = table.split("`.`").map(str::to_string).collect();
    let is_plain = path
        .iter()
        .all(|name| !name.is_empty() && !name.contains(['`', '\\', '\n']));
    // The names of a wildcard and of the service's own views are not of tables.
    let is_a_table = path
        .iter()
        .all(|name| !name.contains(['*', '$', '@']) && name != "INFORMATION_SCHEMA");
    (is_plain && is_a_table).then_some(())?;
    Some((path, limit.parse().ok()?))
}

/// Takes the page that `DatabaseDriver::page_query` put at the end of a query off it.
fn split_page(sql: &str) -> Option<(&str, u64, u64)> {
    let (query, page) = sql.rsplit_once("\nLIMIT ")?;
    let (limit, offset) = page.split_once(" OFFSET ")?;
    Some((query, limit.parse().ok()?, offset.parse().ok()?))
}

/// The query behind an `EXPLAIN`, a word that BigQuery itself does not have.
fn explained(sql: &str) -> Option<&str> {
    let sql = sql.trim();
    let (word, query) = sql.split_at_checked("EXPLAIN".len())?;
    (word.eq_ignore_ascii_case("EXPLAIN") && query.starts_with(char::is_whitespace))
        .then(|| query.trim())
}

#[async_trait]
impl DbProvider for BigQueryProvider {
    /// A dry run costs nothing, and needs the same right to run queries.
    async fn ping(&self) -> Result<()> {
        self.estimate("SELECT 1", "").await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let entry = |dataset: &str| DatabaseInfo {
            name: if self.project == self.billing_project {
                dataset.to_string()
            } else {
                format!("{}.{dataset}", self.project)
            },
        };
        if let Some(dataset) = &self.dataset {
            return Ok(vec![entry(dataset)]);
        }
        let path = format!("/projects/{}/datasets", percent_encode(&self.project));
        Ok(self
            .list(&path, "datasets")
            .await
            .context("Failed to list the datasets")?
            .iter()
            .filter_map(|dataset| dataset.get("datasetReference"))
            .map(|reference| entry(text_field(reference, "datasetId")))
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let (project, dataset) = self.need_dataset(database)?;
        let path = format!("{}/tables", dataset_path(project, dataset));
        Ok(self
            .list(&path, "tables")
            .await
            .context("Failed to list the tables")?
            .iter()
            .filter_map(|table| {
                Some(TableInfo {
                    name: text_field(table.get("tableReference")?, "tableId").to_string(),
                    kind: if text_field(table, "type").ends_with("VIEW") {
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
        let description = self.description_of(database, table).await?;
        let keys = description
            .pointer("/tableConstraints/primaryKey")
            .map(|key| list_field(key, "columns"))
            .unwrap_or_default();
        let partitioned_by = description
            .pointer("/timePartitioning/field")
            .or_else(|| description.pointer("/rangePartitioning/field"))
            .and_then(Value::as_str);
        let clustered_by = description
            .get("clustering")
            .map(|clustering| list_field(clustering, "fields"))
            .unwrap_or_default();
        let is_named =
            |names: &[Value], column: &str| names.iter().any(|name| name.as_str() == Some(column));
        let fields = Field::all_from(description.get("schema").unwrap_or(&NOTHING))?;
        Ok(fields
            .into_iter()
            .map(|field| {
                let mut notes = Vec::new();
                if partitioned_by == Some(field.name.as_str()) {
                    notes.push("partitioning");
                }
                if is_named(clustered_by, &field.name) {
                    notes.push("clustering");
                }
                if is_named(keys, &field.name) {
                    notes.push(UNENFORCED_KEY);
                }
                ColumnInfo {
                    data_type: field.type_name(),
                    is_nullable: !matches!(field.mode.as_deref(), Some("REQUIRED" | "REPEATED")),
                    column_key: None,
                    default_value: field.default_value_expression,
                    extra: notes.join(", "),
                    name: field.name,
                }
            })
            .collect())
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        let description = self.description_of(database, table).await?;
        let keys = description
            .get("tableConstraints")
            .map(|constraints| list_field(constraints, "foreignKeys"))
            .unwrap_or_default();
        Ok(keys
            .iter()
            .flat_map(|key| {
                let to_table = key
                    .get("referencedTable")
                    .map(|table| text_field(table, "tableId"))
                    .unwrap_or_default();
                list_field(key, "columnReferences")
                    .iter()
                    .map(move |columns| FkInfo {
                        name: text_field(key, "name").to_string(),
                        from_column: text_field(columns, "referencingColumn").to_string(),
                        to_table: to_table.to_string(),
                        to_column: text_field(columns, "referencedColumn").to_string(),
                    })
            })
            .collect())
    }

    /// A query over all of them would be paid for, and the description of a table is not.
    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let tables = self.list_tables(database).await?;
        let keys: Vec<Result<Vec<ForeignKey>>> = futures::stream::iter(tables)
            .map(|table| async move {
                let description = self.description_of(database, &table.name).await?;
                Ok(self.keys_of(database, &table.name, &description))
            })
            .buffered(TABLES_AT_A_TIME)
            .collect()
            .await;
        let keys: Result<Vec<Vec<ForeignKey>>> = keys.into_iter().collect();
        Ok(keys?.into_iter().flatten().collect())
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let (project, dataset) = self.need_dataset(database)?;
        let path = format!("{}/routines", dataset_path(project, dataset));
        Ok(self
            .list(&path, "routines")
            .await
            .context("Failed to list the routines")?
            .iter()
            .filter_map(|routine| {
                Some(ProcedureInfo {
                    name: text_field(routine.get("routineReference")?, "routineId").to_string(),
                    kind: if text_field(routine, "routineType") == "PROCEDURE" {
                        ProcedureKind::Procedure
                    } else {
                        ProcedureKind::Function
                    },
                    definition: None,
                })
            })
            .collect())
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        match explained(sql) {
            Some(query) => self.explain(database, query).await,
            None => self.run_for_the_grid(database, sql).await,
        }
        .context("Query execution failed")
    }

    /// The service has no read-only mode for a query, but it says in a dry run what
    /// kind of statement it takes the text for, and only a `SELECT` is then sent.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::BigQuery)?;
        if let Some(query) = explained(query) {
            return self.explain(database, query).await;
        }
        self.refuse_unless_a_select(database, query).await?;
        self.run_for_the_grid(database, query).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_sql(sql, Language::BigQuery)?;
        self.refuse_unless_a_select(database, sql).await?;
        self.execute_query_streaming(database, sql, sink).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let running = self.statements.start(self.statements.arrive())?;
        let surroundings = Surroundings {
            database,
            tag: Some(running.tag()),
            ..Surroundings::default()
        };
        let outcome = self.run(sql, &surroundings, Some(&running), sink).await;
        Ok(or_cancelled(outcome, &running)?.written)
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// There is no session on the server, so both kinds of request do the same. The
    /// service may still bill for a job that was stopped.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            let job = self.lock_jobs().get(&running.tag).cloned();
            if let Some(job) = job {
                tokio::time::timeout(CONTROL_TIMEOUT, self.cancel(&job))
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
        let query = format!(
            "SELECT ddl FROM {}.INFORMATION_SCHEMA.TABLES WHERE table_name = {}",
            self.quoted_dataset(database)?,
            DatabaseDriver::BigQuery.quote_string(table)
        );
        let ddl = self
            .rows(database, &query)
            .await
            .with_context(|| format!("Failed to read the definition of {table}"))?
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .with_context(|| format!("There is no table {table}"))?;
        Ok(format!("{}\n", ddl.trim_end()))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let (project, dataset) = self.need_dataset(database)?;
        let description = self
            .call(Method::GET, &dataset_path(project, dataset), None)
            .await
            .with_context(|| format!("Failed to describe {database}"))?;
        let location = text_field(&description, "location");
        let options = if location.is_empty() {
            String::new()
        } else {
            format!(
                "\nOPTIONS (location = {})",
                DatabaseDriver::BigQuery.quote_string(location)
            )
        };
        Ok(format!(
            "CREATE SCHEMA {}{options};\n",
            self.quoted_dataset(database)?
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
        // The new name stays in the dataset, and the service refuses a full one.
        let query = format!(
            "ALTER TABLE {} RENAME TO {}",
            self.table(database, old_name)?,
            DatabaseDriver::BigQuery.quote_identifier(new_name)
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
    use crate::rsa_token::tests::{PLAIN_KEY, verified_claims};

    fn cells(row: &[Option<String>]) -> Vec<Option<&str>> {
        row.iter().map(Option::as_deref).collect()
    }

    #[test]
    fn a_dataset_is_told_from_its_project() {
        for (name, project, dataset) in [
            ("sales", None, "sales"),
            ("data.sales", Some("data"), "sales"),
            ("example.com:data.sales", Some("example.com:data"), "sales"),
        ] {
            assert_eq!(split_dataset_name(name), (project, dataset));
        }
        for (name, project, dataset) in [
            ("my-project", "my-project", None),
            ("my-project.sales", "my-project", Some("sales")),
            ("example.com:data", "example.com:data", None),
            ("example.com:data.sales", "example.com:data", Some("sales")),
            ("", "", None),
        ] {
            assert_eq!(split_project_name(name), (project, dataset));
        }
    }

    #[test]
    fn nested_and_repeated_values_become_documents() {
        let schema = json!({ "fields": [
            { "name": "id", "type": "INTEGER", "mode": "REQUIRED" },
            { "name": "price", "type": "NUMERIC", "precision": "10", "scale": "2" },
            { "name": "at", "type": "TIMESTAMP" },
            { "name": "tags", "type": "STRING", "mode": "REPEATED", "maxLength": "8" },
            { "name": "items", "type": "RECORD", "mode": "REPEATED", "fields": [
                { "name": "sku", "type": "STRING" },
                { "name": "count", "type": "INTEGER" },
                { "name": "seen", "type": "TIMESTAMP", "mode": "REPEATED" },
            ] },
            { "name": "address", "type": "RECORD", "fields": [
                { "name": "city", "type": "STRING" },
                { "name": "is_home", "type": "BOOLEAN" },
            ] },
            { "name": "days", "type": "RANGE", "rangeElementType": { "type": "DATE" } },
        ] });
        let fields = Field::all_from(&schema).expect("a schema");
        let types: Vec<String> = fields.iter().map(Field::type_name).collect();
        assert_eq!(
            types,
            [
                "INT64",
                "NUMERIC(10, 2)",
                "TIMESTAMP",
                "ARRAY<STRING(8)>",
                "ARRAY<STRUCT<sku STRING, count INT64, seen ARRAY<TIMESTAMP>>>",
                "STRUCT<city STRING, is_home BOOL>",
                "RANGE<DATE>",
            ]
        );
        let row = json!({ "f": [
            { "v": "9007199254740993" },
            { "v": "12345678901234567.10" },
            { "v": "1611871777123456" },
            { "v": [{ "v": "a" }, { "v": "b" }] },
            { "v": [{ "v": { "f": [
                { "v": "x" },
                { "v": "2" },
                { "v": [{ "v": "0" }] },
            ] } }] },
            { "v": { "f": [{ "v": null }, { "v": "true" }] } },
            { "v": null },
        ] });
        assert_eq!(
            cells(&row_cells(row, &fields)),
            [
                Some("9007199254740993"),
                Some("12345678901234567.10"),
                Some("2021-01-28 22:09:37.123456 UTC"),
                Some("[\"a\",\"b\"]"),
                Some("[{\"sku\":\"x\",\"count\":2,\"seen\":[\"1970-01-01 00:00:00 UTC\"]}]"),
                Some("{\"city\":null,\"is_home\":true}"),
                None,
            ]
        );
        assert_eq!(
            timestamp_of("-500000").as_deref(),
            Some("1969-12-31 23:59:59.500 UTC")
        );
    }

    #[test]
    fn what_a_query_would_cost_is_rounded_as_the_bill_is() {
        let estimate = |bytes: u64, tables: usize| Estimate {
            statement_type: "SELECT".to_string(),
            bytes,
            is_lower_bound: false,
            tables: vec!["p.d.t".to_string(); tables],
        };
        assert_eq!(estimate(0, 1).billed(), 0);
        assert_eq!(estimate(1, 1).billed(), 10 * MEBIBYTE);
        assert_eq!(estimate(1, 3).billed(), 30 * MEBIBYTE);
        assert_eq!(estimate(20 * MEBIBYTE + 1, 1).billed(), 21 * MEBIBYTE);
        let plan = estimate(2 * GIBIBYTE, 1).plan(Some(GIBIBYTE));
        assert_eq!(plan[1], "  would process 2.00 GiB (2147483648 bytes)");
        assert!(plan[3].contains("would be refused"), "{plan:?}");
        assert_eq!(plan[4], "  reads p.d.t");
    }

    #[test]
    fn only_the_first_rows_of_one_whole_table_are_read_without_a_query() {
        let read = |sql: &str| plain_table_read(sql).map(|(path, limit)| (path.join("/"), limit));
        assert_eq!(
            read("SELECT * FROM `orders` LIMIT 500"),
            Some(("orders".to_string(), 500))
        );
        assert_eq!(
            read("SELECT * FROM `my-project`.`sales`.`orders` LIMIT 5;"),
            Some(("my-project/sales/orders".to_string(), 5))
        );
        for sql in [
            "SELECT * FROM `orders` WHERE id > 1 LIMIT 5",
            "SELECT * FROM `orders` ORDER BY `id` LIMIT 5",
            "SELECT * FROM `orders`, `users` LIMIT 5",
            "SELECT * FROM `events_*` LIMIT 5",
            "SELECT * FROM `sales`.`INFORMATION_SCHEMA`.`TABLES` LIMIT 5",
            "SELECT id FROM `orders` LIMIT 5",
            "SELECT * FROM `orders` LIMIT 5 OFFSET 5",
        ] {
            assert_eq!(read(sql), None, "{sql}");
        }
    }

    #[test]
    fn the_page_that_the_grid_adds_is_taken_off() {
        let page = DatabaseDriver::BigQuery
            .page_query("SELECT a FROM t ORDER BY a", 500, 1_000)
            .expect("a page");
        assert_eq!(
            split_page(&page),
            Some(("SELECT a FROM t ORDER BY a", 500, 1_000))
        );
        assert_eq!(split_page("SELECT a FROM t LIMIT 5"), None);
    }

    const EMULATED: &str = "/bigquery/v2/projects/shop-project";

    fn is_a_dry_run(received: &Received) -> bool {
        received.json()["configuration"]["dryRun"] == true
    }

    fn estimated(statement_type: &str) -> Answer {
        Answer::json(
            200,
            json!({ "statistics": { "query": {
                "statementType": statement_type,
                "totalBytesProcessed": "1048576",
                "totalBytesProcessedAccuracy": "PRECISE",
                "referencedTables": [
                    { "projectId": "shop-project", "datasetId": "sales", "tableId": "orders" },
                ],
            } } }),
        )
    }

    fn page(rows: &[&str], more: Value) -> Answer {
        let rows: Vec<Value> = rows
            .iter()
            .map(|value| json!({ "f": [{ "v": value }] }))
            .collect();
        let mut reply = json!({
            "jobReference": {
                "projectId": "shop-project",
                "jobId": "job_1",
                "location": "europe-west1",
            },
            "jobComplete": true,
            "schema": { "fields": [{ "name": "id", "type": "INTEGER" }] },
            "rows": rows,
        });
        if let (Some(reply), Value::Object(more)) = (reply.as_object_mut(), more) {
            reply.extend(more);
        }
        Answer::json(200, reply)
    }

    async fn connected(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (BigQueryProvider, Log) {
        let (config, log) = serve(DatabaseDriver::BigQuery, answer).await;
        let config = ConnectionConfig {
            database: Some("shop-project".to_string()),
            ..config
        };
        let provider = BigQueryProvider::connect(&config)
            .await
            .expect("the provider connects");
        log.lock().expect("the log").clear();
        (provider, log)
    }

    #[tokio::test]
    async fn a_result_is_waited_for_and_read_page_by_page() {
        let (provider, log) = connected(|received| {
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else if received.line.starts_with("POST ") {
                page(&[], json!({ "jobComplete": false, "schema": null }))
            } else if received.line.contains("pageToken=next%2Fpage") {
                page(&["3"], json!({}))
            } else {
                page(&["1", "2"], json!({ "pageToken": "next/page" }))
            })
        })
        .await;
        let mut sink = CollectedRows::default();
        let written = provider
            .execute_query_streaming("sales", "SELECT id FROM orders", &mut sink)
            .await
            .expect("the rows come");
        assert_eq!(written, 3);
        assert_eq!(sink.columns, ["id"]);
        assert_eq!(cells(&sink.rows[2]), [Some("3")]);
        let log = log.lock().expect("the log");
        assert_eq!(log[0].line, format!("POST {EMULATED}/queries"));
        let body = log[0].json();
        assert_eq!(body["useLegacySql"], false);
        assert_eq!(body["maximumBytesBilled"], (10 * GIBIBYTE).to_string());
        assert_eq!(
            body["defaultDataset"],
            json!({ "projectId": "shop-project", "datasetId": "sales" })
        );
        assert!(
            log[1]
                .line
                .starts_with(&format!("GET {EMULATED}/queries/job_1?"))
        );
        assert!(log[1].line.ends_with("&location=europe-west1"));
        assert_eq!(log[0].header("authorization"), None);
        assert!(provider.lock_jobs().is_empty());
    }

    #[tokio::test]
    async fn the_next_pages_of_a_grid_come_from_the_same_job() {
        let (provider, log) = connected(|received| {
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else if received.line.starts_with("POST ") {
                page(&["1", "2"], json!({ "pageToken": "more" }))
            } else {
                page(&["3"], json!({}))
            })
        })
        .await;
        let query = "SELECT id FROM orders";
        let page = |offset: usize| {
            DatabaseDriver::BigQuery
                .page_query(query, 2, offset)
                .expect("a page")
        };
        let first = provider
            .execute_query("sales", &page(0))
            .await
            .expect("the first page");
        assert_eq!(first.rows.len(), 2);
        let second = provider
            .execute_query("sales", &page(2))
            .await
            .expect("the second page");
        assert_eq!(cells(&second.rows[0]), [Some("3")]);
        let log = log.lock().expect("the log");
        assert_eq!(log.len(), 2, "one query and one more page of its result");
        assert_eq!(log[0].json()["query"], query);
        assert!(log[1].line.contains("maxResults=2&"));
        assert!(log[1].line.contains("&startIndex=2"));
    }

    #[tokio::test]
    async fn a_table_is_shown_without_a_query_and_a_view_with_one() {
        let (provider, log) = connected(|received| {
            let line = received.line.as_str();
            let schema = json!({ "fields": [{ "name": "id", "type": "INTEGER" }] });
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else if line.ends_with("/tables/orders") {
                Answer::json(200, json!({ "type": "TABLE", "schema": schema }))
            } else if line.ends_with("/tables/paid") {
                Answer::json(200, json!({ "type": "VIEW", "schema": schema }))
            } else if line.contains("/tables/orders/data?") {
                Answer::json(200, json!({ "rows": [{ "f": [{ "v": "7" }] }] }))
            } else {
                page(&["8"], json!({}))
            })
        })
        .await;
        for (table, id) in [("orders", "7"), ("paid", "8")] {
            let sql = DatabaseDriver::BigQuery
                .preview_query(TableName::new("sales", table), 500)
                .expect("a query");
            let result = provider
                .execute_query("sales", &sql)
                .await
                .expect("the rows");
            assert_eq!(result.columns, ["id"]);
            assert_eq!(result.rows.len(), 1);
            assert_eq!(cells(&result.rows[0]), [Some(id)]);
        }
        let queries = lines(&log)
            .into_iter()
            .filter(|line| line.starts_with("POST "))
            .count();
        assert_eq!(queries, 1, "only the view is billed for");
    }

    #[tokio::test]
    async fn an_explanation_is_a_dry_run() {
        let (provider, log) = connected(|_| Some(estimated("SELECT"))).await;
        let result = provider
            .execute_query("sales", "EXPLAIN SELECT id FROM orders")
            .await
            .expect("a plan");
        let plan: Vec<&str> = result
            .rows
            .iter()
            .filter_map(|row| row[0].as_deref())
            .collect();
        assert_eq!(
            plan,
            [
                "SELECT (dry run, nothing was executed)",
                "  would process 1.00 MiB (1048576 bytes)",
                "  would be billed 10.00 MiB on demand (10485760 bytes)",
                "  is within the connection's billing cap of 10.00 GiB",
                "  reads shop-project.sales.orders",
            ]
        );
        let log = log.lock().expect("the log");
        assert_eq!(log.len(), 1);
        assert_eq!(
            log[0].json()["configuration"]["query"]["query"],
            "SELECT id FROM orders"
        );
    }

    #[tokio::test]
    async fn a_read_is_what_the_service_takes_for_one() {
        let (provider, log) = connected(|received| {
            Some(if !is_a_dry_run(received) {
                page(&["1"], json!({}))
            } else if received.body.contains("sneaky") {
                estimated("EXPORT_DATA")
            } else {
                estimated("SELECT")
            })
        })
        .await;
        let result = provider
            .execute_read_only("sales", "SELECT id FROM `orders`")
            .await
            .expect("a read runs");
        assert_eq!(result.rows.len(), 1);
        log.lock().expect("the log").clear();
        for (sql, sent) in [("SELECT sneaky", 1), ("DROP TABLE orders", 0)] {
            let error = provider
                .execute_read_only("sales", sql)
                .await
                .expect_err("a write is refused");
            assert!(read_only::is_refusal(&error), "{sql}: {error:#}");
            assert_eq!(lines(&log).len(), sent, "{sql}");
            log.lock().expect("the log").clear();
            let error = provider
                .execute_guarded_streaming("sales", sql, &mut CollectedRows::default())
                .await
                .expect_err("a write is refused in an export");
            assert!(read_only::is_refusal(&error), "{sql}: {error:#}");
            assert_eq!(lines(&log).len(), sent, "{sql}");
            log.lock().expect("the log").clear();
        }
    }

    #[tokio::test]
    async fn a_running_query_is_stopped_by_its_job() {
        let (provider, log) = connected(|received| {
            if is_a_dry_run(received) {
                Some(estimated("SELECT"))
            } else if received.line.contains("/cancel") {
                Some(Answer::json(200, json!({})))
            } else {
                Some(page(&[], json!({ "jobComplete": false })))
            }
        })
        .await;
        let provider = std::sync::Arc::new(provider);
        let query = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("sales", "SELECT 1").await }
        });
        wait_for(&log, |received| received.line.starts_with("GET ")).await;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("the query is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        let error = query
            .await
            .expect("the call ends")
            .expect_err("without a result");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        assert!(lines(&log).contains(&format!(
            "POST {EMULATED}/jobs/job_1/cancel?location=europe-west1"
        )));
    }

    #[tokio::test]
    async fn a_query_over_the_cap_says_where_the_cap_is() {
        let (provider, _) = connected(|received| {
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else {
                Answer::json(
                    400,
                    json!({ "error": {
                        "message": "Query exceeded limit for bytes billed: 1. 2 or higher required.",
                        "errors": [{ "reason": "bytesBilledLimitExceeded" }],
                    } }),
                )
            })
        })
        .await;
        let error = provider
            .execute_query("sales", "SELECT 1")
            .await
            .expect_err("the query is refused");
        let error = format!("{error:#}");
        assert!(error.contains("2 or higher required"), "{error}");
        assert!(error.contains("billing cap in the settings"), "{error}");
    }

    #[tokio::test]
    async fn the_tree_and_the_columns_come_without_a_query() {
        let (provider, log) = connected(|received| {
            let line = received.line.as_str();
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else if line.contains("/datasets?") && line.contains("pageToken=2") {
                Answer::json(
                    200,
                    json!({ "datasets": [{ "datasetReference": { "datasetId": "web" } }] }),
                )
            } else if line.contains("/datasets?") {
                Answer::json(
                    200,
                    json!({
                        "nextPageToken": "2",
                        "datasets": [{ "datasetReference": { "datasetId": "sales" } }],
                    }),
                )
            } else if line.contains("/tables?") {
                Answer::json(
                    200,
                    json!({ "tables": [
                        { "type": "TABLE", "tableReference": { "tableId": "orders" } },
                        { "type": "MATERIALIZED_VIEW", "tableReference": { "tableId": "paid" } },
                    ] }),
                )
            } else {
                Answer::json(
                    200,
                    json!({
                        "type": "TABLE",
                        "schema": { "fields": [
                            { "name": "id", "type": "INTEGER", "mode": "REQUIRED" },
                            { "name": "day", "type": "DATE", "defaultValueExpression": "CURRENT_DATE()" },
                        ] },
                        "timePartitioning": { "type": "DAY", "field": "day" },
                        "clustering": { "fields": ["id"] },
                        "tableConstraints": {
                            "primaryKey": { "columns": ["id"] },
                            "foreignKeys": [{
                                "name": "of_user",
                                "referencedTable": { "tableId": "users" },
                                "columnReferences": [
                                    { "referencingColumn": "id", "referencedColumn": "user_id" },
                                ],
                            }, {
                                "name": "of_city",
                                "referencedTable": { "datasetId": "geo", "tableId": "cities" },
                                "columnReferences": [
                                    { "referencingColumn": "city", "referencedColumn": "id" },
                                ],
                            }, {
                                "name": "of_rate",
                                "referencedTable": {
                                    "projectId": "elsewhere",
                                    "datasetId": "bank",
                                    "tableId": "rates",
                                },
                                "columnReferences": [
                                    { "referencingColumn": "rate", "referencedColumn": "id" },
                                ],
                            }],
                        },
                    }),
                )
            })
        })
        .await;
        let databases: Vec<String> = provider
            .list_databases()
            .await
            .expect("the datasets")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert_eq!(databases, ["sales", "web"]);
        assert_eq!(
            provider.list_views("sales").await.expect("the views"),
            ["paid"]
        );
        let columns = provider
            .describe_table("sales", "orders")
            .await
            .expect("the columns");
        assert_eq!(columns[0].column_key, None);
        assert!(!columns[0].is_nullable && columns[1].is_nullable);
        assert_eq!(columns[0].extra, "clustering, primary key, not enforced");
        assert_eq!(columns[1].extra, "partitioning");
        assert_eq!(columns[1].default_value.as_deref(), Some("CURRENT_DATE()"));
        let keys = provider
            .list_foreign_keys("sales", "orders")
            .await
            .expect("the keys");
        assert_eq!(keys[0].to_table, "users");
        assert_eq!(keys[0].to_column, "user_id");
        let between = provider
            .list_keys_between_tables("sales")
            .await
            .expect("the keys of the dataset");
        assert_eq!(between[0].from_table, "orders");
        let ends: Vec<(&str, &str)> = between
            .iter()
            .take(3)
            .map(|key| (key.to_database.as_str(), key.to_table.as_str()))
            .collect();
        assert_eq!(
            ends,
            [
                ("sales", "users"),
                ("geo", "cities"),
                ("elsewhere.bank", "rates")
            ]
        );
        assert_eq!(
            between[0].columns,
            [("id".to_string(), "user_id".to_string())]
        );
        assert!(lines(&log).iter().all(|line| line.starts_with("GET ")));
    }

    #[tokio::test]
    async fn the_datasets_of_another_project_are_named_with_it() {
        let (config, _) = serve(DatabaseDriver::BigQuery, |received| {
            Some(if is_a_dry_run(received) {
                estimated("SELECT")
            } else {
                Answer::json(
                    200,
                    json!({ "datasets": [{ "datasetReference": { "datasetId": "samples" } }] }),
                )
            })
        })
        .await;
        let provider = BigQueryProvider::connect(&ConnectionConfig {
            database: Some("public-data".to_string()),
            billing_project: Some("shop-project".to_string()),
            ..config
        })
        .await
        .expect("the provider connects");
        let databases = provider.list_databases().await.expect("the datasets");
        assert_eq!(databases[0].name, "public-data.samples");
        assert_eq!(
            provider
                .table("public-data.samples", "words")
                .expect("a name"),
            "`public-data`.`samples`.`words`"
        );
    }

    fn service_account(address: &str) -> String {
        json!({
            "type": "service_account",
            "project_id": "shop-project",
            "private_key_id": "key-1",
            "private_key": PLAIN_KEY,
            "client_email": "reader@shop-project.iam.example.com",
            "token_uri": format!("{address}/token"),
        })
        .to_string()
    }

    /// Gives a token to whoever asks, and answers whoever has one.
    fn with_tokens(received: &Received) -> Option<Answer> {
        Some(if received.line == "POST /token" {
            let token = if received.body.contains("refresh_token=") {
                "user-token"
            } else {
                "service-token"
            };
            Answer::json(200, json!({ "access_token": token, "expires_in": 3600 }))
        } else if received.header("authorization").is_some() {
            estimated("SELECT")
        } else {
            Answer::json(401, json!({ "error": { "message": "no token" } }))
        })
    }

    #[tokio::test]
    async fn a_service_account_signs_for_its_token_once() {
        let (config, log) = serve(DatabaseDriver::BigQuery, with_tokens).await;
        let address = format!("http://127.0.0.1:{}", config.port);
        let provider = BigQueryProvider::connect(&ConnectionConfig {
            password: service_account(&address),
            ..config
        })
        .await
        .expect("the provider connects");
        provider.ping().await.expect("and answers again");
        let log = log.lock().expect("the log");
        let tokens: Vec<&Received> = log
            .iter()
            .filter(|received| received.line == "POST /token")
            .collect();
        assert_eq!(tokens.len(), 1);
        let assertion = tokens[0]
            .body
            .split_once("&assertion=")
            .expect("an assertion")
            .1;
        let claims = verified_claims(assertion);
        assert_eq!(claims["iss"], "reader@shop-project.iam.example.com");
        assert_eq!(claims["aud"], format!("{address}/token"));
        assert_eq!(claims["scope"], SCOPE);
        assert_eq!(log[1].line, format!("POST {EMULATED}/jobs"));
        assert_eq!(log[1].header("authorization"), Some("Bearer service-token"));
        assert_eq!(log[1].header("x-goog-user-project"), None);
    }

    #[tokio::test]
    async fn the_default_credentials_of_a_user_are_refreshed() {
        let (config, log) = serve(DatabaseDriver::BigQuery, with_tokens).await;
        let file = tempfile::NamedTempFile::new().expect("a file");
        let credentials = json!({
            "type": "authorized_user",
            "client_id": "client",
            "client_secret": "a secret",
            "refresh_token": "1//refresh",
            "quota_project_id": "shop-project",
            "token_uri": format!("http://127.0.0.1:{}/token", config.port),
        });
        std::fs::write(file.path(), credentials.to_string()).expect("the file is written");
        BigQueryProvider::connect(&ConnectionConfig {
            credentials_path: Some(file.path().to_string_lossy().into_owned()),
            ..config
        })
        .await
        .expect("the provider connects");
        let log = log.lock().expect("the log");
        assert_eq!(
            log[0].body,
            "grant_type=refresh_token&client_id=client&client_secret=a%20secret&refresh_token=1%2F%2Frefresh"
        );
        assert_eq!(log[1].header("authorization"), Some("Bearer user-token"));
        assert_eq!(log[1].header("x-goog-user-project"), Some("shop-project"));
    }

    #[test]
    fn credentials_that_cannot_be_used_are_refused_without_being_quoted() {
        let problem = |text: &str| {
            let Err(error) = Credentials::from_json(text) else {
                panic!("the credentials are refused");
            };
            format!("{error:#}")
        };
        assert!(!problem("{ \"private_key\": \"secret").contains("secret"));
        assert!(problem("{ \"type\": \"external_account\" }").contains("external_account"));
        assert!(problem("{ \"type\": \"authorized_user\" }").contains("`client_id`"));
        assert!(problem(&service_account("http://tokens.example.com")).contains("without TLS"));
    }

    /// The credentials come from `BIGQUERY_TEST_CREDENTIALS`, a path, or from where
    /// `gcloud` leaves them. With `BIGQUERY_TEST_HOST` and `BIGQUERY_TEST_PORT` it
    /// runs against an emulator. The billed bytes stay under the least there is.
    #[tokio::test]
    #[ignore]
    async fn a_real_project_answers() {
        let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let emulator = setting("BIGQUERY_TEST_HOST");
        let config = ConnectionConfig {
            driver: DatabaseDriver::BigQuery,
            ssl_mode: if emulator.is_some() {
                SslMode::Disabled
            } else {
                SslMode::VerifyFull
            },
            host: emulator.unwrap_or_else(|| DatabaseDriver::BigQuery.default_host().to_string()),
            port: setting("BIGQUERY_TEST_PORT")
                .and_then(|port| port.parse().ok())
                .unwrap_or(443),
            username: String::new(),
            password: String::new(),
            database: Some(setting("BIGQUERY_TEST_PROJECT").expect("BIGQUERY_TEST_PROJECT is set")),
            credentials_path: setting("BIGQUERY_TEST_CREDENTIALS"),
            billing_cap_gibibytes: 1,
            ..ConnectionConfig::default()
        };
        let provider = BigQueryProvider::connect(&config)
            .await
            .expect("the project lets the account in");
        let result = provider
            .execute_read_only(
                "",
                "SELECT 9007199254740993 AS a, NUMERIC '1.50' AS b, TIMESTAMP '2021-01-28 22:09:37.123456+00' AS c, DATE '2019-03-27' AS d, [STRUCT('x' AS sku, 2 AS count)] AS e, CAST(NULL AS STRING) AS f",
            )
            .await
            .expect("a result");
        assert_eq!(
            cells(&result.rows[0]),
            [
                Some("9007199254740993"),
                Some("1.5"),
                Some("2021-01-28 22:09:37.123456 UTC"),
                Some("2019-03-27"),
                Some("[{\"sku\":\"x\",\"count\":2}]"),
                None,
            ]
        );
        let mut sink = CollectedRows::default();
        let written = provider
            .execute_query_streaming(
                "",
                "SELECT n FROM UNNEST(GENERATE_ARRAY(1, 25000)) AS n",
                &mut sink,
            )
            .await
            .expect("every page comes");
        assert_eq!(written, 25_000);
        let refused = provider.execute_read_only("", "CREATE SCHEMA nope").await;
        assert!(refused.is_err());
        let plan = provider
            .execute_query("", "EXPLAIN SELECT 1")
            .await
            .expect("a dry run");
        assert!(!plan.rows.is_empty());
        for database in provider
            .list_databases()
            .await
            .expect("the datasets")
            .iter()
            .take(3)
        {
            for table in provider
                .list_tables(&database.name)
                .await
                .expect("the tables")
                .iter()
                .take(3)
            {
                let columns = provider
                    .describe_table(&database.name, &table.name)
                    .await
                    .expect("the columns");
                assert!(!columns.is_empty());
            }
        }
    }
}
