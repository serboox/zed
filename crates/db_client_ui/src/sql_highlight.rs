use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use collections::HashMap;
use db_client::DatabaseDriver;
use editor::{Editor, EditorEvent, HighlightKey};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, HighlightStyle, Task, WeakEntity};
use multi_buffer::{Anchor, MultiBufferOffset, MultiBufferSnapshot, ToOffset as _};
use theme::ActiveTheme as _;

use crate::console_statements::statement_spans;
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

/// Tokenizes SQL for syntax coloring, one statement at a time.
///
/// Each statement is tokenized over its own byte slice, so a malformed
/// statement (for example a pasted PHP-interpolated string with unbalanced
/// quotes) can only mis-color itself: no token range can extend past its
/// statement, and a later well-formed statement is always colored correctly.
/// This is the resilience the console needs, because tree-sitter would instead
/// paint the whole rest of the buffer as one string once a quote goes unclosed.
pub(crate) fn highlight_tokens(text: &str, driver: DatabaseDriver) -> Vec<SqlHighlightToken> {
    let Some(dialect) = dialect_for_driver(driver) else {
        return Vec::new();
    };
    let mut tokens = Vec::new();
    for span in statement_spans(text, Some(dialect.as_ref())) {
        tokenize_statement(&text[span.clone()], span.start, &mut tokens);
    }
    tokens
}

fn tokenize_statement(statement: &str, base: usize, out: &mut Vec<SqlHighlightToken>) {
    let bytes = statement.as_bytes();
    let len = bytes.len();
    let mut index = 0usize;

    while index < len {
        let byte = bytes[index];

        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }

        if byte == b'#' {
            let start = index;
            while index < len && bytes[index] != b'\n' {
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::Comment);
            continue;
        }

        if byte == b'-'
            && bytes.get(index + 1) == Some(&b'-')
            && bytes.get(index + 2).is_none_or(|&b| b <= b' ')
        {
            let start = index;
            while index < len && bytes[index] != b'\n' {
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::Comment);
            continue;
        }

        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            let start = index;
            index += 2;
            while index < len && !(bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/')) {
                index += 1;
            }
            index = (index + 2).min(len);
            push(out, base, start, index, SqlTokenKind::Comment);
            continue;
        }

        if byte == b'\'' || byte == b'"' {
            let quote = byte;
            let start = index;
            index += 1;
            while index < len {
                let current = bytes[index];
                if current == b'\\' && index + 1 < len {
                    index += 2;
                    continue;
                }
                if current == quote {
                    if bytes.get(index + 1) == Some(&quote) {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::String);
            continue;
        }

        if byte == b'`' {
            let start = index;
            index += 1;
            while index < len {
                if bytes[index] == b'`' {
                    if bytes.get(index + 1) == Some(&b'`') {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::Identifier);
            continue;
        }

        if byte == b'@' || byte == b':' || byte == b'$' {
            let start = index;
            index += 1;
            while index < len && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::Variable);
            continue;
        }

        if byte == b'?' {
            push(out, base, index, index + 1, SqlTokenKind::Variable);
            index += 1;
            continue;
        }

        if byte.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < len && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'.') {
                index += 1;
            }
            push(out, base, start, index, SqlTokenKind::Number);
            continue;
        }

        if byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80 {
            let start = index;
            index += 1;
            while index < len
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] >= 0x80)
            {
                index += 1;
            }
            let word = &statement[start..index];
            let kind = classify_word(word, bytes, index, len);
            push(out, base, start, index, kind);
            continue;
        }

        push(out, base, index, index + 1, SqlTokenKind::Operator);
        index += 1;
    }
}

fn classify_word(word: &str, bytes: &[u8], after: usize, len: usize) -> SqlTokenKind {
    let upper = word.to_ascii_uppercase();
    if is_data_type(&upper) {
        return SqlTokenKind::DataType;
    }
    if is_keyword(&upper) {
        return SqlTokenKind::Keyword;
    }
    let mut probe = after;
    while probe < len && bytes[probe].is_ascii_whitespace() {
        probe += 1;
    }
    if bytes.get(probe) == Some(&b'(') {
        return SqlTokenKind::Function;
    }
    SqlTokenKind::Identifier
}

