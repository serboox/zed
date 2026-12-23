use anyhow::{Context as _, Result};
use async_trait::async_trait;
use redis::AsyncCommands;
use redis::aio::ConnectionLike;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::provider::DbProvider;
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};
use crate::tls::tls_connector;

const TLS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RedisProvider {
    client: redis::Client,
    encryption: Option<Encryption>,
    db_index: i64,
    /// Redis or Valkey, which answer alike.
    driver: DatabaseDriver,
}

/// The client can encrypt by itself, but it knows no mode that checks the authority
/// and not the name, so it is given a stream that is encrypted already.
struct Encryption {
    connector: TlsConnector,
    host: String,
    port: u16,
}

impl Encryption {
    async fn open(&self) -> Result<TlsStream<TcpStream>> {
        let Self {
            connector,
            host,
            port,
        } = self;
        let name = ServerName::try_from(host.clone())
            .with_context(|| format!("`{host}` cannot be a server name"))?;
        let opening = async {
            let stream = TcpStream::connect((host.as_str(), *port))
                .await
                .with_context(|| format!("Cannot connect to {host}:{port}"))?;
            stream.set_nodelay(true)?;
            connector.connect(name, stream).await.with_context(|| {
                format!("The TLS handshake with {host}:{port} failed. Does this port speak TLS?")
            })
        };
        tokio::time::timeout(TLS_CONNECT_TIMEOUT, opening)
            .await
            .with_context(|| format!("{host}:{port} did not answer in time"))?
    }
}

struct Connection {
    commands: redis::aio::MultiplexedConnection,
    /// What moves the bytes of an encrypted connection. The client stops its own by
    /// itself, and this one would wait for the answer to a command nobody waits for.
    driver: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(driver) = &self.driver {
            driver.abort();
        }
    }
}

impl ConnectionLike for Connection {
    fn req_packed_command<'a>(
        &'a mut self,
        command: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        self.commands.req_packed_command(command)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        commands: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        self.commands.req_packed_commands(commands, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.commands.get_db()
    }
}

impl RedisProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let url = build_redis_url(config);
        let driver = config.driver;
        let client = redis::Client::open(url)
            .with_context(|| format!("Failed to create the client of {driver}"))?;

        let db_index: i64 = config
            .database
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let encryption = tls_connector(config)?.map(|connector| Encryption {
            connector,
            host: config
                .host
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
            port: config.port,
        });
        let provider = Self {
            client,
            encryption,
            db_index,
            driver,
        };
        provider
            .ping()
            .await
            .with_context(|| format!("Failed to connect to {driver}"))?;
        Ok(provider)
    }

    async fn connection(&self) -> Result<Connection> {
        let mut conn = match &self.encryption {
            None => Connection {
                commands: self
                    .client
                    .get_multiplexed_async_connection()
                    .await
                    .with_context(|| format!("Failed to get a connection to {}", self.driver))?,
                driver: None,
            },
            Some(encryption) => {
                let stream = encryption.open().await?;
                let settings = &self.client.get_connection_info().redis;
                let (commands, driver) = redis::aio::MultiplexedConnection::new(settings, stream)
                    .await
                    .with_context(|| format!("Failed to sign in to {}", self.driver))?;
                Connection {
                    commands,
                    driver: Some(tokio::spawn(driver)),
                }
            }
        };
        if self.db_index != 0 {
            redis::cmd("SELECT")
                .arg(self.db_index)
                .exec_async(&mut conn)
                .await
                .with_context(|| format!("Failed to SELECT the database of {}", self.driver))?;
        }
        Ok(conn)
    }
}

fn build_redis_url(config: &ConnectionConfig) -> String {
    if config.password.is_empty() {
        format!("redis://{}:{}", config.host, config.port)
    } else {
        // Connections to Redis are saved with a user name that was never sent.
        let username = if config.driver == DatabaseDriver::Valkey {
            urlencoding_encode(config.username.trim())
        } else {
            String::new()
        };
        format!(
            "redis://{username}:{}@{}:{}",
            urlencoding_encode(&config.password),
            config.host,
            config.port,
        )
    }
}

fn urlencoding_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char);
            }
            other => {
                output.push('%');
                output.push(char::from_digit((other >> 4) as u32, 16).unwrap_or('0'));
                output.push(char::from_digit((other & 0xf) as u32, 16).unwrap_or('0'));
            }
        }
    }
    output
}

