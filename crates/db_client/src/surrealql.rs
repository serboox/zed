use std::ops::Range;

use serde_json::Value;

use crate::connection::DatabaseDriver;
use crate::read_only::NotARead;
use crate::whole_table::{Operation, WholeTableChange};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// A keyword, a type or a plain name: the language reserves almost no words, so
    /// the place decides which.
    Word,
    /// A name in backticks or in `⟨⟩`.
    QuotedName,
    /// A path with `::` in it: `string::len`, `math::pi`, `fn::total`.
    Path,
    /// `person:tobie`. Before an array or an object it stops after the colon.
    RecordId,
    Parameter,
    /// A string, with the letter in front that makes it a date or a record id.
    Text,
    Number,
    Duration,
    Regex,
    Comment,
    Symbol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    /// Whether the string, the name or the comment has its closing mark.
    pub is_closed: bool,
}

impl Token {
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.range()).unwrap_or_default()
    }

    fn is_word(&self, source: &str, word: &str) -> bool {
        self.kind == TokenKind::Word && self.text(source).eq_ignore_ascii_case(word)
    }

    fn is_any_word(&self, source: &str, words: &[&str]) -> bool {
        words.iter().any(|word| self.is_word(source, word))
    }

    fn is_symbol(&self, source: &str, symbol: &str) -> bool {
        self.kind == TokenKind::Symbol && self.text(source) == symbol
    }
}

const OPENING_ANGLE: &str = "⟨";
const CLOSING_ANGLE: &str = "⟩";
const STRING_PREFIXES: &[&str] = &["r", "d", "u", "b", "f", "s", "pd", "pt", "ts", "ivl"];
const DURATION_UNITS: &[&str] = &["ns", "us", "µs", "μs", "ms", "s", "m", "h", "d", "w", "y"];
/// After these a `/` begins a regular expression and does not divide.
const WORDS_BEFORE_A_VALUE: &[&str] = &["RETURN", "VALUE", "THEN", "ELSE", "IN", "CONTAINS"];

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

struct Lexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    index: usize,
    tokens: Vec<Token>,
    open: Vec<u8>,
}

/// The tokens of `text`, comments among them. A string or a name that is never
/// closed ends with its line, so that it spoils no more than that.
pub fn tokens(text: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        text,
        bytes: text.as_bytes(),
        index: 0,
        tokens: Vec::new(),
        open: Vec::new(),
    };
    while lexer.index < lexer.bytes.len() {
        lexer.next();
    }
    lexer.tokens
}

impl<'a> Lexer<'a> {
    fn at(&self, index: usize) -> Option<u8> {
        self.bytes.get(index).copied()
    }

    fn rest(&self, index: usize) -> &'a str {
        self.text.get(index..).unwrap_or_default()
    }

    fn push(&mut self, kind: TokenKind, end: usize, is_closed: bool) {
        self.tokens.push(Token {
            kind,
            start: self.index,
            end,
            is_closed,
        });
        self.index = end;
    }

    fn previous(&self) -> Option<&Token> {
        self.tokens
            .iter()
            .rev()
            .find(|token| token.kind != TokenKind::Comment)
    }

    fn end_of_line(&self, index: usize) -> usize {
        self.rest(index)
            .find('\n')
            .map_or(self.text.len(), |length| index + length)
    }

    /// Where the text that opened before `index` ends, and whether it is closed.
    fn end_of_quoted(&self, index: usize, closing: &str) -> (usize, bool) {
        let mut escaped = false;
        for (offset, character) in self.rest(index).char_indices() {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if closing.starts_with(character) {
                return (index + offset + character.len_utf8(), true);
            }
        }
        (self.end_of_line(index), false)
    }

    fn end_of_name(&self, index: usize) -> usize {
        let rest = self.rest(index);
        rest.char_indices()
            .find(|(_, character)| {
                let is_in_a_name = character.is_ascii_alphanumeric()
                    || *character == '_'
                    || (!character.is_ascii()
                        && !character.is_whitespace()
                        && !matches!(character, '⟨' | '⟩'));
                !is_in_a_name
            })
            .map_or(self.text.len(), |(length, _)| index + length)
    }

    fn next(&mut self) {
        let start = self.index;
        let rest = self.rest(start);
        let Some(character) = rest.chars().next() else {
            self.index = self.bytes.len();
            return;
        };
        if character.is_whitespace() {
            self.index += character.len_utf8();
            return;
        }
        if character == '#' || rest.starts_with("--") || rest.starts_with("//") {
            self.push(TokenKind::Comment, self.end_of_line(start), true);
            return;
        }
        if rest.starts_with("/*") {
            match self.rest(start + 2).find("*/") {
                Some(length) => self.push(TokenKind::Comment, start + length + 4, true),
                None => self.push(TokenKind::Comment, self.text.len(), false),
            }
            return;
        }
        match character {
            '\'' | '"' => {
                let (end, is_closed) = self.end_of_quoted(start + 1, &rest[..1]);
                self.push(TokenKind::Text, end, is_closed);
            }
            '`' => {
                let (end, is_closed) = self.end_of_quoted(start + 1, "`");
                self.finish_name(TokenKind::QuotedName, end, is_closed);
            }
            '⟨' => {
                let (end, is_closed) =
                    self.end_of_quoted(start + OPENING_ANGLE.len(), CLOSING_ANGLE);
                self.finish_name(TokenKind::QuotedName, end, is_closed);
            }
            '$' => {
                let (end, is_closed) = match self.rest(start + 1).chars().next() {
                    Some('`') => self.end_of_quoted(start + 2, "`"),
                    Some('⟨') => {
                        self.end_of_quoted(start + 1 + OPENING_ANGLE.len(), CLOSING_ANGLE)
                    }
                    _ => (self.end_of_name(start + 1), true),
                };
                self.push(TokenKind::Parameter, end, is_closed);
            }
            '/' if self.is_a_value_expected() => match self.end_of_regex(start + 1) {
                Some(end) => self.push(TokenKind::Regex, end, true),
                None => self.push(TokenKind::Symbol, start + 1, true),
            },
            character if character.is_ascii_digit() => self.number(),
            character
                if character.is_ascii_alphabetic()
                    || character == '_'
                    || (!character.is_ascii() && character != '⟩') =>
            {
                self.word();
            }
            character => {
                match character {
                    '(' | '[' | '{' => self.open.push(character as u8),
                    ')' | ']' | '}' => {
                        self.open.pop();
                    }
                    _ => {}
                }
                self.push(TokenKind::Symbol, start + character.len_utf8(), true);
            }
        }
    }

    fn is_a_value_expected(&self) -> bool {
        self.previous().is_none_or(|previous| match previous.kind {
            TokenKind::Symbol => !matches!(previous.text(self.text), ")" | "]" | "}"),
            TokenKind::Word => previous.is_any_word(self.text, WORDS_BEFORE_A_VALUE),
            _ => false,
        })
    }

    fn end_of_regex(&self, index: usize) -> Option<usize> {
        let line = self.text.get(index..self.end_of_line(index))?;
        let mut escaped = false;
        for (offset, character) in line.char_indices() {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '/' => return Some(index + offset + 1),
                _ => {}
            }
        }
        None
    }

    fn number(&mut self) {
        let digits = |mut index: usize| {
            while self
                .at(index)
                .is_some_and(|byte| byte.is_ascii_digit() || byte == b'_')
            {
                index += 1;
            }
            index
        };
        let mut end = digits(self.index);
        // Two dots are a range: `1..10`.
        if self.at(end) == Some(b'.') && self.at(end + 1).is_some_and(|next| next.is_ascii_digit())
        {
            end = digits(end + 1);
        }
        let mut suffix_end = self.end_of_name(end);
        let has_a_signed_exponent = self
            .text
            .get(end..suffix_end)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("e"))
            && matches!(self.at(suffix_end), Some(b'+' | b'-'))
            && self
                .at(suffix_end + 1)
                .is_some_and(|next| next.is_ascii_digit());
        if has_a_signed_exponent {
            suffix_end = self.end_of_name(suffix_end + 1);
        }
        let kind = if is_a_duration(self.text.get(self.index..suffix_end).unwrap_or_default()) {
            TokenKind::Duration
        } else {
            TokenKind::Number
        };
        self.push(kind, suffix_end, true);
    }

    fn word(&mut self) {
        let start = self.index;
        let mut end = self.end_of_name(start);
        let word = self.text.get(start..end).unwrap_or_default();
        if matches!(self.at(end), Some(b'\'' | b'"')) && STRING_PREFIXES.contains(&word) {
            let quote = self.text.get(end..end + 1).unwrap_or_default();
            let (end, is_closed) = self.end_of_quoted(end + 1, quote);
            self.push(TokenKind::Text, end, is_closed);
            return;
        }
        let mut is_a_path = false;
        while self.rest(end).starts_with("::") && self.at(end + 2).is_some_and(is_name_byte) {
            end = self.end_of_name(end + 2);
            is_a_path = true;
        }
        if is_a_path {
            self.push(TokenKind::Path, end, true);
        } else {
            self.finish_name(TokenKind::Word, end, true);
        }
    }

    /// Ends a name, or goes on into the record id that it begins.
    fn finish_name(&mut self, kind: TokenKind, end: usize, is_closed: bool) {
        match self.end_of_record_id(end).filter(|_| is_closed) {
            Some((end, is_closed)) => self.push(TokenKind::RecordId, end, is_closed),
            None => self.push(kind, end, is_closed),
        }
    }

    fn end_of_record_id(&self, after_table: usize) -> Option<(usize, bool)> {
        if self.at(after_table) != Some(b':') || self.is_at_a_key_of_an_object() {
            return None;
        }
        let start = after_table + 1;
        let first = self.rest(start).chars().next()?;
        match first {
            '`' => Some(self.end_of_quoted(start + 1, "`")),
            '⟨' => Some(self.end_of_quoted(start + OPENING_ANGLE.len(), CLOSING_ANGLE)),
            '[' | '{' => Some((start, true)),
            '.' if self.at(start + 1) == Some(b'.') => Some((start, true)),
            '-' if self.at(start + 1).is_some_and(|next| next.is_ascii_digit()) => {
                Some((self.end_of_name(start + 1), true))
            }
            _ if is_name_byte(self.at(start)?) => {
                let end = self.end_of_name(start);
                let key = self.text.get(start..end).unwrap_or_default();
                if matches!(self.at(end), Some(b'\'' | b'"')) && key == "u" {
                    let quote = self.text.get(end..end + 1).unwrap_or_default();
                    return Some(self.end_of_quoted(end + 1, quote));
                }
                let is_generated =
                    matches!(key, "rand" | "ulid" | "uuid") && self.rest(end).starts_with("()");
                Some((if is_generated { end + 2 } else { end }, true))
            }
            _ => None,
        }
    }

    /// `{ name:value }` is an object, as the server's own parser reads it too.
    fn is_at_a_key_of_an_object(&self) -> bool {
        self.open.last() == Some(&b'{')
            && self.previous().is_some_and(|previous| {
                previous.is_symbol(self.text, "{") || previous.is_symbol(self.text, ",")
            })
    }
}

