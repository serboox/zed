use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use collections::HashMap;
use db_client::{DatabaseDriver, QueryLanguage, etcd, surrealql};
use editor::{Editor, EditorEvent, HighlightKey};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, HighlightStyle, Task, WeakEntity};
use multi_buffer::{Anchor, MultiBufferOffset, MultiBufferSnapshot, ToOffset as _};
use theme::ActiveTheme as _;

use crate::console_statements::statement_spans;
use crate::dialect_words::{COLOURED_IN_ALL_SQL, data_types_for, functions_for, keywords_for};
use crate::sql_ast::dialect_for_driver;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SqlTokenKind {
    Keyword,
    DataType,
    Function,
    String,
    Number,
    Comment,
    Operator,
    Identifier,
    Variable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SqlHighlightToken {
    pub range: Range<usize>,
    pub kind: SqlTokenKind,
}

const SQL_TOKEN_KINDS: [SqlTokenKind; 9] = [
    SqlTokenKind::Keyword,
    SqlTokenKind::DataType,
    SqlTokenKind::Function,
    SqlTokenKind::String,
    SqlTokenKind::Number,
    SqlTokenKind::Comment,
    SqlTokenKind::Operator,
    SqlTokenKind::Identifier,
    SqlTokenKind::Variable,
];

impl SqlTokenKind {
    fn highlight_key(self) -> HighlightKey {
        match self {
            Self::Keyword => HighlightKey::DbSqlKeyword,
            Self::DataType => HighlightKey::DbSqlDataType,
            Self::Function => HighlightKey::DbSqlFunction,
            Self::String => HighlightKey::DbSqlString,
            Self::Number => HighlightKey::DbSqlNumber,
            Self::Comment => HighlightKey::DbSqlComment,
            Self::Operator => HighlightKey::DbSqlOperator,
            Self::Identifier => HighlightKey::DbSqlIdentifier,
            Self::Variable => HighlightKey::DbSqlVariable,
        }
    }

    fn style(self, syntax: &theme::SyntaxTheme, default_text: gpui::Hsla) -> HighlightStyle {
        let capture = match self {
            Self::Keyword => Some("keyword"),
            Self::DataType => Some("type"),
            Self::Function => Some("function"),
            Self::String => Some("string"),
            Self::Number => Some("number"),
            Self::Comment => Some("comment"),
            Self::Operator => Some("operator"),
            Self::Variable => Some("variable"),
            Self::Identifier => None,
        };
        let mut style = capture
            .and_then(|name| syntax.style_for_name(name))
            .unwrap_or_default();
        // Force an explicit color on every token so tree-sitter's string-bleed on
        // malformed input is masked on every glyph, not just recognized captures.
        if style.color.is_none() {
            style.color = Some(default_text);
        }
        style
    }
}

pub(crate) const SQL_HIGHLIGHT_DEBOUNCE: Duration = Duration::from_millis(150);

/// Above this buffer size the resilient tokenizer is skipped. The editor
/// intersects every highlighted range on each render frame, and thousands of
/// them (e.g. a pasted multi-row INSERT) stall typing and scrolling; tree-sitter
/// still provides baseline coloring past this point.
pub(crate) const SQL_HIGHLIGHT_MAX_BYTES: usize = 128 * 1024;

type AppliedRanges = Arc<(HighlightStyle, Vec<Range<Anchor>>)>;

/// Colors `editor` from our resilient tokenizer on open and, debounced, after
/// edits. This is the only in-process way to keep coloring correct after a
/// malformed region (e.g. a pasted PHP-interpolated string), which otherwise
/// makes tree-sitter paint the rest of the buffer as one string.
pub(crate) fn install_sql_highlighting(
    editor: Entity<Editor>,
    driver: DatabaseDriver,
    cx: &mut App,
) {
    let recoloring: Rc<RefCell<Option<Task<()>>>> = Rc::default();
    let start = move |editor: WeakEntity<Editor>, wait: Option<Duration>, cx: &mut App| {
        let task = cx.spawn(async move |cx| {
            if let Some(wait) = wait {
                cx.background_executor().timer(wait).await;
            }
            recolor(&editor, driver, cx).await;
        });
        *recoloring.borrow_mut() = Some(task);
    };
    start(editor.downgrade(), None, cx);
    cx.subscribe(&editor, move |editor, event, cx| {
        if matches!(event, EditorEvent::BufferEdited) {
            start(editor.downgrade(), Some(SQL_HIGHLIGHT_DEBOUNCE), cx);
        }
    })
    .detach();
}

async fn recolor(editor: &WeakEntity<Editor>, driver: DatabaseDriver, cx: &mut AsyncApp) {
    let read = editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        if snapshot.len().0 > SQL_HIGHLIGHT_MAX_BYTES {
            for kind in SQL_TOKEN_KINDS {
                editor.clear_highlights(kind.highlight_key(), cx);
            }
            return None;
        }
        Some((snapshot, applied_ranges(editor, cx)))
    });
    let Ok(Some((snapshot, applied))) = read else {
        return;
    };
    let edit_count = snapshot.edit_count();
    let changes = cx
        .background_spawn(async move { changed_ranges(&snapshot, driver, applied) })
        .await;
    editor
        .update(cx, |editor, cx| {
            if editor.buffer().read(cx).snapshot(cx).edit_count() == edit_count {
                apply_changes(editor, changes, cx);
            }
        })
        .ok();
}

fn applied_ranges(editor: &Editor, cx: &App) -> HashMap<HighlightKey, AppliedRanges> {
    editor
        .display_map
        .read(cx)
        .all_text_highlights()
        .filter(|(key, _)| {
            SQL_TOKEN_KINDS
                .iter()
                .any(|kind| kind.highlight_key() == **key)
        })
        .map(|(key, ranges)| (*key, ranges.clone()))
        .collect()
}

/// What an edit changed among the tokens of one kind.
struct ChangedRanges {
    kind: SqlTokenKind,
    /// The ranges the change was worked out against.
    applied: Option<AppliedRanges>,
    replaced: Range<usize>,
    ranges: Vec<Range<Anchor>>,
}

fn changed_ranges(
    snapshot: &MultiBufferSnapshot,
    driver: DatabaseDriver,
    mut applied: HashMap<HighlightKey, AppliedRanges>,
) -> Vec<ChangedRanges> {
    let mut tokens_by_kind: HashMap<SqlTokenKind, Vec<Range<usize>>> = HashMap::default();
    for token in highlight_tokens(&snapshot.text(), driver) {
        tokens_by_kind
            .entry(token.kind)
            .or_default()
            .push(token.range);
    }
    let mut changes = Vec::new();
    for kind in SQL_TOKEN_KINDS {
        let tokens = tokens_by_kind.remove(&kind).unwrap_or_default();
        let applied = applied.remove(&kind.highlight_key());
        let before: Vec<Range<usize>> = applied
            .iter()
            .flat_map(|applied| applied.1.iter())
            .map(|range| range.start.to_offset(snapshot).0..range.end.to_offset(snapshot).0)
            .collect();
        let kept_first = before
            .iter()
            .zip(&tokens)
            .take_while(|(before, now)| before == now)
            .count();
        let kept_last = before[kept_first..]
            .iter()
            .rev()
            .zip(tokens[kept_first..].iter().rev())
            .take_while(|(before, now)| before == now)
            .count();
        let ranges = tokens[kept_first..tokens.len() - kept_last]
            .iter()
            .map(|range| {
                snapshot.anchor_before(MultiBufferOffset(range.start))
                    ..snapshot.anchor_after(MultiBufferOffset(range.end))
            })
            .collect();
        changes.push(ChangedRanges {
            kind,
            applied,
            replaced: kept_first..before.len() - kept_last,
            ranges,
        });
    }
    changes
}

