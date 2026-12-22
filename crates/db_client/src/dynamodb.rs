use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use aws_config::{BehaviorVersion, Region};
use aws_http_client::AwsHttpClient;
use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::config::{
    Credentials, ProvideCredentials as _, StalledStreamProtectionConfig,
};
use aws_sdk_dynamodb::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_dynamodb::types::{
    AttributeValue, KeySchemaElement, KeyType, Projection, ProvisionedThroughputDescription,
    TableDescription,
};
use base64::Engine as _;
use futures::StreamExt as _;
use reqwest_client::ReqwestClient;
use serde_json::{Map, Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver, SslMode};
use crate::document_rows::{DocumentStream, Fields, TableBuilder};
use crate::http_api::{base_url, build_client};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::{self, Language};
use crate::schema::{ColumnInfo, DatabaseInfo, IndexInfo, QueryResult, TableInfo, TableKind};

/// DynamoDB Local answers in whatever region it is asked in, and keeps the tables
/// of each apart.
const LOCAL_REGION: &str = "us-east-1";
/// DynamoDB Local wants a key too, and takes any.
const LOCAL_KEY: &str = "local";
/// How long the default credential chain may search. Its last resort asks a
/// virtual machine's own service, which on a laptop is not there to answer.
const CREDENTIALS_TIMEOUT: Duration = Duration::from_secs(10);
/// Keys that begin so are temporary, and are good only with a session token.
const TEMPORARY_KEY_PREFIX: &str = "ASIA";
const HTTPS_PORT: u16 = 443;

/// Items read to find out which attributes a table has, besides its keys.
const SAMPLE_ITEMS: i32 = 100;
const TABLES_AT_A_TIME: usize = 4;

type Item = HashMap<String, AttributeValue>;

pub struct DynamoDbProvider {
    client: Client,
    region: String,
    /// The key attributes of the tables that were read, which come first in
    /// every result.
    keys: Mutex<HashMap<String, Vec<String>>>,
}

/// Where the connection leads: Amazon's own service, or a server of one's own.
#[derive(Debug, PartialEq, Eq)]
struct Endpoint {
    is_aws: bool,
    /// The region that the name of the host tells.
    region: Option<String>,
}

impl Endpoint {
    fn of_host(host: &str) -> Self {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let is_aws = [".amazonaws.com", ".amazonaws.com.cn", ".api.aws"]
            .iter()
            .any(|suffix| host.ends_with(suffix));
        let region = is_aws
            .then(|| {
                let mut labels = host.split('.');
                labels.find(|label| matches!(*label, "dynamodb" | "dynamodb-fips" | "ddb"))?;
                labels.next().map(str::to_string)
            })
            .flatten();
        Self { is_aws, region }
    }
}

/// The settings that are really used. Amazon serves this over TLS only, and a
/// name that is Amazon's must prove that it is, whatever the form says.
fn effective_config(config: &ConnectionConfig, endpoint: &Endpoint) -> ConnectionConfig {
    let mut config = config.clone();
    if endpoint.is_aws {
        config.ssl_mode = SslMode::VerifyFull;
        if config.port == DatabaseDriver::DynamoDb.default_port() {
            config.port = HTTPS_PORT;
        }
    }
    config
}

/// The usual port stays unwritten: it is part of what a request is signed with,
/// and is not sent in the `Host` header.
fn endpoint_url(config: &ConnectionConfig) -> String {
    let url = base_url(config);
    match url.strip_suffix(&format!(":{HTTPS_PORT}")) {
        Some(short) if config.ssl_mode != SslMode::Disabled => short.to_string(),
        _ => url,
    }
}

/// The key pair from the form, where there is a whole one.
fn typed_credentials(config: &ConnectionConfig) -> Result<Option<Credentials>> {
    let key = config.username.trim();
    let secret = config.password.trim();
    if key.is_empty() || secret.is_empty() {
        return Ok(None);
    }
    if key.starts_with(TEMPORARY_KEY_PREFIX) {
        anyhow::bail!(
            "This is a temporary access key, which needs a session token as well, and there is no field for one. Put the three into a profile of ~/.aws/credentials, or into the environment, and leave the secret key empty here"
        );
    }
    Ok(Some(credentials(key, secret)))
}

fn credentials(key: &str, secret: &str) -> Credentials {
    Credentials::new(key, secret, None, None, "database-connection")
}

/// The service's own words for a refusal, or the whole chain of causes where the
/// request never got there.
fn failure<E>(error: SdkError<E>) -> anyhow::Error
where
    E: std::error::Error + ProvideErrorMetadata + 'static,
{
    match (error.message(), error.code()) {
        (Some(message), Some(code)) => anyhow::anyhow!("{message} ({code})"),
        (None, Some(code)) => anyhow::anyhow!("{code}"),
        _ => anyhow::anyhow!("{}", DisplayErrorContext(&error)),
    }
}