fn is_a_duration(text: &str) -> bool {
    let mut rest = text;
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let after_digits = rest.trim_start_matches(|character: char| character.is_ascii_digit());
        if after_digits.len() == rest.len() {
            return false;
        }
        let unit_length = after_digits
            .find(|character: char| character.is_ascii_digit())
            .unwrap_or(after_digits.len());
        let (unit, after_unit) = after_digits.split_at(unit_length);
        if !DURATION_UNITS.contains(&unit) {
            return false;
        }
        rest = after_unit;
    }
    true
}

/// The tokens of `text` that mean something, one statement at a time. A `;` inside
/// brackets belongs to a block and ends no statement.
fn statements(text: &str) -> Vec<Vec<Token>> {
    let mut statements = Vec::new();
    let mut statement = Vec::new();
    let mut depth = 0usize;
    for token in tokens(text) {
        if token.kind == TokenKind::Comment {
            continue;
        }
        depth = depth_after(depth, &token, text);
        if depth == 0 && token.is_symbol(text, ";") {
            statements.push(std::mem::take(&mut statement));
        } else {
            statement.push(token);
        }
    }
    statements.push(statement);
    statements.retain(|statement| !statement.is_empty());
    statements
}

fn depth_after(depth: usize, token: &Token, text: &str) -> usize {
    if token.kind != TokenKind::Symbol {
        return depth;
    }
    match token.text(text) {
        "(" | "[" | "{" => depth + 1,
        ")" | "]" | "}" => depth.saturating_sub(1),
        _ => depth,
    }
}

/// Every statement of `text` with the word it begins with, in upper case. The word is
/// empty where a statement begins with something else.
pub(crate) fn statement_texts(text: &str) -> Vec<(String, &str)> {
    statements(text)
        .iter()
        .filter_map(|statement| {
            let whole = statement.first()?.start..statement.last()?.end;
            Some((first_word(statement, text), text.get(whole)?))
        })
        .collect()
}

fn first_word(statement: &[Token], text: &str) -> String {
    statement
        .first()
        .filter(|token| token.kind == TokenKind::Word)
        .map(|token| token.text(text).to_ascii_uppercase())
        .unwrap_or_default()
}

/// Where the `;` stand that end what a console sends as one request.
///
/// Every request is a session of its own. So a transaction is one request, from its
/// `BEGIN` to its `COMMIT`, and so are a `LET` and the statement that comes after it,
/// which would not know the parameter otherwise.
///
/// After a quote that is never closed nothing ends any more, unless `recovers` says
/// that the text is only shown.
pub fn separators(text: &str, recovers: bool) -> Vec<usize> {
    let mut separators = Vec::new();
    let mut held_back = Vec::new();
    let mut first = String::new();
    let mut is_at_the_start = true;
    let mut is_in_a_transaction = false;
    let mut depth = 0usize;
    for token in tokens(text) {
        if !token.is_closed && !recovers {
            return separators;
        }
        if token.kind == TokenKind::Comment {
            continue;
        }
        depth = depth_after(depth, &token, text);
        if depth > 0 || !token.is_symbol(text, ";") {
            if std::mem::take(&mut is_at_the_start) && token.kind == TokenKind::Word {
                first = token.text(text).to_ascii_uppercase();
            }
            continue;
        }
        is_at_the_start = true;
        let word = std::mem::take(&mut first);
        match word.as_str() {
            "BEGIN" => is_in_a_transaction = true,
            "COMMIT" | "CANCEL" => is_in_a_transaction = false,
            _ => {}
        }
        if is_in_a_transaction || word == "LET" {
            held_back.push(token.start);
        } else {
            held_back.clear();
            separators.push(token.start);
        }
    }
    let ends_inside = is_in_a_transaction && !matches!(first.as_str(), "COMMIT" | "CANCEL");
    if ends_inside {
        // Nothing closes the transaction, so there is nothing to keep together.
        separators.append(&mut held_back);
    } else if is_at_the_start {
        separators.extend(held_back.pop());
    }
    separators
}

