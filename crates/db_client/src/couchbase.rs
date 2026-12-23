use std::collections::BTreeSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde_json::{Map, Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::dialect::TableName;
use crate::document_rows::{CollectedRows, DocumentStream, Fields};
use crate::http_api::{base_url, build_client, or_cancelled};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, Interrupt, Interrupted, RunningGuard, StatementCancelled,
    StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::schema::{
    ColumnInfo, DatabaseInfo, IndexInfo, ProcedureInfo, ProcedureKind, QueryResult, SequenceInfo,
    TableInfo, TableKind, UserInfo,
};

/// The column that a document's key is shown in. A field cannot take the name by
/// accident, and a condition typed with it means what the column shows.
pub const KEY_COLUMN: &str = "META().id";
/// The name of the column of [`select_documents_statement`], which no field has.
pub const DOCUMENT_COLUMN: &str = "ENCODE_JSON()";

/// The name that the queries of the grid give to the collection they read.
const ROW_ALIAS: &str = "d";

/// The scope and the collection that a bucket is created with.
const DEFAULT_NAME: &str = "_default";
/// The server keeps its own collections in a scope of this name.
const SYSTEM_SCOPE: &str = "_system";

/// The name of the only column of values that are not documents.
const VALUE_COLUMN: &str = "value";
const PLAN_COLUMN: &str = "QUERY PLAN";
/// A word of ours: the service takes the wish to measure a query beside its text.
const PROFILE_WORD: &str = "PROFILE";

const ROWS_IN_A_PAGE: usize = 500;
const MOST_NOTES_KEPT: usize = 32;
const DOCUMENTS_TO_INFER_FROM: u64 = 1000;
const DOCUMENTS_TO_SAMPLE: u64 = 200;

const KEYSPACE_NOT_FOUND: i64 = 12_003;
/// `INFER` found nothing to look at: the collection is empty.
const NO_DOCUMENTS: &[i64] = &[7_003, 7_014];
const NOT_AUTHORIZED: &[i64] = &[10_000, 13_014];

/// The entry of the tree for one scope: `travel-sample.inventory`. The name of a
/// bucket may have a dot in it, and is quoted then.
pub(crate) fn scope_name(bucket: &str, scope: &str) -> String {
    if bucket.contains('.') {
        format!("`{bucket}`.{scope}")
    } else {
        format!("{bucket}.{scope}")
    }
}

/// The bucket of an entry and its scope. A bucket alone stands for its default one.
pub(crate) fn split_scope_name(name: &str) -> (String, String) {
    let name = name.trim();
    let quoted = name
        .strip_prefix('`')
        .and_then(|rest| rest.split_once('`'))
        .map(|(bucket, rest)| (bucket, rest.strip_prefix('.').unwrap_or_default()));
    let (bucket, scope) = quoted
        .or_else(|| name.split_once('.'))
        .unwrap_or((name, DEFAULT_NAME));
    let scope = scope.trim_matches('`');
    let scope = if scope.is_empty() {
        DEFAULT_NAME
    } else {
        scope
    };
    (bucket.to_string(), scope.to_string())
}

/// How a cell typed in the grid is written. A document says nothing of the types of
/// its fields, so text that reads as another kind of value is taken for one.
fn typed_value(text: &str) -> Option<String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Null | Value::String(_)) | Err(_) => None,
        Ok(value) => Some(value.to_string()),
    }
}

fn quoted_text(text: &str) -> String {
    DatabaseDriver::Couchbase.quote_string(text)
}

/// Every document with its key. `SELECT *` gives each wrapped in the name of its
/// collection, and without the key.
pub fn select_all_statement(table: &str) -> String {
    format!(
        "SELECT META({ROW_ALIAS}).id AS `{KEY_COLUMN}`, {ROW_ALIAS}.* FROM {table} AS {ROW_ALIAS}"
    )
}

/// Sets one field of the document with this key, and leaves a field that holds text
/// holding text, whatever the new one looks like. `None` stands for NULL.
pub fn update_statement(table: &str, field: &str, value: Option<&str>, key: &str) -> String {
    let field = DatabaseDriver::Couchbase.quote_identifier(field);
    let value = match value.map(|text| (quoted_text(text), typed_value(text))) {
        None => "NULL".to_string(),
        Some((text, None)) => text,
        Some((text, Some(value))) => {
            format!("CASE WHEN ISSTRING({field}) THEN {text} ELSE {value} END")
        }
    };
    format!(
        "UPDATE {table} USE KEYS {} SET {field} = {value}",
        quoted_text(key)
    )
}

/// Takes one field out of the document with this key.
pub fn unset_statement(table: &str, field: &str, key: &str) -> String {
    format!(
        "UPDATE {table} USE KEYS {} UNSET {}",
        quoted_text(key),
        DatabaseDriver::Couchbase.quote_identifier(field)
    )
}

pub fn delete_statement(table: &str, key: &str) -> String {
    format!("DELETE FROM {table} USE KEYS {}", quoted_text(key))
}

/// A document to be added. Without a key it gets one that nothing else has.
#[derive(Debug, Clone, Default)]
pub struct NewDocument {
    pub key: Option<String>,
    /// `None` stands for NULL. A field that is not to be there is left out.
    pub fields: Vec<(String, Option<String>)>,
    /// The JSON of a document that was read before, which goes in as it is. The text of
    /// a cell no longer tells `"123"` from `123`, nor NULL from a missing field.
    pub json: Option<String>,
}

impl NewDocument {
    /// A row of a table as a document. An empty cell is a field that the document does
    /// not have: most tables of documents are full of those.
    pub fn from_row(columns: &[String], row: &[Option<String>]) -> Self {
        let mut document = Self::default();
        for (column, cell) in columns.iter().zip(row) {
            let Some(cell) = cell else {
                continue;
            };
            if column == KEY_COLUMN {
                document.key = Some(cell.clone());
            } else if column == DOCUMENT_COLUMN {
                document.json = Some(cell.clone());
            } else {
                document.fields.push((column.clone(), Some(cell.clone())));
            }
        }
        document
    }

    /// A document as it was read, with its key among the fields. `None` for what is not
    /// a JSON object.
    pub fn from_json(text: &str) -> Option<Self> {
        let Value::Object(mut fields) = serde_json::from_str(text).ok()? else {
            return None;
        };
        let key = fields
            .shift_remove(KEY_COLUMN)
            .and_then(|key| key.as_str().map(str::to_string));
        Some(Self {
            key,
            fields: Vec::new(),
            json: Some(Value::Object(fields).to_string()),
        })
    }

    /// The rows of a result as documents: the ones the result carries, or what its
    /// cells tell where it has none.
    pub fn from_result(result: &QueryResult) -> Vec<Self> {
        let carried: Option<Vec<Self>> = result
            .raw_documents
            .as_ref()
            .filter(|documents| documents.len() == result.rows.len())
            .and_then(|documents| {
                documents
                    .iter()
                    .map(|document| Self::from_json(document))
                    .collect()
            });
        carried.unwrap_or_else(|| {
            result
                .rows
                .iter()
                .map(|row| Self::from_row(&result.columns, row))
                .collect()
        })
    }
}

/// The document `text` with no other fields than `columns`.
pub fn only_fields(text: &str, columns: &[String]) -> Option<String> {
    let Value::Object(mut fields) = serde_json::from_str(text).ok()? else {
        return None;
    };
    fields.retain(|name, _| columns.contains(name));
    Some(Value::Object(fields).to_string())
}

/// Every document with its key, as one JSON text in [`DOCUMENT_COLUMN`]: for a copy
/// that [`insert_statement`] puts into another collection.
pub fn select_documents_statement(table: &str) -> String {
    format!(
        "SELECT META({ROW_ALIAS}).id AS `{KEY_COLUMN}`, ENCODE_JSON({ROW_ALIAS}) AS `{DOCUMENT_COLUMN}` FROM {table} AS {ROW_ALIAS}"
    )
}

pub fn insert_statement(table: &str, documents: &[NewDocument]) -> String {
    let documents: Vec<String> = documents
        .iter()
        .map(|document| {
            let key = document
                .key
                .as_deref()
                .map_or_else(|| "UUID()".to_string(), quoted_text);
            if let Some(json) = &document.json {
                return format!("({key}, {json})");
            }
            let fields: Vec<String> = document
                .fields
                .iter()
                .map(|(name, value)| {
                    let value = match value {
                        None => "NULL".to_string(),
                        Some(text) => typed_value(text).unwrap_or_else(|| quoted_text(text)),
                    };
                    format!("{}: {value}", quoted_text(name))
                })
                .collect();
            format!("({key}, {{{}}})", fields.join(", "))
        })
        .collect();
    format!(
        "INSERT INTO {table} (KEY, VALUE) VALUES {}",
        documents.join(", ")
    )
}

/// An error of the service, whose number says more than its words.
#[derive(Debug)]
struct ServiceError {
    code: i64,
    message: String,
}

impl ServiceError {
    fn from_reply(reply: &Value) -> Option<Self> {
        let error = reply.get("errors")?.as_array()?.first()?;
        let mut message = text_field(error, "msg").to_string();
        let reason = error
            .pointer("/reason/message")
            .or_else(|| error.pointer("/reason/cause/message"))
            .and_then(Value::as_str)
            .filter(|reason| !message.contains(reason));
        if let Some(reason) = reason {
            message.push_str(&format!(": {reason}"));
        }
        if message.contains("No index available") {
            message.push_str(
                ". A document is read without an index by its key: SELECT ... USE KEYS \"key\". Any other query needs one, unless the server is 7.6 or later and may scan the collection",
            );
        }
        Some(Self {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            message,
        })
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ServiceError {}

fn error_code(error: &anyhow::Error) -> Option<i64> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ServiceError>())
        .map(|error| error.code)
}

fn text_field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Takes the rows out of a reply while it is still coming. The reply is one JSON
/// object, `{"requestID": ..., "signature": ..., "results": [...], "errors": ...}`,
/// and a whole collection may be in it.
#[derive(Default)]
struct ReplyReader {
    /// The reply without its rows.
    around: Vec<u8>,
    row: Vec<u8>,
    depth: usize,
    is_in_string: bool,
    is_escaped: bool,
    is_in_results: bool,
    signature: Option<Value>,
}

