use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode, Url};
use serde_json::{Map, Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::document_rows::{
    CollectedRows, Fields, OTHER_FIELDS_COLUMN, TableBuilder, cell_text, row_in_known_columns,
};
use crate::http_api::{base_url, build_client, or_cancelled, percent_decode, percent_encode};
use crate::interrupt::{
    BETWEEN_LOOKS, CONTROL_TIMEOUT, HOW_LONG_TO_LOOK_FOR_THE_STATEMENT, Interrupt, Interrupted,
    RunningGuard, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, NotARead};
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};
use crate::whole_table::Operation;

/// The most of one reply that is read into memory.
const MAX_REPLY_BYTES: usize = 256 * 1024 * 1024;

/// Documents or rows asked for at a time when a result is streamed.
const STREAM_PAGE_ROWS: u64 = 1000;
const MIN_STREAM_PAGE_ROWS: u64 = 10;
/// What a page of documents should weigh; wide documents get smaller pages.
const STREAM_PAGE_BYTES: u64 = 16 * 1024 * 1024;
/// How long the server keeps a point in time or a scroll between two pages. An
/// export that is dropped half-way leaves it to expire on its own.
const PAGING_KEEP_ALIVE: &str = "5m";

/// Both servers refuse a request line longer than 4096 bytes by default.
const MAX_NAMES_IN_PATH_BYTES: usize = 3000;

const OPAQUE_ID_HEADER: &str = "X-Opaque-Id";
const JSON_CONTENT: &str = "application/json";
const NDJSON_CONTENT: &str = "application/x-ndjson";

const REQUEST_COLUMN: &str = "_request";
const RESPONSE_COLUMN: &str = "_response";
const PART_COLUMN: &str = "_part";
const WHOLE_REPLY_COLUMN: &str = "response";

const METHODS: &[Method] = &[
    Method::GET,
    Method::POST,
    Method::PUT,
    Method::DELETE,
    Method::HEAD,
    Method::PATCH,
];

const ACCEPTED_QUERIES: &str = "write `GET /index/_search` with an optional JSON body, SQL (SELECT, SHOW, DESCRIBE), ES|QL (`FROM index | ...`, Elasticsearch) or PPL (`source = index | ...`, OpenSearch)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Product {
    Elasticsearch,
    OpenSearch,
}

impl std::fmt::Display for Product {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Product::Elasticsearch => "Elasticsearch",
            Product::OpenSearch => "OpenSearch",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServerInfo {
    product: Product,
    version: (u64, u64),
    cluster_name: String,
}

impl ServerInfo {
    fn from_root_reply(reply: &Value) -> Result<Self> {
        let version = reply
            .get("version")
            .filter(|version| version.is_object())
            .context("The server does not answer like Elasticsearch or OpenSearch")?;
        let is_open_search = version
            .get("distribution")
            .and_then(Value::as_str)
            .is_some_and(|distribution| distribution.eq_ignore_ascii_case("opensearch"))
            || reply
                .get("tagline")
                .and_then(Value::as_str)
                .is_some_and(|tagline| tagline.contains("OpenSearch"));
        let mut numbers = version
            .get("number")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0));
        Ok(Self {
            product: if is_open_search {
                Product::OpenSearch
            } else {
                Product::Elasticsearch
            },
            version: (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0)),
            cluster_name: reply
                .get("cluster_name")
                .and_then(Value::as_str)
                .unwrap_or("cluster")
                .to_string(),
        })
    }

    /// Paging with `search_after` loses documents that tie on the sort unless
    /// something unique breaks the tie. `_shard_doc` does, and OpenSearch has it
    /// since 3.3; before that a scroll is the safe way to read everything.
    fn pages_with_a_point_in_time(&self) -> bool {
        match self.product {
            Product::Elasticsearch => true,
            Product::OpenSearch => self.version >= (3, 3),
        }
    }
}

enum Credentials {
    Anonymous,
    Basic { username: String, password: String },
    ApiKey(HeaderValue),
}

impl Credentials {
    fn from_config(config: &ConnectionConfig) -> Result<Self> {
        if !config.username.is_empty() {
            return Ok(Self::Basic {
                username: config.username.clone(),
                password: config.password.clone(),
            });
        }
        let key = config.password.trim();
        if key.is_empty() {
            return Ok(Self::Anonymous);
        }
        let mut value = HeaderValue::from_str(&format!("ApiKey {key}"))
            .context("The API key has characters that cannot be sent in a header")?;
        value.set_sensitive(true);
        Ok(Self::ApiKey(value))
    }
}

pub struct ElasticsearchProvider {
    client: reqwest::Client,
    base_url: String,
    credentials: Credentials,
    server: ServerInfo,
    /// What the console is running, so that it can be stopped from outside the
    /// call that runs it.
    statements: StatementTracker,
}

struct Outgoing<'a> {
    method: Method,
    path: String,
    body: Option<(&'static str, String)>,
    tag: Option<&'a str>,
    accept_json: bool,
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    fn failure(&self) -> Option<String> {
        if self.status.is_success() {
            return None;
        }
        let described = serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|reply| reply.get("error").map(describe_error));
        Some(described.unwrap_or_else(|| {
            let text: String = self.body.trim().chars().take(500).collect();
            if text.is_empty() {
                "the server gave no reason".to_string()
            } else {
                text
            }
        }))
    }

    fn into_json(self, label: &str) -> Result<Value> {
        if let Some(problem) = self.failure() {
            anyhow::bail!("{label} failed ({}): {problem}", self.status);
        }
        serde_json::from_str(&self.body).with_context(|| format!("{label}: the reply is not JSON"))
    }
}

impl ElasticsearchProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut provider = Self {
            client: build_client(config)?,
            base_url: base_url(config),
            credentials: Credentials::from_config(config)?,
            server: ServerInfo {
                product: if config.driver == DatabaseDriver::OpenSearch {
                    Product::OpenSearch
                } else {
                    Product::Elasticsearch
                },
                version: (0, 0),
                cluster_name: config.host.clone(),
            },
            statements: StatementTracker::new(),
        };
        let reply = provider
            .call(Method::GET, "/", None, None)
            .await
            .with_context(|| format!("Failed to connect to {}", config.driver))?;
        // A user may be allowed to search and still not to look at the root, so
        // the kind of server then comes from the connection's settings.
        if reply.status != StatusCode::FORBIDDEN {
            let label = format!("Connecting to {}", config.driver);
            provider.server = ServerInfo::from_root_reply(&reply.into_json(&label)?)?;
        }
        Ok(provider)
    }

    fn url(&self, path: &str) -> Result<Url> {
        Url::parse(&format!("{}{path}", self.base_url))
            .with_context(|| format!("`{path}` is not a valid path"))
    }

    async fn send(&self, outgoing: Outgoing<'_>) -> Result<Reply> {
        let mut request = self
            .client
            .request(outgoing.method, self.url(&outgoing.path)?);
        request = match &self.credentials {
            Credentials::Anonymous => request,
            Credentials::Basic { username, password } => {
                request.basic_auth(username, Some(password))
            }
            Credentials::ApiKey(value) => request.header(AUTHORIZATION, value.clone()),
        };
        if let Some(tag) = outgoing.tag {
            request = request.header(OPAQUE_ID_HEADER, tag);
        }
        if outgoing.accept_json {
            request = request.header(ACCEPT, JSON_CONTENT);
        }
        if let Some((content_type, body)) = outgoing.body {
            request = request.header(CONTENT_TYPE, content_type).body(body);
        }

        let mut response = request
            .send()
            .await
            .with_context(|| format!("HTTP request to {} failed", self.server.product))?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("Failed to read the reply of {}", self.server.product))?
        {
            if bytes.len() + chunk.len() > MAX_REPLY_BYTES {
                anyhow::bail!(
                    "The reply is larger than {} MB; ask for fewer documents with `size` or fewer fields with `_source`",
                    MAX_REPLY_BYTES / (1024 * 1024)
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        tag: Option<&str>,
    ) -> Result<Reply> {
        self.send(Outgoing {
            method,
            path: path.to_string(),
            body: body.map(|body| (JSON_CONTENT, body.to_string())),
            tag,
            accept_json: true,
        })
        .await
    }

    async fn call_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        tag: Option<&str>,
    ) -> Result<Value> {
        let shown_path = path.split('?').next().unwrap_or(path);
        let label = format!("{method} {shown_path}");
        self.call(method, path, body, tag).await?.into_json(&label)
    }

    /// Sends one request written in the console and lays its reply out as a table.
    async fn run_request(
        &self,
        request: &ConsoleRequest,
        limit: usize,
        running: &RunningGuard<'_>,
    ) -> Result<ReplyTable> {
        let reply = self
            .send(Outgoing {
                method: request.method.clone(),
                path: request.target(),
                body: request.payload()?,
                tag: Some(running.tag()),
                accept_json: request.wants_a_cat_table(),
            })
            .await?;

        if request.method == Method::HEAD {
            return Ok(ReplyTable {
                columns: vec!["status".to_string(), "exists".to_string()],
                rows: vec![vec![
                    Some(reply.status.as_u16().to_string()),
                    Some(reply.status.is_success().to_string()),
                ]],
                ..ReplyTable::default()
            });
        }

        let json = serde_json::from_str::<Value>(&reply.body).ok();
        // A document that is not there is a 404 too, and its reply is an answer.
        let is_an_answer = reply.status == StatusCode::NOT_FOUND
            && json
                .as_ref()
                .is_some_and(|value| value.is_object() && value.get("error").is_none());
        if !is_an_answer && let Some(problem) = reply.failure() {
            anyhow::bail!("{} failed ({}): {problem}", request.label(), reply.status);
        }
        let Some(json) = json else {
            return Ok(text_table(&reply.body, request.asks_for_a_header(), limit));
        };
        if json.get("canceled").is_some() {
            return Err(StatementCancelled.into());
        }
        if let Some(problem) = incomplete_search(&json) {
            if running.was_cancelled() {
                return Err(StatementCancelled.into());
            }
            log::warn!("{}: {problem}", request.label());
        }
        Ok(reply_table(json, request.asks_for_columns(), limit))
    }

    async fn run_requests(
        &self,
        requests: &[ConsoleRequest],
        limit: usize,
        running: &RunningGuard<'_>,
    ) -> Result<ReplyTable> {
        let mut tables = Vec::new();
        for (position, request) in requests.iter().enumerate() {
            if running.was_cancelled() {
                return Err(StatementCancelled.into());
            }
            let table = self
                .run_request(request, limit, running)
                .await
                .with_context(|| match (position, requests.len()) {
                    (_, 1) => "Query execution failed".to_string(),
                    (0, total) => format!("Request 1 of {total} failed, the rest were not sent"),
                    (_, total) => format!(
                        "Request {} of {total} failed; the ones before it were carried out",
                        position + 1
                    ),
                })?;
            tables.push((format!("{}: {}", position + 1, request.label()), table));
        }
        if tables.len() == 1
            && let Some((_, table)) = tables.pop()
        {
            return Ok(table);
        }
        Ok(combine_tables(REQUEST_COLUMN, tables, limit))
    }

    async fn run_piped_query(
        &self,
        query: &QueryText,
        limit: usize,
        tag: &str,
    ) -> Result<ReplyTable> {
        let (path, text) = match (query, self.server.product) {
            (QueryText::Esql(text), Product::Elasticsearch) => ("/_query?format=json", text),
            (QueryText::Ppl(text), Product::OpenSearch) => ("/_plugins/_ppl", text),
            (QueryText::Esql(_), Product::OpenSearch) => anyhow::bail!(
                "ES|QL is a language of Elasticsearch; on OpenSearch write PPL, for example `source = index | head 10`"
            ),
            _ => anyhow::bail!(
                "PPL is a language of OpenSearch; on Elasticsearch write ES|QL, for example `FROM index | LIMIT 10`"
            ),
        };
        let reply = self
            .call(
                Method::POST,
                path,
                Some(&json!({ "query": text })),
                Some(tag),
            )
            .await?
            .into_json("The query")?;
        if reply.get("is_partial").and_then(Value::as_bool) == Some(true) {
            log::warn!("the ES|QL result is partial: some shards did not answer");
        }
        Ok(reply_table(reply, false, limit))
    }

    async fn run_text(
        &self,
        query: &QueryText,
        limit: usize,
        running: &RunningGuard<'_>,
    ) -> Result<ReplyTable> {
        match query {
            QueryText::Requests(requests) => self.run_requests(requests, limit, running).await,
            QueryText::Sql(sql) => {
                let mut collected = CollectedRows::default();
                self.stream_sql(sql, Some(limit as u64), running, &mut collected)
                    .await?;
                Ok(ReplyTable {
                    columns: collected.columns,
                    rows: collected.rows,
                    ..ReplyTable::default()
                })
            }
            QueryText::Esql(_) | QueryText::Ppl(_) => {
                self.run_piped_query(query, limit, running.tag()).await
            }
        }
    }

    async fn run_for_the_grid(&self, query: &QueryText) -> Result<QueryResult> {
        let start = Instant::now();
        let running = self.statements.start(self.statements.arrive())?;
        let outcome = self.run_text(query, MAX_RESULT_ROWS, &running).await;
        let table = or_cancelled(outcome, &running)?;
        let rows_affected = table.rows_affected.unwrap_or(table.rows.len() as u64);
        Ok(QueryResult {
            columns: table.columns,
            rows: table.rows,
            rows_affected,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: table.raw_documents,
        })
    }

    fn sql_path(&self) -> &'static str {
        match self.server.product {
            Product::Elasticsearch => "/_sql?format=json",
            Product::OpenSearch => "/_plugins/_sql",
        }
    }

    async fn stream_text(&self, query: &QueryText, sink: &mut dyn RowSink) -> Result<u64> {
        let running = self.statements.start(self.statements.arrive())?;
        if let QueryText::Sql(sql) = query {
            return or_cancelled(self.stream_sql(sql, None, &running, sink).await, &running);
        }
        if let QueryText::Requests(requests) = query
            && let [request] = requests.as_slice()
            && let Some(search) = PagedSearch::from_request(request, &self.url(&request.target())?)
        {
            return or_cancelled(self.stream_search(&search, &running, sink).await, &running);
        }
        let outcome = self.run_text(query, usize::MAX, &running).await;
        let table = or_cancelled(outcome, &running)?;
        sink.write_columns(&table.columns)?;
        for row in &table.rows {
            sink.write_row(row)?;
        }
        Ok(table.rows.len() as u64)
    }

    async fn stream_sql(
        &self,
        sql: &str,
        limit: Option<u64>,
        running: &RunningGuard<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut cursor = None;
        let outcome = self
            .stream_sql_pages(sql, limit, running, sink, &mut cursor)
            .await;
        if let Some(cursor) = cursor {
            let path = match self.server.product {
                Product::Elasticsearch => "/_sql/close",
                Product::OpenSearch => "/_plugins/_sql/close",
            };
            if let Err(error) = self
                .call_json(Method::POST, path, Some(&json!({ "cursor": cursor })), None)
                .await
            {
                log::warn!("could not close an SQL cursor, it will expire: {error:#}");
            }
        }
        outcome
    }

    /// Leaves in `cursor` whatever is still open on the server when it returns.
    async fn stream_sql_pages(
        &self,
        sql: &str,
        limit: Option<u64>,
        running: &RunningGuard<'_>,
        sink: &mut dyn RowSink,
        cursor: &mut Option<String>,
    ) -> Result<u64> {
        let path = self.sql_path();
        let tag = Some(running.tag());
        let fetch_size = limit.map_or(STREAM_PAGE_ROWS, |limit| limit.min(STREAM_PAGE_ROWS));
        let pageable = matches!(
            leading_words(sql).first().map(String::as_str),
            Some("SELECT" | "WITH")
        );

        let whole = json!({ "query": sql });
        let paged = json!({ "query": sql, "fetch_size": fetch_size });
        let first = if pageable { &paged } else { &whole };
        let mut reply = self.call(Method::POST, path, Some(first), tag).await?;
        // OpenSearch pages only the simpler queries, and which ones differs
        // between its versions, so a refused page is asked for as a whole.
        if !reply.status.is_success()
            && pageable
            && self.server.product == Product::OpenSearch
            && !running.was_cancelled()
        {
            reply = self.call(Method::POST, path, Some(&whole), tag).await?;
        }
        let mut page = SqlPage::from_reply(reply.into_json("The SQL query")?, false)
            .context("The reply to the SQL query has no rows in it")?;
        sink.write_columns(&page.columns)?;

        let mut written = 0u64;
        loop {
            *cursor = page.cursor.take();
            for row in &page.rows {
                if limit.is_some_and(|limit| written >= limit) {
                    break;
                }
                sink.write_row(row)?;
                written += 1;
            }
            if limit.is_some_and(|limit| written >= limit) {
                return Ok(written);
            }
            let Some(next) = cursor.as_deref() else {
                return Ok(written);
            };
            if running.was_cancelled() {
                return Err(StatementCancelled.into());
            }
            let reply = self
                .call_json(Method::POST, path, Some(&json!({ "cursor": next })), tag)
                .await?;
            page = SqlPage::from_reply(reply, false)
                .context("The next page of the SQL result has no rows in it")?;
        }
    }

    async fn stream_search(
        &self,
        search: &PagedSearch,
        running: &RunningGuard<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut pager = self.open_pager(search, running.tag()).await?;
        let outcome = self.stream_hits(search, &mut pager, running, sink).await;
        self.close_pager(pager).await;
        outcome
    }

    async fn open_pager(&self, search: &PagedSearch, tag: &str) -> Result<Pager> {
        // A search in a point in time takes no index, routing or preference, so
        // one that sets parameters of its own is read with a scroll.
        if !search.parameters.is_empty() || !self.server.pages_with_a_point_in_time() {
            return Ok(Pager::Scroll { id: None });
        }
        let index = search.index.as_deref().unwrap_or("*");
        let (path, field) = match self.server.product {
            Product::Elasticsearch => (
                format!("/{index}/_pit?keep_alive={PAGING_KEEP_ALIVE}"),
                "id",
            ),
            Product::OpenSearch => (
                format!(
                    "/{index}/_search/point_in_time?keep_alive={PAGING_KEEP_ALIVE}&allow_partial_pit_creation=false"
                ),
                "pit_id",
            ),
        };
        let reply = self.call(Method::POST, &path, None, Some(tag)).await?;
        if reply.status.is_success()
            && let Some(id) = serde_json::from_str::<Value>(&reply.body)
                .ok()
                .as_ref()
                .and_then(|reply| reply.get(field))
                .and_then(Value::as_str)
        {
            return Ok(Pager::PointInTime { id: id.to_string() });
        }
        log::info!(
            "no point in time ({}), reading with a scroll instead",
            reply.status
        );
        Ok(Pager::Scroll { id: None })
    }

    async fn close_pager(&self, pager: Pager) {
        let (path, body) = match (pager, self.server.product) {
            (Pager::PointInTime { id }, Product::Elasticsearch) => ("/_pit", json!({ "id": id })),
            (Pager::PointInTime { id }, Product::OpenSearch) => {
                ("/_search/point_in_time", json!({ "pit_id": [id] }))
            }
            (Pager::Scroll { id: Some(id) }, _) => {
                ("/_search/scroll", json!({ "scroll_id": [id] }))
            }
            (Pager::Scroll { id: None }, _) => return,
        };
        if let Err(error) = self
            .call_json(Method::DELETE, path, Some(&body), None)
            .await
        {
            log::warn!("could not close a search context, it will expire: {error:#}");
        }
    }

    async fn next_page(
        &self,
        search: &PagedSearch,
        pager: &mut Pager,
        size: u64,
        search_after: Option<&Value>,
        tag: &str,
    ) -> Result<(Value, u64)> {
        let (path, body) = match pager {
            Pager::PointInTime { id } => (
                "/_search".to_string(),
                search.point_in_time_body(id, size, search_after),
            ),
            Pager::Scroll { id: None } => (search.scroll_path(), search.scroll_body(size)),
            Pager::Scroll { id: Some(id) } => (
                "/_search/scroll".to_string(),
                json!({ "scroll": PAGING_KEEP_ALIVE, "scroll_id": id }),
            ),
        };
        let reply = self
            .call(Method::POST, &path, Some(&body), Some(tag))
            .await?;
        let bytes = reply.body.len() as u64;
        let reply = reply.into_json("The search")?;
        // Either id may change from page to page, and only the latest is good.
        match pager {
            Pager::PointInTime { id } => {
                if let Some(latest) = reply.get("pit_id").and_then(Value::as_str) {
                    *id = latest.to_string();
                }
            }
            Pager::Scroll { id } => {
                if let Some(latest) = reply.get("_scroll_id").and_then(Value::as_str) {
                    *id = Some(latest.to_string());
                }
            }
        }
        Ok((reply, bytes))
    }

    async fn stream_hits(
        &self,
        search: &PagedSearch,
        pager: &mut Pager,
        running: &RunningGuard<'_>,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let limit = search.limit.unwrap_or(u64::MAX);
        let mut size = STREAM_PAGE_ROWS.min(limit);
        let mut search_after: Option<Value> = None;
        let mut positions: Option<HashMap<String, usize>> = None;
        let mut written = 0u64;
        loop {
            if running.was_cancelled() {
                return Err(StatementCancelled.into());
            }
            let (mut reply, bytes) = self
                .next_page(search, pager, size, search_after.as_ref(), running.tag())
                .await?;
            if let Some(problem) = incomplete_search(&reply) {
                anyhow::bail!("The result would be incomplete: {problem}");
            }
            let mut hits = take_hits(&mut reply).unwrap_or_default();
            let received = hits.len() as u64;
            let remaining = limit - written;
            if received > remaining {
                hits.truncate(remaining as usize);
            }
            let is_last = received < size || received >= remaining;
            search_after = hits.last().and_then(|hit| hit.get("sort")).cloned();

            match &positions {
                None => {
                    let mut table = TableBuilder::default();
                    for name in ["_index", "_id", "_score"] {
                        table.position(name);
                    }
                    for hit in hits {
                        table.push(hit_fields(hit));
                    }
                    if !is_last {
                        table.position(OTHER_FIELDS_COLUMN);
                    }
                    positions = Some(table.positions.clone());
                    let (columns, rows) = table.finish();
                    sink.write_columns(&columns)?;
                    for row in &rows {
                        sink.write_row(row)?;
                        written += 1;
                    }
                }
                Some(positions) => {
                    for hit in hits {
                        sink.write_row(&row_in_known_columns(hit_fields(hit), positions))?;
                        written += 1;
                    }
                }
            }
            if is_last {
                return Ok(written);
            }
            if matches!(pager, Pager::PointInTime { .. }) {
                if search_after.is_none() {
                    anyhow::bail!("The server did not say where the next page starts");
                }
                size = next_page_size(bytes, received).min(limit);
            }
        }
    }

    async fn resolve(&self, expression: &str) -> Result<ResolvedNames> {
        let reply = self
            .call_json(
                Method::GET,
                &format!("/_resolve/index/{expression}?expand_wildcards=open,closed"),
                None,
                None,
            )
            .await
            .context("Failed to list the indices")?;
        Ok(ResolvedNames::from_reply(&reply))
    }

    async fn resolve_exact(&self, name: &str) -> Result<NameKind> {
        check_exact_name(name)?;
        self.resolve(&percent_encode(name))
            .await?
            .kind_of(name)
            .with_context(|| format!("There is no index, data stream or alias named `{name}`"))
    }

    /// The cancellable work the server is doing for `tag`, without the parts
    /// that end together with the task that started them.
    async fn tasks_of(&self, tag: &str) -> Result<Vec<String>> {
        let reply = self
            .call_json(Method::GET, "/_tasks?group_by=none", None, None)
            .await?;
        Ok(tasks_with_tag(&reply, tag))
    }

    async fn cancel_task(&self, task: &str) -> Result<()> {
        let path = format!("/_tasks/{}/_cancel", percent_encode(task));
        let reply = self.call(Method::POST, &path, None, None).await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        reply.into_json("Cancelling the task")?;
        Ok(())
    }
}