fn redis_value_to_string(value: &redis::Value) -> Option<String> {
    match value {
        redis::Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        redis::Value::SimpleString(s) => Some(s.clone()),
        redis::Value::Int(n) => Some(n.to_string()),
        redis::Value::Nil => None,
        redis::Value::Boolean(b) => Some(b.to_string()),
        redis::Value::Double(d) => Some(d.to_string()),
        redis::Value::BigNumber(n) => Some(n.to_string()),
        redis::Value::VerbatimString { text, .. } => Some(text.clone()),
        redis::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().filter_map(redis_value_to_string).collect();
            Some(parts.join(", "))
        }
        redis::Value::Map(pairs) => {
            let parts: Vec<String> = pairs
                .iter()
                .map(|(k, v)| {
                    let key = redis_value_to_string(k).unwrap_or_default();
                    let val = redis_value_to_string(v).unwrap_or_default();
                    format!("{}: {}", key, val)
                })
                .collect();
            Some(parts.join(", "))
        }
        _ => Some(format!("{:?}", value)),
    }
}

/// Whether the reply to a command that changes something is more than a count or an
/// `OK`: `LPOP` and `HGETDEL` return what they took out.
fn returns_data(value: &redis::Value) -> bool {
    !matches!(
        value,
        redis::Value::Nil
            | redis::Value::Okay
            | redis::Value::Int(_)
            | redis::Value::SimpleString(_)
    )
}

/// The words of a command. One in quotes keeps its spaces, and in double quotes
/// a backslash writes what cannot be typed, as on the command line of the server.
/// A quote inside a word is a character of it, so that JSON without spaces needs
/// no quoting.
pub(crate) fn command_arguments(text: &str) -> Result<Vec<Vec<u8>>> {
    let mut arguments = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        if first != '"' && first != '\'' {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (word, after) = rest.split_at(end);
            arguments.push(word.as_bytes().to_vec());
            rest = after.trim_start();
            continue;
        }
        let (argument, after) = quoted_argument(&rest[1..], first)?;
        anyhow::ensure!(
            after.is_empty() || after.starts_with(char::is_whitespace),
            "a closing quote must be followed by a space: {after:?}"
        );
        arguments.push(argument);
        rest = after.trim_start();
    }
    Ok(arguments)
}

/// Reads up to the closing `quote` and returns what follows it as well.
fn quoted_argument(text: &str, quote: char) -> Result<(Vec<u8>, &str)> {
    let mut argument = Vec::new();
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        rest = &rest[character.len_utf8()..];
        if character == quote {
            return Ok((argument, rest));
        }
        let escaped = (character == '\\')
            .then(|| rest.chars().next())
            .flatten()
            .filter(|escaped| quote == '"' || *escaped == '\'');
        let Some(escaped) = escaped else {
            argument.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        };
        rest = &rest[escaped.len_utf8()..];
        if escaped == 'x'
            && let Some(digits) = rest.get(..2)
            && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
        {
            argument.push(u8::from_str_radix(digits, 16)?);
            rest = &rest[2..];
            continue;
        }
        let written = match escaped {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'b' => '\u{8}',
            'a' => '\u{7}',
            other => other,
        };
        argument.extend_from_slice(written.encode_utf8(&mut [0; 4]).as_bytes());
    }
    anyhow::bail!("the quote {quote} is not closed")
}

fn is_read_command(cmd: &str) -> bool {
    matches!(
        cmd.to_uppercase().as_str(),
        "GET"
            | "MGET"
            | "GETRANGE"
            | "STRLEN"
            | "HGET"
            | "HMGET"
            | "HGETALL"
            | "HKEYS"
            | "HVALS"
            | "HLEN"
            | "HEXISTS"
            | "LRANGE"
            | "LLEN"
            | "LINDEX"
            | "SMEMBERS"
            | "SCARD"
            | "SISMEMBER"
            | "SUNION"
            | "SINTER"
            | "SDIFF"
            | "ZRANGE"
            | "ZRANGEBYSCORE"
            | "ZRANK"
            | "ZCARD"
            | "ZSCORE"
            | "ZCOUNT"
            | "KEYS"
            | "SCAN"
            | "TYPE"
            | "TTL"
            | "PTTL"
            | "EXISTS"
            | "OBJECT"
            | "DEBUG"
            | "INFO"
            | "CONFIG"
            | "DBSIZE"
            | "TIME"
            | "PING"
            | "ECHO"
            | "RANDOMKEY"
            | "DUMP"
            | "PERSIST"
            | "EXPIRETIME"
            | "PEXPIRETIME"
    )
}

