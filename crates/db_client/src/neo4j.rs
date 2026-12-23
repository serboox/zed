use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode, Url};
use serde_json::{Map, Value, json};
use smol::lock::Mutex as AsyncMutex;

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::document_rows::{DocumentStream, Fields, TableBuilder, cell_text};
use crate::http_api::{base_url, build_client, or_cancelled, percent_encode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    StatementTracker, tag_comment,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::NotARead;
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, IndexInfo, QueryResult, TableInfo, TableKind,
    UserInfo,
};
use crate::whole_table::Operation;

const JSON_CONTENT: &str = "application/json";
const ACCESS_MODE_HEADER: &str = "access-mode";
/// Names the member of a cluster that holds a transaction.
const CLUSTER_AFFINITY_HEADER: &str = "neo4j-cluster-affinity";

const SYSTEM_DATABASE: &str = "system";
const FALLBACK_DATABASE: &str = "neo4j";

/// The first server whose Query API can hold a transaction open.
const FIRST_WITH_QUERY_API: (u32, u32) = (5, 26);
/// The first server that takes metadata with a statement.
const FIRST_WITH_TRANSACTION_METADATA: (u32, u32) = (2026, 4);
/// The key of the transaction's metadata that holds the tag of its statement.
const TAG_METADATA: &str = "zed_run";

/// Rows read before the columns of an export are settled.
const STREAM_PAGE_ROWS: usize = 1000;
/// The most of one row, or of everything around the rows, that is kept.
const MAX_PIECE_BYTES: usize = 256 * 1024 * 1024;

/// A server drops a transaction that is silent for 30 seconds (the older API) or
/// 60, long before a person has read a result and decided.
const KEEP_TRANSACTION_ALIVE_EVERY: Duration = Duration::from_secs(15);

pub(crate) const ID_COLUMN: &str = "_id";
pub(crate) const LABELS_COLUMN: &str = "_labels";
pub(crate) const TYPE_COLUMN: &str = "_type";
pub(crate) const START_COLUMN: &str = "_start";
pub(crate) const END_COLUMN: &str = "_end";
const PLAN_COLUMN: &str = "plan";

/// What the tree lists as a table. A label and a relationship type may have the
/// same name, so each is written the way a Cypher pattern writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphName<'a> {
    Label(&'a str),
    RelationshipType(&'a str),
}

impl<'a> GraphName<'a> {
    pub(crate) fn parse(table: &'a str) -> Option<Self> {
        if let Some(label) = table
            .strip_prefix("(:")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            return Some(Self::Label(label));
        }
        table
            .strip_prefix("[:")
            .and_then(|rest| rest.strip_suffix(']'))
            .map(Self::RelationshipType)
    }

    fn require(table: &'a str) -> Result<Self> {
        Self::parse(table).with_context(|| {
            format!("`{table}` is neither a label, like `(:Person)`, nor a relationship type, like `[:KNOWS]`")
        })
    }

    fn name(self) -> &'a str {
        match self {
            Self::Label(name) | Self::RelationshipType(name) => name,
        }
    }

    fn entity_type(self) -> &'static str {
        match self {
            Self::Label(_) => "NODE",
            Self::RelationshipType(_) => "RELATIONSHIP",
        }
    }

    /// The pattern that finds everything of this name, and its variable.
    pub(crate) fn pattern(self) -> (String, &'static str) {
        let name = DatabaseDriver::Neo4j.quote_identifier(self.name());
        match self {
            Self::Label(_) => (format!("(n:{name})"), "n"),
            Self::RelationshipType(_) => (format!("()-[r:{name}]->()"), "r"),
        }
    }
}

impl std::fmt::Display for GraphName<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Label(name) => write!(formatter, "(:{name})"),
            Self::RelationshipType(name) => write!(formatter, "[:{name}]"),
        }
    }
}

/// Which of the server's two HTTP interfaces is spoken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    /// `/db/{name}/query/v2`
    QueryApi,
    /// `/db/{name}/tx`, the only one before version 5.
    Transactional,
}

impl Protocol {
    /// The key of the array that holds the rows, and how many objects and arrays
    /// are open around it.
    fn place_of_rows(self) -> (&'static str, usize) {
        match self {
            Self::QueryApi => ("values", 2),
            Self::Transactional => ("data", 3),
        }
    }

    fn result(self, envelope: &Value) -> Option<&Value> {
        match self {
            Self::QueryApi => envelope.get("data"),
            Self::Transactional => envelope.get("results")?.get(0),
        }
    }

    fn fields(self, envelope: &Value) -> Option<Vec<String>> {
        let key = match self {
            Self::QueryApi => "fields",
            Self::Transactional => "columns",
        };
        let fields = self.result(envelope)?.get(key)?.as_array()?;
        Some(
            fields
                .iter()
                .map(|field| field.as_str().unwrap_or_default().to_string())
                .collect(),
        )
    }

    fn cells(self, row: Value) -> Vec<Value> {
        match (self, row) {
            (Self::QueryApi, Value::Array(cells)) => cells,
            (Self::Transactional, Value::Object(row)) => cells_with_their_labels(row),
            (_, other) => vec![other],
        }
    }

    fn counters(self, envelope: &Value) -> Option<&Map<String, Value>> {
        match self {
            Self::QueryApi => envelope.get("counters"),
            Self::Transactional => self.result(envelope)?.get("stats"),
        }?
        .as_object()
    }

    fn plan(self, envelope: &Value) -> Option<&Value> {
        match self {
            Self::QueryApi => envelope
                .get("profiledQueryPlan")
                .or_else(|| envelope.get("queryPlan")),
            Self::Transactional => self.result(envelope)?.get("plan")?.get("root"),
        }
        .filter(|plan| plan.is_object())
    }
}

/// The older interface gives a node as its properties alone, and says beside it
/// which node that was. This puts the two together in the newer one's shape.
fn cells_with_their_labels(mut row: Map<String, Value>) -> Vec<Value> {
    let mut entities: HashMap<String, Value> = HashMap::new();
    let mut graph = row.remove("graph").unwrap_or_default();
    for kind in ["nodes", "relationships"] {
        let found = graph
            .get_mut(kind)
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        for entity in found {
            if let Some(id) = entity.get("id").and_then(id_text) {
                entities.insert(format!("{kind}/{id}"), entity);
            }
        }
    }
    let cells = match row.remove("row") {
        Some(Value::Array(cells)) => cells,
        _ => Vec::new(),
    };
    let meta = match row.remove("meta") {
        Some(Value::Array(meta)) if meta.len() == cells.len() => meta,
        _ => vec![Value::Null; cells.len()],
    };
    cells
        .into_iter()
        .zip(&meta)
        .map(|(cell, meta)| cell_with_its_labels(cell, meta, &entities))
        .collect()
}

fn id_text(id: &Value) -> Option<String> {
    match id {
        Value::String(id) => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

fn cell_with_its_labels(cell: Value, meta: &Value, entities: &HashMap<String, Value>) -> Value {
    if let (Value::Array(cells), Value::Array(meta)) = (&cell, meta) {
        if cells.len() != meta.len() {
            return cell;
        }
        return cells
            .iter()
            .zip(meta)
            .map(|(cell, meta)| cell_with_its_labels(cell.clone(), meta, entities))
            .collect();
    }
    let Some(id) = meta.get("id").and_then(id_text) else {
        return cell;
    };
    let element_id = |entity: Option<&Value>, long: &str, short: &str| -> Value {
        entity
            .and_then(|entity| entity.get(long).or_else(|| entity.get(short)))
            .cloned()
            .unwrap_or_default()
    };
    let own_id = meta
        .get("elementId")
        .cloned()
        .unwrap_or_else(|| Value::String(id.clone()));
    match meta.get("type").and_then(Value::as_str) {
        Some("node") => {
            let labels = entities
                .get(&format!("nodes/{id}"))
                .and_then(|node| node.get("labels"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            json!({ "elementId": own_id, "labels": labels, "properties": cell })
        }
        Some("relationship") => {
            let relationship = entities.get(&format!("relationships/{id}"));
            json!({
                "elementId": own_id,
                "startNodeElementId": element_id(relationship, "startNodeElementId", "startNode"),
                "endNodeElementId": element_id(relationship, "endNodeElementId", "endNode"),
                "type": element_id(relationship, "type", "type"),
                "properties": cell,
            })
        }
        _ => cell,
    }
}

/// Takes the rows out of a reply while it is still arriving, so that a long
/// result is never held as a whole. Everything else of the reply is kept, and
/// reads as the same JSON with an empty list of rows.
struct RowScanner {
    rows_key: &'static str,
    rows_depth: usize,
    envelope: Vec<u8>,
    /// The envelope as it was where the rows began, closed.
    head: Option<Vec<u8>>,
    row: Vec<u8>,
    /// What closes each object and array that is open.
    open: Vec<u8>,
    /// How many are open inside the list of rows, itself included, while in it.
    rows_open_at: Option<usize>,
    in_string: bool,
    escaped: bool,
    last_string: Vec<u8>,
}

impl RowScanner {
    fn new(protocol: Protocol) -> Self {
        let (rows_key, rows_depth) = protocol.place_of_rows();
        Self {
            rows_key,
            rows_depth,
            envelope: Vec::new(),
            head: None,
            row: Vec::new(),
            open: Vec::new(),
            rows_open_at: None,
            in_string: false,
            escaped: false,
            last_string: Vec::new(),
        }
    }

    fn keep(&mut self, byte: u8) {
        match self.rows_open_at {
            Some(depth) if self.open.len() > depth => self.row.push(byte),
            // Commas and spaces between two rows.
            Some(_) => {}
            None => self.envelope.push(byte),
        }
    }

    fn feed(&mut self, bytes: &[u8], rows: &mut Vec<Vec<u8>>) -> Result<()> {
        for &byte in bytes {
            if self.in_string {
                self.keep(byte);
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                } else if self.rows_open_at.is_none() {
                    self.last_string.push(byte);
                }
                continue;
            }
            match byte {
                b'"' => {
                    self.in_string = true;
                    self.last_string.clear();
                    self.keep(byte);
                }
                b'[' if self.rows_open_at.is_none()
                    && self.head.is_none()
                    && self.open.len() == self.rows_depth
                    && self.last_string == self.rows_key.as_bytes() =>
                {
                    self.envelope.push(byte);
                    self.open.push(b']');
                    let mut head = self.envelope.clone();
                    head.extend(self.open.iter().rev());
                    self.head = Some(head);
                    self.rows_open_at = Some(self.open.len());
                }
                b'{' | b'[' => {
                    self.open.push(if byte == b'{' { b'}' } else { b']' });
                    self.keep(byte);
                }
                b'}' | b']' => {
                    if self.rows_open_at == Some(self.open.len()) {
                        self.rows_open_at = None;
                    }
                    self.keep(byte);
                    self.open.pop();
                    if self.rows_open_at == Some(self.open.len()) {
                        rows.push(std::mem::take(&mut self.row));
                    }
                }
                _ => self.keep(byte),
            }
        }
        if self.row.len() > MAX_PIECE_BYTES || self.envelope.len() > MAX_PIECE_BYTES {
            anyhow::bail!(
                "One row of the reply is larger than {} MB",
                MAX_PIECE_BYTES / (1024 * 1024)
            );
        }
        Ok(())
    }

    fn head(&self) -> Option<Value> {
        serde_json::from_slice(self.head.as_ref()?).ok()
    }

    /// Everything but the rows, or the text itself where it is not JSON.
    fn finish(self) -> std::result::Result<Value, String> {
        if self.envelope.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.envelope)
            .map_err(|_| String::from_utf8_lossy(&self.envelope).into_owned())
    }
}

#[derive(Debug)]
struct ServerError {
    code: String,
    message: String,
    /// Whether the transaction the statement belonged to is still there.
    keeps_transaction: bool,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ServerError {}

/// The server has no such interface, as opposed to refusing the request.
#[derive(Debug)]
struct NoSuchEndpoint;

impl std::fmt::Display for NoSuchEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the server has no HTTP interface for queries at this address")
    }
}

impl std::error::Error for NoSuchEndpoint {}

fn server_error(envelope: &Value) -> Option<ServerError> {
    let error = envelope.get("errors")?.get(0)?;
    let text = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(ServerError {
        code: text("code"),
        message: text("message"),
        keeps_transaction: holds_transaction(envelope),
    })
}

fn holds_transaction(envelope: &Value) -> bool {
    envelope
        .get("transaction")
        .is_some_and(|transaction| !transaction.is_null())
}

/// Where the rows of a reply go, one at a time.
trait RowReceiver: Send {
    fn fields(&mut self, fields: Vec<String>) -> Result<()>;
    /// `Break` says that no more rows are wanted.
    fn row(&mut self, cells: Vec<Value>) -> Result<ControlFlow<()>>;
}

/// Keeps the first `limit` rows.
struct FirstRows {
    fields: Vec<String>,
    rows: Vec<Vec<Value>>,
    limit: usize,
}

impl FirstRows {
    fn new(limit: usize) -> Self {
        Self {
            fields: Vec::new(),
            rows: Vec::new(),
            limit,
        }
    }

    fn into_objects(self) -> Vec<Map<String, Value>> {
        let fields = self.fields;
        self.rows
            .into_iter()
            .map(|row| fields.iter().cloned().zip(row).collect())
            .collect()
    }
}

impl RowReceiver for FirstRows {
    fn fields(&mut self, fields: Vec<String>) -> Result<()> {
        self.fields = fields;
        Ok(())
    }

    fn row(&mut self, cells: Vec<Value>) -> Result<ControlFlow<()>> {
        if self.rows.len() < self.limit {
            self.rows.push(cells);
        }
        Ok(if self.rows.len() < self.limit {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        })
    }
}

/// Hands every row on to a sink. The first page of them decides whether the only
/// column is spread over the properties of its nodes.
struct StreamedRows<'a> {
    sink: &'a mut dyn RowSink,
    fields: Vec<String>,
    pending: Vec<Vec<Value>>,
    layout: Option<StreamLayout>,
    written: u64,
}

enum StreamLayout {
    Cells,
    Entities(DocumentStream),
}

impl<'a> StreamedRows<'a> {
    fn new(sink: &'a mut dyn RowSink) -> Self {
        Self {
            sink,
            fields: Vec::new(),
            pending: Vec::new(),
            layout: None,
            written: 0,
        }
    }

    fn flush(&mut self, is_last: bool) -> Result<()> {
        let rows = std::mem::take(&mut self.pending);
        if self.layout.is_none() {
            self.layout = Some(match only_column_kind(&self.fields, &rows) {
                Some(kind) => StreamLayout::Entities(DocumentStream::new(kind.first_columns())),
                None => {
                    self.sink.write_columns(&self.fields)?;
                    StreamLayout::Cells
                }
            });
        }
        self.written += rows.len() as u64;
        match &mut self.layout {
            Some(StreamLayout::Entities(documents)) => {
                let documents_of_page = rows
                    .into_iter()
                    .flatten()
                    .map(|value| entity_fields(&self.fields, value))
                    .collect();
                documents.write_page(documents_of_page, is_last, self.sink)
            }
            _ => {
                for row in rows {
                    let row: Vec<Option<String>> = row.into_iter().map(cell_text).collect();
                    self.sink.write_row(&row)?;
                }
                Ok(())
            }
        }
    }
}