impl ReplyReader {
    fn feed(&mut self, bytes: &[u8], rows: &mut Vec<Value>) -> Result<()> {
        for &byte in bytes {
            let was_in_string = self.is_in_string;
            if self.is_escaped {
                self.is_escaped = false;
            } else if was_in_string {
                match byte {
                    b'\\' => self.is_escaped = true,
                    b'"' => self.is_in_string = false,
                    _ => {}
                }
            } else if byte == b'"' {
                self.is_in_string = true;
            }
            let is_a_mark = !was_in_string;
            if self.is_in_results {
                match byte {
                    b']' if is_a_mark && self.depth == 2 => {
                        self.end_row(rows)?;
                        self.is_in_results = false;
                        self.depth = 1;
                        self.around.push(byte);
                        continue;
                    }
                    b',' if is_a_mark && self.depth == 2 => {
                        self.end_row(rows)?;
                        continue;
                    }
                    b'[' | b'{' if is_a_mark => self.depth += 1,
                    b']' | b'}' if is_a_mark => self.depth = self.depth.saturating_sub(1),
                    _ => {}
                }
                self.row.push(byte);
                continue;
            }
            let opens_the_results = byte == b'[' && is_a_mark && self.depth == 1 && {
                let before = self.around.trim_ascii_end();
                before
                    .strip_suffix(b":")
                    .is_some_and(|before| before.trim_ascii_end().ends_with(b"\"results\""))
            };
            match byte {
                b'[' | b'{' if is_a_mark => self.depth += 1,
                b']' | b'}' if is_a_mark => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
            self.around.push(byte);
            if opens_the_results {
                self.is_in_results = true;
                let mut head = self.around.clone();
                head.extend_from_slice(b"]}");
                self.signature = serde_json::from_slice::<Value>(&head)
                    .ok()
                    .and_then(|mut head| head.get_mut("signature").map(Value::take));
            }
        }
        Ok(())
    }

    fn end_row(&mut self, rows: &mut Vec<Value>) -> Result<()> {
        let row = std::mem::take(&mut self.row);
        if !row.trim_ascii().is_empty() {
            rows.push(serde_json::from_slice(&row).context("A row of the reply is not JSON")?);
        }
        Ok(())
    }

    fn finish(self, status: StatusCode) -> Result<Value> {
        serde_json::from_slice(&self.around).map_err(|_| {
            let shown: String = String::from_utf8_lossy(&self.around)
                .trim()
                .chars()
                .take(300)
                .collect();
            if self.is_in_results {
                anyhow::anyhow!("The reply of Couchbase ended in the middle of the rows")
            } else {
                anyhow::anyhow!("Couchbase answered with {status}: {shown}")
            }
        })
    }
}

/// `SELECT * FROM hotel` answers with `{"hotel": {...}}` for every document. The name
/// around them, where all rows have the same one, says nothing that the query did not.
fn shared_wrapper(signature: Option<&Value>, rows: &[Value]) -> Option<String> {
    if signature != Some(&json!({ "*": "*" })) {
        return None;
    }
    let mut wrapper = None;
    for row in rows {
        let row = row.as_object().filter(|row| row.len() == 1)?;
        let (name, document) = row.iter().next()?;
        if !document.is_object() || wrapper.is_some_and(|wrapper| wrapper != name) {
            return None;
        }
        wrapper = Some(name);
    }
    wrapper.cloned()
}

fn without_wrapper(mut row: Value, wrapper: Option<&str>) -> Value {
    let document = wrapper.and_then(|wrapper| match &mut row {
        Value::Object(fields) if fields.len() == 1 => fields
            .get_mut(wrapper)
            .filter(|document| document.is_object())
            .map(Value::take),
        _ => None,
    });
    document.unwrap_or(row)
}

fn fields_of(row: Value) -> Fields {
    match row {
        Value::Object(fields) => fields.into_iter().collect(),
        value => vec![(VALUE_COLUMN.to_string(), value)],
    }
}

/// The columns that a query without a single row would have had.
fn columns_of(signature: Option<&Value>) -> Vec<String> {
    match signature {
        Some(Value::Object(fields)) => fields.keys().filter(|name| *name != "*").cloned().collect(),
        _ => Vec::new(),
    }
}

/// Lays documents out in columns, a page at a time.
struct DocumentWriter<'a> {
    sink: &'a mut dyn RowSink,
    stream: Option<DocumentStream>,
    wrapper: Option<String>,
    waiting: Vec<Value>,
    /// The documents themselves, for whoever shows them as they are.
    kept: Option<Vec<String>>,
}

impl<'a> DocumentWriter<'a> {
    fn new(sink: &'a mut dyn RowSink, keeps_documents: bool) -> Self {
        Self {
            sink,
            stream: None,
            wrapper: None,
            waiting: Vec::new(),
            kept: keeps_documents.then(Vec::new),
        }
    }

    fn push(&mut self, row: Value, signature: Option<&Value>) -> Result<()> {
        if self.waiting.len() >= ROWS_IN_A_PAGE {
            self.write_waiting(signature, false)?;
        }
        self.waiting.push(row);
        Ok(())
    }

    fn write_waiting(&mut self, signature: Option<&Value>, is_last: bool) -> Result<()> {
        let rows = std::mem::take(&mut self.waiting);
        if self.stream.is_none() {
            self.wrapper = shared_wrapper(signature, &rows);
            let has_a_key = rows.iter().any(|row| row.get(KEY_COLUMN).is_some());
            let first_columns = if rows.is_empty() {
                columns_of(signature)
            } else if has_a_key {
                vec![KEY_COLUMN.to_string()]
            } else {
                Vec::new()
            };
            self.stream = Some(DocumentStream::new(first_columns));
        }
        let mut documents = Vec::with_capacity(rows.len());
        for row in rows {
            let row = without_wrapper(row, self.wrapper.as_deref());
            if let Some(kept) = &mut self.kept {
                if row.is_object() {
                    kept.push(format!("{row:#}"));
                } else {
                    self.kept = None;
                }
            }
            documents.push(fields_of(row));
        }
        match &mut self.stream {
            Some(stream) => stream.write_page(documents, is_last, self.sink),
            None => Ok(()),
        }
    }
}

/// Where a statement runs, and how.
#[derive(Default)]
struct Surroundings<'a> {
    database: &'a str,
    arguments: &'a [&'a str],
    is_read_only: bool,
    is_measured: bool,
    tag: Option<&'a str>,
    limit: Option<u64>,
    keeps_documents: bool,
}

#[derive(Debug, Default)]
struct Outcome {
    written: u64,
    changed: Option<u64>,
    documents: Option<Vec<String>>,
    timings: Option<Value>,
    warnings: Vec<String>,
}

/// The statement without the comments before it.
fn after_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        let after = if let Some(comment) = rest.strip_prefix("--") {
            comment.split_once('\n').map(|(_, after)| after)
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.split_once("*/").map(|(_, after)| after)
        } else {
            return rest;
        };
        rest = after.unwrap_or_default().trim_start();
    }
}

fn first_word(sql: &str) -> String {
    after_comments(sql)
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Whether the rows past the wanted ones can be left unread. That stops the
/// statement on the server, in the middle of its work if it writes.
fn may_be_left_early(sql: &str) -> bool {
    matches!(
        first_word(sql).as_str(),
        "SELECT" | "WITH" | "FROM" | "INFER"
    )
}

/// The statement as the service takes it, and whether it is to be measured.
fn one_statement(sql: &str) -> Result<(&str, bool)> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let word = first_word(sql);
    if matches!(
        word.as_str(),
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT"
    ) {
        anyhow::bail!(
            "Transactions are not supported on a Couchbase connection: every statement is a request of its own and takes effect at once"
        );
    }
    if word == PROFILE_WORD {
        let query = after_comments(sql)
            .get(PROFILE_WORD.len()..)
            .unwrap_or_default()
            .trim_start();
        return Ok((query, true));
    }
    Ok((sql, false))
}

/// One line per operator of a plan, children under their parent and further in.
fn plan_lines(plan: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    add_plan_lines(plan, 0, &mut lines);
    lines
}

fn add_plan_lines(plan: &Value, depth: usize, lines: &mut Vec<String>) {
    match plan {
        Value::Array(items) => {
            for item in items {
                add_plan_lines(item, depth, lines);
            }
        }
        Value::Object(fields) => {
            let Some(operator) = fields.get("#operator").and_then(Value::as_str) else {
                for value in fields.values() {
                    add_plan_lines(value, depth, lines);
                }
                return;
            };
            let mut line = format!("{}{operator}", "  ".repeat(depth));
            if let Some(statistics) = fields.get("#stats") {
                for (name, label) in [
                    ("#itemsOut", "rows"),
                    ("execTime", "exec"),
                    ("servTime", "service"),
                    ("kernTime", "wait"),
                ] {
                    if let Some(value) = statistics.get(name) {
                        line.push_str(&format!(" {label}={}", plain_text(value)));
                    }
                }
            }
            let mut children = Vec::new();
            for (name, value) in fields {
                if name.starts_with('#') {
                    continue;
                }
                if holds_operators(value) {
                    children.push(value);
                } else {
                    line.push_str(&format!(" {name}={}", plain_text(value)));
                }
            }
            lines.push(line);
            for child in children {
                add_plan_lines(child, depth + 1, lines);
            }
        }
        _ => {}
    }
}

fn holds_operators(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.contains_key("#operator") || fields.values().any(holds_operators)
        }
        Value::Array(items) => items.iter().any(holds_operators),
        _ => false,
    }
}

/// A plan has one operator on a line, so a line break in a value would tear it.
fn plain_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        other => other.to_string(),
    }
}

/// The query services that the cluster names, in the order they are worth trying.
/// `services` is the answer of the management service at the address of `config`.
fn query_addresses(config: &ConnectionConfig, services: &Value) -> Vec<(String, u16)> {
    let (management, query) = if config.ssl_mode == SslMode::Disabled {
        ("mgmt", "n1ql")
    } else {
        ("mgmtSSL", "n1qlSSL")
    };
    let port = |ports: Option<&Value>, name: &str| {
        ports
            .and_then(|ports| ports.get(name))
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
    };
    let nodes = services
        .get("nodesExt")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let is_this = |node: &&Value| node.get("thisNode").and_then(Value::as_bool) == Some(true);
    let mut addresses: Vec<(String, u16)> = Vec::new();
    let mut add = |host: &str, port: u16| {
        let address = (host.to_string(), port);
        if !host.is_empty() && !addresses.contains(&address) {
            addresses.push(address);
        }
    };
    let own = nodes.iter().filter(is_this);
    let others = nodes.iter().filter(|node| !is_this(node));
    for node in own.chain(others) {
        let inside = node.get("services");
        let outside = node.pointer("/alternateAddresses/external");
        let outside_host = outside.map_or("", |outside| text_field(outside, "hostname"));
        let outside_ports = outside.and_then(|outside| outside.get("ports"));
        let Some(query_port) = port(inside, query) else {
            continue;
        };
        let outside_port = port(outside_ports, query);
        if is_this(&node) {
            let announced = [port(inside, management), port(outside_ports, management)];
            // The ports were moved on the way here, and most likely all by as much.
            if !announced.contains(&Some(config.port))
                && let Some(management_port) = port(inside, management)
                && let Ok(moved) = u16::try_from(
                    i32::from(config.port) + i32::from(query_port) - i32::from(management_port),
                )
            {
                add(&config.host, moved);
            }
            if let Some(port) = outside_port {
                add(&config.host, port);
            }
            add(&config.host, query_port);
        } else {
            add(outside_host, outside_port.unwrap_or(query_port));
            // A node that knows no name of its own leaves it out.
            add(text_field(node, "hostname"), query_port);
        }
    }
    addresses
}