fn describe_error(error: &Value) -> String {
    let Some(error) = error.as_object() else {
        return error
            .as_str()
            .map_or_else(|| error.to_string(), str::to_string);
    };
    let mut parts: Vec<String> = Vec::new();
    let mut add = |part: Option<String>| {
        if let Some(part) = part.filter(|part| !part.is_empty() && !parts.contains(part)) {
            parts.push(part);
        }
    };
    add(typed_reason(error));
    add(error
        .get("details")
        .and_then(Value::as_str)
        .map(str::to_string));
    add(error
        .get("root_cause")
        .and_then(|causes| causes.get(0))
        .and_then(Value::as_object)
        .and_then(typed_reason));
    add(error
        .get("failed_shards")
        .and_then(|shards| shards.get(0))
        .and_then(|shard| shard.get("reason"))
        .and_then(Value::as_object)
        .and_then(typed_reason));
    let mut cause = error.get("caused_by").and_then(Value::as_object);
    while let Some(current) = cause {
        add(typed_reason(current));
        cause = current.get("caused_by").and_then(Value::as_object);
    }
    if parts.is_empty() {
        Value::Object(error.clone()).to_string()
    } else {
        parts.join("; ")
    }
}

fn typed_reason(error: &Map<String, Value>) -> Option<String> {
    let kind = error.get("type").and_then(Value::as_str);
    let reason = error.get("reason").and_then(Value::as_str);
    match (kind, reason) {
        (Some(kind), Some(reason)) => Some(format!("{kind}: {reason}")),
        (Some(only), None) | (None, Some(only)) => Some(only.to_string()),
        (None, None) => None,
    }
}

/// What is missing from a search the server answered with success: it does so
/// even when some of the shards failed or ran out of time.
fn incomplete_search(reply: &Value) -> Option<String> {
    if reply.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Some("the search ran out of time before it saw every document".to_string());
    }
    let shards = reply.get("_shards")?;
    let failed = shards.get("failed").and_then(Value::as_u64)?;
    if failed == 0 {
        return None;
    }
    let reason = shards
        .get("failures")
        .and_then(|failures| failures.get(0))
        .and_then(|failure| failure.get("reason"))
        .map(describe_error)
        .unwrap_or_else(|| "no reason was given".to_string());
    Some(format!("{failed} shard(s) failed: {reason}"))
}

fn tasks_with_tag(reply: &Value, tag: &str) -> Vec<String> {
    let mut found: Vec<(String, Option<&str>)> = Vec::new();
    for task in reply
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let is_tagged = task
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(|headers| {
                headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case(OPAQUE_ID_HEADER) && value.as_str() == Some(tag)
                })
            });
        if !is_tagged || task.get("cancellable").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if let (Some(node), Some(id)) = (
            task.get("node").and_then(Value::as_str),
            task.get("id").and_then(Value::as_u64),
        ) {
            found.push((
                format!("{node}:{id}"),
                task.get("parent_task_id").and_then(Value::as_str),
            ));
        }
    }
    let known: HashSet<&str> = found.iter().map(|(task, _)| task.as_str()).collect();
    found
        .iter()
        .filter(|(_, parent)| !parent.is_some_and(|parent| known.contains(parent)))
        .map(|(task, _)| task.clone())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConsoleRequest {
    method: Method,
    /// Without the leading slash and without empty parts.
    path: String,
    query: Option<String>,
    documents: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueryText {
    Requests(Vec<ConsoleRequest>),
    Sql(String),
    Esql(String),
    Ppl(String),
}

impl ConsoleRequest {
    fn takes_every_document(&self) -> bool {
        if self.parameter("max_docs").is_some() {
            return false;
        }
        let body = self
            .documents
            .first()
            .cloned()
            .or_else(|| self.parameter("source"))
            .map(|body| serde_json::from_str::<Value>(&body));
        let body = match body {
            Some(Ok(body)) => body,
            Some(Err(_)) => return false,
            None => Value::Null,
        };
        if body.get("max_docs").is_some() {
            return false;
        }
        // The query in the address replaces the one in the body.
        match (self.parameter("q"), body.get("query")) {
            (Some(query), _) => query_text_takes_all(&query),
            (None, Some(query)) => query_takes_all(query),
            (None, None) => true,
        }
    }

    fn parameter(&self, wanted: &str) -> Option<String> {
        let decoded = |text: &str| percent_decode(&text.replace('+', " "));
        self.query.as_deref()?.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decoded(name) == wanted).then(|| decoded(value))
        })
    }

    fn new(method: Method, target: &str, documents: Vec<String>) -> Result<Self> {
        if target.contains("://") {
            anyhow::bail!("Write only the path of the request, without the server: `{target}`");
        }
        if target.contains('#') {
            anyhow::bail!("Write `#` in a path as `%23`: `{target}`");
        }
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query.to_string())),
            None => (target, None),
        };
        let path = path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let request = Self {
            method,
            path,
            query: query.filter(|query| !query.is_empty()),
            documents,
        };
        for document in &request.documents {
            serde_json::from_str::<serde::de::IgnoredAny>(document)
                .with_context(|| format!("The body of {} is not valid JSON", request.label()))?;
        }
        Ok(request)
    }

    fn label(&self) -> String {
        format!("{} /{}", self.method, self.path)
    }

    fn target(&self) -> String {
        match &self.query {
            Some(query) => format!("/{}?{query}", self.path),
            None => format!("/{}", self.path),
        }
    }

    fn takes_a_list_of_documents(&self) -> bool {
        [
            "_bulk",
            "_bulk/stream",
            "_msearch",
            "_msearch/template",
            "_fleet_msearch",
        ]
        .iter()
        .any(|endpoint| {
            self.path == *endpoint
                || self
                    .path
                    .strip_suffix(*endpoint)
                    .is_some_and(|before| before.ends_with('/'))
        })
    }

    fn payload(&self) -> Result<Option<(&'static str, String)>> {
        if self.takes_a_list_of_documents() {
            if self.documents.is_empty() {
                return Ok(None);
            }
            return Ok(Some((
                NDJSON_CONTENT,
                format!("{}\n", self.documents.join("\n")),
            )));
        }
        match self.documents.as_slice() {
            [] => Ok(None),
            [document] => Ok(Some((JSON_CONTENT, document.clone()))),
            _ => anyhow::bail!("{} takes one JSON body, not several", self.label()),
        }
    }

    fn has_parameter(&self, wanted: &str) -> bool {
        self.query
            .iter()
            .flat_map(|query| query.split('&'))
            .any(|pair| pair.split('=').next() == Some(wanted))
    }

    fn asks_for_a_header(&self) -> bool {
        self.has_parameter("v")
            && !self
                .query
                .iter()
                .any(|query| query.split('&').any(|pair| pair == "v=false"))
    }

    /// `_cat` answers in padded text unless it is asked for JSON, which keeps
    /// apart the cells that are empty or have spaces in them.
    fn wants_a_cat_table(&self) -> bool {
        self.path.starts_with("_cat/")
            && !self.has_parameter("format")
            && !self.has_parameter("help")
    }

    fn body_object(&self) -> Option<Map<String, Value>> {
        match serde_json::from_str::<Value>(self.documents.first()?).ok()? {
            Value::Object(body) => Some(body),
            _ => None,
        }
    }

    fn asks_for_columns(&self) -> bool {
        self.body_object()
            .is_some_and(|body| body.get("columnar") == Some(&Value::Bool(true)))
    }
}

/// Whether a query written in Lucene's syntax, such as `*:*`, matches every document.
fn query_text_takes_all(query: &str) -> bool {
    let is_space_or_parenthesis =
        |character: char| character.is_whitespace() || matches!(character, '(' | ')');
    let query = query.trim_matches(is_space_or_parenthesis);
    if matches!(query, "*" | "*:*" | "+*" | "+*:*") {
        return true;
    }
    if query.contains(['"', '(', ')']) {
        return false;
    }
    if let Some((one, other)) = query.split_once(" OR ") {
        return query_text_takes_all(one) || query_text_takes_all(other);
    }
    query
        .split_once(" AND ")
        .is_some_and(|(one, other)| query_text_takes_all(one) && query_text_takes_all(other))
}

fn query_takes_all(query: &Value) -> bool {
    let Some(query) = query.as_object() else {
        return false;
    };
    query.iter().all(|(kind, content)| {
        let inner = |name: &str| content.get(name).is_some_and(query_takes_all);
        match kind.as_str() {
            "match_all" => true,
            "query_string" | "simple_query_string" => content
                .get("query")
                .and_then(Value::as_str)
                .is_some_and(query_text_takes_all),
            "bool" => bool_query_takes_all(content),
            "constant_score" => inner("filter"),
            "boosting" => inner("positive"),
            "function_score" => {
                content.get("min_score").is_none()
                    && content.get("query").is_none_or(query_takes_all)
            }
            "dis_max" => clauses_of(content, "queries")
                .into_iter()
                .any(query_takes_all),
            _ => false,
        }
    })
}

fn bool_query_takes_all(query: &Value) -> bool {
    let required: Vec<&Value> = ["must", "filter"]
        .into_iter()
        .flat_map(|name| clauses_of(query, name))
        .collect();
    let alternatives = clauses_of(query, "should");
    // Next to required clauses the alternatives only add to the score.
    let needs_an_alternative = !alternatives.is_empty()
        && (required.is_empty() || query.get("minimum_should_match").is_some());
    clauses_of(query, "must_not").is_empty()
        && required.into_iter().all(query_takes_all)
        && (!needs_an_alternative || alternatives.into_iter().any(query_takes_all))
}

/// The clauses under `name`, where a single one may stand without a list.
fn clauses_of<'a>(query: &'a Value, name: &str) -> Vec<&'a Value> {
    match query.get(name) {
        Some(Value::Array(clauses)) => clauses.iter().collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(clause) => vec![clause],
    }
}

fn split_line(text: &str) -> (&str, &str) {
    text.split_once('\n').unwrap_or((text, ""))
}

/// The start of `text` that is not blank and not a comment, in any of the ways
/// the accepted languages write one.
fn skip_comments(text: &str) -> &str {
    let mut rest = text.trim_start();
    loop {
        if ["#", "//", "--"].iter().any(|mark| rest.starts_with(mark)) {
            rest = split_line(rest).1.trim_start();
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment
                .split_once("*/")
                .map_or("", |(_, after)| after)
                .trim_start();
        } else {
            return rest;
        }
    }
}