fn is_keyword(upper: &str) -> bool {
    static KEYWORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    KEYWORDS
        .get_or_init(|| {
            // A curated set of reserved words worth coloring as keywords.
            // sqlparser's ALL_KEYWORDS is deliberately not used: it also lists
            // common column names (ID, NAME, VALUE, ...) and aggregate
            // functions (COUNT, SUM, ...), which should stay identifiers or be
            // classified as functions by the `(` lookahead instead.
            [
                "SELECT",
                "FROM",
                "WHERE",
                "GROUP",
                "BY",
                "HAVING",
                "ORDER",
                "LIMIT",
                "OFFSET",
                "FETCH",
                "DISTINCT",
                "ALL",
                "AS",
                "WITH",
                "RECURSIVE",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "MINUS",
                "RETURNING",
                "QUALIFY",
                "WINDOW",
                "JOIN",
                "INNER",
                "LEFT",
                "RIGHT",
                "FULL",
                "OUTER",
                "CROSS",
                "NATURAL",
                "ON",
                "USING",
                "LATERAL",
                "AND",
                "OR",
                "NOT",
                "IN",
                "IS",
                "LIKE",
                "ILIKE",
                "RLIKE",
                "REGEXP",
                "BETWEEN",
                "EXISTS",
                "ANY",
                "SOME",
                "NULL",
                "TRUE",
                "FALSE",
                "UNKNOWN",
                "CASE",
                "WHEN",
                "THEN",
                "ELSE",
                "END",
                "IF",
                "ASC",
                "DESC",
                "NULLS",
                "INSERT",
                "INTO",
                "VALUES",
                "UPDATE",
                "SET",
                "DELETE",
                "TRUNCATE",
                "MERGE",
                "REPLACE",
                "UPSERT",
                "CREATE",
                "ALTER",
                "DROP",
                "RENAME",
                "TABLE",
                "VIEW",
                "INDEX",
                "DATABASE",
                "SCHEMA",
                "TRIGGER",
                "PROCEDURE",
                "FUNCTION",
                "SEQUENCE",
                "TEMPORARY",
                "COLUMN",
                "ADD",
                "MODIFY",
                "CHANGE",
                "CONSTRAINT",
                "PRIMARY",
                "FOREIGN",
                "KEY",
                "UNIQUE",
                "REFERENCES",
                "DEFAULT",
                "CHECK",
                "AUTO_INCREMENT",
                "IDENTITY",
                "GENERATED",
                "CASCADE",
                "RESTRICT",
                "ENGINE",
                "CHARSET",
                "COLLATE",
                "UNSIGNED",
                "ZEROFILL",
                "AFTER",
                "BEGIN",
                "START",
                "COMMIT",
                "ROLLBACK",
                "TRANSACTION",
                "SAVEPOINT",
                "LOCK",
                "UNLOCK",
                "GRANT",
                "REVOKE",
                "TO",
                "PRIVILEGES",
                "EXPLAIN",
                "ANALYZE",
                "DESCRIBE",
                "SHOW",
                "USE",
                "OVER",
                "PARTITION",
                "ROWS",
                "RANGE",
                "UNBOUNDED",
                "PRECEDING",
                "FOLLOWING",
            ]
            .into_iter()
            .collect()
        })
        .contains(upper)
}

fn is_data_type(upper: &str) -> bool {
    matches!(
        upper,
        "INT"
            | "INTEGER"
            | "TINYINT"
            | "SMALLINT"
            | "MEDIUMINT"
            | "BIGINT"
            | "DECIMAL"
            | "NUMERIC"
            | "FLOAT"
            | "DOUBLE"
            | "REAL"
            | "BIT"
            | "BOOL"
            | "BOOLEAN"
            | "CHAR"
            | "VARCHAR"
            | "BINARY"
            | "VARBINARY"
            | "TEXT"
            | "TINYTEXT"
            | "MEDIUMTEXT"
            | "LONGTEXT"
            | "BLOB"
            | "TINYBLOB"
            | "MEDIUMBLOB"
            | "LONGBLOB"
            | "ENUM"
            | "DATE"
            | "DATETIME"
            | "TIMESTAMP"
            | "TIME"
            | "YEAR"
            | "JSON"
            | "JSONB"
            | "UUID"
            | "SERIAL"
            | "BYTEA"
            | "MONEY"
    )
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
    fn returns_empty_for_non_sql_driver() {
        assert!(highlight_tokens("GET foo", DatabaseDriver::Redis).is_empty());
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