impl DynamoDbProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let endpoint = Endpoint::of_host(&config.host);
        let typed = typed_credentials(config)?;
        // The chain may ask Amazon's own sign-in services, which have nothing to
        // do with how the certificate of this connection's host is checked.
        let mut loader = aws_config::defaults(BehaviorVersion::latest())
            .http_client(http_client(&ConnectionConfig {
                ssl_mode: SslMode::VerifyFull,
                ssl_ca_path: None,
                ssl_client_cert_path: None,
                ssl_client_key_path: None,
                ..config.clone()
            })?)
            .stalled_stream_protection(StalledStreamProtectionConfig::disabled());
        let named_region = config
            .database
            .as_deref()
            .map(str::trim)
            .filter(|region| !region.is_empty())
            .map(str::to_string)
            .or_else(|| endpoint.region.clone());
        if let Some(region) = named_region {
            loader = loader.region(Region::new(region));
        }
        if let Some(typed) = typed.clone() {
            loader = loader.credentials_provider(typed);
        }
        let shared = loader.load().await;

        let region = match shared.region() {
            Some(region) => region.to_string(),
            None if endpoint.is_aws => anyhow::bail!(
                "The region is not known: write it into the Region field, for example eu-west-1"
            ),
            None => LOCAL_REGION.to_string(),
        };
        let effective = effective_config(config, &endpoint);
        let mut service = aws_sdk_dynamodb::config::Builder::from(&shared)
            .region(Region::new(region.clone()))
            .endpoint_url(endpoint_url(&effective))
            .http_client(http_client(&effective)?);
        if typed.is_none()
            && let Err(problem) = found_credentials(&shared).await
        {
            if endpoint.is_aws {
                return Err(problem.context(
                    "There is no access key: fill in the access key ID and the secret, or set up a profile in ~/.aws",
                ));
            }
            log::info!("no AWS credentials, using made-up ones for a local server: {problem:#}");
            service = service.credentials_provider(credentials(LOCAL_KEY, LOCAL_KEY));
        }
        let provider = Self {
            client: Client::from_conf(service.build()),
            region,
            keys: Mutex::new(HashMap::new()),
        };
        provider
            .ping()
            .await
            .context("Failed to connect to DynamoDB")?;
        Ok(provider)
    }

    async fn describe(&self, table: &str) -> Result<TableDescription> {
        self.client
            .describe_table()
            .table_name(table)
            .send()
            .await
            .map_err(failure)
            .with_context(|| format!("Failed to describe {table}"))?
            .table
            .with_context(|| format!("DynamoDB did not describe {table}"))
    }

    /// The key attributes of a table, or none where it cannot be described: they
    /// only decide the order of the columns.
    async fn keys_of(&self, table: &str) -> Vec<String> {
        if let Some(keys) = self.lock_keys().get(table) {
            return keys.clone();
        }
        match self.describe(table).await {
            Ok(description) => {
                let keys = key_names(description.key_schema());
                self.lock_keys().insert(table.to_string(), keys.clone());
                keys
            }
            Err(error) => {
                log::info!("the keys of {table} are not known: {error:#}");
                Vec::new()
            }
        }
    }

    fn lock_keys(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<String>>> {
        self.keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// One page of a statement's result, and what to ask for the next one with.
    async fn statement_page(
        &self,
        statement: &Statement,
        limit: Option<u64>,
        next_token: Option<String>,
    ) -> Result<(Vec<Item>, Option<String>)> {
        let reply = self
            .client
            .execute_statement()
            .statement(&statement.text)
            .set_limit(limit.and_then(|limit| i32::try_from(limit).ok()))
            .set_next_token(next_token)
            .send()
            .await
            .map_err(failure)?;
        Ok((reply.items.unwrap_or_default(), reply.next_token))
    }

    async fn run_for_the_grid(&self, statement: &Statement) -> Result<QueryResult> {
        let start = Instant::now();
        let cap = statement
            .limit
            .unwrap_or(u64::MAX)
            .min(MAX_RESULT_ROWS as u64);
        let mut items: Vec<Item> = Vec::new();
        let mut next_token = None;
        loop {
            let missing = cap - items.len() as u64;
            if missing == 0 && statement.reads() {
                break;
            }
            // The service counts the items it looks at, not the ones it returns,
            // so a limit on a search with a condition only makes more pages.
            let limit = statement.returns_all_it_reads().then_some(missing);
            let (page, token) = self.statement_page(statement, limit, next_token).await?;
            items.extend(page);
            items.truncate(cap as usize);
            next_token = token;
            if next_token.is_none() {
                break;
            }
        }
        let keys = match &statement.table {
            Some(table) if !items.is_empty() => self.keys_of(table).await,
            _ => Vec::new(),
        };
        let table = items_table(items, &keys);
        Ok(QueryResult {
            // A statement that writes touches one item or fails.
            rows_affected: if statement.reads() {
                table.rows.len() as u64
            } else {
                1
            },
            columns: table.columns,
            rows: table.rows,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: table.documents,
        })
    }

    async fn stream(&self, statement: &Statement, sink: &mut dyn RowSink) -> Result<u64> {
        let keys = match &statement.table {
            Some(table) => self.keys_of(table).await,
            None => Vec::new(),
        };
        let mut pages = ItemPages::new(statement);
        let mut documents: Option<DocumentStream> = None;
        loop {
            let page = pages.next(self).await?;
            // A page can be empty and still not be the last: nothing in that part
            // of the table met the condition.
            if page.is_empty() && !pages.is_finished {
                continue;
            }
            let stream = documents
                .get_or_insert_with(|| DocumentStream::new(columns_of(page.iter(), &keys)));
            let fields = page.into_iter().map(item_fields).collect();
            stream.write_page(fields, pages.is_finished, sink)?;
            if pages.is_finished {
                return Ok(stream.written);
            }
        }
    }
}

fn http_client(config: &ConnectionConfig) -> Result<AwsHttpClient> {
    let client = ReqwestClient::from(build_client(config)?);
    Ok(AwsHttpClient::new(Arc::new(client)))
}

async fn found_credentials(config: &aws_config::SdkConfig) -> Result<()> {
    let provider = config
        .credentials_provider()
        .context("no credentials are set up")?;
    tokio::time::timeout(CREDENTIALS_TIMEOUT, provider.provide_credentials())
        .await
        .context("timed out looking for credentials")?
        .context("no credentials were found")?;
    Ok(())
}

/// Reads a statement's items a page of at most one megabyte at a time.
struct ItemPages<'a> {
    statement: &'a Statement,
    remaining: u64,
    position: Position,
    is_finished: bool,
}

enum Position {
    /// A whole table is read with `Scan`, which costs the same as the statement
    /// and has no limit on how long the position may get.
    Scan(Option<Item>),
    Statement(Option<String>),
}

impl<'a> ItemPages<'a> {
    fn new(statement: &'a Statement) -> Self {
        Self {
            statement,
            remaining: statement.limit.unwrap_or(u64::MAX),
            position: if statement.is_whole_table {
                Position::Scan(None)
            } else {
                Position::Statement(None)
            },
            is_finished: false,
        }
    }

    async fn next(&mut self, provider: &DynamoDbProvider) -> Result<Vec<Item>> {
        if self.remaining == 0 {
            self.is_finished = true;
            return Ok(Vec::new());
        }
        let mut items = match &mut self.position {
            Position::Scan(start) => {
                let reply = provider
                    .client
                    .scan()
                    .set_table_name(self.statement.table.clone())
                    .set_index_name(self.statement.index.clone())
                    .set_exclusive_start_key(start.take())
                    .send()
                    .await
                    .map_err(failure)
                    .context("Failed to scan the table")?;
                *start = reply.last_evaluated_key.filter(|key| !key.is_empty());
                self.is_finished = start.is_none();
                reply.items.unwrap_or_default()
            }
            Position::Statement(token) => {
                let (items, next) = provider
                    .statement_page(self.statement, None, token.take())
                    .await?;
                self.is_finished = next.is_none();
                *token = next;
                items
            }
        };
        if items.len() as u64 >= self.remaining {
            items.truncate(self.remaining as usize);
            self.is_finished = true;
        }
        self.remaining -= items.len() as u64;
        Ok(items)
    }
}

