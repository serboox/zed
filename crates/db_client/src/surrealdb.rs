use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::StreamExt as _;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, HeaderValue};
use serde_json::{Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::document_rows::{DocumentStream, Fields, TableBuilder, cell_text};
use crate::http_api::{ReplyTooLarge, base_url, build_client, read_body, read_body_up_to};
use crate::provider::{DbProvider, RowSink};
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, IndexInfo, ProcedureInfo,
    ProcedureKind, QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo, UserInfo,
};
use crate::surrealql::{self, Definition, alternatives, argument_of};

/// How many records of a table without a schema are read to learn its fields.
const SAMPLE_SIZE: usize = 100;
const SAMPLE_TIMEOUT: &str = "10s";
const TABLES_IN_A_REQUEST: usize = 25;
const NAMESPACES_AT_A_TIME: usize = 4;
const VALUE_COLUMN: &str = "value";
/// The server puts a whole result into one JSON text, which is several times as large
/// once it is read.
const LARGEST_REPLY: usize = 64 * 1024 * 1024;
const FIRST_PAGE_OF_AN_EXPORT: usize = 1_000;
const LARGEST_PAGE_OF_AN_EXPORT: usize = 50_000;
const BYTES_IN_A_PAGE: usize = 8 * 1024 * 1024;
const PAGE_GROWTH: usize = 8;

/// The columns of a result and its rows.
type Table = (Vec<String>, Vec<Vec<Option<String>>>);
/// The namespace and the database a request runs in.
type Place = (Option<String>, Option<String>);

/// The types a sample is asked about, in the order the server is asked.
const SAMPLED_TYPES: &[&str] = &[
    "none", "null", "bool", "int", "float", "decimal", "string", "datetime", "duration", "uuid",
    "record", "bytes", "geometry", "array", "object",
];

/// Transactions that the server itself keeps from writing came with this version.
const FIRST_WITH_READ_ONLY_TRANSACTIONS: u32 = 4;
const FIRST_WITH_EXPLAIN_STATEMENT: u32 = 3;

/// The entry of the tree for one database: `namespace/database`.
pub(crate) fn database_name(namespace: &str, database: &str) -> String {
    let part = |name: &str| {
        if name.contains(['/', '`']) {
            DatabaseDriver::SurrealDb.quote_identifier(name)
        } else {
            name.to_string()
        }
    };
    format!("{}/{}", part(namespace), part(database))
}

/// The namespace of an entry and its database. A name typed by hand may be a
/// namespace alone.
pub(crate) fn split_database_name(name: &str) -> (String, Option<String>) {
    let name = name.trim();
    let mut is_quoted = false;
    let mut is_escaped = false;
    let slash = name.char_indices().find_map(|(index, character)| {
        if is_escaped {
            is_escaped = false;
        } else if is_quoted && character == '\\' {
            is_escaped = true;
        } else if character == '`' {
            is_quoted = !is_quoted;
        } else if character == '/' && !is_quoted {
            return Some(index);
        }
        None
    });
    let (namespace, database) = match slash {
        Some(slash) => (
            name.get(..slash).unwrap_or_default(),
            name.get(slash + 1..).unwrap_or_default(),
        ),
        None => (name, ""),
    };
    let database = surrealql::unquoted(database.trim());
    (
        surrealql::unquoted(namespace.trim()),
        (!database.is_empty()).then_some(database),
    )
}

/// The answer to one statement of a request.
#[derive(Debug)]
struct Reply {
    result: Value,
    time: String,
    error: Option<String>,
}

fn replies_of(body: Value) -> Result<Vec<Reply>> {
    let Value::Array(replies) = body else {
        anyhow::bail!("SurrealDB answered with something that is not a list of results");
    };
    Ok(replies
        .into_iter()
        .map(|mut reply| {
            let result = reply.get_mut("result").map(Value::take).unwrap_or_default();
            let time = reply
                .get("time")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let has_failed = reply.get("status").and_then(Value::as_str) == Some("ERR");
            Reply {
                error: has_failed.then(|| match &result {
                    Value::String(message) => message.clone(),
                    other => other.to_string(),
                }),
                result,
                time,
            }
        })
        .collect())
}

/// What the server says about a request it did not run at all.
fn refusal_message(body: &str) -> String {
    let reply: Value = serde_json::from_str(body).unwrap_or_default();
    ["information", "message", "description", "details"]
        .into_iter()
        .find_map(|name| reply.get(name)?.as_str())
        .unwrap_or(body)
        .trim()
        .chars()
        .take(2000)
        .collect()
}

fn major_version(answer: &str) -> Option<u32> {
    let number = answer
        .trim()
        .trim_matches('"')
        .trim_start_matches(|character: char| !character.is_ascii_digit());
    number.split('.').next()?.parse().ok()
}

fn bookkeeping(word: &str) -> bool {
    matches!(word, "BEGIN" | "COMMIT" | "CANCEL")
}

/// Pairs the replies with the statements they answer. Before version 3 the server
/// says nothing about `BEGIN` and `COMMIT`.
fn answered(sql: &str, replies: Vec<Reply>) -> Vec<(String, &str, Reply)> {
    let mut statements = surrealql::statement_texts(sql);
    if statements.len() != replies.len() {
        statements.retain(|(word, _)| !bookkeeping(word));
    }
    let names_are_known = statements.len() == replies.len();
    let mut statements = statements.into_iter();
    replies
        .into_iter()
        .map(|reply| {
            let (word, text) = statements
                .next()
                .filter(|_| names_are_known)
                .unwrap_or_default();
            (word, text, reply)
        })
        .collect()
}

/// Whether the message only says that another statement of the transaction failed.
fn is_an_echo(message: &str) -> bool {
    message.starts_with("The query was not executed due to")
}

/// Columns and rows of what a request returned. The result of its only statement as
/// it is, and a row per statement where several have something to show.
fn table_of(sql: &str, replies: Vec<Reply>) -> Result<Table> {
    let mut answers = successful_answers(sql, replies)?;
    let shows_something = |(word, _, reply): &(String, &str, Reply)| {
        !matches!(word.as_str(), "LET" | "USE") && !reply.result.is_null()
    };
    let shown = answers
        .iter()
        .filter(|answer| shows_something(answer))
        .count();
    if shown <= 1 {
        let result = answers
            .into_iter()
            .find(shows_something)
            .map(|(_, _, reply)| reply.result);
        return Ok(rows_of(result.unwrap_or_default()));
    }
    answers.retain(|(word, _, _)| !matches!(word.as_str(), "LET" | "USE"));
    let rows = answers
        .into_iter()
        .map(|(_, text, reply)| {
            vec![
                Some(text.to_string()),
                Some(reply.time),
                cell_text(reply.result),
            ]
        })
        .collect();
    let columns = ["statement", "time", "result"].map(str::to_string);
    Ok((columns.to_vec(), rows))
}

/// What there is to show for each statement, or the error of the one that failed.
fn successful_answers(sql: &str, replies: Vec<Reply>) -> Result<Vec<(String, &str, Reply)>> {
    let is_a_transaction = surrealql::statement_texts(sql)
        .iter()
        .any(|(word, _)| word == "BEGIN");
    let answers: Vec<(String, &str, Reply)> = answered(sql, replies)
        .into_iter()
        .filter(|(word, _, reply)| !bookkeeping(word) || reply.error.is_some())
        .collect();
    check_answers(&answers, is_a_transaction)?;
    Ok(answers)
}

fn check_answers(answers: &[(String, &str, Reply)], is_a_transaction: bool) -> Result<()> {
    let failed: Vec<(usize, &str)> = answers
        .iter()
        .enumerate()
        .filter_map(|(index, (_, _, reply))| Some((index + 1, reply.error.as_deref()?)))
        .collect();
    let Some((_, any_message)) = failed.first() else {
        return Ok(());
    };
    if answers.len() == 1 {
        anyhow::bail!("{any_message}");
    }
    let mut lines: Vec<String> = failed
        .iter()
        .filter(|(_, message)| !is_an_echo(message))
        .map(|(number, message)| format!("Statement {number} of {}: {message}", answers.len()))
        .collect();
    if lines.is_empty() {
        lines.push(any_message.to_string());
    }
    if is_a_transaction {
        lines.push("The transaction was not kept.".to_string());
    } else if failed.len() < answers.len() {
        lines.push("The other statements were run.".to_string());
    }
    anyhow::bail!("{}", lines.join("\n"))
}

fn rows_of(result: Value) -> Table {
    let values = match result {
        Value::Null => return (Vec::new(), Vec::new()),
        Value::Array(values) => values,
        // The plan of a query is a text of many lines.
        Value::String(text) if text.contains('\n') => text
            .lines()
            .map(|line| Value::String(line.to_string()))
            .collect(),
        other => vec![other],
    };
    let mut table = TableBuilder::default();
    if values.iter().any(|value| value.get("id").is_some()) {
        table.position("id");
    }
    for value in values {
        table.push(fields_of(value));
    }
    table.finish()
}

fn fields_of(value: Value) -> Fields {
    match value {
        Value::Object(fields) => fields.into_iter().collect(),
        other => vec![(VALUE_COLUMN.to_string(), other)],
    }
}