/// The connection as the settings name it, without the scheme of a connection string.
fn cleaned(config: &ConnectionConfig) -> ConnectionConfig {
    let host = config.host.trim();
    let host = ["couchbases://", "couchbase://", "https://", "http://"]
        .iter()
        .find_map(|scheme| host.strip_prefix(scheme))
        .unwrap_or(host)
        .trim_end_matches('/');
    ConnectionConfig {
        host: host.to_string(),
        ..config.clone()
    }
}

/// Whether the query service is at this address. Asked without the password, which
/// something else that listens there has no business with.
async fn is_query_service(client: &reqwest::Client, base_url: &str) -> Result<bool> {
    let response = client
        .post(format!("{base_url}/query/service"))
        .header(CONTENT_TYPE, "application/json")
        .timeout(CONTROL_TIMEOUT)
        .body(json!({ "statement": "SELECT 1" }).to_string())
        .send()
        .await?;
    let reply = response.bytes().await?;
    Ok(serde_json::from_slice::<Value>(&reply).is_ok_and(|reply| reply.get("requestID").is_some()))
}

async fn find_query_service(client: &reqwest::Client, config: &ConnectionConfig) -> Result<String> {
    let given = base_url(config);
    let is_query = is_query_service(client, &given)
        .await
        .with_context(|| connection_hint(config))?;
    if is_query {
        return Ok(given);
    }
    let response = client
        .get(format!("{given}/pools/default/nodeServices"))
        .basic_auth(&config.username, Some(&config.password))
        .timeout(CONTROL_TIMEOUT)
        .send()
        .await
        .with_context(|| connection_hint(config))?;
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        anyhow::bail!("The server refused the user name or the password");
    }
    let reply = response
        .bytes()
        .await
        .context("Failed to read the reply of Couchbase")?;
    let services: Option<Value> = serde_json::from_slice(&reply).ok();
    let Some(services) = services.filter(|reply| reply.get("nodesExt").is_some()) else {
        anyhow::bail!(
            "There is no Couchbase query service at {}:{}, and no management service either (answered with {status}). The query service listens on 8093, or on 18093 with TLS",
            config.host,
            config.port
        );
    };
    if config.uses_ssh() || config.uses_kubernetes_tunnel() {
        anyhow::bail!(
            "This is the port of Couchbase's management service, and the tunnel leads nowhere else. Put in the port of the query service: 8093, or 18093 with TLS"
        );
    }
    let addresses = query_addresses(config, &services);
    if addresses.is_empty() {
        anyhow::bail!("No node of this cluster runs the query service, which every query needs");
    }
    let mut tried = Vec::new();
    for (host, port) in addresses {
        let address = base_url(&ConnectionConfig {
            host: host.clone(),
            port,
            ..config.clone()
        });
        match is_query_service(client, &address).await {
            Ok(true) => return Ok(address),
            Ok(false) => tried.push(format!("{host}:{port}")),
            Err(error) => {
                log::info!("no Couchbase query service at {host}:{port}: {error:#}");
                tried.push(format!("{host}:{port}"));
            }
        }
    }
    anyhow::bail!(
        "The cluster answers, but its query service cannot be reached from here (tried {}). Open its port, or put the address of the query service itself into the connection",
        tried.join(", ")
    )
}

fn connection_hint(config: &ConnectionConfig) -> String {
    let place = format!(
        "Failed to reach Couchbase at {}:{}",
        config.host, config.port
    );
    let host = config.host.to_ascii_lowercase();
    if host.starts_with("cb.") && host.ends_with(".cloud.couchbase.com") {
        return format!(
            "{place}. The address in Capella's connection string is a list of servers and no server itself: put in the name of a node that runs the query service, with port 18093"
        );
    }
    match (config.ssl_mode, config.port) {
        (SslMode::Disabled, 18091 | 18093) => format!("{place}. This port takes TLS only"),
        (SslMode::Disabled, _) => place,
        (_, 8091 | 8093) => format!("{place}. With TLS the ports are 18091 and 18093"),
        _ => place,
    }
}

/// Waits for `work`, but no longer than the statement is wanted. Whatever is dropped
/// with it closes the connection, which is what ends a request on the server.
async fn unless_cancelled<T>(
    running: Option<&RunningGuard<'_>>,
    work: impl Future<Output = T>,
) -> Result<T> {
    let Some(running) = running else {
        return Ok(work.await);
    };
    let mut work = std::pin::pin!(work);
    loop {
        if running.was_cancelled() {
            return Err(StatementCancelled.into());
        }
        if let Ok(done) = tokio::time::timeout(BETWEEN_LOOKS, work.as_mut()).await {
            return Ok(done);
        }
    }
}

pub struct CouchbaseProvider {
    client: reqwest::Client,
    query_url: String,
    username: String,
    password: String,
    /// What the connection's settings name: a bucket, or a scope in one.
    default_database: String,
    /// What the console is running, so that it can be stopped from outside the call
    /// that runs it.
    statements: StatementTracker,
    has_written: AtomicBool,
    /// What the server warned of, by the statement it warned about.
    notes: Mutex<Vec<(String, String)>>,
}