fn request_line(line: &str) -> Result<Option<(Method, &str)>> {
    let line = line.trim();
    let mut parts = line.splitn(2, char::is_whitespace);
    let (Some(word), Some(rest)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };
    let Some(method) = METHODS
        .iter()
        .find(|method| method.as_str().eq_ignore_ascii_case(word))
    else {
        return Ok(None);
    };
    let rest = rest.trim_start();
    let target = rest.split_whitespace().next().unwrap_or_default();
    let after = rest.get(target.len()..).unwrap_or_default().trim_start();
    // `DELETE FROM index` is SQL for something these servers do not offer.
    if target.is_empty() || target.eq_ignore_ascii_case("from") {
        return Ok(None);
    }
    if !after.is_empty() && !after.starts_with('#') && !after.starts_with("//") {
        if target.starts_with('/') || target.starts_with('_') {
            anyhow::bail!(
                "There is text after the path in `{line}`; write a space in a path as `%20` and put the body on the next line"
            );
        }
        return Ok(None);
    }
    Ok(Some((method.clone(), target)))
}

fn parse_query_text(text: &str) -> Result<QueryText> {
    let text = skip_comments(text);
    if text.is_empty() {
        anyhow::bail!("There is no query to run; {ACCEPTED_QUERIES}");
    }
    if request_line(split_line(text).0)?.is_some() {
        return Ok(QueryText::Requests(parse_requests(text)?));
    }
    let statement = text
        .trim_end_matches(|character: char| character == ';' || character.is_whitespace())
        .to_string();
    let words = leading_words(&statement);
    let second = words.get(1).map(String::as_str);
    Ok(match words.first().map(String::as_str) {
        Some("SHOW") if second == Some("INFO") => QueryText::Esql(statement),
        Some("SHOW") if second == Some("DATASOURCES") => QueryText::Ppl(statement),
        Some("EXPLAIN")
            if matches!(
                second,
                Some("SOURCE" | "INDEX" | "SEARCH" | "SIMPLE" | "STANDARD" | "COST" | "EXTENDED")
            ) =>
        {
            QueryText::Ppl(statement)
        }
        Some("SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH") => {
            QueryText::Sql(statement)
        }
        Some("FROM" | "ROW" | "TS" | "PROMQL" | "SET") => QueryText::Esql(statement),
        Some("SOURCE" | "INDEX" | "SEARCH") => QueryText::Ppl(statement),
        _ => anyhow::bail!(
            "`{}` is not something this server can run; {ACCEPTED_QUERIES}",
            split_line(text).0.chars().take(80).collect::<String>()
        ),
    })
}

/// Whether a request of `text` drops an index, or deletes or updates every
/// document of one, and which index that is.
pub(crate) fn whole_index_change(text: &str) -> Option<(Operation, String)> {
    let Ok(QueryText::Requests(requests)) = parse_query_text(text) else {
        return None;
    };
    requests.iter().find_map(|request| {
        let segments: Vec<&str> = request.path.split('/').collect();
        match segments.as_slice() {
            [index]
                if request.method == Method::DELETE
                    && !index.is_empty()
                    && !index.starts_with('_') =>
            {
                Some((Operation::DropTable, index.to_string()))
            }
            [index, action] if request.method == Method::POST => {
                let operation = match *action {
                    "_delete_by_query" => Operation::Delete,
                    "_update_by_query" => Operation::Update,
                    _ => return None,
                };
                request
                    .takes_every_document()
                    .then(|| (operation, index.to_string()))
            }
            _ => None,
        }
    })
}

fn leading_words(statement: &str) -> Vec<String> {
    skip_comments(statement)
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
        .take(2)
        .map(str::to_ascii_uppercase)
        .collect()
}

fn parse_requests(text: &str) -> Result<Vec<ConsoleRequest>> {
    let mut requests = Vec::new();
    let mut rest = skip_comments(text);
    while !rest.is_empty() {
        let (line, after) = split_line(rest);
        let Some((method, target)) = request_line(line)? else {
            anyhow::bail!(
                "Expected a request such as `GET /index/_search`, found `{}`",
                line.chars().take(80).collect::<String>()
            );
        };
        let (documents, after) = read_documents(after)?;
        requests.push(ConsoleRequest::new(method, target, documents)?);
        rest = skip_comments(after);
    }
    Ok(requests)
}

/// Reads the JSON documents under a request line, up to the next request line.
/// Each comes back on a single line, which is how a list of them is sent, with
/// comments left out and `"""` strings turned into JSON ones.
fn read_documents(text: &str) -> Result<(Vec<String>, &str)> {
    let mut documents = Vec::new();
    let mut current = String::new();
    let mut depth = 0i64;
    let mut at_line_start = true;
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        if at_line_start {
            at_line_start = false;
            if request_line(split_line(rest).0)?.is_some() {
                break;
            }
        }
        if let Some(quoted) = rest.strip_prefix("\"\"\"") {
            let (content, after) = quoted
                .split_once("\"\"\"")
                .context("A `\"\"\"` string in the body is left open")?;
            current.push_str(&Value::from(content).to_string());
            rest = after;
            continue;
        }
        if character == '"' {
            let end = json_string_end(rest).context("A string in the body is left open")?;
            let (literal, after) = rest.split_at(end);
            current.push_str(literal);
            rest = after;
            continue;
        }
        if character == '#' || rest.starts_with("//") {
            rest = rest
                .find('\n')
                .and_then(|end| rest.get(end..))
                .unwrap_or("");
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, after)| after);
            continue;
        }
        rest = rest.get(character.len_utf8()..).unwrap_or("");
        match character {
            '\n' => at_line_start = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
        if !character.is_whitespace() {
            current.push(character);
        } else if !current.is_empty() {
            current.push(' ');
        }
        if matches!(character, '}' | ']') && depth <= 0 {
            depth = 0;
            documents.push(std::mem::take(&mut current));
        }
    }
    let left = current.trim();
    if !left.is_empty() {
        documents.push(left.to_string());
    }
    Ok((documents, rest))
}

/// Where the JSON string that `text` starts with ends, its quotes included.
fn json_string_end(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (position, character) in text.char_indices().skip(1) {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(position + 1),
            '\n' => return None,
            _ => {}
        }
    }
    None
}

fn refused<T>(message: impl Into<String>) -> Result<T> {
    Err(NotARead(message.into()).into())
}

/// Endpoints that act on the server when they are asked with GET.
const GET_ENDPOINTS_THAT_ACT: &[&str] = &[
    "_refresh",
    "_flush",
    "_cache",
    "_forcemerge",
    "_optimize",
    "_upgrade",
    "_reload_search_analyzers",
    "_open",
    "_close",
];