/// How many records to ask for next, going by how large the last ones were.
fn next_page_size(size: usize, records: usize, bytes: usize) -> usize {
    let average = (bytes / records.max(1)).max(1);
    (BYTES_IN_A_PAGE / average)
        .min(size.saturating_mul(PAGE_GROWTH))
        .clamp(1, LARGEST_PAGE_OF_AN_EXPORT)
}

/// Says what to do about a reply that was too large to be read.
fn with_advice(error: anyhow::Error, sql: &str) -> anyhow::Error {
    if !error.is::<ReplyTooLarge>() {
        return error;
    }
    error.context(if surrealql::check_reads_only(sql).is_err() {
        "The statement was run, but it returns too much to be shown. With RETURN NONE it returns nothing"
    } else if surrealql::has_clause(sql, "ORDER") {
        "The result is too large. Add a LIMIT or select fewer fields; an export without ORDER BY is read a page at a time and may have any size"
    } else {
        "The result is too large. Add a LIMIT or select fewer fields"
    })
}

/// The definitions of one group, in the order of their names: `tables`, `fields`.
fn definitions(information: &Value, group: &str) -> Vec<(String, String)> {
    let mut definitions: Vec<(String, String)> = information
        .get(group)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, definition)| Some((name.clone(), definition.as_str()?.to_string())))
        .collect();
    definitions.sort();
    definitions
}

/// Fields that hold a link to a record of another table.
fn links_of(information: &Value) -> Vec<FkInfo> {
    let mut links = Vec::new();
    for (name, definition) in definitions(information, "fields") {
        let name = surrealql::unquoted(&name);
        for alternative in alternatives(&Definition::read(&definition).kind) {
            for target in argument_of(&alternative, "record")
                .into_iter()
                .flat_map(alternatives)
            {
                links.push(FkInfo {
                    name: name.clone(),
                    from_column: name.clone(),
                    to_table: surrealql::unquoted(&target),
                    to_column: "id".to_string(),
                });
            }
        }
    }
    links
}

/// The types of the fields a sample found, in the order they were met.
#[derive(Debug, Default)]
struct Sample {
    fields: Vec<(String, Vec<&'static str>)>,
}

impl Sample {
    fn note(&mut self, field: &str, kind: &'static str) {
        let position = match self.fields.iter().position(|(name, _)| name == field) {
            Some(position) => position,
            None => {
                self.fields.push((field.to_string(), Vec::new()));
                self.fields.len() - 1
            }
        };
        if let Some((_, kinds)) = self.fields.get_mut(position)
            && !kinds.contains(&kind)
        {
            kinds.push(kind);
        }
    }

    /// Reads rows of `[field, [is it none, is it null, ...]]`.
    fn from_answers(rows: &Value) -> Option<Self> {
        let rows = rows.as_array()?;
        let mut sample = Self::default();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for row in rows {
            for field in row.as_array()? {
                let name = field.get(0)?.as_str()?;
                let kind = field
                    .get(1)?
                    .as_array()?
                    .iter()
                    .position(|answer| answer.as_bool() == Some(true))
                    .and_then(|position| SAMPLED_TYPES.get(position).copied())
                    .unwrap_or("any");
                sample.note(name, kind);
                *seen.entry(name.to_string()).or_default() += 1;
            }
        }
        sample.note_missing(&seen, rows.len());
        Some(sample)
    }

    /// Reads plain records, where a date and a record link look like strings.
    fn from_records(records: &Value) -> Self {
        let mut sample = Self::default();
        let records = records.as_array().map(Vec::as_slice).unwrap_or_default();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (name, value) in records.iter().filter_map(Value::as_object).flatten() {
            let kind = match value {
                Value::Null => "null",
                Value::Bool(_) => "bool",
                Value::Number(number) if number.is_f64() => "float",
                Value::Number(_) => "int",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
                // Taken for a string, an edit would turn a date into one.
                Value::String(_) => "unknown",
            };
            sample.note(name, kind);
            *seen.entry(name.clone()).or_default() += 1;
        }
        sample.note_missing(&seen, records.len());
        sample
    }