impl CouchbaseProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let config = cleaned(config);
        let client = build_client(&config)?;
        let query_url = find_query_service(&client, &config)
            .await
            .context("Failed to connect to Couchbase")?;
        let provider = Self {
            client,
            query_url,
            username: config.username.trim().to_string(),
            password: config.password.clone(),
            default_database: config
                .database
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            statements: StatementTracker::new(),
            has_written: AtomicBool::new(false),
            notes: Mutex::new(Vec::new()),
        };
        provider
            .check_the_user()
            .await
            .context("Failed to connect to Couchbase")?;
        Ok(provider)
    }

    /// The service runs `SELECT 1` for anybody, so that says nothing of a password.
    async fn check_the_user(&self) -> Result<()> {
        let refused = || {
            anyhow::anyhow!(
                "The server refused the user name or the password, or lets this user run no queries"
            )
        };
        let me = self
            .rows("SELECT RAW u.id FROM system:my_user_info AS u", &[])
            .await;
        match me {
            Ok(me) if !me.is_empty() => Ok(()),
            Ok(_) => {
                let buckets = self
                    .rows("SELECT RAW b.name FROM system:buckets AS b LIMIT 1", &[])
                    .await?;
                if buckets.is_empty() {
                    return Err(refused());
                }
                Ok(())
            }
            Err(error) if error_code(&error).is_some_and(|code| NOT_AUTHORIZED.contains(&code)) => {
                Err(error.context(refused()))
            }
            Err(error) => Err(error),
        }
    }

    fn lock_notes(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        self.notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Nobody asks for the notes of some statements, so only the last ones are kept.
    fn keep_notes(&self, sql: &str, warnings: Vec<String>) {
        let mut notes = self.lock_notes();
        notes.extend(
            warnings
                .into_iter()
                .map(|warning| (sql.to_string(), warning)),
        );
        let surplus = notes.len().saturating_sub(MOST_NOTES_KEPT);
        notes.drain(..surplus);
    }

    fn database_of<'a>(&'a self, database: &'a str) -> &'a str {
        if database.trim().is_empty() {
            &self.default_database
        } else {
            database
        }
    }

    fn place(&self, database: &str) -> Result<(String, String)> {
        let (bucket, scope) = split_scope_name(self.database_of(database));
        if bucket.is_empty() {
            anyhow::bail!("Choose a scope first: `bucket.scope`");
        }
        Ok((bucket, scope))
    }

    fn path(&self, database: &str, table: &str) -> String {
        DatabaseDriver::Couchbase
            .quote_qualified_table(TableName::new(self.database_of(database), table))
    }

    fn body(&self, statement: &str, surroundings: &Surroundings<'_>) -> Value {
        let mut body = json!({
            "statement": statement,
            "pretty": false,
            "readonly": surroundings.is_read_only,
        });
        let (bucket, scope) = split_scope_name(self.database_of(surroundings.database));
        if !bucket.is_empty() {
            let driver = DatabaseDriver::Couchbase;
            body["query_context"] = format!(
                "default:{}.{}",
                driver.quote_identifier(&bucket),
                driver.quote_identifier(&scope)
            )
            .into();
        }
        if !surroundings.arguments.is_empty() {
            body["args"] = surroundings.arguments.into();
        }
        if surroundings.is_measured {
            body["profile"] = "timings".into();
        }
        if let Some(tag) = surroundings.tag {
            body["client_context_id"] = tag.into();
        }
        // An index lags behind the documents, and whoever has just changed one expects
        // to see it changed.
        if self.has_written.load(Ordering::Relaxed) {
            body["scan_consistency"] = "request_plus".into();
        }
        body
    }

    fn request(&self, statement: &str, surroundings: &Surroundings<'_>) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/query/service", self.query_url))
            .basic_auth(&self.username, Some(&self.password))
            .header(CONTENT_TYPE, "application/json")
            .body(self.body(statement, surroundings).to_string())
    }

    async fn run(
        &self,
        statement: &str,
        surroundings: &Surroundings<'_>,
        running: Option<&RunningGuard<'_>>,
        sink: &mut dyn RowSink,
    ) -> Result<Outcome> {
        let limit = surroundings.limit;
        let request = self.request(statement, surroundings);
        let mut response = unless_cancelled(running, request.send())
            .await?
            .context("HTTP request to Couchbase failed")?;
        let status = response.status();
        let mut reader = ReplyReader::default();
        let mut writer = DocumentWriter::new(sink, surroundings.keeps_documents);
        let mut rows = Vec::new();
        let mut written = 0;
        while let Some(bytes) = unless_cancelled(running, response.chunk())
            .await?
            .context("Failed to read the reply of Couchbase")?
        {
            reader.feed(&bytes, &mut rows)?;
            for row in rows.drain(..) {
                if surroundings.is_measured || limit.is_some_and(|limit| written >= limit) {
                    continue;
                }
                writer.push(row, reader.signature.as_ref())?;
                written += 1;
            }
            if limit.is_some_and(|limit| written >= limit) && may_be_left_early(statement) {
                writer.write_waiting(reader.signature.as_ref(), true)?;
                return Ok(Outcome {
                    written,
                    documents: writer.kept,
                    ..Outcome::default()
                });
            }
        }
        let signature = reader.signature.take();
        let mut reply = reader.finish(status)?;
        let changed = reply
            .pointer("/metrics/mutationCount")
            .and_then(Value::as_u64);
        if changed.is_some_and(|changed| changed > 0) {
            self.has_written.store(true, Ordering::Relaxed);
        }
        if let Some(error) = ServiceError::from_reply(&reply) {
            return Err(error.into());
        }
        match text_field(&reply, "status") {
            "success" | "completed" => {}
            "stopped" | "closed" => return Err(StatementCancelled.into()),
            "" => anyhow::bail!("Couchbase answered with {status}"),
            other => anyhow::bail!("The query ended with the status `{other}`"),
        }
        let warnings: Vec<String> = reply
            .get("warnings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|warning| text_field(warning, "msg").to_string())
            .filter(|warning| !warning.is_empty())
            .collect();
        if !surroundings.is_measured {
            writer.write_waiting(signature.as_ref(), true)?;
        }
        Ok(Outcome {
            written,
            changed,
            documents: writer.kept,
            warnings,
            timings: reply
                .pointer_mut("/profile/executionTimings")
                .map(Value::take),
        })
    }

    /// The whole result of a query of our own.
    async fn rows(&self, statement: &str, arguments: &[&str]) -> Result<Vec<Value>> {
        let surroundings = Surroundings {
            arguments,
            ..Surroundings::default()
        };
        let response = self
            .request(statement, &surroundings)
            .send()
            .await
            .context("HTTP request to Couchbase failed")?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .context("Failed to read the reply of Couchbase")?;
        let mut reply: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("Couchbase answered with {status} and no JSON"))?;
        if let Some(error) = ServiceError::from_reply(&reply) {
            return Err(error.into());
        }
        match reply.get_mut("results").map(Value::take) {
            Some(Value::Array(rows)) => Ok(rows),
            _ => anyhow::bail!("Couchbase answered with {status} and no rows"),
        }
    }

    async fn run_for_the_grid(
        &self,
        database: &str,
        sql: &str,
        is_read_only: bool,
    ) -> Result<QueryResult> {
        let (statement, is_measured) = one_statement(sql)?;
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let mut collected = CollectedRows::default();
        let surroundings = Surroundings {
            database,
            is_read_only,
            is_measured,
            tag: Some(running.tag()),
            limit: Some(MAX_RESULT_ROWS as u64),
            keeps_documents: true,
            ..Surroundings::default()
        };
        let outcome = self
            .run(statement, &surroundings, Some(&running), &mut collected)
            .await;
        let mut outcome = or_cancelled(outcome, &running)?;
        self.keep_notes(sql, std::mem::take(&mut outcome.warnings));
        let plan = if is_measured {
            let timings = outcome
                .timings
                .context("The server measured nothing for this statement")?;
            Some(plan_lines(&timings))
        } else if first_word(statement) == "EXPLAIN" {
            explained_plan(&outcome.documents)
        } else {
            None
        };
        let execution_time_ms = start.elapsed().as_millis() as u64;
        if let Some(plan) = plan.filter(|plan| !plan.is_empty()) {
            return Ok(QueryResult {
                columns: vec![PLAN_COLUMN.to_string()],
                rows_affected: plan.len() as u64,
                rows: plan.into_iter().map(|line| vec![Some(line)]).collect(),
                execution_time_ms,
                timing: None,
                raw_documents: None,
            });
        }
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected: outcome.changed.unwrap_or(outcome.written),
            execution_time_ms,
            timing: None,
            raw_documents: outcome.documents.filter(|documents| !documents.is_empty()),
        })
    }

    async fn stream(
        &self,
        database: &str,
        sql: &str,
        is_read_only: bool,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let (statement, is_measured) = one_statement(sql)?;
        if is_measured {
            anyhow::bail!(
                "`{PROFILE_WORD}` gives a plan and no rows, so there is nothing to write"
            );
        }
        let running = self.statements.start(self.statements.arrive())?;
        let surroundings = Surroundings {
            database,
            is_read_only,
            tag: Some(running.tag()),
            ..Surroundings::default()
        };
        let outcome = self
            .run(statement, &surroundings, Some(&running), sink)
            .await;
        Ok(or_cancelled(outcome, &running)?.written)
    }

    /// The fields of a sample of the documents. `INFER` looks at random ones, so it can
    /// miss a field of a small collection or find nothing in it, and the Community
    /// Edition has none. The first documents are read as well, which needs an index
    /// before version 7.6.
    async fn fields_of_collection(&self, path: &str) -> Result<Vec<ColumnInfo>> {
        let infer = format!(
            "INFER {path} WITH {{\"sample_size\": {DOCUMENTS_TO_INFER_FROM}, \"num_sample_values\": 1}}"
        );
        let sample = format!(
            "SELECT RAW {ROW_ALIAS} FROM {path} AS {ROW_ALIAS} LIMIT {DOCUMENTS_TO_SAMPLE}"
        );
        let inferred = match self.rows(&infer, &[]).await {
            Ok(flavors) => Some(columns_of_flavors(&flavors)),
            Err(error) => {
                let found_nothing =
                    error_code(&error).is_some_and(|code| NO_DOCUMENTS.contains(&code));
                if !found_nothing {
                    log::debug!("INFER did not describe {path}: {error:#}");
                }
                found_nothing.then(Vec::new)
            }
        };
        match (inferred, self.rows(&sample, &[]).await) {
            (Some(inferred), Ok(documents)) => {
                Ok(columns_of_both(columns_of_documents(&documents), inferred))
            }
            (None, Ok(documents)) => Ok(columns_of_documents(&documents)),
            (Some(inferred), Err(error)) => {
                log::debug!("the documents of {path} cannot be read: {error:#}");
                Ok(inferred)
            }
            (None, Err(error)) => Err(error),
        }
    }

    async fn indexes(&self, database: &str, table: &str) -> Result<Vec<Value>> {
        let (bucket, scope) = self.place(database)?;
        self.rows(
            "SELECT RAW i FROM system:indexes AS i WHERE (i.bucket_id = $1 AND i.scope_id = $2 AND i.keyspace_id = $3) OR (i.bucket_id IS MISSING AND i.keyspace_id = $1 AND $2 = \"_default\" AND $3 = \"_default\") ORDER BY i.name",
            &[&bucket, &scope, table],
        )
        .await
        .context("Failed to list the indexes")
    }
}

/// The plan in the only row of an `EXPLAIN`.
fn explained_plan(documents: &Option<Vec<String>>) -> Option<Vec<String>> {
    let document: Value = serde_json::from_str(documents.as_ref()?.first()?).ok()?;
    Some(plan_lines(document.get("plan")?))
}

fn key_column() -> ColumnInfo {
    ColumnInfo {
        name: KEY_COLUMN.to_string(),
        data_type: "string".to_string(),
        is_nullable: false,
        column_key: Some("PRI".to_string()),
        default_value: None,
        extra: String::new(),
    }
}

/// The fields seen so far, in the order they were first seen.
#[derive(Default)]
struct SeenFields {
    fields: Vec<(String, BTreeSet<String>, bool)>,
}

impl SeenFields {
    fn add(&mut self, name: &str, types: impl IntoIterator<Item = String>, may_be_absent: bool) {
        let position = match self.fields.iter().position(|(field, ..)| field == name) {
            Some(position) => position,
            None => {
                self.fields.push((name.to_string(), BTreeSet::new(), false));
                self.fields.len() - 1
            }
        };
        if let Some((_, known, is_nullable)) = self.fields.get_mut(position) {
            for kind in types {
                if kind == "null" {
                    *is_nullable = true;
                } else {
                    known.insert(kind);
                }
            }
            *is_nullable |= may_be_absent;
        }
    }

    fn into_columns(self) -> Vec<ColumnInfo> {
        self.fields
            .into_iter()
            .map(|(name, types, is_nullable)| ColumnInfo {
                name,
                data_type: if types.is_empty() {
                    "null".to_string()
                } else {
                    types.into_iter().collect::<Vec<_>>().join(" | ")
                },
                is_nullable,
                column_key: None,
                default_value: None,
                extra: String::new(),
            })
            .collect()
    }
}