#[async_trait]
impl DbProvider for RedisProvider {
    async fn ping(&self) -> Result<()> {
        let mut conn = self.connection().await?;
        let _: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .context("PING failed")?;
        Ok(())
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let mut conn = self.connection().await?;
        let info: String = redis::cmd("INFO")
            .arg("keyspace")
            .query_async(&mut conn)
            .await
            .context("INFO keyspace failed")?;

        let mut databases: Vec<DatabaseInfo> = (0..16)
            .map(|i| DatabaseInfo {
                name: format!("db{}", i),
            })
            .collect();

        for line in info.lines() {
            if let Some(rest) = line.strip_prefix("db") {
                if let Some(colon) = rest.find(':') {
                    let idx_str = &rest[..colon];
                    if let Ok(idx) = idx_str.parse::<usize>() {
                        if idx < databases.len() {
                            let keys: u64 = rest[colon + 1..]
                                .split(',')
                                .find_map(|part| {
                                    part.trim()
                                        .strip_prefix("keys=")
                                        .and_then(|k| k.parse().ok())
                                })
                                .unwrap_or(0);
                            databases[idx].name = format!("db{} ({} keys)", idx, keys);
                        }
                    }
                }
            }
        }

        Ok(databases)
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let mut conn = self.connection().await?;

        let db_index: i64 = database
            .trim_start_matches("db")
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(self.db_index);

        redis::cmd("SELECT")
            .arg(db_index)
            .exec_async(&mut conn)
            .await
            .context("SELECT database failed")?;

        let keys: Vec<String> = redis::cmd("KEYS")
            .arg("*")
            .query_async(&mut conn)
            .await
            .context("KEYS * failed")?;

        let mut tables = Vec::with_capacity(keys.len());
        for key in keys {
            let key_type: String = conn
                .key_type(&key)
                .await
                .unwrap_or_else(|_| "string".to_string());
            let kind = if key_type == "hash" {
                TableKind::Table
            } else {
                TableKind::View
            };
            tables.push(TableInfo { name: key, kind });
        }

        tables.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tables)
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let mut conn = self.connection().await?;

        let db_index: i64 = database
            .trim_start_matches("db")
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(self.db_index);

        redis::cmd("SELECT")
            .arg(db_index)
            .exec_async(&mut conn)
            .await
            .context("SELECT database failed")?;

        let key_type: String = conn.key_type(table).await.context("TYPE failed")?;