impl RowReceiver for StreamedRows<'_> {
    fn fields(&mut self, fields: Vec<String>) -> Result<()> {
        self.fields = fields;
        Ok(())
    }

    fn row(&mut self, cells: Vec<Value>) -> Result<ControlFlow<()>> {
        self.pending.push(cells);
        if self.layout.is_some() || self.pending.len() >= STREAM_PAGE_ROWS {
            self.flush(false)?;
        }
        Ok(ControlFlow::Continue(()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntityKind {
    Node,
    Relationship,
}

impl EntityKind {
    fn of(value: &Value) -> Option<Self> {
        let entity = value.as_object()?;
        let has = |names: &[&str]| {
            entity.len() == names.len() && names.iter().all(|name| entity.contains_key(*name))
        };
        if has(&["elementId", "labels", "properties"]) {
            Some(Self::Node)
        } else if has(&[
            "elementId",
            "startNodeElementId",
            "endNodeElementId",
            "type",
            "properties",
        ]) {
            Some(Self::Relationship)
        } else {
            None
        }
    }

    fn first_columns(self) -> Vec<String> {
        let names: &[&str] = match self {
            Self::Node => &[ID_COLUMN, LABELS_COLUMN],
            Self::Relationship => &[ID_COLUMN, TYPE_COLUMN, START_COLUMN, END_COLUMN],
        };
        names.iter().map(|name| (*name).to_string()).collect()
    }
}

/// What the only column holds, where every row of it is a node or every row is a
/// relationship: `MATCH (n:Person) RETURN n` then reads as a table of people.
fn only_column_kind(fields: &[String], rows: &[Vec<Value>]) -> Option<EntityKind> {
    if fields.len() != 1 {
        return None;
    }
    let mut kinds = rows.iter().map(|row| row.first().and_then(EntityKind::of));
    let kind = kinds.next()??;
    kinds.all(|other| other == Some(kind)).then_some(kind)
}

fn entity_fields(fields: &[String], value: Value) -> Fields {
    let kind = EntityKind::of(&value);
    let entity = match (kind, value) {
        (Some(_), Value::Object(entity)) => entity,
        (_, other) => {
            let name = fields.first().cloned().unwrap_or_default();
            return vec![(name, other)];
        }
    };
    let mut columns = Fields::new();
    let mut properties = Map::new();
    for (key, value) in entity {
        let column = match key.as_str() {
            "elementId" => ID_COLUMN,
            "labels" => LABELS_COLUMN,
            "type" => TYPE_COLUMN,
            "startNodeElementId" => START_COLUMN,
            "endNodeElementId" => END_COLUMN,
            _ => {
                if let Value::Object(found) = value {
                    properties = found;
                }
                continue;
            }
        };
        columns.push((column.to_string(), value));
    }
    columns.extend(properties);
    columns
}

/// The counters of what a statement changed, by one spelling: the two interfaces
/// write `nodesCreated` and `nodes_created`.
fn changes(counters: &Map<String, Value>) -> Vec<(String, u64)> {
    counters
        .iter()
        .filter_map(|(name, count)| Some((name.as_str(), count.as_u64()?)))
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| {
            let mut spelled = String::with_capacity(name.len() + 2);
            for character in name.chars() {
                if character.is_ascii_uppercase() {
                    spelled.push('_');
                }
                spelled.push(character.to_ascii_lowercase());
            }
            (spelled, count)
        })
        .collect()
}

/// Nodes and relationships that came or went or, where there are none, the
/// properties and labels that were touched.
fn affected(changes: &[(String, u64)]) -> u64 {
    let total = |wanted: &dyn Fn(&str) -> bool| -> u64 {
        changes
            .iter()
            .filter(|(name, _)| wanted(name))
            .map(|(_, count)| count)
            .sum()
    };
    let entities = total(&|name| {
        (name.starts_with("node") || name.starts_with("relationship"))
            && (name.ends_with("_created") || name.ends_with("_deleted"))
    });
    if entities > 0 {
        entities
    } else {
        total(&|name| name == "properties_set" || name.starts_with("labels_"))
    }
}

/// A plan as indented lines, one operator each.
fn plan_lines(plan: &Value, depth: usize, lines: &mut Vec<String>) {
    let argument = |names: &[&str]| {
        names.iter().find_map(|name| {
            plan.get(name)
                .or_else(|| plan.get("arguments")?.get(name))
                .filter(|value| !value.is_null())
        })
    };
    let operator = plan
        .get("operatorType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let operator = operator.split('@').next().unwrap_or(operator);
    let mut line = format!("{}{operator}", "  ".repeat(depth));
    if let Some(details) = argument(&["Details"]).and_then(Value::as_str) {
        line.push_str(&format!(" · {details}"));
    }
    let estimated = argument(&["EstimatedRows"]);
    match argument(&["records", "Rows"]) {
        Some(rows) => {
            line.push_str(&format!(" · rows={rows}"));
            if let Some(estimated) = estimated {
                line.push_str(&format!(" · estimated={estimated}"));
            }
        }
        None => {
            if let Some(estimated) = estimated {
                line.push_str(&format!(" · rows={estimated}"));
            }
        }
    }
    if let Some(hits) = argument(&["dbHits", "DbHits"]) {
        line.push_str(&format!(" · db hits={hits}"));
    }
    lines.push(line);
    for child in plan
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        plan_lines(child, depth + 1, lines);
    }
}

fn grid_result(
    protocol: Protocol,
    received: FirstRows,
    envelope: Option<&Value>,
    execution_time_ms: u64,
) -> QueryResult {
    let changes = envelope
        .and_then(|envelope| protocol.counters(envelope))
        .map(changes)
        .unwrap_or_default();
    let mut result = QueryResult {
        columns: received.fields,
        rows: Vec::new(),
        rows_affected: affected(&changes),
        execution_time_ms,
        timing: None,
        raw_documents: None,
    };
    if let Some(plan) = envelope.and_then(|envelope| protocol.plan(envelope)) {
        let mut lines = Vec::new();
        plan_lines(plan, 0, &mut lines);
        result.columns = vec![PLAN_COLUMN.to_string()];
        result.rows = lines.into_iter().map(|line| vec![Some(line)]).collect();
        return result;
    }
    if result.columns.is_empty() && !changes.is_empty() {
        let (columns, row) = changes
            .into_iter()
            .map(|(name, count)| (name, Some(count.to_string())))
            .unzip();
        result.columns = columns;
        result.rows = vec![row];
        return result;
    }
    if let Some(kind) = only_column_kind(&result.columns, &received.rows) {
        let mut table = TableBuilder::default();
        for name in kind.first_columns() {
            table.position(&name);
        }
        let mut documents = Vec::new();
        for value in received.rows.into_iter().flatten() {
            documents.push(format!("{value:#}"));
            table.push(entity_fields(&result.columns, value));
        }
        let (columns, rows) = table.finish();
        result.columns = columns;
        result.rows = rows;
        result.raw_documents = Some(documents);
    } else {
        result.rows = received
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(cell_text).collect())
            .collect();
    }
    if result.rows_affected == 0 {
        result.rows_affected = result.rows.len() as u64;
    }
    result
}

struct OpenTransaction {
    id: String,
    database: String,
    affinity: Option<HeaderValue>,
    last_used: Instant,
}

struct Call<'a> {
    database: &'a str,
    text: String,
    parameters: Map<String, Value>,
    /// Asks the server for a transaction that cannot write.
    reads: bool,
    tag: Option<&'a str>,
}

impl<'a> Call<'a> {
    fn read(database: &'a str, text: &str) -> Self {
        Self {
            database,
            text: text.to_string(),
            parameters: Map::new(),
            reads: true,
            tag: None,
        }
    }

    fn with_parameter(mut self, name: &str, value: &str) -> Self {
        self.parameters
            .insert(name.to_string(), Value::String(value.to_string()));
        self
    }
}

struct Connection {
    client: reqwest::Client,
    base_url: String,
    credentials: Option<(String, String)>,
    default_database: String,
    protocol: Protocol,
    version: Option<(u32, u32)>,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
    /// Locked for as long as a statement of the transaction runs.
    transaction: AsyncMutex<Option<OpenTransaction>>,
    transaction_opened_at: std::sync::Mutex<Option<Instant>>,
    keep_alive_every: Duration,
}

pub struct Neo4jProvider {
    connection: Arc<Connection>,
}

impl Neo4jProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        Self::connect_with(config, KEEP_TRANSACTION_ALIVE_EVERY).await
    }

    async fn connect_with(config: &ConnectionConfig, keep_alive_every: Duration) -> Result<Self> {
        let mut connection = Connection {
            client: build_client(config)?,
            base_url: base_url(config),
            credentials: (!config.username.is_empty())
                .then(|| (config.username.clone(), config.password.clone())),
            default_database: String::new(),
            protocol: Protocol::QueryApi,
            version: None,
            statements: StatementTracker::new(),
            transaction: AsyncMutex::new(None),
            transaction_opened_at: std::sync::Mutex::new(None),
            keep_alive_every,
        };
        connection.version = connection
            .discover_version()
            .await
            .context("Failed to connect to Neo4j")?;
        if connection
            .version
            .is_some_and(|version| version < FIRST_WITH_QUERY_API)
        {
            connection.protocol = Protocol::Transactional;
        }
        let mut databases = connection.databases().await;
        // The Query API can be switched off in the server's settings.
        if connection.protocol == Protocol::QueryApi
            && databases
                .as_ref()
                .is_err_and(|error| error.chain().any(|cause| cause.is::<NoSuchEndpoint>()))
        {
            connection.protocol = Protocol::Transactional;
            databases = connection.databases().await;
        }
        let databases = databases.context("Failed to connect to Neo4j")?;
        connection.default_database = config
            .database
            .clone()
            .filter(|database| !database.trim().is_empty())
            .or_else(|| {
                databases
                    .iter()
                    .find(|database| database.is_home)
                    .map(|database| database.name.clone())
            })
            .unwrap_or_else(|| FALLBACK_DATABASE.to_string());
        Ok(Self {
            connection: Arc::new(connection),
        })
    }

    /// Runs what was typed in the console, inside the open transaction if there
    /// is one and the caller lets it.
    async fn run_console(
        &self,
        database: &str,
        text: &str,
        may_join_transaction: bool,
        receiver: &mut dyn RowReceiver,
    ) -> Result<Option<Value>> {
        let connection = &self.connection;
        let database = connection.database_or_default(database);
        let arrival = connection.statements.arrive();
        let text = text.trim().trim_end_matches(';');
        if may_join_transaction {
            let mut transaction = connection.transaction.lock().await;
            if let Some(open) = transaction.as_mut() {
                if open.database != database {
                    anyhow::bail!(
                        "The open transaction is in the database {}, and this query is for {database}. Commit it or roll it back first",
                        open.database
                    );
                }
                let running = connection.statements.start(arrival)?;
                let call = Call {
                    database,
                    text: format!("{}{text}", tag_comment(Some(running.tag()))),
                    parameters: Map::new(),
                    reads: false,
                    tag: Some(running.tag()),
                };
                let outcome = connection.run_in_transaction(open, &call, receiver).await;
                open.last_used = Instant::now();
                let still_open = match &outcome {
                    Ok(envelope) => holds_transaction(envelope),
                    Err(error) => error
                        .downcast_ref::<ServerError>()
                        .is_some_and(|error| error.keeps_transaction),
                };
                if still_open {
                    return or_cancelled(outcome.map(Some), &running);
                }
                if let Some(closed) = transaction.take() {
                    connection.set_transaction_opened_at(None);
                    if outcome
                        .as_ref()
                        .is_err_and(|error| !error.is::<ServerError>())
                    {
                        // The reply was lost, so the server may still hold it.
                        connection.discard(&closed).await;
                    }
                }
                let outcome = outcome
                    .map(Some)
                    .context("The transaction was rolled back, because a statement in it failed");
                return or_cancelled(outcome, &running);
            }
        }
        let running = connection.statements.start(arrival)?;
        let call = Call {
            database,
            text: format!("{}{text}", tag_comment(Some(running.tag()))),
            parameters: Map::new(),
            reads: check_read_only(text).is_ok(),
            tag: Some(running.tag()),
        };
        or_cancelled(connection.run(&call, receiver).await, &running)
    }

    async fn stream_console(
        &self,
        database: &str,
        text: &str,
        may_join_transaction: bool,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut rows = StreamedRows::new(sink);
        self.run_console(database, text, may_join_transaction, &mut rows)
            .await?;
        if rows.layout.is_none() || !rows.pending.is_empty() {
            rows.flush(true)?;
        }
        Ok(rows.written)
    }

    async fn run_for_the_grid(
        &self,
        database: &str,
        text: &str,
        may_join_transaction: bool,
    ) -> Result<QueryResult> {
        let start = Instant::now();
        let mut received = FirstRows::new(MAX_RESULT_ROWS);
        let envelope = self
            .run_console(database, text, may_join_transaction, &mut received)
            .await?;
        Ok(grid_result(
            self.connection.protocol,
            received,
            envelope.as_ref(),
            start.elapsed().as_millis() as u64,
        ))
    }

    async fn schema_objects(&self, database: &str, query: &str) -> Result<Vec<Map<String, Value>>> {
        let database = self.connection.database_or_default(database);
        self.connection.objects(Call::read(database, query)).await
    }

    fn keep_transaction_alive(&self, id: String, abandoned_after: Option<Duration>) {
        let every = self.connection.keep_alive_every;
        let connection = Arc::downgrade(&self.connection);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(connection) = connection.upgrade() else {
                    return;
                };
                // A statement of the transaction is running, which keeps it alive.
                let Some(mut transaction) = connection.transaction.try_lock() else {
                    continue;
                };
                let Some(open) = transaction.as_ref().filter(|open| open.id == id) else {
                    return;
                };
                if abandoned_after.is_some_and(|limit| open.last_used.elapsed() >= limit) {
                    return;
                }
                let call = Call::read(&open.database, "RETURN 1");
                let mut ignored = FirstRows::new(1);
                let kept = connection
                    .run_in_transaction(open, &call, &mut ignored)
                    .await;
                if let Err(error) = kept {
                    log::warn!("the open Neo4j transaction is gone: {error:#}");
                    *transaction = None;
                    connection.set_transaction_opened_at(None);
                    return;
                }
            }
        });
    }
}

struct FoundDatabase {
    name: String,
    is_home: bool,
    is_online: bool,
}

impl FoundDatabase {
    /// A cluster lists a database once for every member that holds it.
    fn from_objects(objects: &[Map<String, Value>]) -> Vec<Self> {
        let mut databases: Vec<Self> = Vec::new();
        for object in objects {
            let Some(name) = object.get("name").and_then(Value::as_str) else {
                continue;
            };
            let is = |field: &str| object.get(field).and_then(Value::as_bool) == Some(true);
            let is_home = is("home") || is("default");
            let is_online = object.get("currentStatus").and_then(Value::as_str) == Some("online");
            match databases.iter_mut().find(|found| found.name == name) {
                Some(found) => {
                    found.is_home |= is_home;
                    found.is_online |= is_online;
                }
                None => databases.push(Self {
                    name: name.to_string(),
                    is_home,
                    is_online,
                }),
            }
        }
        databases
    }
}