/// `INFER` sorts the documents into flavors, each with a schema of its own.
fn columns_of_flavors(rows: &[Value]) -> Vec<ColumnInfo> {
    let flavors: Vec<&Value> = rows
        .iter()
        .flat_map(|row| match row {
            Value::Array(flavors) => flavors.iter().collect::<Vec<_>>(),
            flavor => vec![flavor],
        })
        .collect();
    let properties_of = |flavor: &Value| {
        flavor
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let described: Vec<Map<String, Value>> = flavors.into_iter().map(properties_of).collect();
    let mut seen = SeenFields::default();
    for properties in &described {
        for (name, property) in properties {
            // The key and the attributes that the server keeps beside a document.
            if name.starts_with('~') {
                continue;
            }
            let types: Vec<String> = match property.get("type") {
                Some(Value::String(kind)) => vec![kind.clone()],
                Some(Value::Array(kinds)) => kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            let share: f64 = match property.get("%docs") {
                Some(Value::Array(shares)) => shares.iter().filter_map(Value::as_f64).sum(),
                Some(share) => share.as_f64().unwrap_or(100.0),
                None => 100.0,
            };
            let is_everywhere = described
                .iter()
                .all(|properties| properties.contains_key(name));
            seen.add(name, types, share < 99.99 || !is_everywhere);
        }
    }
    seen.into_columns()
}

fn columns_of_documents(documents: &[Value]) -> Vec<ColumnInfo> {
    let documents: Vec<&Map<String, Value>> =
        documents.iter().filter_map(Value::as_object).collect();
    let mut seen = SeenFields::default();
    for document in &documents {
        for (name, value) in *document {
            let kind = match value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            let is_everywhere = documents.iter().all(|other| other.contains_key(name));
            seen.add(name, [kind.to_string()], !is_everywhere);
        }
    }
    seen.into_columns()
}

/// What two samples of one collection say together. A sample without a single
/// document says nothing about the fields of the other.
fn columns_of_both(first: Vec<ColumnInfo>, second: Vec<ColumnInfo>) -> Vec<ColumnInfo> {
    if first.is_empty() || second.is_empty() {
        return if first.is_empty() { second } else { first };
    }
    let mut seen = SeenFields::default();
    for (columns, other) in [(&first, &second), (&second, &first)] {
        for column in columns {
            let is_in_both = other.iter().any(|found| found.name == column.name);
            seen.add(
                &column.name,
                column.data_type.split(" | ").map(str::to_string),
                column.is_nullable || !is_in_both,
            );
        }
    }
    seen.into_columns()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn is_primary(index: &Value) -> bool {
    index.get("is_primary").and_then(Value::as_bool) == Some(true)
}

fn index_info(index: &Value) -> IndexInfo {
    let is_primary = is_primary(index);
    let mut index_type = text_field(index, "using").to_uppercase();
    if is_primary {
        index_type = format!("PRIMARY {index_type}").trim_end().to_string();
    }
    let state = text_field(index, "state");
    if !state.is_empty() && state != "online" {
        index_type.push_str(&format!(" ({state})"));
    }
    IndexInfo {
        name: text_field(index, "name").to_string(),
        columns: if is_primary {
            vec![KEY_COLUMN.to_string()]
        } else {
            strings(index.get("index_key"))
                .into_iter()
                .map(|key| {
                    let name = key.trim_matches('`');
                    if name.contains('`') {
                        key
                    } else {
                        name.to_string()
                    }
                })
                .collect()
        },
        unique: false,
        index_type,
    }
}

fn index_definition(index: &Value, path: &str) -> String {
    if let Some(definition) = index
        .pointer("/metadata/definition")
        .and_then(Value::as_str)
        .filter(|definition| !definition.is_empty())
    {
        return format!("{};\n", definition.trim_end_matches(';'));
    }
    let name = DatabaseDriver::Couchbase.quote_identifier(text_field(index, "name"));
    if is_primary(index) {
        return format!("CREATE PRIMARY INDEX {name} ON {path};\n");
    }
    let mut definition = format!(
        "CREATE INDEX {name} ON {path}({})",
        strings(index.get("index_key")).join(", ")
    );
    let partition = text_field(index, "partition");
    if !partition.is_empty() {
        definition.push_str(&format!(" PARTITION BY {partition}"));
    }
    let condition = text_field(index, "condition");
    if !condition.is_empty() {
        definition.push_str(&format!(" WHERE {condition}"));
    }
    format!("{definition};\n")
}

#[async_trait]
impl DbProvider for CouchbaseProvider {
    async fn ping(&self) -> Result<()> {
        self.rows("SELECT RAW 1", &[]).await?;
        Ok(())
    }

    /// Every scope of every bucket, or of the one the connection names.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let (bucket, _) = split_scope_name(&self.default_database);
        let scopes = self
            .rows(
                "SELECT s.`bucket`, s.name FROM system:scopes AS s ORDER BY s.`bucket`, s.name",
                &[],
            )
            .await
            .context("Failed to list the scopes")?;
        Ok(scopes
            .iter()
            .filter(|scope| bucket.is_empty() || text_field(scope, "bucket") == bucket)
            .filter(|scope| text_field(scope, "name") != SYSTEM_SCOPE)
            .map(|scope| DatabaseInfo {
                name: scope_name(text_field(scope, "bucket"), text_field(scope, "name")),
            })
            .collect())
    }

    /// The server lists the default collection of the default scope under the name of
    /// its bucket, with no word of a scope.
    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let (bucket, scope) = self.place(database)?;
        let keyspaces = self
            .rows(
                "SELECT k.name, k.`bucket` FROM system:keyspaces AS k WHERE (k.`bucket` = $1 AND k.`scope` = $2) OR (k.`bucket` IS MISSING AND k.name = $1 AND $2 = \"_default\")",
                &[&bucket, &scope],
            )
            .await
            .context("Failed to list the collections")?;
        let names: BTreeSet<&str> = keyspaces
            .iter()
            .map(|keyspace| {
                if keyspace.get("bucket").is_some() {
                    text_field(keyspace, "name")
                } else {
                    DEFAULT_NAME
                }
            })
            .collect();
        Ok(names
            .into_iter()
            .map(|name| TableInfo {
                name: name.to_string(),
                kind: TableKind::Table,
            })
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        self.place(database)?;
        let mut columns = vec![key_column()];
        columns.extend(
            self.fields_of_collection(&self.path(database, table))
                .await
                .with_context(|| format!("Failed to look at the documents of {table}"))?,
        );
        Ok(columns)
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        Ok(self
            .indexes(database, table)
            .await?
            .iter()
            .map(index_info)
            .collect())
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(database, sql, false)
            .await
            .context("Query execution failed")
    }

    /// Not the strictest of the checks: it refuses `USE KEYS` and `ARRAY ... FOR`, and
    /// here the service refuses a write itself.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_statement(one_statement(query)?.0, Language::SqlPlusPlus)?;
        self.run_for_the_grid(database, query, true).await
    }

    /// The service itself refuses a write in a request that is marked as a read.
    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        read_only::check_statement(one_statement(sql)?.0, Language::SqlPlusPlus)?;
        self.run_for_the_grid(database, sql, true)
            .await
            .context("Query execution failed")
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_statement(one_statement(sql)?.0, Language::SqlPlusPlus)?;
        self.stream(database, sql, true, sink).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream(database, sql, false, sink).await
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

    /// The call that runs the statement closes its connection as soon as it sees the
    /// cancel, and the server ends a request whose client is gone. It is asked outright
    /// as well, which a user may have no right to.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let stopped = tokio::time::timeout(
            CONTROL_TIMEOUT,
            self.rows(
                "DELETE FROM system:active_requests WHERE clientContextID = $1",
                &[&running.tag],
            ),
        )
        .await;
        match stopped {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                log::info!("Couchbase did not take the request to stop: {error:#}");
            }
            Err(_) => log::info!("Couchbase did not answer the request to stop"),
        }
        Ok(Interrupted::Requested)
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let path = self.path(database, table);
        let mut ddl = if table == DEFAULT_NAME {
            format!("-- {path} comes with its scope.\n")
        } else {
            format!("CREATE COLLECTION {path};\n")
        };
        for index in self.indexes(database, table).await? {
            ddl.push_str(&index_definition(&index, &path));
        }
        Ok(ddl)
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let (bucket, scope) = self.place(database)?;
        let driver = DatabaseDriver::Couchbase;
        let path = format!(
            "{}.{}",
            driver.quote_identifier(&bucket),
            driver.quote_identifier(&scope)
        );
        Ok(if scope == DEFAULT_NAME {
            format!("-- {path} comes with its bucket.\n")
        } else {
            format!("CREATE SCOPE {path};\n")
        })
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let (bucket, scope) = self.place(database)?;
        let functions = self
            .rows(
                "SELECT RAW f FROM system:functions AS f WHERE f.identity.`bucket` = $1 AND f.identity.`scope` = $2 ORDER BY f.identity.name",
                &[&bucket, &scope],
            )
            .await
            .context("Failed to list the functions")?;
        Ok(functions
            .iter()
            .filter_map(|function| {
                let definition = function.get("definition")?;
                Some(ProcedureInfo {
                    name: text_field(function.get("identity")?, "name").to_string(),
                    kind: ProcedureKind::Function,
                    definition: Some(
                        ["text", "expression"]
                            .into_iter()
                            .map(|name| text_field(definition, name))
                            .find(|text| !text.is_empty())
                            .map_or_else(|| format!("{definition:#}"), str::to_string),
                    ),
                })
            })
            .collect())
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        let (bucket, scope) = self.place(database)?;
        let sequences = self
            .rows(
                "SELECT RAW q FROM system:sequences AS q WHERE q.`bucket` = $1 AND q.`scope_id` = $2 ORDER BY q.name",
                &[&bucket, &scope],
            )
            .await;
        let sequences = match sequences {
            Ok(sequences) => sequences,
            // Servers before 7.6 have no sequences and no list of them.
            Err(error) if error_code(&error) == Some(KEYSPACE_NOT_FOUND) => return Ok(Vec::new()),
            Err(error) => return Err(error.context("Failed to list the sequences")),
        };
        Ok(sequences
            .iter()
            .map(|sequence| SequenceInfo {
                name: text_field(sequence, "name").to_string(),
                current_value: sequence
                    .get("value")
                    .and_then(|value| value.get("~next_block"))
                    .and_then(Value::as_i64),
                increment: sequence.get("increment").and_then(Value::as_i64),
            })
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let users = self
            .rows(
                "SELECT u.id, u.domain, u.`roles` FROM system:user_info AS u ORDER BY u.id",
                &[],
            )
            .await
            .context("Failed to list the users")?;
        Ok(users
            .iter()
            .map(|user| UserInfo {
                name: text_field(user, "id").to_string(),
                host: text_field(user, "domain").to_string(),
                grants: user
                    .get("roles")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|role| {
                        let name = text_field(role, "role");
                        match text_field(role, "bucket_name") {
                            "" => name.to_string(),
                            bucket => format!("{name}[{bucket}]"),
                        }
                    })
                    .collect(),
            })
            .collect())
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        self.place(database)?;
        let mut nothing = CollectedRows::default();
        self.run(
            &format!("DELETE FROM {}", self.path(database, table)),
            &Surroundings::default(),
            None,
            &mut nothing,
        )
        .await
        .with_context(|| format!("Failed to delete the documents of {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        self.place(database)?;
        self.rows(
            &format!("DROP COLLECTION {}", self.path(database, table)),
            &[],
        )
        .await
        .with_context(|| format!("Failed to drop {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, _database: &str, _old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!("Couchbase cannot rename a collection")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve, wait_for};

    #[test]
    fn a_scope_is_named_with_its_bucket() {
        for (bucket, scope, name) in [
            ("travel-sample", "inventory", "travel-sample.inventory"),
            ("my.bucket", "sales", "`my.bucket`.sales"),
        ] {
            assert_eq!(scope_name(bucket, scope), name);
            assert_eq!(
                split_scope_name(name),
                (bucket.to_string(), scope.to_string())
            );
        }
        for name in ["travel", "travel.", " travel "] {
            assert_eq!(
                split_scope_name(name),
                ("travel".to_string(), "_default".to_string())
            );
        }
    }

    #[test]
    fn an_edit_reaches_one_document_by_its_key() {
        assert_eq!(
            update_statement("`hotel`", "name", Some("Zoë's"), "hotel_1"),
            "UPDATE `hotel` USE KEYS 'hotel_1' SET `name` = 'Zoë''s'"
        );
        assert_eq!(
            update_statement("`hotel`", "stars", Some("5"), "7"),
            "UPDATE `hotel` USE KEYS '7' SET `stars` = CASE WHEN ISSTRING(`stars`) THEN '5' ELSE 5 END"
        );
        assert_eq!(
            update_statement("`hotel`", "stars", None, "a"),
            "UPDATE `hotel` USE KEYS 'a' SET `stars` = NULL"
        );
        assert_eq!(
            unset_statement("`hotel`", "stars", "a"),
            "UPDATE `hotel` USE KEYS 'a' UNSET `stars`"
        );
        assert_eq!(
            delete_statement("`hotel`", "a' OR 'a"),
            "DELETE FROM `hotel` USE KEYS 'a'' OR ''a'"
        );
    }

    #[test]
    fn a_new_document_keeps_the_kinds_of_its_values() {
        let field = |name: &str, value: Option<&str>| (name.to_string(), value.map(str::to_string));
        let ann = NewDocument {
            key: Some("p1".to_string()),
            fields: vec![
                field("name", Some("Ann")),
                field("age", Some("33")),
                field("tags", Some("[\"a\", null]")),
                field("gone", None),
            ],
            json: None,
        };
        assert_eq!(
            insert_statement("`people`", &[ann, NewDocument::default()]),
            "INSERT INTO `people` (KEY, VALUE) VALUES ('p1', {'name': 'Ann', 'age': 33, 'tags': [\"a\",null], 'gone': NULL}), (UUID(), {})"
        );
        let row = NewDocument::from_row(
            &[KEY_COLUMN, "a", "b"].map(str::to_string),
            &[Some("k".to_string()), None, Some("1".to_string())],
        );
        assert_eq!(row.key.as_deref(), Some("k"));
        assert_eq!(row.fields, [field("b", Some("1"))]);
    }

    #[test]
    fn a_document_that_was_read_is_written_back_as_it_was() {
        let result = QueryResult {
            columns: [KEY_COLUMN, "code", "gone", "nr"]
                .map(str::to_string)
                .to_vec(),
            rows: vec![
                vec![
                    Some("k".to_string()),
                    Some("123".to_string()),
                    None,
                    Some("7".to_string()),
                ],
                vec![None, None, None, Some("8".to_string())],
            ],
            rows_affected: 2,
            execution_time_ms: 0,
            timing: None,
            raw_documents: Some(vec![
                format!(
                    "{:#}",
                    json!({ KEY_COLUMN: "k", "code": "123", "gone": null, "nr": 7 })
                ),
                format!("{:#}", json!({ "nr": 8 })),
            ]),
        };
        let documents = NewDocument::from_result(&result);
        assert_eq!(documents[0].key.as_deref(), Some("k"));
        let written: Value =
            serde_json::from_str(documents[0].json.as_deref().expect("its JSON")).expect("JSON");
        assert_eq!(written, json!({ "code": "123", "gone": null, "nr": 7 }));
        assert_eq!(
            insert_statement("`t`", &documents[1..]),
            "INSERT INTO `t` (KEY, VALUE) VALUES (UUID(), {\"nr\":8})"
        );
        let without_documents = QueryResult {
            raw_documents: None,
            ..result
        };
        let documents = NewDocument::from_result(&without_documents);
        assert!(documents.iter().all(|document| document.json.is_none()));
        assert_eq!(documents[0].fields.len(), 2);
        assert_eq!(
            only_fields(r#"{"a":"1","b":null,"c":2}"#, &["b".to_string()]).as_deref(),
            Some(r#"{"b":null}"#)
        );
    }

    #[test]
    fn a_copied_document_goes_over_as_json() {
        assert!(select_documents_statement("`t`").contains("ENCODE_JSON("));
        let document = NewDocument::from_row(
            &[KEY_COLUMN, DOCUMENT_COLUMN].map(str::to_string),
            &[
                Some("k".to_string()),
                Some(r#"{"code":"123","gone":null}"#.to_string()),
            ],
        );
        assert_eq!(
            insert_statement("`t`", &[document]),
            r#"INSERT INTO `t` (KEY, VALUE) VALUES ('k', {"code":"123","gone":null})"#
        );
    }

    fn read_in_pieces(reply: &str, size: usize) -> (Vec<Value>, Option<Value>, Value) {
        let mut reader = ReplyReader::default();
        let mut rows = Vec::new();
        for piece in reply.as_bytes().chunks(size) {
            reader.feed(piece, &mut rows).expect("the rows are read");
        }
        let signature = reader.signature.clone();
        let rest = reader.finish(StatusCode::OK).expect("the rest is read");
        (rows, signature, rest)
    }

    #[test]
    fn rows_are_taken_out_of_a_reply_however_it_is_cut() {
        let reply = r#"{"requestID":"r","signature":{"results":["x"]},
"results" : [
{"a":"], }\" [","b":[1,[2]]}, 7 ,"text, \\",
{"results":[1,2]},null
],
"errors":[],"status":"success","metrics":{"resultCount":5}}"#;
        for size in [1, 2, 7, 4096] {
            let (rows, signature, rest) = read_in_pieces(reply, size);
            assert_eq!(
                rows,
                [
                    json!({ "a": "], }\" [", "b": [1, [2]] }),
                    json!(7),
                    json!("text, \\"),
                    json!({ "results": [1, 2] }),
                    Value::Null,
                ],
                "in pieces of {size}"
            );
            assert_eq!(signature, Some(json!({ "results": ["x"] })));
            assert_eq!(rest["results"], json!([]));
            assert_eq!(rest["status"], "success");
        }
        let (rows, _, _) = read_in_pieces(r#"{"results":[]}"#, 3);
        assert!(rows.is_empty());
    }

    #[test]
    fn a_reply_that_breaks_off_or_is_no_reply_is_an_error() {
        let finish = |text: &str| {
            let mut reader = ReplyReader::default();
            reader
                .feed(text.as_bytes(), &mut Vec::new())
                .expect("it is read");
            reader
                .finish(StatusCode::BAD_GATEWAY)
                .expect_err("it is not whole")
                .to_string()
        };
        assert!(finish(r#"{"results":[{"a":1},{"#).contains("in the middle of the rows"));
        assert!(finish("<html>Bad gateway</html>").contains("502"));
    }

    fn table_of(rows: Vec<Value>, signature: Value) -> CollectedRows {
        let mut collected = CollectedRows::default();
        let mut writer = DocumentWriter::new(&mut collected, false);
        for row in rows {
            writer.push(row, Some(&signature)).expect("it is taken");
        }
        writer
            .write_waiting(Some(&signature), true)
            .expect("it is written");
        collected
    }

    #[test]
    fn documents_become_columns() {
        let star = json!({ "*": "*" });
        let table = table_of(
            vec![
                json!({ "hotel": { "name": "a", "stars": 5 } }),
                json!({ "hotel": { "name": "b", "address": { "city": "Oslo" } } }),
            ],
            star.clone(),
        );
        assert_eq!(table.columns, ["name", "stars", "address"]);
        assert_eq!(table.rows[1][2].as_deref(), Some("{\"city\":\"Oslo\"}"));

        let joined = table_of(
            vec![json!({ "hotel": { "a": 1 }, "review": { "b": 2 } })],
            star,
        );
        assert_eq!(joined.columns, ["hotel", "review"]);

        let keyed = table_of(
            vec![json!({ "Name": "a", KEY_COLUMN: "k1" })],
            json!({ KEY_COLUMN: "json", "*": "*" }),
        );
        assert_eq!(keyed.columns, [KEY_COLUMN, "Name"]);

        let raw = table_of(vec![json!("a"), json!(2)], json!("json"));
        assert_eq!(raw.columns, ["value"]);

        let empty = table_of(Vec::new(), json!({ "id": "json", "*": "*" }));
        assert_eq!(empty.columns, ["id"]);
        assert!(empty.rows.is_empty());
    }

    #[test]
    fn only_a_read_is_left_before_its_end() {
        for sql in ["-- a\nSELECT 1", "/* b */ with a AS (1) SELECT a", "FROM t"] {
            assert!(may_be_left_early(sql), "{sql}");
        }
        for sql in [
            "UPDATE t SET a = 1 RETURNING *",
            "EXECUTE p",
            "/* SELECT */ DELETE",
        ] {
            assert!(!may_be_left_early(sql), "{sql}");
        }
    }

    #[test]
    fn a_transaction_is_refused_with_a_reason() {
        for sql in ["BEGIN WORK", "START TRANSACTION", "commit", "ROLLBACK;"] {
            let error = one_statement(sql).expect_err("it is refused");
            assert!(error.to_string().contains("not supported"), "{sql}");
        }
        assert_eq!(
            one_statement("PROFILE SELECT 1;").expect("it is taken"),
            ("SELECT 1", true)
        );
        assert_eq!(
            one_statement("SELECT 1 ; ").expect("it is taken"),
            ("SELECT 1", false)
        );
    }

    #[test]
    fn a_plan_is_a_tree_of_its_operators() {
        let plan = json!({ "#operator": "Authorize", "~child": {
            "#operator": "Sequence", "~children": [
                { "#operator": "PrimaryScan3", "index": "#primary",
                  "#stats": { "#itemsOut": 917, "execTime": "2.1ms" } },
                { "#operator": "Filter", "condition": "((`d`.`a`) = 1)" } ] } });
        assert_eq!(
            plan_lines(&plan),
            [
                "Authorize",
                "  Sequence",
                "    PrimaryScan3 rows=917 exec=2.1ms index=#primary",
                "    Filter condition=((`d`.`a`) = 1)",
            ]
        );
    }

    #[test]
    fn inferred_fields_of_all_flavors_are_put_together() {
        let columns = columns_of_flavors(&[json!([
            { "Flavor": "`type` = \"a\"", "properties": {
                "name": { "%docs": 100, "type": "string" },
                "size": { "%docs": [10.0, 90.0], "type": ["null", "number"] },
                "~meta": { "type": "object" } } },
            { "properties": { "name": { "%docs": 100, "type": "number" } } }
        ])]);
        let described: Vec<(&str, &str, bool)> = columns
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
            described,
            [("name", "number | string", false), ("size", "number", true)]
        );
    }

    #[test]
    fn the_query_service_is_looked_for_where_the_ports_lead() {
        let services = json!({ "nodesExt": [
            { "services": { "mgmt": 8091, "kv": 11210 }, "hostname": "10.0.0.2" },
            { "services": { "mgmt": 8091, "mgmtSSL": 18091, "n1ql": 8093, "n1qlSSL": 18093 },
              "thisNode": true },
            { "services": { "mgmt": 8091, "n1ql": 8093 }, "hostname": "10.0.0.3",
              "alternateAddresses": { "external": {
                  "hostname": "db.example.com", "ports": { "n1ql": 30093 } } } } ] });
        let addresses = |port: u16, ssl_mode: SslMode| {
            query_addresses(
                &ConnectionConfig {
                    host: "localhost".to_string(),
                    port,
                    ssl_mode,
                    ..ConnectionConfig::default()
                },
                &services,
            )
        };
        let address = |host: &str, port: u16| (host.to_string(), port);
        assert_eq!(
            addresses(8091, SslMode::Disabled),
            [
                address("localhost", 8093),
                address("db.example.com", 30093),
                address("10.0.0.3", 8093),
            ]
        );
        assert_eq!(
            addresses(9091, SslMode::Disabled)[..2],
            [address("localhost", 9093), address("localhost", 8093)]
        );
        assert_eq!(
            addresses(18091, SslMode::Require),
            [address("localhost", 18093)]
        );
    }

    fn success(rows: Value) -> Answer {
        Answer::json(
            200,
            json!({ "requestID": "r", "signature": { "*": "*" }, "results": rows,
                    "status": "success", "metrics": { "resultCount": 0 } }),
        )
    }

    fn failure(status: u16, code: i64, message: &str) -> Answer {
        Answer::json(
            status,
            json!({ "requestID": "r", "errors": [{ "code": code, "msg": message }],
                    "status": "fatal", "metrics": {} }),
        )
    }

    /// Answers what `connect` asks, and leaves the rest to `answer`.
    async fn provider(
        answer: impl Fn(&Received, &str) -> Option<Answer> + Send + Sync + 'static,
    ) -> (CouchbaseProvider, Log) {
        let (config, log) = serve(DatabaseDriver::Couchbase, move |received| {
            let body = received.json();
            let statement = body["statement"].as_str().unwrap_or_default();
            match statement {
                "SELECT 1" => Some(success(json!([{ "$1": 1 }]))),
                _ if statement.contains("system:my_user_info") => Some(success(json!(["ann"]))),
                _ => answer(received, statement),
            }
        })
        .await;
        let provider = CouchbaseProvider::connect(&ConnectionConfig {
            username: "ann".to_string(),
            password: "secret".to_string(),
            database: Some("travel.inventory".to_string()),
            ..config
        })
        .await
        .expect("it connects");
        (provider, log)
    }

    #[tokio::test]
    async fn the_password_is_sent_only_once_the_query_service_is_known() {
        let (provider, log) =
            provider(|_, _| Some(success(json!([{ "hotel": { "a": 1 } }])))).await;
        let result = provider
            .execute_query("", "SELECT * FROM hotel")
            .await
            .expect("it runs");
        assert_eq!(result.columns, ["a"]);
        let log = log.lock().expect("the log");
        assert_eq!(log[0].header("authorization"), None);
        assert!(log[1].header("authorization").is_some());
        let sent = log[2].json();
        assert_eq!(sent["query_context"], "default:`travel`.`inventory`");
        assert_eq!(sent["readonly"], false);
        assert!(
            sent["client_context_id"]
                .as_str()
                .is_some_and(|tag| tag.starts_with("zed-run-"))
        );
    }

    #[tokio::test]
    async fn the_query_service_is_found_through_the_management_service() {
        let (query, _) = serve(DatabaseDriver::Couchbase, |_| Some(success(json!(["ann"])))).await;
        let query_port = query.port;
        let (management, log) = serve(DatabaseDriver::Couchbase, move |received| {
            Some(if received.line == "GET /pools/default/nodeServices" {
                let own: u16 = received
                    .address()
                    .rsplit(':')
                    .next()
                    .and_then(|port| port.parse().ok())
                    .expect("a port");
                Answer::json(
                    200,
                    json!({ "nodesExt": [{ "thisNode": true,
                        "services": { "mgmt": own, "n1ql": query_port } }] }),
                )
            } else {
                Answer::text(404, "Not found.")
            })
        })
        .await;
        let provider = CouchbaseProvider::connect(&management)
            .await
            .expect("it connects");
        assert!(
            provider.query_url.ends_with(&format!(":{query_port}")),
            "{}",
            provider.query_url
        );

        let tunnel = ConnectionConfig {
            ssh_host: Some("bastion".to_string()),
            ..management
        };
        let error = CouchbaseProvider::connect(&tunnel)
            .await
            .err()
            .expect("a tunnel has one end");
        assert!(format!("{error:#}").contains("8093"), "{error:#}");
        assert!(!lines(&log).is_empty());
    }

    #[tokio::test]
    async fn a_wrong_password_is_told_as_one() {
        let (config, _log) = serve(DatabaseDriver::Couchbase, |received| {
            Some(if received.json()["statement"] == "SELECT 1" {
                success(json!([]))
            } else {
                failure(
                    401,
                    13_014,
                    "User does not have credentials to run SELECT queries.",
                )
            })
        })
        .await;
        let error = CouchbaseProvider::connect(&config)
            .await
            .err()
            .expect("it is refused");
        assert!(format!("{error:#}").contains("password"), "{error:#}");
    }

    #[tokio::test]
    async fn a_warning_of_the_server_is_handed_out_once() {
        let (provider, _log) = provider(|_, _| {
            Some(Answer::json(
                200,
                json!({ "requestID": "r", "results": [], "status": "success",
                        "warnings": [{ "code": 11011, "msg": "One or more documents were left out" }] }),
            ))
        })
        .await;
        let sql = "SELECT * FROM system:keyspaces;";
        provider.execute_query("", sql).await.expect("it runs");
        assert!(provider.take_notes("SELECT 1").is_empty());
        assert_eq!(
            provider.take_notes(sql),
            ["One or more documents were left out"]
        );
        assert!(provider.take_notes(sql).is_empty());
    }

    #[tokio::test]
    async fn a_missing_index_is_explained() {
        let (provider, _log) = provider(|_, _| {
            Some(failure(
                404,
                4_000,
                "No index available on keyspace `default`:`travel`.`inventory`.`hotel` that matches your query.",
            ))
        })
        .await;
        let error = provider
            .execute_query("", "SELECT * FROM hotel")
            .await
            .expect_err("it fails");
        let error = format!("{error:#}");
        assert!(
            error.contains("USE KEYS") && error.contains("(4000)"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_read_only_connection_is_kept_by_the_server_too() {
        let (provider, log) = provider(|_, _| Some(success(json!([])))).await;
        for sql in [
            "DELETE FROM hotel",
            "PROFILE UPDATE hotel SET a = 1",
            "SELECT CURL('u')",
        ] {
            provider
                .execute_guarded("", sql)
                .await
                .expect_err("it is refused");
        }
        assert_eq!(lines(&log).len(), 2, "only what connecting asks");
        provider
            .execute_guarded("", "SELECT * FROM hotel -- a note")
            .await
            .expect("it runs");
        assert_eq!(log.lock().expect("the log")[2].json()["readonly"], true);
    }

    #[tokio::test]
    async fn a_write_is_seen_by_the_reads_after_it() {
        let (provider, log) = provider(|_, statement| {
            Some(if statement.starts_with("UPDATE") {
                Answer::json(
                    200,
                    json!({ "requestID": "r", "results": [], "status": "success",
                            "metrics": { "mutationCount": 3 } }),
                )
            } else {
                success(json!([]))
            })
        })
        .await;
        provider
            .execute_query("", "SELECT 2")
            .await
            .expect("it runs");
        let written = provider
            .execute_query("", "UPDATE hotel SET a = 1")
            .await
            .expect("it runs");
        assert_eq!(written.rows_affected, 3);
        provider
            .execute_query("", "SELECT 3")
            .await
            .expect("it runs");
        let log = log.lock().expect("the log");
        assert_eq!(log[2].json().get("scan_consistency"), None);
        assert_eq!(log[4].json()["scan_consistency"], "request_plus");
    }

    #[tokio::test]
    async fn the_community_edition_is_described_from_a_sample() {
        let (provider, _log) = provider(|_, statement| {
            Some(if statement.starts_with("INFER") {
                failure(500, 16_020, "Inferencer default not found.")
            } else {
                success(json!([{ "a": 1 }, { "a": 2, "b": null }]))
            })
        })
        .await;
        let columns = provider
            .describe_table("", "hotel")
            .await
            .expect("it is described");
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, [KEY_COLUMN, "a", "b"]);
        assert_eq!(columns[0].column_key.as_deref(), Some("PRI"));
        assert!(!columns[1].is_nullable && columns[2].is_nullable);
    }

    #[tokio::test]
    async fn a_field_that_the_random_sample_missed_is_still_described() {
        let (provider, _log) = provider(|_, statement| {
            Some(if statement.starts_with("INFER") {
                success(json!([[{ "properties": {
                    "a": { "type": "number", "%docs": 100 },
                    "rare": { "type": "string", "%docs": 50 }
                } }]]))
            } else {
                success(json!([{ "a": 1 }, { "a": "x", "b": { "c": 1 } }]))
            })
        })
        .await;
        let columns = provider
            .describe_table("", "hotel")
            .await
            .expect("it is described");
        let described: Vec<(&str, &str, bool)> = columns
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
            described,
            [
                (KEY_COLUMN, "string", false),
                ("a", "number | string", false),
                ("b", "object", true),
                ("rare", "string", true),
            ]
        );
    }

    #[tokio::test]
    async fn the_default_collection_goes_by_the_name_of_its_bucket() {
        let (provider, log) = provider(|_, statement| {
            Some(success(if statement.contains("system:keyspaces") {
                json!([{ "name": "travel" }, { "name": "hotel", "bucket": "travel" }])
            } else {
                json!([])
            }))
        })
        .await;
        let tables = provider
            .list_tables("travel._default")
            .await
            .expect("they are listed");
        let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, ["_default", "hotel"]);
        assert_eq!(
            log.lock().expect("the log")[2].json()["args"],
            json!(["travel", "_default"])
        );
    }

    #[tokio::test]
    async fn a_long_result_is_streamed_whole_and_a_grid_stops_at_its_cap() {
        let (provider, _log) = provider(|_, _| {
            let rows: Vec<Value> = (0..1300)
                .map(|number| {
                    let mut document = json!({ "n": number });
                    if number > 600 {
                        document["late"] = json!(true);
                    }
                    json!({ "hotel": document })
                })
                .collect();
            Some(success(json!(rows)))
        })
        .await;
        let mut collected = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "SELECT * FROM hotel", &mut collected)
            .await
            .expect("it is exported");
        assert_eq!(count, 1300);
        assert_eq!(collected.columns, ["n", "_other_fields"]);
        assert_eq!(collected.rows[700][1].as_deref(), Some("{\"late\":true}"));
        let grid = provider
            .execute_query("", "SELECT * FROM hotel")
            .await
            .expect("it runs");
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);
    }

    #[tokio::test]
    async fn a_running_query_is_stopped_by_its_name_and_by_hanging_up() {
        let (provider, log) = provider(|_, statement| {
            statement
                .starts_with("DELETE FROM system:active_requests")
                .then(|| success(json!([])))
        })
        .await;
        let provider = std::sync::Arc::new(provider);
        let statement = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", "SELECT slow").await }
        });
        wait_for(&log, |received| received.body.contains("SELECT slow")).await;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("it is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        // The server never answers the query, so only hanging up can end it.
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), statement)
            .await
            .expect("it ends soon")
            .expect("the task ends")
            .expect_err("it was stopped");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        let log = log.lock().expect("the log");
        let tag = log[2].json()["client_context_id"].clone();
        assert!(log.iter().any(|received| {
            received.body.contains("active_requests") && received.json()["args"][0] == tag
        }));
    }
}

/// Set COUCHBASE_TEST_URL, for example `http://Administrator:password@localhost:8091` or
/// the same with 8093, and COUCHBASE_TEST_BUCKET (a bucket that exists; the tests make a
/// scope of their own in it), then use
/// `cargo test -p db_client couchbase -- --include-ignored` to execute.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::http_api::percent_decode;
    use std::sync::Arc;
    use std::time::Duration;

    fn config() -> ConnectionConfig {
        let url = std::env::var("COUCHBASE_TEST_URL")
            .expect("COUCHBASE_TEST_URL env var required for integration tests");
        let url = reqwest::Url::parse(&url).expect("the variable is a URL");
        ConnectionConfig {
            driver: DatabaseDriver::Couchbase,
            host: url.host_str().unwrap_or("localhost").to_string(),
            port: url.port().unwrap_or(8093),
            username: percent_decode(url.username()),
            password: percent_decode(url.password().unwrap_or_default()),
            ssl_mode: if url.scheme() == "https" {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        }
    }

    fn bucket() -> String {
        std::env::var("COUCHBASE_TEST_BUCKET").unwrap_or_else(|_| "zdbt".to_string())
    }

    /// Runs `body` against a collection of three documents in a scope of its own, which
    /// is dropped afterward whether the body fails or not.
    async fn with_scratch_scope<F, Fut>(body: F)
    where
        F: FnOnce(Arc<CouchbaseProvider>, String) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let provider = Arc::new(
            CouchbaseProvider::connect(&config())
                .await
                .expect("Failed to connect"),
        );
        let bucket = bucket();
        let scope = format!("zdbt_{}", uuid::Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("CREATE SCOPE `{bucket}`.`{scope}`"))
            .await
            .expect("Failed to create the scratch scope");
        let database = scope_name(&bucket, &scope);
        let outcome = async {
            settle(&provider, &format!("CREATE COLLECTION `{bucket}`.`{scope}`.`people`"), "").await?;
            settle(&provider, "CREATE PRIMARY INDEX ON people", &database).await?;
            settle(
                &provider,
                "INSERT INTO people (KEY, VALUE) VALUES ('p1', {'name': 'Zoë', 'age': 33, 'born': '1991-02-28', 'tags': ['a', 'b'], 'nothing': NULL}), ('p2', {'name': 'it''s \\\\ 日本', 'age': 4.25, 'address': {'city': 'Oslo'}}), ('7', {'name': '42', 'age': 1})",
                &database,
            )
            .await?;
            body(provider.clone(), database.clone()).await
        }
        .await;
        provider
            .execute_query("", &format!("DROP SCOPE `{bucket}`.`{scope}`"))
            .await
            .expect("Failed to clean up the scratch scope");
        outcome.expect("Test assertions failed");
    }

    /// A new scope, collection or index takes a moment to be known to every service.
    async fn settle(provider: &CouchbaseProvider, sql: &str, database: &str) -> Result<()> {
        let mut problem = None;
        for _ in 0..20 {
            match provider.execute_query(database, sql).await {
                Ok(_) => return Ok(()),
                Err(error) => problem = Some(error),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(problem.context("it was never tried")?)
    }

    fn names(columns: &[ColumnInfo]) -> Vec<&str> {
        columns.iter().map(|column| column.name.as_str()).collect()
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_refuses_a_wrong_password() {
        let config = ConnectionConfig {
            password: "not the password".to_string(),
            ..config()
        };
        let error = CouchbaseProvider::connect(&config)
            .await
            .err()
            .expect("it is refused");
        assert!(format!("{error:#}").contains("password"), "{error:#}");
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_lists_and_describes_collections() {
        with_scratch_scope(
            |provider: Arc<CouchbaseProvider>, database: String| async move {
                let databases = provider.list_databases().await?;
                anyhow::ensure!(
                    databases.iter().any(|found| found.name == database),
                    "{databases:?}"
                );
                let tables = provider.list_tables(&database).await?;
                anyhow::ensure!(
                    tables
                        .iter()
                        .map(|table| table.name.as_str())
                        .eq(["people"]),
                    "{tables:?}"
                );
                let (bucket, _) = split_scope_name(&database);
                let tables = provider
                    .list_tables(&scope_name(&bucket, DEFAULT_NAME))
                    .await?;
                anyhow::ensure!(
                    tables.iter().any(|table| table.name == DEFAULT_NAME),
                    "{tables:?}"
                );
                let columns = provider.describe_table(&database, "people").await?;
                for name in [KEY_COLUMN, "name", "age", "tags", "address", "nothing"] {
                    anyhow::ensure!(names(&columns).contains(&name), "{name}: {columns:?}");
                }
                let indexes = provider.list_indexes(&database, "people").await?;
                anyhow::ensure!(
                    indexes.len() == 1 && indexes[0].index_type.starts_with("PRIMARY"),
                    "{indexes:?}"
                );
                let ddl = provider.get_table_ddl(&database, "people").await?;
                anyhow::ensure!(
                    ddl.contains("CREATE COLLECTION") && ddl.contains("CREATE PRIMARY INDEX"),
                    "{ddl}"
                );
                provider.list_procedures(&database).await?;
                provider.list_sequences(&database).await?;
                provider.list_users().await?;
                Ok(())
            },
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_reads_pages_and_edits_documents() {
        with_scratch_scope(
            |provider: Arc<CouchbaseProvider>, database: String| async move {
                let driver = DatabaseDriver::Couchbase;
                let preview = driver
                    .preview_query(TableName::new(&database, "people"), 10)
                    .context("a table can be looked at")?;
                let result = provider.execute_query("", &preview).await?;
                anyhow::ensure!(
                    result.columns.first().map(String::as_str) == Some(KEY_COLUMN),
                    "{result:?}"
                );
                anyhow::ensure!(result.rows.len() == 3, "{result:?}");

                let page = driver
                    .page_query(
                        "SELECT RAW p.name FROM people AS p ORDER BY META(p).id",
                        1,
                        2,
                    )
                    .context("a page can be asked for")?;
                let page = provider.execute_query(&database, &page).await?;
                anyhow::ensure!(
                    page.rows == [[Some("it's \\ 日本".to_string())]],
                    "{page:?}"
                );

                for (value, expected) in [(Some("43"), json!("43")), (None, Value::Null)] {
                    provider
                        .execute_query(&database, &update_statement("`people`", "name", value, "7"))
                        .await?;
                    let read = provider
                        .rows(
                            &format!(
                                "SELECT RAW p.name FROM {} AS p USE KEYS '7'",
                                provider.path(&database, "people")
                            ),
                            &[],
                        )
                        .await?;
                    anyhow::ensure!(read == [expected], "{read:?}");
                }
                provider
                    .execute_query(
                        &database,
                        &insert_statement(
                            "`people`",
                            &[NewDocument {
                                key: None,
                                fields: vec![("tags".to_string(), Some("[1]".to_string()))],
                                json: None,
                            }],
                        ),
                    )
                    .await?;
                provider
                    .execute_query(&database, &delete_statement("`people`", "7"))
                    .await?;
                let mut collected = CollectedRows::default();
                let count = provider
                    .execute_query_streaming(&database, "SELECT * FROM people", &mut collected)
                    .await?;
                anyhow::ensure!(count == 3, "{:?}", collected.rows);
                provider.truncate_table(&database, "people").await?;
                let left = provider
                    .execute_query(&database, "SELECT * FROM people")
                    .await?;
                anyhow::ensure!(left.rows.is_empty(), "{left:?}");
                Ok(())
            },
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_explains_and_measures() {
        with_scratch_scope(
            |provider: Arc<CouchbaseProvider>, database: String| async move {
                for word in ["EXPLAIN", "PROFILE"] {
                    let plan = provider
                        .execute_query(&database, &format!("{word} SELECT * FROM people"))
                        .await?;
                    anyhow::ensure!(plan.columns == [PLAN_COLUMN], "{plan:?}");
                    anyhow::ensure!(
                        plan.rows
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|line| line.contains("PrimaryScan")),
                        "{plan:?}"
                    );
                }
                Ok(())
            },
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_refuses_a_write_where_only_reads_are_allowed() {
        with_scratch_scope(
            |provider: Arc<CouchbaseProvider>, database: String| async move {
                anyhow::ensure!(
                    provider
                        .execute_guarded(&database, "DELETE FROM people")
                        .await
                        .is_err()
                );
                // Past our own check, to see that the server refuses as well.
                let refusal = provider
                    .run_for_the_grid(&database, "DELETE FROM people", true)
                    .await
                    .err()
                    .context("the server refuses it")?;
                anyhow::ensure!(error_code(&refusal).is_some(), "{refusal:#}");
                let rows = provider
                    .execute_guarded(&database, "SELECT * FROM people")
                    .await?
                    .rows;
                anyhow::ensure!(rows.len() == 3, "{rows:?}");
                Ok(())
            },
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Couchbase server"]
    async fn couchbase_stops_a_long_query() {
        let provider = Arc::new(
            CouchbaseProvider::connect(&config())
                .await
                .expect("Failed to connect"),
        );
        let statement = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query(
                        "",
                        "SELECT COUNT(*) FROM ARRAY_RANGE(0, 100000) AS a UNNEST ARRAY_RANGE(0, 100000) AS b WHERE a * b % 7 = 3",
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_secs(2)).await;
        let tag = provider.statements.running().expect("it is running").tag;
        let interrupted = provider
            .interrupt(Interrupt::Statement)
            .await
            .expect("it is stopped");
        assert_eq!(interrupted, Interrupted::Requested);
        let error = tokio::time::timeout(Duration::from_secs(10), statement)
            .await
            .expect("it ends soon")
            .expect("the task ends")
            .expect_err("it was stopped");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        let mut left = Vec::new();
        for _ in 0..20 {
            left = provider
                .rows(
                    "SELECT RAW r.requestId FROM system:active_requests AS r WHERE r.clientContextID = $1",
                    &[&tag],
                )
                .await
                .expect("the server lists what it runs");
            if left.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(left.is_empty(), "still running: {left:?}");
    }
}