    fn note_missing(&mut self, seen: &HashMap<String, usize>, count: usize) {
        for (name, kinds) in &mut self.fields {
            if seen.get(name).copied().unwrap_or_default() < count && !kinds.contains(&"none") {
                kinds.push("none");
            }
        }
    }
}

fn column(name: &str, kind: &str, extra: &str) -> ColumnInfo {
    let is_nullable = alternatives(kind)
        .iter()
        .any(|alternative| matches!(alternative.as_str(), "none" | "null" | "any"));
    ColumnInfo {
        name: name.to_string(),
        data_type: kind.to_string(),
        is_nullable,
        column_key: None,
        default_value: None,
        extra: extra.to_string(),
    }
}

/// The columns of a table: its id, the fields it defines, and those that only its
/// records have.
fn columns_of(table: &str, information: &Value, sample: &Sample) -> Vec<ColumnInfo> {
    let sampled_kind = |name: &str| {
        sample
            .fields
            .iter()
            .find(|(sampled, _)| sampled == name)
            .map(|(_, kinds)| kinds.join(" | "))
    };
    let mut columns = vec![ColumnInfo {
        column_key: Some("PRI".to_string()),
        ..column("id", &format!("record<{table}>"), "")
    }];
    for (name, definition) in definitions(information, "fields") {
        // `tags.*` is the type of the items of `tags`.
        if name == "id" || name.contains('*') {
            continue;
        }
        let name = surrealql::unquoted(&name);
        let definition = Definition::read(&definition);
        let kind = if matches!(definition.kind.as_str(), "" | "any") {
            sampled_kind(&name).unwrap_or_else(|| "any".to_string())
        } else {
            definition.kind
        };
        let mut extra = Vec::new();
        if definition.is_readonly {
            extra.push("READONLY".to_string());
        }
        if let Some(value) = definition.value {
            extra.push(format!("VALUE {value}"));
        }
        columns.push(ColumnInfo {
            default_value: definition.default,
            ..column(&name, &kind, &extra.join(" "))
        });
    }
    for (name, kinds) in &sample.fields {
        if !columns.iter().any(|column| column.name == *name) {
            columns.push(column(name, &kinds.join(" | "), "found in a sample"));
        }
    }
    columns
}

pub struct SurrealDbProvider {
    client: reqwest::Client,
    base_url: String,
    username: String,
    password: String,
    /// What the connection's settings name, `namespace/database`.
    default_database: String,
    version: Option<u32>,
    /// Lives for an hour unless the server's administrator chose otherwise.
    token: Mutex<Option<String>>,
    largest_reply: usize,
}

impl SurrealDbProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut provider = Self {
            client: build_client(config)?,
            base_url: base_url(config),
            username: config.username.trim().to_string(),
            password: config.password.clone(),
            default_database: config.database.clone().unwrap_or_default(),
            version: None,
            token: Mutex::new(None),
            largest_reply: LARGEST_REPLY,
        };
        provider.version = provider
            .read_version()
            .await
            .context("Failed to connect to SurrealDB")?;
        if provider.version == Some(1) {
            anyhow::bail!("SurrealDB 1 is not supported: version 2 or later is needed");
        }
        provider
            .sign_in()
            .await
            .context("Failed to sign in to SurrealDB")?;
        provider
            .ping()
            .await
            .context("Failed to connect to SurrealDB")?;
        Ok(provider)
    }

    fn lock_token(&self) -> MutexGuard<'_, Option<String>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `None` where the server keeps its version to itself.
    async fn read_version(&self) -> Result<Option<u32>> {
        let response = self
            .client
            .get(format!("{}/version", self.base_url))
            .send()
            .await
            .context("HTTP request to SurrealDB failed")?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let body = read_body(response).await?;
        Ok(major_version(&String::from_utf8_lossy(&body)))
    }

    /// Gets a token. A user belongs to the whole server, to a namespace or to a
    /// database, and the server has to be told which; the settings do not say it, so
    /// each is tried.
    async fn sign_in(&self) -> Result<()> {
        if self.username.is_empty() {
            let token = Some(self.password.trim().to_string()).filter(|token| !token.is_empty());
            *self.lock_token() = token;
            return Ok(());
        }
        let (namespace, database) = split_database_name(&self.default_database);
        let mut levels = vec![json!({ "user": self.username, "pass": self.password })];
        if !namespace.is_empty() {
            levels.push(json!({ "user": self.username, "pass": self.password, "ns": namespace }));
            if let Some(database) = database {
                levels.push(json!({
                    "user": self.username,
                    "pass": self.password,
                    "ns": namespace,
                    "db": database,
                }));
            }
        }
        let mut refused = String::new();
        for level in levels {
            let response = self
                .client
                .post(format!("{}/signin", self.base_url))
                .header(ACCEPT, "application/json")
                .body(level.to_string())
                .send()
                .await
                .context("HTTP request to SurrealDB failed")?;
            let status = response.status();
            let body = read_body(response).await?;
            let body = String::from_utf8_lossy(&body);
            if status.is_success() {
                let reply: Value =
                    serde_json::from_str(&body).context("The reply of SurrealDB is not JSON")?;
                let token = reply
                    .get("token")
                    .and_then(Value::as_str)
                    .context("SurrealDB gave no token")?;
                *self.lock_token() = Some(token.to_string());
                return Ok(());
            }
            let is_about_the_password = matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            );
            refused = refusal_message(&body);
            if !is_about_the_password {
                anyhow::bail!("SurrealDB answered with {status}: {refused}");
            }
        }
        anyhow::bail!("the user name or the password was refused: {refused}")
    }

    fn place(&self, database: &str) -> Place {
        let database = if database.trim().is_empty() {
            &self.default_database
        } else {
            database
        };
        let (namespace, database) = split_database_name(database);
        (Some(namespace).filter(|name| !name.is_empty()), database)
    }

    async fn send(&self, place: &Place, sql: &str) -> Result<(StatusCode, Vec<u8>)> {
        let mut request = self
            .client
            .post(format!("{}/sql", self.base_url))
            .header(ACCEPT, "application/json")
            .body(sql.to_string());
        for (header, name) in [("Surreal-NS", &place.0), ("Surreal-DB", &place.1)] {
            if let Some(name) = name {
                let value = HeaderValue::from_str(name).with_context(|| {
                    format!("`{name}` has characters that cannot be sent in a header")
                })?;
                request = request.header(header, value);
            }
        }
        let token = self.lock_token().clone();
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .context("HTTP request to SurrealDB failed")?;
        let status = response.status();
        let body = read_body_up_to(response, self.largest_reply).await?;
        Ok((status, body))
    }

    async fn run(&self, place: &Place, sql: &str) -> Result<Vec<Reply>> {
        Ok(self.run_and_measure(place, sql).await?.0)
    }

    /// The replies, and how many bytes they took.
    async fn run_and_measure(&self, place: &Place, sql: &str) -> Result<(Vec<Reply>, usize)> {
        let (mut status, mut body) = self.send(place, sql).await?;
        // The token has run out. Nothing was run, so the request can be sent again.
        if status == StatusCode::UNAUTHORIZED && !self.username.is_empty() {
            self.sign_in().await?;
            (status, body) = self.send(place, sql).await?;
        }
        if status == StatusCode::PAYLOAD_TOO_LARGE {
            anyhow::bail!(
                "the request is larger than the server takes, 1 MiB unless its settings say otherwise"
            );
        }
        if !status.is_success() {
            let message = refusal_message(&String::from_utf8_lossy(&body));
            // A statement that cannot be read is the reader's, not the connection's.
            if status == StatusCode::BAD_REQUEST && !message.is_empty() {
                anyhow::bail!("{message}");
            }
            anyhow::bail!("SurrealDB answered with {status}: {message}");
        }
        let replies = replies_of(
            serde_json::from_slice(&body).context("The reply of SurrealDB is not JSON")?,
        )?;
        Ok((replies, body.len()))
    }

    /// The result of the last statement of a request of our own.
    async fn result(&self, place: &Place, sql: &str) -> Result<Value> {
        let mut last = Value::Null;
        for reply in self.run(place, sql).await? {
            if let Some(error) = reply.error {
                anyhow::bail!("{error}");
            }
            last = reply.result;
        }
        Ok(last)
    }

    async fn database_information(&self, database: &str) -> Result<Value> {
        let place = self.place(database);
        if place.1.is_none() {
            anyhow::bail!(
                "`{database}` does not name a database; write it as `namespace/database`"
            );
        }
        self.result(&place, "INFO FOR DB")
            .await
            .with_context(|| format!("Failed to read the definitions of {database}"))
    }

    async fn table_information(&self, database: &str, table: &str) -> Result<Value> {
        let name = DatabaseDriver::SurrealDb.quote_identifier(table);
        self.result(&self.place(database), &format!("INFO FOR TABLE {name}"))
            .await
            .with_context(|| format!("Failed to read the definition of {table}"))
    }

    fn sample_query(&self, table: &str) -> String {
        let separator = if self.version == Some(2) { "::" } else { "_" };
        let questions: Vec<String> = SAMPLED_TYPES
            .iter()
            .map(|kind| format!("type::is{separator}{kind}($field[1])"))
            .collect();
        format!(
            "SELECT VALUE array::map(object::entries($this), |$field: any| [$field[0], [{}]]) FROM {} LIMIT {SAMPLE_SIZE} TIMEOUT {SAMPLE_TIMEOUT}",
            questions.join(", "),
            DatabaseDriver::SurrealDb.quote_identifier(table)
        )
    }

    /// The columns of each table, or why they could not be read.
    async fn describe(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<Vec<(String, Result<Vec<ColumnInfo>>)>> {
        let place = self.place(database);
        let mut described = Vec::with_capacity(tables.len());
        for tables in tables.chunks(TABLES_IN_A_REQUEST) {
            let statements: Vec<String> = tables
                .iter()
                .map(|table| {
                    format!(
                        "INFO FOR TABLE {}; {}",
                        DatabaseDriver::SurrealDb.quote_identifier(table),
                        self.sample_query(table)
                    )
                })
                .collect();
            let mut replies = self.run(&place, &statements.join(";\n")).await?.into_iter();
            for table in tables {
                let (Some(information), Some(sampled)) = (replies.next(), replies.next()) else {
                    anyhow::bail!("SurrealDB answered fewer statements than it was sent");
                };
                if let Some(error) = information.error {
                    described.push((table.clone(), Err(anyhow::anyhow!("{error}"))));
                    continue;
                }
                let sample = match sampled.error {
                    None => Sample::from_answers(&sampled.result),
                    Some(error) => {
                        log::info!("could not ask for the types in {table}: {error}");
                        None
                    }
                };
                let sample = match sample {
                    Some(sample) => sample,
                    None => self.plain_sample(&place, table).await,
                };
                described.push((
                    table.clone(),
                    Ok(columns_of(table, &information.result, &sample)),
                ));
            }
        }
        Ok(described)
    }

    /// A table whose records cannot be read still has the fields it defines.
    async fn plain_sample(&self, place: &Place, table: &str) -> Sample {
        let query = format!(
            "SELECT * FROM {} LIMIT {SAMPLE_SIZE} TIMEOUT {SAMPLE_TIMEOUT}",
            DatabaseDriver::SurrealDb.quote_identifier(table)
        );
        match self.result(place, &query).await {
            Ok(records) => Sample::from_records(&records),
            Err(error) => {
                log::warn!("could not read a sample of {table}: {error:#}");
                Sample::default()
            }
        }
    }

    async fn run_table(&self, database: &str, sql: &str) -> Result<Table> {
        self.ask_for_a_table(database, sql)
            .await
            .map_err(|error| with_advice(error, sql))
    }

    async fn ask_for_a_table(&self, database: &str, sql: &str) -> Result<Table> {
        let statements = surrealql::statement_texts(sql);
        // Nothing but a comment, which is no reason to ask the server.
        if statements.is_empty() {
            return Ok(Table::default());
        }
        if statements.iter().all(|(word, _)| word == "USE") {
            anyhow::bail!(
                "`USE` has no effect on the next request: every one is sent with the database chosen for the console. Choose another one there"
            );
        }
        let explained = self
            .version
            .is_some_and(|version| version < FIRST_WITH_EXPLAIN_STATEMENT)
            .then(|| surrealql::explain_as_a_clause(sql))
            .flatten();
        let sql = explained.as_deref().unwrap_or(sql);
        let replies = self.run(&self.place(database), sql).await?;
        table_of(sql, replies)
    }

    /// The first rows of a result, which is asked for no more than that where the
    /// statement can say so.
    async fn run_for_the_grid(&self, database: &str, sql: &str) -> Result<Table> {
        let page = surrealql::page(sql, MAX_RESULT_ROWS, 0);
        self.run_table(database, page.as_deref().unwrap_or(sql))
            .await
    }

    fn has_read_only_transactions(&self) -> bool {
        self.version
            .is_some_and(|version| version >= FIRST_WITH_READ_ONLY_TRANSACTIONS)
    }

    async fn run_reads(&self, database: &str, sql: &str) -> Result<Table> {
        surrealql::check_reads_only(sql)?;
        if self.has_read_only_transactions() {
            return self
                .ask_for_a_table(database, &in_a_read_only_transaction(sql))
                .await
                .map_err(|error| with_advice(error, sql));
        }
        self.run_table(database, sql).await
    }

    /// Writes a whole result, a page at a time where the statement can be paged. The
    /// records come in the order of their ids then, which stays the same from one
    /// request to the next. An order of the reader's own may leave some of them equal,
    /// and those could change places between two pages.
    async fn export(
        &self,
        database: &str,
        sql: &str,
        reads_only: bool,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        if reads_only {
            surrealql::check_reads_only(sql)?;
        }
        let can_be_paged =
            surrealql::page(sql, 1, 0).is_some() && !surrealql::has_clause(sql, "ORDER");
        if !can_be_paged {
            let table = if reads_only {
                self.run_reads(database, sql).await?
            } else {
                self.run_table(database, sql).await?
            };
            return write_table(table, sink);
        }
        let place = self.place(database);
        let mut stream: Option<DocumentStream> = None;
        let mut size = FIRST_PAGE_OF_AN_EXPORT;
        let mut largest_size = LARGEST_PAGE_OF_AN_EXPORT;
        let mut offset = 0;
        loop {
            let page = surrealql::page(sql, size, offset)
                .context("The statement cannot be read a page at a time")?;
            let page = if reads_only && self.has_read_only_transactions() {
                in_a_read_only_transaction(&page)
            } else {
                page
            };
            let (replies, bytes) = match self.run_and_measure(&place, &page).await {
                Err(error) if size > 1 && error.is::<ReplyTooLarge>() => {
                    largest_size = (size / 2).max(1);
                    size = (size / PAGE_GROWTH).max(1);
                    continue;
                }
                answer => answer.map_err(|error| with_advice(error, sql))?,
            };
            let records = successful_answers(&page, replies)?
                .into_iter()
                .find_map(|(_, _, reply)| match reply.result {
                    Value::Array(records) => Some(records),
                    _ => None,
                })
                .unwrap_or_default();
            let count = records.len();
            let is_last = count < size;
            let stream = stream.get_or_insert_with(|| {
                let has_ids = records.iter().any(|record| record.get("id").is_some());
                DocumentStream::new(has_ids.then(|| "id".to_string()).into_iter().collect())
            });
            stream.write_page(records.into_iter().map(fields_of).collect(), is_last, sink)?;
            if is_last {
                return Ok(stream.written);
            }
            sink.ready_for_more().await?;
            offset += count;
            size = next_page_size(size, count, bytes).min(largest_size);
        }
    }

    async fn users_of(&self, place: &Place, level: &str) -> Result<Vec<UserInfo>> {
        let (what, host) = match (level, place) {
            ("NS", (Some(namespace), _)) => ("INFO FOR NS", format!("namespace {namespace}")),
            ("DB", (Some(namespace), Some(database))) => (
                "INFO FOR DB",
                format!("database {}", database_name(namespace, database)),
            ),
            ("ROOT", _) => ("INFO FOR ROOT", "root".to_string()),
            _ => return Ok(Vec::new()),
        };
        let information = self.result(place, what).await?;
        Ok(definitions(&information, "users")
            .into_iter()
            .map(|(name, definition)| UserInfo {
                name: surrealql::unquoted(&name),
                host: host.clone(),
                grants: roles_of(&definition),
            })
            .collect())
    }
}