impl Connection {
    fn database_or_default<'a>(&'a self, database: &'a str) -> &'a str {
        if database.is_empty() {
            &self.default_database
        } else {
            database
        }
    }

    fn set_transaction_opened_at(&self, instant: Option<Instant>) {
        *self
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = instant;
    }

    fn request(&self, method: Method, path: &str) -> Result<reqwest::RequestBuilder> {
        let url = Url::parse(&format!("{}{path}", self.base_url))
            .with_context(|| format!("`{path}` is not a valid path"))?;
        let mut request = self
            .client
            .request(method, url)
            .header(ACCEPT, JSON_CONTENT)
            .header(CONTENT_TYPE, JSON_CONTENT);
        if let Some((username, password)) = &self.credentials {
            request = request.basic_auth(username, Some(password));
        }
        Ok(request)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        request.send().await.context("HTTP request to Neo4j failed")
    }

    /// The server tells its version to anyone who asks; one behind a proxy may
    /// not, and is then taken for a current one.
    async fn discover_version(&self) -> Result<Option<(u32, u32)>> {
        let url = Url::parse(&format!("{}/", self.base_url)).context("The host is not valid")?;
        let response = self
            .send(self.client.get(url).header(ACCEPT, JSON_CONTENT))
            .await?;
        let text = response
            .text()
            .await
            .context("Failed to read the reply of Neo4j")?;
        Ok(serde_json::from_str::<Value>(&text)
            .ok()
            .as_ref()
            .and_then(|reply| reply.get("neo4j_version"))
            .and_then(Value::as_str)
            .and_then(parse_version))
    }

    fn statement_path(&self, database: &str) -> String {
        let database = percent_encode(database);
        match self.protocol {
            Protocol::QueryApi => format!("/db/{database}/query/v2"),
            Protocol::Transactional => format!("/db/{database}/tx/commit"),
        }
    }

    fn transaction_path(&self, database: &str) -> String {
        let database = percent_encode(database);
        match self.protocol {
            Protocol::QueryApi => format!("/db/{database}/query/v2/tx"),
            Protocol::Transactional => format!("/db/{database}/tx"),
        }
    }

    fn statement_body(&self, call: &Call<'_>, in_transaction: bool) -> Value {
        let mut body = Map::new();
        body.insert("statement".to_string(), json!(call.text));
        if !call.parameters.is_empty() {
            body.insert("parameters".to_string(), json!(call.parameters));
        }
        match self.protocol {
            Protocol::QueryApi => {
                body.insert("includeCounters".to_string(), json!(true));
                if call.reads && !in_transaction {
                    body.insert("accessMode".to_string(), json!("Read"));
                }
                if let Some(tag) = call.tag
                    && !in_transaction
                    && self
                        .version
                        .is_some_and(|version| version >= FIRST_WITH_TRANSACTION_METADATA)
                {
                    body.insert("txMetadata".to_string(), json!({ TAG_METADATA: tag }));
                }
                Value::Object(body)
            }
            Protocol::Transactional => {
                body.insert("resultDataContents".to_string(), json!(["row", "graph"]));
                body.insert("includeStats".to_string(), json!(true));
                json!({ "statements": [body] })
            }
        }
    }

    /// Reads a reply and hands its rows on as they come. Answers with the rest of
    /// it, or with nothing where `may_stop` let the receiver stop half-way.
    async fn read_reply(
        &self,
        mut response: reqwest::Response,
        may_stop: bool,
        receiver: &mut dyn RowReceiver,
    ) -> Result<Option<Value>> {
        let status = response.status();
        let mut scanner = RowScanner::new(self.protocol);
        let mut told_the_fields = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Failed to read the reply of Neo4j")?
        {
            let mut rows = Vec::new();
            scanner.feed(&chunk, &mut rows)?;
            for row in rows {
                if !told_the_fields {
                    let fields = scanner
                        .head()
                        .and_then(|head| self.protocol.fields(&head))
                        .context("Neo4j sent rows without saying what is in them")?;
                    receiver.fields(fields)?;
                    told_the_fields = true;
                }
                let row = serde_json::from_slice(&row).context("A row is not valid JSON")?;
                if receiver.row(self.protocol.cells(row))?.is_break() && may_stop {
                    return Ok(None);
                }
            }
        }
        let envelope = match scanner.finish() {
            Ok(envelope) => envelope,
            Err(_) if status == StatusCode::NOT_FOUND => return Err(NoSuchEndpoint.into()),
            Err(text) => {
                let shown: String = text.trim().chars().take(300).collect();
                anyhow::bail!("Neo4j gave a reply that is not whole JSON ({status}): {shown}");
            }
        };
        if let Some(error) = server_error(&envelope) {
            return Err(error.into());
        }
        if status == StatusCode::NOT_FOUND {
            return Err(NoSuchEndpoint.into());
        }
        if !status.is_success() {
            anyhow::bail!("Neo4j answered with {status}: {envelope}");
        }
        if !told_the_fields && let Some(fields) = self.protocol.fields(&envelope) {
            receiver.fields(fields)?;
        }
        Ok(Some(envelope))
    }

    /// Runs a statement in a transaction of its own.
    async fn run(&self, call: &Call<'_>, receiver: &mut dyn RowReceiver) -> Result<Option<Value>> {
        let mut request = self
            .request(Method::POST, &self.statement_path(call.database))?
            .body(self.statement_body(call, false).to_string());
        if call.reads && self.protocol == Protocol::Transactional {
            request = request.header(ACCESS_MODE_HEADER, "READ");
        }
        // Leaving a write half-read could undo it.
        let response = self.send(request).await?;
        self.read_reply(response, call.reads, receiver).await
    }

    async fn run_in_transaction(
        &self,
        transaction: &OpenTransaction,
        call: &Call<'_>,
        receiver: &mut dyn RowReceiver,
    ) -> Result<Value> {
        let path = self.path_of(transaction);
        let request = self
            .request_in(Method::POST, &path, transaction)?
            .body(self.statement_body(call, true).to_string());
        let response = self.send(request).await?;
        Ok(self
            .read_reply(response, false, receiver)
            .await?
            .unwrap_or_default())
    }

    fn path_of(&self, transaction: &OpenTransaction) -> String {
        format!(
            "{}/{}",
            self.transaction_path(&transaction.database),
            percent_encode(&transaction.id)
        )
    }

    fn request_in(
        &self,
        method: Method,
        path: &str,
        transaction: &OpenTransaction,
    ) -> Result<reqwest::RequestBuilder> {
        let request = self.request(method, path)?;
        Ok(match &transaction.affinity {
            Some(member) => request.header(CLUSTER_AFFINITY_HEADER, member.clone()),
            None => request,
        })
    }

    async fn open_transaction(&self, database: &str) -> Result<OpenTransaction> {
        let request = self.request(Method::POST, &self.transaction_path(database))?;
        let request = match self.protocol {
            Protocol::QueryApi => request,
            Protocol::Transactional => request.body(json!({ "statements": [] }).to_string()),
        };
        let response = self.send(request).await?;
        let affinity = response.headers().get(CLUSTER_AFFINITY_HEADER).cloned();
        let envelope = self
            .read_reply(response, false, &mut FirstRows::new(0))
            .await?
            .unwrap_or_default();
        let id = match self.protocol {
            Protocol::QueryApi => envelope
                .get("transaction")
                .and_then(|transaction| transaction.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string),
            Protocol::Transactional => envelope
                .get("commit")
                .and_then(Value::as_str)
                .and_then(transaction_id_of_commit_link),
        };
        Ok(OpenTransaction {
            id: id.context("Neo4j did not say which transaction it opened")?,
            database: database.to_string(),
            affinity,
            last_used: Instant::now(),
        })
    }

    async fn finish_transaction(&self, transaction: &OpenTransaction, commit: bool) -> Result<()> {
        let path = self.path_of(transaction);
        let request = if commit {
            let request = self.request_in(Method::POST, &format!("{path}/commit"), transaction)?;
            match self.protocol {
                Protocol::QueryApi => request,
                Protocol::Transactional => request.body(json!({ "statements": [] }).to_string()),
            }
        } else {
            self.request_in(Method::DELETE, &path, transaction)?
        };
        let response = self.send(request).await?;
        self.read_reply(response, false, &mut FirstRows::new(0))
            .await?;
        Ok(())
    }

    /// Rolls back a transaction that may be gone already.
    async fn discard(&self, transaction: &OpenTransaction) {
        if let Err(error) = self.finish_transaction(transaction, false).await {
            log::info!("could not roll a Neo4j transaction back, it will expire: {error:#}");
        }
    }

    /// The whole result of a query of our own, one object for each row.
    async fn objects(&self, call: Call<'_>) -> Result<Vec<Map<String, Value>>> {
        let mut received = FirstRows::new(usize::MAX);
        self.run(&call, &mut received).await?;
        Ok(received.into_objects())
    }

    async fn databases(&self) -> Result<Vec<FoundDatabase>> {
        let objects = self
            .objects(Call::read(SYSTEM_DATABASE, "SHOW DATABASES"))
            .await?;
        Ok(FoundDatabase::from_objects(&objects))
    }

    async fn transactions_of(&self, tag: &str) -> Result<Vec<String>> {
        let objects = self
            .objects(Call::read(
                &self.default_database,
                "SHOW TRANSACTIONS YIELD transactionId, currentQuery, metaData",
            ))
            .await?;
        Ok(transactions_with_tag(&objects, tag))
    }

    async fn terminate(&self, transactions: &[String]) -> Result<()> {
        let quoted: Vec<String> = transactions
            .iter()
            .map(|id| DatabaseDriver::Neo4j.quote_string(id))
            .collect();
        self.objects(Call {
            reads: false,
            ..Call::read(
                &self.default_database,
                &format!("TERMINATE TRANSACTIONS {}", quoted.join(", ")),
            )
        })
        .await?;
        Ok(())
    }
}

/// `5.26.0`, `2026.03`, `5.27-aura`
fn parse_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version
        .split(|character: char| !character.is_ascii_digit())
        .map(|part| part.parse::<u32>());
    Some((parts.next()?.ok()?, parts.next()?.ok()?))
}

/// `http://localhost:7474/db/neo4j/tx/50/commit`
fn transaction_id_of_commit_link(link: &str) -> Option<String> {
    let (_, id) = link.strip_suffix("/commit")?.rsplit_once('/')?;
    (!id.is_empty()).then(|| id.to_string())
}

/// The transactions that run the statement marked with `tag`. A server from
/// before 2026.04 takes no metadata, so the comment in the text counts as well.
fn transactions_with_tag(objects: &[Map<String, Value>], tag: &str) -> Vec<String> {
    objects
        .iter()
        .filter(|transaction| {
            let marked = transaction
                .get("metaData")
                .and_then(|metadata| metadata.get(TAG_METADATA))
                .and_then(Value::as_str)
                == Some(tag);
            let comment = format!("/* {tag} */");
            marked
                || transaction
                    .get("currentQuery")
                    .and_then(Value::as_str)
                    .is_some_and(|query| query.contains(&comment))
        })
        .filter_map(|transaction| transaction.get("transactionId")?.as_str())
        .map(str::to_string)
        .collect()
}

/// Words a query that only reads may start with.
const STARTERS: &[&str] = &[
    "MATCH", "OPTIONAL", "WITH", "UNWIND", "RETURN", "CALL", "SHOW", "PROFILE", "EXPLAIN", "USE",
    "CYPHER",
];

/// Words that change data, the schema or the server, or reach outside of it:
/// `LOAD CSV` opens files and addresses.
const REFUSED_WORDS: &[&str] = &[
    "CREATE",
    "INSERT",
    "MERGE",
    "SET",
    "DELETE",
    "DETACH",
    "NODETACH",
    "REMOVE",
    "FOREACH",
    "DROP",
    "ALTER",
    "RENAME",
    "GRANT",
    "DENY",
    "REVOKE",
    "LOAD",
    "START",
    "STOP",
    "TERMINATE",
    "ENABLE",
    "DEALLOCATE",
    "REALLOCATE",
    "DRYRUN",
    "TRANSACTIONS",
];

