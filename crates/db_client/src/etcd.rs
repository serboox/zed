use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Map, Value, json};

use crate::MAX_RESULT_ROWS;
use crate::connection::ConnectionConfig;
use crate::document_rows::CollectedRows;
use crate::http_api::{base_url, build_client, read_body};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::NotARead;
use crate::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind, UserInfo};
use crate::whole_table::{Operation, WholeTableChange};

/// A store has no databases, so the tree has one entry with the name of the server.
const ONLY_DATABASE: &str = "etcd";
const DEFAULT_PORT: u16 = 2379;

/// A value may be 1.5 MB, so a page is kept small.
const KEYS_IN_A_PAGE: usize = 200;
const MOST_PREFIXES: usize = 500;
const MOST_PREFIX_REQUESTS: usize = 500;
/// The last entry of a list of prefixes that is not complete.
const MORE_PREFIXES: &str = "… more prefixes are not listed";

/// Marks a key or a value that is not text. Text that begins with the mark itself is
/// written the same way, so that the mark always means one thing.
const BINARY_MARK: &str = "base64:";

const KEY_COLUMN: &str = "key";
const VALUE_COLUMN: &str = "value";
const MOD_REVISION_COLUMN: &str = "mod_revision";
const LEASE_COLUMN: &str = "lease";
const COLUMNS: [(&str, &str); 6] = [
    (KEY_COLUMN, "bytes"),
    (VALUE_COLUMN, "bytes"),
    ("version", "int64"),
    ("create_revision", "int64"),
    (MOD_REVISION_COLUMN, "int64"),
    (LEASE_COLUMN, "int64"),
];

/// `Unauthenticated` and `Unavailable` among the codes of gRPC.
const CODE_UNAUTHENTICATED: i64 = 16;
const CODE_UNAVAILABLE: i64 = 14;

pub(crate) fn cell_of(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.starts_with(BINARY_MARK) => text.to_string(),
        _ => format!("{BINARY_MARK}{}", BASE64.encode(bytes)),
    }
}

fn bytes_of_cell(cell: &str) -> Vec<u8> {
    cell.strip_prefix(BINARY_MARK)
        .and_then(|encoded| BASE64.decode(encoded).ok())
        .unwrap_or_else(|| cell.as_bytes().to_vec())
}

/// Writes `bytes` as an argument that the reader of commands takes back unchanged.
fn quote_argument(bytes: &[u8]) -> String {
    let is_plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"/_.:@%+=,-".contains(byte);
    if !bytes.is_empty() && !bytes.starts_with(b"-") && bytes.iter().all(is_plain) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut quoted = String::from("\"");
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '"' | '\\' => {
                    quoted.push('\\');
                    quoted.push(character);
                }
                '\n' => quoted.push_str("\\n"),
                '\t' => quoted.push_str("\\t"),
                '\r' => quoted.push_str("\\r"),
                character if character.is_ascii_control() => {
                    quoted.push_str(&format!("\\x{:02x}", character as u32));
                }
                character => quoted.push(character),
            }
        }
        for byte in chunk.invalid() {
            quoted.push_str(&format!("\\x{byte:02x}"));
        }
    }
    quoted.push('"');
    quoted
}

/// The words a command can begin with.
pub const COMMANDS: &[&str] = &["get", "put", "del", "lease", "member", "endpoint", "alarm"];
/// The second words of the commands that have one.
pub const SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("lease", &["list", "timetolive", "grant", "revoke"]),
    ("member", &["list"]),
    ("endpoint", &["status"]),
    ("alarm", &["list"]),
];
pub const GET_FLAGS: &[&str] = &[
    "--prefix",
    "--from-key",
    "--limit",
    "--keys-only",
    "--count-only",
    "--rev",
    "--order",
    "--sort-by",
    "--consistency",
];
pub const PUT_FLAGS: &[&str] = &["--lease", "--ignore-lease", "--if-mod-revision"];
pub const DELETE_FLAGS: &[&str] = &["--prefix", "--from-key", "--if-mod-revision"];
pub const TIME_TO_LIVE_FLAGS: &[&str] = &["--keys"];

/// Flags that are there or not, and take no value after a space.
const SWITCHES: &[&str] = &[
    "--prefix",
    "--from-key",
    "--keys-only",
    "--count-only",
    "--ignore-lease",
    "--keys",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Command,
    /// `list` in `lease list`.
    Subcommand,
    Flag,
    /// A whole number that stands alone.
    Number,
    /// An argument with a quote in it.
    Text,
    Argument,
    Comment,
    Separator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub range: Range<usize>,
    /// What the argument stands for once its quotes are read.
    value: Vec<u8>,
    is_closed: bool,
}

/// The tokens of a console of commands. A command ends with its line or at a `;`; a
/// backslash at the end of a line continues it, and quotes may hold line breaks.
pub fn tokens(text: &str) -> Vec<Token> {
    let bytes = text.as_bytes();
    let at = |index: usize| bytes.get(index).copied();
    let mut tokens: Vec<Token> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut index = 0;
    while let Some(byte) = at(index) {
        let start = index;
        match byte {
            b'\n' | b';' => {
                index += 1;
                words.clear();
                tokens.push(Token {
                    kind: TokenKind::Separator,
                    range: start..index,
                    value: Vec::new(),
                    is_closed: true,
                });
                continue;
            }
            b'\\' if at(index + 1) == Some(b'\n') => {
                index += 2;
                continue;
            }
            b'\\' if at(index + 1) == Some(b'\r') && at(index + 2) == Some(b'\n') => {
                index += 3;
                continue;
            }
            byte if byte.is_ascii_whitespace() => {
                index += 1;
                continue;
            }
            b'#' if words.is_empty() => {
                while at(index).is_some_and(|byte| byte != b'\n') {
                    index += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::Comment,
                    range: start..index,
                    value: Vec::new(),
                    is_closed: true,
                });
                continue;
            }
            _ => {}
        }
        let argument = read_argument(bytes, start);
        index = argument.end;
        let word = String::from_utf8_lossy(&argument.value).into_owned();
        let kind = if argument.has_quotes {
            TokenKind::Text
        } else if is_a_command_word(&words, &word) {
            if words.is_empty() {
                TokenKind::Command
            } else {
                TokenKind::Subcommand
            }
        } else if word.starts_with("--") {
            TokenKind::Flag
        } else if word.bytes().all(|byte| byte.is_ascii_digit()) {
            TokenKind::Number
        } else {
            TokenKind::Argument
        };
        // `etcdctl get key` pasted from a terminal is the same command.
        if !(words.is_empty() && word == "etcdctl") {
            words.push(word);
        }
        tokens.push(Token {
            kind,
            range: start..index,
            value: argument.value,
            is_closed: argument.is_closed,
        });
    }
    tokens
}

fn is_a_command_word(before: &[String], word: &str) -> bool {
    match before {
        [] => word == "etcdctl" || COMMANDS.contains(&word),
        [first] => SUBCOMMANDS
            .iter()
            .any(|(command, seconds)| command == first && seconds.contains(&word)),
        _ => false,
    }
}

struct Argument {
    value: Vec<u8>,
    end: usize,
    has_quotes: bool,
    is_closed: bool,
}

/// Reads one argument the way a shell does, with `\xHH` in double quotes for a byte
/// that is no text. A quote that is never closed ends with its line.
fn read_argument(bytes: &[u8], start: usize) -> Argument {
    let at = |index: usize| bytes.get(index).copied();
    let mut argument = Argument {
        value: Vec::new(),
        end: start,
        has_quotes: false,
        is_closed: true,
    };
    let mut index = start;
    while let Some(byte) = at(index) {
        match byte {
            b'\'' | b'"' => {
                argument.has_quotes = true;
                match read_quoted(bytes, index) {
                    Some((value, end)) => {
                        argument.value.extend(value);
                        index = end;
                    }
                    None => {
                        argument.is_closed = false;
                        index = bytes
                            .iter()
                            .skip(index)
                            .position(|byte| *byte == b'\n')
                            .map_or(bytes.len(), |length| index + length);
                    }
                }
            }
            b'\\' => match at(index + 1) {
                None | Some(b'\n' | b'\r') => break,
                Some(escaped) => {
                    argument.value.push(escaped);
                    index += 2;
                }
            },
            b';' => break,
            byte if byte.is_ascii_whitespace() => break,
            byte => {
                argument.value.push(byte);
                index += 1;
            }
        }
    }
    // A backslash that ends the text stands for itself.
    if index == start {
        argument.value.extend(at(index));
        index += 1;
    }
    argument.end = index;
    argument
}

fn read_quoted(bytes: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let quote = *bytes.get(start)?;
    let mut value = Vec::new();
    let mut index = start + 1;
    loop {
        let byte = *bytes.get(index)?;
        if byte == quote {
            return Some((value, index + 1));
        }
        if byte != b'\\' || quote == b'\'' {
            value.push(byte);
            index += 1;
            continue;
        }
        let escaped = *bytes.get(index + 1)?;
        index += 2;
        match escaped {
            b'n' => value.push(b'\n'),
            b't' => value.push(b'\t'),
            b'r' => value.push(b'\r'),
            b'"' | b'\\' => value.push(escaped),
            b'x' => {
                let digit = |index: usize| (*bytes.get(index)? as char).to_digit(16);
                match (digit(index), digit(index + 1)) {
                    (Some(high), Some(low)) => {
                        value.push((high * 16 + low) as u8);
                        index += 2;
                    }
                    _ => value.extend([b'\\', b'x']),
                }
            }
            other => value.extend([b'\\', other]),
        }
    }
}

/// Where the commands of a console end. After a quote that is never closed nothing
/// ends any more, unless `recovers` says that the text is only shown.
pub fn separators(text: &str, recovers: bool) -> Vec<usize> {
    let mut has_a_command = false;
    let mut separators = Vec::new();
    for token in tokens(text) {
        if !token.is_closed && !recovers {
            break;
        }
        match token.kind {
            TokenKind::Separator => {
                if std::mem::take(&mut has_a_command) {
                    separators.push(token.range.start);
                }
            }
            TokenKind::Comment => {}
            _ => has_a_command = true,
        }
    }
    separators
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortTarget {
    Key,
    Version,
    Create,
    Modify,
    Value,
}

impl SortTarget {
    fn name(self) -> &'static str {
        match self {
            SortTarget::Key => "KEY",
            SortTarget::Version => "VERSION",
            SortTarget::Create => "CREATE",
            SortTarget::Modify => "MOD",
            SortTarget::Value => "VALUE",
        }
    }
}