/// Parameters that carry a body or a query past the check of the body itself.
const REFUSED_PARAMETERS: &[&str] = &["source", "source_content_type", "sql"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyLanguage {
    Sql,
    Ppl,
    Esql,
}

impl QueryText {
    /// Refuses the text unless every request in it provably reads. Neither
    /// server has a read-only session to run it in, so this is the whole guard.
    fn check_read_only(&mut self, url_of: impl Fn(&str) -> Result<Url>) -> Result<()> {
        match self {
            QueryText::Sql(sql) => check_sql(sql),
            // ES|QL has no command that writes.
            QueryText::Esql(_) => Ok(()),
            QueryText::Ppl(ppl) => check_ppl(ppl),
            QueryText::Requests(requests) => {
                for request in requests {
                    let url = url_of(&request.target())?;
                    check_request(request, &url)?;
                }
                Ok(())
            }
        }
    }
}

/// Refuses `text` unless every request in it reads, whatever server it goes to.
pub(crate) fn check_reads_only(text: &str) -> Result<()> {
    parse_query_text(text)?
        .check_read_only(|path| Ok(Url::parse(&format!("http://localhost{path}"))?))
}

/// `url` is what will be sent, with the dots in its path already resolved, so
/// the path that is checked is the one the server gets.
fn check_request(request: &mut ConsoleRequest, url: &Url) -> Result<()> {
    let label = request.label();
    let segments: Vec<String> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(fully_decoded)
        .collect::<Option<_>>()
        .ok_or_else(|| NotARead(format!("the path of {label} is encoded too many times")))?;
    if let Some((name, _)) = url
        .query_pairs()
        .find(|(name, _)| REFUSED_PARAMETERS.contains(&name.to_ascii_lowercase().as_str()))
    {
        return refused(format!(
            "the parameter `{name}` is refused in a read-only request"
        ));
    }
    // A proxy in front of the server may decode the path before it routes it, so
    // an encoded separator counts as a separator.
    let pieces: Vec<&str> = segments
        .iter()
        .flat_map(|segment| segment.split(['/', '\\']))
        .collect();
    if pieces.iter().any(|piece| matches!(*piece, "." | "..")) {
        return refused(format!("the path of {label} climbs out of itself"));
    }

    if request.method == Method::GET || request.method == Method::HEAD {
        if let Some(endpoint) = pieces.iter().find(|piece| {
            GET_ENDPOINTS_THAT_ACT
                .iter()
                .any(|endpoint| endpoint.eq_ignore_ascii_case(piece))
        }) {
            return refused(format!("`{endpoint}` acts on the server, it does not read"));
        }
    } else if request.method == Method::POST {
        let is_plain = pieces.len() == segments.len()
            && !segments
                .iter()
                .any(|segment| segment.contains('%') || segment.chars().any(char::is_control));
        if !is_plain || !is_reading_post(&pieces) {
            return refused(format!(
                "{label} may write; a read-only request is GET, HEAD, or POST to _search, _msearch, _count, _sql, _query, _field_caps, _explain, _validate/query, _analyze or PPL"
            ));
        }
    } else {
        return refused(format!(
            "{} requests write, so {label} is refused",
            request.method
        ));
    }

    if let Some(language) = body_language(&pieces) {
        check_language_body(request, language)?;
    }
    Ok(())
}

fn fully_decoded(segment: &str) -> Option<String> {
    let mut current = segment.to_string();
    for _ in 0..5 {
        let decoded = percent_decode(&current);
        if decoded == current {
            return Some(current);
        }
        current = decoded;
    }
    None
}

fn is_reading_post(segments: &[&str]) -> bool {
    let is_index = |name: &str| !name.starts_with('_') || name == "_all";
    match segments {
        ["_search" | "_msearch" | "_count" | "_field_caps" | "_analyze"] => true,
        [
            index,
            "_search" | "_msearch" | "_count" | "_field_caps" | "_analyze",
        ] => is_index(index),
        ["_validate", "query"] => true,
        [index, "_validate", "query"] => is_index(index),
        [index, "_explain", _] => is_index(index),
        ["_sql"] | ["_sql", "translate"] | ["_query"] => true,
        ["_plugins" | "_opendistro", "_sql" | "_ppl"]
        | ["_plugins" | "_opendistro", "_sql" | "_ppl", "_explain"] => true,
        _ => false,
    }
}

fn body_language(segments: &[&str]) -> Option<BodyLanguage> {
    match segments {
        ["_sql", ..] | ["_plugins" | "_opendistro" | "_xpack", "_sql" | "sql", ..] => {
            Some(BodyLanguage::Sql)
        }
        ["_plugins" | "_opendistro", "_ppl", ..] => Some(BodyLanguage::Ppl),
        ["_query"] => Some(BodyLanguage::Esql),
        _ => None,
    }
}

fn check_language_body(request: &mut ConsoleRequest, language: BodyLanguage) -> Result<()> {
    let label = request.label();
    let (Some(body), 1) = (request.body_object(), request.documents.len()) else {
        return refused(format!("{label} needs one JSON object with a `query`"));
    };
    if ["keep_on_completion", "wait_for_completion_timeout"]
        .iter()
        .any(|name| body.contains_key(*name))
    {
        return refused("a query that keeps its result on the server is refused here");
    }
    match (body.get("query"), body.get("cursor")) {
        (Some(Value::String(query)), _) => match language {
            BodyLanguage::Sql => check_sql(query)?,
            BodyLanguage::Ppl => check_ppl(query)?,
            BodyLanguage::Esql => {}
        },
        (None, Some(Value::String(_))) => {}
        _ => return refused(format!("{label} needs a `query` written as a string")),
    }
    // Sent as it was read here: with a key written twice the server could
    // otherwise take the one that was not checked.
    request.documents = vec![Value::Object(body).to_string()];
    Ok(())
}

fn check_sql(sql: &str) -> Result<()> {
    // MySQL's rules fit best: backticks quote a name in OpenSearch, and the
    // words that start a read are a superset of both servers'.
    read_only::check_sql(sql, read_only::Language::MySql)
}

/// Refuses PPL that does more than read: `ml` can train and store a model and
/// `rest` calls another endpoint of the server.
fn check_ppl(ppl: &str) -> Result<()> {
    const STARTERS: &[&str] = &["SOURCE", "INDEX", "SEARCH", "DESCRIBE", "SHOW", "EXPLAIN"];
    const REFUSED: &[&str] = &["ML", "REST", "DELETE", "INSERT", "UPDATE"];

    let mut words = Vec::new();
    let mut word = String::new();
    let mut characters = ppl.chars().peekable();
    while let Some(character) = characters.next() {
        if character.is_alphanumeric() || character == '_' {
            word.push(character.to_ascii_uppercase());
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        match character {
            '\\' => return refused("backslashes are refused in a read-only query"),
            '/' if matches!(characters.peek(), Some('*' | '/')) => {
                return refused("comments are refused in a read-only query");
            }
            '\'' | '"' | '`' => loop {
                match characters.next() {
                    Some('\\') => return refused("backslashes are refused in a read-only query"),
                    Some(next) if next == character => break,
                    Some(_) => {}
                    None => return refused("a quote is left open"),
                }
            },
            _ => {}
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words
        .first()
        .is_some_and(|first| STARTERS.contains(&first.as_str()))
    {
        return refused(format!(
            "a read-only PPL query starts with one of {}",
            STARTERS.join(", ")
        ));
    }
    if let Some(found) = words.iter().find(|word| REFUSED.contains(&word.as_str())) {
        return refused(format!("`{found}` can do more than read, so it is refused"));
    }
    Ok(())
}

enum Pager {
    PointInTime { id: String },
    Scroll { id: Option<String> },
}

/// A search whose hits can be read page by page to the end.
#[derive(Debug, PartialEq)]
struct PagedSearch {
    index: Option<String>,
    parameters: Vec<(String, String)>,
    body: Map<String, Value>,
    limit: Option<u64>,
}

/// Parts of a search that set their own paging, or whose answer is not the plain
/// list of hits. A search with one of them is sent once, as it is written.
const NOT_PAGEABLE_FIELDS: &[&str] = &[
    "from",
    "search_after",
    "pit",
    "slice",
    "collapse",
    "aggs",
    "aggregations",
    "suggest",
    "knn",
    "retriever",
    "rank",
    "rescore",
    "terminate_after",
    "columnar",
];

const NOT_PAGEABLE_PARAMETERS: &[&str] = &[
    "from",
    "scroll",
    "search_type",
    "terminate_after",
    "filter_path",
    "typed_keys",
    "format",
];

impl PagedSearch {
    fn from_request(request: &ConsoleRequest, url: &Url) -> Option<Self> {
        if request.method != Method::GET && request.method != Method::POST {
            return None;
        }
        let index = match request.path.split('/').collect::<Vec<_>>().as_slice() {
            ["_search"] => None,
            [index, "_search"] => Some((*index).to_string()),
            _ => return None,
        };
        let mut body = match request.documents.as_slice() {
            [] => Map::new(),
            [_] => request.body_object()?,
            _ => return None,
        };
        let mut parameters: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        if NOT_PAGEABLE_FIELDS
            .iter()
            .any(|name| body.contains_key(*name))
            || parameters
                .iter()
                .any(|(name, _)| NOT_PAGEABLE_PARAMETERS.contains(&name.as_str()))
        {
            return None;
        }
        let mut limit = None;
        for (name, value) in &parameters {
            if name == "size" {
                limit = Some(value.parse::<u64>().ok()?);
            }
        }
        if let Some(size) = body.shift_remove("size") {
            limit = Some(limit.unwrap_or(size.as_u64()?));
        }
        if limit == Some(0) {
            return None;
        }
        parameters.retain(|(name, _)| !matches!(name.as_str(), "size" | "pretty" | "human"));
        Some(Self {
            index,
            parameters,
            body,
            limit,
        })
    }

    fn point_in_time_body(&self, id: &str, size: u64, search_after: Option<&Value>) -> Value {
        let mut body = self.body.clone();
        body.insert("size".to_string(), size.into());
        body.insert("track_total_hits".to_string(), false.into());
        body.insert(
            "pit".to_string(),
            json!({ "id": id, "keep_alive": PAGING_KEEP_ALIVE }),
        );
        body.insert("sort".to_string(), self.sort_with_a_tiebreaker());
        if let Some(search_after) = search_after {
            body.insert("search_after".to_string(), search_after.clone());
        }
        Value::Object(body)
    }

    fn sort_with_a_tiebreaker(&self) -> Value {
        let mut sort = match self.body.get("sort") {
            Some(Value::Array(sort)) => sort.clone(),
            None | Some(Value::Null) => Vec::new(),
            Some(sort) => vec![sort.clone()],
        };
        // Naming any sort turns off the default order by relevance.
        if sort.is_empty() && self.is_ranked() {
            sort.push(json!({ "_score": "desc" }));
        }
        let has_a_tiebreaker = sort.iter().any(|clause| {
            clause.as_str() == Some("_shard_doc") || clause.get("_shard_doc").is_some()
        });
        if !has_a_tiebreaker {
            sort.push(json!({ "_shard_doc": "asc" }));
        }
        Value::Array(sort)
    }

    fn is_ranked(&self) -> bool {
        self.body.contains_key("query") || self.parameters.iter().any(|(name, _)| name == "q")
    }

    fn scroll_path(&self) -> String {
        let mut path = match &self.index {
            Some(index) => format!("/{index}/_search?scroll={PAGING_KEEP_ALIVE}"),
            None => format!("/_search?scroll={PAGING_KEEP_ALIVE}"),
        };
        for (name, value) in &self.parameters {
            path.push_str(&format!(
                "&{}={}",
                percent_encode(name),
                percent_encode(value)
            ));
        }
        path
    }

    fn scroll_body(&self, size: u64) -> Value {
        let mut body = self.body.clone();
        // A scroll is refused when the total is told not to be counted.
        body.shift_remove("track_total_hits");
        body.insert("size".to_string(), size.into());
        let is_sorted =
            body.contains_key("sort") || self.parameters.iter().any(|(name, _)| name == "sort");
        if !is_sorted && !self.is_ranked() {
            body.insert("sort".to_string(), json!(["_doc"]));
        }
        Value::Object(body)
    }
}

fn next_page_size(bytes: u64, documents: u64) -> u64 {
    let bytes_per_document = (bytes / documents.max(1)).max(1);
    (STREAM_PAGE_BYTES / bytes_per_document).clamp(MIN_STREAM_PAGE_ROWS, STREAM_PAGE_ROWS)
}

#[derive(Debug, Default)]
struct ReplyTable {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    raw_documents: Option<Vec<String>>,
    /// Set when the reply says how many documents a write touched.
    rows_affected: Option<u64>,
}

impl TableBuilder {
    fn into_table(self) -> ReplyTable {
        let (columns, rows) = self.finish();
        ReplyTable {
            columns,
            rows,
            ..ReplyTable::default()
        }
    }
}

/// Objects become dotted names; an array stays whole, as JSON, because its
/// length differs from document to document.
fn flatten_into(name: &str, value: Value, fields: &mut Fields) {
    match value {
        Value::Object(object) if !object.is_empty() => {
            for (key, value) in object {
                if name.is_empty() {
                    flatten_into(&key, value, fields);
                } else {
                    flatten_into(&format!("{name}.{key}"), value, fields);
                }
            }
        }
        Value::Object(_) if name.is_empty() => {}
        other => fields.push((name.to_string(), other)),
    }
}

fn take_hits(reply: &mut Value) -> Option<Vec<Value>> {
    reply
        .get_mut("hits")?
        .get_mut("hits")?
        .as_array_mut()
        .map(std::mem::take)
}

fn hit_fields(hit: Value) -> Fields {
    let hit = match hit {
        Value::Object(hit) => hit,
        other => return vec![(WHOLE_REPLY_COLUMN.to_string(), other)],
    };
    let mut fields = Fields::new();
    let mut source = None;
    for (key, value) in hit {
        match key.as_str() {
            "_source" => source = Some(value),
            // The sort values are the paging position, not part of the document,
            // and every document has had the same type since version 7.
            "sort" | "_type" => {}
            "_index" | "_id" | "_score" => fields.push((key, value)),
            _ => flatten_into(&key, value, &mut fields),
        }
    }
    if let Some(source) = source {
        flatten_into("", source, &mut fields);
    }
    fields
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn hits_table(hits: Vec<Value>, are_search_hits: bool, limit: usize) -> ReplyTable {
    let mut builder = TableBuilder::default();
    if are_search_hits {
        for name in ["_index", "_id", "_score"] {
            builder.position(name);
        }
    }
    let mut raw_documents = Vec::new();
    for hit in hits.into_iter().take(limit) {
        raw_documents.push(pretty(&hit));
        builder.push(hit_fields(hit));
    }
    ReplyTable {
        raw_documents: Some(raw_documents),
        ..builder.into_table()
    }
}

fn objects_table(objects: Vec<Value>, limit: usize) -> ReplyTable {
    let mut builder = TableBuilder::default();
    for object in objects.into_iter().take(limit) {
        let mut fields = Fields::new();
        flatten_into("", object, &mut fields);
        builder.push(fields);
    }
    builder.into_table()
}

fn whole_reply_table(reply: &Value) -> ReplyTable {
    ReplyTable {
        columns: vec![WHOLE_REPLY_COLUMN.to_string()],
        rows: vec![vec![Some(pretty(reply))]],
        ..ReplyTable::default()
    }
}

/// Puts several tables under one another, with a first column that names the
/// one each row came from.
fn combine_tables(label: &str, tables: Vec<(String, ReplyTable)>, limit: usize) -> ReplyTable {
    let mut builder = TableBuilder::default();
    builder.position(label);
    let mut rows_affected = None;
    for (name, table) in tables {
        if let Some(affected) = table.rows_affected {
            rows_affected = Some(rows_affected.unwrap_or(0) + affected);
        }
        for column in &table.columns {
            builder.position(column);
        }
        for row in table.rows {
            let mut fields: Fields = vec![(label.to_string(), Value::String(name.clone()))];
            for (column, cell) in table.columns.iter().zip(row) {
                if let Some(cell) = cell {
                    fields.push((column.clone(), Value::String(cell)));
                }
            }
            builder.push(fields);
        }
    }
    builder.rows.truncate(limit);
    ReplyTable {
        rows_affected,
        ..builder.into_table()
    }
}

fn is_list_of_objects(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty() && items.iter().all(Value::is_object))
}

fn reply_table(reply: Value, by_columns: bool, limit: usize) -> ReplyTable {
    let mut reply = match reply {
        Value::Array(items) if items.iter().all(Value::is_object) => {
            return objects_table(items, limit);
        }
        Value::Object(_) => reply,
        other => return whole_reply_table(&other),
    };
    let rows_affected = documents_written(&reply);

    if let Some(responses) = take_list(&mut reply, "responses") {
        let tables = responses
            .into_iter()
            .enumerate()
            .map(|(position, response)| {
                let table = match response.get("error") {
                    Some(error) => ReplyTable {
                        columns: vec!["error".to_string()],
                        rows: vec![vec![Some(describe_error(error))]],
                        ..ReplyTable::default()
                    },
                    None => reply_table(response, by_columns, limit),
                };
                ((position + 1).to_string(), table)
            })
            .collect();
        return combine_tables(RESPONSE_COLUMN, tables, limit);
    }

    let hits = take_hits(&mut reply);
    let aggregations = reply.get("aggregations").and_then(Value::as_object);
    match (hits, aggregations) {
        (Some(hits), Some(aggregations)) if !hits.is_empty() => {
            let aggregations = aggregations_table(aggregations, limit);
            return combine_tables(
                PART_COLUMN,
                vec![
                    ("aggregations".to_string(), aggregations),
                    ("hits".to_string(), hits_table(hits, true, limit)),
                ],
                limit,
            );
        }
        (_, Some(aggregations)) => return aggregations_table(aggregations, limit),
        (Some(hits), None) => {
            // `size: 0` without aggregations asks only how many there are.
            let total = reply
                .get("hits")
                .and_then(|hits| hits.get("total"))
                .cloned()
                .unwrap_or_default();
            let count = total.get("value").unwrap_or(&total).as_u64().unwrap_or(0);
            if hits.is_empty() && count > 0 {
                let mut fields = Fields::new();
                flatten_into("total", total, &mut fields);
                let mut builder = TableBuilder::default();
                builder.push(fields);
                return builder.into_table();
            }
            return hits_table(hits, true, limit);
        }
        (None, None) => {}
    }

    let is_a_page = ["columns", "schema", "cursor"]
        .iter()
        .any(|name| reply.get(*name).is_some());
    if is_a_page && let Some(page) = SqlPage::from_reply_ref(&mut reply, by_columns) {
        let mut rows = page.rows;
        rows.truncate(limit);
        return ReplyTable {
            columns: page.columns,
            rows,
            ..ReplyTable::default()
        };
    }

    if let Some(items) = take_list(&mut reply, "items") {
        let mut builder = TableBuilder::default();
        for item in items.into_iter().take(limit) {
            let Value::Object(item) = item else {
                continue;
            };
            for (action, outcome) in item {
                let mut fields: Fields = vec![("action".to_string(), Value::String(action))];
                flatten_into("", outcome, &mut fields);
                builder.push(fields);
            }
        }
        return ReplyTable {
            rows_affected,
            ..builder.into_table()
        };
    }
    if let Some(documents) = take_list(&mut reply, "docs") {
        return hits_table(documents, false, limit);
    }
    if reply.get("_source").is_some() || reply.get("found").is_some() {
        return hits_table(vec![reply], false, limit);
    }

    let Value::Object(object) = reply else {
        return whole_reply_table(&reply);
    };
    if object.len() == 1
        && let Some((_, only)) = object.iter().next()
        && is_list_of_objects(Some(only))
    {
        let items = only.as_array().cloned().unwrap_or_default();
        return objects_table(items, limit);
    }
    if is_one_row(&object) {
        let is_only_shards = object.len() == 1;
        let kept: Map<String, Value> = object
            .into_iter()
            .filter(|(name, _)| is_only_shards || name != "_shards")
            .collect();
        return ReplyTable {
            rows_affected,
            ..objects_table(vec![Value::Object(kept)], limit)
        };
    }
    ReplyTable {
        rows_affected,
        ..whole_reply_table(&Value::Object(object))
    }
}

/// Takes the named list out of the reply when it holds only objects.
fn take_list(reply: &mut Value, name: &str) -> Option<Vec<Value>> {
    if !is_list_of_objects(reply.get(name)) {
        return None;
    }
    reply
        .get_mut(name)
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
}

fn is_one_row(object: &Map<String, Value>) -> bool {
    let is_scalar = |value: &Value| match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => true,
    };
    object.len() <= 40
        && object.values().all(|value| match value {
            Value::Object(inner) => inner.len() <= 20 && inner.values().all(is_scalar),
            other => is_scalar(other),
        })
}

fn documents_written(reply: &Value) -> Option<u64> {
    if let Some(items) = reply.get("items").and_then(Value::as_array) {
        let is_done = |item: &&Value| {
            item.as_object()
                .into_iter()
                .flat_map(Map::values)
                .filter_map(|outcome| outcome.get("status").and_then(Value::as_u64))
                .any(|status| (200..300).contains(&status))
        };
        return Some(items.iter().filter(is_done).count() as u64);
    }
    if let Some(result) = reply.get("result").and_then(Value::as_str) {
        return Some(u64::from(matches!(
            result,
            "created" | "updated" | "deleted"
        )));
    }
    reply.get("batches")?;
    Some(
        ["created", "updated", "deleted"]
            .iter()
            .filter_map(|name| reply.get(*name).and_then(Value::as_u64))
            .sum(),
    )
}

/// A page of rows as SQL, ES|QL and PPL give it: Elasticsearch names the parts
/// `columns` and `rows` or `values`, OpenSearch `schema` and `datarows`.
#[derive(Debug, PartialEq)]
struct SqlPage {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    cursor: Option<String>,
}

impl SqlPage {
    fn from_reply(mut reply: Value, by_columns: bool) -> Option<Self> {
        Self::from_reply_ref(&mut reply, by_columns)
    }

    fn from_reply_ref(reply: &mut Value, by_columns: bool) -> Option<Self> {
        let cursor = reply
            .get("cursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_string);
        let named: Option<Vec<String>> = ["columns", "schema"]
            .iter()
            .find_map(|name| reply.get(*name).and_then(Value::as_array))
            .map(|columns| columns.iter().map(column_name).collect());
        let rows = ["rows", "datarows", "values"].iter().find_map(|name| {
            reply
                .get_mut(*name)
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
        })?;
        let mut rows: Vec<Vec<Option<String>>> = rows
            .into_iter()
            .map(|row| match row {
                Value::Array(cells) => cells.into_iter().map(cell_text).collect(),
                other => vec![cell_text(other)],
            })
            .collect();
        if by_columns {
            rows = transposed(rows);
        }
        // Only the first page is sure to name its columns.
        let columns = named.unwrap_or_else(|| {
            (1..=rows.first().map_or(0, Vec::len))
                .map(|number| format!("column_{number}"))
                .collect()
        });
        Some(Self {
            columns,
            rows,
            cursor,
        })
    }
}

fn column_name(column: &Value) -> String {
    ["alias", "name"]
        .iter()
        .find_map(|key| column.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

fn transposed(columns: Vec<Vec<Option<String>>>) -> Vec<Vec<Option<String>>> {
    let height = columns.iter().map(Vec::len).max().unwrap_or(0);
    let mut columns: Vec<_> = columns.into_iter().map(Vec::into_iter).collect();
    (0..height)
        .map(|_| {
            columns
                .iter_mut()
                .map(|column| column.next().flatten())
                .collect()
        })
        .collect()
}

fn text_table(text: &str, has_header: bool, limit: usize) -> ReplyTable {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut cells: Vec<Vec<&str>> = lines
        .iter()
        .map(|line| line.split_whitespace().collect())
        .collect();
    let width = cells.first().map_or(0, Vec::len);
    let is_regular = width > 1 && cells.iter().all(|row| row.len() == width);
    let (columns, rows) = if is_regular {
        let columns = if has_header {
            cells.remove(0).into_iter().map(str::to_string).collect()
        } else {
            (1..=width)
                .map(|number| format!("column_{number}"))
                .collect()
        };
        (columns, cells)
    } else {
        (
            vec![WHOLE_REPLY_COLUMN.to_string()],
            lines.into_iter().map(|line| vec![line]).collect(),
        )
    };
    ReplyTable {
        columns,
        rows: rows
            .into_iter()
            .take(limit)
            .map(|row| row.into_iter().map(|cell| Some(cell.to_string())).collect())
            .collect(),
        ..ReplyTable::default()
    }
}

fn aggregations_table(aggregations: &Map<String, Value>, limit: usize) -> ReplyTable {
    let mut builder = TableBuilder::default();
    for row in aggregation_rows(aggregations, &Fields::new())
        .into_iter()
        .take(limit)
    {
        builder.push(row);
    }
    builder.into_table()
}

/// One row per innermost bucket. Each repeats the keys of the buckets it lies in
/// and the single values computed beside them.
fn aggregation_rows(aggregations: &Map<String, Value>, parents: &Fields) -> Vec<Fields> {
    let mut shared = parents.clone();
    let mut grouped = Vec::new();
    for (name, aggregation) in aggregations {
        let Some(content) = aggregation.as_object() else {
            continue;
        };
        if name == "meta" {
            continue;
        }
        let mut column = name.clone();
        while parents
            .iter()
            .any(|(taken, _)| *taken == column || *taken == format!("{column}.doc_count"))
        {
            column.push('\'');
        }
        if content.contains_key("buckets") || is_single_bucket(content) {
            grouped.push((column, content));
        } else {
            metric_fields(&column, content, &mut shared);
        }
    }

    let mut rows = Vec::new();
    for (column, content) in grouped {
        for (key, bucket) in buckets_of(content) {
            let mut row = shared.clone();
            match key.or_else(|| bucket.get("key_as_string").cloned()) {
                Some(key) => row.push((column.clone(), key)),
                None => {
                    if let Some(key) = bucket.get("key") {
                        flatten_into(&column, key.clone(), &mut row);
                    }
                }
            }
            if let Some(count) = bucket.get("doc_count") {
                row.push((format!("{column}.doc_count"), count.clone()));
            }
            rows.extend(aggregation_rows(&nested_aggregations(bucket), &row));
        }
    }
    if rows.is_empty() && !shared.is_empty() {
        rows.push(shared);
    }
    rows
}

/// `filter`, `nested` and `global` answer with a bucket that is not in a list.
fn is_single_bucket(content: &Map<String, Value>) -> bool {
    content.contains_key("doc_count")
        && content
            .iter()
            .all(|(name, value)| matches!(name.as_str(), "doc_count" | "meta") || value.is_object())
}

fn buckets_of(content: &Map<String, Value>) -> Vec<(Option<Value>, &Map<String, Value>)> {
    match content.get("buckets") {
        Some(Value::Array(buckets)) => buckets
            .iter()
            .filter_map(|bucket| Some((None, bucket.as_object()?)))
            .collect(),
        Some(Value::Object(buckets)) => buckets
            .iter()
            .filter_map(|(name, bucket)| {
                Some((Some(Value::String(name.clone())), bucket.as_object()?))
            })
            .collect(),
        _ => vec![(None, content)],
    }
}

fn nested_aggregations(bucket: &Map<String, Value>) -> Map<String, Value> {
    bucket
        .iter()
        .filter(|(name, value)| *name != "key" && value.is_object())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn metric_fields(name: &str, content: &Map<String, Value>, fields: &mut Fields) {
    if let Some(value) = content.get("value_as_string").or(content.get("value")) {
        fields.push((name.to_string(), value.clone()));
        return;
    }
    if let Some(Value::Array(hits)) = content.get("hits").and_then(|hits| hits.get("hits")) {
        let documents = hits
            .iter()
            .map(|hit| hit.get("_source").unwrap_or(hit).clone())
            .collect();
        fields.push((name.to_string(), Value::Array(documents)));
        return;
    }
    flatten_into(name, Value::Object(content.clone()), fields);
}

#[derive(Debug, Default, PartialEq)]
struct ResolvedNames {
    indices: Vec<String>,
    /// Name, and the indices behind it.
    aliases: Vec<(String, Vec<String>)>,
    data_streams: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    Index,
    DataStream,
    Alias,
}

impl ResolvedNames {
    fn from_reply(reply: &Value) -> Self {
        let entries = |list: &str, members: &str| -> Vec<(String, Vec<String>)> {
            reply
                .get(list)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let name = entry.get("name")?.as_str()?.to_string();
                    let members = match entry.get(members) {
                        Some(Value::Array(members)) => members
                            .iter()
                            .filter_map(|member| member.as_str().map(str::to_string))
                            .collect(),
                        Some(Value::String(member)) => vec![member.clone()],
                        _ => Vec::new(),
                    };
                    Some((name, members))
                })
                .collect()
        };
        Self {
            indices: entries("indices", "aliases")
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
            aliases: entries("aliases", "indices"),
            data_streams: entries("data_streams", "backing_indices"),
        }
    }

    fn kind_of(&self, name: &str) -> Option<NameKind> {
        if self.indices.iter().any(|index| index == name) {
            Some(NameKind::Index)
        } else if self.data_streams.iter().any(|(stream, _)| stream == name) {
            Some(NameKind::DataStream)
        } else if self.aliases.iter().any(|(alias, _)| alias == name) {
            Some(NameKind::Alias)
        } else {
            None
        }
    }

    /// Names that start with a dot belong to the server and its plugins.
    fn into_tables(self) -> Vec<TableInfo> {
        let mut tables: Vec<TableInfo> = self
            .indices
            .into_iter()
            .chain(self.data_streams.into_iter().map(|(name, _)| name))
            .map(|name| TableInfo {
                name,
                kind: TableKind::Table,
            })
            .chain(self.aliases.into_iter().map(|(name, _)| TableInfo {
                name,
                kind: TableKind::View,
            }))
            .filter(|table| !table.name.starts_with('.'))
            .collect();
        tables.sort_by(|left, right| left.name.cmp(&right.name));
        tables
    }
}

/// Refuses anything that could mean more than the one thing it names: these
/// servers take patterns, lists, exclusions and dates to work out in the same
/// place as a name.
fn check_exact_name(name: &str) -> Result<()> {
    let is_exact = !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.starts_with(['_', '-', '+'])
        && !name.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || "*?,<>|\\/\"#:%".contains(character)
        });
    if !is_exact {
        anyhow::bail!("`{name}` is not the exact name of one index, so nothing was changed");
    }
    Ok(())
}

fn mapping_columns<'a>(mappings: impl IntoIterator<Item = &'a Value>) -> Vec<ColumnInfo> {
    let mut columns: Vec<ColumnInfo> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for mapping in mappings {
        let mut found = Vec::new();
        if let Some(properties) = mapping_properties(mapping) {
            collect_columns("", properties, &mut found);
        }
        for (name, field) in mapping
            .get("runtime")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            found.push(column_info(name.clone(), field, "runtime field"));
        }
        for column in found {
            match positions
                .get(&column.name)
                .and_then(|position| columns.get_mut(*position))
            {
                Some(known) => {
                    if !known
                        .data_type
                        .split(" | ")
                        .any(|kind| kind == column.data_type)
                    {
                        known.data_type.push_str(" | ");
                        known.data_type.push_str(&column.data_type);
                    }
                }
                None => {
                    positions.insert(column.name.clone(), columns.len());
                    columns.push(column);
                }
            }
        }
    }
    columns
}

/// Servers older than version 7 put the fields under the name of a type.
fn mapping_properties(mapping: &Value) -> Option<&Map<String, Value>> {
    let mapping = mapping.as_object()?;
    if let Some(properties) = mapping.get("properties") {
        return properties.as_object();
    }
    match mapping.values().collect::<Vec<_>>().as_slice() {
        [only] => only.get("properties")?.as_object(),
        _ => None,
    }
}

fn collect_columns(prefix: &str, properties: &Map<String, Value>, columns: &mut Vec<ColumnInfo>) {
    for (name, field) in properties {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let children = field
            .get("properties")
            .and_then(Value::as_object)
            .filter(|children| !children.is_empty());
        let is_nested = field.get("type").and_then(Value::as_str) == Some("nested");
        if children.is_none() || is_nested {
            columns.push(column_info(path.clone(), field, ""));
        }
        if let Some(children) = children {
            collect_columns(&path, children, columns);
        }
        for (name, sub_field) in field
            .get("fields")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            columns.push(column_info(
                format!("{path}.{name}"),
                sub_field,
                &format!("multi-field of {path}"),
            ));
        }
    }
}