        match key_type.as_str() {
            "hash" => {
                let fields: Vec<String> = conn.hkeys(table).await.context("HKEYS failed")?;
                Ok(fields
                    .into_iter()
                    .map(|name| ColumnInfo {
                        name,
                        data_type: "string".to_string(),
                        is_nullable: true,
                        column_key: None,
                        default_value: None,
                        extra: String::new(),
                    })
                    .collect())
            }
            "list" => Ok(vec![ColumnInfo {
                name: "element".to_string(),
                data_type: "string".to_string(),
                is_nullable: false,
                column_key: None,
                default_value: None,
                extra: "list".to_string(),
            }]),
            "set" => Ok(vec![ColumnInfo {
                name: "member".to_string(),
                data_type: "string".to_string(),
                is_nullable: false,
                column_key: None,
                default_value: None,
                extra: "set".to_string(),
            }]),
            "zset" => Ok(vec![
                ColumnInfo {
                    name: "member".to_string(),
                    data_type: "string".to_string(),
                    is_nullable: false,
                    column_key: None,
                    default_value: None,
                    extra: "zset".to_string(),
                },
                ColumnInfo {
                    name: "score".to_string(),
                    data_type: "float".to_string(),
                    is_nullable: false,
                    column_key: None,
                    default_value: None,
                    extra: String::new(),
                },
            ]),
            _ => Ok(vec![ColumnInfo {
                name: "value".to_string(),
                data_type: "string".to_string(),
                is_nullable: true,
                column_key: None,
                default_value: None,
                extra: key_type,
            }]),
        }
    }

    async fn get_database_ddl(&self, _database: &str) -> Result<String> {
        Ok(format!(
            "-- {} is schemaless; there is no CREATE DATABASE statement.\n",
            self.driver
        ))
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let mut conn = self.connection().await?;

        let db_index: i64 = database
            .trim_start_matches("db")
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(self.db_index);

        redis::cmd("SELECT")
            .arg(db_index)
            .exec_async(&mut conn)
            .await
            .context("SELECT database failed")?;

        let key_type: String = conn.key_type(table).await.context("TYPE failed")?;
        let ttl: i64 = redis::cmd("TTL")
            .arg(table)
            .query_async(&mut conn)
            .await
            .unwrap_or(-1);
        let ttl_note = if ttl < 0 {
            "no expiry".to_string()
        } else {
            format!("TTL {}s", ttl)
        };

        let content = match key_type.as_str() {
            "hash" => {
                let pairs: Vec<(String, String)> =
                    conn.hgetall(table).await.context("HGETALL failed")?;
                let fields: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| format!("  {} = {:?}", k, v))
                    .collect();
                format!(
                    "-- hash ({})\nHSET {}\n{}",
                    ttl_note,
                    table,
                    fields.join("\n")
                )
            }
            "list" => {
                let items: Vec<String> = redis::cmd("LRANGE")
                    .arg(table)
                    .arg(0i64)
                    .arg(-1i64)
                    .query_async(&mut conn)
                    .await
                    .context("LRANGE failed")?;
                let elements: Vec<String> = items.iter().map(|v| format!("  {:?}", v)).collect();
                format!(
                    "-- list ({})\nRPUSH {}\n{}",
                    ttl_note,
                    table,
                    elements.join("\n")
                )
            }
            "set" => {
                let members: Vec<String> = conn.smembers(table).await.context("SMEMBERS failed")?;
                let elements: Vec<String> = members.iter().map(|v| format!("  {:?}", v)).collect();
                format!(
                    "-- set ({})\nSADD {}\n{}",
                    ttl_note,
                    table,
                    elements.join("\n")
                )
            }
            "zset" => {
                let pairs: Vec<(String, f64)> = redis::cmd("ZRANGE")
                    .arg(table)
                    .arg(0i64)
                    .arg(-1i64)
                    .arg("WITHSCORES")
                    .query_async(&mut conn)
                    .await
                    .context("ZRANGE failed")?;
                let elements: Vec<String> = pairs
                    .iter()
                    .map(|(m, s)| format!("  {:?} {}", m, s))
                    .collect();
                format!(
                    "-- zset ({})\nZADD {}\n{}",
                    ttl_note,
                    table,
                    elements.join("\n")
                )
            }
            _ => {
                let val: Option<String> = conn.get(table).await.context("GET failed")?;
                format!(
                    "-- string ({})\nSET {} {:?}",
                    ttl_note,
                    table,
                    val.unwrap_or_default()
                )
            }
        };

        Ok(content)
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        // The text goes out as a single command, so its first word is what it
        // does; only commands that do nothing but read are let through.
        crate::read_only::check_redis(query)?;
        self.execute_query(database, query).await
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut conn = self.connection().await?;

        let db_index: i64 = if !database.is_empty() {
            database
                .trim_start_matches("db")
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(self.db_index)
        } else {
            self.db_index
        };

        redis::cmd("SELECT")
            .arg(db_index)
            .exec_async(&mut conn)
            .await
            .context("SELECT database failed")?;

        let arguments = command_arguments(sql)?;
        let Some((name, arguments)) = arguments.split_first() else {
            return Ok(QueryResult {
                raw_documents: None,
                columns: vec![],
                rows: vec![],
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
            });
        };

        let cmd_name = String::from_utf8_lossy(name);
        let cmd_name = cmd_name.as_ref();
        let is_read = is_read_command(cmd_name) || crate::read_only::check_redis(sql).is_ok();

        let mut cmd = redis::cmd(cmd_name);
        for argument in arguments {
            cmd.arg(argument.as_slice());
        }

        let value: redis::Value = cmd
            .query_async(&mut conn)
            .await
            .with_context(|| format!("{} command execution failed", self.driver))?;

        let execution_time_ms = start.elapsed().as_millis() as u64;

        if !is_read && !returns_data(&value) {
            let rows_affected = match &value {
                redis::Value::Int(n) => *n as u64,
                redis::Value::SimpleString(_) => 1,
                _ => 0,
            };
            return Ok(QueryResult {
                raw_documents: None,
                columns: vec![],
                rows: vec![],
                rows_affected,
                execution_time_ms,
                timing: None,
            });
        }

        let (columns, rows) = format_redis_result(cmd_name, &value);
        let rows_affected = rows.len() as u64;
        Ok(QueryResult {
            raw_documents: None,
            columns,
            rows,
            rows_affected,
            execution_time_ms,
            timing: None,
        })
    }
}