fn apply_changes(editor: &mut Editor, changes: Vec<ChangedRanges>, cx: &mut Context<Editor>) {
    let syntax = cx.theme().syntax().clone();
    let default_text = cx.theme().colors().text;
    let mut now_applied = applied_ranges(editor, cx);
    for change in changes {
        let key = change.kind.highlight_key();
        let style = change.kind.style(&syntax, default_text);
        let now_applied = now_applied.remove(&key);
        match (&now_applied, &change.applied) {
            (None, None) if change.ranges.is_empty() => continue,
            (None, None) => {}
            (Some(now_applied), Some(applied)) if Arc::ptr_eq(now_applied, applied) => {
                let is_same_style = applied.0 == style;
                if is_same_style && change.replaced.is_empty() && change.ranges.is_empty() {
                    continue;
                }
            }
            // The places are those of a list that is no longer the one applied.
            _ => continue,
        }
        // Let go of, so that the list is changed in place rather than copied.
        drop(now_applied);
        drop(change.applied);
        editor.display_map.update(cx, |map, _| {
            map.splice_highlighted_text(key, change.replaced, change.ranges, style);
        });
        cx.notify();
    }
}

/// The colors of `text` for an element that draws it without an editor.
pub(crate) fn highlighted_ranges(
    text: &str,
    driver: DatabaseDriver,
    cx: &App,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let syntax = cx.theme().syntax();
    let default_text = cx.theme().colors().text;
    highlight_tokens(text, driver)
        .into_iter()
        .map(|token| (token.range, token.kind.style(syntax, default_text)))
        .collect()
}

/// How the text of a language is cut into tokens.
#[derive(Clone, Copy)]
struct Syntax {
    line_comments: &'static [&'static str],
    /// To MySQL `--` is a comment only before a space: `1--1` is two.
    dash_comment_needs_a_space: bool,
    nested_comments: bool,
    /// Whether `"..."` is a string and not a name.
    double_quotes_hold_text: bool,
    backslash_escapes: bool,
    bracketed_names: bool,
    /// `$$...$$` and `$tag$...$tag$` are strings.
    dollar_quotes: bool,
    /// `q'[...]'` is a string.
    q_quotes: bool,
    /// `r'...'` is a string where a backslash means nothing.
    raw_strings: bool,
    /// `payload:user.id` takes a field out of a document.
    colon_paths: bool,
    /// What a parameter or a variable begins with.
    parameters: &'static [u8],
    /// What a name may hold besides letters, digits and `_`.
    name_bytes: &'static [u8],
    /// A line is a command and its arguments, the way a shell has them.
    is_a_command_line: bool,
}

const STANDARD_SQL: Syntax = Syntax {
    line_comments: &["--"],
    dash_comment_needs_a_space: false,
    nested_comments: false,
    double_quotes_hold_text: false,
    backslash_escapes: false,
    bracketed_names: false,
    dollar_quotes: false,
    q_quotes: false,
    raw_strings: false,
    colon_paths: false,
    parameters: b"@:$?",
    name_bytes: b"",
    is_a_command_line: false,
};

const MYSQL: Syntax = Syntax {
    line_comments: &["--", "#"],
    dash_comment_needs_a_space: true,
    double_quotes_hold_text: true,
    backslash_escapes: true,
    ..STANDARD_SQL
};

const POSTGRES: Syntax = Syntax {
    nested_comments: true,
    dollar_quotes: true,
    ..STANDARD_SQL
};

const COMMAND_LINE: Syntax = Syntax {
    line_comments: &[],
    double_quotes_hold_text: true,
    backslash_escapes: true,
    parameters: b"",
    is_a_command_line: true,
    ..STANDARD_SQL
};