fn column_info(name: String, field: &Value, note: &str) -> ColumnInfo {
    let mut notes: Vec<String> = Vec::new();
    if !note.is_empty() {
        notes.push(note.to_string());
    }
    if let Some(path) = field.get("path").and_then(Value::as_str) {
        notes.push(format!("alias of {path}"));
    }
    if let Some(format) = field.get("format").and_then(Value::as_str) {
        notes.push(format!("format {format}"));
    }
    if field.get("index").and_then(Value::as_bool) == Some(false) {
        notes.push("not indexed".to_string());
    }
    ColumnInfo {
        name,
        data_type: field
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("object")
            .to_string(),
        is_nullable: true,
        column_key: None,
        default_value: field.get("null_value").cloned().and_then(cell_text),
        extra: notes.join(", "),
    }
}

/// Leaves out what the server writes into the settings itself and refuses to
/// take back in a request that creates an index.
fn creatable_settings(settings: &Value) -> Value {
    let mut settings = settings.clone();
    if let Some(index) = settings.get_mut("index").and_then(Value::as_object_mut) {
        for name in [
            "uuid",
            "history_uuid",
            "creation_date",
            "creation_date_string",
            "provided_name",
            "version",
            "resize",
            "shrink",
            "split",
            "verified_before_close",
        ] {
            index.shift_remove(name);
        }
        let mut nothing_left_to_route = false;
        if let Some(routing) = index.get_mut("routing").and_then(Value::as_object_mut) {
            if let Some(allocation) = routing.get_mut("allocation").and_then(Value::as_object_mut) {
                allocation.shift_remove("initial_recovery");
                if allocation.is_empty() {
                    routing.shift_remove("allocation");
                }
            }
            nothing_left_to_route = routing.is_empty();
        }
        if nothing_left_to_route {
            index.shift_remove("routing");
        }
    }
    settings
}

fn create_index_request(name: &str, index: &Value) -> String {
    let part = |key: &str| index.get(key).cloned().unwrap_or_else(|| json!({}));
    let body = json!({
        "settings": creatable_settings(&part("settings")),
        "mappings": part("mappings"),
        "aliases": part("aliases"),
    });
    format!("PUT /{}\n{}\n", percent_encode(name), pretty(&body))
}

fn alias_request(alias: &str, reply: &Value) -> String {
    let actions: Vec<Value> = reply
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(index, content)| {
            let mut action = json!({ "index": index, "alias": alias });
            let options = content.get("aliases")?.get(alias)?.as_object()?;
            if let Some(action) = action.as_object_mut() {
                for (name, value) in options {
                    action.insert(name.clone(), value.clone());
                }
            }
            Some(json!({ "add": action }))
        })
        .collect();
    format!(
        "POST /_aliases\n{}\n",
        pretty(&json!({ "actions": actions }))
    )
}

fn chunks_of_names(names: &[String]) -> Vec<Vec<String>> {
    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut length = 0;
    for name in names {
        let name = percent_encode(name);
        if chunks.is_empty() || length + name.len() + 1 > MAX_NAMES_IN_PATH_BYTES {
            chunks.push(Vec::new());
            length = 0;
        }
        length += name.len() + 1;
        if let Some(chunk) = chunks.last_mut() {
            chunk.push(name);
        }
    }
    chunks
}

#[async_trait]
impl DbProvider for ElasticsearchProvider {
    async fn ping(&self) -> Result<()> {
        let reply = self.call(Method::GET, "/", None, None).await?;
        if reply.status == StatusCode::FORBIDDEN {
            return Ok(());
        }
        reply.into_json("Ping")?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(vec![DatabaseInfo {
            name: self.server.cluster_name.clone(),
        }])
    }

    async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
        Ok(self.resolve("*").await?.into_tables())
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

    async fn describe_table(&self, _database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let reply = self
            .call_json(
                Method::GET,
                &format!("/{}/_mapping", percent_encode(table)),
                None,
                None,
            )
            .await
            .with_context(|| format!("Failed to read the mapping of {table}"))?;
        Ok(mapping_columns(
            reply
                .as_object()
                .into_iter()
                .flat_map(Map::values)
                .filter_map(|index| index.get("mappings")),
        ))
    }

    async fn describe_database(
        &self,
        _database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let names = self.resolve("*").await?;
        let behind: HashMap<&str, &Vec<String>> = names
            .aliases
            .iter()
            .chain(&names.data_streams)
            .map(|(name, members)| (name.as_str(), members))
            .collect();

        let mut mappings: HashMap<String, Value> = HashMap::new();
        for chunk in chunks_of_names(tables) {
            let path = format!("/{}/_mapping?ignore_unavailable=true", chunk.join(","));
            let reply = self
                .call_json(Method::GET, &path, None, None)
                .await
                .context("Failed to read the mappings")?;
            if let Value::Object(indices) = reply {
                for (index, mut content) in indices {
                    if let Some(mapping) = content.get_mut("mappings") {
                        mappings.insert(index, mapping.take());
                    }
                }
            }
        }

        let mut columns = HashMap::new();
        for table in tables {
            let found: Vec<&Value> = match (mappings.get(table), behind.get(table.as_str())) {
                (Some(mapping), _) => vec![mapping],
                (None, Some(members)) => members
                    .iter()
                    .filter_map(|member| mappings.get(member))
                    .collect(),
                (None, None) => continue,
            };
            columns.insert(table.clone(), mapping_columns(found));
        }
        Ok(columns)
    }

    async fn execute_query(&self, _database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(&parse_query_text(sql)?).await
    }

    async fn execute_read_only(&self, _database: &str, query: &str) -> Result<QueryResult> {
        let mut query = parse_query_text(query)?;
        query.check_read_only(|path| self.url(path))?;
        self.run_for_the_grid(&query).await
    }