fn format_redis_result(cmd: &str, value: &redis::Value) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let cmd_upper = cmd.to_uppercase();
    match value {
        redis::Value::Array(items) => match cmd_upper.as_str() {
            "HGETALL" => {
                let pairs: Vec<_> = items
                    .chunks(2)
                    .filter_map(|chunk| {
                        if chunk.len() == 2 {
                            let field = redis_value_to_string(&chunk[0]);
                            let val = redis_value_to_string(&chunk[1]);
                            Some(vec![field, val])
                        } else {
                            None
                        }
                    })
                    .collect();
                (vec!["field".to_string(), "value".to_string()], pairs)
            }
            "ZRANGE" if items.len() % 2 == 0 => {
                let pairs: Vec<_> = items
                    .chunks(2)
                    .filter_map(|chunk| {
                        if chunk.len() == 2 {
                            Some(vec![
                                redis_value_to_string(&chunk[0]),
                                redis_value_to_string(&chunk[1]),
                            ])
                        } else {
                            None
                        }
                    })
                    .collect();
                (vec!["member".to_string(), "score".to_string()], pairs)
            }
            _ => {
                let rows: Vec<_> = items
                    .iter()
                    .map(|v| vec![redis_value_to_string(v)])
                    .collect();
                (vec!["value".to_string()], rows)
            }
        },
        redis::Value::Map(pairs) => {
            let rows: Vec<_> = pairs
                .iter()
                .map(|(k, v)| vec![redis_value_to_string(k), redis_value_to_string(v)])
                .collect();
            (vec!["field".to_string(), "value".to_string()], rows)
        }
        _ => {
            let row = vec![redis_value_to_string(value)];
            (vec!["value".to_string()], vec![row])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RedisProvider, build_redis_url, command_arguments, is_read_command, returns_data,
        urlencoding_encode,
    };
    use crate::connection::SslMode;
    use crate::{ConnectionConfig, DatabaseDriver};
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn an_ssl_mode_encrypts_before_the_password_is_sent() {
        for driver in [DatabaseDriver::Redis, DatabaseDriver::Valkey] {
            assert!(driver.supports_ssl_mode(), "{driver}");
            for ssl_mode in [SslMode::Require, SslMode::Disabled] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("a port is free");
                let port = listener.local_addr().expect("it has an address").port();
                let config = ConnectionConfig {
                    driver,
                    host: "127.0.0.1".to_string(),
                    port,
                    password: "in-plain-text".to_string(),
                    ssl_mode,
                    ..ConnectionConfig::default()
                };
                let server = async {
                    let (mut stream, _) = listener.accept().await.expect("it connects");
                    let mut first = vec![0; 4096];
                    let length = stream.read(&mut first).await.expect("it is read");
                    first.truncate(length);
                    first
                };
                let (outcome, first) = tokio::join!(RedisProvider::connect(&config), server);
                assert!(outcome.is_err(), "the server says nothing");
                const TLS_HANDSHAKE: u8 = 22;
                let is_encrypted = first.first() == Some(&TLS_HANDSHAKE);
                assert_eq!(is_encrypted, ssl_mode != SslMode::Disabled, "{driver}");
                let first = String::from_utf8_lossy(&first).into_owned();
                assert_eq!(first.contains("in-plain-text"), !is_encrypted, "{first}");
            }
        }
    }

    #[tokio::test]
    async fn a_certificate_file_that_cannot_be_read_stops_the_connection() {
        let config = ConnectionConfig {
            driver: DatabaseDriver::Valkey,
            host: "127.0.0.1".to_string(),
            port: 1,
            ssl_mode: SslMode::VerifyFull,
            ssl_ca_path: Some("/no/such/authority.pem".to_string()),
            ..ConnectionConfig::default()
        };
        let Err(error) = RedisProvider::connect(&config).await else {
            panic!("there is no such file");
        };
        assert!(format!("{error:#}").contains("authority.pem"), "{error:#}");
    }

    #[test]
    fn only_valkey_signs_in_with_the_user_name_of_the_settings() {
        let url = |driver, password: &str| {
            build_redis_url(&ConnectionConfig {
                driver,
                host: "example.com".to_string(),
                port: 6379,
                username: "a b".to_string(),
                password: password.to_string(),
                ..ConnectionConfig::default()
            })
        };
        assert_eq!(
            url(DatabaseDriver::Valkey, "p@ss"),
            "redis://a%20b:p%40ss@example.com:6379"
        );
        assert_eq!(
            url(DatabaseDriver::Redis, "p@ss"),
            "redis://:p%40ss@example.com:6379"
        );
        assert_eq!(url(DatabaseDriver::Valkey, ""), "redis://example.com:6379");
    }

    #[test]
    fn a_write_that_returns_what_it_took_out_shows_it() {
        assert!(returns_data(&redis::Value::Array(Vec::new())));
        assert!(returns_data(&redis::Value::BulkString(b"a".to_vec())));
        for value in [
            redis::Value::Int(1),
            redis::Value::Okay,
            redis::Value::Nil,
            redis::Value::SimpleString("QUEUED".to_string()),
        ] {
            assert!(!returns_data(&value), "{value:?}");
        }
    }

    #[test]
    fn a_quoted_argument_keeps_its_spaces() {
        let words = |text: &str| {
            command_arguments(text)
                .expect("the command is read")
                .into_iter()
                .map(|word| String::from_utf8_lossy(&word).into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(words(""), Vec::<String>::new());
        assert_eq!(words("  GET   key "), ["GET", "key"]);
        assert_eq!(
            words(r#"SET greeting "two words""#),
            ["SET", "greeting", "two words"]
        );
        assert_eq!(words(r#"SET k ''"#), ["SET", "k", ""]);
        assert_eq!(words(r#"SET k 'it\'s \n'"#), ["SET", "k", r"it's \n"]);
        assert_eq!(
            words(r#"SET k "a\"b\\\n\x41\x42é""#),
            ["SET", "k", "a\"b\\\nABé"]
        );
        assert_eq!(
            words(r#"SET k {"a":"b"}"#),
            ["SET", "k", r#"{"a":"b"}"#],
            "a quote inside a word belongs to it"
        );
        assert_eq!(
            command_arguments(r#"SET k "\xff\x00""#).expect("read")[2],
            vec![0xff, 0]
        );
        assert!(command_arguments(r#"SET k "open"#).is_err());
        assert!(command_arguments(r#"SET k "a"b"#).is_err());
    }

    #[test]
    fn test_is_read_command() {
        assert!(is_read_command("GET"));
        assert!(is_read_command("get"));
        assert!(is_read_command("HGETALL"));
        assert!(is_read_command("KEYS"));
        assert!(!is_read_command("SET"));
        assert!(!is_read_command("DEL"));
        assert!(!is_read_command("HSET"));
    }

    #[test]
    fn test_urlencoding_encode() {
        assert_eq!(urlencoding_encode("simple"), "simple");
        assert_eq!(urlencoding_encode("p@ss!"), "p%40ss%21");
        assert_eq!(urlencoding_encode(""), "");
    }
}

/// Integration tests against a real Redis server.
///
/// Set REDIS_TEST_URL=redis://host:port before running, then use
/// `cargo test -p db_client -- --include-ignored` to execute.
#[cfg(test)]
mod integration_tests {
    use super::RedisProvider;
    use crate::provider::DbProvider;
    use crate::{ConnectionConfig, DatabaseDriver};
    use uuid::Uuid;

    fn test_config_from_env() -> Option<ConnectionConfig> {
        let url = std::env::var("REDIS_TEST_URL").ok()?;
        let url = url.strip_prefix("redis://")?;
        let (host, port_str) = url.split_once(':').unwrap_or((url, "6379"));
        let port: u16 = port_str.parse().unwrap_or(6379);

        Some(ConnectionConfig {
            id: Uuid::new_v4(),
            label: "test".to_string(),
            driver: DatabaseDriver::Redis,
            host: host.to_string(),
            port,
            username: String::new(),
            password: String::new(),
            database: None,
            auto_connect: false,
            ..ConnectionConfig::default()
        })
    }

    #[tokio::test]
    #[ignore]
    async fn test_ping() {
        let config =
            test_config_from_env().expect("REDIS_TEST_URL env var required for integration tests");
        let provider = RedisProvider::connect(&config)
            .await
            .expect("Failed to connect");
        provider.ping().await.expect("Ping failed");
    }

    #[tokio::test]
    #[ignore]
    async fn test_set_get_and_del_string_key_lifecycle() {
        let config =
            test_config_from_env().expect("REDIS_TEST_URL env var required for integration tests");
        let provider = RedisProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let key = format!("zdbt:{}", Uuid::new_v4().simple());

        provider
            .execute_query("", &format!("SET {key} hello"))
            .await
            .expect("Failed to SET");
        let after_set = provider
            .execute_query("", &format!("GET {key}"))
            .await
            .expect("Failed to GET");
        assert_eq!(after_set.rows[0][0].as_deref(), Some("hello"));

        provider
            .execute_query("", &format!("DEL {key}"))
            .await
            .expect("Failed to DEL");
        let after_del = provider
            .execute_query("", &format!("GET {key}"))
            .await
            .expect("Failed to GET after DEL");
        assert!(
            after_del.rows.is_empty() || after_del.rows[0][0].is_none(),
            "key must be gone after DEL"
        );
    }

    /// `SET` on an existing key always overwrites it -- Redis has no
    /// separate insert-vs-update path, so this is the closest thing to
    /// Redis's "upsert" and is worth proving explicitly rather than assuming.
    #[tokio::test]
    #[ignore]
    async fn test_set_upserts_an_existing_key() {
        let config =
            test_config_from_env().expect("REDIS_TEST_URL env var required for integration tests");
        let provider = RedisProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let key = format!("zdbt:{}", Uuid::new_v4().simple());

        provider
            .execute_query("", &format!("SET {key} 1"))
            .await
            .expect("Failed first SET (insert path)");
        provider
            .execute_query("", &format!("SET {key} 2"))
            .await
            .expect("Failed second SET (overwrite path)");

        let result = provider
            .execute_query("", &format!("GET {key}"))
            .await
            .expect("Failed to GET");
        assert_eq!(result.rows[0][0].as_deref(), Some("2"));

        provider
            .execute_query("", &format!("DEL {key}"))
            .await
            .expect("Failed to clean up scratch key");
    }

    #[tokio::test]
    #[ignore]
    async fn test_hash_field_crud() {
        let config =
            test_config_from_env().expect("REDIS_TEST_URL env var required for integration tests");
        let provider = RedisProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let key = format!("zdbt:{}", Uuid::new_v4().simple());

        provider
            .execute_query("", &format!("HSET {key} name bolt qty 10"))
            .await
            .expect("Failed to HSET");
        let after_hset = provider
            .execute_query("", &format!("HGETALL {key}"))
            .await
            .expect("Failed to HGETALL");
        assert!(
            after_hset
                .rows
                .iter()
                .any(|r| r[0].as_deref() == Some("name") && r[1].as_deref() == Some("bolt")),
            "HGETALL rows are shaped [field, value]: {:?}",
            after_hset.rows
        );

        provider
            .execute_query("", &format!("HSET {key} qty 20"))
            .await
            .expect("Failed to update hash field");
        let updated = provider
            .execute_query("", &format!("HGET {key} qty"))
            .await
            .expect("Failed to HGET");
        assert_eq!(updated.rows[0][0].as_deref(), Some("20"));

        provider
            .execute_query("", &format!("HDEL {key} qty"))
            .await
            .expect("Failed to HDEL");
        let after_hdel = provider
            .execute_query("", &format!("HGET {key} qty"))
            .await
            .expect("Failed to HGET after HDEL");
        assert!(
            after_hdel.rows.is_empty() || after_hdel.rows[0][0].is_none(),
            "field must be gone after HDEL"
        );

        provider
            .execute_query("", &format!("DEL {key}"))
            .await
            .expect("Failed to clean up scratch key");
    }

    #[tokio::test]
    #[ignore]
    async fn test_execute_query_targets_the_selected_database_index() {
        let config =
            test_config_from_env().expect("REDIS_TEST_URL env var required for integration tests");
        let provider = RedisProvider::connect(&config)
            .await
            .expect("Failed to connect");
        let key = format!("zdbt:{}", Uuid::new_v4().simple());

        provider
            .execute_query("db1", &format!("SET {key} in-db-one"))
            .await
            .expect("Failed to SET in db1");

        let from_db0 = provider
            .execute_query("db0", &format!("GET {key}"))
            .await
            .expect("Failed to GET from db0");
        assert!(
            from_db0.rows.is_empty() || from_db0.rows[0][0].is_none(),
            "a key set in db1 must not be visible from db0"
        );

        let from_db1 = provider
            .execute_query("db1", &format!("GET {key}"))
            .await
            .expect("Failed to GET from db1");
        assert_eq!(from_db1.rows[0][0].as_deref(), Some("in-db-one"));

        provider
            .execute_query("db1", &format!("DEL {key}"))
            .await
            .expect("Failed to clean up scratch key");
    }
}

/// Integration tests against a real Valkey server.
///
/// Set VALKEY_TEST_URL=redis://host:port, or redis://user:password@host:port. The
/// expiry of the fields of a hash needs version 9. VALKEY_TEST_TLS_URL is the same for
/// a port with TLS, and VALKEY_TEST_CA the authority that signed its certificate.
#[cfg(test)]
mod valkey_integration_tests {
    use super::RedisProvider;
    use crate::connection::SslMode;
    use crate::provider::DbProvider;
    use crate::{ConnectionConfig, DatabaseDriver};
    use uuid::Uuid;

    fn config_from_env() -> ConnectionConfig {
        config_from("VALKEY_TEST_URL")
    }

    fn config_from(variable: &str) -> ConnectionConfig {
        let url = std::env::var(variable).expect("the address is needed");
        let url = reqwest::Url::parse(&url).expect("it is an address");
        ConnectionConfig {
            driver: DatabaseDriver::Valkey,
            host: url.host_str().expect("a host").to_string(),
            port: url.port().unwrap_or(6379),
            username: url.username().to_string(),
            password: url.password().unwrap_or_default().to_string(),
            ..ConnectionConfig::default()
        }
    }

    #[tokio::test]
    #[ignore = "requires a Valkey server (set VALKEY_TEST_URL)"]
    async fn valkey_is_opened_and_names_itself() {
        let provider = RedisProvider::connect(&config_from_env())
            .await
            .expect("Failed to connect");
        let info = provider
            .execute_read_only("", "INFO server")
            .await
            .expect("INFO runs");
        let info = info.rows[0][0].clone().expect("a text");
        assert!(info.contains("server_name:valkey"), "{info}");
        assert!(info.contains("valkey_version:"), "{info}");
        assert_eq!(provider.list_databases().await.expect("a list").len(), 16);
    }

    #[tokio::test]
    #[ignore = "requires a Valkey server with TLS (set VALKEY_TEST_TLS_URL and VALKEY_TEST_CA)"]
    async fn valkey_is_read_over_tls() {
        let authority = std::env::var("VALKEY_TEST_CA").expect("VALKEY_TEST_CA is needed");
        for driver in [DatabaseDriver::Valkey, DatabaseDriver::Redis] {
            for (ssl_mode, ssl_ca_path) in [
                (SslMode::Require, None),
                (SslMode::VerifyCa, Some(authority.clone())),
                (SslMode::VerifyFull, Some(authority.clone())),
            ] {
                let config = ConnectionConfig {
                    driver,
                    ssl_mode,
                    ssl_ca_path,
                    ..config_from("VALKEY_TEST_TLS_URL")
                };
                let provider = RedisProvider::connect(&config)
                    .await
                    .unwrap_or_else(|error| panic!("{driver} {ssl_mode:?}: {error:#}"));
                provider.ping().await.expect("it answers again");
            }
        }
        let config = ConnectionConfig {
            ssl_mode: SslMode::VerifyFull,
            ..config_from("VALKEY_TEST_TLS_URL")
        };
        assert!(
            RedisProvider::connect(&config).await.is_err(),
            "the system does not know the authority of a test"
        );
    }

    #[tokio::test]
    #[ignore = "requires a Valkey server (set VALKEY_TEST_URL)"]
    async fn valkey_refuses_a_wrong_password() {
        let config = ConnectionConfig {
            username: "nobody".to_string(),
            password: "certainly wrong".to_string(),
            ..config_from_env()
        };
        assert!(RedisProvider::connect(&config).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires a Valkey 9 server (set VALKEY_TEST_URL)"]
    async fn valkey_lets_the_fields_of_a_hash_expire() {
        let provider = RedisProvider::connect(&config_from_env())
            .await
            .expect("Failed to connect");
        let key = format!("zdbt:{}", Uuid::new_v4().simple());
        provider
            .execute_query("", &format!("HSET {key} name bolt size 5"))
            .await
            .expect("HSET runs");
        let expires = provider
            .execute_query("", &format!("HEXPIRE {key} 600 FIELDS 1 name"))
            .await;
        let left = provider
            .execute_read_only("", &format!("HTTL {key} FIELDS 2 name size"))
            .await;
        let refused = provider
            .execute_guarded("", &format!("HGETDEL {key} FIELDS 1 name"))
            .await;
        provider
            .execute_query("", &format!("DEL {key}"))
            .await
            .expect("Failed to clean up the scratch key");
        assert_eq!(expires.expect("it runs").rows, [[Some("1".to_string())]]);
        let left = left.expect("it runs");
        assert!(left.rows[0][0].as_deref() > Some("0"), "{:?}", left.rows);
        assert_eq!(left.rows[1][0].as_deref(), Some("-1"));
        assert!(crate::read_only::is_refusal(
            &refused.expect_err("it deletes")
        ));
    }
}
