use std::collections::HashMap;
use std::ops::ControlFlow;
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::ConnectionConfig;
use crate::document_rows::{DocumentStream, Fields, TableBuilder};
use crate::http_api::{base_url, build_client, percent_encode};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};

const VERSION_HEADER: &str = "x-influxdb-version";
/// The server's own database, about itself.
const INTERNAL_DATABASE: &str = "_internal";
/// The schema that holds the tables people write to, in version 3.
const USER_SCHEMA: &str = "iox";

const PAGE_ROWS: usize = 1000;
/// The most of one line of a reply that is kept; a line is one chunk of rows.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

const MEASUREMENT_COLUMN: &str = "_measurement";

/// The server's generations differ in the language they are asked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    /// InfluxQL at `/query`. Version 2 has it too, for databases that are mapped
    /// to its buckets.
    One,
    Two,
    /// SQL and InfluxQL at `/api/v3`.
    Three,
}

impl Generation {
    /// `1.8.10`, `v2.7.1`, `3.8.0`
    fn of_version(version: &str) -> Self {
        let digits = version.trim_start_matches(|character: char| !character.is_ascii_digit());
        match digits.split('.').next() {
            Some("2") => Self::Two,
            Some("0" | "1") | None => Self::One,
            Some(major) if major.parse::<u32>().is_ok() => Self::Three,
            Some(_) => Self::One,
        }
    }
}

/// How a request proves who sends it. Tokens go by different names in the two
/// generations that have them.
fn authorization(username: &str, password: &str, generation: Generation) -> Option<String> {
    if password.is_empty() && (username.is_empty() || generation != Generation::One) {
        return None;
    }
    let basic = || {
        use base64::Engine as _;
        let pair = format!("{username}:{password}");
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(pair)
        )
    };
    Some(match generation {
        Generation::Three => format!("Bearer {password}"),
        Generation::Two if username.is_empty() => format!("Token {password}"),
        Generation::One | Generation::Two => basic(),
    })
}

pub struct InfluxDbProvider {
    client: reqwest::Client,
    base_url: String,
    username: String,
    password: String,
    generation: Generation,
    default_database: String,
}

/// One row, with the name of the measurement it is from and its tags in front.
type Row = Fields;