/// Statements that only read. `EXPLAIN` and `LET` are looked into like the rest.
const READS: &[&str] = &["SELECT", "RETURN", "INFO", "SHOW", "LET", "EXPLAIN", "IF"];

/// Words that begin or make a write, or that act on the server or the session.
const REFUSED_WORDS: &[&str] = &[
    "ACCESS", "ALTER", "BEGIN", "CANCEL", "COMMIT", "CREATE", "DEFINE", "DELETE", "INSERT", "KILL",
    "LIVE", "OPTION", "REBUILD", "RELATE", "REMOVE", "SLEEP", "UPDATE", "UPSERT", "USE",
];

/// The families of functions that compute or read. What is not here is refused:
/// `http::` and `api::` act outside the query, `sequence::` moves a counter,
/// `file::` writes, `eval::` runs any text, and what `fn::` and an extension do is
/// written elsewhere.
const READING_FUNCTIONS: &[&str] = &[
    "array", "bytes", "count", "crypto", "duration", "encoding", "enum", "geo", "interval", "math",
    "meta", "not", "object", "parse", "rand", "record", "schema", "search", "session", "set",
    "string", "time", "type", "value", "vector",
];

/// Methods of a file that write, where the file comes out of a field.
const WRITING_METHODS: &[&str] = &[
    "put",
    "put_if_not_exists",
    "delete",
    "copy",
    "copy_if_not_exists",
    "rename",
    "rename_if_not_exists",
];

fn refusal(message: String) -> anyhow::Error {
    NotARead(message).into()
}

/// Refuses `text` unless every statement in it provably only reads. The server has
/// no such mode before version 4, so what is not known here is refused.
pub fn check_reads_only(text: &str) -> anyhow::Result<()> {
    let tokens = tokens(text);
    if tokens.iter().any(|token| !token.is_closed) {
        return Err(refusal("a quote or a comment is left open".to_string()));
    }
    let statements = statements(text);
    if statements.is_empty() {
        return Err(refusal("there is no statement to run".to_string()));
    }
    for statement in &statements {
        check_statement(statement, text)?;
    }
    Ok(())
}

fn check_statement(statement: &[Token], text: &str) -> anyhow::Result<()> {
    let first = first_word(statement, text);
    if !READS.contains(&first.as_str()) {
        let shown = statement
            .first()
            .map(|token| token.text(text))
            .unwrap_or_default();
        return Err(refusal(format!(
            "only reads can be run here, and `{shown}` does not start one (allowed: {})",
            READS.join(", ")
        )));
    }
    for (index, token) in statement.iter().enumerate() {
        let shown = token.text(text);
        let is_called = statement
            .get(index + 1)
            .is_some_and(|next| next.is_symbol(text, "("));
        let is_a_method = index
            .checked_sub(1)
            .and_then(|before| statement.get(before))
            .is_some_and(|previous| previous.is_symbol(text, "."));
        let is_refused = match token.kind {
            TokenKind::Word if is_called && is_a_method => WRITING_METHODS
                .iter()
                .any(|method| shown.eq_ignore_ascii_case(method)),
            // `function() { ... }` is a script, which can run any query.
            TokenKind::Word if is_called && shown.eq_ignore_ascii_case("function") => true,
            TokenKind::Word => token.is_any_word(text, REFUSED_WORDS),
            TokenKind::QuotedName => is_called,
            TokenKind::Path => {
                let family = shown.split("::").next().unwrap_or_default();
                !READING_FUNCTIONS
                    .iter()
                    .any(|known| family.eq_ignore_ascii_case(known))
                    || shown.eq_ignore_ascii_case("type::file")
            }
            TokenKind::Text => shown.starts_with("f'") || shown.starts_with("f\""),
            _ => false,
        };
        if is_refused {
            return Err(refusal(format!(
                "`{shown}` can change data or act on the server, so it is refused in a read-only query"
            )));
        }
    }
    Ok(())
}

/// The statements of `text` that change a whole table or remove one, those inside a
/// block or a transaction among them.
pub(crate) fn whole_table_changes(text: &str) -> Vec<WholeTableChange> {
    let mut changes = Vec::new();
    for statement in statements(text) {
        // What a definition holds is stored, not run.
        if matches!(first_word(&statement, text).as_str(), "DEFINE" | "ALTER") {
            continue;
        }
        for start in 0..statement.len() {
            if !begins_a_statement(&statement, start, text) {
                continue;
            }
            let piece = one_piece(statement.get(start..).unwrap_or_default(), text);
            let (Some(first), Some(last)) = (piece.first(), piece.last()) else {
                continue;
            };
            if let Some((operation, headline, target)) = change_in(piece, text) {
                changes.push(WholeTableChange {
                    operation,
                    headline: headline.to_string(),
                    target: Some(target),
                    statement: text
                        .get(first.start..last.end)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
        }
    }
    changes
}

fn begins_a_statement(statement: &[Token], index: usize, text: &str) -> bool {
    let Some(previous) = index
        .checked_sub(1)
        .and_then(|before| statement.get(before))
    else {
        return true;
    };
    ["{", "(", ";", "="]
        .iter()
        .any(|symbol| previous.is_symbol(text, symbol))
        || previous.is_any_word(text, &["THEN", "ELSE", "RETURN", "ANALYZE"])
}

/// The tokens up to the end of the statement, or of the block it is in.
fn one_piece<'a>(tokens: &'a [Token], text: &str) -> &'a [Token] {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        let closes = [")", "]", "}"]
            .iter()
            .any(|symbol| token.is_symbol(text, symbol));
        if depth == 0 && (closes || token.is_symbol(text, ";")) {
            return tokens.get(..index).unwrap_or_default();
        }
        depth = depth_after(depth, token, text);
    }
    tokens
}