/// The keys from `start` up to `end`, which is not among them. Nothing for one key,
/// and a zero byte for no end at all, as the server itself has it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyRange {
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

const NO_END: &[u8] = b"\0";

impl KeyRange {
    fn one(key: &[u8]) -> Self {
        Self {
            start: key.to_vec(),
            end: None,
        }
    }

    fn from_key(key: &[u8]) -> Self {
        Self {
            // The server takes no empty key; the first possible one is a zero byte.
            start: if key.is_empty() {
                NO_END.to_vec()
            } else {
                key.to_vec()
            },
            end: Some(NO_END.to_vec()),
        }
    }

    fn with_prefix(prefix: &[u8]) -> Self {
        if prefix.is_empty() {
            return Self::from_key(prefix);
        }
        Self {
            start: prefix.to_vec(),
            end: Some(end_of_prefix(prefix)),
        }
    }
}

/// The first key after all those that begin with `prefix`.
fn end_of_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return end;
        }
    }
    NO_END.to_vec()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Get {
    range: KeyRange,
    limit: Option<usize>,
    keys_only: bool,
    count_only: bool,
    revision: Option<i64>,
    sort_by: SortTarget,
    descending: Option<bool>,
    serializable: bool,
}

impl Get {
    fn of(range: KeyRange) -> Self {
        Self {
            range,
            limit: None,
            keys_only: false,
            count_only: false,
            revision: None,
            sort_by: SortTarget::Key,
            descending: None,
            serializable: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Get(Get),
    Put {
        key: Vec<u8>,
        value: Vec<u8>,
        lease: Option<i64>,
        ignore_lease: bool,
        /// Written only if the key still has this revision; zero for no such key.
        if_mod_revision: Option<i64>,
    },
    Delete {
        range: KeyRange,
        if_mod_revision: Option<i64>,
    },
    LeaseList,
    LeaseTimeToLive {
        id: i64,
        with_keys: bool,
    },
    LeaseGrant {
        seconds: i64,
    },
    LeaseRevoke {
        id: i64,
    },
    MemberList,
    EndpointStatus,
    AlarmList,
}

impl Command {
    fn only_reads(&self) -> bool {
        match self {
            Command::Get(_)
            | Command::LeaseList
            | Command::LeaseTimeToLive { .. }
            | Command::MemberList
            | Command::EndpointStatus
            | Command::AlarmList => true,
            Command::Put { .. }
            | Command::Delete { .. }
            | Command::LeaseGrant { .. }
            | Command::LeaseRevoke { .. } => false,
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let mut words: Vec<Token> = Vec::new();
        let mut has_ended = false;
        for token in tokens(text) {
            match token.kind {
                TokenKind::Comment => {}
                TokenKind::Separator => has_ended |= !words.is_empty(),
                _ if has_ended => anyhow::bail!("only one command can be run at a time"),
                _ => words.push(token),
            }
        }
        if words.iter().any(|word| !word.is_closed) {
            anyhow::bail!("a quote is left open");
        }
        let mut words = words.into_iter().peekable();
        words.next_if(|word| word.value == b"etcdctl");
        let name = words.next().context("there is no command to run")?;
        let name = String::from_utf8_lossy(&name.value).into_owned();
        let arguments = Arguments::read(words)?;
        match name.as_str() {
            "get" => arguments.get(),
            "put" => arguments.put(),
            "del" => arguments.delete(),
            "lease" => arguments.lease(),
            "member" | "endpoint" | "alarm" => arguments.cluster(&name),
            _ => anyhow::bail!(
                "`{name}` is not supported here (supported: {})",
                COMMANDS.join(", ")
            ),
        }
    }
}

/// What follows the name of a command: the flags, and the rest in its order.
struct Arguments {
    positional: Vec<Vec<u8>>,
    flags: Vec<(String, Option<String>)>,
}

impl Arguments {
    fn read(mut words: impl Iterator<Item = Token>) -> Result<Self> {
        let mut arguments = Self {
            positional: Vec::new(),
            flags: Vec::new(),
        };
        let mut only_positional = false;
        while let Some(word) = words.next() {
            if only_positional || word.kind != TokenKind::Flag {
                arguments.positional.push(word.value);
                continue;
            }
            let flag = String::from_utf8_lossy(&word.value).into_owned();
            if flag == "--" {
                only_positional = true;
                continue;
            }
            let (name, value) = match flag.split_once('=') {
                Some((name, value)) => (name.to_string(), Some(value.to_string())),
                None if SWITCHES.contains(&flag.as_str()) => (flag, None),
                None => {
                    let value = words
                        .next()
                        .with_context(|| format!("`{flag}` needs a value"))?;
                    let value = String::from_utf8_lossy(&value.value).into_owned();
                    (flag, Some(value))
                }
            };
            arguments.flags.push((name, value));
        }
        Ok(arguments)
    }

    fn check_flags(&self, command: &str, known: &[&str]) -> Result<()> {
        if let Some((unknown, _)) = self
            .flags
            .iter()
            .find(|(name, _)| !known.contains(&name.as_str()))
        {
            anyhow::bail!(
                "`{unknown}` is not a flag of `{command}` here (known: {})",
                known.join(", ")
            );
        }
        Ok(())
    }

    fn is_set(&self, flag: &str) -> Result<bool> {
        match self.flags.iter().rev().find(|(name, _)| name == flag) {
            None => Ok(false),
            Some((_, None)) => Ok(true),
            Some((_, Some(value))) => value
                .parse()
                .with_context(|| format!("`{flag}` is `true` or `false`, not `{value}`")),
        }
    }

    fn value_of(&self, flag: &str) -> Option<&str> {
        let (_, value) = self.flags.iter().rev().find(|(name, _)| name == flag)?;
        value.as_deref()
    }

    fn number(&self, flag: &str) -> Result<Option<i64>> {
        self.value_of(flag)
            .map(|value| {
                value
                    .parse::<i64>()
                    .ok()
                    .filter(|number| *number >= 0)
                    .with_context(|| format!("`{flag}` takes a number, not `{value}`"))
            })
            .transpose()
    }

    fn range(&self, command: &str) -> Result<KeyRange> {
        let is_a_prefix = self.is_set("--prefix")?;
        let is_a_start = self.is_set("--from-key")?;
        if is_a_prefix && is_a_start {
            anyhow::bail!("`--prefix` and `--from-key` cannot be set at the same time");
        }
        match self.positional.as_slice() {
            [key] if is_a_prefix => Ok(KeyRange::with_prefix(key)),
            [key] if is_a_start => Ok(KeyRange::from_key(key)),
            [key] if key.is_empty() => anyhow::bail!("the key is empty"),
            [key] => Ok(KeyRange::one(key)),
            [_, _] if is_a_prefix || is_a_start => {
                anyhow::bail!("a range has its own end, so it takes no `--prefix` or `--from-key`")
            }
            [start, end] => Ok(KeyRange {
                start: start.clone(),
                end: Some(end.clone()).filter(|end| !end.is_empty()),
            }),
            _ => anyhow::bail!("`{command}` takes a key and, for a range, where it ends"),
        }
    }

    fn get(&self) -> Result<Command> {
        self.check_flags("get", GET_FLAGS)?;
        let sort_by = match self.value_of("--sort-by").map(str::to_uppercase).as_deref() {
            None | Some("KEY" | "") => SortTarget::Key,
            Some("VERSION") => SortTarget::Version,
            Some("CREATE") => SortTarget::Create,
            Some("MODIFY") => SortTarget::Modify,
            Some("VALUE") => SortTarget::Value,
            Some(other) => anyhow::bail!(
                "`--sort-by` takes CREATE, KEY, MODIFY, VALUE or VERSION, not `{other}`"
            ),
        };
        let descending = match self.value_of("--order").map(str::to_uppercase).as_deref() {
            None | Some("") => None,
            Some("ASCEND") => Some(false),
            Some("DESCEND") => Some(true),
            Some(other) => anyhow::bail!("`--order` takes ASCEND or DESCEND, not `{other}`"),
        };
        let serializable = match self.value_of("--consistency") {
            None | Some("l") => false,
            Some("s") => true,
            Some(other) => anyhow::bail!("`--consistency` takes l or s, not `{other}`"),
        };
        let keys_only = self.is_set("--keys-only")?;
        let count_only = self.is_set("--count-only")?;
        if keys_only && count_only {
            anyhow::bail!("`--keys-only` and `--count-only` cannot be set at the same time");
        }
        Ok(Command::Get(Get {
            range: self.range("get")?,
            limit: self
                .number("--limit")?
                .filter(|limit| *limit > 0)
                .and_then(|limit| usize::try_from(limit).ok()),
            keys_only,
            count_only,
            revision: self.number("--rev")?.filter(|revision| *revision > 0),
            sort_by,
            descending,
            serializable,
        }))
    }

    fn put(&self) -> Result<Command> {
        self.check_flags("put", PUT_FLAGS)?;
        let [key, value] = self.positional.as_slice() else {
            anyhow::bail!("`put` takes a key and a value; put a value with spaces in quotes");
        };
        if key.is_empty() {
            anyhow::bail!("the key is empty");
        }
        let ignore_lease = self.is_set("--ignore-lease")?;
        let lease = self.value_of("--lease").map(lease_id).transpose()?;
        if ignore_lease && lease.is_some() {
            anyhow::bail!("`--lease` and `--ignore-lease` cannot be set at the same time");
        }
        Ok(Command::Put {
            key: key.clone(),
            value: value.clone(),
            lease,
            ignore_lease,
            if_mod_revision: self.number("--if-mod-revision")?,
        })
    }

    fn delete(&self) -> Result<Command> {
        self.check_flags("del", DELETE_FLAGS)?;
        let range = self.range("del")?;
        let if_mod_revision = self.number("--if-mod-revision")?;
        if if_mod_revision.is_some() && range.end.is_some() {
            anyhow::bail!("`--if-mod-revision` is about one key and not about a range");
        }
        Ok(Command::Delete {
            range,
            if_mod_revision,
        })
    }

    fn lease(&self) -> Result<Command> {
        let words = self.words();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let flags = if words.first() == Some(&"timetolive") {
            TIME_TO_LIVE_FLAGS
        } else {
            &[]
        };
        self.check_flags("lease", flags)?;
        match words.as_slice() {
            ["list"] => Ok(Command::LeaseList),
            ["timetolive", id] => Ok(Command::LeaseTimeToLive {
                id: lease_id(id)?,
                with_keys: self.is_set("--keys")?,
            }),
            ["grant", seconds] => Ok(Command::LeaseGrant {
                seconds: seconds
                    .parse()
                    .with_context(|| format!("`{seconds}` is not a number of seconds"))?,
            }),
            ["revoke", id] => Ok(Command::LeaseRevoke { id: lease_id(id)? }),
            _ => anyhow::bail!(
                "`lease` takes `list`, `timetolive <id>`, `grant <seconds>` or `revoke <id>` here"
            ),
        }
    }

    fn cluster(&self, name: &str) -> Result<Command> {
        self.check_flags(name, &[])?;
        let words = self.words();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        match (name, words.as_slice()) {
            ("member", ["list"]) => Ok(Command::MemberList),
            ("endpoint", ["status"]) => Ok(Command::EndpointStatus),
            ("alarm", ["list"]) => Ok(Command::AlarmList),
            ("endpoint", _) => anyhow::bail!("`endpoint` takes only `status` here"),
            _ => anyhow::bail!("`{name}` takes only `list` here"),
        }
    }

    fn words(&self) -> Vec<String> {
        self.positional
            .iter()
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect()
    }
}

/// The command line shows and takes the number of a lease in hexadecimal.
fn lease_id(text: &str) -> Result<i64> {
    i64::from_str_radix(text, 16)
        .with_context(|| format!("`{text}` is not the hexadecimal number of a lease"))
}

/// Refuses `text` unless it is one command that only reads.
pub fn check_reads_only(text: &str) -> Result<()> {
    let refusal = |message: String| -> anyhow::Error { NotARead(message).into() };
    match Command::parse(text) {
        Ok(command) if command.only_reads() => Ok(()),
        Ok(_) => Err(refusal(
            "only `get`, `lease list`, `lease timetolive`, `member list`, `endpoint status` and `alarm list` can be run here"
                .to_string(),
        )),
        Err(error) => Err(refusal(format!("{error:#}"))),
    }
}

/// The deletions of `text` that empty the whole store, or a prefix that the tree
/// shows as a table.
pub(crate) fn whole_table_changes(text: &str) -> Vec<WholeTableChange> {
    let mut starts = vec![0];
    let mut ends = separators(text, false);
    starts.extend(ends.iter().map(|end| end + 1));
    ends.push(text.len());
    starts
        .into_iter()
        .zip(ends)
        .filter_map(|(start, end)| {
            let statement = text.get(start..end)?.trim();
            let Ok(Command::Delete { range, .. }) = Command::parse(statement) else {
                return None;
            };
            let end = range.end?;
            let (operation, headline, target) = if end == NO_END {
                let headline = if range.start == NO_END {
                    "del of every key"
                } else {
                    "del of every key from one on"
                };
                (Operation::Delete, headline, None)
            } else if range.start.ends_with(b"/")
                && end == end_of_prefix(&range.start)
                && first_segment(&range.start).len() == range.start.len()
            {
                (
                    Operation::Delete,
                    "del of a whole prefix",
                    Some(cell_of(&range.start)),
                )
            } else {
                return None;
            };
            Some(WholeTableChange {
                operation,
                headline: headline.to_string(),
                target,
                statement: statement.to_string(),
            })
        })
        .collect()
}

/// `/registry/` of `/registry/pods/a`, and the whole key where nothing follows a
/// first segment.
fn first_segment(key: &[u8]) -> &[u8] {
    let after_slash = usize::from(key.starts_with(b"/"));
    key.iter()
        .skip(after_slash)
        .position(|byte| *byte == b'/')
        .and_then(|length| key.get(..after_slash + length + 1))
        .unwrap_or(key)
}

/// A prefix ends with a slash; any other entry of the tree is a key by itself.
fn range_of_table(table: &str) -> KeyRange {
    let key = bytes_of_cell(table);
    if key.ends_with(b"/") {
        KeyRange::with_prefix(&key)
    } else {
        KeyRange::one(&key)
    }
}

/// The command that shows a table. The filter is what the keys go on with after the
/// prefix, and one column can be ordered by.
pub(crate) fn select_command(
    table: &str,
    filter: Option<&str>,
    order_by: &[(String, bool)],
    limit: usize,
) -> Option<String> {
    let mut key = bytes_of_cell(table);
    let is_a_prefix = key.ends_with(b"/");
    if let Some(filter) = filter {
        if !is_a_prefix {
            return None;
        }
        key.extend(bytes_of_cell(filter.trim()));
    }
    let mut command = format!("get {}", quote_argument(&key));
    if is_a_prefix {
        command.push_str(" --prefix");
    }
    match order_by {
        [] => {}
        [(column, ascending)] => {
            let target = match column.as_str() {
                KEY_COLUMN => "KEY",
                VALUE_COLUMN => "VALUE",
                "version" => "VERSION",
                "create_revision" => "CREATE",
                MOD_REVISION_COLUMN => "MODIFY",
                _ => return None,
            };
            let order = if *ascending { "ASCEND" } else { "DESCEND" };
            command.push_str(&format!(" --sort-by {target} --order {order}"));
        }
        _ => return None,
    }
    command.push_str(&format!(" --limit {limit}"));
    Some(command)
}

/// Writes a new value if the key has not changed since `mod_revision`.
pub fn update_statement(key: &str, mod_revision: &str, value: &str) -> String {
    format!(
        "put {} {} --ignore-lease --if-mod-revision {mod_revision}",
        quote_argument(&bytes_of_cell(key)),
        quote_argument(&bytes_of_cell(value))
    )
}

/// Deletes a key if it has not changed since `mod_revision`.
pub fn delete_statement(key: &str, mod_revision: &str) -> String {
    format!(
        "del {} --if-mod-revision {mod_revision}",
        quote_argument(&bytes_of_cell(key))
    )
}

/// Creates a key if there is none with this name.
pub fn create_statement(key: &str, value: &str, lease: Option<&str>) -> String {
    let lease = lease
        .map(|lease| format!(" --lease {lease}"))
        .unwrap_or_default();
    format!(
        "put {} {} --if-mod-revision 0{lease}",
        quote_argument(&bytes_of_cell(key)),
        quote_argument(&bytes_of_cell(value))
    )
}

/// A key under the prefix that the tree shows as `table`, or the key itself.
fn sample_key(table: &str, name: &str) -> String {
    let mut key = bytes_of_cell(table);
    if key.ends_with(b"/") {
        key.extend(name.as_bytes());
    }
    quote_argument(&key)
}

pub fn put_template(table: &str, count: usize) -> String {
    (1..=count)
        .map(|number| {
            format!(
                "put {} \"value {number}\"",
                sample_key(table, &format!("name-{number}"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn delete_template(table: &str) -> String {
    format!("del {}", sample_key(table, "name-1"))
}

/// The gateway writes 64-bit numbers as strings and leaves zeros out.
fn number(value: &Value, name: &str) -> i64 {
    match value.get(name) {
        Some(Value::String(text)) => text.parse().unwrap_or_default(),
        Some(other) => other.as_i64().unwrap_or_default(),
        None => 0,
    }
}

/// The ids of members and clusters are unsigned, and shown in hexadecimal.
fn id(value: &Value, name: &str) -> String {
    match value.get(name) {
        Some(Value::String(text)) => text
            .parse::<u64>()
            .map_or_else(|_| text.clone(), |id| format!("{id:x}")),
        Some(other) => format!("{:x}", other.as_u64().unwrap_or_default()),
        None => String::new(),
    }
}

fn bytes_field(value: &Value, name: &str) -> Result<Vec<u8>> {
    match value.get(name).and_then(Value::as_str) {
        Some(encoded) => BASE64
            .decode(encoded)
            .with_context(|| format!("etcd sent a `{name}` that is not base64")),
        None => Ok(Vec::new()),
    }
}

fn list<'a>(value: &'a Value, name: &str) -> &'a [Value] {
    value
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn texts(value: &Value, name: &str) -> String {
    list(value, name)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The id of a lease as the commands take it, or nothing for a key without one.
fn lease_cell(id: i64) -> Option<String> {
    (id != 0).then(|| format!("{id:x}"))
}

fn is_true(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_bool)
        .unwrap_or_default()
        .to_string()
}

/// `host:port` pairs separated by commas, each with the port of the settings where it
/// has none.
fn endpoints(config: &ConnectionConfig) -> Result<Vec<String>> {
    let default_port = if config.port == 0 {
        DEFAULT_PORT
    } else {
        config.port
    };
    let endpoints: Vec<String> = config
        .host
        .split(',')
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .map(|endpoint| {
            let endpoint = endpoint
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_end_matches('/');
            let is_a_bare_ipv6 = endpoint.matches(':').count() > 1 && !endpoint.starts_with('[');
            let (host, port) = match endpoint.rsplit_once(':') {
                Some((host, port)) if !is_a_bare_ipv6 && !port.ends_with(']') => {
                    let port = port
                        .parse()
                        .with_context(|| format!("`{endpoint}` has a port that is no number"))?;
                    (host, port)
                }
                _ => (endpoint, default_port),
            };
            Ok(base_url(&ConnectionConfig {
                host: host.to_string(),
                port,
                ..config.clone()
            }))
        })
        .collect::<Result<_>>()?;
    if endpoints.is_empty() {
        anyhow::bail!("there is no endpoint to connect to");
    }
    Ok(endpoints)
}

/// An answer of the server that is not the one asked for.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    code: i64,
    message: String,
}

impl Refusal {
    fn from_reply(status: StatusCode, body: &[u8]) -> Self {
        let reply: Value = serde_json::from_slice(body).unwrap_or_default();
        let message = ["message", "error"]
            .into_iter()
            .find_map(|name| reply.get(name)?.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| {
                String::from_utf8_lossy(body)
                    .trim()
                    .chars()
                    .take(500)
                    .collect()
            });
        Self {
            status,
            code: number(&reply, "code"),
            message,
        }
    }

    /// The token ran out, or belongs to a server that was started anew.
    fn is_about_the_token(&self) -> bool {
        self.code == CODE_UNAUTHENTICATED
            || self.status == StatusCode::UNAUTHORIZED
            || self.message.contains("invalid auth token")
    }

    fn is_about_this_endpoint(&self) -> bool {
        self.code == CODE_UNAVAILABLE || self.status == StatusCode::SERVICE_UNAVAILABLE
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(formatter, "etcd answered with {}", self.status)
        } else {
            formatter.write_str(&self.message)
        }
    }
}

impl std::error::Error for Refusal {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Read,
    /// Never sent twice: the first one may have done its work before it was lost.
    Write,
}

type AdministrativeTable = (&'static [&'static str], Vec<Vec<Option<String>>>);

struct Page {
    keys: Vec<Value>,
    revision: i64,
    has_more: bool,
    count: i64,
}

pub struct EtcdProvider {
    client: reqwest::Client,
    endpoints: Vec<String>,
    /// The endpoint that answered last.
    current: AtomicUsize,
    username: String,
    password: String,
    token: Mutex<Option<String>>,
}

impl EtcdProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let provider = Self {
            client: build_client(config)?,
            endpoints: endpoints(config)?,
            current: AtomicUsize::new(0),
            username: config.username.trim().to_string(),
            password: config.password.clone(),
            token: Mutex::new(None),
        };
        if !provider.username.is_empty() {
            provider
                .sign_in()
                .await
                .context("Failed to sign in to etcd")?;
        }
        provider.ping().await.context("Failed to connect to etcd")?;
        Ok(provider)
    }

    fn lock_token(&self) -> MutexGuard<'_, Option<String>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn sign_in(&self) -> Result<()> {
        let request = json!({ "name": self.username, "password": self.password });
        *self.lock_token() = None;
        let reply = self
            .send("/v3/auth/authenticate", &request, Purpose::Read)
            .await?;
        let token = reply
            .get("token")
            .and_then(Value::as_str)
            .context("etcd gave no token")?;
        *self.lock_token() = Some(token.to_string());
        Ok(())
    }

    async fn send_to(&self, endpoint: &str, path: &str, request: &Value) -> Result<Value> {
        let mut builder = self
            .client
            .post(format!("{endpoint}{path}"))
            .header("Content-Type", "application/json")
            // Without it some releases take the gateway's own certificate for the
            // caller's.
            .header("Accept", "application/json")
            .body(request.to_string());
        let token = self.lock_token().clone();
        if let Some(token) = token {
            let token = HeaderValue::from_str(&token).context("etcd gave an unusable token")?;
            builder = builder.header(AUTHORIZATION, token);
        }
        let response = builder
            .send()
            .await
            .with_context(|| format!("HTTP request to etcd at {endpoint} failed"))?;
        let status = response.status();
        let body = read_body(response).await?;
        if !status.is_success() {
            return Err(Refusal::from_reply(status, &body).into());
        }
        serde_json::from_slice(&body).context("The reply of etcd is not JSON")
    }

    /// Asks the endpoints one after another until one answers, the last good one
    /// first.
    async fn send(&self, path: &str, request: &Value, purpose: Purpose) -> Result<Value> {
        let first = self.current.load(Ordering::Relaxed);
        let mut first_problem = None;
        for step in 0..self.endpoints.len() {
            let position = (first + step) % self.endpoints.len();
            let Some(endpoint) = self.endpoints.get(position) else {
                continue;
            };
            match self.send_to(endpoint, path, request).await {
                Ok(reply) => {
                    self.current.store(position, Ordering::Relaxed);
                    return Ok(reply);
                }
                Err(error) => {
                    if !may_try_another_endpoint(&error, purpose) {
                        return Err(error);
                    }
                    log::warn!("the etcd endpoint {endpoint} did not answer: {error:#}");
                    first_problem.get_or_insert(error);
                }
            }
        }
        Err(first_problem.context("there is no endpoint to connect to")?)
    }

    async fn call(&self, path: &str, request: &Value, purpose: Purpose) -> Result<Value> {
        let outcome = self.send(path, request, purpose).await;
        match outcome {
            // The server checks the token before it does anything, so a write that was
            // refused for it can be sent again.
            Err(error)
                if !self.username.is_empty()
                    && error
                        .downcast_ref::<Refusal>()
                        .is_some_and(Refusal::is_about_the_token) =>
            {
                self.sign_in().await?;
                self.send(path, request, purpose).await
            }
            outcome => outcome,
        }
    }

    async fn page(&self, get: &Get, limit: usize) -> Result<Page> {
        let mut request = Map::new();
        request.insert("key".to_string(), BASE64.encode(&get.range.start).into());
        if let Some(end) = &get.range.end {
            request.insert("range_end".to_string(), BASE64.encode(end).into());
        }
        request.insert("limit".to_string(), limit.to_string().into());
        if get.keys_only {
            request.insert("keys_only".to_string(), true.into());
        }
        if get.count_only {
            request.insert("count_only".to_string(), true.into());
        }
        if get.serializable {
            request.insert("serializable".to_string(), true.into());
        }
        if let Some(revision) = get.revision {
            request.insert("revision".to_string(), revision.to_string().into());
        }
        // Asked for any order, the server reads the whole range before it cuts it, even
        // for the order the keys are in anyway.
        if get.descending == Some(true) || get.sort_by != SortTarget::Key {
            let order = if get.descending == Some(true) {
                "DESCEND"
            } else {
                "ASCEND"
            };
            request.insert("sort_order".to_string(), order.into());
            request.insert("sort_target".to_string(), get.sort_by.name().into());
        }
        let mut reply = self
            .call("/v3/kv/range", &Value::Object(request), Purpose::Read)
            .await?;
        let keys = match reply.get_mut("kvs").map(Value::take) {
            Some(Value::Array(keys)) => keys,
            _ => Vec::new(),
        };
        Ok(Page {
            keys,
            revision: reply
                .get("header")
                .map(|header| number(header, "revision"))
                .unwrap_or_default(),
            has_more: reply.get("more").and_then(Value::as_bool) == Some(true),
            count: number(&reply, "count"),
        })
    }

    /// Writes the keys a page at a time, all of them as they were when the first page
    /// was read.
    async fn write_keys(
        &self,
        get: &Get,
        most: Option<usize>,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        if get.count_only {
            let page = self.page(get, 0).await?;
            sink.write_columns(&["count".to_string()])?;
            sink.write_row(&[Some(page.count.to_string())])?;
            return Ok(1);
        }
        let columns: Vec<String> = COLUMNS
            .iter()
            .map(|(name, _)| name.to_string())
            .filter(|name| !get.keys_only || name != VALUE_COLUMN)
            .collect();
        sink.write_columns(&columns)?;
        let limit = match (get.limit, most) {
            (Some(limit), Some(most)) => Some(limit.min(most)),
            (limit, most) => limit.or(most),
        };
        // Sorted by anything else, the next page has no key to begin at. Backwards, the
        // server reads the whole range for every page, so a few keys are one page.
        let can_be_continued = get.sort_by == SortTarget::Key
            && get.range.end.is_some()
            && (get.descending != Some(true) || limit.is_none());
        let mut get = get.clone();
        let mut written = 0usize;
        loop {
            sink.ready_for_more().await?;
            let left = limit.map(|limit| limit - written);
            let asked = match left {
                Some(left) if !can_be_continued => left,
                None if !can_be_continued => 0,
                left => left.unwrap_or(KEYS_IN_A_PAGE).min(KEYS_IN_A_PAGE),
            };
            let page = self.page(&get, asked).await.with_context(|| {
                if written == 0 {
                    "Failed to read the keys".to_string()
                } else {
                    format!("Failed to read the keys after the first {written}")
                }
            })?;
            for key in &page.keys {
                sink.write_row(&row_of(key, get.keys_only)?)?;
            }
            written += page.keys.len();
            let is_full = limit.is_some_and(|limit| written >= limit);
            let last = page.keys.last();
            let (true, false, true, Some(last)) = (can_be_continued, is_full, page.has_more, last)
            else {
                return Ok(written as u64);
            };
            let last = bytes_field(last, "key")?;
            if get.descending == Some(true) {
                get.range.end = Some(last);
            } else {
                get.range.start = after(last);
            }
            get.revision = get
                .revision
                .or(Some(page.revision).filter(|revision| *revision > 0));
        }
    }

    /// Runs a write under the condition that the key still has the revision that was
    /// read, all in one step on the server.
    async fn write_if_unchanged(
        &self,
        key: &[u8],
        mod_revision: i64,
        operation: Value,
    ) -> Result<()> {
        let key_text = BASE64.encode(key);
        let request = json!({
            "compare": [{
                "key": key_text,
                "target": "MOD",
                "result": "EQUAL",
                "mod_revision": mod_revision.to_string(),
            }],
            "success": [operation],
            "failure": [{ "request_range": { "key": key_text, "keys_only": true } }],
        });
        let reply = self.call("/v3/kv/txn", &request, Purpose::Write).await?;
        if reply.get("succeeded").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        let shown = cell_of(key);
        let now = list(&reply, "responses")
            .first()
            .and_then(|response| {
                response
                    .get("response_range")
                    .or_else(|| response.get("responseRange"))
            })
            .and_then(|range| list(range, "kvs").first())
            .map(|found| number(found, MOD_REVISION_COLUMN));
        match now {
            Some(now) if mod_revision == 0 => anyhow::bail!(
                "nothing was written: the key {shown} exists already, at revision {now}"
            ),
            Some(now) => anyhow::bail!(
                "nothing was written: the key {shown} has been changed since it was read (revision {mod_revision} then, {now} now). Read it again first"
            ),
            None => anyhow::bail!(
                "nothing was written: the key {shown} has been deleted since it was read"
            ),
        }
    }

    async fn put(
        &self,
        key: &[u8],
        value: &[u8],
        lease: Option<i64>,
        ignore_lease: bool,
        if_mod_revision: Option<i64>,
    ) -> Result<u64> {
        let mut request = Map::new();
        request.insert("key".to_string(), BASE64.encode(key).into());
        request.insert("value".to_string(), BASE64.encode(value).into());
        if let Some(lease) = lease {
            request.insert("lease".to_string(), lease.to_string().into());
        }
        if ignore_lease {
            request.insert("ignore_lease".to_string(), true.into());
        }
        let request = Value::Object(request);
        match if_mod_revision {
            Some(revision) => {
                self.write_if_unchanged(key, revision, json!({ "request_put": request }))
                    .await?;
            }
            None => {
                self.call("/v3/kv/put", &request, Purpose::Write).await?;
            }
        }
        Ok(1)
    }

    async fn delete(&self, range: &KeyRange, if_mod_revision: Option<i64>) -> Result<u64> {
        let mut request = json!({ "key": BASE64.encode(&range.start) });
        if let (Some(end), Some(fields)) = (&range.end, request.as_object_mut()) {
            fields.insert("range_end".to_string(), BASE64.encode(end).into());
        }
        if let Some(revision) = if_mod_revision {
            self.write_if_unchanged(
                &range.start,
                revision,
                json!({ "request_delete_range": request }),
            )
            .await?;
            return Ok(1);
        }
        let reply = self
            .call("/v3/kv/deleterange", &request, Purpose::Write)
            .await?;
        Ok(u64::try_from(number(&reply, "deleted")).unwrap_or_default())
    }

    /// Writes what the command returns, and says how many rows or keys that is.
    async fn run(
        &self,
        command: &Command,
        most: Option<usize>,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        match command {
            Command::Get(get) => return self.write_keys(get, most, sink).await,
            Command::Put {
                key,
                value,
                lease,
                ignore_lease,
                if_mod_revision,
            } => {
                let written = self
                    .put(key, value, *lease, *ignore_lease, *if_mod_revision)
                    .await?;
                sink.write_columns(&[])?;
                return Ok(written);
            }
            Command::Delete {
                range,
                if_mod_revision,
            } => {
                let deleted = self.delete(range, *if_mod_revision).await?;
                sink.write_columns(&[])?;
                return Ok(deleted);
            }
            _ => {}
        }
        let (columns, rows) = self.administrative_table(command).await?;
        let columns: Vec<String> = columns.iter().map(|name| name.to_string()).collect();
        sink.write_columns(&columns)?;
        for row in &rows {
            sink.write_row(row)?;
        }
        Ok(rows.len() as u64)
    }

    async fn administrative_table(&self, command: &Command) -> Result<AdministrativeTable> {
        let empty = json!({});
        let table: AdministrativeTable = match command {
            Command::Get(_) | Command::Put { .. } | Command::Delete { .. } => (&[], Vec::new()),
            Command::LeaseList => {
                let reply = self.call("/v3/lease/leases", &empty, Purpose::Read).await?;
                let rows = list(&reply, "leases")
                    .iter()
                    .map(|lease| vec![lease_cell(number(lease, "ID"))])
                    .collect();
                (&["lease"], rows)
            }
            Command::LeaseTimeToLive { id, with_keys } => {
                let request = json!({ "ID": id.to_string(), "keys": with_keys });
                let reply = self
                    .call("/v3/lease/timetolive", &request, Purpose::Read)
                    .await?;
                let remaining = number(&reply, "TTL");
                if remaining < 0 {
                    anyhow::bail!("the lease {id:x} does not exist or has expired");
                }
                let mut keys = Vec::new();
                for key in list(&reply, "keys") {
                    let key = BASE64
                        .decode(key.as_str().unwrap_or_default())
                        .context("etcd sent a key that is not base64")?;
                    keys.push(cell_of(&key));
                }
                let row = vec![
                    lease_cell(*id),
                    Some(number(&reply, "grantedTTL").to_string()),
                    Some(remaining.to_string()),
                    with_keys.then(|| keys.join(", ")),
                ];
                (
                    &["lease", "granted_seconds", "remaining_seconds", "keys"],
                    vec![row],
                )
            }
            Command::LeaseGrant { seconds } => {
                let request = json!({ "TTL": seconds.to_string(), "ID": "0" });
                let reply = self
                    .call("/v3/lease/grant", &request, Purpose::Write)
                    .await?;
                let row = vec![
                    lease_cell(number(&reply, "ID")),
                    Some(number(&reply, "TTL").to_string()),
                ];
                (&["lease", "granted_seconds"], vec![row])
            }
            Command::LeaseRevoke { id } => {
                self.call(
                    "/v3/lease/revoke",
                    &json!({ "ID": id.to_string() }),
                    Purpose::Write,
                )
                .await?;
                (&["revoked"], vec![vec![lease_cell(*id)]])
            }
            Command::MemberList => {
                let reply = self
                    .call("/v3/cluster/member/list", &empty, Purpose::Read)
                    .await?;
                let rows = list(&reply, "members")
                    .iter()
                    .map(|member| {
                        let name = member.get("name").and_then(Value::as_str);
                        vec![
                            Some(id(member, "ID")),
                            // A member gets its name when it starts for the first time.
                            Some(
                                if name.is_some() {
                                    "started"
                                } else {
                                    "unstarted"
                                }
                                .to_string(),
                            ),
                            name.map(str::to_string),
                            Some(texts(member, "peerURLs")),
                            Some(texts(member, "clientURLs")),
                            Some(is_true(member, "isLearner")),
                        ]
                    })
                    .collect();
                (
                    &[
                        "id",
                        "status",
                        "name",
                        "peer_addresses",
                        "client_addresses",
                        "is_learner",
                    ],
                    rows,
                )
            }
            Command::EndpointStatus => (
                &[
                    "endpoint",
                    "id",
                    "version",
                    "db_size",
                    "db_size_in_use",
                    "is_leader",
                    "is_learner",
                    "raft_term",
                    "raft_index",
                    "raft_applied_index",
                    "errors",
                ],
                self.endpoint_statuses().await?,
            ),
            Command::AlarmList => {
                let request = json!({ "action": "GET" });
                let reply = self
                    .call("/v3/maintenance/alarm", &request, Purpose::Read)
                    .await?;
                let rows = list(&reply, "alarms")
                    .iter()
                    .map(|alarm| {
                        vec![
                            Some(id(alarm, "memberID")),
                            alarm
                                .get("alarm")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        ]
                    })
                    .collect();
                (&["member", "alarm"], rows)
            }
        };
        Ok(table)
    }

    /// A row per endpoint. One that is down has its error for a row, since that is what
    /// the command is run to find out.
    async fn endpoint_statuses(&self) -> Result<Vec<Vec<Option<String>>>> {
        let mut rows = Vec::new();
        for endpoint in &self.endpoints {
            let status = self
                .send_to(endpoint, "/v3/maintenance/status", &json!({}))
                .await;
            rows.push(match status {
                Ok(status) => {
                    let member = status
                        .get("header")
                        .map(|header| id(header, "member_id"))
                        .unwrap_or_default();
                    let count = |name: &str| Some(number(&status, name).to_string());
                    let leader = id(&status, "leader");
                    vec![
                        Some(endpoint.clone()),
                        Some(member.clone()),
                        status
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        count("dbSize"),
                        count("dbSizeInUse"),
                        Some((!leader.is_empty() && leader == member).to_string()),
                        Some(is_true(&status, "isLearner")),
                        count("raftTerm"),
                        count("raftIndex"),
                        count("raftAppliedIndex"),
                        Some(texts(&status, "errors")).filter(|errors| !errors.is_empty()),
                    ]
                }
                Err(error) => {
                    let mut row = vec![None; 11];
                    if let Some(first) = row.first_mut() {
                        *first = Some(endpoint.clone());
                    }
                    if let Some(last) = row.last_mut() {
                        *last = Some(format!("{error:#}"));
                    }
                    row
                }
            });
        }
        Ok(rows)
    }

    async fn run_for_the_grid(&self, text: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let command = Command::parse(text)?;
        let mut collected = CollectedRows::default();
        let rows_affected = self
            .run(&command, Some(MAX_RESULT_ROWS), &mut collected)
            .await?;
        collected.rows.truncate(MAX_RESULT_ROWS);
        Ok(QueryResult {
            columns: collected.columns,
            rows: collected.rows,
            rows_affected,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
            raw_documents: None,
        })
    }

    /// The first segments of all keys. Whole prefixes are jumped over, so that a store
    /// of millions of keys costs as many requests as it has prefixes at most.
    async fn prefixes(&self) -> Result<(Vec<Vec<u8>>, bool)> {
        let mut prefixes: Vec<Vec<u8>> = Vec::new();
        let mut start = NO_END.to_vec();
        for _ in 0..MOST_PREFIX_REQUESTS {
            let get = Get {
                keys_only: true,
                ..Get::of(KeyRange::from_key(&start))
            };
            let page = self.page(&get, KEYS_IN_A_PAGE).await?;
            for key in &page.keys {
                let key = bytes_field(key, "key")?;
                let prefix = first_segment(&key);
                if prefixes.last().map(Vec::as_slice) == Some(prefix) {
                    continue;
                }
                if prefixes.len() == MOST_PREFIXES {
                    return Ok((prefixes, true));
                }
                prefixes.push(prefix.to_vec());
            }
            let Some(last) = prefixes.last().filter(|_| page.has_more) else {
                return Ok((prefixes, false));
            };
            start = if last.ends_with(b"/") {
                end_of_prefix(last)
            } else {
                after(last.clone())
            };
            if start == NO_END {
                return Ok((prefixes, false));
            }
        }
        Ok((prefixes, true))
    }

    async fn count(&self, range: KeyRange) -> Result<i64> {
        let get = Get {
            count_only: true,
            ..Get::of(range)
        };
        Ok(self.page(&get, 0).await?.count)
    }
}

fn may_try_another_endpoint(error: &anyhow::Error, purpose: Purpose) -> bool {
    let never_arrived = error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(reqwest::Error::is_connect);
    if never_arrived {
        return true;
    }
    purpose == Purpose::Read
        && match error.downcast_ref::<Refusal>() {
            Some(refusal) => refusal.is_about_this_endpoint(),
            None => error.downcast_ref::<reqwest::Error>().is_some(),
        }
}

/// The smallest key that is greater than `key`.
fn after(mut key: Vec<u8>) -> Vec<u8> {
    key.push(0);
    key
}

fn row_of(key: &Value, keys_only: bool) -> Result<Vec<Option<String>>> {
    let mut row = vec![Some(cell_of(&bytes_field(key, "key")?))];
    if !keys_only {
        row.push(Some(cell_of(&bytes_field(key, "value")?)));
    }
    for name in ["version", "create_revision", MOD_REVISION_COLUMN] {
        row.push(Some(number(key, name).to_string()));
    }
    row.push(lease_cell(number(key, "lease")));
    Ok(row)
}

fn check_table_name(table: &str) -> Result<()> {
    if table == MORE_PREFIXES {
        anyhow::bail!(
            "only the first {MOST_PREFIXES} prefixes are listed; read the others in the console, with `get \"prefix\" --prefix --limit 100`"
        );
    }
    Ok(())
}

#[async_trait]
impl DbProvider for EtcdProvider {
    /// A user may be allowed to read a part of the keys only, so any answer about a key
    /// is a sign of life, a refusal included.
    async fn ping(&self) -> Result<()> {
        let get = Get {
            count_only: true,
            ..Get::of(KeyRange::one(NO_END))
        };
        match self.page(&get, 1).await {
            Ok(_) => Ok(()),
            Err(error)
                if !self.username.is_empty()
                    && error
                        .downcast_ref::<Refusal>()
                        .is_some_and(|refusal| refusal.message.contains("permission denied")) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(vec![DatabaseInfo {
            name: ONLY_DATABASE.to_string(),
        }])
    }

    async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
        let (prefixes, is_cut) = self.prefixes().await.context("Failed to list the keys")?;
        let mut tables: Vec<TableInfo> = prefixes
            .iter()
            .map(|prefix| TableInfo {
                name: cell_of(prefix),
                kind: TableKind::Table,
            })
            .collect();
        if is_cut {
            tables.push(TableInfo {
                name: MORE_PREFIXES.to_string(),
                kind: TableKind::Table,
            });
        }
        Ok(tables)
    }

    /// Both the key and its revision are marked as the key: an edit is written only if
    /// neither has changed.
    async fn describe_table(&self, _database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        check_table_name(table)?;
        Ok(COLUMNS
            .iter()
            .map(|(name, data_type)| ColumnInfo {
                name: name.to_string(),
                data_type: data_type.to_string(),
                is_nullable: *name == LEASE_COLUMN,
                column_key: matches!(*name, KEY_COLUMN | MOD_REVISION_COLUMN)
                    .then(|| "PRI".to_string()),
                default_value: None,
                extra: String::new(),
            })
            .collect())
    }

    async fn execute_query(&self, _database: &str, sql: &str) -> Result<QueryResult> {
        self.run_for_the_grid(sql)
            .await
            .context("Command execution failed")
    }

    async fn execute_read_only(&self, _database: &str, query: &str) -> Result<QueryResult> {
        check_reads_only(query)?;
        self.run_for_the_grid(query).await
    }

    async fn execute_query_streaming(
        &self,
        _database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.run(&Command::parse(sql)?, None, sink).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        check_reads_only(sql)?;
        self.execute_query_streaming(database, sql, sink).await
    }

    async fn get_table_ddl(&self, _database: &str, table: &str) -> Result<String> {
        check_table_name(table)?;
        let count = self
            .count(range_of_table(table))
            .await
            .context("Failed to count the keys")?;
        Ok(format!(
            "# etcd keeps keys and values and has no definitions.\n# {table}: {count} keys\n{}\n",
            select_command(table, None, &[], crate::DEFAULT_PAGE_SIZE).unwrap_or_default()
        ))
    }

    async fn get_database_ddl(&self, _database: &str) -> Result<String> {
        Ok("# etcd keeps keys and values and has no definitions.\n".to_string())
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let empty = json!({});
        let users = self
            .call("/v3/auth/user/list", &empty, Purpose::Read)
            .await
            .context("Failed to list the users")?;
        let mut listed = Vec::new();
        for name in list(&users, "users").iter().filter_map(Value::as_str) {
            let user = self
                .call("/v3/auth/user/get", &json!({ "name": name }), Purpose::Read)
                .await
                .with_context(|| format!("Failed to read the roles of {name}"))?;
            listed.push(UserInfo {
                name: name.to_string(),
                host: String::new(),
                grants: list(&user, "roles")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            });
        }
        Ok(listed)
    }

    async fn truncate_table(&self, _database: &str, table: &str) -> Result<()> {
        check_table_name(table)?;
        self.delete(&range_of_table(table), None)
            .await
            .with_context(|| format!("Failed to delete the keys of {table}"))?;
        Ok(())
    }

    /// A prefix exists only through its keys.
    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        self.truncate_table(database, table).await
    }

    async fn rename_table(&self, _database: &str, _old_name: &str, _new_name: &str) -> Result<()> {
        anyhow::bail!("etcd cannot rename keys: write them under another name and delete the old")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(TokenKind, &str)> {
        tokens(text)
            .iter()
            .map(|token| (token.kind, &text[token.range.clone()]))
            .collect()
    }

    fn get(text: &str) -> Get {
        match Command::parse(text) {
            Ok(Command::Get(get)) => get,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn commands_flags_and_quoted_text_are_told_apart() {
        use TokenKind::*;
        assert_eq!(
            kinds("get \"a b\" --limit 5 # x\nlease list; # note"),
            [
                (Command, "get"),
                (Text, "\"a b\""),
                (Flag, "--limit"),
                (Number, "5"),
                (Argument, "#"),
                (Argument, "x"),
                (Separator, "\n"),
                (Command, "lease"),
                (Subcommand, "list"),
                (Separator, ";"),
                (Comment, "# note"),
            ]
        );
        assert_eq!(kinds("get list")[1], (Argument, "list"));
        assert_eq!(kinds("etcdctl get a")[1], (Command, "get"));
    }

    #[test]
    fn quotes_hold_spaces_breaks_and_bytes() {
        let value = |text: &str| match Command::parse(text) {
            Ok(Command::Put { value, .. }) => value,
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(value("put k 'a \\n \"b\"'"), b"a \\n \"b\"");
        assert_eq!(value("put k \"a\\n\\\"\\x00\\xff;\""), b"a\n\"\x00\xff;");
        assert_eq!(value("put k 'two\nlines'"), b"two\nlines");
        assert_eq!(value("put k a\\ b"), b"a b");
        assert_eq!(value("put k ''"), b"");
        assert_eq!(value("put k \\\n v"), b"v");
        assert_eq!(value("put k -- --v"), b"--v");
        assert!(Command::parse("put k 'open").is_err());
        assert!(Command::parse("put k a b").is_err());
    }

    #[test]
    fn a_console_is_cut_at_lines_and_semicolons_outside_quotes() {
        let separators = |text: &str| super::separators(text, false);
        assert_eq!(separators("get a\n\nget 'b;\n' ; get c"), [5, 17]);
        assert_eq!(separators("get a \\\n --prefix"), [] as [usize; 0]);
        assert_eq!(separators("# note\nget a"), [] as [usize; 0]);
        let open = "get 'a\ndel b";
        assert_eq!(separators(open), [] as [usize; 0]);
        assert_eq!(super::separators(open, true), [6]);
    }

    #[test]
    fn get_takes_what_the_command_line_takes() {
        let read = get("get /a/ --prefix --limit=10 --keys-only --rev 7 --order descend");
        assert_eq!(read.range.start, b"/a/");
        assert_eq!(read.range.end.as_deref(), Some(&b"/a0"[..]));
        assert_eq!(read.limit, Some(10));
        assert!(read.keys_only);
        assert_eq!(read.revision, Some(7));
        assert_eq!(read.descending, Some(true));
        assert_eq!(get("get a").range.end, None);
        assert_eq!(get("get a c").range.end.as_deref(), Some(&b"c"[..]));
        assert_eq!(get("get \"\" --prefix").range, KeyRange::from_key(b""));
        assert_eq!(
            get("get b --from-key").range.end.as_deref(),
            Some(&b"\0"[..])
        );
        for wrong in [
            "",
            "get",
            "get ''",
            "get a --limit",
            "get a --limit x",
            "get a --nope",
            "get a --prefix --from-key",
            "get a b --prefix",
            "get a --order sideways",
            "watch a",
            "get a; get b",
        ] {
            assert!(Command::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_prefix_ends_where_the_next_begins() {
        assert_eq!(end_of_prefix(b"ab"), b"ac");
        assert_eq!(end_of_prefix(b"a\xff"), b"b");
        assert_eq!(end_of_prefix(b"\xff\xff"), NO_END);
        assert_eq!(first_segment(b"/registry/pods/a"), b"/registry/");
        assert_eq!(first_segment(b"config/a"), b"config/");
        assert_eq!(first_segment(b"/alone"), b"/alone");
        assert_eq!(first_segment(b"alone"), b"alone");
    }

    #[test]
    fn any_bytes_survive_the_way_to_a_cell_and_back_into_a_command() {
        for bytes in [
            &b"plain/key"[..],
            b"with space",
            b"quote\"back\\slash",
            b"\x00\xff",
            b"base64:x",
            b"-dash",
            b"",
            "ключ ☕\n".as_bytes(),
        ] {
            let cell = cell_of(bytes);
            assert_eq!(bytes_of_cell(&cell), bytes);
            match Command::parse(&update_statement("k", "3", &cell)) {
                Ok(Command::Put {
                    value,
                    ignore_lease: true,
                    if_mod_revision: Some(3),
                    ..
                }) => assert_eq!(value, bytes),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn only_known_reads_pass() {
        for text in [
            "get a",
            "lease list",
            "lease timetolive 1f --keys",
            "member list",
            "endpoint status",
            "alarm list",
        ] {
            check_reads_only(text).unwrap_or_else(|error| panic!("{text}: {error}"));
        }
        for text in [
            "put a b",
            "del a",
            "lease grant 5",
            "lease revoke 1f",
            "alarm disarm",
            "member remove 1",
            "get a\ndel b",
            "compact 5",
            "",
        ] {
            let error = check_reads_only(text).expect_err(text);
            assert!(crate::read_only::is_refusal(&error), "{text}");
        }
    }

    #[test]
    fn a_deletion_of_a_whole_prefix_is_found() {
        for whole in [
            "del \"\" --prefix",
            "del '' --from-key",
            "del a --from-key",
            "del /registry/ --prefix",
            "get a\ndel config/ --prefix",
            "etcdctl del config/ --prefix",
        ] {
            assert_eq!(whole_table_changes(whole).len(), 1, "{whole}");
        }
        for narrow in [
            "del a",
            "del /registry/pods/ --prefix",
            "del a c",
            "del a --prefix",
            "get '' --prefix",
            "del 'open",
        ] {
            assert!(whole_table_changes(narrow).is_empty(), "{narrow}");
        }
    }

    #[test]
    fn a_grid_asks_with_a_command() {
        let order = |column: &str| vec![(column.to_string(), false)];
        assert_eq!(
            select_command("/a/", None, &[], 5).as_deref(),
            Some("get /a/ --prefix --limit 5")
        );
        assert_eq!(
            select_command("/a/", Some("b c"), &order("mod_revision"), 5).as_deref(),
            Some("get \"/a/b c\" --prefix --sort-by MODIFY --order DESCEND --limit 5")
        );
        assert_eq!(
            select_command("alone", None, &[], 5).as_deref(),
            Some("get alone --limit 5")
        );
        assert_eq!(select_command("alone", Some("x"), &[], 5), None);
        assert_eq!(select_command("/a/", None, &order("lease"), 5), None);
    }

    #[test]
    fn templates_name_a_key_under_the_prefix() {
        assert_eq!(
            put_template("/a b/", 2),
            "put \"/a b/name-1\" \"value 1\"\nput \"/a b/name-2\" \"value 2\""
        );
        assert_eq!(delete_template("alone"), "del alone");
        assert!(whole_table_changes(&delete_template("/a/")).is_empty());
    }

    #[test]
    fn endpoints_are_separated_by_commas() {
        let config = ConnectionConfig {
            host: "a, b:1234,[::1]:5,::1, http://c:6/".to_string(),
            port: 2379,
            ..ConnectionConfig::default()
        };
        assert_eq!(
            endpoints(&config).expect("the endpoints"),
            [
                "http://a:2379",
                "http://b:1234",
                "http://[::1]:5",
                "http://[::1]:2379",
                "http://c:6"
            ]
        );
        let none = ConnectionConfig {
            host: " , ".to_string(),
            ..ConnectionConfig::default()
        };
        assert!(endpoints(&none).is_err());
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use crate::connection::DatabaseDriver;
    use crate::http_api::fake_server::{Answer, Log, Received, lines, serve};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn is_a_ping(received: &Received) -> bool {
        received.line == "POST /v3/kv/range"
            && received.json().get("key") == Some(&json!(BASE64.encode(NO_END)))
            && received.json().get("range_end").is_none()
    }

    async fn server(
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (EtcdProvider, Log) {
        let (config, log) = serve(DatabaseDriver::Etcd, move |received| {
            if is_a_ping(received) {
                Some(Answer::json(200, json!({ "header": {} })))
            } else {
                answer(received)
            }
        })
        .await;
        let provider = EtcdProvider::connect(&config).await.expect("it connects");
        (provider, log)
    }

    fn key(name: &str, revision: usize) -> Value {
        json!({
            "key": BASE64.encode(name),
            "value": BASE64.encode("v"),
            "version": "1",
            "create_revision": revision.to_string(),
            "mod_revision": revision.to_string(),
        })
    }

    /// Answers a range as the server does, out of `keys` in their order.
    fn answer_range(keys: &[String], received: &Received) -> Answer {
        let request = received.json();
        let bytes = |name: &str| {
            let text = request.get(name)?.as_str()?;
            BASE64.decode(text).ok()
        };
        let start = bytes("key").unwrap_or_default();
        let end = bytes("range_end").unwrap_or_default();
        let found: Vec<&String> = keys
            .iter()
            .filter(|key| {
                key.as_bytes() >= start.as_slice() && (end == NO_END || key.as_bytes() < &end[..])
            })
            .collect();
        let limit = match number(&request, "limit") {
            0 => found.len(),
            limit => limit as usize,
        };
        let shown: Vec<Value> = found.iter().take(limit).map(|name| key(name, 2)).collect();
        Answer::json(
            200,
            json!({
                "header": { "revision": "9" },
                "kvs": shown,
                "more": found.len() > limit,
                "count": found.len().to_string(),
            }),
        )
    }

    #[tokio::test]
    async fn keys_are_read_page_by_page_at_one_revision() {
        let keys: Vec<String> = (0..650).map(|index| format!("k/{index:04}")).collect();
        let (provider, log) = server(move |received| Some(answer_range(&keys, received))).await;
        let mut sink = CollectedRows::default();
        let count = provider
            .execute_query_streaming("", "get k/ --prefix", &mut sink)
            .await
            .expect("it streams");
        assert_eq!((count, sink.rows.len()), (650, 650));
        assert_eq!(sink.rows[649][0].as_deref(), Some("k/0649"));
        assert_eq!(
            sink.columns,
            [
                "key",
                "value",
                "version",
                "create_revision",
                "mod_revision",
                "lease"
            ]
        );
        let revisions: Vec<i64> = log
            .lock()
            .expect("the log")
            .iter()
            .skip(1)
            .map(|received| number(&received.json(), "revision"))
            .collect();
        assert_eq!(revisions, [0, 9, 9, 9]);
        let grid = provider
            .execute_query("", "get k/ --prefix")
            .await
            .expect("it runs");
        assert_eq!(grid.rows.len(), MAX_RESULT_ROWS);
        let few = provider
            .execute_query("", "get k/ --prefix --limit 3")
            .await
            .expect("it runs");
        assert_eq!(few.rows.len(), 3);
    }

    #[tokio::test]
    async fn the_tree_jumps_over_prefixes_and_says_when_it_is_cut() {
        let keys: Vec<String> = (0..1000)
            .map(|index| format!("a/{index:04}"))
            .chain(["b".to_string(), "c/1".to_string()])
            .collect();
        let (provider, log) = server(move |received| Some(answer_range(&keys, received))).await;
        let names = |tables: Vec<TableInfo>| -> Vec<String> {
            tables.into_iter().map(|table| table.name).collect()
        };
        let tables = provider.list_tables("").await.expect("the prefixes");
        assert_eq!(names(tables), ["a/", "b", "c/"]);
        assert_eq!(lines(&log).len(), 3, "a ping, and one jump over `a/`");

        let keys: Vec<String> = (0..600).map(|index| format!("k{index:04}")).collect();
        let (provider, _log) = server(move |received| Some(answer_range(&keys, received))).await;
        let tables = names(provider.list_tables("").await.expect("the prefixes"));
        assert_eq!(tables.len(), MOST_PREFIXES + 1);
        assert_eq!(tables.last().map(String::as_str), Some(MORE_PREFIXES));
        assert!(provider.describe_table("", MORE_PREFIXES).await.is_err());
    }

    #[tokio::test]
    async fn an_edit_is_written_only_over_the_revision_that_was_read() {
        let is_changed = Arc::new(AtomicBool::new(false));
        let (provider, log) = server({
            let is_changed = is_changed.clone();
            move |_| {
                Some(Answer::json(
                    200,
                    if is_changed.load(Ordering::SeqCst) {
                        json!({ "header": {}, "responses": [
                            { "response_range": { "kvs": [key("a", 8)], "count": "1" } }
                        ] })
                    } else {
                        json!({ "header": {}, "succeeded": true })
                    },
                ))
            }
        })
        .await;
        let edit = update_statement("a", "5", "new");
        provider.execute_query("", &edit).await.expect("it is kept");
        {
            let log = log.lock().expect("the log");
            let sent = log.last().expect("a request");
            assert_eq!(sent.line, "POST /v3/kv/txn");
            let request = sent.json();
            assert_eq!(request["compare"][0]["mod_revision"], json!("5"));
            assert_eq!(request["compare"][0]["target"], json!("MOD"));
            let put = &request["success"][0]["request_put"];
            assert_eq!(put["value"], json!(BASE64.encode("new")));
            assert_eq!(put["ignore_lease"], json!(true));
        }
        is_changed.store(true, Ordering::SeqCst);
        let error = provider
            .execute_query("", &edit)
            .await
            .expect_err("someone else was faster");
        let error = format!("{error:#}");
        assert!(error.contains("revision 5 then, 8 now"), "{error}");
        let error = provider
            .execute_query("", &create_statement("a", "x", None))
            .await
            .expect_err("it is there");
        assert!(format!("{error:#}").contains("exists already"));
    }

    #[tokio::test]
    async fn another_endpoint_takes_over_from_one_that_is_down() {
        let (mut config, log) = serve(DatabaseDriver::Etcd, |_| {
            Some(Answer::json(200, json!({ "header": {}, "deleted": "2" })))
        })
        .await;
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let closed_port = closed.local_addr().expect("an address").port();
        drop(closed);
        config.host = format!("127.0.0.1:{closed_port},127.0.0.1:{}", config.port);
        let provider = EtcdProvider::connect(&config).await.expect("it connects");
        let deleted = provider
            .execute_query("", "del a/b/ --prefix")
            .await
            .expect("it runs");
        assert_eq!(deleted.rows_affected, 2);
        assert_eq!(lines(&log).len(), 2);
        let status = provider
            .execute_query("", "endpoint status")
            .await
            .expect("both have a row");
        assert_eq!(status.rows.len(), 2);
        assert!(status.rows[0][10].is_some(), "the first is down");
    }

    #[tokio::test]
    async fn a_write_that_may_have_arrived_is_not_sent_again() {
        let (mut config, log) = serve(DatabaseDriver::Etcd, |received| {
            Some(if received.line == "POST /v3/kv/put" {
                Answer::json(503, json!({ "code": 14, "message": "etcdserver: timeout" }))
            } else {
                Answer::json(200, json!({ "header": {} }))
            })
        })
        .await;
        config.host = format!("127.0.0.1:{0},127.0.0.1:{0}", config.port);
        let provider = EtcdProvider::connect(&config).await.expect("it connects");
        let error = provider
            .execute_query("", "put a b")
            .await
            .expect_err("it is refused");
        assert!(format!("{error:#}").contains("etcdserver: timeout"));
        let puts = lines(&log)
            .into_iter()
            .filter(|line| line == "POST /v3/kv/put")
            .count();
        assert_eq!(puts, 1);
    }

    #[tokio::test]
    async fn a_token_is_asked_for_and_replaced_when_it_runs_out() {
        let has_expired = Arc::new(AtomicBool::new(false));
        let (mut config, log) = serve(DatabaseDriver::Etcd, {
            let has_expired = has_expired.clone();
            move |received| {
                Some(if received.line == "POST /v3/auth/authenticate" {
                    if received.json()["password"] == json!("secret") {
                        Answer::json(200, json!({ "header": {}, "token": "abc.1" }))
                    } else {
                        Answer::json(400, json!({ "code": 3, "message": "authentication failed, invalid user ID or password" }))
                    }
                } else if has_expired.swap(false, Ordering::SeqCst) {
                    Answer::json(401, json!({ "code": 16, "message": "etcdserver: invalid auth token" }))
                } else {
                    Answer::json(200, json!({ "header": {} }))
                })
            }
        })
        .await;
        config.username = "root".to_string();
        config.password = "wrong".to_string();
        let error = EtcdProvider::connect(&config)
            .await
            .err()
            .expect("it is refused");
        assert!(format!("{error:#}").contains("invalid user ID or password"));
        config.password = "secret".to_string();
        let provider = EtcdProvider::connect(&config).await.expect("it connects");
        has_expired.store(true, Ordering::SeqCst);
        provider
            .execute_query("", "put a b")
            .await
            .expect("it is sent again");
        let log = log.lock().expect("the log");
        let last = log.last().expect("a request");
        assert_eq!(last.line, "POST /v3/kv/put");
        assert_eq!(last.header("authorization"), Some("abc.1"));
        let signed_in = log
            .iter()
            .filter(|received| received.line == "POST /v3/auth/authenticate")
            .count();
        assert_eq!(signed_in, 3);
    }

    #[tokio::test]
    async fn a_read_only_connection_sends_no_write() {
        let (provider, log) = server(|_| Some(Answer::json(200, json!({ "header": {} })))).await;
        let error = provider
            .execute_guarded("", "del a")
            .await
            .expect_err("a write is refused");
        assert!(crate::read_only::is_refusal(&error));
        assert_eq!(lines(&log).len(), 1, "only the ping");
        provider
            .execute_guarded("", "get a")
            .await
            .expect("a read runs");
    }
}

/// Integration tests against a real server.
///
/// Set ETCD_TEST_URL=http://host:port, or http://user:password@host:port where the
/// server asks for one. The keys are written under a prefix of their own.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::connection::{DatabaseDriver, SslMode};
    use uuid::Uuid;

    fn config_from_env() -> ConnectionConfig {
        let url = std::env::var("ETCD_TEST_URL").expect("ETCD_TEST_URL is needed");
        let url = reqwest::Url::parse(&url).expect("ETCD_TEST_URL is an address");
        ConnectionConfig {
            driver: DatabaseDriver::Etcd,
            host: url.host_str().expect("a host").to_string(),
            port: url.port_or_known_default().unwrap_or(DEFAULT_PORT),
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

    async fn scratch() -> (EtcdProvider, String) {
        let provider = EtcdProvider::connect(&config_from_env())
            .await
            .expect("Failed to connect");
        (provider, format!("zdbt_{}/", Uuid::new_v4().simple()))
    }

    async fn remove(provider: &EtcdProvider, prefix: &str) {
        provider
            .drop_table("", prefix)
            .await
            .expect("Failed to clean up the scratch keys");
    }

    async fn run(provider: &EtcdProvider, command: &str) -> QueryResult {
        provider
            .execute_query("", command)
            .await
            .unwrap_or_else(|error| panic!("{command}: {error:#}"))
    }

    #[tokio::test]
    #[ignore = "requires an etcd server with a user (set ETCD_TEST_URL)"]
    async fn etcd_refuses_a_wrong_password() {
        let config = ConnectionConfig {
            username: "root".to_string(),
            password: "certainly wrong".to_string(),
            ..config_from_env()
        };
        // Without authentication the server refuses to give out tokens at all.
        assert!(EtcdProvider::connect(&config).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires an etcd server (set ETCD_TEST_URL)"]
    async fn etcd_keeps_text_and_bytes() {
        let (provider, prefix) = scratch().await;
        run(&provider, &format!("put {prefix}text 'Привет ☕'")).await;
        run(&provider, &format!("put {prefix}bytes \"\\x00\\xff\"")).await;
        run(&provider, &format!("put {prefix}empty ''")).await;
        let tables = provider.list_tables("").await;
        let rows = provider
            .execute_query("", &format!("get {prefix} --prefix"))
            .await;
        let ddl = provider.get_table_ddl("", &prefix).await;
        remove(&provider, &prefix).await;
        let left = run(&provider, &format!("get {prefix} --prefix")).await;
        assert!(
            tables
                .expect("the prefixes")
                .iter()
                .any(|table| table.name == prefix)
        );
        let values: Vec<Option<String>> = rows
            .expect("it runs")
            .rows
            .into_iter()
            .map(|row| row[1].clone())
            .collect();
        assert_eq!(
            values,
            [
                Some("base64:AP8=".to_string()),
                Some(String::new()),
                Some("Привет ☕".to_string())
            ]
        );
        assert!(ddl.expect("a text").contains("3 keys"));
        assert!(left.rows.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires an etcd server (set ETCD_TEST_URL)"]
    async fn etcd_pages_in_both_directions() {
        let (provider, prefix) = scratch().await;
        for index in 0..450 {
            run(&provider, &format!("put {prefix}{index:04} {index}")).await;
        }
        let mut upwards = CollectedRows::default();
        let up = provider
            .execute_query_streaming("", &format!("get {prefix} --prefix"), &mut upwards)
            .await;
        let mut downwards = CollectedRows::default();
        let down = provider
            .execute_query_streaming(
                "",
                &format!("get {prefix} --prefix --order DESCEND"),
                &mut downwards,
            )
            .await;
        let newest = provider
            .execute_query(
                "",
                &select_command(&prefix, None, &[("mod_revision".to_string(), false)], 1)
                    .expect("a command"),
            )
            .await;
        let count = provider
            .execute_query("", &format!("get {prefix} --prefix --count-only"))
            .await;
        remove(&provider, &prefix).await;
        assert_eq!(up.expect("it streams"), 450);
        assert_eq!(down.expect("it streams"), 450);
        downwards.rows.reverse();
        assert_eq!(upwards.rows, downwards.rows);
        assert_eq!(
            newest.expect("it runs").rows[0][0],
            Some(format!("{prefix}0449"))
        );
        assert_eq!(count.expect("it runs").rows, [[Some("450".to_string())]]);
    }

    #[tokio::test]
    #[ignore = "requires an etcd server (set ETCD_TEST_URL)"]
    async fn etcd_edits_keep_the_lease_and_never_overwrite_another_change() {
        let (provider, prefix) = scratch().await;
        let lease = run(&provider, "lease grant 600").await.rows[0][0]
            .clone()
            .expect("a lease");
        let key = format!("{prefix}a");
        run(&provider, &create_statement(&key, "one", Some(&lease))).await;
        let twice = provider
            .execute_query("", &create_statement(&key, "again", None))
            .await;
        let first = run(&provider, &format!("get {key}")).await;
        let revision = first.rows[0][4].clone().expect("a revision");
        run(&provider, &update_statement(&key, &revision, "two words")).await;
        let second = run(&provider, &format!("get {key}")).await;
        let late = provider
            .execute_query("", &update_statement(&key, &revision, "three"))
            .await;
        let late_delete = provider
            .execute_query("", &delete_statement(&key, &revision))
            .await;
        let life = run(&provider, &format!("lease timetolive {lease} --keys")).await;
        let leases = run(&provider, "lease list").await;
        run(&provider, &format!("lease revoke {lease}")).await;
        let gone = run(&provider, &format!("get {key}")).await;
        remove(&provider, &prefix).await;
        assert!(twice.is_err(), "the key was there");
        assert_eq!(second.rows[0][1].as_deref(), Some("two words"));
        assert_eq!(second.rows[0][5].as_ref(), Some(&lease));
        let late = format!("{:#}", late.expect_err("the revision is old"));
        assert!(late.contains("has been changed"), "{late}");
        assert!(late_delete.is_err());
        assert_eq!(life.rows[0][3].as_ref(), Some(&key));
        assert!(leases.rows.contains(&vec![Some(lease)]));
        assert!(gone.rows.is_empty(), "the lease took its key with it");
    }

    #[tokio::test]
    #[ignore = "requires an etcd server (set ETCD_TEST_URL)"]
    async fn etcd_says_how_the_cluster_is() {
        let (provider, _) = scratch().await;
        let members = run(&provider, "member list").await;
        assert_eq!(members.rows[0][1].as_deref(), Some("started"));
        let status = run(&provider, "endpoint status").await;
        assert!(status.rows[0][2].is_some(), "{:?}", status.rows);
        run(&provider, "alarm list").await;
        assert!(!provider.can_interrupt());
    }

    #[tokio::test]
    #[ignore = "requires an etcd server (set ETCD_TEST_URL)"]
    async fn etcd_reads_an_older_revision() {
        let (provider, prefix) = scratch().await;
        run(&provider, &format!("put {prefix}a old")).await;
        let revision = run(&provider, &format!("get {prefix}a")).await.rows[0][4]
            .clone()
            .expect("a revision");
        run(&provider, &format!("put {prefix}a new")).await;
        let old = provider
            .execute_query("", &format!("get {prefix}a --rev {revision}"))
            .await;
        let refused = provider
            .execute_guarded("", &format!("del {prefix}a"))
            .await;
        remove(&provider, &prefix).await;
        assert_eq!(old.expect("it runs").rows[0][1].as_deref(), Some("old"));
        assert!(crate::read_only::is_refusal(
            &refused.expect_err("a write is refused")
        ));
    }
}