/// The server refuses every write in such a transaction, whatever the text looked
/// like to the check that let it through.
fn in_a_read_only_transaction(sql: &str) -> String {
    let statements: Vec<&str> = surrealql::statement_texts(sql)
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    format!("BEGIN READ ONLY;\n{};\nCOMMIT", statements.join(";\n"))
}

fn roles_of(definition: &str) -> Vec<String> {
    let Some((_, roles)) = definition.split_once(" ROLES ") else {
        return Vec::new();
    };
    let end = [" DURATION", " COMMENT", " TOKEN", " SESSION"]
        .into_iter()
        .filter_map(|clause| roles.find(clause))
        .min()
        .unwrap_or(roles.len());
    roles
        .get(..end)
        .unwrap_or_default()
        .split(',')
        .map(|role| role.trim().to_string())
        .filter(|role| !role.is_empty())
        .collect()
}

fn grid_result((columns, mut rows): Table, start: Instant) -> QueryResult {
    let rows_affected = rows.len() as u64;
    rows.truncate(MAX_RESULT_ROWS);
    QueryResult {
        columns,
        rows,
        rows_affected,
        execution_time_ms: start.elapsed().as_millis() as u64,
        timing: None,
        raw_documents: None,
    }
}

fn write_table((columns, rows): Table, sink: &mut dyn RowSink) -> Result<u64> {
    sink.write_columns(&columns)?;
    for row in &rows {
        sink.write_row(row)?;
    }
    Ok(rows.len() as u64)
}

#[async_trait]
impl DbProvider for SurrealDbProvider {
    async fn ping(&self) -> Result<()> {
        self.result(&(None, None), "RETURN 1").await?;
        Ok(())
    }