/// `None` where the console is not coloured from here: MongoDB's is JavaScript to the
/// editor, and Aerospike has none.
fn syntax_of(driver: DatabaseDriver) -> Option<Syntax> {
    Some(match driver {
        DatabaseDriver::MySQL
        | DatabaseDriver::MariaDb
        | DatabaseDriver::TiDb
        | DatabaseDriver::SingleStore => MYSQL,
        DatabaseDriver::StarRocks => Syntax {
            line_comments: &["--"],
            dash_comment_needs_a_space: false,
            ..MYSQL
        },
        DatabaseDriver::Doris => Syntax {
            line_comments: &["--"],
            dash_comment_needs_a_space: false,
            nested_comments: true,
            ..MYSQL
        },
        DatabaseDriver::PostgreSQL
        | DatabaseDriver::CockroachDb
        | DatabaseDriver::TimescaleDb
        | DatabaseDriver::YugabyteDb
        | DatabaseDriver::Greenplum
        | DatabaseDriver::Redshift => POSTGRES,
        DatabaseDriver::QuestDb => Syntax {
            dollar_quotes: false,
            ..POSTGRES
        },
        DatabaseDriver::SQLite => Syntax {
            bracketed_names: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::SqlServer => Syntax {
            nested_comments: true,
            bracketed_names: true,
            name_bytes: b"#",
            ..STANDARD_SQL
        },
        DatabaseDriver::ClickHouse => Syntax {
            line_comments: &["--", "#", "//"],
            backslash_escapes: true,
            dollar_quotes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::Cassandra => Syntax {
            line_comments: &["--", "//"],
            dollar_quotes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::Trino | DatabaseDriver::DynamoDb => STANDARD_SQL,
        DatabaseDriver::Kafka => Syntax {
            parameters: b"",
            ..STANDARD_SQL
        },
        DatabaseDriver::InfluxDb => Syntax {
            backslash_escapes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::Snowflake => Syntax {
            line_comments: &["--", "//"],
            backslash_escapes: true,
            dollar_quotes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::BigQuery => Syntax {
            line_comments: &["--", "#"],
            double_quotes_hold_text: true,
            backslash_escapes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::Databricks => Syntax {
            nested_comments: true,
            double_quotes_hold_text: true,
            backslash_escapes: true,
            raw_strings: true,
            colon_paths: true,
            parameters: b":?",
            ..STANDARD_SQL
        },
        // A colon stands in its objects, and `?` and `$1` are parameters as well.
        DatabaseDriver::Couchbase => Syntax {
            double_quotes_hold_text: true,
            backslash_escapes: true,
            parameters: b"$@?",
            ..STANDARD_SQL
        },
        DatabaseDriver::SapHana => Syntax {
            name_bytes: b"#$",
            parameters: b":?",
            ..STANDARD_SQL
        },
        DatabaseDriver::Oracle => Syntax {
            name_bytes: b"#$",
            parameters: b":&",
            q_quotes: true,
            ..STANDARD_SQL
        },
        DatabaseDriver::DuckDb => Syntax {
            nested_comments: true,
            dollar_quotes: true,
            parameters: b"$?",
            ..STANDARD_SQL
        },
        DatabaseDriver::Neo4j => Syntax {
            line_comments: &["//"],
            double_quotes_hold_text: true,
            backslash_escapes: true,
            parameters: b"$",
            ..STANDARD_SQL
        },
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => Syntax {
            line_comments: &[],
            double_quotes_hold_text: true,
            backslash_escapes: true,
            parameters: b"",
            ..STANDARD_SQL
        },
        DatabaseDriver::Redis | DatabaseDriver::Valkey => COMMAND_LINE,
        // Both have readers of their own, which their providers use as well.
        DatabaseDriver::SurrealDb | DatabaseDriver::Etcd => return None,
        DatabaseDriver::MongoDB | DatabaseDriver::Aerospike => return None,
    })
}

/// Whether the text of this driver's console is coloured by [`highlight_tokens`].
pub(crate) fn colours_the_text_of(driver: DatabaseDriver) -> bool {
    syntax_of(driver).is_some()
        || matches!(driver, DatabaseDriver::SurrealDb | DatabaseDriver::Etcd)
}

/// The words of a driver in upper case, whichever way its language spells them.
struct Vocabulary {
    keywords: HashSet<String>,
    functions: HashSet<String>,
    data_types: HashSet<String>,
}

impl Vocabulary {
    fn new(driver: DatabaseDriver) -> Self {
        let in_upper_case = |words: Vec<&'static str>| -> HashSet<String> {
            words.into_iter().map(str::to_ascii_uppercase).collect()
        };
        let mut keywords = keywords_for(driver);
        if matches!(
            driver.query_language(),
            QueryLanguage::Sql | QueryLanguage::Cql
        ) {
            keywords.extend(COLOURED_IN_ALL_SQL);
        }
        Self {
            keywords: in_upper_case(keywords),
            functions: in_upper_case(functions_for(driver)),
            data_types: in_upper_case(data_types_for(driver)),
        }
    }

    fn of(driver: DatabaseDriver) -> Option<&'static Self> {
        static VOCABULARIES: OnceLock<Vec<(DatabaseDriver, Vocabulary)>> = OnceLock::new();
        VOCABULARIES
            .get_or_init(|| {
                DatabaseDriver::ALL
                    .into_iter()
                    .map(|driver| (driver, Vocabulary::new(driver)))
                    .collect()
            })
            .iter()
            .find(|(known, _)| *known == driver)
            .map(|(_, vocabulary)| vocabulary)
    }
}

/// Functions that are called without parentheses.
const BARE_FUNCTIONS: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "SESSION_USER",
];

/// The same in the dialects that have them. Elsewhere each may be a column.
const BARE_FUNCTIONS_OF_SOME: &[&str] = &[
    "CURRENT_SCHEMA",
    "CURRENT_UTCTIMESTAMP",
    "ROWID",
    "ROWNUM",
    "SYSDATE",
    "SYSTIMESTAMP",
];

/// Tokenizes a console for syntax coloring by the language of its database, SQL one
/// statement at a time.
///
/// Each statement is tokenized over its own byte slice, so a malformed
/// statement (for example a pasted PHP-interpolated string with unbalanced
/// quotes) can only mis-color itself: no token range can extend past its
/// statement, and a later well-formed statement is always colored correctly.
/// This is the resilience the console needs, because tree-sitter would instead
/// paint the whole rest of the buffer as one string once a quote goes unclosed.
/// Where nothing says where a statement ends, a quote left open ends with its line.
pub(crate) fn highlight_tokens(text: &str, driver: DatabaseDriver) -> Vec<SqlHighlightToken> {
    let Some(vocabulary) = Vocabulary::of(driver) else {
        return Vec::new();
    };
    match driver {
        DatabaseDriver::SurrealDb => return surrealql_tokens(text, vocabulary),
        DatabaseDriver::Etcd => return etcd_tokens(text),
        _ => {}
    }
    let Some(syntax) = syntax_of(driver) else {
        return Vec::new();
    };
    let mut tokens = Vec::new();
    if syntax.is_a_command_line {
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            tokenize_command(line, start, vocabulary, &mut tokens);
            start += line.len();
        }
        return tokens;
    }
    let dialect = dialect_for_driver(driver);
    let spans = match &dialect {
        Some(dialect) => statement_spans(text, Some(dialect.as_ref())),
        None => vec![0..text.len()],
    };
    for span in spans {
        Tokenizer {
            bytes: text[span.clone()].as_bytes(),
            statement: &text[span.clone()],
            base: span.start,
            syntax: &syntax,
            vocabulary,
            an_open_quote_ends_with_its_line: dialect.is_none(),
            tokens: &mut tokens,
        }
        .run();
    }
    tokens
}

fn surrealql_tokens(text: &str, vocabulary: &Vocabulary) -> Vec<SqlHighlightToken> {
    use surrealql::TokenKind;

    let tokens = surrealql::tokens(text);
    let mut before: Option<&surrealql::Token> = None;
    let mut coloured = Vec::with_capacity(tokens.len());
    for (index, token) in tokens.iter().enumerate() {
        let kind = match token.kind {
            TokenKind::Comment => SqlTokenKind::Comment,
            TokenKind::Text | TokenKind::Regex => SqlTokenKind::String,
            TokenKind::Number | TokenKind::Duration | TokenKind::RecordId => SqlTokenKind::Number,
            TokenKind::Parameter => SqlTokenKind::Variable,
            TokenKind::Path => SqlTokenKind::Function,
            TokenKind::QuotedName => SqlTokenKind::Identifier,
            TokenKind::Symbol => SqlTokenKind::Operator,
            TokenKind::Word => {
                let after = tokens
                    .iter()
                    .skip(index + 1)
                    .find(|token| token.kind != TokenKind::Comment)
                    .map(|token| token.text(text))
                    .unwrap_or_default();
                let before = before.map(|token| token.text(text)).unwrap_or_default();
                kind_of_surrealql_word(token.text(text), before, after, vocabulary)
            }
        };
        if token.kind != TokenKind::Comment {
            before = Some(token);
        }
        push(&mut coloured, 0, token.start, token.end, kind);
    }
    coloured
}

/// The language reserves few words, so what stands around one decides: `type` is a
/// field in `a.type` and in `{ type: 1 }`, and `string` is a type only where a type is
/// expected.
fn kind_of_surrealql_word(
    word: &str,
    before: &str,
    after: &str,
    vocabulary: &Vocabulary,
) -> SqlTokenKind {
    let upper = word.to_ascii_uppercase();
    let is_called = after == "(";
    if before == "." {
        return if is_called {
            SqlTokenKind::Function
        } else {
            SqlTokenKind::Identifier
        };
    }
    if is_called && vocabulary.functions.contains(&upper) {
        return SqlTokenKind::Function;
    }
    let is_a_type_expected =
        matches!(before, "<" | "|" | ":") || before.eq_ignore_ascii_case("TYPE");
    if is_a_type_expected && vocabulary.data_types.contains(&upper) {
        return SqlTokenKind::DataType;
    }
    if after != ":" && vocabulary.keywords.contains(&upper) {
        return SqlTokenKind::Keyword;
    }
    SqlTokenKind::Identifier
}

fn etcd_tokens(text: &str) -> Vec<SqlHighlightToken> {
    use etcd::TokenKind;

    let mut coloured = Vec::new();
    for token in etcd::tokens(text) {
        let kind = match token.kind {
            TokenKind::Command => SqlTokenKind::Keyword,
            TokenKind::Subcommand => SqlTokenKind::Function,
            TokenKind::Flag => SqlTokenKind::Variable,
            TokenKind::Number => SqlTokenKind::Number,
            TokenKind::Text => SqlTokenKind::String,
            TokenKind::Argument => SqlTokenKind::Identifier,
            TokenKind::Comment => SqlTokenKind::Comment,
            TokenKind::Separator => continue,
        };
        push(&mut coloured, 0, token.range.start, token.range.end, kind);
    }
    coloured
}

/// The command is the first word, and only a word right after it can be a command of
/// its own. Everything else is the reader's: keys, values, and options.
fn tokenize_command(
    line: &str,
    base: usize,
    vocabulary: &Vocabulary,
    out: &mut Vec<SqlHighlightToken>,
) {
    let bytes = line.as_bytes();
    let mut index = 0;
    let mut position = 0;
    while let Some(byte) = bytes.get(index) {
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let start = index;
        if matches!(byte, b'"' | b'\'') {
            index = end_of_quoted(bytes, index, *byte, true, true);
            push(out, base, start, index, SqlTokenKind::String);
        } else {
            while bytes
                .get(index)
                .is_some_and(|byte| !byte.is_ascii_whitespace())
            {
                index += 1;
            }
            let word = &line[start..index];
            let upper = word.to_ascii_uppercase();
            let is_number = word.bytes().any(|byte| byte.is_ascii_digit())
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'+'));
            let kind = if position == 0 && vocabulary.keywords.contains(&upper) {
                SqlTokenKind::Keyword
            } else if is_number {
                SqlTokenKind::Number
            } else if word.starts_with("--") {
                SqlTokenKind::Variable
            } else if position > 0 && vocabulary.functions.contains(&upper) {
                SqlTokenKind::Function
            } else {
                SqlTokenKind::Identifier
            };
            push(out, base, start, index, kind);
        }
        position += 1;
    }
}