/// The procedures that only read. Any other may do anything at all.
const READING_PROCEDURES: &[&str] = &[
    "db.labels",
    "db.relationshiptypes",
    "db.propertykeys",
    "db.info",
    "db.ping",
    "db.indexes",
    "db.constraints",
    "db.schema.visualization",
    "db.schema.nodetypeproperties",
    "db.schema.reltypeproperties",
    "db.index.fulltext.listavailableanalyzers",
    "db.index.fulltext.querynodes",
    "db.index.fulltext.queryrelationships",
    "db.index.vector.querynodes",
    "db.index.vector.queryrelationships",
    "dbms.components",
    "dbms.functions",
    "dbms.info",
    "dbms.procedures",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum CypherToken {
    Word(String),
    Symbol(char),
    /// A string or a name in backticks.
    Quoted,
}

/// Refuses `text` unless it is a single Cypher query that only reads.
///
/// The provider also runs whatever passes in a transaction that the server lets
/// nothing be written in, but that mode does not stop a procedure from acting on
/// the server itself. A false refusal costs a rewrite, a false pass costs data.
pub fn check_read_only(text: &str) -> Result<()> {
    let refuse = |reason: String| -> Result<()> { Err(NotARead(reason).into()) };
    let tokens = cypher_tokens(text)?;
    let Some(CypherToken::Word(first)) = tokens.first() else {
        return refuse("there is no query to run".to_string());
    };
    if !STARTERS.contains(&first.as_str()) {
        return refuse(format!(
            "only reads can be run here, and `{first}` does not start one (allowed: {})",
            STARTERS.join(", ")
        ));
    }
    let lists_transactions = first == "SHOW";
    for (position, token) in tokens.iter().enumerate() {
        let CypherToken::Word(word) = token else {
            continue;
        };
        if names_something(&tokens, position) {
            continue;
        }
        if word == "CALL" {
            check_call(tokens.get(position + 1..).unwrap_or_default())?;
        } else if REFUSED_WORDS.contains(&word.as_str())
            && !(word == "TRANSACTIONS" && lists_transactions)
        {
            return refuse(format!(
                "`{word}` can change data or the server, so it is refused in a read-only query"
            ));
        }
    }
    Ok(())
}

/// Whether the word is a label, a relationship type or a property, which may be
/// spelled like a clause: `n.set`, `(:Create)`.
fn names_something(tokens: &[CypherToken], position: usize) -> bool {
    let before = |distance: usize| {
        position
            .checked_sub(distance)
            .and_then(|position| tokens.get(position))
    };
    match before(1) {
        Some(CypherToken::Symbol(':')) => true,
        Some(CypherToken::Symbol('.')) => match before(2) {
            Some(CypherToken::Word(owner)) => {
                !owner.starts_with(|character: char| character.is_ascii_digit())
            }
            Some(CypherToken::Symbol(symbol)) => matches!(symbol, ')' | ']' | '}'),
            Some(CypherToken::Quoted) => true,
            None => false,
        },
        _ => false,
    }
}

/// `CALL { ... }` and `CALL (n) { ... }` run a query that is read with the rest;
/// `CALL name(...)` runs a procedure.
fn check_call(after: &[CypherToken]) -> Result<()> {
    if matches!(after.first(), Some(CypherToken::Symbol('{' | '('))) {
        return Ok(());
    }
    let mut name = String::new();
    for token in after {
        match token {
            CypherToken::Word(word) if name.is_empty() || name.ends_with('.') => {
                name.push_str(&word.to_ascii_lowercase());
            }
            CypherToken::Symbol('.') => name.push('.'),
            _ => break,
        }
    }
    if READING_PROCEDURES.contains(&name.as_str()) {
        return Ok(());
    }
    Err(NotARead(format!(
        "the procedure `{name}` is not known to only read, so it is refused in a read-only query"
    ))
    .into())
}

/// What `text` does to nodes or relationships that nothing narrows: no condition or
/// property on them, none on what they are connected to, and no `LIMIT`. What cannot
/// be told is taken for the whole.
pub(crate) fn unrestricted_change(text: &str) -> Option<Operation> {
    let tokens = written_cypher_tokens(text).ok()?;
    if let [drop, database, ..] = tokens.as_slice()
        && drop.is_word("DROP")
        && database.is_word("DATABASE")
    {
        return Some(Operation::DropDatabase);
    }
    ChangeReader::new(tokens).read()
}

#[derive(Debug, Clone)]
struct WrittenToken {
    token: CypherToken,
    /// As the query spells it, since the names of variables differ by case. Empty
    /// for a string.
    text: String,
    /// How far after an opening bracket the closing one stands.
    closes_after: Option<usize>,
}

impl WrittenToken {
    fn is_word(&self, word: &str) -> bool {
        matches!(&self.token, CypherToken::Word(found) if found == word)
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.token == CypherToken::Symbol(symbol)
    }

    fn opens(&self) -> bool {
        matches!(self.token, CypherToken::Symbol('(' | '[' | '{'))
    }

    fn closes(&self) -> bool {
        matches!(self.token, CypherToken::Symbol(')' | ']' | '}'))
    }

    fn name(&self) -> Option<&str> {
        let may_be_a_name = match &self.token {
            CypherToken::Word(word) => {
                !word.starts_with(|character: char| character == '$' || character.is_ascii_digit())
            }
            CypherToken::Quoted => true,
            CypherToken::Symbol(_) => false,
        };
        (may_be_a_name && !self.text.is_empty()).then_some(self.text.as_str())
    }
}

/// The words a clause begins with, or that end the one before.
const CLAUSES: &[&str] = &[
    "CALL", "CREATE", "DELETE", "DETACH", "FINISH", "FOREACH", "INSERT", "LIMIT", "LOAD", "MATCH",
    "MERGE", "NODETACH", "OFFSET", "ON", "OPTIONAL", "ORDER", "REMOVE", "RETURN", "SET", "SKIP",
    "UNION", "UNWIND", "USE", "USING", "WHERE", "WITH", "YIELD",
];

/// The variables that can be used at a point of a query, each with its group.
type Scope = HashMap<String, usize>;

/// What the braces of a `CALL { ... }` put aside until they close.
struct OuterQuery {
    scope: Scope,
    /// The scope that each part of a `UNION` in the braces begins with.
    imported: Scope,
    returned: Vec<Scope>,
}

struct Pattern {
    names: Vec<String>,
    has_a_condition: bool,
}

/// Goes over the clauses of a query and keeps track of which variables are narrowed.
/// Variables that a pattern connects are in one group, as narrowing one of them
/// narrows the others.
struct ChangeReader {
    tokens: Vec<WrittenToken>,
    index: usize,
    /// The group that each group was joined to, or itself.
    parents: Vec<usize>,
    is_narrowed: Vec<bool>,
    scope: Scope,
    outer_queries: Vec<OuterQuery>,
    has_returned: bool,
    matches_something: bool,
    /// The groups that an `OPTIONAL MATCH` looked for each group from: a condition
    /// that drops the rows of the one drops those of the others.
    origins: Vec<Vec<usize>>,
    /// What an `OPTIONAL MATCH` found, with what it was looked for from. Its `WHERE`
    /// drops none of the rows found before.
    optional: Option<Vec<(usize, HashSet<usize>)>>,
}

impl ChangeReader {
    fn new(tokens: Vec<WrittenToken>) -> Self {
        Self {
            tokens,
            index: 0,
            parents: Vec::new(),
            is_narrowed: Vec::new(),
            scope: Scope::default(),
            outer_queries: Vec::new(),
            has_returned: false,
            matches_something: false,
            origins: Vec::new(),
            optional: None,
        }
    }

    fn read(mut self) -> Option<Operation> {
        while let Some(token) = self.tokens.get(self.index) {
            if token.is_symbol('}') {
                self.index += 1;
                self.leave_a_subquery();
                continue;
            }
            let CypherToken::Word(word) = &token.token else {
                self.index += 1;
                continue;
            };
            if !CLAUSES.contains(&word.as_str()) || self.is_a_name(self.index) {
                self.index += 1;
                continue;
            }
            let word = word.clone();
            self.index += 1;
            if !matches!(word.as_str(), "WHERE" | "USING") {
                self.optional = None;
            }
            match word.as_str() {
                // `ON MATCH SET` belongs to a `MERGE`, `ON ERROR` to a `CALL`.
                "ON" => self.index += 1,
                "OPTIONAL" => {
                    if self.is_at("MATCH") {
                        self.index += 1;
                        self.read_match(true);
                    }
                }
                "MATCH" => self.read_match(false),
                "WHERE" => self.read_condition(),
                "WITH" => self.read_projection(),
                "RETURN" => {
                    self.read_projection();
                    self.has_returned = true;
                }
                "LIMIT" => {
                    // Groups of their own: outside of these rows nothing is narrowed.
                    let names: Vec<String> = self.scope.keys().cloned().collect();
                    for name in names {
                        self.declare(name, true);
                    }
                }
                "DELETE" => {
                    let clause = self.take_clause();
                    if self.changes_the_unrestricted(&clause) {
                        return Some(Operation::Delete);
                    }
                }
                "SET" | "REMOVE" => {
                    let clause = self.take_clause();
                    for item in self.split_at_commas(clause) {
                        // The rest of the item is the new value.
                        let changed = item
                            .clone()
                            .find(|index| {
                                self.tokens.get(*index).is_some_and(|token| !token.opens())
                            })
                            .map_or(item, |index| index..index + 1);
                        if self.changes_the_unrestricted(&changed) {
                            return Some(Operation::Update);
                        }
                    }
                }
                "CREATE" | "MERGE" | "INSERT" => {
                    let clause = self.take_clause();
                    for name in self.read_pattern(clause).names {
                        if !self.scope.contains_key(&name) {
                            self.declare(name, true);
                        }
                    }
                }
                "UNWIND" => {
                    let clause = self.take_clause();
                    if let Some((name, group)) = self.read_item(clause) {
                        self.scope.insert(name, group);
                    }
                }
                "YIELD" => {
                    let clause = self.take_clause();
                    for item in self.split_at_commas(clause) {
                        let name = item
                            .end
                            .checked_sub(1)
                            .filter(|last| item.contains(last))
                            .and_then(|last| self.tokens.get(last)?.name());
                        if let Some(name) = name.map(str::to_string) {
                            self.declare(name, true);
                        }
                    }
                }
                "FOREACH" => self.read_foreach(),
                "LOAD" => self.read_load(),
                "CALL" => self.read_call(),
                "UNION" => {
                    let has_returned = std::mem::take(&mut self.has_returned);
                    let part = std::mem::take(&mut self.scope);
                    if let Some(outer) = self.outer_queries.last_mut() {
                        if has_returned {
                            outer.returned.push(part);
                        }
                        self.scope = outer.imported.clone();
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn is_at(&self, word: &str) -> bool {
        self.tokens
            .get(self.index)
            .is_some_and(|token| token.is_word(word))
    }

    /// Whether the word is a label, a relationship type, a property or a key, which
    /// may be spelled like a clause, or the end of `STARTS WITH`.
    fn is_a_name(&self, index: usize) -> bool {
        let before = |distance: usize| {
            index
                .checked_sub(distance)
                .and_then(|index| self.tokens.get(index))
        };
        let Some(previous) = before(1) else {
            return false;
        };
        let is_a_property = previous.is_symbol('.')
            && !before(2).is_some_and(|token| {
                token
                    .text
                    .starts_with(|character: char| character.is_ascii_digit())
            });
        previous.is_symbol(':')
            || is_a_property
            || previous.is_word("STARTS")
            || previous.is_word("ENDS")
    }

    /// The tokens up to the next clause, or to the bracket that ends this query.
    fn take_clause(&mut self) -> Range<usize> {
        let start = self.index;
        while let Some(token) = self.tokens.get(self.index) {
            let ends = match &token.token {
                CypherToken::Word(word) => {
                    CLAUSES.contains(&word.as_str()) && !self.is_a_name(self.index)
                }
                CypherToken::Symbol(_) => token.closes(),
                CypherToken::Quoted => false,
            };
            if ends {
                break;
            }
            self.index = self.after(self.index);
        }
        start..self.index
    }

    /// The index after the token, and after the brackets that it opens.
    fn after(&self, index: usize) -> usize {
        match self.tokens.get(index) {
            Some(token) if token.opens() => token
                .closes_after
                .map_or(self.tokens.len(), |length| index + length + 1),
            _ => index + 1,
        }
    }

    fn split_at_commas(&self, clause: Range<usize>) -> Vec<Range<usize>> {
        let mut items = Vec::new();
        let mut start = clause.start;
        let mut index = clause.start;
        while index < clause.end {
            if self
                .tokens
                .get(index)
                .is_some_and(|token| token.is_symbol(','))
            {
                items.push(start..index);
                start = index + 1;
            }
            index = self.after(index);
        }
        items.push(start..clause.end);
        items
    }

    fn representative(&mut self, mut group: usize) -> usize {
        while let Some(parent) = self.parents.get(group).copied()
            && parent != group
        {
            let grandparent = self.parents.get(parent).copied().unwrap_or(parent);
            if let Some(entry) = self.parents.get_mut(group) {
                *entry = grandparent;
            }
            group = grandparent;
        }
        group
    }

    fn new_group(&mut self, is_narrowed: bool) -> usize {
        self.parents.push(self.parents.len());
        self.is_narrowed.push(is_narrowed);
        self.origins.push(Vec::new());
        self.parents.len() - 1
    }

    fn declare(&mut self, name: String, is_narrowed: bool) {
        let group = self.new_group(is_narrowed);
        self.scope.insert(name, group);
    }

    fn is_group_narrowed(&mut self, group: usize) -> bool {
        let group = self.representative(group);
        self.is_narrowed.get(group).copied().unwrap_or_default()
    }

    fn narrow(&mut self, group: usize) {
        let group = self.representative(group);
        if let Some(is_narrowed) = self.is_narrowed.get_mut(group) {
            *is_narrowed = true;
        }
    }

    fn join(&mut self, one: usize, other: usize) {
        let is_narrowed = self.is_group_narrowed(one) || self.is_group_narrowed(other);
        let (one, other) = (self.representative(one), self.representative(other));
        if one == other {
            return;
        }
        if let Some(parent) = self.parents.get_mut(one) {
            *parent = other;
        }
        let origins = self.origins.get_mut(one).map(std::mem::take);
        if let (Some(origins), Some(joined)) = (origins, self.origins.get_mut(other)) {
            joined.extend(origins);
        }
        if is_narrowed {
            self.narrow(other);
        }
    }

    /// The group of the variable at `index`, unless the word there is something else.
    fn mentioned_group(&mut self, index: usize) -> Option<usize> {
        let name = self.tokens.get(index)?.name()?;
        let is_a_call = self
            .tokens
            .get(index + 1)
            .is_some_and(|next| next.is_symbol('('));
        if is_a_call || self.is_a_name(index) {
            return None;
        }
        let group = *self.scope.get(name)?;
        Some(self.representative(group))
    }

    fn mentioned_groups(&mut self, clause: Range<usize>) -> HashSet<usize> {
        clause
            .filter_map(|index| self.mentioned_group(index))
            .collect()
    }

    fn changes_the_unrestricted(&mut self, clause: &Range<usize>) -> bool {
        let groups = self.mentioned_groups(clause.clone());
        // Something that is not known here is more likely everything than not.
        (groups.is_empty() && self.matches_something)
            || groups
                .into_iter()
                .any(|group| !self.is_group_narrowed(group))
    }

    /// The variables of a pattern, and whether it asks for a property, as
    /// `(n {id: 1})`, `(n $properties)` and `(n WHERE n.id = 1)` do.
    fn read_pattern(&self, pattern: Range<usize>) -> Pattern {
        let mut names = Vec::new();
        let mut has_a_condition = false;
        // Where the brackets that are open at the moment close.
        let mut closings: Vec<usize> = Vec::new();
        let mut index = pattern.start;
        while index < pattern.end {
            let Some(token) = self.tokens.get(index) else {
                break;
            };
            while closings.last().is_some_and(|closing| *closing <= index) {
                closings.pop();
            }
            let previous = index
                .checked_sub(1)
                .and_then(|previous| self.tokens.get(previous));
            let next = self.tokens.get(index + 1);
            if token.is_symbol('{') {
                // The braces of `-->{1,3}` say how many steps the path takes.
                has_a_condition |= next.is_some_and(|key| key.name().is_some());
                index = self.after(index);
                continue;
            }
            if token.is_symbol('(') || token.is_symbol('[') {
                // `(n:$(label))`
                if previous.is_some_and(|previous| previous.text == "$") {
                    index = self.after(index);
                } else {
                    closings.push(self.after(index) - 1);
                    index += 1;
                }
                continue;
            }
            if let Some(closing) = closings.last().copied()
                && !self.is_a_name(index)
            {
                if token.is_word("WHERE") {
                    has_a_condition = true;
                    index = closing;
                    continue;
                }
                has_a_condition |= token.text.starts_with('$');
            }
            // `(name:Label)`, `[name]` and `name = (a)-->(b)`
            let names_an_element =
                previous.is_some_and(|previous| previous.is_symbol('(') || previous.is_symbol('['));
            let names_the_path =
                closings.is_empty() && next.is_some_and(|next| next.is_symbol('='));
            if (names_an_element || names_the_path)
                && let Some(name) = token.name()
            {
                names.push(name.to_string());
            }
            index += 1;
        }
        Pattern {
            names,
            has_a_condition,
        }
    }

    fn read_match(&mut self, is_optional: bool) {
        self.matches_something = true;
        let clause = self.take_clause();
        let mut found = Vec::new();
        for path in self.split_at_commas(clause) {
            let pattern = self.read_pattern(path);
            let group = self.new_group(pattern.has_a_condition);
            let mut known = HashSet::new();
            for name in pattern.names {
                match self.scope.get(&name).copied() {
                    Some(other) => {
                        let other = self.representative(other);
                        if other != group {
                            known.insert(other);
                        }
                    }
                    None => {
                        self.scope.insert(name, group);
                    }
                }
            }
            if is_optional {
                if known.iter().any(|known| self.is_group_narrowed(*known)) {
                    self.narrow(group);
                }
                if let Some(origins) = self.origins.get_mut(group) {
                    origins.extend(&known);
                }
                found.push((group, known));
            } else {
                for known in known {
                    self.join(known, group);
                }
            }
        }
        self.optional = is_optional.then_some(found);
    }

    fn read_condition(&mut self) {
        let clause = self.take_clause();
        let narrowed = self.groups_narrowed_by(clause);
        match self.optional.take() {
            Some(found) => {
                for (group, known) in found {
                    let group = self.representative(group);
                    let is_narrowed = narrowed.contains(&group)
                        || known
                            .into_iter()
                            .any(|known| narrowed.contains(&self.representative(known)));
                    if is_narrowed {
                        self.narrow(group);
                    }
                }
            }
            None => {
                let mut pending: Vec<usize> = narrowed.into_iter().collect();
                let mut seen = HashSet::new();
                while let Some(group) = pending.pop() {
                    let group = self.representative(group);
                    if seen.insert(group) {
                        self.narrow(group);
                        pending.extend(self.origins.get(group).into_iter().flatten());
                    }
                }
            }
        }
    }

    /// The groups that are narrowed whichever way the condition comes true: with
    /// `a.id = 1 OR n.id = 1` every `n` is still found next to one `a`.
    fn groups_narrowed_by(&mut self, condition: Range<usize>) -> HashSet<usize> {
        #[derive(Default)]
        struct Level {
            end: usize,
            is_negated: bool,
            negates_the_next: bool,
            operand_start: usize,
            operand: HashSet<usize>,
            joined_by_and: Option<HashSet<usize>>,
            joined_by_or: Option<HashSet<usize>>,
        }

        fn all_of(one: HashSet<usize>, other: HashSet<usize>) -> HashSet<usize> {
            let (mut large, small) = if one.len() < other.len() {
                (other, one)
            } else {
                (one, other)
            };
            large.extend(small);
            large
        }

        fn common_to(one: HashSet<usize>, other: HashSet<usize>) -> HashSet<usize> {
            let (large, mut small) = if one.len() < other.len() {
                (other, one)
            } else {
                (one, other)
            };
            small.retain(|group| large.contains(group));
            small
        }

        impl Level {
            fn new(start: usize, end: usize, is_negated: bool) -> Self {
                Self {
                    end,
                    is_negated,
                    operand_start: start,
                    ..Self::default()
                }
            }

            fn end_operand(&mut self, index: usize) {
                let operand = std::mem::take(&mut self.operand);
                self.joined_by_and = Some(match self.joined_by_and.take() {
                    None => operand,
                    Some(joined) if self.is_negated => common_to(joined, operand),
                    Some(joined) => all_of(joined, operand),
                });
                self.negates_the_next = false;
                self.operand_start = index + 1;
            }

            fn end_alternative(&mut self) {
                let alternative = self.joined_by_and.take().unwrap_or_default();
                self.joined_by_or = Some(match self.joined_by_or.take() {
                    None => alternative,
                    Some(joined) if self.is_negated => all_of(joined, alternative),
                    Some(joined) => common_to(joined, alternative),
                });
            }
        }

        fn joins(token: &WrittenToken) -> bool {
            token.is_word("AND") || token.is_word("OR") || token.is_word("XOR")
        }

        let mut level = Level::new(condition.start, condition.end, false);
        let mut outer_levels: Vec<Level> = Vec::new();
        let mut index = condition.start;
        loop {
            if index >= level.end {
                level.end_operand(index);
                level.end_alternative();
                let narrowed = level.joined_by_or.take().unwrap_or_default();
                let Some(outer) = outer_levels.pop() else {
                    return narrowed;
                };
                index = level.end + 1;
                level = outer;
                level.operand = narrowed;
                continue;
            }
            let Some(token) = self.tokens.get(index) else {
                return HashSet::new();
            };
            let after = self.after(index).min(level.end);
            if joins(token) && !self.is_a_name(index) {
                let is_and = token.is_word("AND");
                level.end_operand(index);
                if !is_and {
                    level.end_alternative();
                }
                index += 1;
            } else if token.is_word("NOT") && index == level.operand_start {
                level.negates_the_next ^= true;
                level.operand_start = index + 1;
                index += 1;
            } else if token.is_symbol('(')
                && token.closes_after.is_some()
                && index == level.operand_start
                && (after == level.end || self.tokens.get(after).is_some_and(joins))
            {
                let is_negated = level.is_negated ^ level.negates_the_next;
                outer_levels.push(level);
                level = Level::new(index + 1, after - 1, is_negated);
                index += 1;
            } else {
                // `n:Label` picks no more than `MATCH (n:Label)` does.
                let is_a_label_test = after == index + 1
                    && self
                        .tokens
                        .get(after)
                        .is_some_and(|next| next.is_symbol(':'));
                if is_a_label_test {
                    index = after;
                    continue;
                }
                // The brackets of a call, a list or a pattern are a part of the operand.
                for mentioned in index..after {
                    level.operand.extend(self.mentioned_group(mentioned));
                }
                index = after;
            }
        }
    }

    fn read_projection(&mut self) {
        let mut clause = self.take_clause();
        if self
            .tokens
            .get(clause.start)
            .is_some_and(|token| token.is_word("DISTINCT"))
        {
            clause.start += 1;
        }
        let mut projected = Scope::default();
        for item in self.split_at_commas(clause) {
            let is_everything = item.len() == 1
                && self
                    .tokens
                    .get(item.start)
                    .is_some_and(|token| token.is_symbol('*'));
            if is_everything {
                projected.extend(self.scope.clone());
            } else if let Some((name, group)) = self.read_item(item) {
                projected.insert(name, group);
            }
        }
        self.scope = projected;
    }

    /// The variable that `expression AS name` or `name` hands on, and its group.
    fn read_item(&mut self, item: Range<usize>) -> Option<(String, usize)> {
        let name = item.end.checked_sub(1)?;
        let alias = name
            .checked_sub(1)
            .filter(|alias| item.contains(alias))
            .filter(|alias| {
                self.tokens
                    .get(*alias)
                    .is_some_and(|token| token.is_word("AS"))
            });
        let expression = match alias {
            Some(alias) => item.start..alias,
            None if item.len() == 1 => item,
            None => return None,
        };
        let name = self.tokens.get(name)?.name()?.to_string();
        Some((name, self.group_of_expression(expression)))
    }

    fn group_of_expression(&mut self, expression: Range<usize>) -> usize {
        let groups: Vec<usize> = self.mentioned_groups(expression).into_iter().collect();
        if let [only] = groups.as_slice() {
            return *only;
        }
        let is_narrowed = groups
            .into_iter()
            .all(|group| self.is_group_narrowed(group));
        self.new_group(is_narrowed)
    }

    /// `FOREACH (name IN list | clauses)`: the clauses are read with the rest.
    fn read_foreach(&mut self) {
        let name = self.index + 1;
        let end = self.after(self.index);
        let bar = (name..end).find(|index| {
            self.tokens
                .get(*index)
                .is_some_and(|token| token.is_symbol('|'))
        });
        let (Some(bar), Some(variable)) = (
            bar,
            self.tokens
                .get(name)
                .and_then(|token| token.name())
                .map(str::to_string),
        ) else {
            return;
        };
        let group = self.group_of_expression(name + 1..bar);
        self.scope.insert(variable, group);
        self.index = bar + 1;
    }

    /// `LOAD CSV WITH HEADERS FROM 'address' AS name`
    fn read_load(&mut self) {
        while let Some(token) = self.tokens.get(self.index) {
            let is_the_last = token.is_word("AS");
            self.index += 1;
            if is_the_last {
                break;
            }
        }
        let name = self.tokens.get(self.index).and_then(|token| token.name());
        if let Some(name) = name.map(str::to_string) {
            self.declare(name, true);
        }
    }

    /// `CALL { ... }`, `CALL (n) { ... }` or `CALL procedure(...)`.
    fn read_call(&mut self) {
        let Some(token) = self.tokens.get(self.index) else {
            return;
        };
        let mut imported: Vec<String> = Vec::new();
        let mut imports_everything = false;
        if token.is_symbol('(') {
            let after = self.after(self.index);
            for token in self.tokens.get(self.index..after).unwrap_or_default() {
                imports_everything |= token.is_symbol('*');
                imported.extend(token.name().map(str::to_string));
            }
            self.index = after;
        }
        if !self
            .tokens
            .get(self.index)
            .is_some_and(|token| token.is_symbol('{'))
        {
            self.take_clause();
            return;
        }
        self.index += 1;
        // Such a subquery names what it takes in by the `WITH` it begins with.
        if imports_everything || self.is_at("WITH") {
            imported = self.scope.keys().cloned().collect();
        }
        // In groups of their own, since what the subquery narrows for itself stays as
        // it was outside.
        let mut scope = Scope::default();
        for name in imported {
            if let Some(group) = self.scope.get(&name).copied() {
                let is_narrowed = self.is_group_narrowed(group);
                scope.insert(name, self.new_group(is_narrowed));
            }
        }
        self.outer_queries.push(OuterQuery {
            scope: std::mem::replace(&mut self.scope, scope.clone()),
            imported: scope,
            returned: Vec::new(),
        });
    }

    fn leave_a_subquery(&mut self) {
        let Some(mut outer) = self.outer_queries.pop() else {
            return;
        };
        if std::mem::take(&mut self.has_returned) {
            outer.returned.push(std::mem::take(&mut self.scope));
        }
        let mut groups_by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (name, group) in outer.returned.into_iter().flatten() {
            groups_by_name.entry(name).or_default().push(group);
        }
        self.scope = outer.scope;
        for (name, groups) in groups_by_name {
            let only = groups.first().copied().filter(|_| groups.len() == 1);
            let group = match only {
                Some(only) => only,
                None => {
                    let is_narrowed = groups
                        .into_iter()
                        .all(|group| self.is_group_narrowed(group));
                    self.new_group(is_narrowed)
                }
            };
            self.scope.insert(name, group);
        }
    }
}

/// The words of a query in upper case, with comments left out.
fn cypher_tokens(text: &str) -> Result<Vec<CypherToken>> {
    let tokens = written_cypher_tokens(text)?;
    Ok(tokens.into_iter().map(|written| written.token).collect())
}

fn written_cypher_tokens(text: &str) -> Result<Vec<WrittenToken>> {
    let refuse =
        |reason: &str| -> Result<Vec<WrittenToken>> { Err(NotARead(reason.to_string()).into()) };
    let written = |token: CypherToken, text: String| WrittenToken {
        token,
        text,
        closes_after: None,
    };
    let written_word = |word: String| written(CypherToken::Word(word.to_uppercase()), word);
    // The server puts the character in place before it reads the query, so an
    // escaped quote would end a string that still looks open here.
    if text.contains("\\u") || text.contains("\\U") {
        return refuse("`\\u` is refused in a read-only query");
    }
    let text = text.trim();
    let text = text.strip_suffix(';').unwrap_or(text);
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character.is_alphanumeric() || matches!(character, '_' | '$') {
            word.push(character);
            continue;
        }
        if !word.is_empty() {
            tokens.push(written_word(std::mem::take(&mut word)));
        }
        match character {
            '\'' | '"' | '`' => {
                let mut name = String::new();
                loop {
                    match characters.next() {
                        None => return refuse("a quote is left open"),
                        Some('\\') if character != '`' => {
                            characters.next();
                        }
                        Some(next) if next == character => break,
                        Some(next) if character == '`' => name.push(next),
                        Some(_) => {}
                    }
                }
                tokens.push(written(CypherToken::Quoted, name));
            }
            '/' if characters.peek() == Some(&'/') => {
                while characters
                    .next_if(|next| !matches!(next, '\n' | '\r'))
                    .is_some()
                {}
            }
            '/' if characters.peek() == Some(&'*') => {
                characters.next();
                let mut previous = ' ';
                loop {
                    match characters.next() {
                        None => return refuse("a comment is left open"),
                        Some('/') if previous == '*' => break,
                        Some(next) => previous = next,
                    }
                }
            }
            ';' => return refuse("only one query can be run at a time"),
            '\\' => return refuse("backslashes outside a string are refused"),
            character if character.is_whitespace() => {}
            character => {
                tokens.push(written(
                    CypherToken::Symbol(character),
                    character.to_string(),
                ));
            }
        }
    }
    if !word.is_empty() {
        tokens.push(written_word(word));
    }
    let mut open = Vec::new();
    let mut pairs = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.opens() {
            open.push(index);
        } else if token.closes() {
            pairs.extend(open.pop().map(|opening| (opening, index)));
        }
    }
    for (opening, closing) in pairs {
        if let Some(token) = tokens.get_mut(opening) {
            token.closes_after = Some(closing - opening);
        }
    }
    Ok(tokens)
}

fn texts(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn text_of<'a>(object: &'a Map<String, Value>, field: &str) -> &'a str {
    object
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// One column for each property. A label is described once for every set of
/// labels it is found in, and those are put together here.
fn property_columns<'a>(rows: impl Iterator<Item = &'a Map<String, Value>>) -> Vec<ColumnInfo> {
    let mut properties: BTreeMap<String, (Vec<String>, bool)> = BTreeMap::new();
    let mut combinations = 0usize;
    let mut found_in: HashMap<String, usize> = HashMap::new();
    let mut seen: HashSet<Vec<String>> = HashSet::new();
    for row in rows {
        if seen.insert(texts(row.get("nodeLabels"))) {
            combinations += 1;
        }
        let Some(name) = row.get("propertyName").and_then(Value::as_str) else {
            continue;
        };
        *found_in.entry(name.to_string()).or_default() += 1;
        let (types, mandatory) = properties
            .entry(name.to_string())
            .or_insert_with(|| (Vec::new(), true));
        for found in texts(row.get("propertyTypes")) {
            if !types.contains(&found) {
                types.push(found);
            }
        }
        *mandatory &= row.get("mandatory").and_then(Value::as_bool) == Some(true);
    }
    properties
        .into_iter()
        .map(|(name, (types, mandatory))| {
            let everywhere = found_in.get(&name) == Some(&combinations);
            ColumnInfo {
                data_type: types.join(" | "),
                is_nullable: !(mandatory && everywhere),
                column_key: None,
                default_value: None,
                extra: String::new(),
                name,
            }
        })
        .collect()
}

fn covers(object: &Map<String, Value>, name: GraphName<'_>) -> bool {
    text_of(object, "entityType") == name.entity_type()
        && texts(object.get("labelsOrTypes"))
            .iter()
            .any(|covered| covered == name.name())
}

fn index_info(index: &Map<String, Value>) -> IndexInfo {
    let is_unique = index
        .get("owningConstraint")
        .is_some_and(|constraint| !constraint.is_null())
        || text_of(index, "uniqueness") == "UNIQUE";
    IndexInfo {
        name: text_of(index, "name").to_string(),
        columns: texts(index.get("properties")),
        unique: is_unique,
        index_type: text_of(index, "type").to_string(),
    }
}

fn constraint_info(constraint: &Map<String, Value>) -> CheckConstraintInfo {
    let kind = text_of(constraint, "type");
    let properties = texts(constraint.get("properties")).join(", ");
    let property_type = text_of(constraint, "propertyType");
    CheckConstraintInfo {
        name: text_of(constraint, "name").to_string(),
        expression: if property_type.is_empty() {
            format!("{kind} ({properties})")
        } else {
            format!("{kind} ({properties} :: {property_type})")
        },
    }
}

const NODE_PROPERTIES: &str =
    "CALL db.schema.nodeTypeProperties() YIELD nodeLabels, propertyName, propertyTypes, mandatory";
const RELATIONSHIP_PROPERTIES: &str =
    "CALL db.schema.relTypeProperties() YIELD relType, propertyName, propertyTypes, mandatory";

/// The procedure writes a type as ``:`KNOWS` ``.
fn written_type(name: &str) -> String {
    format!(":{}", DatabaseDriver::Neo4j.quote_identifier(name))
}

#[async_trait]
impl DbProvider for Neo4jProvider {
    async fn ping(&self) -> Result<()> {
        self.schema_objects("", "RETURN 1").await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(self
            .connection
            .databases()
            .await
            .context("Failed to list the databases")?
            .into_iter()
            .filter(|database| database.is_online && database.name != SYSTEM_DATABASE)
            .map(|database| DatabaseInfo {
                name: database.name,
            })
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let labels = self
            .schema_objects(
                database,
                "CALL db.labels() YIELD label RETURN label ORDER BY label",
            )
            .await
            .context("Failed to list the labels")?;
        let types = self
            .schema_objects(
                database,
                "CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType ORDER BY relationshipType",
            )
            .await
            .context("Failed to list the relationship types")?;
        let labels = labels
            .iter()
            .map(|row| GraphName::Label(text_of(row, "label")));
        let types = types
            .iter()
            .map(|row| GraphName::RelationshipType(text_of(row, "relationshipType")));
        Ok(labels
            .chain(types)
            .map(|name| TableInfo {
                name: name.to_string(),
                kind: TableKind::Table,
            })
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let (query, name) = match GraphName::require(table)? {
            GraphName::Label(label) => (
                format!(
                    "{NODE_PROPERTIES} WITH * WHERE $name IN nodeLabels RETURN nodeLabels, propertyName, propertyTypes, mandatory"
                ),
                label.to_string(),
            ),
            GraphName::RelationshipType(name) => (
                format!(
                    "{RELATIONSHIP_PROPERTIES} WITH * WHERE relType = $name RETURN propertyName, propertyTypes, mandatory"
                ),
                written_type(name),
            ),
        };
        let database = self.connection.database_or_default(database);
        let rows = self
            .connection
            .objects(Call::read(database, &query).with_parameter("name", &name))
            .await
            .with_context(|| format!("Failed to describe {table}"))?;
        Ok(property_columns(rows.iter()))
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let nodes = self
            .schema_objects(
                database,
                &format!(
                    "{NODE_PROPERTIES} RETURN nodeLabels, propertyName, propertyTypes, mandatory"
                ),
            )
            .await
            .context("Failed to describe the labels")?;
        let relationships = self
            .schema_objects(
                database,
                &format!(
                    "{RELATIONSHIP_PROPERTIES} RETURN relType, propertyName, propertyTypes, mandatory"
                ),
            )
            .await
            .context("Failed to describe the relationship types")?;
        Ok(tables
            .iter()
            .filter_map(|table| {
                let columns = match GraphName::parse(table)? {
                    GraphName::Label(label) => property_columns(nodes.iter().filter(|row| {
                        texts(row.get("nodeLabels"))
                            .iter()
                            .any(|found| found == label)
                    })),
                    GraphName::RelationshipType(name) => {
                        let written = written_type(name);
                        property_columns(
                            relationships
                                .iter()
                                .filter(|row| text_of(row, "relType") == written),
                        )
                    }
                };
                Some((table.clone(), columns))
            })
            .collect())
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(database, sql, true)
            .await
            .context("Query execution failed")
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        check_read_only(query)?;
        self.run_for_the_grid(database, query, false).await
    }

    fn holds_transactions(&self) -> bool {
        true
    }

    async fn begin_transaction(
        &self,
        database: &str,
        abandoned_after: Option<Duration>,
    ) -> Result<()> {
        let database = self.connection.database_or_default(database);
        let mut transaction = self.connection.transaction.lock().await;
        if transaction.is_some() {
            anyhow::bail!("A transaction is already open on this connection");
        }
        let opened = self
            .connection
            .open_transaction(database)
            .await
            .context("Failed to open a transaction")?;
        let id = opened.id.clone();
        *transaction = Some(opened);
        self.connection
            .set_transaction_opened_at(Some(Instant::now()));
        self.keep_transaction_alive(id, abandoned_after);
        Ok(())
    }

    async fn commit_transaction(&self) -> Result<()> {
        let mut transaction = self.connection.transaction.lock().await;
        let open = transaction
            .take()
            .context("There is no open transaction to commit")?;
        self.connection.set_transaction_opened_at(None);
        self.connection
            .finish_transaction(&open, true)
            .await
            .context("Failed to commit the transaction")
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let mut transaction = self.connection.transaction.lock().await;
        let Some(open) = transaction.take() else {
            return Ok(());
        };
        self.connection.set_transaction_opened_at(None);
        self.connection
            .finish_transaction(&open, false)
            .await
            .context("Failed to roll the transaction back")
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        *self
            .connection
            .transaction_opened_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream_console(database, sql, true, sink).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        check_read_only(sql)?;
        self.stream_console(database, sql, false, sink).await
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// Both kinds of request end the statement's transaction: the server knows
    /// no smaller step, so the work of an explicit one is rolled back too.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let connection = &self.connection;
        let Some(running) = connection.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            let found =
                tokio::time::timeout(CONTROL_TIMEOUT, connection.transactions_of(&running.tag))
                    .await
                    .context("Timed out looking for the running query")?
                    .context("Failed to look for the running query")?;
            if !found.is_empty() {
                tokio::time::timeout(CONTROL_TIMEOUT, connection.terminate(&found))
                    .await
                    .context("Timed out asking the server to stop the query")?
                    .context("The server refused to stop the query")?;
                return Ok(Interrupted::Requested);
            }
            if connection.statements.running().as_ref() != Some(&running)
                || Instant::now() >= deadline
            {
                return Ok(Interrupted::NothingRunning);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let name = GraphName::require(table)?;
        let constraints = self
            .schema_objects(database, "SHOW CONSTRAINTS YIELD *")
            .await
            .context("Failed to read the constraints")?;
        let indexes = self
            .schema_objects(database, "SHOW INDEXES YIELD *")
            .await
            .context("Failed to read the indexes")?;
        let statements: Vec<String> = constraints
            .iter()
            .filter(|constraint| covers(constraint, name))
            .chain(indexes.iter().filter(|index| {
                // The constraint creates the index it needs.
                covers(index, name) && !index_info(index).unique
            }))
            .map(|object| text_of(object, "createStatement"))
            .filter(|statement| !statement.is_empty())
            .map(|statement| format!("{statement};\n"))
            .collect();
        if statements.is_empty() {
            return Ok(format!(
                "// {table} has no constraints and no indexes. It exists for as long as something carries it.\n"
            ));
        }
        Ok(statements.concat())
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        Ok(format!(
            "CREATE DATABASE {};\n",
            DatabaseDriver::Neo4j.quote_identifier(database)
        ))
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let name = GraphName::require(table)?;
        Ok(self
            .schema_objects(database, "SHOW INDEXES")
            .await
            .with_context(|| format!("Failed to list the indexes of {table}"))?
            .iter()
            .filter(|index| covers(index, name))
            .map(index_info)
            .collect())
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let name = GraphName::require(table)?;
        Ok(self
            .schema_objects(database, "SHOW CONSTRAINTS")
            .await
            .with_context(|| format!("Failed to list the constraints of {table}"))?
            .iter()
            .filter(|constraint| covers(constraint, name))
            .map(constraint_info)
            .collect())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        Ok(self
            .schema_objects(SYSTEM_DATABASE, "SHOW USERS")
            .await
            .context("Failed to list the users")?
            .iter()
            .map(|user| UserInfo {
                name: text_of(user, "user").to_string(),
                host: String::new(),
                grants: texts(user.get("roles")),
            })
            .collect())
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let name = GraphName::require(table)?;
        let (pattern, variable) = name.pattern();
        let delete = match name {
            GraphName::Label(_) => "DETACH DELETE",
            GraphName::RelationshipType(_) => "DELETE",
        };
        self.execute_query(database, &format!("MATCH {pattern} {delete} {variable}"))
            .await
            .with_context(|| format!("Failed to delete everything in {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, _database: &str, table: &str) -> Result<()> {
        anyhow::bail!(
            "{table} cannot be dropped by itself: a label or a relationship type is gone with the last node or relationship that carries it. Delete those, or take the label off with `REMOVE n:Label`"
        )
    }

    async fn rename_table(&self, _database: &str, old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!(
            "Neo4j cannot rename {old_name}. Give the nodes another label with `MATCH (n:Old) SET n:New REMOVE n:Old`; a relationship has to be created again with the new type"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(object) => object,
            other => panic!("not an object: {other}"),
        }
    }

    fn node(id: &str, properties: Value) -> Value {
        json!({ "elementId": id, "labels": ["Person"], "properties": properties })
    }

    fn cells(row: &[Option<String>]) -> Vec<&str> {
        row.iter()
            .map(|cell| cell.as_deref().unwrap_or("NULL"))
            .collect()
    }

    #[test]
    fn a_label_and_a_type_of_the_same_name_are_told_apart() {
        for (written, name, pattern) in [
            (
                "(:Person)",
                GraphName::Label("Person"),
                ("(n:`Person`)", "n"),
            ),
            (
                "[:KNOWS]",
                GraphName::RelationshipType("KNOWS"),
                ("()-[r:`KNOWS`]->()", "r"),
            ),
            (
                "(:odd`) name)",
                GraphName::Label("odd`) name"),
                ("(n:`odd``) name`)", "n"),
            ),
        ] {
            assert_eq!(GraphName::parse(written), Some(name));
            assert_eq!(name.to_string(), written);
            let (found, variable) = name.pattern();
            assert_eq!((found.as_str(), variable), pattern);
        }
        assert_eq!(GraphName::parse("Person"), None);
    }

    fn scanned(protocol: Protocol, reply: &str, piece: usize) -> (Vec<Value>, Value, Value) {
        let mut scanner = RowScanner::new(protocol);
        let mut rows = Vec::new();
        for chunk in reply.as_bytes().chunks(piece) {
            scanner.feed(chunk, &mut rows).expect("it is small");
        }
        let rows = rows
            .iter()
            .map(|row| serde_json::from_slice(row).expect("a row is JSON"))
            .collect();
        let head = scanner.head().unwrap_or_default();
        (rows, head, scanner.finish().expect("the rest is JSON"))
    }

    #[test]
    fn rows_are_taken_out_of_a_reply_wherever_it_is_cut() {
        let query_api = r#"{"data": {"fields": ["values", "b"], "values": [ ["]\"[", {"values": [1]}], [null, []] ]},
            "counters": {"nodesCreated": 2}, "transaction": {"id": "x"}}"#;
        let transactional = r#"{"results":[{"columns":["data"],"data":[{"row":["}"],"meta":[null]},{"row":[2],"meta":[null]}],"stats":{"nodes_created":1}}],"errors":[]}"#;
        for piece in [1, 2, 3, 7, 4096] {
            let (rows, head, rest) = scanned(Protocol::QueryApi, query_api, piece);
            assert_eq!(
                rows,
                [json!(["]\"[", { "values": [1] }]), json!([null, []])]
            );
            assert_eq!(
                Protocol::QueryApi.fields(&head),
                Some(vec!["values".to_string(), "b".to_string()])
            );
            assert_eq!(rest["data"]["values"], json!([]));
            assert_eq!(rest["counters"]["nodesCreated"], 2);
            assert!(holds_transaction(&rest));

            let (rows, head, rest) = scanned(Protocol::Transactional, transactional, piece);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["row"], json!(["}"]));
            assert_eq!(
                Protocol::Transactional.fields(&head),
                Some(vec!["data".to_string()])
            );
            assert_eq!(rest["errors"], json!([]));
            assert!(!holds_transaction(&rest));
        }
    }

    #[test]
    fn a_reply_that_is_cut_short_or_is_not_json_is_told_as_it_came() {
        for text in [
            "{\"data\":{\"fields\":[\"a\"],\"values\":[[1],",
            "<html>]</html>",
        ] {
            let mut scanner = RowScanner::new(Protocol::QueryApi);
            scanner
                .feed(text.as_bytes(), &mut Vec::new())
                .expect("it is small");
            assert!(scanner.finish().is_err(), "{text}");
        }
    }

    #[test]
    fn the_older_interface_gets_its_labels_back() {
        let row = json!({
            "row": [{ "name": "Ann" }, 5, [{ "name": "Ann" }, { "since": 1 }, { "name": "Bob" }]],
            "meta": [
                { "id": 1, "type": "node", "deleted": false },
                null,
                [
                    { "id": 1, "elementId": "4:x:1", "type": "node" },
                    { "id": 1, "elementId": "5:x:1", "type": "relationship" },
                    { "id": 2, "elementId": "4:x:2", "type": "node" }
                ]
            ],
            "graph": {
                "nodes": [
                    { "id": "1", "labels": ["Person"], "properties": {} },
                    { "id": "2", "labels": ["Person", "Admin"], "properties": {} }
                ],
                "relationships": [
                    { "id": "1", "type": "KNOWS", "startNode": "1", "endNode": "2", "properties": {} }
                ]
            }
        });
        let cells = Protocol::Transactional.cells(row);
        assert_eq!(cells[0], node("1", json!({ "name": "Ann" })));
        assert_eq!(cells[1], json!(5));
        assert_eq!(
            cells[2],
            json!([
                { "elementId": "4:x:1", "labels": ["Person"], "properties": { "name": "Ann" } },
                { "elementId": "5:x:1", "startNodeElementId": "1", "endNodeElementId": "2",
                  "type": "KNOWS", "properties": { "since": 1 } },
                { "elementId": "4:x:2", "labels": ["Person", "Admin"], "properties": { "name": "Bob" } }
            ])
        );
    }

    fn received(fields: &[&str], rows: Vec<Vec<Value>>) -> FirstRows {
        FirstRows {
            fields: fields.iter().map(|field| (*field).to_string()).collect(),
            rows,
            limit: MAX_RESULT_ROWS,
        }
    }

    #[test]
    fn a_column_of_nodes_is_spread_over_their_properties() {
        let rows = vec![
            vec![node("a", json!({ "name": "Ann", "age": 42 }))],
            vec![node("b", json!({ "name": "Bob", "tags": ["x", "y"] }))],
        ];
        let result = grid_result(Protocol::QueryApi, received(&["n"], rows), None, 1);
        assert_eq!(result.columns, ["_id", "_labels", "name", "age", "tags"]);
        assert_eq!(
            cells(&result.rows[1]),
            ["b", "[\"Person\"]", "Bob", "NULL", "[\"x\",\"y\"]"]
        );
        let documents = result.raw_documents.expect("the nodes as they are");
        assert_eq!(documents.len(), 2);
        assert!(
            documents[0].contains("\n  \"properties\": {"),
            "{}",
            documents[0]
        );
    }

    #[test]
    fn a_node_beside_other_values_stays_one_cell() {
        let rows = vec![vec![
            node("a", json!({ "name": "Ann" })),
            json!(1.5),
            json!(null),
        ]];
        let result = grid_result(
            Protocol::QueryApi,
            received(&["n", "x", "y"], rows),
            None,
            1,
        );
        assert_eq!(result.columns, ["n", "x", "y"]);
        assert_eq!(
            cells(&result.rows[0]),
            [
                "{\"elementId\":\"a\",\"labels\":[\"Person\"],\"properties\":{\"name\":\"Ann\"}}",
                "1.5",
                "NULL"
            ]
        );
        assert!(result.raw_documents.is_none());
        assert_eq!(result.rows_affected, 1);
    }

    #[test]
    fn a_write_says_what_it_changed_in_both_spellings() {
        for (protocol, envelope) in [
            (
                Protocol::QueryApi,
                json!({ "data": { "fields": [], "values": [] },
                        "counters": { "containsUpdates": true, "nodesCreated": 2, "relationshipsCreated": 1,
                                      "propertiesSet": 5, "labelsAdded": 0 } }),
            ),
            (
                Protocol::Transactional,
                json!({ "results": [{ "columns": [], "data": [],
                        "stats": { "contains_updates": true, "nodes_created": 2, "relationships_created": 1,
                                   "properties_set": 5, "labels_added": 0 } }] }),
            ),
        ] {
            let result = grid_result(protocol, received(&[], Vec::new()), Some(&envelope), 1);
            assert_eq!(result.rows_affected, 3);
            assert_eq!(
                result.columns,
                ["nodes_created", "relationships_created", "properties_set"]
            );
            assert_eq!(cells(&result.rows[0]), ["2", "1", "5"]);
        }
        assert_eq!(affected(&[("properties_set".to_string(), 4)]), 4);
        assert_eq!(affected(&[("relationship_deleted".to_string(), 4)]), 4);
    }

    #[test]
    fn a_plan_of_either_interface_reads_as_indented_lines() {
        let query_api = json!({ "queryPlan": {
            "operatorType": "ProduceResults@neo4j",
            "arguments": { "Details": "n", "EstimatedRows": 0.5 },
            "children": [{ "operatorType": "NodeByLabelScan@neo4j",
                           "arguments": { "Details": "n:Person", "EstimatedRows": 10.0 }, "children": [] }]
        } });
        let transactional = json!({ "results": [{ "columns": ["n"], "data": [], "plan": { "root": {
            "operatorType": "ProduceResults@neo4j", "Details": "n", "EstimatedRows": 0.5,
            "children": [{ "operatorType": "NodeByLabelScan@neo4j", "Details": "n:Person",
                           "EstimatedRows": 10.0, "children": [] }]
        } } }] });
        for (protocol, envelope) in [
            (Protocol::QueryApi, query_api),
            (Protocol::Transactional, transactional),
        ] {
            let result = grid_result(protocol, received(&["n"], Vec::new()), Some(&envelope), 1);
            assert_eq!(result.columns, [PLAN_COLUMN]);
            let lines: Vec<&str> = result.rows.iter().map(|row| cells(row)[0]).collect();
            assert_eq!(
                lines,
                [
                    "ProduceResults · n · rows=0.5",
                    "  NodeByLabelScan · n:Person · rows=10.0"
                ]
            );
        }
        let mut lines = Vec::new();
        plan_lines(
            &json!({ "operatorType": "Filter", "records": 3, "dbHits": 7,
                     "arguments": { "EstimatedRows": 1.0 } }),
            0,
            &mut lines,
        );
        assert_eq!(lines, ["Filter · rows=3 · estimated=1.0 · db hits=7"]);
    }

    #[test]
    fn versions_and_links_are_read() {
        assert_eq!(parse_version("5.26.0"), Some((5, 26)));
        assert_eq!(parse_version("2026.03"), Some((2026, 3)));
        assert_eq!(parse_version("5.27-aura"), Some((5, 27)));
        assert_eq!(parse_version("unknown"), None);
        assert!(parse_version("2026.03") > Some(FIRST_WITH_QUERY_API));
        assert_eq!(
            transaction_id_of_commit_link("http://localhost:7474/db/neo4j/tx/50/commit").as_deref(),
            Some("50")
        );
        assert_eq!(transaction_id_of_commit_link("http://localhost/"), None);
    }

    #[test]
    fn reads_pass_the_read_only_check() {
        for query in [
            "MATCH (n:Person) WHERE n.age > 3 RETURN n LIMIT 10;",
            "match (n) return count(n)",
            "MATCH (n:Create)-[:SET]->(m) RETURN n.set, m.delete",
            "MATCH (n:`DELETE me`) RETURN 'CREATE (x)' AS text",
            "RETURN 'it\\'s; DROP' AS text",
            "// don't CREATE anything\nMATCH (n) RETURN n",
            "MATCH (n) /* SET n.x = 1 */ RETURN n",
            "CALL db.labels() YIELD label RETURN label",
            "CALL db.index.fulltext.queryNodes('names', 'ann') YIELD node RETURN node",
            "MATCH (n) CALL { WITH n MATCH (n)--(m) RETURN count(m) AS c } RETURN c",
            "MATCH (n) CALL (n) { MATCH (n)--(m) RETURN m } RETURN m",
            "SHOW TRANSACTIONS YIELD *",
            "SHOW INDEXES",
            "EXPLAIN MATCH (n) RETURN n",
            "UNWIND [1, 2] AS x RETURN x",
        ] {
            assert!(check_read_only(query).is_ok(), "{query}");
        }
    }

    #[test]
    fn writes_and_ways_around_the_check_are_refused() {
        for query in [
            "",
            ";",
            "CREATE (n)",
            "MATCH (n) SET n.x = 1",
            "MATCH (n) DETACH DELETE n",
            "MATCH (n) REMOVE n:Person",
            "MATCH (n) WITH n MERGE (m:Copy) RETURN m",
            "EXPLAIN CREATE (n)",
            "PROFILE MATCH (n) DELETE n",
            "LOAD CSV FROM 'file:///etc/passwd' AS line RETURN line",
            "MATCH (n) CALL { WITH n CREATE (m) } RETURN n",
            "MATCH (n) CALL { WITH n RETURN 1 AS x } IN TRANSACTIONS RETURN n",
            "CALL apoc.cypher.doIt('CREATE (n)', {})",
            "CALL dbms.killConnection('bolt-1')",
            "CALL `db`.labels()",
            "MATCH (n) RETURN n; MATCH (n) DELETE n",
            "TERMINATE TRANSACTIONS 'neo4j-transaction-1'",
            "SHOW TRANSACTIONS YIELD transactionId AS id TERMINATE TRANSACTIONS id YIELD message RETURN message",
            "RETURN '\\u0027 CREATE (n) //'",
            "MATCH (n) \\u0053ET n.x = 1",
            "MATCH (n) RETURN n // x\rDETACH DELETE n",
            "MATCH (n) RETURN 'open",
            "MATCH (n) RETURN 1. SET n.x = 1",
            "DROP DATABASE neo4j",
        ] {
            let error = check_read_only(query).expect_err(query);
            assert!(crate::read_only::is_refusal(&error), "{query}");
        }
    }

    #[test]
    fn only_the_transaction_of_the_tag_is_found() {
        let objects = [
            object(
                json!({ "transactionId": "neo4j-transaction-1", "currentQuery": "/* run-1 */ MATCH (n) RETURN n", "metaData": {} }),
            ),
            object(
                json!({ "transactionId": "neo4j-transaction-2", "currentQuery": null, "metaData": { "zed_run": "run-1" } }),
            ),
            object(
                json!({ "transactionId": "neo4j-transaction-3", "currentQuery": "/* run-11 */ RETURN 1", "metaData": { "zed_run": "run-11" } }),
            ),
        ];
        assert_eq!(
            transactions_with_tag(&objects, "run-1"),
            ["neo4j-transaction-1", "neo4j-transaction-2"]
        );
    }

    #[test]
    fn a_property_found_in_several_places_is_one_column() {
        let rows = [
            object(
                json!({ "nodeLabels": ["Person"], "propertyName": "name", "propertyTypes": ["String"], "mandatory": true }),
            ),
            object(
                json!({ "nodeLabels": ["Person", "Admin"], "propertyName": "name", "propertyTypes": ["String", "Long"], "mandatory": true }),
            ),
            object(
                json!({ "nodeLabels": ["Person"], "propertyName": "age", "propertyTypes": ["Long"], "mandatory": true }),
            ),
        ];
        let columns = property_columns(rows.iter());
        let summary: Vec<(&str, &str, bool)> = columns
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
            summary,
            [("age", "Long", true), ("name", "String | Long", false)]
        );
        let bare = [object(
            json!({ "nodeLabels": ["Empty"], "propertyName": null, "propertyTypes": null, "mandatory": false }),
        )];
        assert!(property_columns(bare.iter()).is_empty());
    }

    #[test]
    fn indexes_and_constraints_belong_to_their_label_or_type() {
        let index = object(
            json!({ "name": "emails", "type": "RANGE", "entityType": "NODE", "labelsOrTypes": ["Person"],
                                    "properties": ["email"], "owningConstraint": "one_email" }),
        );
        assert!(covers(&index, GraphName::Label("Person")));
        assert!(!covers(&index, GraphName::RelationshipType("Person")));
        assert!(!covers(&index, GraphName::Label("Pet")));
        let info = index_info(&index);
        assert!(info.unique);
        assert_eq!(info.columns, ["email"]);
        let old = object(json!({ "name": "emails", "uniqueness": "NONUNIQUE", "type": "BTREE" }));
        assert!(!index_info(&old).unique);

        let constraint = object(
            json!({ "name": "age_type", "type": "NODE_PROPERTY_TYPE", "properties": ["age"], "propertyType": "INTEGER" }),
        );
        assert_eq!(
            constraint_info(&constraint).expression,
            "NODE_PROPERTY_TYPE (age :: INTEGER)"
        );
    }

    #[test]
    fn a_cluster_lists_each_database_once() {
        let objects = [
            object(json!({ "name": "neo4j", "currentStatus": "offline", "home": false })),
            object(json!({ "name": "neo4j", "currentStatus": "online", "home": true })),
            object(json!({ "name": "system", "currentStatus": "online" })),
        ];
        let databases = FoundDatabase::from_objects(&objects);
        assert_eq!(databases.len(), 2);
        assert!(databases[0].is_home && databases[0].is_online);
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::document_rows::{CollectedRows, OTHER_FIELDS_COLUMN};
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve, wait_for};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn root(version: &str) -> Answer {
        Answer::json(200, json!({ "neo4j_version": version }))
    }

    fn result(fields: Value, values: Value) -> Answer {
        Answer::json(
            202,
            json!({ "data": { "fields": fields, "values": values } }),
        )
    }

    fn databases() -> Answer {
        result(
            json!(["name", "currentStatus", "home"]),
            json!([["people", "online", true], ["system", "online", false]]),
        )
    }

    fn failure(code: &str) -> Value {
        json!({ "errors": [{ "code": code, "message": "it failed" }] })
    }

    /// Answers a current server's first questions, and leaves the rest to `answer`.
    async fn current_server(
        version: &'static str,
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (Arc<Neo4jProvider>, Log) {
        let (config, log) = serve(DatabaseDriver::Neo4j, move |received| {
            match received.line.as_str() {
                "GET /" => Some(root(version)),
                "POST /db/system/query/v2" => Some(databases()),
                _ => answer(received),
            }
        })
        .await;
        let provider = Neo4jProvider::connect_with(&config, Duration::from_millis(30))
            .await
            .expect("it connects");
        (Arc::new(provider), log)
    }

    #[tokio::test]
    async fn a_read_asks_the_server_for_a_transaction_that_cannot_write() {
        let (provider, log) = current_server("2026.05.0", |received| {
            Some(match received.line.as_str() {
                "POST /db/people/query/v2" => result(json!(["x"]), json!([[1]])),
                other => Answer::text(404, other),
            })
        })
        .await;
        let names: Vec<String> = provider
            .list_databases()
            .await
            .expect("the list")
            .into_iter()
            .map(|database| database.name)
            .collect();
        assert_eq!(names, ["people"]);

        let answer = provider
            .execute_read_only("", "RETURN 1 AS x;")
            .await
            .expect("a read runs");
        assert_eq!(answer.rows, [[Some("1".to_string())]]);
        provider
            .execute_query("people", "CREATE (n) RETURN 1 AS x")
            .await
            .expect("a write runs");
        provider
            .execute_read_only("people", "CREATE (n)")
            .await
            .expect_err("a write is refused");

        let log = log.lock().expect("the log");
        let statements: Vec<Value> = log
            .iter()
            .filter(|received| received.line == "POST /db/people/query/v2")
            .map(Received::json)
            .collect();
        assert_eq!(statements.len(), 2, "the refused one was never sent");
        assert_eq!(statements[0]["accessMode"], "Read");
        assert_eq!(statements[1]["accessMode"], Value::Null);
        let tag = statements[0]["txMetadata"][TAG_METADATA]
            .as_str()
            .expect("the statement is marked");
        assert_eq!(
            statements[0]["statement"],
            format!("/* {tag} */ RETURN 1 AS x")
        );
    }

    #[tokio::test]
    async fn a_server_that_takes_no_metadata_is_sent_none() {
        let (provider, log) =
            current_server("5.26.1", |_| Some(result(json!([]), json!([])))).await;
        provider
            .execute_query("", "MATCH (n) RETURN n")
            .await
            .expect("it runs");
        let log = log.lock().expect("the log");
        let sent = log.last().expect("a request").json();
        assert!(sent.get("txMetadata").is_none(), "{sent}");
        assert!(
            sent["statement"]
                .as_str()
                .is_some_and(|text| text.starts_with("/* zed-run-"))
        );
    }

    #[tokio::test]
    async fn an_older_server_is_spoken_to_through_its_transactional_interface() {
        let (config, log) = serve(DatabaseDriver::Neo4j, |received| {
            Some(match received.line.as_str() {
                "GET /" => root("4.4.30"),
                "POST /db/system/tx/commit" => Answer::json(
                    200,
                    json!({ "results": [{ "columns": ["name", "currentStatus", "default"],
                        "data": [{ "row": ["graph.db", "online", true], "meta": [null, null, null] }] }], "errors": [] }),
                ),
                "POST /db/graph.db/tx/commit" => Answer::json(
                    200,
                    json!({ "results": [{ "columns": ["n"], "data": [{
                        "row": [{ "name": "Ann" }],
                        "meta": [{ "id": 7, "type": "node" }],
                        "graph": { "nodes": [{ "id": "7", "labels": ["Person"], "properties": {} }], "relationships": [] }
                    }] }], "errors": [] }),
                ),
                other => Answer::text(404, other),
            })
        })
        .await;
        let provider = Neo4jProvider::connect(&config).await.expect("it connects");
        let answer = provider
            .execute_query("", "MATCH (n) RETURN n")
            .await
            .expect("it runs");
        assert_eq!(answer.columns, [ID_COLUMN, LABELS_COLUMN, "name"]);
        let log = log.lock().expect("the log");
        let sent = log.last().expect("a request");
        assert_eq!(sent.header("access-mode"), Some("READ"));
        assert_eq!(
            sent.json()["statements"][0]["resultDataContents"],
            json!(["row", "graph"])
        );
    }

    #[tokio::test]
    async fn the_older_interface_is_used_where_the_newer_is_switched_off() {
        let (config, log) = serve(DatabaseDriver::Neo4j, |received| {
            Some(match received.line.as_str() {
                "GET /" => root("5.26.0"),
                "POST /db/system/tx/commit" => {
                    Answer::json(200, json!({ "results": [], "errors": [] }))
                }
                _ => Answer::text(404, "<html>Not found</html>"),
            })
        })
        .await;
        let provider = Neo4jProvider::connect(&config).await.expect("it connects");
        assert_eq!(provider.connection.protocol, Protocol::Transactional);
        assert_eq!(provider.connection.default_database, FALLBACK_DATABASE);
        assert_eq!(
            lines(&log),
            [
                "GET /",
                "POST /db/system/query/v2",
                "POST /db/system/tx/commit"
            ]
        );
    }

    #[tokio::test]
    async fn a_wrong_password_is_told_as_the_server_says_it() {
        let (config, _) = serve(DatabaseDriver::Neo4j, |received| {
            Some(match received.line.as_str() {
                "GET /" => root("5.26.0"),
                _ => Answer::json(401, failure("Neo.ClientError.Security.Unauthorized")),
            })
        })
        .await;
        let error = Neo4jProvider::connect(&config)
            .await
            .err()
            .expect("it does not connect");
        assert!(format!("{error:#}").contains("Unauthorized"), "{error:#}");
    }

    #[tokio::test]
    async fn the_grid_is_cut_and_an_export_is_not() {
        let (provider, _) = current_server("5.26.1", |_| {
            let values: Vec<Value> = (0..1203)
                .map(|number| {
                    let mut properties = json!({ "n": number });
                    if number > 1100 {
                        properties["late"] = json!(true);
                    }
                    json!([{ "elementId": number.to_string(), "labels": ["N"], "properties": properties }])
                })
                .collect();
            Some(result(json!(["n"]), Value::Array(values)))
        })
        .await;
        let grid = provider
            .execute_query("", "MATCH (n) RETURN n")
            .await
            .expect("it runs");
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);

        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "MATCH (n) RETURN n", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 1203);
        assert_eq!(sink.rows.len(), 1203);
        assert_eq!(
            sink.columns,
            [ID_COLUMN, LABELS_COLUMN, "n", OTHER_FIELDS_COLUMN]
        );
        assert_eq!(sink.rows[1202][3].as_deref(), Some("{\"late\":true}"));
    }

    #[tokio::test]
    async fn a_transaction_keeps_its_statements_together_until_it_is_committed() {
        let in_transaction =
            json!({ "data": { "fields": ["x"], "values": [[1]] }, "transaction": { "id": "lyU" } });
        let (provider, log) = current_server("5.26.1", move |received| {
            Some(match received.line.as_str() {
                "POST /db/people/query/v2/tx" => {
                    Answer::json(202, json!({ "transaction": { "id": "lyU" } }))
                        .with_header("neo4j-cluster-affinity", "member-1")
                }
                "POST /db/people/query/v2/tx/lyU" => Answer::json(202, in_transaction.clone()),
                "POST /db/people/query/v2/tx/lyU/commit" => {
                    Answer::json(202, json!({ "bookmarks": [] }))
                }
                other => Answer::text(500, other),
            })
        })
        .await;
        assert!(provider.holds_transactions());
        provider
            .begin_transaction("people", None)
            .await
            .expect("it opens");
        assert!(provider.transaction_open_since().is_some());
        assert!(provider.begin_transaction("people", None).await.is_err());
        provider
            .execute_query("people", "CREATE (n) RETURN 1 AS x")
            .await
            .expect("it runs inside");
        provider
            .execute_query("other", "RETURN 1")
            .await
            .expect_err("a transaction has one database");
        // The server is told now and then that somebody is still there.
        wait_for(&log, |received| received.body.contains("\"RETURN 1\"")).await;
        provider.commit_transaction().await.expect("it commits");
        assert!(provider.transaction_open_since().is_none());
        provider
            .rollback_transaction()
            .await
            .expect("nothing is open, which is fine");

        let log = log.lock().expect("the log");
        assert!(
            log.iter()
                .filter(|received| received.line.contains("/tx/lyU"))
                .all(|received| received.header("neo4j-cluster-affinity") == Some("member-1"))
        );
        assert_eq!(
            log.last().map(|received| received.line.as_str()),
            Some("POST /db/people/query/v2/tx/lyU/commit")
        );
    }

    #[tokio::test]
    async fn a_failed_statement_ends_the_transaction_and_says_so() {
        let (provider, _) = current_server("5.26.1", |received| {
            Some(match received.line.as_str() {
                "POST /db/people/query/v2/tx" => {
                    Answer::json(202, json!({ "transaction": { "id": "a" } }))
                }
                _ => Answer::json(400, failure("Neo.ClientError.Statement.SyntaxError")),
            })
        })
        .await;
        provider
            .begin_transaction("", None)
            .await
            .expect("it opens");
        let error = provider
            .execute_query("", "RETURN nonsense(")
            .await
            .expect_err("it fails");
        assert!(format!("{error:#}").contains("rolled back"), "{error:#}");
        assert!(provider.transaction_open_since().is_none());
    }

    #[tokio::test]
    async fn a_running_query_is_ended_by_its_transaction() {
        let terminated = Arc::new(AtomicBool::new(false));
        let running = Arc::new(std::sync::Mutex::new(String::new()));
        let (provider, log) = current_server("5.26.1", {
            let terminated = terminated.clone();
            move |received| {
                let statement = received.json()["statement"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if statement.starts_with("SHOW TRANSACTIONS") {
                    let query = running.lock().expect("the query").clone();
                    Some(result(
                        json!(["transactionId", "currentQuery", "metaData"]),
                        json!([
                            ["people-transaction-1", "MATCH (other) RETURN other", {}],
                            ["people-transaction-2", query, {}]
                        ]),
                    ))
                } else if statement.starts_with("TERMINATE") {
                    terminated.store(true, Ordering::SeqCst);
                    Some(result(
                        json!(["message"]),
                        json!([["Transaction terminated."]]),
                    ))
                } else {
                    *running.lock().expect("the query") = statement;
                    terminated.load(Ordering::SeqCst).then(|| {
                        Answer::json(
                            400,
                            failure("Neo.ClientError.Transaction.TransactionTerminated"),
                        )
                    })
                }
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
            async move { provider.execute_query("", "MATCH (n) RETURN n").await }
        });
        wait_for(&log, |received| received.body.contains("MATCH (n)")).await;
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
            .expect_err("a terminated query is an error");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        let log = log.lock().expect("the log");
        assert!(log.iter().any(|received| received.json()["statement"]
            == "TERMINATE TRANSACTIONS 'people-transaction-2'"));
    }
}

/// Integration tests against a real server.
///
/// Set NEO4J_TEST_URL, for example `http://neo4j:password@localhost:7474`, then
/// use `cargo test -p db_client -- --include-ignored` to execute. The tests write
/// to the home database, under labels of their own that they remove.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::connection::SslMode;
    use crate::document_rows::CollectedRows;
    use crate::http_api::percent_decode;
    use uuid::Uuid;

    const NODES: usize = 1200;

    async fn provider_from_env() -> Arc<Neo4jProvider> {
        let url = std::env::var("NEO4J_TEST_URL")
            .unwrap_or_else(|_| panic!("NEO4J_TEST_URL env var required for integration tests"));
        let url = Url::parse(&url).expect("the variable is a URL");
        let config = ConnectionConfig {
            driver: DatabaseDriver::Neo4j,
            host: url.host_str().unwrap_or("localhost").to_string(),
            port: url.port().unwrap_or(7474),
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
            Neo4jProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    async fn count(provider: &Neo4jProvider, label: &str) -> Result<Option<String>> {
        let result = provider
            .execute_read_only("", &format!("MATCH (n:{label}) RETURN count(n) AS c"))
            .await?;
        Ok(result.rows[0][0].clone())
    }

    /// Runs `body` on a graph of its own and removes it afterward. The body
    /// returns its findings as an error, so the graph goes either way.
    async fn with_scratch_graph<F, Fut>(body: F)
    where
        F: FnOnce(Arc<Neo4jProvider>, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let provider = provider_from_env().await;
        let label = format!("Zdbt{}", Uuid::new_v4().simple());
        let outcome = async {
            provider
                .execute_query("", &format!("CREATE CONSTRAINT {label}_n FOR (n:{label}) REQUIRE n.n IS UNIQUE"))
                .await?;
            let made = provider
                .execute_query(
                    "",
                    &format!(
                        "UNWIND range(1, {NODES}) AS n CREATE (:{label} {{n: n, name: 'node ' + n}})"
                    ),
                )
                .await?;
            anyhow::ensure!(made.rows_affected == NODES as u64, "{made:?}");
            provider
                .execute_query(
                    "",
                    &format!(
                        "MATCH (a:{label} {{n: 1}}), (b:{label} {{n: 2}}) CREATE (a)-[:{label}_TO {{since: date('2026-01-02')}}]->(b)"
                    ),
                )
                .await?;
            body(provider.clone(), label.clone()).await
        }
        .await;
        provider
            .rollback_transaction()
            .await
            .expect("Failed to close the transaction");
        provider
            .truncate_table("", &format!("(:{label})"))
            .await
            .expect("Failed to remove the scratch nodes");
        provider
            .execute_query("", &format!("DROP CONSTRAINT {label}_n IF EXISTS"))
            .await
            .expect("Failed to remove the scratch constraint");
        outcome.expect("Test assertions failed");
    }

    #[tokio::test]
    #[ignore = "requires a Neo4j server (set NEO4J_TEST_URL)"]
    async fn neo4j_lists_and_describes_labels_and_types() {
        with_scratch_graph(|provider, label| async move {
            provider.ping().await?;
            anyhow::ensure!(!provider.list_databases().await?.is_empty());
            let (nodes, relationships) = (format!("(:{label})"), format!("[:{label}_TO]"));
            let tables: Vec<String> = provider
                .list_tables("")
                .await?
                .into_iter()
                .map(|table| table.name)
                .collect();
            anyhow::ensure!(
                tables.contains(&nodes) && tables.contains(&relationships),
                "{tables:?}"
            );
            let names = |columns: &[ColumnInfo]| -> Vec<String> {
                columns.iter().map(|column| column.name.clone()).collect()
            };
            anyhow::ensure!(names(&provider.describe_table("", &nodes).await?) == ["n", "name"]);
            let of_type = provider.describe_table("", &relationships).await?;
            anyhow::ensure!(
                names(&of_type) == ["since"] && of_type[0].data_type.contains("Date"),
                "{of_type:?}"
            );
            let all = provider
                .describe_database("", &[nodes.clone(), relationships.clone()])
                .await?;
            anyhow::ensure!(
                all.len() == 2 && names(&all[&nodes]) == ["n", "name"],
                "{all:?}"
            );
            let indexes = provider.list_indexes("", &nodes).await?;
            anyhow::ensure!(
                indexes
                    .iter()
                    .any(|index| index.unique && index.columns == ["n"]),
                "{indexes:?}"
            );
            let constraints = provider.list_check_constraints("", &nodes).await?;
            anyhow::ensure!(constraints.len() == 1, "{constraints:?}");
            let ddl = provider.get_table_ddl("", &nodes).await?;
            anyhow::ensure!(ddl.contains("CREATE CONSTRAINT"), "{ddl}");
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Neo4j server (set NEO4J_TEST_URL)"]
    async fn neo4j_runs_and_streams_queries() {
        with_scratch_graph(|provider, label| async move {
            let grid = provider
                .execute_query("", &format!("MATCH (n:{label}) RETURN n ORDER BY n.n"))
                .await?;
            anyhow::ensure!(grid.rows.len() == MAX_RESULT_ROWS);
            // The server names the properties of a node in no promised order.
            let mut columns = grid.columns.clone();
            columns.sort();
            anyhow::ensure!(
                columns == [ID_COLUMN, LABELS_COLUMN, "n", "name"],
                "{columns:?}"
            );
            let path = provider
                .execute_query(
                    "",
                    &format!("MATCH p = (:{label})-[:{label}_TO]->() RETURN p, 1.5 AS x"),
                )
                .await?;
            let shown = path.rows[0][0].clone().unwrap_or_default();
            anyhow::ensure!(
                shown.contains("startNodeElementId") && shown.contains("2026-01-02"),
                "{shown}"
            );
            let mut sink = CollectedRows::default();
            let count = provider
                .execute_query_streaming(
                    "",
                    &format!("MATCH (n:{label}) RETURN n.n AS n"),
                    &mut sink,
                )
                .await?;
            anyhow::ensure!(count == NODES as u64 && sink.rows.len() == NODES);
            let plan = provider
                .execute_query("", &format!("EXPLAIN MATCH (n:{label}) RETURN n"))
                .await?;
            anyhow::ensure!(plan.columns == [PLAN_COLUMN], "{plan:?}");
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Neo4j server (set NEO4J_TEST_URL)"]
    async fn neo4j_itself_refuses_a_write_in_a_read_transaction() {
        with_scratch_graph(|provider, label| async move {
            let outcome = provider
                .connection
                .objects(Call::read(
                    &provider.connection.default_database,
                    &format!("CREATE (n:{label}) RETURN n"),
                ))
                .await;
            anyhow::ensure!(
                outcome
                    .as_ref()
                    .is_err_and(|error| error.is::<ServerError>()),
                "{outcome:?}"
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Neo4j server (set NEO4J_TEST_URL)"]
    async fn neo4j_rolls_a_transaction_back() {
        with_scratch_graph(|provider, label| async move {
            provider.begin_transaction("", None).await?;
            provider
                .execute_query("", &format!("CREATE (:{label} {{n: 0}})"))
                .await?;
            anyhow::ensure!(
                count(&provider, &label).await? == Some(NODES.to_string()),
                "it is not seen outside"
            );
            provider.rollback_transaction().await?;
            anyhow::ensure!(count(&provider, &label).await? == Some(NODES.to_string()));
            provider.begin_transaction("", None).await?;
            provider
                .execute_query("", &format!("CREATE (:{label} {{n: 0}})"))
                .await?;
            provider.commit_transaction().await?;
            anyhow::ensure!(count(&provider, &label).await? == Some((NODES + 1).to_string()));
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a Neo4j server (set NEO4J_TEST_URL)"]
    async fn neo4j_running_query_is_stopped_from_outside() {
        let provider = provider_from_env().await;
        let running = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query(
                        "",
                        "UNWIND range(1, 100000) AS a UNWIND range(1, 100000) AS b RETURN sum(a * b % 7) AS s",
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
            .expect_err("a terminated query is an error");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
    }
}