    async fn execute_query_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream_text(&parse_query_text(sql)?, sink).await
    }

    async fn execute_guarded_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let mut query = parse_query_text(sql)?;
        query.check_read_only(|path| self.url(path))?;
        self.stream_text(&query, sink).await
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// There is no session to end here, so both kinds of request do the same.
    /// The work is found among the server's tasks by the id its request carried.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let Some(running) = self.statements.cancel() else {
            return Ok(Interrupted::NothingRunning);
        };
        let deadline = Instant::now() + HOW_LONG_TO_LOOK_FOR_THE_STATEMENT;
        loop {
            let tasks = tokio::time::timeout(CONTROL_TIMEOUT, self.tasks_of(&running.tag))
                .await
                .context("Timed out looking for the running query")?
                .context("Failed to look for the running query")?;
            if !tasks.is_empty() {
                for task in tasks {
                    tokio::time::timeout(CONTROL_TIMEOUT, self.cancel_task(&task))
                        .await
                        .context("Timed out asking the server to stop the query")?
                        .context("The server refused to stop the query")?;
                }
                return Ok(Interrupted::Requested);
            }
            if self.statements.running().as_ref() != Some(&running) || Instant::now() >= deadline {
                return Ok(Interrupted::NothingRunning);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
        let path = percent_encode(table);
        match self.resolve_exact(table).await? {
            NameKind::Index => {
                let reply = self
                    .call_json(Method::GET, &format!("/{path}"), None, None)
                    .await?;
                let index = reply
                    .get(table)
                    .with_context(|| format!("The server did not describe {table}"))?;
                Ok(create_index_request(table, index))
            }
            NameKind::Alias => {
                let reply = self
                    .call_json(Method::GET, &format!("/_alias/{path}"), None, None)
                    .await?;
                Ok(alias_request(table, &reply))
            }
            NameKind::DataStream => {
                let reply = self
                    .call_json(Method::GET, &format!("/_data_stream/{path}"), None, None)
                    .await?;
                let mut text = String::new();
                // A data stream takes its settings and mapping from the template
                // whose pattern matches its name.
                if let Some(template) = reply
                    .get("data_streams")
                    .and_then(|streams| streams.get(0))
                    .and_then(|stream| stream.get("template"))
                    .and_then(Value::as_str)
                {
                    let template_path = format!("/_index_template/{}", percent_encode(template));
                    let definition = self
                        .call_json(Method::GET, &template_path, None, None)
                        .await?;
                    if let Some(definition) = definition
                        .get("index_templates")
                        .and_then(|templates| templates.get(0))
                        .and_then(|found| found.get("index_template"))
                    {
                        text = format!("PUT {template_path}\n{}\n\n", pretty(definition));
                    }
                }
                Ok(format!("{text}PUT /_data_stream/{path}\n"))
            }
        }
    }

    async fn get_database_ddl(&self, _database: &str) -> Result<String> {
        Ok(format!(
            "# An {} cluster has no request that creates it.\n",
            self.server.product
        ))
    }

    async fn truncate_table(&self, _database: &str, table: &str) -> Result<()> {
        if self.resolve_exact(table).await? == NameKind::Alias {
            anyhow::bail!(
                "`{table}` is an alias; empty the indices behind it by their own names instead"
            );
        }
        let reply = self
            .call_json(
                Method::POST,
                &format!("/{}/_delete_by_query?refresh=true", percent_encode(table)),
                Some(&json!({ "query": { "match_all": {} } })),
                None,
            )
            .await
            .with_context(|| format!("Failed to delete the documents of {table}"))?;
        let has_failures = reply
            .get("failures")
            .and_then(Value::as_array)
            .is_some_and(|failures| !failures.is_empty());
        if has_failures || reply.get("canceled").is_some() {
            anyhow::bail!("Not every document of {table} was deleted: {reply}");
        }
        Ok(())
    }

    async fn drop_table(&self, _database: &str, table: &str) -> Result<()> {
        let path = match self.resolve_exact(table).await? {
            NameKind::Index => format!("/{}", percent_encode(table)),
            NameKind::DataStream => format!("/_data_stream/{}", percent_encode(table)),
            NameKind::Alias => anyhow::bail!(
                "`{table}` is an alias, and dropping it would not say which index is meant; remove it with `DELETE /index/_alias/{table}`"
            ),
        };
        self.call_json(Method::DELETE, &path, None, None)
            .await
            .with_context(|| format!("Failed to delete {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, _database: &str, _old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!(
            "{} cannot rename an index. Copy it with `POST /_reindex` or `POST /index/_clone/new_name` and delete the old one, or give it an alias",
            self.server.product
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(text: &str) -> Vec<ConsoleRequest> {
        match parse_query_text(text).expect("the text parses") {
            QueryText::Requests(requests) => requests,
            other => panic!("expected requests, got {other:?}"),
        }
    }

    fn url_of(path: &str) -> Result<Url> {
        Ok(Url::parse(&format!("http://localhost:9200{path}"))?)
    }

    fn read_only(text: &str) -> Result<()> {
        parse_query_text(text)?.check_read_only(url_of)
    }

    fn cells(row: &[Option<String>]) -> Vec<&str> {
        row.iter()
            .map(|cell| cell.as_deref().unwrap_or("NULL"))
            .collect()
    }

    #[test]
    fn a_request_with_a_body_is_read() {
        let found = requests("GET /books/_search?size=3\n{\n  \"query\": {\"match_all\": {}}\n}\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].method, Method::GET);
        assert_eq!(found[0].path, "books/_search");
        assert_eq!(found[0].target(), "/books/_search?size=3");
        let (content_type, body) = found[0]
            .payload()
            .expect("one body")
            .expect("there is a body");
        assert_eq!(content_type, JSON_CONTENT);
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("JSON"),
            json!({ "query": { "match_all": {} } })
        );
    }

    #[test]
    fn several_requests_with_comments_between_them_are_read_apart() {
        let found = requests(
            "# first\nGET _cat/indices\n\n// second\nPOST books/_doc # inline\n{\"a\": 1} /* tail */\n\ndelete /books\n",
        );
        let labels: Vec<String> = found.iter().map(ConsoleRequest::label).collect();
        assert_eq!(
            labels,
            vec!["GET /_cat/indices", "POST /books/_doc", "DELETE /books"]
        );
        assert_eq!(found[1].documents, vec!["{\"a\": 1}"]);
        assert!(found[0].documents.is_empty());
    }

    #[test]
    fn a_method_word_inside_a_string_does_not_start_a_request() {
        let found = requests(
            "POST /notes/_doc\n{\"text\": \"\"\"\nDELETE /notes\nhe said \"hi\"\n\"\"\", \"n\": \"# {\"}\n",
        );
        assert_eq!(found.len(), 1);
        let body: Value = serde_json::from_str(&found[0].documents[0]).expect("JSON");
        assert_eq!(body["text"], "\nDELETE /notes\nhe said \"hi\"\n");
        assert_eq!(body["n"], "# {");
    }

    #[test]
    fn a_bulk_body_is_sent_one_document_per_line() {
        let found = requests(
            "POST /_bulk\n{\"index\": {\"_index\": \"a\"}}\n{\n  \"x\": 1\n}\n{\"delete\": {\"_index\": \"a\", \"_id\": \"1\"}}\n",
        );
        let (content_type, body) = found[0].payload().expect("a list").expect("a body");
        assert_eq!(content_type, NDJSON_CONTENT);
        assert_eq!(body.lines().count(), 3);
        assert!(body.ends_with('\n'));
        for line in body.lines() {
            serde_json::from_str::<Value>(line).expect("each line is a document");
        }
    }

    #[test]
    fn two_bodies_for_a_request_that_takes_one_are_an_error() {
        let found = requests("POST /a/_search\n{}\n{}\n");
        assert!(found[0].payload().is_err());
    }

    #[test]
    fn a_broken_body_is_reported_with_its_request() {
        for text in [
            "GET /a/_search\n{\"query\": \n\nGET /b/_search",
            "GET /a/_search\n{\"query\": \"open}\n",
            "GET /a/_search\n{\"a\": 1,}\n",
        ] {
            assert!(parse_query_text(text).is_err(), "{text}");
        }
        let error = parse_query_text("GET /a/_search\n{\"a\": 1,}").expect_err("a stray comma");
        assert!(format!("{error:#}").contains("/a/_search"), "{error:#}");
    }

    #[test]
    fn a_path_cannot_point_at_another_server() {
        assert!(parse_query_text("GET http://example.com/_search").is_err());
        let found = requests("GET //example.com/_search");
        let url = url_of(&found[0].target()).expect("a URL");
        assert_eq!(url.host_str(), Some("localhost"));
        assert_eq!(url.path(), "/example.com/_search");
    }

    #[test]
    fn text_after_the_path_is_an_error_that_says_what_to_do() {
        let error = parse_query_text("GET /a/_search?q=one two").expect_err("a space in the path");
        assert!(error.to_string().contains("%20"));
    }

    #[test]
    fn the_language_is_found_from_the_text() {
        let kind = |text: &str| match parse_query_text(text) {
            Ok(QueryText::Requests(_)) => "requests",
            Ok(QueryText::Sql(_)) => "sql",
            Ok(QueryText::Esql(_)) => "esql",
            Ok(QueryText::Ppl(_)) => "ppl",
            Err(_) => "error",
        };
        for (text, expected) in [
            ("get /a/_search", "requests"),
            ("HEAD /a", "requests"),
            ("SELECT * FROM a", "sql"),
            ("/* ApplicationName=Zed */ select 1", "sql"),
            ("-- note\nDESCRIBE a", "sql"),
            ("SHOW TABLES", "sql"),
            ("SHOW INFO", "esql"),
            ("FROM a | LIMIT 5", "esql"),
            ("from a", "esql"),
            ("ROW x = 1", "esql"),
            ("TS metrics | STATS max(cpu)", "esql"),
            ("source = a | head 5", "ppl"),
            ("source=a", "ppl"),
            ("search source=a", "ppl"),
            ("explain source=a", "ppl"),
            ("EXPLAIN SELECT 1", "sql"),
            ("DELETE FROM a WHERE x = 1", "error"),
            ("DELETE FROM\na", "error"),
            ("INSERT INTO a VALUES (1)", "error"),
            ("", "error"),
            ("# only a comment", "error"),
        ] {
            assert_eq!(kind(text), expected, "{text}");
        }
        assert_eq!(
            parse_query_text("SELECT 1 ;\n").expect("SQL"),
            QueryText::Sql("SELECT 1".to_string())
        );
    }

    #[test]
    fn reads_pass_the_read_only_check() {
        for text in [
            "GET /",
            "GET /_cat/indices?v",
            "HEAD /books",
            "GET /books/_doc/1",
            "GET /books/_mapping",
            "POST /books/_search\n{\"query\": {\"match_all\": {}}}",
            "POST /_all/_search",
            "POST _msearch\n{}\n{\"size\": 1}",
            "POST /books/_count",
            "POST /books/_field_caps?fields=*",
            "POST /books/_explain/1\n{\"query\": {\"match_all\": {}}}",
            "POST /books/_validate/query",
            "POST /_analyze\n{\"text\": \"a b\"}",
            "POST /_sql?format=txt\n{\"query\": \"SELECT 1\"}",
            "POST /_sql\n{\"cursor\": \"abc\"}",
            "POST /_query\n{\"query\": \"FROM a\"}",
            "POST /_plugins/_sql\n{\"query\": \"SELECT 1\"}",
            "POST /_plugins/_ppl\n{\"query\": \"source=a | head 1\"}",
            "GET /a/_search\nGET /b/_search",
            "SELECT * FROM \"logs-2026\" WHERE a = 'DELETE'",
            "SHOW TABLES",
            "FROM a | KEEP b",
            "source=a | where b = 'ml' | stats count() by c",
        ] {
            if let Err(error) = read_only(text) {
                panic!("{text}: {error:#}");
            }
        }
    }

    #[test]
    fn writes_and_ways_around_the_check_are_refused() {
        for text in [
            "PUT /books",
            "DELETE /books",
            "PATCH /books",
            "POST /books/_doc\n{}",
            "POST /books/_doc/_search\n{}",
            "POST /books/_create/_search\n{}",
            "POST /_doc/_search\n{}",
            "POST /books/_update/1\n{}",
            "POST /_bulk\n{\"delete\": {\"_index\": \"a\", \"_id\": \"1\"}}",
            "POST /books/_delete_by_query\n{}",
            "POST /books/_update_by_query",
            "POST /_reindex\n{}",
            "POST /books/_mapping\n{}",
            "POST /books/_close",
            "POST /_aliases\n{}",
            "POST /books/_search/point_in_time?keep_alive=1m",
            "POST /_query/async\n{\"query\": \"FROM a\"}",
            "POST /_search/../books/_delete_by_query\n{}",
            "POST /_search/%2e%2e/books/_delete_by_query\n{}",
            "POST /_search/%252e%252e/books/_delete_by_query\n{}",
            "POST /books%2F_delete_by_query%3F/_search\n{}",
            "POST /books%252F_doc/_search\n{}",
            "POST /books/_doc%2F1/_search\n{}",
            "POST //books//_doc//_search\n{}",
            "GET /books/_refresh",
            "GET /_flush",
            "GET /books/%5Frefresh",
            "GET /books/%255Frefresh",
            "GET /books%2F_flush",
            "GET /books/_reload_search_analyzers",
            "POST /_plugins/_sql\n{\"query\": \"DELETE FROM a\"}",
            "POST /_plugins/_sql\n{\"query\": \"SELECT 1; DELETE FROM a\"}",
            "POST /_plugins/_sql?source=%7B%7D&source_content_type=application/json",
            "POST /_plugins/_sql\n{\"query\": [\"DELETE FROM a\"]}",
            "POST /_plugins/_sql\n{\"query\": \"-- a\\rDELETE FROM a WHERE b IN (\\nSELECT 1)\"}",
            "POST /_plugins/_sql",
            "POST /_plugins/_ppl\n{\"query\": \"source=a | ml action='train' algorithm='kmeans'\"}",
            "POST /_sql\n{\"query\": \"SELECT 1\", \"keep_on_completion\": true}",
            "GET /a/_search\nDELETE /a",
            "source=a /* ' */ | ml action='train'",
            "source=a | where b = '\\' | ml x='",
            "rest '/_cat/indices'",
        ] {
            match read_only(text) {
                Ok(()) => panic!("passed: {text}"),
                Err(error) => assert!(
                    crate::read_only::is_refusal(&error) || parse_query_text(text).is_err(),
                    "{text}: {error:#}"
                ),
            }
        }
    }

    #[test]
    fn what_was_checked_is_what_is_sent_when_a_key_is_written_twice() {
        let mut query = parse_query_text(
            "POST /_plugins/_sql\n{\"query\": \"DELETE FROM a\", \"query\": \"SELECT 1\"}",
        )
        .expect("it parses");
        query.check_read_only(url_of).expect("the last one reads");
        let QueryText::Requests(requests) = query else {
            panic!("expected requests");
        };
        assert_eq!(requests[0].documents, vec!["{\"query\":\"SELECT 1\"}"]);
    }

    #[test]
    fn hits_become_rows_with_flat_columns_in_a_stable_order() {
        let table = reply_table(
            json!({
                "took": 1,
                "timed_out": false,
                "_shards": { "total": 1, "successful": 1, "skipped": 0, "failed": 0 },
                "hits": {
                    "total": { "value": 2, "relation": "eq" },
                    "max_score": 1.5,
                    "hits": [
                        { "_index": "books", "_id": "1", "_score": 1.5, "sort": [3],
                          "_source": { "title": "Dune", "author": { "name": "Frank", "born": 1920 },
                                       "tags": ["a", "b"], "empty": {} } },
                        { "_index": "books", "_id": "2", "_score": null,
                          "_source": { "pages": 12.5, "title": null } }
                    ]
                }
            }),
            false,
            500,
        );
        assert_eq!(
            table.columns,
            vec![
                "_index",
                "_id",
                "_score",
                "title",
                "author.name",
                "author.born",
                "tags",
                "empty",
                "pages"
            ]
        );
        assert_eq!(
            cells(&table.rows[0]),
            vec![
                "books",
                "1",
                "1.5",
                "Dune",
                "Frank",
                "1920",
                "[\"a\",\"b\"]",
                "{}",
                "NULL"
            ]
        );
        assert_eq!(
            cells(&table.rows[1]),
            vec![
                "books", "2", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL", "12.5"
            ]
        );
        let raw = table.raw_documents.expect("hits keep their JSON");
        assert_eq!(raw.len(), 2);
        assert!(raw[0].contains("\"title\": \"Dune\""));
    }

    #[test]
    fn a_result_is_cut_at_the_cap() {
        let hits: Vec<Value> = (0..20)
            .map(|number| json!({ "_index": "a", "_id": number.to_string(), "_source": {} }))
            .collect();
        let table = reply_table(json!({ "hits": { "hits": hits } }), false, 5);
        assert_eq!(table.rows.len(), 5);
        assert_eq!(table.raw_documents.map(|raw| raw.len()), Some(5));
    }

    #[test]
    fn an_empty_search_keeps_its_columns_and_a_count_shows_the_total() {
        let empty = reply_table(
            json!({ "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] } }),
            false,
            500,
        );
        assert_eq!(empty.columns, vec!["_index", "_id", "_score"]);
        assert!(empty.rows.is_empty());

        let counted = reply_table(
            json!({ "hits": { "total": { "value": 7, "relation": "eq" }, "hits": [] } }),
            false,
            500,
        );
        assert_eq!(counted.columns, vec!["total.value", "total.relation"]);
        assert_eq!(cells(&counted.rows[0]), vec!["7", "eq"]);
    }

    #[test]
    fn nested_buckets_become_one_row_each() {
        let table = reply_table(
            json!({
                "hits": { "total": { "value": 3, "relation": "eq" }, "hits": [] },
                "aggregations": {
                    "oldest": { "value": 0.0, "value_as_string": "1970-01-01" },
                    "by_author": {
                        "doc_count_error_upper_bound": 0,
                        "sum_other_doc_count": 0,
                        "buckets": [
                            { "key": "Ann", "doc_count": 2,
                              "price": { "min": 1.0, "max": 2.0 },
                              "by_year": { "buckets": [
                                  { "key": 0, "key_as_string": "1970", "doc_count": 1 },
                                  { "key": 1, "key_as_string": "1971", "doc_count": 1 }
                              ] } },
                            { "key": "Bob", "doc_count": 1,
                              "price": { "min": 5.0, "max": 5.0 },
                              "by_year": { "buckets": [] } }
                        ]
                    }
                }
            }),
            false,
            500,
        );
        assert_eq!(
            table.columns,
            vec![
                "oldest",
                "by_author",
                "by_author.doc_count",
                "price.min",
                "price.max",
                "by_year",
                "by_year.doc_count"
            ]
        );
        let rows: Vec<Vec<&str>> = table.rows.iter().map(|row| cells(row)).collect();
        assert_eq!(
            rows,
            vec![
                vec!["1970-01-01", "Ann", "2", "1.0", "2.0", "1970", "1"],
                vec!["1970-01-01", "Ann", "2", "1.0", "2.0", "1971", "1"],
                vec!["1970-01-01", "Bob", "1", "5.0", "5.0", "NULL", "NULL"],
            ]
        );
    }

    #[test]
    fn keyed_composite_and_single_buckets_are_read() {
        let table = reply_table(
            json!({ "aggregations": {
                "expensive": { "doc_count": 4, "average": { "value": 9.5 } },
                "ranges": { "buckets": { "low": { "to": 5.0, "doc_count": 1 } } },
                "pairs": { "after_key": { "a": "x" }, "buckets": [
                    { "key": { "a": "x", "b": 1 }, "doc_count": 2 }
                ] }
            } }),
            false,
            500,
        );
        assert_eq!(
            table.columns,
            vec![
                "expensive.doc_count",
                "average",
                "ranges",
                "ranges.doc_count",
                "pairs.a",
                "pairs.b",
                "pairs.doc_count"
            ]
        );
        assert_eq!(table.rows.len(), 3);
        assert_eq!(cells(&table.rows[0])[..2], ["4", "9.5"]);
        assert_eq!(cells(&table.rows[1])[2..4], ["low", "1"]);
        assert_eq!(cells(&table.rows[2])[4..], ["x", "1", "2"]);
    }

    #[test]
    fn hits_and_aggregations_together_are_both_kept() {
        let table = reply_table(
            json!({
                "hits": { "hits": [{ "_index": "a", "_id": "1", "_score": 1.0, "_source": { "x": 1 } }] },
                "aggregations": { "total": { "value": 3 } }
            }),
            false,
            500,
        );
        assert_eq!(
            table.columns,
            vec![PART_COLUMN, "total", "_index", "_id", "_score", "x"]
        );
        assert_eq!(cells(&table.rows[0])[..2], ["aggregations", "3"]);
        assert_eq!(cells(&table.rows[1])[0], "hits");
    }

    #[test]
    fn sql_replies_of_both_servers_become_tables() {
        let page = SqlPage::from_reply(
            json!({
                "columns": [{ "name": "author", "type": "text" }, { "name": "pages", "type": "short" }],
                "rows": [["Dan", 482], [null, 1]],
                "cursor": "abc"
            }),
            false,
        )
        .expect("a page");
        assert_eq!(page.columns, vec!["author", "pages"]);
        assert_eq!(cells(&page.rows[0]), vec!["Dan", "482"]);
        assert_eq!(cells(&page.rows[1]), vec!["NULL", "1"]);
        assert_eq!(page.cursor.as_deref(), Some("abc"));

        let page = SqlPage::from_reply(
            json!({
                "schema": [{ "name": "count(*)", "alias": "n", "type": "integer" }],
                "datarows": [[3]], "total": 1, "size": 1, "status": 200
            }),
            false,
        )
        .expect("a page");
        assert_eq!(page.columns, vec!["n"]);
        assert_eq!(cells(&page.rows[0]), vec!["3"]);

        let next = SqlPage::from_reply(json!({ "rows": [["Ann", 1]] }), false).expect("a page");
        assert_eq!(next.rows.len(), 1);
        assert_eq!(next.cursor, None);
    }

    #[test]
    fn esql_replies_become_tables_by_rows_and_by_columns() {
        let columns = json!([{ "name": "a", "type": "long" }, { "name": "b", "type": "keyword" }]);
        let by_rows = reply_table(
            json!({ "took": 3, "is_partial": false, "columns": columns, "values": [[1, "x"], [2, ["y", "z"]]] }),
            false,
            500,
        );
        assert_eq!(cells(&by_rows.rows[1]), vec!["2", "[\"y\",\"z\"]"]);
        let by_columns = reply_table(
            json!({ "columns": columns, "values": [[1, 2, 3], ["x", "y", null]] }),
            true,
            500,
        );
        assert_eq!(by_columns.rows.len(), 3);
        assert_eq!(cells(&by_columns.rows[2]), vec!["3", "NULL"]);
    }

    #[test]
    fn other_replies_become_a_table_or_one_cell() {
        let cat = reply_table(
            json!([{ "index": "a", "docs.count": "1" }, { "index": "b", "docs.count": null }]),
            false,
            500,
        );
        assert_eq!(cat.columns, vec!["index", "docs.count"]);
        assert_eq!(cells(&cat.rows[1]), vec!["b", "NULL"]);

        let count = reply_table(
            json!({ "count": 5, "_shards": { "total": 1, "failed": 0 } }),
            false,
            500,
        );
        assert_eq!(count.columns, vec!["count"]);

        let tokens = reply_table(
            json!({ "tokens": [{ "token": "a", "position": 0 }, { "token": "b", "position": 1 }] }),
            false,
            500,
        );
        assert_eq!(tokens.columns, vec!["token", "position"]);
        assert_eq!(tokens.rows.len(), 2);

        let mapping = reply_table(
            json!({ "a": { "mappings": { "properties": { "x": { "type": "long" } } } } }),
            false,
            500,
        );
        assert_eq!(mapping.columns, vec![WHOLE_REPLY_COLUMN]);
        assert_eq!(mapping.rows.len(), 1);

        assert_eq!(reply_table(json!([]), false, 500).rows.len(), 0);
        assert_eq!(reply_table(json!("text"), false, 500).rows.len(), 1);
        assert_eq!(reply_table(json!([1, 2]), false, 500).rows.len(), 1);
    }

    #[test]
    fn a_single_document_and_a_missing_one_are_rows() {
        let found = reply_table(
            json!({ "_index": "a", "_id": "1", "_version": 2, "found": true, "_source": { "x": { "y": 1 } } }),
            false,
            500,
        );
        assert_eq!(
            found.columns,
            vec!["_index", "_id", "_version", "found", "x.y"]
        );
        let missing = reply_table(
            json!({ "_index": "a", "_id": "9", "found": false }),
            false,
            500,
        );
        assert_eq!(cells(&missing.rows[0]), vec!["a", "9", "false"]);
    }

    #[test]
    fn writes_say_how_many_documents_they_touched() {
        let bulk = reply_table(
            json!({ "took": 1, "errors": true, "items": [
                { "index": { "_index": "a", "_id": "1", "status": 201, "result": "created" } },
                { "create": { "_index": "a", "_id": "1", "status": 409,
                              "error": { "type": "version_conflict_engine_exception", "reason": "exists" } } }
            ] }),
            false,
            500,
        );
        assert_eq!(bulk.rows_affected, Some(1));
        assert_eq!(bulk.rows.len(), 2);
        assert!(bulk.columns.contains(&"error.reason".to_string()));

        let by_query = reply_table(
            json!({ "took": 5, "timed_out": false, "total": 3, "deleted": 3, "batches": 1,
                    "retries": { "bulk": 0, "search": 0 }, "failures": [] }),
            false,
            500,
        );
        assert_eq!(by_query.rows_affected, Some(3));
        assert_eq!(by_query.rows.len(), 1);

        let one = reply_table(
            json!({ "_index": "a", "_id": "1", "result": "updated", "_shards": { "failed": 0 } }),
            false,
            500,
        );
        assert_eq!(one.rows_affected, Some(1));
    }

    #[test]
    fn several_searches_in_one_reply_are_told_apart() {
        let table = reply_table(
            json!({ "took": 1, "responses": [
                { "hits": { "hits": [{ "_index": "a", "_id": "1", "_score": 1.0, "_source": { "x": 1 } }] }, "status": 200 },
                { "error": { "type": "index_not_found_exception", "reason": "no such index [b]" }, "status": 404 }
            ] }),
            false,
            500,
        );
        assert_eq!(table.columns[0], RESPONSE_COLUMN);
        assert_eq!(table.rows.len(), 2);
        let last = cells(&table.rows[1]);
        assert_eq!(last[0], "2");
        assert!(last.contains(&"index_not_found_exception: no such index [b]"));
    }

    #[test]
    fn text_replies_become_rows() {
        let table = text_table(
            "health index docs\ngreen  a     1\nred    b     2\n",
            true,
            500,
        );
        assert_eq!(table.columns, vec!["health", "index", "docs"]);
        assert_eq!(cells(&table.rows[1]), vec!["red", "b", "2"]);

        let table = text_table("=^.^=\n/_cat/allocation\n", false, 500);
        assert_eq!(table.columns, vec![WHOLE_REPLY_COLUMN]);
        assert_eq!(table.rows.len(), 2);
    }

    #[test]
    fn an_error_is_told_with_its_cause() {
        let error = json!({
            "root_cause": [{ "type": "parsing_exception", "reason": "unknown query [mach]" }],
            "type": "search_phase_execution_exception",
            "reason": "all shards failed",
            "caused_by": { "type": "named_object_not_found_exception", "reason": "unknown field" }
        });
        assert_eq!(
            describe_error(&error),
            "search_phase_execution_exception: all shards failed; parsing_exception: unknown query [mach]; named_object_not_found_exception: unknown field"
        );
        assert_eq!(describe_error(&json!("plain")), "plain");
        assert_eq!(
            describe_error(
                &json!({ "reason": "Invalid SQL query", "details": "at line 1", "type": "SyntaxCheckException" })
            ),
            "SyntaxCheckException: Invalid SQL query; at line 1"
        );
    }

    #[test]
    fn the_server_is_told_from_its_root_reply() {
        let open_search = ServerInfo::from_root_reply(&json!({
            "cluster_name": "logs",
            "version": { "distribution": "opensearch", "number": "3.3.2" },
            "tagline": "The OpenSearch Project: https://opensearch.org/"
        }))
        .expect("it is a server");
        assert_eq!(open_search.product, Product::OpenSearch);
        assert_eq!(open_search.version, (3, 3));
        assert!(open_search.pages_with_a_point_in_time());

        let elasticsearch = ServerInfo::from_root_reply(&json!({
            "cluster_name": "docker-cluster",
            "version": { "number": "9.5.9", "build_flavor": "default" },
            "tagline": "You Know, for Search"
        }))
        .expect("it is a server");
        assert_eq!(elasticsearch.product, Product::Elasticsearch);

        assert!(ServerInfo::from_root_reply(&json!({ "hello": "world" })).is_err());
    }

    #[test]
    fn a_mapping_becomes_flat_fields() {
        let first = json!({ "properties": {
            "title": { "type": "text", "fields": { "keyword": { "type": "keyword" } } },
            "author": { "properties": { "name": { "type": "keyword", "null_value": "unknown" } } },
            "comments": { "type": "nested", "properties": { "at": { "type": "date", "format": "epoch_millis" } } },
            "writer": { "type": "alias", "path": "author.name" },
            "blob": { "type": "object", "enabled": false }
        }, "runtime": { "day": { "type": "keyword" } } });
        let second = json!({ "properties": { "title": { "type": "keyword" } } });
        let columns = mapping_columns([&first, &second]);
        let described: Vec<(&str, &str, &str)> = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.extra.as_str(),
                )
            })
            .collect();
        assert_eq!(
            described,
            vec![
                ("title", "text | keyword", ""),
                ("title.keyword", "keyword", "multi-field of title"),
                ("author.name", "keyword", ""),
                ("comments", "nested", ""),
                ("comments.at", "date", "format epoch_millis"),
                ("writer", "alias", "alias of author.name"),
                ("blob", "object", ""),
                ("day", "keyword", "runtime field"),
            ]
        );
        assert_eq!(columns[2].default_value.as_deref(), Some("unknown"));
    }

    #[test]
    fn names_are_listed_without_the_hidden_ones() {
        let names = ResolvedNames::from_reply(&json!({
            "indices": [
                { "name": "books", "aliases": ["library"], "attributes": ["open"] },
                { "name": ".kibana_1", "attributes": ["open"] }
            ],
            "aliases": [{ "name": "library", "indices": ["books"] }],
            "data_streams": [{ "name": "logs", "backing_indices": [".ds-logs-1"], "timestamp_field": "@timestamp" }]
        }));
        assert_eq!(names.kind_of("library"), Some(NameKind::Alias));
        assert_eq!(names.kind_of("logs"), Some(NameKind::DataStream));
        assert_eq!(names.kind_of("book"), None);
        let tables = names.into_tables();
        let listed: Vec<(&str, bool)> = tables
            .iter()
            .map(|table| (table.name.as_str(), matches!(table.kind, TableKind::View)))
            .collect();
        assert_eq!(
            listed,
            vec![("books", false), ("library", true), ("logs", false)]
        );
    }

    #[test]
    fn only_an_exact_name_can_be_dropped_or_emptied() {
        for name in ["books", "logs-2026.12.22", ".hidden", "книги"] {
            assert!(check_exact_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            "*",
            "books*",
            "a,b",
            "_all",
            "-books",
            "..",
            "<logs-{now/d}>",
            "a/b",
            "a?b",
            "remote:books",
            "a b",
            "%2A",
        ] {
            assert!(check_exact_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_created_index_can_be_written_back() {
        let request = create_index_request(
            "books",
            &json!({
                "aliases": { "library": {} },
                "mappings": { "properties": { "title": { "type": "text" } } },
                "settings": { "index": {
                    "number_of_shards": "1", "uuid": "x", "creation_date": "1", "provided_name": "books",
                    "version": { "created": "8" },
                    "routing": { "allocation": { "initial_recovery": { "_id": "n" } } }
                } }
            }),
        );
        let found = requests(&request);
        assert_eq!(found[0].label(), "PUT /books");
        assert_eq!(
            Value::Object(found[0].body_object().expect("a body")),
            json!({
                "settings": { "index": { "number_of_shards": "1" } },
                "mappings": { "properties": { "title": { "type": "text" } } },
                "aliases": { "library": {} }
            })
        );
    }

    #[test]
    fn a_plain_search_can_be_paged_and_others_cannot() {
        let paged = |text: &str| {
            let found = requests(text);
            PagedSearch::from_request(&found[0], &url_of(&found[0].target()).expect("a URL"))
        };
        let search = paged("GET /a/_search?size=30\n{\"query\": {\"match\": {\"x\": 1}}}")
            .expect("it can be paged");
        assert_eq!(search.limit, Some(30));
        assert!(search.parameters.is_empty());
        let body = search.point_in_time_body("id", 10, Some(&json!([1, 2])));
        assert_eq!(
            body["sort"],
            json!([{ "_score": "desc" }, { "_shard_doc": "asc" }])
        );
        assert_eq!(body["search_after"], json!([1, 2]));
        assert_eq!(body["size"], 10);

        let sorted = paged("POST /_search\n{\"sort\": \"day\", \"size\": 5}").expect("paged");
        assert_eq!(sorted.limit, Some(5));
        assert_eq!(
            sorted.sort_with_a_tiebreaker(),
            json!(["day", { "_shard_doc": "asc" }])
        );
        let routed = paged("GET /a/_search?routing=one%20two").expect("paged");
        assert_eq!(
            routed.scroll_path(),
            "/a/_search?scroll=5m&routing=one%20two"
        );
        assert_eq!(routed.scroll_body(7)["sort"], json!(["_doc"]));

        for text in [
            "GET /a/_search\n{\"aggs\": {}}",
            "GET /a/_search\n{\"from\": 10}",
            "GET /a/_search\n{\"size\": 0}",
            "GET /a/_search?scroll=1m",
            "GET /a/_count",
            "PUT /a/_search",
        ] {
            assert_eq!(paged(text), None, "{text}");
        }
    }

    #[test]
    fn wide_documents_get_smaller_pages() {
        assert_eq!(next_page_size(1000, 1000), STREAM_PAGE_ROWS);
        assert_eq!(next_page_size(1024 * 1024 * 100, 100), 16);
        assert_eq!(next_page_size(u64::MAX, 1), MIN_STREAM_PAGE_ROWS);
    }

    #[test]
    fn only_the_top_task_of_this_query_is_cancelled() {
        let reply = json!({ "tasks": [
            { "node": "n1", "id": 5, "cancellable": true, "headers": { "X-Opaque-Id": "tag-1" } },
            { "node": "n2", "id": 6, "cancellable": true, "parent_task_id": "n1:5", "headers": { "X-Opaque-Id": "tag-1" } },
            { "node": "n1", "id": 7, "cancellable": true, "headers": { "X-Opaque-Id": "tag-10" } },
            { "node": "n1", "id": 8, "cancellable": false, "headers": { "X-Opaque-Id": "tag-1" } },
            { "node": "n1", "id": 9, "cancellable": true, "headers": {} }
        ] });
        assert_eq!(tasks_with_tag(&reply, "tag-1"), vec!["n1:5"]);
        assert!(tasks_with_tag(&reply, "tag-2").is_empty());
    }

    #[test]
    fn credentials_follow_what_is_filled_in() {
        let with = |username: &str, password: &str| {
            Credentials::from_config(&ConnectionConfig {
                username: username.to_string(),
                password: password.to_string(),
                ..ConnectionConfig::default()
            })
            .expect("the credentials are usable")
        };
        assert!(matches!(with("", ""), Credentials::Anonymous));
        assert!(matches!(
            with("elastic", "secret"),
            Credentials::Basic { .. }
        ));
        match with("", "a2V5") {
            Credentials::ApiKey(value) => {
                assert_eq!(value.to_str().expect("text"), "ApiKey a2V5");
                assert!(value.is_sensitive());
            }
            _ => panic!("expected an API key"),
        }
    }
}

/// Tests of the exchange with a server, against one that answers from a closure.
#[cfg(test)]
mod exchange_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Debug, Clone)]
    struct Received {
        line: String,
        head: String,
        body: String,
    }

    impl Received {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or_default()
        }
    }

    /// `None` holds the request open, and the closure is asked again.
    type Answer = dyn Fn(&Received) -> Option<(u16, Value)> + Send + Sync;

    async fn serve(answer: Arc<Answer>) -> (ConnectionConfig, Arc<Mutex<Vec<Received>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let port = listener.local_addr().expect("an address").port();
        let log = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let log = log.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(answer_one(stream, answer.clone(), log.clone()));
                }
            }
        });
        let config = ConnectionConfig {
            driver: DatabaseDriver::Elasticsearch,
            host: "127.0.0.1".to_string(),
            port,
            username: String::new(),
            password: String::new(),
            ..ConnectionConfig::default()
        };
        (config, log)
    }

    async fn answer_one(
        mut stream: TcpStream,
        answer: Arc<Answer>,
        log: Arc<Mutex<Vec<Received>>>,
    ) {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        let received = loop {
            let count = stream.read(&mut buffer).await.unwrap_or(0);
            if count == 0 {
                return;
            }
            bytes.extend_from_slice(&buffer[..count]);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= length {
                let line = head.lines().next().unwrap_or_default();
                break Received {
                    line: line.trim_end_matches(" HTTP/1.1").to_string(),
                    head: head.to_ascii_lowercase(),
                    body: body.to_string(),
                };
            }
        };
        log.lock().expect("the log").push(received.clone());
        let (status, reply) = loop {
            if let Some(answered) = answer(&received) {
                break answered;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let reply = reply.to_string();
        let response = format!(
            "HTTP/1.1 {status} Status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        // The client may have gone away on purpose, which is not a failure here.
        stream.write_all(response.as_bytes()).await.ok();
    }

    fn root(distribution: Option<&str>, number: &str) -> Value {
        json!({
            "cluster_name": "test-cluster",
            "version": { "number": number, "distribution": distribution }
        })
    }

    fn hits(from: usize, count: usize) -> Value {
        let hits: Vec<Value> = (from..from + count)
            .map(|number| {
                json!({ "_index": "a", "_id": number.to_string(), "_score": null,
                        "_source": { "n": number }, "sort": [number] })
            })
            .collect();
        json!({ "timed_out": false, "_shards": { "failed": 0 }, "hits": { "hits": hits } })
    }

    fn lines(log: &Arc<Mutex<Vec<Received>>>) -> Vec<String> {
        log.lock()
            .expect("the log")
            .iter()
            .map(|received| received.line.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_search_is_streamed_through_a_point_in_time_to_the_end() {
        let (config, log) = serve(Arc::new(|received: &Received| {
            Some(match received.line.as_str() {
                "GET /" => (200, root(None, "9.5.9")),
                "POST /a/_pit?keep_alive=5m" => (200, json!({ "id": "pit-1" })),
                "POST /_search" => {
                    let body = received.json();
                    let start = body["search_after"][0]
                        .as_u64()
                        .map_or(0, |last| last as usize + 1);
                    let size = body["size"].as_u64().unwrap_or(0) as usize;
                    let mut page = hits(start, size.min(1500 - start));
                    page["pit_id"] = json!(format!("pit-{start}"));
                    if start > 0 {
                        page["hits"]["hits"][0]["_source"]["late"] = json!("seen");
                    }
                    (200, page)
                }
                "DELETE /_pit" => (200, json!({ "succeeded": true })),
                other => (400, json!({ "error": format!("unexpected {other}") })),
            })
        }))
        .await;
        let provider = ElasticsearchProvider::connect(&config)
            .await
            .expect("it connects");
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "GET /a/_search", &mut sink)
            .await
            .expect("it streams");

        assert_eq!(count, 1500);
        assert_eq!(sink.rows.len(), 1500);
        assert_eq!(
            sink.columns,
            vec!["_index", "_id", "_score", "n", OTHER_FIELDS_COLUMN]
        );
        let ids: HashSet<Option<String>> = sink.rows.iter().map(|row| row[1].clone()).collect();
        assert_eq!(ids.len(), 1500, "no document twice and none left out");
        assert_eq!(sink.rows[1000][4].as_deref(), Some("{\"late\":\"seen\"}"));

        let log = log.lock().expect("the log");
        let last = log.last().expect("requests were made");
        assert_eq!(last.line, "DELETE /_pit");
        assert_eq!(
            last.json(),
            json!({ "id": "pit-1000" }),
            "the latest id is closed"
        );
        assert!(
            log.iter()
                .filter(|received| received.line == "POST /_search")
                .all(|received| received.head.contains("x-opaque-id: zed-run-"))
        );
    }

    #[tokio::test]
    async fn an_older_server_is_read_with_a_scroll() {
        let pages = Arc::new(AtomicUsize::new(0));
        let (config, log) = serve(Arc::new({
            let pages = pages.clone();
            move |received: &Received| {
                let page = |from: usize, count: usize| {
                    pages.fetch_add(1, Ordering::SeqCst);
                    let mut page = hits(from, count);
                    page["_scroll_id"] = json!("scroll-1");
                    (200, page)
                };
                Some(match received.line.as_str() {
                    "GET /" => (200, root(Some("opensearch"), "2.19.9")),
                    "POST /a/_search?scroll=5m" => page(0, 1000),
                    "POST /_search/scroll" => page(1000, 3),
                    "DELETE /_search/scroll" => (200, json!({ "succeeded": true })),
                    other => (400, json!({ "error": format!("unexpected {other}") })),
                })
            }
        }))
        .await;
        let provider = ElasticsearchProvider::connect(&config)
            .await
            .expect("it connects");
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "GET /a/_search", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 1003);
        assert_eq!(pages.load(Ordering::SeqCst), 2);
        assert_eq!(
            lines(&log).last().map(String::as_str),
            Some("DELETE /_search/scroll")
        );
    }

    #[tokio::test]
    async fn a_page_with_failed_shards_fails_the_export_and_still_closes_it() {
        let (config, log) = serve(Arc::new(|received: &Received| {
            Some(match received.line.as_str() {
                "GET /" => (200, root(None, "9.5.9")),
                "POST /a/_pit?keep_alive=5m" => (200, json!({ "id": "pit-1" })),
                "POST /_search" => {
                    let mut page = hits(0, 3);
                    page["_shards"] = json!({ "failed": 1, "failures": [
                        { "reason": { "type": "circuit_breaking_exception", "reason": "too large" } }
                    ] });
                    (200, page)
                }
                _ => (200, json!({ "succeeded": true })),
            })
        }))
        .await;
        let provider = ElasticsearchProvider::connect(&config)
            .await
            .expect("it connects");
        let error = provider
            .execute_query_streaming("", "GET /a/_search", &mut CollectedRows::default())
            .await
            .expect_err("part of the data is missing");
        assert!(format!("{error:#}").contains("too large"), "{error:#}");
        assert_eq!(lines(&log).last().map(String::as_str), Some("DELETE /_pit"));
    }

    #[tokio::test]
    async fn sql_is_paged_up_to_the_cap_and_its_cursor_is_closed() {
        let (config, log) = serve(Arc::new(|received: &Received| {
            let rows = |from: usize| -> Vec<Value> {
                (from..from + 300).map(|number| json!([number])).collect()
            };
            Some(match received.line.as_str() {
                "GET /" => (200, root(None, "9.5.9")),
                "POST /_sql?format=json" if received.json().get("cursor").is_none() => (
                    200,
                    json!({ "columns": [{ "name": "n" }], "rows": rows(0), "cursor": "c1" }),
                ),
                "POST /_sql?format=json" => (200, json!({ "rows": rows(300), "cursor": "c2" })),
                _ => (200, json!({ "succeeded": true })),
            })
        }))
        .await;
        let provider = ElasticsearchProvider::connect(&config)
            .await
            .expect("it connects");
        let result = provider
            .execute_query("", "SELECT n FROM a")
            .await
            .expect("it runs");
        assert_eq!(result.columns, vec!["n"]);
        assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
        let log = log.lock().expect("the log");
        let last = log.last().expect("requests were made");
        assert_eq!(last.line, "POST /_sql/close");
        assert_eq!(last.json(), json!({ "cursor": "c2" }));
    }

    #[tokio::test]
    async fn a_running_search_is_cancelled_by_its_opaque_id() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let tag = Arc::new(Mutex::new(String::new()));
        let (config, log) = serve(Arc::new({
            let cancelled = cancelled.clone();
            move |received: &Received| match received.line.as_str() {
                "GET /" => Some((200, root(None, "9.5.9"))),
                "GET /a/_search" => {
                    let found = received
                        .head
                        .lines()
                        .find_map(|line| line.strip_prefix("x-opaque-id: "))
                        .unwrap_or_default();
                    *tag.lock().expect("the tag") = found.to_string();
                    cancelled.load(Ordering::SeqCst).then(|| {
                        (
                            400,
                            json!({ "error": { "type": "task_cancelled_exception", "reason": "task cancelled" } }),
                        )
                    })
                }
                "GET /_tasks?group_by=none" => {
                    let tag = tag.lock().expect("the tag").clone();
                    Some((
                        200,
                        json!({ "tasks": [
                            { "node": "n", "id": 4, "cancellable": true, "headers": { "X-Opaque-Id": "other" } },
                            { "node": "n", "id": 5, "cancellable": true, "headers": { "X-Opaque-Id": tag } }
                        ] }),
                    ))
                }
                "POST /_tasks/n%3A5/_cancel" => {
                    cancelled.store(true, Ordering::SeqCst);
                    Some((200, json!({ "nodes": {} })))
                }
                other => Some((400, json!({ "error": format!("unexpected {other}") }))),
            }
        }))
        .await;
        let provider = Arc::new(
            ElasticsearchProvider::connect(&config)
                .await
                .expect("it connects"),
        );
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("nothing to do"),
            Interrupted::NothingRunning
        );
        let search = tokio::spawn({
            let provider = provider.clone();
            async move { provider.execute_query("", "GET /a/_search").await }
        });
        for _ in 0..200 {
            if lines(&log).iter().any(|line| line == "GET /a/_search") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("the request is sent"),
            Interrupted::Requested
        );
        let error = tokio::time::timeout(Duration::from_secs(10), search)
            .await
            .expect("it ends soon")
            .expect("the task ran")
            .expect_err("a cancelled search is an error");
        assert!(crate::interrupt::is_interruption(&error), "{error:#}");
        assert!(!lines(&log).iter().any(|line| line.contains("n%3A4")));
    }

    #[tokio::test]
    async fn a_refused_request_never_reaches_the_server() {
        let (config, log) = serve(Arc::new(|_: &Received| Some((200, root(None, "9.5.9"))))).await;
        let provider = ElasticsearchProvider::connect(&config)
            .await
            .expect("it connects");
        let error = provider
            .execute_read_only("", "GET /a/_search\n\nDELETE /a")
            .await
            .expect_err("a delete writes");
        assert!(crate::read_only::is_refusal(&error), "{error:#}");
        for name in ["*", "_all", "a,b"] {
            assert!(provider.drop_table("", name).await.is_err());
            assert!(provider.truncate_table("", name).await.is_err());
        }
        assert_eq!(lines(&log), vec!["GET /"]);
    }
}