/// A PartiQL statement, with what has to be known about it to run it.
#[derive(Debug, PartialEq, Eq)]
struct Statement {
    /// What is sent: PartiQL has no `LIMIT`, so one at the end is taken off and
    /// kept to here instead.
    text: String,
    limit: Option<u64>,
    table: Option<String>,
    index: Option<String>,
    is_whole_table: bool,
    has_condition: bool,
    is_select: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    /// A name in double quotes.
    Name(String),
    Text,
    Symbol(char),
}

impl Token {
    fn is_word(&self, wanted: &str) -> bool {
        matches!(self, Token::Word(word) if word.eq_ignore_ascii_case(wanted))
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            Token::Word(name) | Token::Name(name) => Some(name),
            Token::Text | Token::Symbol(_) => None,
        }
    }
}

fn tokens_of(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '"' || character == '\'' {
            let mut content = String::new();
            while let Some(next) = characters.next() {
                if next == character && characters.next_if_eq(&character).is_none() {
                    break;
                }
                content.push(next);
            }
            tokens.push(if character == '"' {
                Token::Name(content)
            } else {
                Token::Text
            });
        } else if character.is_alphanumeric() || character == '_' {
            let mut word = character.to_string();
            while let Some(next) = characters.next_if(|next| next.is_alphanumeric() || *next == '_')
            {
                word.push(next);
            }
            tokens.push(Token::Word(word));
        } else if !character.is_whitespace() {
            tokens.push(Token::Symbol(character));
        }
    }
    tokens
}

impl Statement {
    fn parse(text: &str) -> Result<Self> {
        let mut text = text.trim().trim_end_matches(';').trim_end();
        if text.is_empty() {
            anyhow::bail!("There is no statement to run");
        }
        let is_select = tokens_of(text)
            .first()
            .is_some_and(|token| token.is_word("SELECT"));
        let mut limit = None;
        if is_select && let Some((rest, count)) = split_limit(text) {
            text = rest;
            limit = Some(count);
        }
        let tokens = tokens_of(text);
        let from = tokens
            .iter()
            .position(|token| token.is_word("FROM"))
            .filter(|_| is_select);
        let after_from = from.and_then(|from| tokens.get(from + 1..)).unwrap_or(&[]);
        let table = after_from.first().and_then(Token::as_name);
        let (index, rest) = match after_from {
            [_, Token::Symbol('.'), index, rest @ ..] => (index.as_name(), rest),
            [_, rest @ ..] => (None, rest),
            [] => (None, &[] as &[Token]),
        };
        let selects_everything =
            from == Some(2) && tokens.get(1) == Some(&Token::Symbol('*')) && table.is_some();
        Ok(Self {
            text: text.to_string(),
            limit,
            is_whole_table: selects_everything && rest.is_empty(),
            has_condition: tokens.iter().any(|token| token.is_word("WHERE")),
            table: table.map(str::to_string),
            index: index.map(str::to_string),
            is_select,
        })
    }

    fn reads(&self) -> bool {
        self.is_select
    }

    fn returns_all_it_reads(&self) -> bool {
        self.is_select && !self.has_condition
    }
}

/// `SELECT ... LIMIT 10` without its limit, and the limit.
fn split_limit(text: &str) -> Option<(&str, u64)> {
    let (rest, count) = text.rsplit_once(char::is_whitespace)?;
    let count = count.parse().ok()?;
    let rest = rest.trim_end();
    let split = rest.len().checked_sub("LIMIT".len())?;
    let (before, word) = (rest.get(..split)?, rest.get(split..)?);
    (word.eq_ignore_ascii_case("LIMIT") && before.ends_with(char::is_whitespace))
        .then(|| (before.trim_end(), count))
}

/// A number keeps all of its up to 38 digits: one that a JSON number of the usual
/// size would round stays text.
fn number(text: String) -> Value {
    if let Ok(whole) = text.parse::<i64>()
        && whole.to_string() == text
    {
        return whole.into();
    }
    match text.parse::<f64>() {
        Ok(number) if number.to_string() == text => number.into(),
        _ => Value::String(text),
    }
}

fn binary(bytes: impl AsRef<[u8]>) -> Value {
    Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn attribute_value(value: AttributeValue) -> Value {
    match value {
        AttributeValue::S(text) => Value::String(text),
        AttributeValue::N(text) => number(text),
        AttributeValue::Bool(value) => Value::Bool(value),
        AttributeValue::Null(_) => Value::Null,
        AttributeValue::B(bytes) => binary(bytes),
        AttributeValue::Ss(texts) => texts.into(),
        AttributeValue::Ns(numbers) => numbers.into_iter().map(number).collect(),
        AttributeValue::Bs(all) => all.into_iter().map(binary).collect(),
        AttributeValue::L(values) => values.into_iter().map(attribute_value).collect(),
        AttributeValue::M(entries) => Value::Object(item_fields(entries).into_iter().collect()),
        other => Value::String(format!("{other:?}")),
    }
}

fn type_name(value: &AttributeValue) -> &'static str {
    match value {
        AttributeValue::S(_) => "string",
        AttributeValue::N(_) => "number",
        AttributeValue::B(_) => "binary",
        AttributeValue::Bool(_) => "boolean",
        AttributeValue::Null(_) => "null",
        AttributeValue::Ss(_) => "string set",
        AttributeValue::Ns(_) => "number set",
        AttributeValue::Bs(_) => "binary set",
        AttributeValue::L(_) => "list",
        AttributeValue::M(_) => "map",
        _ => "unknown",
    }
}

/// `S`, `N` or `B`, the only types a key can have.
fn key_type_name(code: &str) -> &str {
    match code {
        "S" => "string",
        "N" => "number",
        "B" => "binary",
        other => other,
    }
}

/// The attributes in the order of their names: an item has none of its own.
fn item_fields(item: Item) -> Fields {
    let mut fields: Fields = item
        .into_iter()
        .map(|(name, value)| (name, attribute_value(value)))
        .collect();
    fields.sort_by(|(one, _), (other, _)| one.cmp(other));
    fields
}

/// The columns of some items: the key first, and the others by name, so that the
/// same query always gives the same columns.
fn columns_of<'a>(items: impl Iterator<Item = &'a Item>, keys: &[String]) -> Vec<String> {
    let names: BTreeSet<&String> = items.flat_map(HashMap::keys).collect();
    keys.iter()
        .filter(|key| names.contains(key))
        .chain(names.iter().copied().filter(|name| !keys.contains(name)))
        .cloned()
        .collect()
}