fn change_in(tokens: &[Token], text: &str) -> Option<(Operation, &'static str, String)> {
    let mut rest = tokens.iter().peekable();
    let first = rest.next()?;
    if first.is_word(text, "REMOVE") {
        let what = rest.next()?;
        let (operation, headline) = if what.is_word(text, "TABLE") {
            (Operation::DropTable, "REMOVE TABLE")
        } else if what.is_any_word(text, &["DATABASE", "DB"]) {
            (Operation::DropDatabase, "REMOVE DATABASE")
        } else if what.is_any_word(text, &["NAMESPACE", "NS"]) {
            (Operation::DropSchema, "REMOVE NAMESPACE")
        } else {
            return None;
        };
        let target =
            rest.find(|token| !token.is_any_word(text, &["AND", "EXPUNGE", "IF", "EXISTS"]))?;
        return Some((operation, headline, target.text(text).to_string()));
    }
    let (operation, headline) = if first.is_word(text, "DELETE") {
        (Operation::Delete, "DELETE without WHERE")
    } else if first.is_word(text, "UPDATE") {
        (Operation::Update, "UPDATE without WHERE")
    } else {
        return None;
    };
    while rest
        .next_if(|token| token.is_any_word(text, &["FROM", "ONLY"]))
        .is_some()
    {}
    let target = rest.next()?;
    let is_a_table = match target.kind {
        TokenKind::Word | TokenKind::QuotedName => true,
        // `person:..` is every record of the table.
        TokenKind::RecordId => {
            target.text(text).ends_with(':')
                && rest.next_if(|token| token.is_symbol(text, ".")).is_some()
                && rest.next_if(|token| token.is_symbol(text, ".")).is_some()
                && rest.peek().is_none_or(|next| next.kind == TokenKind::Word)
        }
        _ => false,
    };
    if !is_a_table {
        return None;
    }
    let mut depth = 0usize;
    let mut condition = None;
    for (index, token) in tokens.iter().enumerate() {
        if depth == 0 && token.is_word(text, "WHERE") {
            condition = tokens.get(index + 1..);
            break;
        }
        depth = depth_after(depth, token, text);
    }
    let narrows = condition.is_some_and(|condition| {
        !(condition
            .first()
            .is_some_and(|token| token.is_word(text, "true"))
            && condition.get(1).is_none_or(|token| {
                token.is_any_word(text, &["RETURN", "TIMEOUT", "PARALLEL", "EXPLAIN"])
            }))
    });
    (!narrows).then(|| (operation, headline, target.text(text).to_string()))
}

/// Whether the one statement in `query` has a clause that begins with `word`, and not
/// only a query inside it.
pub(crate) fn has_clause(query: &str, word: &str) -> bool {
    let statements = statements(query);
    let [statement] = statements.as_slice() else {
        return false;
    };
    let mut depth = 0usize;
    let mut follows_a_dot = false;
    for token in statement {
        if depth == 0 && !follows_a_dot && token.is_word(query, word) {
            return true;
        }
        follows_a_dot = token.is_symbol(query, ".");
        depth = depth_after(depth, token, query);
    }
    false
}

/// Puts a page at the end of a `SELECT`. `None` for one with a page of its own, and
/// for the clauses that a page cannot follow.
pub(crate) fn page(query: &str, limit: usize, offset: usize) -> Option<String> {
    let all = tokens(query);
    if all.iter().any(|token| !token.is_closed) {
        return None;
    }
    let statements = statements(query);
    let [statement] = statements.as_slice() else {
        return None;
    };
    if first_word(statement, query) != "SELECT" || !has_clause(query, "FROM") {
        return None;
    }
    let mut depth = 0usize;
    for (index, token) in statement.iter().enumerate() {
        let is_a_field = index
            .checked_sub(1)
            .and_then(|before| statement.get(before))
            .is_some_and(|previous| previous.is_symbol(query, "."));
        let ends_the_query = token.is_any_word(
            query,
            &[
                "LIMIT",
                "START",
                "FETCH",
                "TIMEOUT",
                "PARALLEL",
                "TEMPFILES",
                "EXPLAIN",
                "VERSION",
                "ONLY",
            ],
        );
        let is_a_lock = token.is_word(query, "FOR");
        if depth == 0 && !is_a_field && (ends_the_query || is_a_lock) {
            return None;
        }
        depth = depth_after(depth, token, query);
    }
    let end = statement.last()?.end;
    let query = query.get(..end)?;
    Some(format!("{query}\nLIMIT {limit} START {offset}"))
}

/// Rewrites a leading `EXPLAIN` into the clause that version 2 has instead.
pub(crate) fn explain_as_a_clause(sql: &str) -> Option<String> {
    let statements = statements(sql);
    let [statement] = statements.as_slice() else {
        return None;
    };
    let mut rest = statement.iter().peekable();
    rest.next_if(|token| token.is_word(sql, "EXPLAIN"))?;
    let runs_the_query = rest
        .next_if(|token| token.is_word(sql, "ANALYZE"))
        .is_some();
    let query = sql.get(rest.peek()?.start..statement.last()?.end)?;
    let clause = if runs_the_query {
        "EXPLAIN FULL"
    } else {
        "EXPLAIN"
    };
    Some(format!("{query} {clause}"))
}

/// What a `DEFINE` statement says, as far as the tree shows it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Definition {
    pub(crate) kind: String,
    pub(crate) default: Option<String>,
    pub(crate) assertion: Option<String>,
    pub(crate) value: Option<String>,
    pub(crate) condition: Option<String>,
    pub(crate) fields: Vec<String>,
    pub(crate) index_type: String,
    pub(crate) is_unique: bool,
    pub(crate) is_readonly: bool,
    pub(crate) is_schemafull: bool,
    pub(crate) is_a_view: bool,
}

const CLAUSES: &[&str] = &[
    "TYPE",
    "DEFAULT",
    "ASSERT",
    "VALUE",
    "COMPUTED",
    "READONLY",
    "REFERENCE",
    "PERMISSIONS",
    "COMMENT",
    "FIELDS",
    "COLUMNS",
    "UNIQUE",
    "SEARCH",
    "FULLTEXT",
    "HNSW",
    "MTREE",
    "DISKANN",
    "COUNT",
    "CONCURRENTLY",
    "WHEN",
    "THEN",
    "SCHEMAFULL",
    "SCHEMALESS",
    "AS",
    "CHANGEFEED",
    "DROP",
    "FLEXIBLE",
];

impl Definition {
    /// Reads the clauses of a definition as the server prints them.
    pub(crate) fn read(text: &str) -> Self {
        let tokens: Vec<Token> = tokens(text)
            .into_iter()
            .filter(|token| token.kind != TokenKind::Comment)
            .collect();
        // The kind of the thing defined, its name, `ON` and the table come first.
        let mut starts = Vec::new();
        let mut depth = 0usize;
        for (index, token) in tokens.iter().enumerate() {
            let is_a_name = index < 3
                || tokens.get(index - 1).is_some_and(|previous| {
                    previous.is_any_word(text, &["ON", "TABLE"])
                        || previous.is_symbol(text, ".")
                        || previous.is_symbol(text, ",")
                });
            if depth == 0 && !is_a_name && token.is_any_word(text, CLAUSES) {
                starts.push(index);
            }
            depth = depth_after(depth, token, text);
        }
        let mut definition = Definition::default();
        for (position, start) in starts.iter().enumerate() {
            let end = starts.get(position + 1).copied().unwrap_or(tokens.len());
            let Some(clause) = tokens.get(*start) else {
                continue;
            };
            let body = match (tokens.get(start + 1), tokens.get(end.saturating_sub(1))) {
                (Some(first), Some(last)) if start + 1 < end => text
                    .get(first.start..last.end)
                    .unwrap_or_default()
                    .to_string(),
                _ => String::new(),
            };
            match clause.text(text).to_ascii_uppercase().as_str() {
                "TYPE" => definition.kind = body,
                "DEFAULT" => {
                    definition.default = Some(
                        body.strip_prefix("ALWAYS ")
                            .map(str::to_string)
                            .unwrap_or(body),
                    );
                }
                "ASSERT" => definition.assertion = Some(body),
                "VALUE" | "COMPUTED" => definition.value = Some(body),
                "WHEN" => definition.condition = Some(body),
                "READONLY" => definition.is_readonly = true,
                "SCHEMAFULL" => definition.is_schemafull = true,
                "AS" => definition.is_a_view = true,
                "FIELDS" | "COLUMNS" => {
                    definition.fields = body
                        .split(',')
                        .map(|field| unquoted(field.trim()))
                        .filter(|field| !field.is_empty())
                        .collect();
                }
                "UNIQUE" => {
                    definition.is_unique = true;
                    definition.index_type = "UNIQUE".to_string();
                }
                index @ ("SEARCH" | "FULLTEXT" | "HNSW" | "MTREE" | "DISKANN" | "COUNT") => {
                    definition.index_type = index.to_string();
                }
                _ => {}
            }
        }
        definition
    }
}