/// The index after the quote that opens at `start`, or where it stops when it is left
/// open: the end of the line or of the text.
fn end_of_quoted(
    bytes: &[u8],
    start: usize,
    closing: u8,
    backslash_escapes: bool,
    ends_with_its_line: bool,
) -> usize {
    let mut index = start + 1;
    while let Some(byte) = bytes.get(index) {
        if *byte == b'\\' && backslash_escapes && index + 1 < bytes.len() {
            index += 2;
        } else if *byte == closing {
            if bytes.get(index + 1) != Some(&closing) {
                return index + 1;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    if !ends_with_its_line {
        return bytes.len();
    }
    bytes
        .iter()
        .skip(start)
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |length| start + length)
}

struct Tokenizer<'a> {
    statement: &'a str,
    bytes: &'a [u8],
    base: usize,
    syntax: &'a Syntax,
    vocabulary: &'a Vocabulary,
    an_open_quote_ends_with_its_line: bool,
    tokens: &'a mut Vec<SqlHighlightToken>,
}

impl Tokenizer<'_> {
    fn run(&mut self) {
        let mut index = 0;
        while let Some(byte) = self.bytes.get(index) {
            if byte.is_ascii_whitespace() {
                index += 1;
                continue;
            }
            let (end, kind) = self.token_at(index, *byte);
            push(self.tokens, self.base, index, end, kind);
            index = end.max(index + 1);
        }
    }

    fn at(&self, index: usize) -> Option<u8> {
        self.bytes.get(index).copied()
    }

    fn token_at(&self, start: usize, byte: u8) -> (usize, SqlTokenKind) {
        if let Some(end) = self.end_of_comment(start) {
            return (end, SqlTokenKind::Comment);
        }
        if self.syntax.dollar_quotes
            && byte == b'$'
            && let Some(end) = self.end_of_dollar_quoted(start)
        {
            return (end, SqlTokenKind::String);
        }
        let quoted = |closing: u8, backslash_escapes: bool| {
            end_of_quoted(
                self.bytes,
                start,
                closing,
                backslash_escapes,
                self.an_open_quote_ends_with_its_line,
            )
        };
        match byte {
            b'\'' => {
                // PostgreSQL's `E'...'` has the escapes that its other strings do not.
                let has_a_mark = start
                    .checked_sub(1)
                    .and_then(|before| self.at(before))
                    .is_some_and(|before| before.eq_ignore_ascii_case(&b'E'))
                    && !start
                        .checked_sub(2)
                        .and_then(|before| self.at(before))
                        .is_some_and(|before| self.is_in_a_name(before));
                let backslash_escapes =
                    self.syntax.backslash_escapes || (self.syntax.dollar_quotes && has_a_mark);
                (quoted(b'\'', backslash_escapes), SqlTokenKind::String)
            }
            b'"' if self.syntax.double_quotes_hold_text => (
                quoted(b'"', self.syntax.backslash_escapes),
                SqlTokenKind::String,
            ),
            b'"' => (quoted(b'"', false), SqlTokenKind::Identifier),
            b'`' => (quoted(b'`', false), SqlTokenKind::Identifier),
            b'[' if self.syntax.bracketed_names => (quoted(b']', false), SqlTokenKind::Identifier),
            // A cast, or the path of a name that is not written yet.
            b':' if self.at(start + 1) == Some(b':') => (start + 2, SqlTokenKind::Operator),
            b':' if self.syntax.colon_paths
                && start
                    .checked_sub(1)
                    .and_then(|before| self.at(before))
                    .is_some_and(|before| {
                        self.is_in_a_name(before) || matches!(before, b')' | b']' | b'`')
                    }) =>
            {
                (start + 1, SqlTokenKind::Operator)
            }
            _ if self.syntax.parameters.contains(&byte) => {
                let mut end = start + 1;
                if byte == b'@' && self.at(end) == Some(b'@') {
                    end += 1;
                }
                let name = end;
                while self.at(end).is_some_and(|byte| self.is_in_a_name(byte)) {
                    end += 1;
                }
                let is_a_parameter = byte == b'?' || end > name;
                let kind = if is_a_parameter {
                    SqlTokenKind::Variable
                } else {
                    SqlTokenKind::Operator
                };
                (end, kind)
            }
            _ if byte.is_ascii_digit() => {
                let mut end = start + 1;
                while self
                    .at(end)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
                {
                    end += 1;
                }
                (end, SqlTokenKind::Number)
            }
            _ if self.is_in_a_name(byte) => self.word_at(start),
            _ => (start + 1, SqlTokenKind::Operator),
        }
    }

    fn is_in_a_name(&self, byte: u8) -> bool {
        byte.is_ascii_alphanumeric()
            || byte == b'_'
            || byte >= 0x80
            || self.syntax.name_bytes.contains(&byte)
    }

    fn word_at(&self, start: usize) -> (usize, SqlTokenKind) {
        let mut end = start;
        while self.at(end).is_some_and(|byte| self.is_in_a_name(byte)) {
            end += 1;
        }
        let word = &self.statement[start..end];
        if self.syntax.raw_strings
            && matches!(word, "r" | "R")
            && let Some(quote @ (b'\'' | b'"')) = self.at(end)
        {
            let ends_with_its_line = self.an_open_quote_ends_with_its_line;
            let end = end_of_quoted(self.bytes, end, quote, false, ends_with_its_line);
            return (end, SqlTokenKind::String);
        }
        if self.syntax.q_quotes
            && matches!(word, "q" | "Q" | "nq" | "NQ" | "Nq" | "nQ")
            && self.at(end) == Some(b'\'')
            && let Some(end) = self.end_of_q_quoted(end)
        {
            return (end, SqlTokenKind::String);
        }
        (end, self.kind_of_word(word, start, end))
    }

    fn kind_of_word(&self, word: &str, start: usize, end: usize) -> SqlTokenKind {
        let upper = word.to_ascii_uppercase();
        let is_called = self
            .bytes
            .iter()
            .skip(end)
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(&b'(');
        // `t.date` is a column, whatever its name means elsewhere.
        let belongs_to_something =
            start.checked_sub(1).and_then(|before| self.at(before)) == Some(b'.');
        if belongs_to_something {
            return if is_called {
                SqlTokenKind::Function
            } else {
                SqlTokenKind::Identifier
            };
        }
        let is_known_to_be_a_function = self.vocabulary.functions.contains(&upper);
        if is_called && is_known_to_be_a_function {
            return SqlTokenKind::Function;
        }
        if self.vocabulary.data_types.contains(&upper) {
            return SqlTokenKind::DataType;
        }
        if BARE_FUNCTIONS.contains(&upper.as_str())
            || (is_known_to_be_a_function && BARE_FUNCTIONS_OF_SOME.contains(&upper.as_str()))
        {
            return SqlTokenKind::Function;
        }
        if self.vocabulary.keywords.contains(&upper) {
            return SqlTokenKind::Keyword;
        }
        if is_called {
            return SqlTokenKind::Function;
        }
        SqlTokenKind::Identifier
    }

    fn end_of_comment(&self, start: usize) -> Option<usize> {
        let rest = self.bytes.get(start..)?;
        let opens_a_line_comment = self.syntax.line_comments.iter().any(|mark| {
            rest.starts_with(mark.as_bytes())
                && (*mark != "--"
                    || !self.syntax.dash_comment_needs_a_space
                    || rest.get(2).is_none_or(|byte| *byte <= b' '))
        });
        if opens_a_line_comment {
            let length = rest.iter().position(|byte| *byte == b'\n');
            return Some(length.map_or(self.bytes.len(), |length| start + length));
        }
        if !rest.starts_with(b"/*") {
            return None;
        }
        let mut depth = 1usize;
        let mut index = start + 2;
        while depth > 0 {
            match (self.at(index), self.at(index + 1)) {
                (None, _) => return Some(self.bytes.len()),
                (Some(b'*'), Some(b'/')) => {
                    depth -= 1;
                    index += 2;
                }
                (Some(b'/'), Some(b'*')) if self.syntax.nested_comments => {
                    depth += 1;
                    index += 2;
                }
                _ => index += 1,
            }
        }
        Some(index)
    }

    fn end_of_dollar_quoted(&self, start: usize) -> Option<usize> {
        let rest = self.bytes.get(start + 1..)?;
        let tag_length = rest.iter().position(|byte| *byte == b'$')?;
        let tag = rest.get(..tag_length)?;
        let is_a_tag = tag
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80)
            && !tag.first().is_some_and(|first| first.is_ascii_digit());
        if !is_a_tag {
            return None;
        }
        let mark = self.bytes.get(start..start + tag_length + 2)?;
        let text = start + mark.len();
        let length = self
            .bytes
            .get(text..)?
            .windows(mark.len())
            .position(|window| window == mark);
        Some(length.map_or(self.bytes.len(), |length| text + length + mark.len()))
    }

    /// The string of Oracle whose quote is at `quote`: `q'[it's]'`.
    fn end_of_q_quoted(&self, quote: usize) -> Option<usize> {
        let opening = self.at(quote + 1)?;
        let closing = match opening {
            b'[' => b']',
            b'(' => b')',
            b'{' => b'}',
            b'<' => b'>',
            other => other,
        };
        let text = quote + 2;
        let length = self
            .bytes
            .get(text..)?
            .windows(2)
            .position(|window| window == [closing, b'\'']);
        Some(length.map_or(self.bytes.len(), |length| text + length + 2))
    }
}