    /// Every database of every namespace. A user of one namespace or of one database
    /// is told about no more than that.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let (default_namespace, default_database) = self.place("");
        let entry = |namespace: &str, database: &str| DatabaseInfo {
            name: database_name(namespace, database),
        };
        let own_entry: Vec<DatabaseInfo> = default_namespace
            .iter()
            .zip(&default_database)
            .map(|(namespace, database)| entry(namespace, database))
            .collect();
        let namespaces = match (&default_namespace, &default_database) {
            (Some(namespace), None) => vec![namespace.clone()],
            _ => match self.result(&(None, None), "INFO FOR ROOT").await {
                Ok(information) => definitions(&information, "namespaces")
                    .into_iter()
                    .map(|(name, _)| surrealql::unquoted(&name))
                    .collect(),
                Err(error) => match &default_namespace {
                    Some(namespace) => vec![namespace.clone()],
                    None => {
                        return Err(error.context(
                            "Failed to list the namespaces; a user who is not at the root has to name one in the settings",
                        ));
                    }
                },
            },
        };
        let answers: Vec<(String, Result<Value>)> = futures::stream::iter(namespaces)
            .map(|namespace| async move {
                let information = self
                    .result(&(Some(namespace.clone()), None), "INFO FOR NS")
                    .await;
                (namespace, information)
            })
            .buffered(NAMESPACES_AT_A_TIME)
            .collect()
            .await;
        let mut databases = Vec::new();
        let mut first_problem = None;
        for (namespace, information) in answers {
            match information {
                Ok(information) => databases.extend(
                    definitions(&information, "databases")
                        .iter()
                        .map(|(name, _)| entry(&namespace, &surrealql::unquoted(name))),
                ),
                Err(error) => {
                    first_problem.get_or_insert(
                        error.context(format!("Failed to list the databases of {namespace}")),
                    );
                }
            }
        }
        if !databases.is_empty() {
            return Ok(databases);
        }
        match first_problem {
            Some(problem) if own_entry.is_empty() => Err(problem),
            _ => Ok(own_entry),
        }
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let information = self.database_information(database).await?;
        Ok(definitions(&information, "tables")
            .into_iter()
            .map(|(name, definition)| TableInfo {
                name: surrealql::unquoted(&name),
                kind: if Definition::read(&definition).is_a_view {
                    TableKind::View
                } else {
                    TableKind::Table
                },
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
        self.describe(database, &[table.to_string()])
            .await?
            .into_iter()
            .next()
            .context("SurrealDB gave no description")?
            .1
            .with_context(|| format!("Failed to describe {table}"))
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        Ok(self
            .describe(database, tables)
            .await?
            .into_iter()
            .filter_map(|(table, columns)| match columns {
                Ok(columns) => Some((table, columns)),
                Err(error) => {
                    log::warn!("could not describe {table}: {error:#}");
                    None
                }
            })
            .collect())
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let table = self
            .run_for_the_grid(database, sql)
            .await
            .context("Query execution failed")?;
        Ok(grid_result(table, start))
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        let start = Instant::now();
        surrealql::check_reads_only(query)?;
        let page = surrealql::page(query, MAX_RESULT_ROWS, 0);
        let table = self
            .run_reads(database, page.as_deref().unwrap_or(query))
            .await?;
        Ok(grid_result(table, start))
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.execute_read_only(database, sql)
            .await
            .context("Query execution failed")
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.export(database, sql, false, sink).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.export(database, sql, true, sink).await
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let database_information = self.database_information(database).await?;
        let information = self.table_information(database, table).await?;
        let own = definitions(&database_information, "tables")
            .into_iter()
            .find(|(name, _)| surrealql::unquoted(name) == table)
            .map(|(_, definition)| definition)
            .with_context(|| format!("There is no table {table} in {database}"))?;
        let mut ddl = format!("{own};\n");
        for group in ["fields", "indexes", "events"] {
            for (_, definition) in definitions(&information, group) {
                ddl.push_str(&format!("{definition};\n"));
            }
        }
        Ok(ddl)
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let information = self.database_information(database).await?;
        let (namespace, name) = self.place(database);
        let quote = |name: Option<String>| {
            DatabaseDriver::SurrealDb.quote_identifier(&name.unwrap_or_default())
        };
        let mut ddl = format!(
            "DEFINE NAMESPACE {};\nUSE NS {};\nDEFINE DATABASE {};\nUSE DB {};\n",
            quote(namespace.clone()),
            quote(namespace),
            quote(name.clone()),
            quote(name)
        );
        let mut groups: Vec<&String> = information
            .as_object()
            .into_iter()
            .flatten()
            .map(|(group, _)| group)
            .collect();
        groups.sort();
        let mut has_secrets = false;
        for group in groups {
            let found = definitions(&information, group);
            if matches!(group.as_str(), "users" | "accesses") {
                has_secrets |= !found.is_empty();
                continue;
            }
            for (_, definition) in found {
                ddl.push_str(&format!("{definition};\n"));
            }
        }
        if has_secrets {
            ddl.push_str(
                "-- Users and access methods are left out: the server hides their secrets.\n",
            );
        }
        Ok(ddl)
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let information = self.table_information(database, table).await?;
        Ok(definitions(&information, "indexes")
            .into_iter()
            .map(|(name, definition)| {
                let definition = Definition::read(&definition);
                IndexInfo {
                    name: surrealql::unquoted(&name),
                    columns: definition.fields,
                    unique: definition.is_unique,
                    index_type: definition.index_type,
                }
            })
            .collect())
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        Ok(links_of(&self.table_information(database, table).await?))
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let place = self.place(database);
        let tables = self.list_tables(database).await?;
        let mut keys = Vec::new();
        for tables in tables.chunks(TABLES_IN_A_REQUEST) {
            let statements: Vec<String> = tables
                .iter()
                .map(|table| {
                    let name = DatabaseDriver::SurrealDb.quote_identifier(&table.name);
                    format!("INFO FOR TABLE {name}")
                })
                .collect();
            let replies = self.run(&place, &statements.join(";\n")).await?;
            for (table, reply) in tables.iter().zip(replies) {
                if let Some(error) = reply.error {
                    anyhow::bail!("Failed to read the definition of {}: {error}", table.name);
                }
                let links = links_of(&reply.result);
                keys.extend(ForeignKey::within(database, &table.name, links));
            }
        }
        Ok(keys)
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let information = self.table_information(database, table).await?;
        Ok(definitions(&information, "fields")
            .into_iter()
            .filter_map(|(name, definition)| {
                Some(CheckConstraintInfo {
                    name: surrealql::unquoted(&name),
                    expression: Definition::read(&definition).assertion?,
                })
            })
            .collect())
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let information = self.table_information(database, table).await?;
        Ok(definitions(&information, "events")
            .into_iter()
            .map(|(name, definition)| TriggerInfo {
                name: surrealql::unquoted(&name),
                event: Definition::read(&definition)
                    .condition
                    .unwrap_or_else(|| "true".to_string()),
                timing: "AFTER".to_string(),
                table_name: table.to_string(),
                definition: Some(definition),
            })
            .collect())
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let information = self.database_information(database).await?;
        Ok(definitions(&information, "functions")
            .into_iter()
            .map(|(name, definition)| ProcedureInfo {
                name: if name.starts_with("fn::") {
                    name
                } else {
                    format!("fn::{name}")
                },
                kind: ProcedureKind::Function,
                definition: Some(definition),
            })
            .collect())
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        let information = self.database_information(database).await?;
        Ok(definitions(&information, "sequences")
            .into_iter()
            .map(|(name, _)| SequenceInfo {
                name: surrealql::unquoted(&name),
                current_value: None,
                increment: None,
            })
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let place = self.place("");
        let mut users = Vec::new();
        let mut first_problem = None;
        let mut has_an_answer = false;
        for level in ["ROOT", "NS", "DB"] {
            match self.users_of(&place, level).await {
                Ok(found) => {
                    has_an_answer = true;
                    users.extend(found);
                }
                Err(error) => {
                    first_problem.get_or_insert(error);
                }
            }
        }
        match first_problem {
            Some(problem) if users.is_empty() && !has_an_answer => {
                Err(problem.context("Failed to list the users"))
            }
            _ => Ok(users),
        }
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let name = DatabaseDriver::SurrealDb.quote_identifier(table);
        self.result(&self.place(database), &format!("DELETE {name} RETURN NONE"))
            .await
            .with_context(|| format!("Failed to delete the records of {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let name = DatabaseDriver::SurrealDb.quote_identifier(table);
        self.result(&self.place(database), &format!("REMOVE TABLE {name}"))
            .await
            .with_context(|| format!("Failed to remove {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, _database: &str, _old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!(
            "SurrealDB cannot rename a table: the name is a part of the id of every record"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(result: Value) -> Reply {
        Reply {
            result,
            time: "1ms".to_string(),
            error: None,
        }
    }

    fn failure(message: &str) -> Reply {
        Reply {
            error: Some(message.to_string()),
            ..reply(Value::Null)
        }
    }

    fn cells(rows: &[Vec<Option<String>>]) -> Vec<Vec<Option<&str>>> {
        rows.iter()
            .map(|row| row.iter().map(Option::as_deref).collect())
            .collect()
    }

    #[test]
    fn an_entry_of_the_tree_names_a_namespace_and_a_database() {
        for (namespace, database, name) in [
            ("shop", "live", "shop/live"),
            ("a/b", "c", "`a/b`/c"),
            ("a", "b/`c", "a/`b/\\`c`"),
        ] {
            assert_eq!(database_name(namespace, database), name);
            assert_eq!(
                split_database_name(name),
                (namespace.to_string(), Some(database.to_string()))
            );
        }
        assert_eq!(split_database_name(" shop "), ("shop".to_string(), None));
        assert_eq!(split_database_name("shop/"), ("shop".to_string(), None));
        assert_eq!(split_database_name(""), (String::new(), None));
    }

    #[test]
    fn the_version_is_read_with_and_without_a_name() {
        assert_eq!(major_version("surrealdb-2.3.10"), Some(2));
        assert_eq!(major_version("\"surrealdb-4.0.2\""), Some(4));
        assert_eq!(major_version("nothing"), None);
    }

    #[test]
    fn records_become_rows_with_the_id_first() {
        let (columns, rows) = table_of(
            "SELECT * FROM person",
            vec![reply(json!([
                { "age": 5, "id": "person:1", "tags": ["a"] },
                { "id": "person:2", "name": "Ann", "age": null }
            ]))],
        )
        .expect("a table");
        assert_eq!(columns, ["id", "age", "tags", "name"]);
        assert_eq!(
            cells(&rows),
            [
                [Some("person:1"), Some("5"), Some("[\"a\"]"), None],
                [Some("person:2"), None, None, Some("Ann")]
            ]
        );
    }

    #[test]
    fn values_plans_and_nothing_have_shapes_of_their_own() {
        let table = |value| table_of("RETURN 1", vec![reply(value)]).expect("a table");
        assert_eq!(table(json!(7)).1, [[Some("7".to_string())]]);
        assert_eq!(table(json!([1, "a"])).0, [VALUE_COLUMN]);
        assert_eq!(table(json!("Project\n  Scan")).1.len(), 2);
        assert!(table(Value::Null).0.is_empty());
        assert_eq!(table(json!({ "a": 1, "b": 2 })).1.len(), 1);
    }

    #[test]
    fn several_statements_have_a_row_each() {
        let (columns, rows) = table_of(
            "SELECT 1; RETURN 2",
            vec![reply(json!([{ "a": 1 }])), reply(json!(2))],
        )
        .expect("a table");
        assert_eq!(columns, ["statement", "time", "result"]);
        assert_eq!(
            cells(&rows),
            [
                [Some("SELECT 1"), Some("1ms"), Some("[{\"a\":1}]")],
                [Some("RETURN 2"), Some("1ms"), Some("2")]
            ]
        );
    }

    #[test]
    fn what_only_prepares_a_statement_is_not_shown() {
        for replies in [
            vec![
                reply(json!({ "stale": false })),
                reply(json!([3])),
                reply(Value::Null),
            ],
            // Version 2 does not answer the first and the last statement.
            vec![reply(json!([3]))],
        ] {
            let (_, rows) =
                table_of("BEGIN READ ONLY; RETURN [3]; COMMIT", replies).expect("a table");
            assert_eq!(cells(&rows), [[Some("3")]]);
        }
        let (_, rows) = table_of(
            "LET $a = 3; RETURN $a",
            vec![reply(Value::Null), reply(json!(3))],
        )
        .expect("a table");
        assert_eq!(cells(&rows), [[Some("3")]]);
    }

    #[test]
    fn an_error_says_which_statement_it_is_about() {
        let error = |sql: &str, replies| table_of(sql, replies).expect_err("an error").to_string();
        assert_eq!(error("CREATE a:1", vec![failure("exists")]), "exists");
        assert_eq!(
            error(
                "CREATE a:1; CREATE a:1",
                vec![reply(json!([])), failure("exists")]
            ),
            "Statement 2 of 2: exists\nThe other statements were run."
        );
        let echo = "The query was not executed due to a failed transaction";
        assert_eq!(
            error(
                "BEGIN; CREATE a:1; CREATE a:1; COMMIT",
                vec![failure(echo), failure("exists")]
            ),
            "Statement 2 of 2: exists\nThe transaction was not kept."
        );
    }

    #[test]
    fn a_sample_tells_the_types_that_json_does_not() {
        let answers = |wanted: &str| -> Vec<bool> {
            SAMPLED_TYPES.iter().map(|kind| *kind == wanted).collect()
        };
        let sample = Sample::from_answers(&json!([
            [["at", answers("datetime")], ["who", answers("record")]],
            [["at", answers("null")]]
        ]))
        .expect("a sample");
        let information = json!({
            "fields": {
                "age": "DEFINE FIELD age ON t TYPE option<int> DEFAULT 1 READONLY PERMISSIONS FULL",
                "tags": "DEFINE FIELD tags ON t TYPE array<string> PERMISSIONS FULL",
                "tags.*": "DEFINE FIELD tags.* ON t TYPE string PERMISSIONS FULL",
                "at": "DEFINE FIELD at ON t PERMISSIONS FULL"
            }
        });
        let columns = columns_of("t", &information, &sample);
        let shown: Vec<(&str, &str, bool)> = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.is_nullable,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("id", "record<t>", false),
                ("age", "option<int>", true),
                ("at", "datetime | null", true),
                ("tags", "array<string>", false),
                ("who", "record | none", true),
            ]
        );
        assert_eq!(columns[0].column_key.as_deref(), Some("PRI"));
        assert_eq!(columns[1].default_value.as_deref(), Some("1"));
        assert_eq!(columns[1].extra, "READONLY");
    }

    #[test]
    fn roles_are_read_out_of_a_definition() {
        assert_eq!(
            roles_of(
                "DEFINE USER a ON ROOT PASSHASH 'x' ROLES OWNER, EDITOR DURATION FOR TOKEN 1h"
            ),
            ["OWNER", "EDITOR"]
        );
        assert!(roles_of("DEFINE USER a ON ROOT").is_empty());
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn results(results: &[Value]) -> Answer {
        let replies: Vec<Value> = results
            .iter()
            .map(|result| json!({ "result": result, "status": "OK", "time": "1ms" }))
            .collect();
        Answer::json(200, Value::Array(replies))
    }

    /// A server of `version` whose user belongs to the namespace `shop`.
    async fn server(
        version: &'static str,
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (SurrealDbProvider, Log) {
        let (mut config, log) = serve(DatabaseDriver::SurrealDb, move |received| {
            Some(match received.line.as_str() {
                "GET /version" => Answer::text(200, version),
                "POST /signin" if received.json().get("ns") == Some(&json!("shop")) => {
                    Answer::json(200, json!({ "code": 200, "token": "abc" }))
                }
                "POST /signin" => Answer::json(
                    401,
                    json!({ "information": "There was a problem with authentication" }),
                ),
                _ if received.body == "RETURN 1" => results(&[json!(1)]),
                _ => return answer(received),
            })
        })
        .await;
        config.username = "ann".to_string();
        config.password = "secret".to_string();
        config.database = Some("shop/live".to_string());
        let provider = SurrealDbProvider::connect(&config)
            .await
            .expect("it connects");
        (provider, log)
    }

    #[tokio::test]
    async fn a_user_of_a_namespace_signs_in_there_and_sends_a_token() {
        let (provider, log) = server("surrealdb-3.3.5", |_| {
            Some(results(&[json!([{ "id": "a:1" }])]))
        })
        .await;
        let result = provider
            .execute_query("shop/test", "SELECT * FROM a")
            .await
            .expect("it runs");
        assert_eq!(result.columns, ["id"]);
        assert_eq!(
            lines(&log),
            [
                "GET /version",
                "POST /signin",
                "POST /signin",
                "POST /sql",
                "POST /sql"
            ]
        );
        let log = log.lock().expect("the log");
        let last = log.last().expect("a request");
        assert_eq!(last.header("authorization"), Some("Bearer abc"));
        assert_eq!(last.header("surreal-ns"), Some("shop"));
        assert_eq!(last.header("surreal-db"), Some("test"));
        assert_eq!(last.header("accept"), Some("application/json"));
    }

    #[tokio::test]
    async fn a_wrong_password_is_an_error_with_the_words_of_the_server() {
        let (mut config, _log) = serve(DatabaseDriver::SurrealDb, |received| {
            Some(match received.line.as_str() {
                "GET /version" => Answer::text(200, "surrealdb-3.3.5"),
                _ => Answer::json(
                    401,
                    json!({ "information": "a problem with authentication" }),
                ),
            })
        })
        .await;
        config.username = "ann".to_string();
        let error = SurrealDbProvider::connect(&config)
            .await
            .err()
            .expect("it is refused");
        assert!(
            format!("{error:#}").contains("a problem with authentication"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_token_that_ran_out_is_replaced_once() {
        let has_expired = Arc::new(AtomicBool::new(true));
        let (provider, log) = server("surrealdb-3.3.5", move |_| {
            Some(if has_expired.swap(false, Ordering::SeqCst) {
                Answer::json(401, json!({ "information": "The token has expired" }))
            } else {
                results(&[json!(5)])
            })
        })
        .await;
        let result = provider
            .execute_query("", "RETURN 5")
            .await
            .expect("it runs");
        assert_eq!(result.rows, [[Some("5".to_string())]]);
        let sent = lines(&log);
        assert_eq!(
            sent.iter().filter(|line| *line == "POST /signin").count(),
            4
        );
    }

    #[tokio::test]
    async fn a_statement_that_cannot_be_read_shows_what_the_server_said() {
        let (provider, _log) = server("surrealdb-3.3.5", |_| {
            Some(Answer::json(
                400,
                json!({ "code": 400, "details": "Request problems", "information": "Parse error: Unexpected token" }),
            ))
        })
        .await;
        let error = provider
            .execute_query("", "SELCT 1")
            .await
            .expect_err("it is refused");
        assert!(
            format!("{error:#}").ends_with("Parse error: Unexpected token"),
            "{error:#}"
        );
        assert!(!crate::is_transport_error(&error));
    }

    #[tokio::test]
    async fn a_read_only_connection_asks_the_server_to_refuse_writes_too() {
        for (version, expected) in [
            ("surrealdb-4.0.2", "BEGIN READ ONLY;\nSELECT 2;\nCOMMIT"),
            ("surrealdb-3.3.5", "SELECT 2; -- two"),
        ] {
            let (provider, log) = server(version, |_| Some(results(&[json!([2])]))).await;
            provider
                .execute_guarded("", "SELECT 2; -- two")
                .await
                .expect("a read runs");
            let refused = provider
                .execute_guarded("", "DELETE person")
                .await
                .expect_err("a write does not");
            assert!(crate::read_only::is_refusal(&refused));
            let log = log.lock().expect("the log");
            assert_eq!(log.last().expect("a request").body, expected);
        }
    }

    #[tokio::test]
    async fn a_plan_is_asked_for_the_way_the_version_knows() {
        for (version, expected) in [
            ("surrealdb-2.3.10", "SELECT * FROM a EXPLAIN"),
            ("surrealdb-3.3.5", "EXPLAIN SELECT * FROM a"),
        ] {
            let (provider, log) = server(version, |_| Some(results(&[json!("Scan")]))).await;
            provider
                .execute_query("", "EXPLAIN SELECT * FROM a")
                .await
                .expect("it runs");
            let log = log.lock().expect("the log");
            assert_eq!(log.last().expect("a request").body, expected);
        }
    }

    #[tokio::test]
    async fn the_tree_is_read_from_the_definitions() {
        let (provider, _log) = server("surrealdb-3.3.5", |received| {
            let table = json!({
                "events": { "log": "DEFINE EVENT log ON a WHEN $event = 'CREATE' THEN (CREATE b)" },
                "fields": {
                    "owner": "DEFINE FIELD owner ON a TYPE option<record<person | team>> PERMISSIONS FULL",
                    "size": "DEFINE FIELD size ON a TYPE int ASSERT $value > 0 PERMISSIONS FULL"
                },
                "indexes": { "by_size": "DEFINE INDEX by_size ON a FIELDS size UNIQUE" }
            });
            Some(match received.body.as_str() {
                "INFO FOR ROOT" => Answer::json(
                    200,
                    json!([{ "status": "ERR", "result": "IAM error: Not enough permissions", "time": "1ms" }]),
                ),
                "INFO FOR NS" => results(&[json!({ "databases": {
                    "live": "DEFINE DATABASE live",
                    "test": "DEFINE DATABASE test"
                } })]),
                "INFO FOR DB" => results(&[json!({
                    "functions": { "greet": "DEFINE FUNCTION fn::greet() { RETURN 'hi'; }" },
                    "tables": {
                        "a": "DEFINE TABLE a TYPE NORMAL SCHEMAFULL PERMISSIONS NONE",
                        "v": "DEFINE TABLE v TYPE ANY SCHEMALESS AS SELECT * FROM a PERMISSIONS NONE"
                    }
                })]),
                "INFO FOR TABLE `a`" => results(&[table]),
                "INFO FOR TABLE `a`;\nINFO FOR TABLE `v`" => results(&[table, json!({})]),
                _ => return None,
            })
        })
        .await;
        let databases: Vec<String> = provider
            .list_databases()
            .await
            .expect("the databases")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert_eq!(databases, ["shop/live", "shop/test"]);
        assert_eq!(provider.list_views("").await.expect("the views"), ["v"]);
        let functions = provider.list_procedures("").await.expect("the functions");
        assert_eq!(functions[0].name, "fn::greet");
        let links = provider
            .list_foreign_keys("", "a")
            .await
            .expect("the links");
        let targets: Vec<&str> = links.iter().map(|link| link.to_table.as_str()).collect();
        assert_eq!(targets, ["person", "team"]);
        let between = provider
            .list_keys_between_tables("")
            .await
            .expect("the links of the database");
        let ends: Vec<(&str, &str)> = between
            .iter()
            .map(|key| (key.from_table.as_str(), key.to_table.as_str()))
            .collect();
        assert_eq!(ends, [("a", "person"), ("a", "team")]);
        let checks = provider
            .list_check_constraints("", "a")
            .await
            .expect("the checks");
        assert_eq!(checks[0].expression, "$value > 0");
        assert!(provider.list_indexes("", "a").await.expect("the indexes")[0].unique);
        let events = provider.list_triggers("", "a").await.expect("the events");
        assert_eq!(events[0].event, "$event = 'CREATE'");
        assert_eq!(
            provider.get_table_ddl("", "a").await.expect("the DDL"),
            "DEFINE TABLE a TYPE NORMAL SCHEMAFULL PERMISSIONS NONE;\n\
             DEFINE FIELD owner ON a TYPE option<record<person | team>> PERMISSIONS FULL;\n\
             DEFINE FIELD size ON a TYPE int ASSERT $value > 0 PERMISSIONS FULL;\n\
             DEFINE INDEX by_size ON a FIELDS size UNIQUE;\n\
             DEFINE EVENT log ON a WHEN $event = 'CREATE' THEN (CREATE b);\n"
        );
    }

    #[tokio::test]
    async fn an_export_is_not_cut_and_the_grid_is() {
        let (provider, _log) = server("surrealdb-3.3.5", |_| {
            let rows: Vec<Value> = (0..700).map(|number| json!({ "id": number })).collect();
            Some(results(&[Value::Array(rows)]))
        })
        .await;
        let grid = provider
            .execute_query("", "SELECT * FROM a")
            .await
            .expect("it runs");
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);
        let mut sink = crate::document_rows::CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "SELECT * FROM a", &mut sink)
            .await
            .expect("it is written");
        assert_eq!((count, sink.rows.len()), (700, 700));
    }

    /// Answers a page with as many of `total` records as it asks for.
    fn page_of(received: &Received, total: usize) -> Answer {
        let number_after = |word: &str| -> usize {
            received
                .body
                .split_once(word)
                .and_then(|(_, rest)| rest.split([' ', ';', '\n']).next()?.parse().ok())
                .expect("the page is in the statement")
        };
        let start = number_after("START ");
        let end = total.min(start + number_after("LIMIT "));
        let records = (start..end)
            .map(|number| match number {
                1_500 => json!({ "id": number, "late": true }),
                _ => json!({ "id": number, "name": "somebody" }),
            })
            .collect();
        results(&[Value::Array(records)])
    }

    #[tokio::test]
    async fn the_grid_asks_for_no_more_than_it_shows() {
        let (provider, log) =
            server("surrealdb-3.3.5", |received| Some(page_of(received, 9_000))).await;
        for sql in ["SELECT * FROM a", "SELECT * FROM a ORDER BY name;"] {
            let result = provider.execute_query("", sql).await.expect("it runs");
            assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
            let sent = log.lock().expect("the log");
            let body = &sent.last().expect("a request").body;
            assert!(body.ends_with("LIMIT 500 START 0"), "{body}");
        }
    }

    #[tokio::test]
    async fn an_export_is_read_a_page_at_a_time() {
        for (version, largest_reply) in [
            ("surrealdb-3.3.5", LARGEST_REPLY),
            // Not even the first page fits.
            ("surrealdb-4.0.2", 20_000),
        ] {
            let (mut provider, log) =
                server(version, |received| Some(page_of(received, 2_500))).await;
            provider.largest_reply = largest_reply;
            let mut sink = crate::document_rows::CollectedRows::default();
            let count = provider
                .execute_guarded_streaming("", "SELECT * FROM a", &mut sink)
                .await
                .expect("it is written");
            assert_eq!(count, 2_500);
            let ids: Vec<usize> = sink
                .rows
                .iter()
                .filter_map(|row| row.first()?.as_deref()?.parse().ok())
                .collect();
            assert_eq!(ids, (0..2_500).collect::<Vec<_>>());
            assert_eq!(sink.columns, ["id", "name", "_other_fields"]);
            assert_eq!(sink.rows[1_500][2].as_deref(), Some("{\"late\":true}"));
            let pages = lines(&log)
                .iter()
                .filter(|line| *line == "POST /sql")
                .count();
            assert!(pages > 2, "{pages} requests");
        }
    }

    #[tokio::test]
    async fn a_reply_that_is_too_large_is_not_read_and_the_reader_is_told() {
        let (mut provider, _log) = server("surrealdb-3.3.5", |_| {
            Some(results(&[json!(["x".repeat(5_000)])]))
        })
        .await;
        provider.largest_reply = 1_000;
        for (sql, advice) in [
            ("SELECT * FROM a LIMIT 9000", "Add a LIMIT"),
            ("SELECT * FROM a", "Add a LIMIT"),
            ("UPDATE a SET b = 1", "RETURN NONE"),
        ] {
            let error = provider.execute_query("", sql).await.expect_err("too much");
            let error = format!("{error:#}");
            assert!(error.contains(advice), "{sql}: {error}");
            assert!(error.contains("the reply is larger than"), "{error}");
        }
        let error = provider
            .execute_query_streaming(
                "",
                "SELECT * FROM a ORDER BY b",
                &mut crate::document_rows::CollectedRows::default(),
            )
            .await
            .expect_err("it has to come whole");
        assert!(
            format!("{error:#}").contains("without ORDER BY"),
            "{error:#}"
        );
    }

    #[test]
    fn a_page_of_an_export_is_as_large_as_its_records_allow() {
        assert_eq!(next_page_size(1_000, 1_000, 100_000), 8_000);
        assert_eq!(next_page_size(8_000, 8_000, 80_000), 50_000);
        assert_eq!(next_page_size(1_000, 1_000, 1_000 * 1024 * 1024), 8);
        assert_eq!(next_page_size(10, 10, 1_000 * 1024 * 1024), 1);
    }
}

/// Integration tests against a real server.
///
/// Set SURREALDB_TEST_URL=http://user:password@host:port, with a user of the root.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::connection::SslMode;
    use crate::document_rows::CollectedRows;
    use crate::surrealql::{NewValue, create_statement, delete_statement, update_statement};
    use uuid::Uuid;

    fn config_from_env() -> ConnectionConfig {
        let url = std::env::var("SURREALDB_TEST_URL").expect("SURREALDB_TEST_URL is needed");
        let url = reqwest::Url::parse(&url).expect("SURREALDB_TEST_URL is an address");
        ConnectionConfig {
            driver: DatabaseDriver::SurrealDb,
            host: url.host_str().expect("a host").to_string(),
            port: url.port_or_known_default().unwrap_or(8000),
            username: url.username().to_string(),
            password: url.password().unwrap_or_default().to_string(),
            ssl_mode: if url.scheme() == "https" {
                SslMode::VerifyFull
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        }
    }

    /// A provider and a database of its own, which exists once it is returned.
    async fn scratch() -> (SurrealDbProvider, String) {
        let provider = SurrealDbProvider::connect(&config_from_env())
            .await
            .expect("Failed to connect");
        let name = format!("zdbt_{}", Uuid::new_v4().simple());
        provider
            .result(
                &(None, None),
                &format!("DEFINE NAMESPACE {name}; USE NS {name}; DEFINE DATABASE main"),
            )
            .await
            .expect("Failed to create the scratch namespace");
        (provider, format!("{name}/main"))
    }

    async fn remove(provider: &SurrealDbProvider, database: &str) {
        let (namespace, _) = split_database_name(database);
        provider
            .result(&(None, None), &format!("REMOVE NAMESPACE {namespace}"))
            .await
            .expect("Failed to clean up the scratch namespace");
    }

    async fn run(provider: &SurrealDbProvider, database: &str, sql: &str) -> QueryResult {
        provider
            .execute_query(database, sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error:#}"))
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_refuses_a_wrong_password() {
        let config = ConnectionConfig {
            password: "certainly wrong".to_string(),
            ..config_from_env()
        };
        assert!(SurrealDbProvider::connect(&config).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_users_of_a_database_sign_in() {
        let (provider, database) = scratch().await;
        run(
            &provider,
            &database,
            "DEFINE USER reader ON DATABASE PASSWORD 'secret' ROLES VIEWER; DEFINE TABLE a",
        )
        .await;
        let config = ConnectionConfig {
            username: "reader".to_string(),
            password: "secret".to_string(),
            database: Some(database.clone()),
            ..config_from_env()
        };
        let reader = SurrealDbProvider::connect(&config).await;
        let seen = match &reader {
            Ok(reader) => reader.list_databases().await,
            Err(error) => Err(anyhow::anyhow!("{error:#}")),
        };
        let users = provider.users_of(&provider.place(&database), "DB").await;
        remove(&provider, &database).await;
        assert_eq!(seen.expect("its own database")[0].name, database);
        assert_eq!(users.expect("the users")[0].grants, ["VIEWER"]);
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_describes_tables_with_and_without_a_schema() {
        let (provider, database) = scratch().await;
        run(
            &provider,
            &database,
            "DEFINE TABLE person SCHEMAFULL;
             DEFINE FIELD name ON person TYPE string ASSERT string::len($value) > 0;
             DEFINE FIELD friend ON person TYPE option<record<person>>;
             DEFINE INDEX by_name ON person FIELDS name UNIQUE;
             DEFINE EVENT made ON person WHEN $event = 'CREATE' THEN (CREATE log);
             DEFINE FUNCTION fn::greet($name: string) { RETURN 'Hi ' + $name; };
             CREATE loose:1 SET at = d'2026-01-02T03:04:05Z', link = person:1, price = 1.10dec, note = NULL;
             CREATE loose:2 SET at = d'2026-01-02T03:04:05Z', wait = 1h30m",
        )
        .await;
        let databases = provider.list_databases().await;
        let tables = provider.list_tables(&database).await;
        let person = provider.describe_table(&database, "person").await;
        let loose = provider.describe_table(&database, "loose").await;
        let both = provider
            .describe_database(&database, &["person".to_string(), "loose".to_string()])
            .await;
        let indexes = provider.list_indexes(&database, "person").await;
        let links = provider.list_foreign_keys(&database, "person").await;
        let checks = provider.list_check_constraints(&database, "person").await;
        let events = provider.list_triggers(&database, "person").await;
        let functions = provider.list_procedures(&database).await;
        let ddl = provider.get_table_ddl(&database, "person").await;
        let database_ddl = provider.get_database_ddl(&database).await;
        remove(&provider, &database).await;

        assert!(
            databases
                .expect("the databases")
                .iter()
                .any(|found| found.name == database)
        );
        let tables: Vec<String> = tables
            .expect("the tables")
            .into_iter()
            .map(|table| table.name)
            .collect();
        assert!(tables.contains(&"person".to_string()), "{tables:?}");
        let kind = |columns: &[ColumnInfo], name: &str| {
            columns
                .iter()
                .find(|column| column.name == name)
                .map(|column| column.data_type.clone())
                .unwrap_or_default()
        };
        let person = person.expect("the columns");
        assert_eq!(kind(&person, "name"), "string");
        assert!(person.iter().any(|column| column.name == "friend"
            && column.is_nullable
            && column.data_type.contains("record<person>")));
        let loose = loose.expect("the columns");
        assert_eq!(kind(&loose, "at"), "datetime");
        assert_eq!(kind(&loose, "link"), "record | none");
        assert_eq!(kind(&loose, "price"), "decimal | none");
        assert_eq!(kind(&loose, "note"), "null | none");
        assert_eq!(kind(&loose, "wait"), "duration | none");
        assert_eq!(both.expect("both tables").len(), 2);
        let indexes = indexes.expect("the indexes");
        assert!(indexes[0].unique);
        assert_eq!(indexes[0].columns, ["name"]);
        assert_eq!(links.expect("the links")[0].to_table, "person");
        assert_eq!(
            checks.expect("the checks")[0].expression,
            "string::len($value) > 0"
        );
        assert_eq!(events.expect("the events")[0].name, "made");
        assert_eq!(functions.expect("the functions")[0].name, "fn::greet");
        let ddl = ddl.expect("the DDL");
        assert!(ddl.starts_with("DEFINE TABLE person"), "{ddl}");
        assert!(ddl.contains("DEFINE INDEX by_name"), "{ddl}");
        assert!(
            database_ddl
                .expect("the DDL")
                .contains("DEFINE FUNCTION fn::greet")
        );
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_shows_values_of_every_type() {
        let (provider, database) = scratch().await;
        run(
            &provider,
            &database,
            "CREATE t:⟨a b⟩ SET s = 'Привет ☕', n = NULL, d = d'2026-01-02T03:04:05.123Z', c = 12345678901234567890.12dec, w = 1h30m, u = u'018f0e6a-9b95-7ecc-8a38-aea7bf3627dd', b = <bytes>'ab', l = other:1, g = { type: 'Point', coordinates: [1.5, 2.5] }, o = { x: [1, 2] }",
        )
        .await;
        let result = provider.execute_query(&database, "SELECT * FROM t").await;
        remove(&provider, &database).await;
        let result = result.expect("it runs");
        let cell = |name: &str| {
            let position = result
                .columns
                .iter()
                .position(|column| column == name)
                .unwrap_or_else(|| panic!("no column {name}"));
            result.rows[0][position].clone()
        };
        assert_eq!(result.columns[0], "id");
        assert!(cell("id").is_some_and(|id| id.contains("a b")));
        assert_eq!(cell("s").as_deref(), Some("Привет ☕"));
        assert_eq!(cell("n"), None);
        assert_eq!(cell("d").as_deref(), Some("2026-01-02T03:04:05.123Z"));
        assert_eq!(cell("c").as_deref(), Some("12345678901234567890.12"));
        assert_eq!(cell("w").as_deref(), Some("1h30m"));
        assert_eq!(cell("b").as_deref(), Some("[97,98]"));
        assert_eq!(cell("l").as_deref(), Some("other:1"));
        assert_eq!(cell("o").as_deref(), Some("{\"x\":[1,2]}"));
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_pages_and_streams() {
        let (provider, database) = scratch().await;
        run(&provider, &database, "CREATE |n:1..700| RETURN NONE").await;
        let page = DatabaseDriver::SurrealDb
            .page_query("SELECT * FROM n ORDER BY id", 2, 3)
            .expect("a page");
        let page = provider.execute_query(&database, &page).await;
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming(&database, "SELECT * FROM n", &mut sink)
            .await;
        let plan = provider
            .execute_query(&database, "EXPLAIN SELECT * FROM n")
            .await;
        let analyzed = provider
            .execute_query(&database, "EXPLAIN ANALYZE SELECT * FROM n")
            .await;
        remove(&provider, &database).await;
        assert_eq!(
            page.expect("it runs").rows,
            [[Some("n:4".to_string())], [Some("n:5".to_string())]]
        );
        assert!(count.expect("it streams") >= 699);
        assert!(!plan.expect("a plan").rows.is_empty());
        assert!(!analyzed.expect("a plan").rows.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_changes_records_by_id() {
        let (provider, database) = scratch().await;
        let created = create_statement(
            "t",
            &[
                ("id", "record<t>", NewValue::Text("a b")),
                ("code", "string", NewValue::Text("123")),
                ("at", "datetime", NewValue::Text("2026-01-02T03:04:05Z")),
            ],
        )
        .expect("a statement");
        let created = run(&provider, &database, &created).await;
        let id = created.rows[0][0].clone().expect("an id");
        let update =
            update_statement(&id, "code", "string", NewValue::Text("0456")).expect("a statement");
        run(&provider, &database, &update).await;
        let kinds = provider.describe_table(&database, "t").await;
        let read = run(&provider, &database, "SELECT VALUE code FROM t").await;
        run(&provider, &database, &delete_statement(&id)).await;
        let left = run(&provider, &database, "SELECT * FROM t").await;
        let gone = provider.execute_query(&database, &update).await;
        remove(&provider, &database).await;
        assert_eq!(read.rows, [[Some("0456".to_string())]]);
        assert!(left.rows.is_empty());
        assert!(gone.is_err(), "the record is gone, and the edit says so");
        let kinds = kinds.expect("the columns");
        assert!(
            kinds
                .iter()
                .any(|column| column.name == "at" && column.data_type == "datetime")
        );
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_runs_a_transaction_in_one_request() {
        let (provider, database) = scratch().await;
        run(&provider, &database, "DEFINE TABLE t").await;
        run(
            &provider,
            &database,
            "BEGIN; CREATE t:1; CREATE t:2; COMMIT",
        )
        .await;
        let failed = provider
            .execute_query(&database, "BEGIN; CREATE t:3; CREATE t:1; COMMIT")
            .await;
        let several = provider
            .execute_query(&database, "RETURN 1; RETURN 2")
            .await;
        let kept = run(&provider, &database, "SELECT VALUE id FROM t").await;
        remove(&provider, &database).await;
        let failed = failed.expect_err("t:1 is there already").to_string();
        assert_eq!(kept.rows.len(), 2, "{failed}");
        assert_eq!(several.expect("both run").rows.len(), 2);
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_read_only_queries_do_not_write() {
        let (provider, database) = scratch().await;
        run(&provider, &database, "CREATE t:1").await;
        let read = provider
            .execute_guarded(&database, "LET $a = 1; SELECT * FROM t LIMIT $a")
            .await;
        let refused = provider.execute_guarded(&database, "DELETE t").await;
        // Past the check of the text, straight to the guard of the server.
        let has_a_guard = provider
            .version
            .is_some_and(|version| version >= FIRST_WITH_READ_ONLY_TRANSACTIONS);
        let by_the_server = provider
            .run_table(&database, &in_a_read_only_transaction("DELETE t"))
            .await;
        remove(&provider, &database).await;
        assert_eq!(read.expect("a read runs").rows.len(), 1);
        assert!(crate::read_only::is_refusal(
            &refused.expect_err("a write is refused")
        ));
        if has_a_guard {
            assert!(by_the_server.is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires a SurrealDB server (set SURREALDB_TEST_URL)"]
    async fn surrealdb_stops_a_query_by_its_own_timeout_only() {
        let (provider, database) = scratch().await;
        run(&provider, &database, "CREATE |n:1..300| RETURN NONE").await;
        let stopped = provider
            .execute_query(
                &database,
                "SELECT count() FROM n WHERE sleep(50ms) = NONE GROUP ALL TIMEOUT 200ms",
            )
            .await;
        remove(&provider, &database).await;
        assert!(!provider.can_interrupt());
        assert!(stopped.is_err());
    }
}