/// A name without the marks around it.
pub(crate) fn unquoted(name: &str) -> String {
    let inner = [("`", "`"), (OPENING_ANGLE, CLOSING_ANGLE)]
        .into_iter()
        .find_map(|(opening, closing)| name.strip_prefix(opening)?.strip_suffix(closing));
    let Some(inner) = inner else {
        return name.to_string();
    };
    let mut plain = String::with_capacity(inner.len());
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => plain.extend(characters.next()),
            character => plain.push(character),
        }
    }
    plain
}

/// The alternatives of a type, `option<...>` taken for what it is short for.
pub(crate) fn alternatives(kind: &str) -> Vec<String> {
    let mut alternatives = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for character in kind.chars() {
        match character {
            '<' | '[' | '{' | '(' => depth += 1,
            '>' | ']' | '}' | ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                alternatives.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(character);
    }
    alternatives.push(current);
    alternatives
        .into_iter()
        .map(|alternative| alternative.trim().to_string())
        .filter(|alternative| !alternative.is_empty())
        .flat_map(|alternative| match argument_of(&alternative, "option") {
            Some(inner) => {
                let mut inner = self::alternatives(inner);
                inner.push("none".to_string());
                inner
            }
            None => vec![alternative],
        })
        .collect()
}

/// `person` of `record<person>`.
pub(crate) fn argument_of<'a>(kind: &'a str, outer: &str) -> Option<&'a str> {
    kind.trim()
        .strip_prefix(outer)?
        .trim_start()
        .strip_prefix('<')?
        .strip_suffix('>')
        .map(str::trim)
}

/// A new value of a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewValue<'a> {
    Null,
    Default,
    Text(&'a str),
}

fn text_literal(text: &str) -> String {
    DatabaseDriver::SurrealDb.quote_string(text)
}

fn name_literal(name: &str) -> String {
    DatabaseDriver::SurrealDb.quote_identifier(name)
}

fn is_a_number(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    digits.starts_with(|character: char| character.is_ascii_digit())
        && digits.parse::<f64>().is_ok_and(f64::is_finite)
}

/// `text` as a value of the type `kind`.
///
/// The grid shows JSON, where a record link, a date and a plain string look the
/// same, so the type of the column decides. What is nested in an object has no type
/// that is known here, and written back it would silently become a string.
fn literal(text: &str, kind: &str) -> Result<String, String> {
    let alternatives: Vec<String> = alternatives(kind)
        .into_iter()
        .filter(|alternative| !matches!(alternative.as_str(), "none" | "null"))
        .collect();
    let mut takes_a_string = false;
    let mut problem = None;
    for alternative in &alternatives {
        let name = alternative
            .split(['<', ' ', '('])
            .next()
            .unwrap_or_default();
        let written = match name {
            "string" => {
                takes_a_string = true;
                None
            }
            _ if alternative.starts_with(['\'', '"']) => {
                takes_a_string = true;
                None
            }
            "bool" | "true" | "false" => matches!(text, "true" | "false").then(|| text.to_string()),
            "decimal" | "bigdecimal" => {
                is_a_number(text).then(|| format!("<{name}>{}", text_literal(text)))
            }
            "int" | "float" | "number" | "i8" | "i16" | "i32" | "u8" | "u16" | "u32" | "u64"
            | "f16" | "f32" => is_a_number(text).then(|| text.to_string()),
            "datetime" => Some(format!("d{}", text_literal(text))),
            "uuid" => Some(format!("u{}", text_literal(text))),
            "record" => Some(format!("r{}", text_literal(text))),
            "date" => Some(format!("pd{}", text_literal(text))),
            "time" => Some(format!("pt{}", text_literal(text))),
            "timestamp" => Some(format!("ts{}", text_literal(text))),
            "interval" => Some(format!("ivl{}", text_literal(text))),
            "duration" => Some(format!("<duration>{}", text_literal(text))),
            "geometry" | "point" => serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object)
                .map(|value| value.to_string()),
            "array" | "set" => match list_literal(text, alternative, name) {
                Ok(written) => Some(written),
                Err(reason) => {
                    problem = Some(reason);
                    None
                }
            },
            "any" | "" => return guessed_literal(text),
            _ => {
                problem = Some(format!(
                    "a value of the type `{alternative}` can only be changed in the console"
                ));
                None
            }
        };
        if let Some(written) = written {
            return Ok(written);
        }
    }
    if alternatives.is_empty() {
        return guessed_literal(text);
    }
    if takes_a_string {
        return Ok(text_literal(text));
    }
    Err(problem.unwrap_or_else(|| format!("`{text}` is not a value of the type `{kind}`")))
}