/// Integration tests against real servers.
///
/// Set ELASTICSEARCH_TEST_URL and OPENSEARCH_TEST_URL, for example
/// `http://localhost:9200` or `https://user:password@localhost:9200`, then use
/// `cargo test -p db_client -- --include-ignored` to execute.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::connection::SslMode;
    use std::sync::Arc;
    use std::time::Duration;
    use uuid::Uuid;

    const DOCUMENTS: usize = 1200;

    async fn provider_from_env(
        driver: DatabaseDriver,
        variable: &str,
    ) -> Arc<ElasticsearchProvider> {
        let url = std::env::var(variable)
            .unwrap_or_else(|_| panic!("{variable} env var required for integration tests"));
        let url = Url::parse(&url).expect("the variable is a URL");
        let config = ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            driver,
            host: url.host_str().unwrap_or("localhost").to_string(),
            port: url.port().unwrap_or(9200),
            username: percent_decode(url.username()),
            password: percent_decode(url.password().unwrap_or_default()),
            ssl_mode: if url.scheme() == "https" {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            auto_connect: false,
            ..ConnectionConfig::default()
        };
        Arc::new(
            ElasticsearchProvider::connect(&config)
                .await
                .expect("Failed to connect"),
        )
    }

    async fn elasticsearch() -> Arc<ElasticsearchProvider> {
        provider_from_env(DatabaseDriver::Elasticsearch, "ELASTICSEARCH_TEST_URL").await
    }

    async fn opensearch() -> Arc<ElasticsearchProvider> {
        provider_from_env(DatabaseDriver::OpenSearch, "OPENSEARCH_TEST_URL").await
    }

    /// Runs `body` against a fresh index of documents, dropping it afterward.
    /// The body returns its findings as an error, so the index goes either way.
    async fn with_scratch_index<F, Fut>(provider: Arc<ElasticsearchProvider>, body: F)
    where
        F: FnOnce(Arc<ElasticsearchProvider>, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let index = format!("zdbt_{}", Uuid::new_v4().simple());
        provider
            .execute_query(
                "",
                &format!(
                    "PUT /{index}\n{{\"settings\": {{\"number_of_shards\": 2, \"number_of_replicas\": 0}}, \"mappings\": {{\"properties\": {{\"n\": {{\"type\": \"integer\"}}, \"kind\": {{\"type\": \"keyword\"}}, \"title\": {{\"type\": \"text\", \"fields\": {{\"raw\": {{\"type\": \"keyword\"}}}}}}, \"author\": {{\"properties\": {{\"name\": {{\"type\": \"keyword\"}}}}}}}}}}, \"aliases\": {{\"{index}_alias\": {{}}}}}}"
                ),
            )
            .await
            .expect("Failed to create the scratch index");
        let outcome = async {
            let mut bulk = "POST /_bulk?refresh=true\n".to_string();
            for number in 0..DOCUMENTS {
                let kind = if number % 2 == 0 { "even" } else { "odd" };
                bulk.push_str(&format!(
                    "{{\"index\": {{\"_index\": \"{index}\", \"_id\": \"{number}\"}}}}\n{{\"n\": {number}, \"kind\": \"{kind}\", \"title\": \"book {number}\", \"author\": {{\"name\": \"Ann\"}}}}\n"
                ));
            }
            let written = provider.execute_query("", &bulk).await?;
            anyhow::ensure!(written.rows_affected == DOCUMENTS as u64, "{written:?}");
            body(provider.clone(), index.clone()).await
        }
        .await;
        provider
            .drop_table("", &index)
            .await
            .expect("Failed to clean up the scratch index");
        outcome.expect("Test assertions failed");
    }

    async fn check_the_tree(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        provider.ping().await?;
        anyhow::ensure!(provider.list_databases().await?.len() == 1);
        let tables = provider.list_tables("").await?;
        let kind_of = |name: &str| {
            tables
                .iter()
                .find(|table| table.name == name)
                .map(|table| matches!(table.kind, TableKind::View))
        };
        let alias = format!("{index}_alias");
        anyhow::ensure!(kind_of(&index) == Some(false), "{tables:?}");
        anyhow::ensure!(kind_of(&alias) == Some(true), "{tables:?}");
        anyhow::ensure!(!tables.iter().any(|table| table.name.starts_with('.')));

        let columns: Vec<String> = provider
            .describe_table("", &index)
            .await?
            .into_iter()
            .map(|column| column.name)
            .collect();
        for name in ["n", "kind", "title", "title.raw", "author.name"] {
            anyhow::ensure!(
                columns.iter().any(|column| column == name),
                "{name}: {columns:?}"
            );
        }
        let described = provider
            .describe_database("", &[index.clone(), alias.clone(), "zdbt_absent".into()])
            .await?;
        anyhow::ensure!(described.len() == 2, "{described:?}");
        anyhow::ensure!(described.get(&alias).map(Vec::len) == Some(columns.len()));

        let ddl = provider.get_table_ddl("", &index).await?;
        let copy = format!("{index}_copy");
        let ddl = ddl.replacen(&format!("PUT /{index}"), &format!("PUT /{copy}"), 1);
        provider
            .execute_query("", &ddl)
            .await
            .context("the DDL runs")?;
        provider.drop_table("", &copy).await?;
        anyhow::ensure!(provider.drop_table("", &alias).await.is_err());
        anyhow::ensure!(provider.rename_table("", &index, "other").await.is_err());
        Ok(())
    }

    async fn check_the_queries(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        let found = provider
            .execute_read_only(
                "",
                &format!("GET /{index}/_search\n{{\"query\": {{\"term\": {{\"n\": 7}}}}}}"),
            )
            .await?;
        anyhow::ensure!(found.rows.len() == 1, "{found:?}");
        let title = found.columns.iter().position(|column| column == "title");
        anyhow::ensure!(
            title.and_then(|place| found.rows[0][place].as_deref()) == Some("book 7"),
            "{found:?}"
        );

        let grouped = provider
            .execute_read_only(
                "",
                &format!(
                    "POST /{index}/_search\n{{\"size\": 0, \"aggs\": {{\"kinds\": {{\"terms\": {{\"field\": \"kind\"}}, \"aggs\": {{\"top\": {{\"max\": {{\"field\": \"n\"}}}}}}}}}}}}"
                ),
            )
            .await?;
        anyhow::ensure!(
            grouped.columns == ["kinds", "kinds.doc_count", "top"],
            "{grouped:?}"
        );
        anyhow::ensure!(grouped.rows.len() == 2, "{grouped:?}");

        let capped = provider
            .execute_query("", &format!("GET /{index}/_search?size=1000"))
            .await?;
        anyhow::ensure!(capped.rows.len() == MAX_RESULT_ROWS);

        let cat = provider
            .execute_read_only("", &format!("GET /_cat/indices/{index}?v"))
            .await?;
        anyhow::ensure!(
            cat.columns.iter().any(|column| column == "index"),
            "{cat:?}"
        );

        let both = provider
            .execute_read_only(
                "",
                &format!("GET /{index}/_count\n\nGET /{index}/_doc/absent"),
            )
            .await?;
        anyhow::ensure!(both.rows.len() == 2, "{both:?}");

        let error = provider
            .execute_query("", "GET /zdbt_absent/_search")
            .await
            .err()
            .context("a missing index is an error")?;
        anyhow::ensure!(format!("{error:#}").contains("no such index"), "{error:#}");
        Ok(())
    }

    async fn check_sql(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        let result = provider
            .execute_read_only("", &format!("SELECT n, kind FROM {index} WHERE n < 3"))
            .await?;
        anyhow::ensure!(result.columns == ["n", "kind"], "{result:?}");
        anyhow::ensure!(result.rows.len() == 3, "{result:?}");

        let capped = provider
            .execute_query("", &format!("SELECT n FROM {index}"))
            .await?;
        anyhow::ensure!(capped.rows.len() == MAX_RESULT_ROWS);

        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", &format!("SELECT n FROM {index}"), &mut sink)
            .await?;
        anyhow::ensure!(count == DOCUMENTS as u64, "{count}");
        Ok(())
    }

    async fn check_streaming(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        for text in [
            format!("GET /{index}/_search"),
            format!("GET /{index}/_search\n{{\"sort\": [\"kind\"]}}"),
            format!("GET /{index}/_search?q=author.name:Ann"),
        ] {
            let mut sink = CollectedRows::default();
            let count = provider
                .execute_query_streaming("", &text, &mut sink)
                .await
                .with_context(|| text.clone())?;
            let ids: HashSet<Option<String>> = sink.rows.iter().map(|row| row[1].clone()).collect();
            anyhow::ensure!(count == DOCUMENTS as u64, "{text}: {count}");
            anyhow::ensure!(ids.len() == DOCUMENTS, "{text}: {}", ids.len());
        }
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", &format!("GET /{index}/_search?size=1100"), &mut sink)
            .await?;
        anyhow::ensure!(count == 1100, "an explicit size is kept, got {count}");
        Ok(())
    }

    async fn check_truncate(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        anyhow::ensure!(
            provider
                .truncate_table("", &format!("{index}_alias"))
                .await
                .is_err()
        );
        provider.truncate_table("", &index).await?;
        let left = provider
            .execute_query("", &format!("GET /{index}/_count"))
            .await?;
        anyhow::ensure!(left.rows == [[Some("0".to_string())]], "{left:?}");
        Ok(())
    }

    /// One document a second makes work that lasts, on any machine.
    async fn check_interrupt(provider: Arc<ElasticsearchProvider>, index: String) -> Result<()> {
        let running = tokio::spawn({
            let provider = provider.clone();
            async move {
                provider
                    .execute_query(
                        "",
                        &format!(
                            "POST /{index}/_update_by_query?scroll_size=1&requests_per_second=1"
                        ),
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let interrupted = provider.interrupt(Interrupt::Statement).await?;
        anyhow::ensure!(interrupted == Interrupted::Requested, "{interrupted:?}");
        let error = tokio::time::timeout(Duration::from_secs(20), running)
            .await
            .context("the work ended soon after")??
            .err()
            .context("stopped work is an error")?;
        anyhow::ensure!(crate::interrupt::is_interruption(&error), "{error:#}");
        provider.ping().await
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_lists_and_describes_indices() {
        with_scratch_index(elasticsearch().await, check_the_tree).await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_runs_console_requests() {
        with_scratch_index(elasticsearch().await, check_the_queries).await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_runs_and_pages_sql() {
        with_scratch_index(elasticsearch().await, check_sql).await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_runs_esql() {
        with_scratch_index(elasticsearch().await, |provider, index| async move {
            let result = provider
                .execute_read_only("", &format!("FROM {index} | WHERE n < 3 | KEEP n | SORT n"))
                .await?;
            anyhow::ensure!(result.columns == ["n"], "{result:?}");
            anyhow::ensure!(result.rows.len() == 3, "{result:?}");
            anyhow::ensure!(
                provider
                    .execute_query("", &format!("source={index}"))
                    .await
                    .is_err()
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_streams_every_document_once() {
        with_scratch_index(elasticsearch().await, check_streaming).await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_truncates_an_index() {
        with_scratch_index(elasticsearch().await, check_truncate).await;
    }

    #[tokio::test]
    #[ignore]
    async fn elasticsearch_running_work_is_stopped_from_outside() {
        with_scratch_index(elasticsearch().await, check_interrupt).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_lists_and_describes_indices() {
        with_scratch_index(opensearch().await, check_the_tree).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_runs_console_requests() {
        with_scratch_index(opensearch().await, check_the_queries).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_runs_and_pages_sql() {
        with_scratch_index(opensearch().await, check_sql).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_runs_ppl() {
        with_scratch_index(opensearch().await, |provider, index| async move {
            let result = provider
                .execute_read_only("", &format!("source={index} | where n < 3 | fields n"))
                .await?;
            anyhow::ensure!(result.columns == ["n"], "{result:?}");
            anyhow::ensure!(result.rows.len() == 3, "{result:?}");
            anyhow::ensure!(
                provider
                    .execute_query("", &format!("FROM {index}"))
                    .await
                    .is_err()
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_streams_every_document_once() {
        with_scratch_index(opensearch().await, check_streaming).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_truncates_an_index() {
        with_scratch_index(opensearch().await, check_truncate).await;
    }

    #[tokio::test]
    #[ignore]
    async fn opensearch_running_work_is_stopped_from_outside() {
        with_scratch_index(opensearch().await, check_interrupt).await;
    }
}