struct ItemsTable {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    documents: Option<Vec<String>>,
}

fn items_table(items: Vec<Item>, keys: &[String]) -> ItemsTable {
    let columns = columns_of(items.iter(), keys);
    let mut table = TableBuilder::default();
    for name in &columns {
        table.position(name);
    }
    let mut documents = Vec::with_capacity(items.len());
    for item in items {
        let fields = item_fields(item);
        let document: Map<String, Value> = columns
            .iter()
            .filter_map(|name| {
                fields
                    .iter()
                    .find(|(found, _)| found == name)
                    .map(|(name, value)| (name.clone(), value.clone()))
            })
            .collect();
        documents.push(format!("{:#}", Value::Object(document)));
        table.push(fields);
    }
    let (columns, rows) = table.finish();
    ItemsTable {
        columns,
        documents: (!rows.is_empty()).then_some(documents),
        rows,
    }
}

fn key_names(schema: &[KeySchemaElement]) -> Vec<String> {
    schema
        .iter()
        .map(|element| element.attribute_name().to_string())
        .collect()
}

/// The keys, whose types the table declares, and then whatever else the sampled
/// items have.
fn table_columns(description: &TableDescription, sample: &[Item]) -> Vec<ColumnInfo> {
    let declared: HashMap<&str, &str> = description
        .attribute_definitions()
        .iter()
        .map(|attribute| {
            (
                attribute.attribute_name(),
                attribute.attribute_type().as_str(),
            )
        })
        .collect();
    // `column_key` stays empty on purpose: with a key in it the grid would write
    // edits as SQL literals in quotes, and turn every number into a string.
    let mut columns: Vec<ColumnInfo> = description
        .key_schema()
        .iter()
        .map(|element| ColumnInfo {
            name: element.attribute_name().to_string(),
            data_type: declared
                .get(element.attribute_name())
                .map(|code| key_type_name(code))
                .unwrap_or_default()
                .to_string(),
            is_nullable: false,
            column_key: None,
            default_value: None,
            extra: if *element.key_type() == KeyType::Hash {
                "partition key".to_string()
            } else {
                "sort key".to_string()
            },
        })
        .collect();
    let keys = key_names(description.key_schema());
    let mut names = columns_of(sample.iter(), &[]);
    for name in declared.keys() {
        if !names.iter().any(|found| found == name) {
            names.push((*name).to_string());
        }
    }
    names.sort();
    for name in names.into_iter().filter(|name| !keys.contains(name)) {
        let mut types: Vec<&str> = declared
            .get(name.as_str())
            .map(|code| key_type_name(code))
            .into_iter()
            .collect();
        for value in sample.iter().filter_map(|item| item.get(&name)) {
            let found = type_name(value);
            if !types.contains(&found) {
                types.push(found);
            }
        }
        columns.push(ColumnInfo {
            data_type: types.join(" | "),
            is_nullable: true,
            column_key: None,
            default_value: None,
            extra: if declared.contains_key(name.as_str()) {
                "index key".to_string()
            } else {
                String::new()
            },
            name,
        });
    }
    columns
}

fn projection_text(projection: Option<&Projection>) -> String {
    let Some(projection) = projection else {
        return String::new();
    };
    let kind = projection
        .projection_type()
        .map(|kind| kind.as_str())
        .unwrap_or_default();
    let included = projection.non_key_attributes();
    if included.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} {}", included.join(", "))
    }
}

fn table_indexes(description: &TableDescription) -> Vec<IndexInfo> {
    let index = |scope: &str,
                 name: Option<&str>,
                 schema: &[KeySchemaElement],
                 projection: Option<&Projection>| IndexInfo {
        name: name.unwrap_or_default().to_string(),
        columns: key_names(schema),
        unique: false,
        index_type: format!("{scope} ({})", projection_text(projection)),
    };
    let global = description.global_secondary_indexes().iter().map(|found| {
        index(
            "GLOBAL",
            found.index_name(),
            found.key_schema(),
            found.projection(),
        )
    });
    let local = description.local_secondary_indexes().iter().map(|found| {
        index(
            "LOCAL",
            found.index_name(),
            found.key_schema(),
            found.projection(),
        )
    });
    global.chain(local).collect()
}

/// The table as the input of `CreateTable`, the way
/// `aws dynamodb create-table --cli-input-json` takes it.
fn create_table_input(description: &TableDescription) -> Value {
    let key_schema = |schema: &[KeySchemaElement]| -> Value {
        schema
            .iter()
            .map(|element| {
                json!({
                    "AttributeName": element.attribute_name(),
                    "KeyType": element.key_type().as_str(),
                })
            })
            .collect()
    };
    let projection = |projection: Option<&Projection>| -> Value {
        let mut described = Map::new();
        if let Some(projection) = projection {
            if let Some(kind) = projection.projection_type() {
                described.insert("ProjectionType".to_string(), json!(kind.as_str()));
            }
            let included = projection.non_key_attributes();
            if !included.is_empty() {
                described.insert("NonKeyAttributes".to_string(), json!(included));
            }
        }
        Value::Object(described)
    };
    let is_on_demand = description
        .billing_mode_summary()
        .and_then(|summary| summary.billing_mode())
        .is_some_and(|mode| mode.as_str() == "PAY_PER_REQUEST");
    let throughput = |throughput: Option<&ProvisionedThroughputDescription>| -> Option<Value> {
        let throughput = throughput.filter(|_| !is_on_demand)?;
        Some(json!({
            "ReadCapacityUnits": throughput.read_capacity_units()?,
            "WriteCapacityUnits": throughput.write_capacity_units()?,
        }))
    };

    let mut input = Map::new();
    input.insert("TableName".to_string(), json!(description.table_name()));
    input.insert(
        "AttributeDefinitions".to_string(),
        description
            .attribute_definitions()
            .iter()
            .map(|attribute| {
                json!({
                    "AttributeName": attribute.attribute_name(),
                    "AttributeType": attribute.attribute_type().as_str(),
                })
            })
            .collect(),
    );
    input.insert(
        "KeySchema".to_string(),
        key_schema(description.key_schema()),
    );
    input.insert(
        "BillingMode".to_string(),
        json!(if is_on_demand {
            "PAY_PER_REQUEST"
        } else {
            "PROVISIONED"
        }),
    );
    if let Some(provisioned) = throughput(description.provisioned_throughput()) {
        input.insert("ProvisionedThroughput".to_string(), provisioned);
    }
    let global: Vec<Value> = description
        .global_secondary_indexes()
        .iter()
        .map(|index| {
            let mut described = json!({
                "IndexName": index.index_name(),
                "KeySchema": key_schema(index.key_schema()),
                "Projection": projection(index.projection()),
            });
            if let Some(provisioned) = throughput(index.provisioned_throughput()) {
                described["ProvisionedThroughput"] = provisioned;
            }
            described
        })
        .collect();
    if !global.is_empty() {
        input.insert("GlobalSecondaryIndexes".to_string(), global.into());
    }
    let local: Vec<Value> = description
        .local_secondary_indexes()
        .iter()
        .map(|index| {
            json!({
                "IndexName": index.index_name(),
                "KeySchema": key_schema(index.key_schema()),
                "Projection": projection(index.projection()),
            })
        })
        .collect();
    if !local.is_empty() {
        input.insert("LocalSecondaryIndexes".to_string(), local.into());
    }
    if let Some(stream) = description
        .stream_specification()
        .filter(|stream| stream.stream_enabled())
    {
        input.insert(
            "StreamSpecification".to_string(),
            json!({
                "StreamEnabled": true,
                "StreamViewType": stream.stream_view_type().map(|kind| kind.as_str()),
            }),
        );
    }
    Value::Object(input)
}