impl InfluxDbProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut provider = Self {
            client: build_client(config)?,
            base_url: base_url(config),
            username: config.username.trim().to_string(),
            password: config.password.trim().to_string(),
            generation: Generation::Three,
            default_database: config.database.clone().unwrap_or_default(),
        };
        provider.generation = provider
            .discover_generation()
            .await
            .context("Failed to connect to InfluxDB")?;
        // Only version 3 asks for a key to be pinged with.
        provider
            .list_databases()
            .await
            .context("Failed to connect to InfluxDB")?;
        Ok(provider)
    }

    async fn discover_generation(&self) -> Result<Generation> {
        let response = self.send(self.request(Method::GET, "/ping")?).await?;
        let version = response
            .headers()
            .get(VERSION_HEADER)
            .and_then(|version| version.to_str().ok());
        match version {
            Some(version) => Ok(Generation::of_version(version)),
            None => anyhow::bail!("the server did not say which version of InfluxDB it is"),
        }
    }

    fn request(&self, method: Method, path: &str) -> Result<reqwest::RequestBuilder> {
        let url = Url::parse(&format!("{}{path}", self.base_url))
            .with_context(|| format!("`{path}` is not a valid path"))?;
        let mut request = self.client.request(method, url);
        if let Some(value) = authorization(&self.username, &self.password, self.generation) {
            let mut value = HeaderValue::from_str(&value)
                .context("The token has characters that cannot be sent in a header")?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        Ok(request)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = request
            .send()
            .await
            .context("HTTP request to InfluxDB failed")?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response
            .text()
            .await
            .context("Failed to read the reply of InfluxDB")?;
        anyhow::bail!("InfluxDB answered with {status}: {}", error_text(&body))
    }

    fn database_or_default<'a>(&'a self, database: &'a str) -> &'a str {
        if database.is_empty() {
            &self.default_database
        } else {
            database
        }
    }

    fn query_request(&self, database: &str, query: &str) -> Result<reqwest::RequestBuilder> {
        let database = self.database_or_default(database);
        if self.generation == Generation::Three {
            let path = if is_influxql_only(query) {
                "/api/v3/query_influxql"
            } else {
                "/api/v3/query_sql"
            };
            let body = json!({ "db": database, "q": query, "format": "jsonl" });
            return Ok(self
                .request(Method::POST, path)?
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string()));
        }
        let path = format!(
            "/query?chunked=true&chunk_size={PAGE_ROWS}&db={}",
            percent_encode(database)
        );
        Ok(self
            .request(Method::POST, &path)?
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(format!("q={}", percent_encode(query))))
    }

    /// Hands the rows on as they arrive, a line of the reply at a time, until
    /// `receive` has enough. Going away then makes the server drop the query.
    async fn run(
        &self,
        database: &str,
        query: &str,
        receive: &mut (dyn FnMut(Vec<Row>) -> Result<ControlFlow<()>> + Send),
    ) -> Result<()> {
        let mut response = self.send(self.query_request(database, query)?).await?;
        let mut pending: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Failed to read the reply of InfluxDB")?
        {
            pending.extend_from_slice(&chunk);
            let Some(end) = pending.iter().rposition(|byte| *byte == b'\n') else {
                if pending.len() > MAX_LINE_BYTES {
                    anyhow::bail!("A line of the reply is too long");
                }
                continue;
            };
            let rest = pending.split_off(end + 1);
            let lines = std::mem::replace(&mut pending, rest);
            if receive(self.rows_of(&lines)?)?.is_break() {
                return Ok(());
            }
        }
        receive(self.rows_of(&pending)?).map(|_| ())
    }

    fn rows_of(&self, lines: &[u8]) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for line in lines
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        {
            let line: Value =
                serde_json::from_slice(line).context("The reply of InfluxDB is not JSON")?;
            if self.generation == Generation::Three {
                match line {
                    Value::Object(row) => rows.push(row.into_iter().collect()),
                    other => anyhow::bail!("InfluxDB sent a row that is not an object: {other}"),
                }
            } else {
                rows.extend(influxql_rows(line)?);
            }
        }
        Ok(rows)
    }

    async fn all_rows(&self, database: &str, query: &str) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        self.run(database, query, &mut |page| {
            rows.extend(page);
            Ok(ControlFlow::Continue(()))
        })
        .await?;
        Ok(rows)
    }

    async fn run_for_the_grid(&self, database: &str, query: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let query = query.trim().trim_end_matches(';');
        // A write has to be read to its end, or it may be dropped half-way.
        let may_stop = read_only::check_sql(query, Language::InfluxDb).is_ok();
        let mut rows: Vec<Row> = Vec::new();
        self.run(database, query, &mut |page| {
            let missing = MAX_RESULT_ROWS - rows.len();
            rows.extend(page.into_iter().take(missing));
            Ok(if may_stop && rows.len() >= MAX_RESULT_ROWS {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })
        .await?;
        if let Some(measurement) = only_measurement(&rows) {
            rows = without_measurement(rows, &measurement);
        }
        let mut table = TableBuilder::default();
        for row in rows {
            table.push(row);
        }
        let (columns, rows) = table.finish();
        Ok(QueryResult {
            rows_affected: rows.len() as u64,
            columns,
            rows,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// The fields and tags of the measurements that `from` leaves: all of them, or
    /// one.
    async fn influxql_columns(
        &self,
        database: &str,
        from: &str,
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let fields = self
            .all_rows(database, &format!("SHOW FIELD KEYS{from}"))
            .await
            .context("Failed to list the fields")?;
        let tags = self
            .all_rows(database, &format!("SHOW TAG KEYS{from}"))
            .await
            .context("Failed to list the tags")?;
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for (row, kind) in tags
            .iter()
            .map(|row| (row, "tag"))
            .chain(fields.iter().map(|row| (row, "field")))
        {
            let name = text(row, if kind == "tag" { "tagKey" } else { "fieldKey" });
            let measurement = columns
                .entry(text(row, MEASUREMENT_COLUMN).to_string())
                .or_insert_with(|| vec![column("time", "timestamp", false, "")]);
            let data_type = if kind == "tag" {
                "string"
            } else {
                text(row, "fieldType")
            };
            measurement.push(column(name, data_type, true, kind));
        }
        Ok(columns)
    }

    async fn sql_columns(
        &self,
        database: &str,
        condition: &str,
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let rows = self
            .all_rows(
                database,
                &format!(
                    "SELECT table_name, column_name, data_type, is_nullable FROM information_schema.columns WHERE table_schema = '{USER_SCHEMA}'{condition} ORDER BY table_name, ordinal_position"
                ),
            )
            .await
            .context("Failed to list the columns")?;
        let mut columns: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
        for row in &rows {
            let data_type = text(row, "data_type");
            columns
                .entry(text(row, "table_name").to_string())
                .or_default()
                .push(column(
                    text(row, "column_name"),
                    data_type,
                    text(row, "is_nullable") != "NO",
                    // The server keeps each tag as a dictionary of its values.
                    if data_type.starts_with("Dictionary") {
                        "tag"
                    } else {
                        ""
                    },
                ));
        }
        Ok(columns)
    }
}

fn column(name: &str, data_type: &str, is_nullable: bool, extra: &str) -> ColumnInfo {
    ColumnInfo {
        name: name.to_string(),
        data_type: data_type.to_string(),
        is_nullable,
        column_key: None,
        default_value: None,
        extra: extra.to_string(),
    }
}

fn text<'a>(row: &'a [(String, Value)], name: &str) -> &'a str {
    row.iter()
        .find(|(found, _)| found == name)
        .and_then(|(_, value)| value.as_str())
        .unwrap_or_default()
}

fn quoted(name: &str) -> String {
    // InfluxQL has a backslash inside the quotes where SQL doubles the quote.
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

fn error_text(body: &str) -> String {
    let reply = serde_json::from_str::<Value>(body).ok();
    let told = reply.as_ref().and_then(|reply| {
        reply
            .get("error")
            .or_else(|| reply.get("message"))
            .and_then(Value::as_str)
    });
    let shown = told.unwrap_or_else(|| body.trim());
    if shown.is_empty() {
        return "the server gave no reason".to_string();
    }
    shown.chars().take(500).collect()
}

/// Statements that version 3 takes in InfluxQL only.
fn is_influxql_only(query: &str) -> bool {
    let mut words = query.split_whitespace().map(str::to_ascii_uppercase);
    words.next().as_deref() == Some("SHOW")
        && matches!(
            words.next().as_deref(),
            Some("MEASUREMENTS" | "TAG" | "FIELD" | "SERIES" | "RETENTION" | "DATABASES")
        )
}

/// The rows of one chunk of an InfluxQL reply. Each belongs to a series: the
/// measurement and, where the query groups by them, the values of the tags.
fn influxql_rows(mut reply: Value) -> Result<Vec<Row>> {
    if let Some(error) = reply.get("error").and_then(Value::as_str) {
        anyhow::bail!("{error}");
    }
    let mut rows = Vec::new();
    for result in taken_list(&mut reply, "results") {
        let mut result = result;
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            anyhow::bail!("{error}");
        }
        for mut series in taken_list(&mut result, "series") {
            let mut heading = Row::new();
            if let Some(name) = series.get("name").and_then(Value::as_str) {
                heading.push((MEASUREMENT_COLUMN.to_string(), name.into()));
            }
            if let Some(Value::Object(tags)) = series.get_mut("tags").map(Value::take) {
                heading.extend(tags);
            }
            let columns: Vec<String> = taken_list(&mut series, "columns")
                .iter()
                .map(|column| column.as_str().unwrap_or_default().to_string())
                .collect();
            for values in taken_list(&mut series, "values") {
                let Value::Array(values) = values else {
                    continue;
                };
                let mut row = heading.clone();
                row.extend(columns.iter().cloned().zip(values));
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

fn taken_list(object: &mut Value, name: &str) -> Vec<Value> {
    match object.get_mut(name).map(Value::take) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    }
}

/// The measurement that all of the rows are from, if it is one.
fn only_measurement(rows: &[Row]) -> Option<String> {
    let mut names = rows.iter().map(|row| text(row, MEASUREMENT_COLUMN));
    let first = names.next()?;
    names.all(|name| name == first).then(|| first.to_string())
}

/// Leaves out the name of the measurement that the query says already.
fn without_measurement(mut rows: Vec<Row>, measurement: &str) -> Vec<Row> {
    for row in &mut rows {
        row.retain(|(name, value)| {
            name != MEASUREMENT_COLUMN || value.as_str() != Some(measurement)
        });
    }
    rows
}

/// `[{"iox::database": "a"}]`, `["a"]` or `{"databases": ["a"]}`: the
/// description of the interface and the server do not agree.
fn database_names(reply: Value) -> Vec<String> {
    let entries = match reply {
        Value::Array(entries) => entries,
        Value::Object(mut reply) => match reply.remove("databases") {
            Some(Value::Array(entries)) => entries,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            Value::String(name) => Some(name),
            Value::Object(entry) => first_text(entry),
            _ => None,
        })
        .collect()
}

fn first_text(entry: Map<String, Value>) -> Option<String> {
    entry.into_iter().find_map(|(_, value)| match value {
        Value::String(name) => Some(name),
        _ => None,
    })
}

#[async_trait]
impl DbProvider for InfluxDbProvider {
    async fn ping(&self) -> Result<()> {
        self.send(self.request(Method::GET, "/ping")?).await?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let names = if self.generation == Generation::Three {
            let reply = self
                .send(self.request(Method::GET, "/api/v3/configure/database?format=json")?)
                .await
                .context("Failed to list the databases")?
                .text()
                .await
                .context("Failed to read the reply of InfluxDB")?;
            database_names(serde_json::from_str(&reply).context("The reply is not JSON")?)
        } else {
            self.all_rows("", "SHOW DATABASES")
                .await
                .context("Failed to list the databases")?
                .iter()
                .map(|row| text(row, "name").to_string())
                .collect()
        };
        Ok(names
            .into_iter()
            .filter(|name| name != INTERNAL_DATABASE)
            .map(|name| DatabaseInfo { name })
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let (query, name) = if self.generation == Generation::Three {
            (
                format!(
                    "SELECT table_name FROM information_schema.tables WHERE table_schema = '{USER_SCHEMA}' ORDER BY table_name"
                ),
                "table_name",
            )
        } else {
            ("SHOW MEASUREMENTS".to_string(), "name")
        };
        Ok(self
            .all_rows(database, &query)
            .await
            .context("Failed to list the measurements")?
            .iter()
            .map(|row| TableInfo {
                name: text(row, name).to_string(),
                kind: TableKind::Table,
            })
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let mut columns = if self.generation == Generation::Three {
            // This is SQL and not InfluxQL, so a backslash is only a backslash.
            let name = format!("'{}'", table.replace('\'', "''"));
            self.sql_columns(database, &format!(" AND table_name = {name}"))
                .await
        } else {
            self.influxql_columns(database, &format!(" FROM {}", quoted(table)))
                .await
        }
        .with_context(|| format!("Failed to describe {table}"))?;
        Ok(columns.remove(table).unwrap_or_default())
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let mut columns = if self.generation == Generation::Three {
            self.sql_columns(database, "").await?
        } else {
            self.influxql_columns(database, "").await?
        };
        columns.retain(|table, _| tables.contains(table));
        Ok(columns)
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(database, sql)
            .await
            .context("Query execution failed")
    }

    /// The text is the whole guard here: the server has no mode in which it would
    /// refuse a write, short of a token that may not.
    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::InfluxDb)?;
        self.run_for_the_grid(database, query).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_sql(sql, Language::InfluxDb)?;
        self.execute_query_streaming(database, sql, sink).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let query = sql.trim().trim_end_matches(';');
        let mut documents = DocumentStream::default();
        let mut pending: Vec<Row> = Vec::new();
        // Settled by the first page, as the columns are.
        let mut measurement: Option<Option<String>> = None;
        let mut write = |rows: Vec<Row>, is_last: bool, sink: &mut dyn RowSink| -> Result<u64> {
            let named = measurement.get_or_insert_with(|| only_measurement(&rows));
            let rows = match named {
                Some(name) => without_measurement(rows, name),
                None => rows,
            };
            documents.write_page(rows, is_last, sink)?;
            Ok(documents.written)
        };
        self.run(database, query, &mut |page| {
            pending.extend(page);
            if pending.len() >= PAGE_ROWS {
                write(std::mem::take(&mut pending), false, &mut *sink)?;
            }
            Ok(ControlFlow::Continue(()))
        })
        .await?;
        write(pending, true, sink)
    }

    async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
        Ok(format!(
            "-- {table} has no definition: it comes to be with the first point written to it.\n"
        ))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        Ok(if self.generation == Generation::Three {
            format!("-- influxdb3 create database {database}\n")
        } else {
            format!("CREATE DATABASE {}\n", quoted(database))
        })
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        if self.generation == Generation::Three {
            anyhow::bail!("InfluxDB 3 has no statement that empties a table");
        }
        self.all_rows(database, &format!("DELETE FROM {}", quoted(table)))
            .await
            .with_context(|| format!("Failed to delete the points of {table}"))?;
        Ok(())
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        if self.generation == Generation::Three {
            let path = format!(
                "/api/v3/configure/table?db={}&table={}",
                percent_encode(self.database_or_default(database)),
                percent_encode(table)
            );
            self.send(self.request(Method::DELETE, &path)?)
                .await
                .with_context(|| format!("Failed to drop {table}"))?;
            return Ok(());
        }
        self.all_rows(database, &format!("DROP MEASUREMENT {}", quoted(table)))
            .await
            .with_context(|| format!("Failed to drop {table}"))?;
        Ok(())
    }

    async fn rename_table(&self, _database: &str, old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!(
            "InfluxDB cannot rename {old_name}. Write its points under the new name and drop the old one"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generation_is_told_by_the_version() {
        for (version, generation) in [
            ("1.8.10", Generation::One),
            ("1.12.2", Generation::One),
            ("v2.7.1", Generation::Two),
            ("3.8.0", Generation::Three),
            ("unknown", Generation::One),
        ] {
            assert_eq!(Generation::of_version(version), generation, "{version}");
        }
    }

    #[test]
    fn each_generation_is_told_who_asks_in_its_own_way() {
        let of = |username, password, generation| authorization(username, password, generation);
        assert_eq!(of("", "", Generation::One), None);
        assert_eq!(
            of("ann", "pw", Generation::One).as_deref(),
            Some("Basic YW5uOnB3")
        );
        assert_eq!(
            of("", "secret", Generation::Two).as_deref(),
            Some("Token secret")
        );
        assert_eq!(
            of("ann", "pw", Generation::Two).as_deref(),
            Some("Basic YW5uOnB3")
        );
        assert_eq!(
            of("root", "secret", Generation::Three).as_deref(),
            Some("Bearer secret")
        );
        assert_eq!(of("root", "", Generation::Three), None);
    }

    fn chunk() -> Value {
        json!({ "results": [{ "statement_id": 0, "series": [
            { "name": "cpu", "tags": { "host": "a" }, "columns": ["time", "mean"],
              "values": [["2026-01-01T00:00:00Z", 1.5], ["2026-01-01T00:01:00Z", null]] },
            { "name": "cpu", "tags": { "host": "b" }, "columns": ["time", "mean"],
              "values": [["2026-01-01T00:00:00Z", 2]], "partial": true }
        ] }] })
    }

    #[test]
    fn the_tags_of_a_series_stand_in_every_row_of_it() {
        let rows = influxql_rows(chunk()).expect("rows");
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[2],
            [
                (MEASUREMENT_COLUMN.to_string(), json!("cpu")),
                ("host".to_string(), json!("b")),
                ("time".to_string(), json!("2026-01-01T00:00:00Z")),
                ("mean".to_string(), json!(2)),
            ]
        );
        assert_eq!(only_measurement(&rows).as_deref(), Some("cpu"));
        let stripped = without_measurement(rows, "cpu");
        assert_eq!(stripped[0][0].0, "host");
    }

    #[test]
    fn a_name_that_differs_between_rows_is_kept() {
        let row = |name: &str| vec![(MEASUREMENT_COLUMN.to_string(), json!(name))];
        let rows = vec![row("cpu"), row("mem")];
        assert_eq!(only_measurement(&rows), None);
        let kept = without_measurement(rows, "cpu");
        assert!(kept[0].is_empty());
        assert_eq!(kept[1].len(), 1, "a late one is never lost");
    }

    #[test]
    fn an_error_inside_a_good_reply_is_an_error() {
        for reply in [
            json!({ "error": "database not found" }),
            json!({ "results": [{ "statement_id": 0, "error": "database not found" }] }),
        ] {
            let error = influxql_rows(reply).expect_err("it failed");
            assert_eq!(error.to_string(), "database not found");
        }
        assert_eq!(error_text("{\"error\":\"no\"}"), "no");
        assert_eq!(error_text(" plain "), "plain");
        assert_eq!(error_text(""), "the server gave no reason");
    }

    #[test]
    fn databases_are_read_in_every_shape() {
        for reply in [
            json!([{ "iox::database": "a" }, { "iox::database": "b" }]),
            json!(["a", "b"]),
            json!({ "databases": ["a", "b"] }),
        ] {
            assert_eq!(database_names(reply), ["a", "b"]);
        }
    }

    #[test]
    fn influxql_is_told_from_sql() {
        assert!(is_influxql_only("show measurements"));
        assert!(is_influxql_only("SHOW TAG KEYS FROM cpu"));
        assert!(!is_influxql_only("SHOW TABLES"));
        assert!(!is_influxql_only("SELECT * FROM cpu"));
        assert_eq!(quoted("a \"b\""), "\"a \\\"b\\\"\"");
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::connection::DatabaseDriver;
    use crate::document_rows::{CollectedRows, OTHER_FIELDS_COLUMN};
    use crate::http_api::fake_server::{Answer, serve};

    fn series(name: &str, columns: Value, values: Value) -> String {
        json!({ "results": [{ "series": [{ "name": name, "columns": columns, "values": values }] }] })
            .to_string()
    }

    #[tokio::test]
    async fn an_older_server_is_asked_in_influxql_and_answers_in_chunks() {
        let (config, log) = serve(DatabaseDriver::InfluxDb, |received| {
            if received.line == "GET /ping" {
                return Some(Answer::text(204, "").with_header("X-Influxdb-Version", "1.8.10"));
            }
            Some(Answer::text(
                200,
                match received.body.as_str() {
                    "q=SHOW%20DATABASES" => series(
                        "databases",
                        json!(["name"]),
                        json!([["_internal"], ["metrics"]]),
                    ),
                    "q=SELECT%20%2A%20FROM%20%22cpu%22" => {
                        let page = |from: usize| -> String {
                            let values: Vec<Value> = (from..from + 700)
                                .map(|number| json!([number, 1]))
                                .collect();
                            series("cpu", json!(["time", "value"]), values.into())
                        };
                        format!("{}\n{}\n", page(0), page(700))
                    }
                    other => json!({ "error": other }).to_string(),
                },
            ))
        })
        .await;
        let provider = InfluxDbProvider::connect(&config)
            .await
            .expect("it connects");
        let databases = provider.list_databases().await.expect("the databases");
        assert_eq!(databases.len(), 1);
        assert_eq!(databases[0].name, "metrics");
        let grid = provider
            .execute_query("metrics", "SELECT * FROM \"cpu\";")
            .await
            .expect("it runs");
        assert_eq!(grid.columns, ["time", "value"]);
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("metrics", "SELECT * FROM \"cpu\"", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 1400);
        assert_eq!(sink.rows.len(), 1400);
        let log = log.lock().expect("the log");
        assert_eq!(
            log.last().map(|received| received.line.as_str()),
            Some("POST /query?chunked=true&chunk_size=1000&db=metrics")
        );
    }

    #[tokio::test]
    async fn version_three_is_asked_in_sql_with_a_token() {
        let (mut config, log) = serve(DatabaseDriver::InfluxDb, |received| {
            Some(match received.line.as_str() {
                "GET /ping" => Answer::json(200, json!({ "version": "3.8.0" }))
                    .with_header("x-influxdb-version", "3.8.0"),
                "GET /api/v3/configure/database?format=json" => {
                    Answer::json(200, json!([{ "iox::database": "metrics" }]))
                }
                "POST /api/v3/query_sql" => {
                    let mut lines: String = (0..1000).map(|n| format!("{{\"n\":{n}}}\n")).collect();
                    lines.push_str("{\"late\":true,\"n\":1000}\n");
                    Answer::text(200, lines)
                }
                other => Answer::text(404, other),
            })
        })
        .await;
        config.password = "secret".to_string();
        let provider = InfluxDbProvider::connect(&config)
            .await
            .expect("it connects");
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("metrics", "SELECT * FROM cpu", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 1001);
        assert_eq!(sink.columns[0], "n");
        assert!(
            sink.columns.contains(&"late".to_string())
                || sink.columns.contains(&OTHER_FIELDS_COLUMN.to_string())
        );
        let error = provider
            .execute_read_only("metrics", "DROP TABLE cpu")
            .await
            .expect_err("a write is refused");
        assert!(read_only::is_refusal(&error), "{error:#}");
        let error = provider
            .execute_guarded_streaming("metrics", "DROP TABLE cpu", &mut CollectedRows::default())
            .await
            .expect_err("a write is refused in an export");
        assert!(read_only::is_refusal(&error), "{error:#}");
        let log = log.lock().expect("the log");
        let sent = log.last().expect("a request");
        assert_eq!(sent.header("authorization"), Some("Bearer secret"));
        assert_eq!(
            sent.json(),
            json!({ "db": "metrics", "q": "SELECT * FROM cpu", "format": "jsonl" })
        );
    }
}

/// Integration tests against a real server of any generation.
///
/// Set INFLUXDB_TEST_URL, for example `http://localhost:8086` for version 1 or
/// `http://:token@localhost:8181` for version 3, then use
/// `cargo test -p db_client -- --include-ignored` to execute. The tests write to
/// the database `zdbt`, which has to be there already.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::connection::{DatabaseDriver, SslMode};
    use crate::document_rows::CollectedRows;
    use crate::http_api::percent_decode;
    use uuid::Uuid;

    const POINTS: usize = 1200;

    async fn provider_from_env() -> InfluxDbProvider {
        let url = std::env::var("INFLUXDB_TEST_URL")
            .unwrap_or_else(|_| panic!("INFLUXDB_TEST_URL env var required for integration tests"));
        let url = Url::parse(&url).expect("the variable is a URL");
        let config = ConnectionConfig {
            driver: DatabaseDriver::InfluxDb,
            host: url.host_str().unwrap_or("localhost").to_string(),
            port: url.port().unwrap_or(8086),
            username: percent_decode(url.username()),
            password: percent_decode(url.password().unwrap_or_default()),
            database: Some("zdbt".to_string()),
            ssl_mode: if url.scheme() == "https" {
                SslMode::Require
            } else {
                SslMode::Disabled
            },
            ..ConnectionConfig::default()
        };
        InfluxDbProvider::connect(&config)
            .await
            .expect("Failed to connect")
    }

    async fn check(provider: &InfluxDbProvider, table: &str) -> Result<()> {
        let points: String = (0..POINTS)
            .map(|number| {
                format!(
                    "{table},host=h{} value={number}i {}\n",
                    number % 2,
                    1_760_000_000_000_000_000_u64 + number as u64 * 1_000_000_000
                )
            })
            .collect();
        let request = provider
            .request(Method::POST, "/write?db=zdbt")?
            .body(points);
        provider.send(request).await?;

        let tables = provider.list_tables("zdbt").await?;
        anyhow::ensure!(tables.iter().any(|found| found.name == table), "{tables:?}");
        let columns = provider.describe_table("zdbt", table).await?;
        let extra_of = |name: &str| {
            columns
                .iter()
                .find(|column| column.name == name)
                .map(|column| column.extra.as_str())
        };
        anyhow::ensure!(extra_of("host") == Some("tag"), "{columns:?}");
        anyhow::ensure!(
            extra_of("value").is_some() && extra_of("time").is_some(),
            "{columns:?}"
        );
        let query = DatabaseDriver::InfluxDb
            .preview_query(table.into(), 5)
            .context("a preview")?;
        let preview = provider.execute_read_only("zdbt", &query).await?;
        anyhow::ensure!(preview.rows.len() == 5, "{preview:?}");
        let grid = provider
            .execute_query("zdbt", &format!("SELECT * FROM \"{table}\""))
            .await?;
        anyhow::ensure!(grid.rows.len() == MAX_RESULT_ROWS);
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("zdbt", &format!("SELECT * FROM \"{table}\""), &mut sink)
            .await?;
        anyhow::ensure!(
            count == POINTS as u64 && sink.rows.len() == POINTS,
            "{count}"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an InfluxDB server (set INFLUXDB_TEST_URL)"]
    async fn influxdb_lists_describes_reads_and_streams() {
        let provider = provider_from_env().await;
        let table = format!("zdbt_{}", Uuid::new_v4().simple());
        let outcome = check(&provider, &table).await;
        provider
            .drop_table("zdbt", &table)
            .await
            .expect("Failed to drop the scratch table");
        outcome.expect("Test assertions failed");
    }
}