fn list_literal(text: &str, kind: &str, outer: &str) -> Result<String, String> {
    let nested = || {
        "the types inside this list are not known here, so it can only be changed in the console"
            .to_string()
    };
    // `array<string, 10>` has a length after the type.
    let item_kind = argument_of(kind, outer)
        .map(|argument| {
            let is_a_length = |length: &str| length.trim().parse::<u64>().is_ok();
            match argument.rsplit_once(',') {
                Some((item, length)) if is_a_length(length) => item.trim(),
                _ => argument,
            }
        })
        .filter(|argument| *argument != "any")
        .ok_or_else(nested)?;
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Err("a list is written as `[1, 2]`".to_string());
    };
    let items = items
        .into_iter()
        .map(|item| match item {
            Value::Null => Ok("NONE".to_string()),
            Value::String(text) => literal(&text, item_kind),
            Value::Object(_) => Err(nested()),
            other => literal(&other.to_string(), item_kind),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let list = format!("[{}]", items.join(", "));
    Ok(if outer == "set" {
        format!("<set>{list}")
    } else {
        list
    })
}

/// For a field nobody has given a value yet, so no type is lost here.
fn guessed_literal(text: &str) -> Result<String, String> {
    if is_a_number(text) || matches!(text, "true" | "false") {
        return Ok(text.to_string());
    }
    if text.starts_with(['[', '{'])
        && let Ok(value) = serde_json::from_str::<Value>(text)
    {
        return Ok(value.to_string());
    }
    Ok(text_literal(text))
}

fn value_literal(value: NewValue<'_>, kind: &str) -> Result<String, String> {
    match value {
        NewValue::Text(text) => literal(text, kind),
        NewValue::Default => Ok("NONE".to_string()),
        NewValue::Null => {
            let takes_none = alternatives(kind)
                .iter()
                .any(|alternative| alternative == "none");
            Ok(if takes_none { "NONE" } else { "NULL" }.to_string())
        }
    }
}

/// The record a cell of the column `id` names, as a value. The server prints an id
/// the way the language writes it.
pub fn record_literal(id: &str) -> String {
    format!("r{}", text_literal(id))
}

/// Changes one field of one record. The record is looked for first: from version 3
/// on the server answers a change of one that is gone with nothing.
pub fn update_statement(
    id: &str,
    column: &str,
    kind: &str,
    value: NewValue<'_>,
) -> Result<String, String> {
    if column == "id" {
        return Err("The id of a record cannot be changed.".to_string());
    }
    let value = value_literal(value, kind)?;
    let record = record_literal(id);
    Ok(format!(
        "-- name: UpdateResultCell :exec\nIF record::exists({record}) {{ UPDATE ONLY {record} \
         SET {} = {value} }} ELSE {{ THROW 'The record is gone' }}",
        name_literal(column)
    ))
}

pub fn delete_statement(id: &str) -> String {
    format!(
        "-- name: DeleteResultRow :exec\nDELETE {}",
        record_literal(id)
    )
}

/// Creates a record. `values` are the columns, their types and what was typed; an
/// `id` may be typed whole or without its table.
pub fn create_statement(
    table: &str,
    values: &[(&str, &str, NewValue<'_>)],
) -> Result<String, String> {
    let mut target = name_literal(table);
    let mut assignments = Vec::new();
    for (column, kind, value) in values {
        if *column == "id" {
            if let NewValue::Text(id) = value {
                target = record_literal(&whole_record_id(table, id));
            }
            continue;
        }
        if *value == NewValue::Default {
            continue;
        }
        assignments.push(format!(
            "{} = {}",
            name_literal(column),
            value_literal(*value, kind)?
        ));
    }
    let mut statement = format!("-- name: InsertResultRow :exec\nCREATE {target}");
    if !assignments.is_empty() {
        statement.push_str(&format!(" SET {}", assignments.join(", ")));
    }
    Ok(statement)
}

/// A value of the type `kind` for the reader to replace, or nothing for a type that no
/// value can be made up for.
fn sample_value(name: &str, kind: &str, number: usize) -> Option<String> {
    let kinds = alternatives(kind);
    let first = kinds
        .iter()
        .find(|kind| !matches!(kind.as_str(), "none" | "null"))?;
    Some(match first.split('<').next().unwrap_or_default() {
        "string" | "any" => text_literal(&format!("{name} {number}")),
        "int" | "number" => number.to_string(),
        "float" => format!("{number}.5"),
        "decimal" => format!("{number}.5dec"),
        "bool" => number.is_multiple_of(2).to_string(),
        "datetime" => "time::now()".to_string(),
        "duration" => format!("{number}h"),
        "uuid" => "rand::uuid()".to_string(),
        "array" | "set" => "[]".to_string(),
        "object" => "{}".to_string(),
        _ => return None,
    })
}

fn sample_assignments(columns: &[(&str, &str)], number: usize) -> String {
    let assignments: Vec<String> = columns
        .iter()
        // A field of a field is given by its owner.
        .filter(|(name, _)| *name != "id" && !name.contains('.'))
        .filter_map(|(name, kind)| {
            Some(format!(
                "{} = {}",
                name_literal(name),
                sample_value(name, kind, number)?
            ))
        })
        .collect();
    if assignments.is_empty() {
        "field = 'value'".to_string()
    } else {
        assignments.join(", ")
    }
}

/// `count` records with made-up values. `columns` are names and types.
pub fn create_template(table: &str, columns: &[(&str, &str)], count: usize) -> String {
    (1..=count)
        .map(|number| {
            format!(
                "CREATE {} SET {};",
                name_literal(table),
                sample_assignments(columns, number)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn update_template(table: &str, columns: &[(&str, &str)]) -> String {
    format!(
        "UPDATE {}:id SET {};",
        name_literal(table),
        sample_assignments(columns, 1)
    )
}

pub fn delete_template(table: &str) -> String {
    format!("DELETE {}:id;", name_literal(table))
}

fn whole_record_id(table: &str, id: &str) -> String {
    let is_whole = tokens(id).first().is_some_and(|token| {
        token.kind == TokenKind::RecordId
            && token
                .text(id)
                .split(':')
                .next()
                .is_some_and(|name| unquoted(name) == table)
    });
    if is_whole {
        return id.to_string();
    }
    let key = if id.parse::<i64>().is_ok() {
        id.to_string()
    } else {
        name_literal(id)
    };
    format!("{}:{key}", name_literal(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<(TokenKind, &str)> {
        tokens(text)
            .iter()
            .map(|token| (token.kind, token.text(text)))
            .collect()
    }

    fn pieces(text: &str) -> Vec<&str> {
        let mut pieces = Vec::new();
        let mut start = 0;
        for end in separators(text, false) {
            pieces.push(text[start..end].trim());
            start = end + 1;
        }
        pieces.push(text[start..].trim());
        pieces.retain(|piece| !piece.is_empty());
        pieces
    }

    #[test]
    fn record_ids_parameters_and_durations_are_told_apart() {
        use TokenKind::*;
        assert_eq!(
            read("SELECT person:tobie, $limit, 1h30m, 1.5f, 1..3, string::len(name)"),
            [
                (Word, "SELECT"),
                (RecordId, "person:tobie"),
                (Symbol, ","),
                (Parameter, "$limit"),
                (Symbol, ","),
                (Duration, "1h30m"),
                (Symbol, ","),
                (Number, "1.5f"),
                (Symbol, ","),
                (Number, "1"),
                (Symbol, "."),
                (Symbol, "."),
                (Number, "3"),
                (Symbol, ","),
                (Path, "string::len"),
                (Symbol, "("),
                (Word, "name"),
                (Symbol, ")"),
            ]
        );
    }

    #[test]
    fn every_way_to_write_a_record_id_is_one_token() {
        for id in [
            "person:1",
            "person:-5",
            "person:⟨a b;c⟩",
            "person:`a b`",
            "⟨my table⟩:x",
            "`my table`:x",
            "person:ulid()",
            "person:u'018f0e6a-9b95-7ecc-8a38-aea7bf3627dd'",
        ] {
            assert_eq!(read(id), [(TokenKind::RecordId, id)]);
        }
        assert_eq!(read("t:['a', 1]")[0], (TokenKind::RecordId, "t:"));
    }

    #[test]
    fn a_key_of_an_object_is_no_record_id() {
        assert_eq!(read("{ a:b, c:d }")[1], (TokenKind::Word, "a"));
        assert_eq!(read("{ a:b, c:d }")[5], (TokenKind::Word, "c"));
        assert_eq!(read("{ a: [x:y] }")[4], (TokenKind::RecordId, "x:y"));
    }

    #[test]
    fn strings_names_and_comments_keep_what_is_in_them() {
        use TokenKind::*;
        assert_eq!(
            read("r'person:x' 'it\\'s' `a\\`b` ⟨c;d⟩ -- x;y\n# z\n// w\n/* ; */ 1"),
            [
                (Text, "r'person:x'"),
                (Text, "'it\\'s'"),
                (QuotedName, "`a\\`b`"),
                (QuotedName, "⟨c;d⟩"),
                (Comment, "-- x;y"),
                (Comment, "# z"),
                (Comment, "// w"),
                (Comment, "/* ; */"),
                (Number, "1"),
            ]
        );
        assert_eq!(read("name = /a;b/")[2], (Regex, "/a;b/"));
        assert_eq!(read("a / b / c")[1], (Symbol, "/"));
        assert_eq!(read("1µs")[0], (Duration, "1µs"));
        assert_eq!(read("1e-5")[0], (Number, "1e-5"));
    }

    #[test]
    fn a_string_left_open_spoils_its_line_only() {
        let text = "SELECT 'abc\nSELECT 1";
        let tokens = tokens(text);
        assert!(!tokens[1].is_closed);
        assert_eq!(tokens[1].text(text), "'abc");
        assert_eq!(tokens[2].text(text), "SELECT");
    }

    #[test]
    fn a_semicolon_inside_a_block_or_a_string_ends_nothing() {
        let function = "DEFINE FUNCTION fn::a($x: int) { LET $y = $x; RETURN $y; }";
        assert_eq!(
            pieces(&format!(
                "{function};\nSELECT ';' FROM ⟨a;b⟩; -- c;d\nINFO FOR DB"
            )),
            [function, "SELECT ';' FROM ⟨a;b⟩", "-- c;d\nINFO FOR DB"]
        );
    }

    #[test]
    fn nothing_after_an_open_quote_runs_by_itself() {
        let text = "SELECT 1; SELECT 'open;\nDELETE person;";
        assert_eq!(separators(text, false), [8]);
        assert_eq!(separators(text, true), [8, 37]);
    }

    #[test]
    fn a_transaction_and_a_parameter_stay_with_what_needs_them() {
        assert_eq!(
            pieces("BEGIN; CREATE a; CREATE b; COMMIT; SELECT 1"),
            ["BEGIN; CREATE a; CREATE b; COMMIT", "SELECT 1"]
        );
        assert_eq!(
            pieces("BEGIN; CREATE a; COMMIT"),
            ["BEGIN; CREATE a; COMMIT"]
        );
        assert_eq!(
            pieces("LET $a = 1; LET $b = 2; RETURN $a + $b; RETURN 3;"),
            ["LET $a = 1; LET $b = 2; RETURN $a + $b", "RETURN 3"]
        );
        assert_eq!(pieces("LET $a = 1;"), ["LET $a = 1"]);
        assert_eq!(
            pieces("BEGIN; CREATE a; CREATE b;"),
            ["BEGIN", "CREATE a", "CREATE b"],
            "nothing closes it"
        );
    }

    #[test]
    fn reads_pass_and_everything_else_is_refused() {
        for text in [
            "SELECT * FROM person WHERE name CONTAINS 'DELETE' -- UPDATE",
            "RETURN array::len([1, 2])",
            "INFO FOR DB",
            "SHOW CHANGES FOR TABLE person SINCE 1",
            "LET $a = 1; SELECT * FROM person WHERE age > $a",
            "EXPLAIN SELECT * FROM person",
            "SELECT `update` FROM person",
            "SELECT ->knows->person.name FROM person:tobie;",
        ] {
            check_reads_only(text).unwrap_or_else(|error| panic!("{text}: {error}"));
        }
        for text in [
            "",
            "-- nothing",
            "CREATE person",
            "DELETE person",
            "UPDATE person SET a = 1",
            "UPSERT person:1 SET a = 1",
            "INSERT INTO person {}",
            "RELATE a:1->b->c:1",
            "REMOVE TABLE person",
            "DEFINE TABLE person",
            "USE NS a DB b",
            "BEGIN; SELECT 1; COMMIT",
            "SELECT * FROM (DELETE person RETURN BEFORE)",
            "SELECT (UPDATE person SET a = 1) FROM 1",
            "RETURN { CREATE person; }",
            "LET $x = CREATE person",
            "SELECT 1; DELETE person",
            "SELECT fn::remove_all() FROM 1",
            "RETURN http::post('http://example.com', {})",
            "RETURN eval::surql('DELETE person')",
            "RETURN sequence::nextval('s')",
            "RETURN api::invoke('/x')",
            "RETURN f'bucket:/a'.put('x')",
            "RETURN type::file('bucket', '/a').rename('/b')",
            "SELECT document.put('x') FROM person",
            "SELECT document.delete() FROM person",
            "RETURN function() { return surrealdb.query('DELETE person') }",
            "RETURN mod::unknown::act()",
            "SELECT 'open FROM person",
            "SELECT * FROM person /* open",
        ] {
            assert!(check_reads_only(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_change_of_a_whole_table_is_found() {
        let found = |text: &str| -> Vec<(Operation, String)> {
            whole_table_changes(text)
                .into_iter()
                .map(|change| (change.operation, change.target.unwrap_or_default()))
                .collect()
        };
        let one = |operation, target: &str| vec![(operation, target.to_string())];
        assert_eq!(found("DELETE person"), one(Operation::Delete, "person"));
        assert_eq!(
            found("DELETE FROM person RETURN NONE"),
            one(Operation::Delete, "person")
        );
        assert_eq!(found("DELETE person:.."), one(Operation::Delete, "person:"));
        assert_eq!(
            found("DELETE person WHERE true"),
            one(Operation::Delete, "person")
        );
        assert_eq!(
            found("UPDATE ⟨my table⟩ SET a = 1"),
            one(Operation::Update, "⟨my table⟩")
        );
        assert_eq!(
            found("BEGIN; UPDATE person SET a = 1; COMMIT"),
            one(Operation::Update, "person")
        );
        assert_eq!(
            found("IF true { DELETE person; }"),
            one(Operation::Delete, "person")
        );
        assert_eq!(
            found("UPDATE person SET a = (SELECT VALUE b FROM c WHERE d)"),
            one(Operation::Update, "person")
        );
        assert_eq!(
            found("REMOVE TABLE IF EXISTS person"),
            one(Operation::DropTable, "person")
        );
        assert_eq!(
            found("REMOVE DATABASE shop"),
            one(Operation::DropDatabase, "shop")
        );
        assert_eq!(
            found("REMOVE NAMESPACE test"),
            one(Operation::DropSchema, "test")
        );
        for narrow in [
            "DELETE person:tobie",
            "DELETE person:1..5",
            "DELETE person WHERE age > 5",
            "UPDATE person SET a = 1 WHERE b = 2",
            "UPDATE $record SET a = 1",
            "SELECT * FROM person",
            "UPSERT person SET a = 1",
            "REMOVE FIELD a ON person",
            "DEFINE FUNCTION fn::clear() { DELETE person; }",
            "-- DELETE person",
        ] {
            assert!(whole_table_changes(narrow).is_empty(), "{narrow}");
        }
    }

    #[test]
    fn a_page_goes_only_where_the_grammar_takes_one() {
        assert_eq!(
            page("SELECT * FROM a ORDER BY b; -- end", 10, 20).as_deref(),
            Some("SELECT * FROM a ORDER BY b\nLIMIT 10 START 20")
        );
        assert!(page("SELECT * FROM (SELECT * FROM a LIMIT 5)", 10, 0).is_some());
        assert!(page("SELECT a.start FROM a", 10, 0).is_some());
        for query in [
            "SELECT * FROM a LIMIT 5",
            "SELECT * FROM a START 5",
            "SELECT * FROM a FETCH b",
            "SELECT * FROM a TIMEOUT 5s",
            "SELECT * FROM ONLY a:1",
            "SELECT * FROM a; SELECT * FROM b",
            "RETURN 1",
            "SELECT 1",
        ] {
            assert_eq!(page(query, 10, 0), None, "{query}");
        }
        assert!(has_clause("SELECT * FROM a ORDER BY b", "ORDER"));
        for query in [
            "SELECT a.order FROM a",
            "SELECT * FROM (SELECT * FROM a ORDER BY b)",
        ] {
            assert!(!has_clause(query, "ORDER"), "{query}");
        }
    }

    #[test]
    fn version_two_explains_with_a_clause() {
        assert_eq!(
            explain_as_a_clause("EXPLAIN SELECT * FROM a;").as_deref(),
            Some("SELECT * FROM a EXPLAIN")
        );
        assert_eq!(
            explain_as_a_clause("explain analyze SELECT * FROM a").as_deref(),
            Some("SELECT * FROM a EXPLAIN FULL")
        );
        assert_eq!(explain_as_a_clause("SELECT * FROM a"), None);
    }

    #[test]
    fn a_definition_is_read_clause_by_clause() {
        let field = Definition::read(
            "DEFINE FIELD age ON person TYPE option<int | string> DEFAULT ALWAYS 5 READONLY ASSERT $value > 0 AND $value < 200 PERMISSIONS FULL",
        );
        assert_eq!(field.kind, "option<int | string>");
        assert_eq!(field.default.as_deref(), Some("5"));
        assert_eq!(
            field.assertion.as_deref(),
            Some("$value > 0 AND $value < 200")
        );
        assert!(field.is_readonly);

        let field =
            Definition::read("DEFINE FIELD type ON TABLE value TYPE string PERMISSIONS FULL");
        assert_eq!(field.kind, "string");

        let index =
            Definition::read("DEFINE INDEX by_name ON person FIELDS first, `last name` UNIQUE");
        assert_eq!(index.fields, ["first", "last name"]);
        assert!(index.is_unique);

        let index =
            Definition::read("DEFINE INDEX near ON a FIELDS v HNSW DIMENSION 3 DIST COSINE");
        assert_eq!(index.index_type, "HNSW");
        assert!(!index.is_unique);

        let event = Definition::read(
            "DEFINE EVENT log ON person WHEN $event = 'CREATE' THEN (CREATE log SET at = time::now())",
        );
        assert_eq!(event.condition.as_deref(), Some("$event = 'CREATE'"));

        let table = Definition::read("DEFINE TABLE person TYPE NORMAL SCHEMAFULL PERMISSIONS NONE");
        assert!(table.is_schemafull && !table.is_a_view);
        let view = Definition::read(
            "DEFINE TABLE adults TYPE ANY SCHEMALESS AS SELECT * FROM person WHERE age > 17 PERMISSIONS NONE",
        );
        assert!(view.is_a_view && !view.is_schemafull);
    }

    #[test]
    fn a_new_value_is_written_by_the_type_of_its_column() {
        for (text, kind, expected) in [
            ("123", "string", "'123'"),
            ("123", "int", "123"),
            ("1.50", "decimal", "<decimal>'1.50'"),
            ("abc", "option<string>", "'abc'"),
            ("it's", "string", "'it\\'s'"),
            (
                "2026-01-02T03:04:05Z",
                "datetime",
                "d'2026-01-02T03:04:05Z'",
            ),
            ("person:tobie", "record<person>", "r'person:tobie'"),
            ("person:tobie", "string", "'person:tobie'"),
            ("1h30m", "none | duration", "<duration>'1h30m'"),
            ("5", "int | string", "5"),
            ("five", "int | string", "'five'"),
            ("true", "bool", "true"),
            ("[\"a:1\"]", "array<record<a>>", "[r'a:1']"),
            ("[1,2]", "set<int>", "<set>[1, 2]"),
            ("[1,2]", "array<int, 5>", "[1, 2]"),
            ("7", "", "7"),
            ("seven", "any", "'seven'"),
        ] {
            assert_eq!(
                literal(text, kind).as_deref(),
                Ok(expected),
                "{text} {kind}"
            );
        }
        for (text, kind) in [
            ("abc", "int"),
            ("yes", "bool"),
            ("{\"at\":\"2026-01-02T03:04:05Z\"}", "object"),
            ("[{\"a\":1}]", "array<object>"),
            ("[1]", "array"),
            ("[1,2]", "bytes"),
        ] {
            assert!(literal(text, kind).is_err(), "{text} {kind}");
        }
    }

    #[test]
    fn a_row_is_changed_by_its_id() {
        assert_eq!(
            update_statement("person:⟨a b⟩", "full name", "string", NewValue::Text("x")).as_deref(),
            Ok(
                "-- name: UpdateResultCell :exec\nIF record::exists(r'person:⟨a b⟩') { UPDATE ONLY \
                 r'person:⟨a b⟩' SET `full name` = 'x' } ELSE { THROW 'The record is gone' }"
            )
        );
        assert!(
            update_statement("a:1", "b", "option<int>", NewValue::Null)
                .is_ok_and(|statement| statement.contains("SET `b` = NONE }"))
        );
        assert!(
            update_statement("a:1", "b", "int | null", NewValue::Null)
                .is_ok_and(|statement| statement.contains("SET `b` = NULL }"))
        );
        assert!(update_statement("a:1", "id", "record<a>", NewValue::Text("a:2")).is_err());
        assert_eq!(
            delete_statement("a:1"),
            "-- name: DeleteResultRow :exec\nDELETE r'a:1'"
        );
    }

    #[test]
    fn templates_can_run_once_their_id_is_filled_in() {
        let columns = [
            ("id", "record<t>"),
            ("a", "option<string>"),
            ("b.c", "int"),
            ("link", "record<u>"),
            ("n", "int | none"),
        ];
        assert_eq!(
            create_template("t", &columns, 2),
            "CREATE `t` SET `a` = 'a 1', `n` = 1;\nCREATE `t` SET `a` = 'a 2', `n` = 2;"
        );
        assert_eq!(
            update_template("t", &columns),
            "UPDATE `t`:id SET `a` = 'a 1', `n` = 1;"
        );
        assert!(whole_table_changes(&update_template("t", &columns)).is_empty());
        assert!(whole_table_changes(&delete_template("t")).is_empty());
    }

    #[test]
    fn a_new_record_takes_an_id_with_or_without_its_table() {
        let created = |id: &str| {
            create_statement(
                "person",
                &[
                    ("id", "record<person>", NewValue::Text(id)),
                    ("age", "int", NewValue::Text("5")),
                    ("note", "string", NewValue::Default),
                ],
            )
            .expect("a statement")
        };
        assert!(created("person:x").ends_with("CREATE r'person:x' SET `age` = 5"));
        assert!(created("7").ends_with("CREATE r'`person`:7' SET `age` = 5"));
        assert!(created("a b").ends_with("CREATE r'`person`:`a b`' SET `age` = 5"));
        assert!(
            create_statement("person", &[])
                .is_ok_and(|statement| statement.ends_with("CREATE `person`"))
        );
    }
}