#[async_trait]
impl DbProvider for DynamoDbProvider {
    async fn ping(&self) -> Result<()> {
        self.client
            .list_tables()
            .limit(1)
            .send()
            .await
            .map_err(failure)?;
        Ok(())
    }

    /// The service has no databases. An account's tables are kept apart by
    /// region, and a connection is to one of those.
    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(vec![DatabaseInfo {
            name: self.region.clone(),
        }])
    }

    async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
        let mut tables = Vec::new();
        let mut last = None;
        loop {
            let reply = self
                .client
                .list_tables()
                .set_exclusive_start_table_name(last)
                .send()
                .await
                .map_err(failure)
                .context("Failed to list the tables")?;
            tables.extend(reply.table_names().iter().map(|name| TableInfo {
                name: name.clone(),
                kind: TableKind::Table,
            }));
            last = reply.last_evaluated_table_name().map(str::to_string);
            if last.is_none() {
                return Ok(tables);
            }
        }
    }

    async fn describe_table(&self, _database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let description = self.describe(table).await?;
        let sample = self
            .client
            .scan()
            .table_name(table)
            .limit(SAMPLE_ITEMS)
            .send()
            .await
            .map_err(failure);
        let sample = match sample {
            Ok(reply) => reply.items.unwrap_or_default(),
            // One may be allowed to describe a table and not to read it.
            Err(error) => {
                log::info!("{table} is described without a sample: {error:#}");
                Vec::new()
            }
        };
        Ok(table_columns(&description, &sample))
    }

    /// Without samples: reading some of every table is paid for by the item.
    async fn describe_database(
        &self,
        _database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let described: Vec<(String, Result<TableDescription>)> =
            futures::stream::iter(tables.to_vec())
                .map(|table| async move {
                    let description = self.describe(&table).await;
                    (table, description)
                })
                .buffered(TABLES_AT_A_TIME)
                .collect()
                .await;
        Ok(described
            .into_iter()
            .filter_map(|(table, description)| {
                let columns = table_columns(&description.ok()?, &[]);
                Some((table, columns))
            })
            .collect())
    }

    async fn execute_query(&self, _database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(&Statement::parse(sql)?)
            .await
            .context("Query execution failed")
    }

    /// The text is the whole guard here: the service has no read-only mode to run
    /// a statement in, short of an access key that may not write.
    async fn execute_read_only(&self, _database: &str, query: &str) -> Result<QueryResult> {
        read_only::check_sql(query, Language::PartiQl)?;
        self.run_for_the_grid(&Statement::parse(query)?).await
    }

    async fn execute_guarded(&self, _database: &str, sql: &str) -> Result<QueryResult> {
        // No statement that starts with `SELECT` writes, and one request holds one.
        read_only::check_statement(sql, Language::PartiQl)?;
        self.run_for_the_grid(&Statement::parse(sql)?)
            .await
            .context("Query execution failed")
    }

    async fn execute_guarded_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        read_only::check_statement(sql, Language::PartiQl)?;
        self.stream(&Statement::parse(sql)?, sink).await
    }

    async fn execute_query_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream(&Statement::parse(sql)?, sink).await
    }

    async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
        let description = self.describe(table).await?;
        Ok(format!("{:#}\n", create_table_input(&description)))
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        Ok(format!(
            "-- {database} is a region of the service, which nobody creates.\n"
        ))
    }

    async fn list_indexes(&self, _database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        Ok(table_indexes(&self.describe(table).await?))
    }

    async fn truncate_table(&self, _database: &str, table: &str) -> Result<()> {
        anyhow::bail!(
            "DynamoDB cannot empty a table: every item of {table} would have to be deleted by its key, and paid for. Drop the table and create it again from its definition instead"
        )
    }

    async fn drop_table(&self, _database: &str, table: &str) -> Result<()> {
        self.client
            .delete_table()
            .table_name(table)
            .send()
            .await
            .map_err(failure)
            .with_context(|| format!("Failed to delete {table}"))?;
        self.lock_keys().remove(table);
        Ok(())
    }

    async fn rename_table(&self, _database: &str, old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!(
            "DynamoDB cannot rename {old_name}. Restore a backup of it under the new name, or copy the items"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::primitives::Blob;
    use aws_sdk_dynamodb::types::{
        AttributeDefinition, GlobalSecondaryIndexDescription, ProjectionType, ScalarAttributeType,
    };

    fn text(value: &str) -> AttributeValue {
        AttributeValue::S(value.to_string())
    }

    fn numeric(value: &str) -> AttributeValue {
        AttributeValue::N(value.to_string())
    }

    fn item(attributes: &[(&str, AttributeValue)]) -> Item {
        attributes
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect()
    }

    fn statement(text: &str) -> Statement {
        Statement::parse(text).expect("a statement")
    }

    #[test]
    fn the_host_tells_amazon_from_a_server_of_ones_own() {
        for (host, is_aws, region) in [
            ("dynamodb.eu-west-1.amazonaws.com", true, Some("eu-west-1")),
            (
                "dynamodb.cn-north-1.amazonaws.com.cn",
                true,
                Some("cn-north-1"),
            ),
            (
                "dynamodb-fips.us-east-1.amazonaws.com",
                true,
                Some("us-east-1"),
            ),
            (
                "111122223333.ddb.us-east-2.amazonaws.com",
                true,
                Some("us-east-2"),
            ),
            ("dynamodb.us-west-2.api.aws", true, Some("us-west-2")),
            ("localhost", false, None),
            ("dynamodb.internal", false, None),
            ("amazonaws.com.example.org", false, None),
        ] {
            assert_eq!(
                Endpoint::of_host(host),
                Endpoint {
                    is_aws,
                    region: region.map(str::to_string)
                },
                "{host}"
            );
        }
    }

    #[test]
    fn amazon_is_reached_over_verified_tls_whatever_the_form_says() {
        let mut config = ConnectionConfig {
            driver: DatabaseDriver::DynamoDb,
            host: "dynamodb.eu-west-1.amazonaws.com".to_string(),
            port: DatabaseDriver::DynamoDb.default_port(),
            ssl_mode: SslMode::Disabled,
            ..ConnectionConfig::default()
        };
        let effective = effective_config(&config, &Endpoint::of_host(&config.host));
        assert_eq!(effective.ssl_mode, SslMode::VerifyFull);
        assert_eq!(
            endpoint_url(&effective),
            "https://dynamodb.eu-west-1.amazonaws.com"
        );
        config.host = "localhost".to_string();
        let effective = effective_config(&config, &Endpoint::of_host(&config.host));
        assert_eq!(endpoint_url(&effective), "http://localhost:8000");
    }

    #[test]
    fn only_a_whole_lasting_key_is_taken_from_the_form() {
        let mut config = ConnectionConfig {
            username: "AKIAEXAMPLE".to_string(),
            password: String::new(),
            ..ConnectionConfig::default()
        };
        assert!(typed_credentials(&config).expect("no key").is_none());
        config.password = "secret".to_string();
        let found = typed_credentials(&config)
            .expect("a key")
            .expect("both halves");
        assert_eq!(found.access_key_id(), "AKIAEXAMPLE");
        config.username = "ASIAEXAMPLE".to_string();
        assert!(typed_credentials(&config).is_err());
    }

    #[test]
    fn a_limit_is_taken_off_the_end_of_a_select() {
        let limited = statement("SELECT * FROM \"orders\" WHERE id > 5 limit 10;");
        assert_eq!(limited.text, "SELECT * FROM \"orders\" WHERE id > 5");
        assert_eq!(limited.limit, Some(10));
        assert!(limited.has_condition && !limited.is_whole_table);
        for text in [
            "SELECT * FROM \"t\" WHERE \"LIMIT\" = 5",
            "SELECT * FROM \"t\" WHERE a = 'x LIMIT 5'",
            "UPDATE \"t\" SET limit = 5 WHERE id = 1",
            "SELECT * FROM \"nolimit\"",
        ] {
            let whole = statement(text);
            assert_eq!(whole.text, text);
            assert_eq!(whole.limit, None, "{text}");
        }
    }

    #[test]
    fn a_whole_table_is_told_from_a_search() {
        let whole = statement("select * from \"my \"\"table\"\".x\"");
        assert!(whole.is_whole_table && whole.reads());
        assert_eq!(whole.table.as_deref(), Some("my \"table\".x"));

        let index = statement("SELECT * FROM \"orders\".\"by_day\" LIMIT 5");
        assert!(index.is_whole_table);
        assert_eq!(index.table.as_deref(), Some("orders"));
        assert_eq!(index.index.as_deref(), Some("by_day"));

        for text in [
            "SELECT a FROM orders",
            "SELECT * FROM orders WHERE a = 1",
            "SELECT * FROM orders ORDER BY a",
        ] {
            let search = statement(text);
            assert!(!search.is_whole_table, "{text}");
            assert_eq!(search.table.as_deref(), Some("orders"), "{text}");
        }
        let write = statement("DELETE FROM \"orders\" WHERE id = 1");
        assert!(!write.reads() && !write.is_whole_table);
        assert!(Statement::parse(" ; ").is_err());
    }

    #[test]
    fn every_type_of_value_becomes_json_without_losing_digits() {
        let nested = AttributeValue::M(item(&[
            ("list", AttributeValue::L(vec![numeric("1"), text("a")])),
            ("exact", numeric("12345678901234567890.123456789")),
        ]));
        for (value, expected) in [
            (text("1"), json!("1")),
            (numeric("1"), json!(1)),
            (numeric("-2.5"), json!(-2.5)),
            (AttributeValue::Bool(true), json!(true)),
            (AttributeValue::Null(true), Value::Null),
            (AttributeValue::B(Blob::new(vec![1, 2, 3])), json!("AQID")),
            (
                AttributeValue::Ss(vec!["a".into(), "b".into()]),
                json!(["a", "b"]),
            ),
            (
                AttributeValue::Ns(vec!["1".into(), "2".into()]),
                json!([1, 2]),
            ),
            (
                nested,
                json!({ "exact": "12345678901234567890.123456789", "list": [1, "a"] }),
            ),
        ] {
            assert_eq!(attribute_value(value), expected);
        }
        assert_eq!(number("1.10".to_string()), json!("1.10"));
        assert_eq!(number("1E+30".to_string()), json!("1E+30"));
    }

    #[test]
    fn items_get_the_same_columns_every_time_with_the_key_first() {
        let items = vec![
            item(&[("zeta", text("z")), ("id", numeric("1"))]),
            item(&[
                ("alpha", text("a")),
                ("id", numeric("2")),
                ("day", text("d")),
            ]),
        ];
        let keys = ["id".to_string(), "day".to_string()];
        let table = items_table(items, &keys);
        assert_eq!(table.columns, ["id", "day", "alpha", "zeta"]);
        let cells: Vec<Option<&str>> = table.rows[1].iter().map(Option::as_deref).collect();
        assert_eq!(cells, [Some("2"), Some("d"), Some("a"), None]);
        let documents = table.documents.expect("the items as they are");
        assert_eq!(documents[0], "{\n  \"id\": 1,\n  \"zeta\": \"z\"\n}");
        assert!(items_table(Vec::new(), &keys).documents.is_none());
    }

    fn orders() -> TableDescription {
        let key = |name: &str, kind: KeyType| {
            KeySchemaElement::builder()
                .attribute_name(name)
                .key_type(kind)
                .build()
                .expect("a key")
        };
        let attribute = |name: &str, kind: ScalarAttributeType| {
            AttributeDefinition::builder()
                .attribute_name(name)
                .attribute_type(kind)
                .build()
                .expect("an attribute")
        };
        TableDescription::builder()
            .table_name("orders")
            .key_schema(key("customer", KeyType::Hash))
            .key_schema(key("number", KeyType::Range))
            .attribute_definitions(attribute("customer", ScalarAttributeType::S))
            .attribute_definitions(attribute("number", ScalarAttributeType::N))
            .attribute_definitions(attribute("day", ScalarAttributeType::S))
            .provisioned_throughput(
                ProvisionedThroughputDescription::builder()
                    .read_capacity_units(5)
                    .write_capacity_units(1)
                    .build(),
            )
            .global_secondary_indexes(
                GlobalSecondaryIndexDescription::builder()
                    .index_name("by_day")
                    .key_schema(key("day", KeyType::Hash))
                    .projection(
                        Projection::builder()
                            .projection_type(ProjectionType::Include)
                            .non_key_attributes("total")
                            .build(),
                    )
                    .build(),
            )
            .build()
    }

    #[test]
    fn a_table_is_described_by_its_keys_and_a_sample() {
        let sample = [
            item(&[("customer", text("a")), ("total", numeric("5"))]),
            item(&[
                ("customer", text("b")),
                ("total", text("five")),
                ("day", text("x")),
            ]),
        ];
        let columns = table_columns(&orders(), &sample);
        let summary: Vec<(&str, &str, bool, &str)> = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.is_nullable,
                    column.extra.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("customer", "string", false, "partition key"),
                ("number", "number", false, "sort key"),
                ("day", "string", true, "index key"),
                ("total", "number | string", true, ""),
            ]
        );
        assert!(columns.iter().all(|column| column.column_key.is_none()));
        assert_eq!(table_columns(&orders(), &[]).len(), 3);
    }

    #[test]
    fn a_table_can_be_created_again_from_its_definition() {
        let indexes = table_indexes(&orders());
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].columns, ["day"]);
        assert_eq!(indexes[0].index_type, "GLOBAL (INCLUDE total)");

        let input = create_table_input(&orders());
        assert_eq!(input["TableName"], "orders");
        assert_eq!(input["BillingMode"], "PROVISIONED");
        assert_eq!(
            input["ProvisionedThroughput"],
            json!({ "ReadCapacityUnits": 5, "WriteCapacityUnits": 1 })
        );
        assert_eq!(
            input["KeySchema"],
            json!([
                { "AttributeName": "customer", "KeyType": "HASH" },
                { "AttributeName": "number", "KeyType": "RANGE" }
            ])
        );
        assert_eq!(
            input["GlobalSecondaryIndexes"][0]["Projection"],
            json!({ "ProjectionType": "INCLUDE", "NonKeyAttributes": ["total"] })
        );
        assert!(input.get("LocalSecondaryIndexes").is_none());
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::document_rows::{CollectedRows, OTHER_FIELDS_COLUMN};
    use crate::http_api::fake_server::{Answer, Log, Received, serve};

    fn operation(received: &Received) -> &str {
        received
            .header("x-amz-target")
            .and_then(|target| target.split_once('.'))
            .map(|(_, operation)| operation)
            .unwrap_or_default()
    }

    fn operations(log: &Log) -> Vec<String> {
        log.lock()
            .expect("the log")
            .iter()
            .map(|received| operation(received).to_string())
            .collect()
    }

    fn described() -> Answer {
        Answer::json(
            200,
            json!({ "Table": {
                "TableName": "orders",
                "KeySchema": [{ "AttributeName": "id", "KeyType": "HASH" }],
                "AttributeDefinitions": [{ "AttributeName": "id", "AttributeType": "N" }]
            } }),
        )
    }

    async fn server(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (DynamoDbProvider, Log) {
        let (mut config, log) = serve(DatabaseDriver::DynamoDb, move |received| {
            match operation(received) {
                "ListTables" => Some(Answer::json(200, json!({ "TableNames": ["orders"] }))),
                "DescribeTable" => Some(described()),
                _ => answer(received),
            }
        })
        .await;
        config.username = "key".to_string();
        config.password = "secret".to_string();
        config.database = Some("eu-west-1".to_string());
        let provider = DynamoDbProvider::connect(&config)
            .await
            .expect("it connects");
        (provider, log)
    }

    #[tokio::test]
    async fn requests_are_signed_for_the_region_of_the_connection() {
        let (provider, log) = server(|_| None).await;
        assert_eq!(
            provider.list_databases().await.expect("the region")[0].name,
            "eu-west-1"
        );
        assert_eq!(provider.list_tables("").await.expect("the tables").len(), 1);
        let log = log.lock().expect("the log");
        let signature = log[0].header("authorization").unwrap_or_default();
        assert!(
            signature.contains("Credential=key/") && signature.contains("/eu-west-1/dynamodb/"),
            "{signature}"
        );
    }

    #[tokio::test]
    async fn a_search_is_followed_through_empty_pages_and_cut() {
        let (provider, log) = server(|received| {
            let body = received.json();
            let page = |items: Vec<Value>, next: Option<&str>| {
                let mut reply = json!({ "Items": items });
                if let Some(next) = next {
                    reply["NextToken"] = json!(next);
                }
                Some(Answer::json(200, reply))
            };
            let items = |from: usize| -> Vec<Value> {
                (from..from + 400)
                    .map(|number| json!({ "id": { "N": number.to_string() }, "a": { "S": "x" } }))
                    .collect()
            };
            match body["NextToken"].as_str() {
                None => page(Vec::new(), Some("one")),
                Some("one") => page(items(0), Some("two")),
                _ => page(items(400), Some("three")),
            }
        })
        .await;
        let result = provider
            .execute_query("", "SELECT * FROM \"orders\" WHERE a = 'x' LIMIT 1000")
            .await
            .expect("it runs");
        assert_eq!(result.columns, ["id", "a"]);
        assert_eq!(result.rows.len(), MAX_RESULT_ROWS);
        let log = log.lock().expect("the log");
        let sent: Vec<Value> = log
            .iter()
            .filter(|received| operation(received) == "ExecuteStatement")
            .map(Received::json)
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent[0]["Statement"],
            "SELECT * FROM \"orders\" WHERE a = 'x'"
        );
        assert!(sent[0].get("Limit").is_none(), "{}", sent[0]);
    }

    #[tokio::test]
    async fn a_whole_table_is_exported_with_a_scan() {
        let (provider, log) = server(|received| {
            let start = received.json()["ExclusiveStartKey"]["id"]["N"]
                .as_str()
                .map(str::to_string);
            Some(match (operation(received), start.as_deref()) {
                ("Scan", None) => Answer::json(
                    200,
                    json!({ "Items": [{ "id": { "N": "1" }, "a": { "S": "x" } }],
                            "LastEvaluatedKey": { "id": { "N": "1" } } }),
                ),
                ("Scan", Some("1")) => Answer::json(
                    200,
                    json!({ "Items": [], "LastEvaluatedKey": { "id": { "N": "5" } } }),
                ),
                ("Scan", _) => Answer::json(
                    200,
                    json!({ "Items": [{ "id": { "N": "9" }, "late": { "BOOL": true } }] }),
                ),
                (other, _) => Answer::text(500, other),
            })
        })
        .await;
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "SELECT * FROM \"orders\"", &mut sink)
            .await
            .expect("it streams");
        assert_eq!(count, 2);
        assert_eq!(sink.columns, ["id", "a", OTHER_FIELDS_COLUMN]);
        assert_eq!(sink.rows[1][2].as_deref(), Some("{\"late\":true}"));
        assert_eq!(
            operations(&log),
            ["ListTables", "DescribeTable", "Scan", "Scan", "Scan"]
        );
    }

    #[tokio::test]
    async fn a_refusal_is_told_in_the_words_of_the_service() {
        let (provider, log) = server(|_| {
            Some(Answer::json(
                400,
                json!({ "__type": "com.amazonaws.dynamodb.v20120810#ValidationException",
                        "message": "Statement wasn't well formed" }),
            ))
        })
        .await;
        let error = provider
            .execute_query("", "SELECT nonsense")
            .await
            .expect_err("it is refused");
        assert!(
            format!("{error:#}").contains("Statement wasn't well formed (ValidationException)"),
            "{error:#}"
        );
        let error = provider
            .execute_read_only("", "DELETE FROM \"orders\" WHERE id = 1")
            .await
            .expect_err("a write is refused");
        assert!(read_only::is_refusal(&error), "{error:#}");
        assert_eq!(operations(&log), ["ListTables", "ExecuteStatement"]);
    }
}