fn push(
    out: &mut Vec<SqlHighlightToken>,
    base: usize,
    start: usize,
    end: usize,
    kind: SqlTokenKind,
) {
    if end > start {
        out.push(SqlHighlightToken {
            range: (base + start)..(base + end),
            kind,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use language::Buffer;
    use multi_buffer::MultiBuffer;

    #[gpui::test]
    fn an_edit_changes_only_the_ranges_around_it(cx: &mut App) {
        const STATEMENT: &str = "SELECT a FROM t;\n";
        let buffer = cx.new(|cx| Buffer::local(STATEMENT.repeat(100), cx));
        let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
        let driver = DatabaseDriver::MySQL;

        let snapshot = buffer.read(cx).snapshot(cx);
        let first = changed_ranges(&snapshot, driver, HashMap::default());
        let applied: HashMap<HighlightKey, AppliedRanges> = first
            .into_iter()
            .map(|change| {
                let ranges = Arc::new((HighlightStyle::default(), change.ranges));
                (change.kind.highlight_key(), ranges)
            })
            .collect();
        let tokens: usize = applied.values().map(|applied| applied.1.len()).sum();
        assert!(tokens >= 400, "four words in each statement, got {tokens}");

        let unchanged = changed_ranges(&snapshot, driver, applied.clone());
        assert!(
            unchanged
                .iter()
                .all(|change| change.replaced.is_empty() && change.ranges.is_empty()),
            "the same text changes nothing"
        );

        let at = MultiBufferOffset(STATEMENT.len() * 50 + "SELECT a FROM t".len());
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(at..at, " WHERE b = 1")], None, cx);
        });
        let snapshot = buffer.read(cx).snapshot(cx);
        let changes = changed_ranges(&snapshot, driver, applied);
        let keywords = changes
            .iter()
            .find(|change| change.kind == SqlTokenKind::Keyword)
            .expect("every kind is reported");
        assert_eq!(keywords.replaced, 102..102, "two keywords in each of 51");
        assert_eq!(keywords.ranges.len(), 1, "WHERE");
        let touched: usize = changes
            .iter()
            .map(|change| change.replaced.len() + change.ranges.len())
            .sum();
        assert!(touched < 12, "one clause was added, {touched} ranges moved");
    }

    fn find_token<'a>(
        tokens: &'a [SqlHighlightToken],
        text: &str,
        value: &str,
        kind: SqlTokenKind,
    ) -> Option<&'a SqlHighlightToken> {
        tokens
            .iter()
            .find(|token| token.kind == kind && &text[token.range.clone()] == value)
    }

    #[test]
    fn tokenizes_basic_select() {
        let text = "SELECT id FROM users;";
        let tokens = highlight_tokens(text, DatabaseDriver::MySQL);
        assert!(find_token(&tokens, text, "SELECT", SqlTokenKind::Keyword).is_some());
        assert!(find_token(&tokens, text, "FROM", SqlTokenKind::Keyword).is_some());
        assert!(find_token(&tokens, text, "id", SqlTokenKind::Identifier).is_some());
        assert!(find_token(&tokens, text, "users", SqlTokenKind::Identifier).is_some());
    }

    #[test]
    fn classifies_types_functions_numbers_strings_and_comments() {
        let text = "-- note\nSELECT COUNT(*), CAST(x AS INT), 42, 'hi' FROM t;";
        let tokens = highlight_tokens(text, DatabaseDriver::MySQL);
        assert!(find_token(&tokens, text, "-- note", SqlTokenKind::Comment).is_some());
        assert!(find_token(&tokens, text, "COUNT", SqlTokenKind::Function).is_some());
        assert!(find_token(&tokens, text, "INT", SqlTokenKind::DataType).is_some());
        assert!(find_token(&tokens, text, "42", SqlTokenKind::Number).is_some());
        assert!(find_token(&tokens, text, "'hi'", SqlTokenKind::String).is_some());
    }

    #[test]
    fn a_console_without_a_language_of_ours_is_left_alone() {
        assert!(highlight_tokens("db.users.find()", DatabaseDriver::MongoDB).is_empty());
        assert!(highlight_tokens("GET foo", DatabaseDriver::Aerospike).is_empty());
    }

    #[test]
    fn every_other_driver_colours_its_own_words() {
        for driver in DatabaseDriver::ALL {
            let keywords = keywords_for(driver);
            assert_eq!(
                colours_the_text_of(driver),
                !keywords.is_empty(),
                "{driver}"
            );
            let Some(keyword) = keywords.first() else {
                continue;
            };
            let text = format!("{keyword} 42");
            let tokens = highlight_tokens(&text, driver);
            assert!(
                find_token(&tokens, &text, keyword, SqlTokenKind::Keyword).is_some(),
                "{driver}: {tokens:?}"
            );
            assert!(
                find_token(&tokens, &text, "42", SqlTokenKind::Number).is_some(),
                "{driver}: {tokens:?}"
            );
        }
    }

    #[track_caller]
    fn assert_coloured(driver: DatabaseDriver, text: &str, expected: &[(&str, SqlTokenKind)]) {
        let tokens = highlight_tokens(text, driver);
        for (value, kind) in expected {
            assert!(
                find_token(&tokens, text, value, *kind).is_some(),
                "{driver}: {value} is no {kind:?} in {tokens:?}"
            );
        }
        for pair in tokens.windows(2) {
            assert!(pair[0].range.end <= pair[1].range.start, "{pair:?}");
        }
    }

    #[test]
    fn a_double_quote_opens_a_name_or_a_string_by_the_dialect() {
        for driver in [DatabaseDriver::PostgreSQL, DatabaseDriver::Oracle] {
            assert_coloured(
                driver,
                "SELECT \"a b\" FROM t",
                &[("\"a b\"", SqlTokenKind::Identifier)],
            );
        }
        for driver in [DatabaseDriver::TiDb, DatabaseDriver::Couchbase] {
            assert_coloured(
                driver,
                "SELECT \"a b\", `c d` FROM t",
                &[
                    ("\"a b\"", SqlTokenKind::String),
                    ("`c d`", SqlTokenKind::Identifier),
                ],
            );
        }
    }

    #[test]
    fn a_block_of_oracle_is_coloured_by_its_own_words() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::Oracle,
            "DECLARE\n  n PLS_INTEGER := 1; -- it's one\nBEGIN\n  FOR r IN (SELECT ename FROM \"Emp\" WHERE id = :wanted AND d < SYSDATE) LOOP\n    dbms_output.put_line(NVL(r.ename, q'[it's; none]'));\n  END LOOP;\nEXCEPTION WHEN OTHERS THEN RAISE;\nEND;\n/\nSELECT v$x FROM dual;",
            &[
                ("DECLARE", Keyword),
                ("PLS_INTEGER", DataType),
                ("1", Number),
                ("-- it's one", Comment),
                ("BEGIN", Keyword),
                ("LOOP", Keyword),
                ("\"Emp\"", Identifier),
                (":wanted", Variable),
                ("SYSDATE", Function),
                ("put_line", Function),
                ("NVL", Function),
                ("q'[it's; none]'", String),
                ("EXCEPTION", Keyword),
                ("OTHERS", Keyword),
                ("RAISE", Keyword),
                ("SELECT", Keyword),
                ("v$x", Identifier),
            ],
        );
    }

    #[test]
    fn a_block_of_sqlscript_is_coloured_by_its_own_words() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::SapHana,
            "DO BEGIN\n  DECLARE total DECIMAL(10,2) = 0;\n  t = SELECT TOP 5 * FROM \"SHOP\".orders WHERE id = :total;\n  IF :total > 1 THEN SELECT IFNULL(a, 'none') FROM :t; ELSEIF 1 = 1 THEN UPSERT x VALUES (?); END IF;\nEND; -- done",
            &[
                ("DO", Keyword),
                ("BEGIN", Keyword),
                ("DECLARE", Keyword),
                ("DECIMAL", DataType),
                ("TOP", Keyword),
                ("\"SHOP\"", Identifier),
                (":total", Variable),
                ("IFNULL", Function),
                ("'none'", String),
                ("ELSEIF", Keyword),
                ("UPSERT", Keyword),
                ("?", Variable),
                ("-- done", Comment),
            ],
        );
    }

    #[test]
    fn a_query_of_kafka_is_coloured_by_its_own_words() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::Kafka,
            "SELECT value->>'user.id' AS id FROM \"orders-v2\" -- it's\nWHERE timestamp > now() - interval '15m' AND partition IN (3) AND key ILIKE 'it''s%' ORDER BY timestamp DESC LIMIT 5 SCAN ALL DEFAULT PARTITIONER",
            &[
                ("SELECT", Keyword),
                ("value", Identifier),
                ("'user.id'", String),
                ("\"orders-v2\"", Identifier),
                ("-- it's", Comment),
                ("timestamp", Identifier),
                ("now", Function),
                ("interval", Keyword),
                ("'15m'", String),
                ("partition", Identifier),
                ("3", Number),
                ("ILIKE", Keyword),
                ("'it''s%'", String),
                ("5", Number),
                ("SCAN", Keyword),
                ("ALL", Keyword),
                ("DEFAULT", Keyword),
                ("PARTITIONER", Keyword),
            ],
        );
        assert_coloured(
            DatabaseDriver::Kafka,
            "SHOW CONSUMER GROUP \"billing\"",
            &[
                ("SHOW", Keyword),
                ("CONSUMER", Keyword),
                ("GROUP", Keyword),
                ("\"billing\"", Identifier),
            ],
        );
    }

    #[test]
    fn strings_and_comments_of_each_dialect_are_read_to_their_end() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::PostgreSQL,
            "SELECT a #> '{b}', c::INT, 'C:\\', E'it\\'s', $x$ it's $x$ FROM t WHERE d = $1",
            &[
                ("::", Operator),
                ("INT", DataType),
                ("'C:\\'", String),
                ("'it\\'s'", String),
                ("$x$ it's $x$", String),
                ("$1", Variable),
            ],
        );
        assert_coloured(
            DatabaseDriver::Oracle,
            "SELECT q'[it's]', v$x, SYSDATE FROM dual WHERE a = :b -- it's",
            &[
                ("q'[it's]'", String),
                ("v$x", Identifier),
                ("SYSDATE", Function),
                (":b", Variable),
                ("-- it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::MySQL,
            "SELECT 1--1, sysdate, t.date FROM t # it's",
            &[
                ("# it's", Comment),
                ("sysdate", Identifier),
                ("date", Identifier),
            ],
        );
        assert_coloured(
            DatabaseDriver::DuckDb,
            "/* a /* b */ c */ FROM t SELECT $$it's$$",
            &[("/* a /* b */ c */", Comment), ("$$it's$$", String)],
        );
    }

    #[test]
    fn the_dialect_of_duckdb_is_coloured() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::DuckDb,
            "FROM read_parquet('a.parquet') AS p ASOF JOIN \"my t\" USING (id) SELECT * EXCLUDE (note), list_filter(tags, lambda x: x <> E'it\\'s'), v::HUGEINT WHERE a = $lowest AND b = $1 QUALIFY row_number() OVER (PARTITION BY id) = 1.5 -- it's",
            &[
                ("FROM", Keyword),
                ("read_parquet", Function),
                ("'a.parquet'", String),
                ("ASOF", Keyword),
                ("\"my t\"", Identifier),
                ("EXCLUDE", Keyword),
                ("list_filter", Function),
                ("lambda", Keyword),
                ("'it\\'s'", String),
                ("HUGEINT", DataType),
                ("$lowest", Variable),
                ("$1", Variable),
                ("QUALIFY", Keyword),
                ("row_number", Function),
                ("PARTITION", Keyword),
                ("1.5", Number),
                ("-- it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::DuckDb,
            "PIVOT t ON city; SUMMARIZE t; INSTALL icu; ATTACH 'b.duckdb' AS b",
            &[
                ("PIVOT", Keyword),
                ("city", Identifier),
                ("SUMMARIZE", Keyword),
                ("INSTALL", Keyword),
                ("icu", Identifier),
                ("ATTACH", Keyword),
                ("'b.duckdb'", String),
            ],
        );
    }

    #[test]
    fn the_dialect_of_couchbase_is_coloured() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::Couchbase,
            "SELECT META(h).id, {\"a\":price, 'b': $1} AS `my hotel` -- it's\nFROM hotel AS h USE KEYS [\"k\\\"1\"] UNNEST h.reviews AS r\nWHERE ANY v IN h.tags SATISFIES v = $tag END AND h.city IS NOT MISSING AND ARRAY_LENGTH(h.b) > 1.5",
            &[
                ("META", Function),
                ("\"a\"", String),
                (":", Operator),
                ("price", Identifier),
                ("$1", Variable),
                ("`my hotel`", Identifier),
                ("-- it's", Comment),
                ("USE", Keyword),
                ("KEYS", Keyword),
                ("\"k\\\"1\"", String),
                ("UNNEST", Keyword),
                ("ANY", Keyword),
                ("SATISFIES", Keyword),
                ("$tag", Variable),
                ("MISSING", Keyword),
                ("ARRAY_LENGTH", Function),
                ("1.5", Number),
            ],
        );
    }

    #[test]
    fn the_dialect_of_databricks_is_coloured() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::Databricks,
            "SELECT r'C:\\' AS p, payload:user.id, `odd name`, \"it\\\"s\", CAST(a AS STRUCT<b: BIGINT>) /* a /* b */ c */ FROM main.shop.orders WHERE day = :day QUALIFY ROW_NUMBER() OVER (ORDER BY a) = 1",
            &[
                ("r'C:\\'", String),
                ("payload", Identifier),
                ("user", Identifier),
                ("`odd name`", Identifier),
                ("\"it\\\"s\"", String),
                ("STRUCT", DataType),
                ("BIGINT", DataType),
                ("/* a /* b */ c */", Comment),
                (":day", Variable),
                ("QUALIFY", Keyword),
                ("ROW_NUMBER", Function),
            ],
        );
    }

    #[test]
    fn the_databases_that_speak_like_postgres_have_words_of_their_own() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::TimescaleDb,
            "SELECT time_bucket('1 hour', ts), \"Odd Name\", $$it's$$ FROM metrics WHERE id = $1 -- it's",
            &[
                ("time_bucket", Function),
                ("'1 hour'", String),
                ("\"Odd Name\"", Identifier),
                ("$$it's$$", String),
                ("$1", Variable),
                ("-- it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::YugabyteDb,
            "CREATE TABLE t (id bigint, PRIMARY KEY (id HASH)) SPLIT INTO 4 TABLETS; SELECT yb_hash_code(1)",
            &[
                ("HASH", Keyword),
                ("SPLIT", Keyword),
                ("TABLETS", Keyword),
                ("yb_hash_code", Function),
            ],
        );
        assert_coloured(
            DatabaseDriver::Greenplum,
            "CREATE TABLE t (id int) WITH (appendoptimized=true) DISTRIBUTED BY (id)",
            &[("appendoptimized", Keyword), ("DISTRIBUTED", Keyword)],
        );
        assert_coloured(
            DatabaseDriver::QuestDb,
            "SELECT ts, avg(price) FROM trades ASOF JOIN quotes ON (symbol) SAMPLE BY 1h FILL(PREV) ALIGN TO CALENDAR LIMIT -10",
            &[
                ("ASOF", Keyword),
                ("SAMPLE", Keyword),
                ("ALIGN", Keyword),
                ("CALENDAR", Keyword),
                ("avg", Function),
            ],
        );
        assert_coloured(
            DatabaseDriver::Redshift,
            "CREATE TABLE t (id int ENCODE az64, doc SUPER) DISTKEY (id) SORTKEY (id); UNLOAD ('SELECT 1') TO 's3://b' IAM_ROLE DEFAULT; SELECT LISTAGG(a, ',')",
            &[
                ("ENCODE", Keyword),
                ("SUPER", DataType),
                ("DISTKEY", Keyword),
                ("SORTKEY", Keyword),
                ("UNLOAD", Keyword),
                ("'SELECT 1'", String),
                ("IAM_ROLE", Keyword),
                ("LISTAGG", Function),
            ],
        );
    }

    #[test]
    fn the_databases_that_speak_like_mysql_have_words_and_comments_of_their_own() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::TiDb,
            "CREATE TABLE t (id BIGINT AUTO_RANDOM, v VECTOR(3)) # it's\n; \
             SELECT /*+ HASH_JOIN(t) */ VEC_L2_DISTANCE(v, '[1]') FROM t",
            &[
                ("AUTO_RANDOM", Keyword),
                ("VECTOR", DataType),
                ("# it's", Comment),
                ("/*+ HASH_JOIN(t) */", Comment),
                ("VEC_L2_DISTANCE", Function),
                ("'[1]'", String),
            ],
        );
        assert_coloured(
            DatabaseDriver::StarRocks,
            "CREATE TABLE t (id LARGEINT, b BITMAP) DUPLICATE KEY(id) \
             DISTRIBUTED BY HASH(id) BUCKETS 8 PROPERTIES (\"a\" = \"1\") --it's",
            &[
                ("LARGEINT", DataType),
                ("BITMAP", DataType),
                ("DUPLICATE", Keyword),
                ("DISTRIBUTED", Keyword),
                ("BUCKETS", Keyword),
                ("PROPERTIES", Keyword),
                ("\"a\"", String),
                ("--it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::Doris,
            "SELECT /* a /* b */ c */ EXPLODE_SPLIT(a, ','), CAST(b AS VARIANT) FROM `t` \
             LATERAL VIEW EXPLODE(a) x AS y --it's",
            &[
                ("/* a /* b */ c */", Comment),
                ("EXPLODE_SPLIT", Function),
                ("VARIANT", DataType),
                ("`t`", Identifier),
                ("LATERAL", Keyword),
                ("--it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::SingleStore,
            "CREATE TABLE t (id INT, v VECTOR(3, F32), SHARD KEY (id), SORT KEY (id)) # it's\n; \
             SELECT id, a::b, DOT_PRODUCT(v, '[1]') FROM t OPTION (resource_pool = p)",
            &[
                ("SHARD", Keyword),
                ("SORT", Keyword),
                ("VECTOR", DataType),
                ("::", Operator),
                ("DOT_PRODUCT", Function),
                ("OPTION", Keyword),
            ],
        );
    }

    #[test]
    fn languages_that_are_not_sql_are_coloured_by_their_own_rules() {
        use SqlTokenKind::*;
        assert_coloured(
            DatabaseDriver::SurrealDb,
            "SELECT time::now(), $who FROM person:tobie; // it's\nRELATE a->knows->b",
            &[
                ("time::now", Function),
                ("$who", Variable),
                ("person:tobie", Number),
                ("// it's", Comment),
                ("RELATE", Keyword),
            ],
        );
        assert_coloured(
            DatabaseDriver::SurrealDb,
            "DEFINE FIELD type ON t TYPE option<string>; SELECT a.type, count() FROM ⟨my table⟩ WHERE b > 1h30m AND c = d'2026-01-02' /* it's */ TIMEOUT 5s # it's",
            &[
                ("TYPE", Keyword),
                ("string", DataType),
                ("count", Function),
                ("⟨my table⟩", Identifier),
                ("1h30m", Number),
                ("d'2026-01-02'", String),
                ("/* it's */", Comment),
                ("TIMEOUT", Keyword),
                ("5s", Number),
                ("# it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::SurrealDb,
            "RETURN { value: `odd;`, name: 1 }.name.len()",
            &[
                ("value", Identifier),
                ("name", Identifier),
                ("len", Function),
            ],
        );
        assert_coloured(
            DatabaseDriver::Etcd,
            "get \"/a b\" --prefix\nmember list\nput get 5\n# it's",
            &[
                ("# it's", Comment),
                ("get", Keyword),
                ("\"/a b\"", String),
                ("--prefix", Variable),
                ("member", Keyword),
                ("list", Function),
                ("get", Identifier),
                ("5", Number),
            ],
        );
        assert_coloured(
            DatabaseDriver::Valkey,
            "set greeting 'hello there' EX 10",
            &[
                ("set", Keyword),
                ("greeting", Identifier),
                ("'hello there'", String),
                ("EX", Function),
                ("10", Number),
            ],
        );
        assert_coloured(
            DatabaseDriver::Neo4j,
            "MATCH (n:Person)--(m) RETURN n // it's",
            &[
                ("MATCH", Keyword),
                ("Person", Identifier),
                ("RETURN", Keyword),
                ("// it's", Comment),
            ],
        );
        assert_coloured(
            DatabaseDriver::Elasticsearch,
            "GET /orders/_search?size=5\n{\"size\":10}",
            &[("GET", Keyword), ("\"size\"", String), ("10", Number)],
        );
    }

    #[test]
    fn an_open_quote_without_statements_ends_with_its_line() {
        assert_coloured(
            DatabaseDriver::SurrealDb,
            "SELECT 'open FROM a\nSELECT * FROM b",
            &[
                ("'open FROM a", SqlTokenKind::String),
                ("b", SqlTokenKind::Identifier),
            ],
        );
    }

    #[test]
    fn malformed_php_statement_does_not_bleed_into_later_statements() {
        // Middle statement is a pasted PHP-interpolated WHERE clause with
        // unbalanced quotes. The final clean statement must still tokenize
        // correctly, and no token may cross into it. A naive whole-buffer
        // tokenize would swallow everything after the first stray quote into
        // one string, mis-coloring the final SELECT.
        let text = concat!(
            "SELECT 1;\n",
            r"SELECT * FROM t WHERE row_ID =\''.$content_res['row_ID'].'\' AND os=\'android\';';",
            "\n",
            "SELECT id FROM users;",
        );
        let tokens = highlight_tokens(text, DatabaseDriver::MySQL);

        let final_start = text.rfind("SELECT id").expect("final statement present");
        assert!(
            tokens.iter().any(
                |token| token.kind == SqlTokenKind::Keyword && token.range.start == final_start
            ),
            "final SELECT must be a keyword token starting at the final statement"
        );
        assert!(
            find_token(&tokens, text, "users", SqlTokenKind::Identifier).is_some(),
            "final statement's `users` must be an identifier"
        );
        assert!(
            tokens
                .iter()
                .all(|token| !(token.range.start < final_start && token.range.end > final_start)),
            "no token may straddle the final statement boundary (no bleed)"
        );
    }

    #[test]
    fn unterminated_quote_does_not_bleed_into_the_next_statement() {
        // Genuine fail-then-pass: statement 1 has an unclosed single quote, so
        // a naive whole-buffer tokenize paints everything from that quote to
        // EOF as one string and swallows the final statement. Per-statement
        // tokenization plus statement_spans' unterminated-quote recovery keeps
        // the final statement's tokens correct and bounded.
        let text = "SELECT 'unclosed FROM t;\nSELECT id FROM users;";
        let tokens = highlight_tokens(text, DatabaseDriver::MySQL);

        let final_start = text.rfind("SELECT id").expect("final statement present");
        assert!(
            tokens.iter().any(
                |token| token.kind == SqlTokenKind::Keyword && token.range.start == final_start
            ),
            "final SELECT must be a keyword token, not swallowed by the unclosed quote"
        );
        assert!(
            find_token(&tokens, text, "users", SqlTokenKind::Identifier).is_some(),
            "final statement's `users` must be an identifier"
        );
        assert!(
            tokens
                .iter()
                .all(|token| !(token.range.start < final_start && token.range.end > final_start)),
            "no token may straddle into the final statement"
        );
    }
}