/// Integration tests against DynamoDB Local.
///
/// Set DYNAMODB_TEST_URL, for example `http://localhost:8000`, then use
/// `cargo test -p db_client -- --include-ignored` to execute. The tests refuse
/// to run against Amazon's own service.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::document_rows::CollectedRows;
    use aws_sdk_dynamodb::types::{AttributeDefinition, BillingMode, ScalarAttributeType};
    use reqwest::Url;
    use uuid::Uuid;

    const ITEMS: usize = 620;

    async fn provider_from_env() -> DynamoDbProvider {
        let url = std::env::var("DYNAMODB_TEST_URL")
            .unwrap_or_else(|_| panic!("DYNAMODB_TEST_URL env var required for integration tests"));
        let url = Url::parse(&url).expect("the variable is a URL");
        let host = url.host_str().unwrap_or("localhost").to_string();
        assert!(!Endpoint::of_host(&host).is_aws, "a local server is meant");
        let config = ConnectionConfig {
            driver: DatabaseDriver::DynamoDb,
            host,
            port: url.port().unwrap_or(8000),
            username: "test".to_string(),
            password: "test".to_string(),
            database: Some(LOCAL_REGION.to_string()),
            ..ConnectionConfig::default()
        };
        DynamoDbProvider::connect(&config)
            .await
            .expect("Failed to connect")
    }

    async fn check(provider: &DynamoDbProvider, table: &str) -> Result<()> {
        for number in 0..ITEMS {
            provider
                .execute_query(
                    "",
                    &format!(
                        "INSERT INTO \"{table}\" VALUE {{'id': {number}, 'name': 'item {number}', 'tags': ['a', 1]}}"
                    ),
                )
                .await?;
        }
        let tables = provider.list_tables("").await?;
        anyhow::ensure!(tables.iter().any(|found| found.name == table), "{tables:?}");
        let columns: Vec<(String, String)> = provider
            .describe_table("", table)
            .await?
            .into_iter()
            .map(|column| (column.name, column.data_type))
            .collect();
        let column = |name: &str, kind: &str| (name.to_string(), kind.to_string());
        anyhow::ensure!(
            columns
                == [
                    column("id", "number"),
                    column("name", "string"),
                    column("tags", "list")
                ],
            "{columns:?}"
        );
        let ddl = provider.get_table_ddl("", table).await?;
        anyhow::ensure!(ddl.contains("\"KeyType\": \"HASH\""), "{ddl}");

        let preview = DatabaseDriver::DynamoDb
            .preview_query(table.into(), 5)
            .context("a preview")?;
        let preview = provider.execute_query("", &preview).await?;
        anyhow::ensure!(preview.rows.len() == 5, "{preview:?}");
        anyhow::ensure!(preview.columns == ["id", "name", "tags"], "{preview:?}");
        let all = provider
            .execute_read_only("", &format!("SELECT * FROM \"{table}\""))
            .await?;
        anyhow::ensure!(all.rows.len() == MAX_RESULT_ROWS);
        let one = provider
            .execute_query("", &format!("SELECT name FROM \"{table}\" WHERE id = 7"))
            .await?;
        anyhow::ensure!(one.rows == [[Some("item 7".to_string())]], "{one:?}");

        for query in [
            format!("SELECT * FROM \"{table}\""),
            format!("SELECT id FROM \"{table}\" WHERE id >= 0"),
        ] {
            let mut sink = CollectedRows::default();
            let count = provider
                .execute_query_streaming("", &query, &mut sink)
                .await?;
            anyhow::ensure!(
                count == ITEMS as u64 && sink.rows.len() == ITEMS,
                "{query}: {count}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local (set DYNAMODB_TEST_URL)"]
    async fn dynamodb_lists_describes_reads_and_streams() {
        let provider = provider_from_env().await;
        let table = format!("zdbt-{}", Uuid::new_v4().simple());
        provider
            .client
            .create_table()
            .table_name(&table)
            .billing_mode(BillingMode::PayPerRequest)
            .key_schema(
                KeySchemaElement::builder()
                    .attribute_name("id")
                    .key_type(KeyType::Hash)
                    .build()
                    .expect("a key"),
            )
            .attribute_definitions(
                AttributeDefinition::builder()
                    .attribute_name("id")
                    .attribute_type(ScalarAttributeType::N)
                    .build()
                    .expect("an attribute"),
            )
            .send()
            .await
            .map_err(failure)
            .expect("Failed to create the scratch table");
        let outcome = check(&provider, &table).await;
        provider
            .drop_table("", &table)
            .await
            .expect("Failed to clean up the scratch table");
        outcome.expect("Test assertions failed");
    }
}
