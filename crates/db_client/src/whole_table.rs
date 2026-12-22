use crate::connection::DatabaseDriver;
use crate::dialect::QueryLanguage;
use crate::mongo_provider::{BulkWriteOp, MongoStatement, parse_mongo_shell_statement};
use crate::read_only::{Language, Reading, dollar_quote, opens_a_line_comment, quoted, readings};
use crate::{elasticsearch, neo4j};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Update,
    Delete,
    Truncate,
    DropTable,
    DropDatabase,
    DropSchema,
}

/// A statement that changes everything a table, or something larger, holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeTableChange {
    pub operation: Operation,
    /// What the statement is and why it was picked out, such as `DELETE without WHERE`.
    pub headline: String,
    /// The table or whatever else is changed, as the statement spells it.
    pub target: Option<String>,
    pub statement: String,
}

/// The statements of `text` that change a whole table: an `UPDATE` or a `DELETE`
/// that no condition of its own narrows, a `TRUNCATE`, and a `DROP` of a table, a
/// schema or a database.
///
/// It decides whether to ask a person first and is no guard: a statement it
/// cannot read is not in the answer. For one that several readings of its quotes
/// are possible of, one reading that changes the whole table is enough.
pub fn whole_table_changes(driver: DatabaseDriver, text: &str) -> Vec<WholeTableChange> {
    let (operation, headline, target) = match driver.query_language() {
        QueryLanguage::Sql
        | QueryLanguage::Cql
        | QueryLanguage::PartiQl
        | QueryLanguage::InfluxQl => {
            return Dialect::of(driver)
                .map(|dialect| changes_in_sql(text, dialect))
                .unwrap_or_default();
        }
        QueryLanguage::MongoShell => match change_in_mongo_shell(text) {
            Some((operation, headline, collection)) => (operation, headline, Some(collection)),
            None => return Vec::new(),
        },
        QueryLanguage::RedisCommands => match change_in_redis(text) {
            Some(headline) => (Operation::Truncate, headline, None),
            None => return Vec::new(),
        },
        QueryLanguage::SearchRequests => match elasticsearch::whole_index_change(text) {
            Some((operation, index)) => {
                let headline = match operation {
                    Operation::Update => "_update_by_query of every document",
                    Operation::Delete => "_delete_by_query of every document",
                    _ => "DELETE of the whole index",
                };
                (operation, headline, Some(index))
            }
            None => return Vec::new(),
        },
        QueryLanguage::Cypher => match neo4j::unrestricted_change(text) {
            Some(operation) => {
                let headline = match operation {
                    Operation::Delete => "DELETE of everything matched",
                    Operation::DropDatabase => "DROP DATABASE",
                    _ => "Update of everything matched",
                };
                (operation, headline, None)
            }
            None => return Vec::new(),
        },
        QueryLanguage::KeyValue => return Vec::new(),
    };
    vec![WholeTableChange {
        operation,
        headline: headline.to_string(),
        target,
        statement: text.trim().to_string(),
    }]
}

fn change_in_mongo_shell(text: &str) -> Option<(Operation, &'static str, String)> {
    match parse_mongo_shell_statement(text).ok()? {
        MongoStatement::DeleteMany { collection, filter } if filter.is_empty() => Some((
            Operation::Delete,
            "deleteMany with an empty filter",
            collection,
        )),
        MongoStatement::UpdateMany {
            collection, filter, ..
        } if filter.is_empty() => Some((
            Operation::Update,
            "updateMany with an empty filter",
            collection,
        )),
        MongoStatement::Drop { collection } => {
            Some((Operation::DropTable, "drop of the collection", collection))
        }
        MongoStatement::BulkWrite {
            collection,
            operations,
        } => operations.iter().find_map(|operation| match operation {
            BulkWriteOp::DeleteMany(filter) if filter.is_empty() => Some((
                Operation::Delete,
                "deleteMany with an empty filter",
                collection.clone(),
            )),
            BulkWriteOp::UpdateMany { filter, .. } if filter.is_empty() => Some((
                Operation::Update,
                "updateMany with an empty filter",
                collection.clone(),
            )),
            _ => None,
        }),
        _ => None,
    }
}

fn change_in_redis(text: &str) -> Option<&'static str> {
    let command = text.split_whitespace().next()?;
    if command.eq_ignore_ascii_case("FLUSHALL") {
        Some("FLUSHALL of every database")
    } else if command.eq_ignore_ascii_case("FLUSHDB") {
        Some("FLUSHDB of the whole database")
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dialect {
    language: Language,
    is_sql_server: bool,
}

impl Dialect {
    fn of(driver: DatabaseDriver) -> Option<Self> {
        let language = match driver {
            DatabaseDriver::MySQL | DatabaseDriver::MariaDb => Language::MySql,
            DatabaseDriver::PostgreSQL | DatabaseDriver::CockroachDb => Language::Postgres,
            // SQLite reads quotes, brackets and comments the way SQL Server does.
            DatabaseDriver::SQLite | DatabaseDriver::SqlServer => Language::Sqlite,
            DatabaseDriver::ClickHouse => Language::ClickHouse,
            DatabaseDriver::Cassandra => Language::Cql,
            DatabaseDriver::Trino => Language::Trino,
            DatabaseDriver::DynamoDb => Language::PartiQl,
            DatabaseDriver::InfluxDb => Language::InfluxDb,
            DatabaseDriver::Snowflake => Language::Snowflake,
            DatabaseDriver::BigQuery => Language::BigQuery,
            DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Aerospike
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j => return None,
        };
        Some(Self {
            language,
            is_sql_server: driver == DatabaseDriver::SqlServer,
        })
    }

    /// The server itself refuses an `UPDATE` or a `DELETE` that names no key.
    fn requires_a_condition(self) -> bool {
        matches!(self.language, Language::Cql | Language::PartiQl)
    }

    fn nests_block_comments(self) -> bool {
        self.is_sql_server || self.language == Language::Postgres
    }

    fn is_in_a_word(self, character: char) -> bool {
        character.is_alphanumeric()
            || character == '_'
            || (character == '$'
                && matches!(
                    self.language,
                    Language::MySql | Language::Postgres | Language::ClickHouse
                ))
            || (self.is_sql_server && matches!(character, '#' | '@' | '$'))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    /// A name in quotes, which is never a keyword.
    Name,
    Text,
    Symbol(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    text: String,
    /// Where the token stands in the characters of the text.
    start: usize,
    end: usize,
}

impl Token {
    fn is(&self, word: &str) -> bool {
        self.kind == TokenKind::Word && self.text.eq_ignore_ascii_case(word)
    }

    fn is_any(&self, words: &[&str]) -> bool {
        words.iter().any(|word| self.is(word))
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.kind == TokenKind::Symbol(symbol)
    }

    fn says_the_same_as(&self, other: &Token) -> bool {
        self.kind == other.kind
            && match self.kind {
                TokenKind::Word => self.text.eq_ignore_ascii_case(&other.text),
                TokenKind::Name | TokenKind::Text => self.text == other.text,
                TokenKind::Symbol(_) => true,
            }
    }
}

fn changes_in_sql(text: &str, dialect: Dialect) -> Vec<WholeTableChange> {
    let characters: Vec<char> = text.chars().collect();
    let readings = readings(dialect.language)
        .iter()
        .map(|reading| tokens_of(&characters, dialect, *reading))
        .collect::<Vec<_>>();
    let any_is_whole = readings.iter().any(|(_, is_whole)| *is_whole);
    readings
        .into_iter()
        .filter(|(_, is_whole)| *is_whole || !any_is_whole)
        .map(|(tokens, _)| changes_in_tokens(&characters, &tokens, dialect))
        .find(|changes| !changes.is_empty())
        .unwrap_or_default()
}

fn changes_in_tokens(
    characters: &[char],
    tokens: &[Token],
    dialect: Dialect,
) -> Vec<WholeTableChange> {
    let mut changes = Vec::new();
    for statement in tokens.split(|token| token.is_symbol(';')) {
        if opens_a_stored_body(statement) {
            break;
        }
        let (Some(first), Some(last)) = (statement.first(), statement.last()) else {
            continue;
        };
        let mut found = Vec::new();
        collect_changes(statement, dialect, &mut found);
        let text: String = characters
            .get(first.start..last.end)
            .unwrap_or_default()
            .iter()
            .collect();
        changes.extend(found.into_iter().map(|found| WholeTableChange {
            operation: found.operation,
            headline: found.headline,
            target: found.target,
            statement: text.clone(),
        }));
    }
    changes
}

/// The `;` after such a statement's `BEGIN` separate the lines of its body, which
/// creating it does not run.
fn opens_a_stored_body(statement: &[Token]) -> bool {
    statement
        .first()
        .is_some_and(|first| first.is_any(&["CREATE", "ALTER"]))
        && statement
            .iter()
            .any(|token| token.is_any(&["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT", "TASK"]))
        && statement.iter().any(|token| token.is("BEGIN"))
}

fn tokens_of(characters: &[char], dialect: Dialect, reading: Reading) -> (Vec<Token>, bool) {
    let language = dialect.language;
    let at = |index: usize| characters.get(index).copied();
    let mut tokens = Vec::new();
    let mut inside_an_executable_comment = false;
    let mut index = 0;
    while let Some(character) = at(index) {
        if opens_a_line_comment(characters, index, language) {
            while at(index).is_some_and(|skipped| skipped != '\n') {
                index += 1;
            }
            continue;
        }
        if character == '/' && at(index + 1) == Some('*') {
            // MySQL runs what is in `/*! ... */`, so it is read as code.
            let marker = match (at(index + 2), at(index + 3)) {
                (Some('!'), _) => Some(3),
                (Some('M'), Some('!')) => Some(4),
                _ => None,
            };
            if language == Language::MySql
                && let Some(marker) = marker
            {
                index += marker;
                while at(index).is_some_and(|digit| digit.is_ascii_digit()) {
                    index += 1;
                }
                inside_an_executable_comment = true;
                continue;
            }
            let Some(end) = block_comment_end(characters, index, dialect.nests_block_comments())
            else {
                return (tokens, false);
            };
            index = end;
            continue;
        }
        if inside_an_executable_comment && character == '*' && at(index + 1) == Some('/') {
            inside_an_executable_comment = false;
            index += 2;
            continue;
        }
        let start = index;
        if character == '$'
            && let Some(tag) = dollar_quote(characters, index, language)
        {
            let rest = characters.get(index + tag.len()..).unwrap_or_default();
            let Some(length) = rest
                .windows(tag.len())
                .position(|window| window == tag.as_slice())
            else {
                return (tokens, false);
            };
            index += length + 2 * tag.len();
            tokens.push(Token {
                kind: TokenKind::Text,
                text: rest.get(..length).unwrap_or_default().iter().collect(),
                start,
                end: index,
            });
            continue;
        }
        if dialect.is_in_a_word(character) {
            while at(index).is_some_and(|character| dialect.is_in_a_word(character)) {
                index += 1;
            }
            let text: String = characters
                .get(start..index)
                .unwrap_or_default()
                .iter()
                .collect();
            if language == Language::Postgres
                && at(index) == Some('\'')
                && text.eq_ignore_ascii_case("E")
            {
                let Some((text, end)) = quoted(characters, index, '\'', true) else {
                    return (tokens, false);
                };
                index = end;
                tokens.push(Token {
                    kind: TokenKind::Text,
                    text,
                    start,
                    end,
                });
                continue;
            }
            tokens.push(Token {
                kind: TokenKind::Word,
                text,
                start,
                end: index,
            });
            continue;
        }
        let quote = match character {
            '\'' => Some((TokenKind::Text, '\'', reading.escapes_in_strings)),
            '"' => Some((TokenKind::Name, '"', reading.escapes_in_double_quotes)),
            '`' => Some((
                TokenKind::Name,
                '`',
                matches!(language, Language::ClickHouse | Language::BigQuery),
            )),
            '[' if language == Language::Sqlite => Some((TokenKind::Name, ']', false)),
            _ => None,
        };
        if let Some((kind, closing, backslash_escapes)) = quote {
            let Some((text, end)) = quoted(characters, index, closing, backslash_escapes) else {
                return (tokens, false);
            };
            index = end;
            tokens.push(Token {
                kind,
                text,
                start,
                end,
            });
            continue;
        }
        index += 1;
        if !character.is_whitespace() {
            tokens.push(Token {
                kind: TokenKind::Symbol(character),
                text: character.to_string(),
                start,
                end: index,
            });
        }
    }
    (tokens, true)
}

/// The index after the comment that opens at `start`.
fn block_comment_end(characters: &[char], start: usize, nests: bool) -> Option<usize> {
    let mut depth = 1usize;
    let mut index = start + 2;
    while depth > 0 {
        match (characters.get(index)?, characters.get(index + 1)) {
            ('*', Some('/')) => {
                depth -= 1;
                index += 2;
            }
            ('/', Some('*')) if nests => {
                depth += 1;
                index += 2;
            }
            _ => index += 1,
        }
    }
    Some(index)
}

struct Found {
    operation: Operation,
    headline: String,
    target: Option<String>,
}

/// Words that begin a statement in SQL Server, where no `;` has to end the one
/// before. `END` and `IF` are not here: they also stand inside expressions.
const SQL_SERVER_STARTERS: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "DROP", "MERGE", "COMMIT", "ROLLBACK",
    "EXEC", "EXECUTE", "PRINT", "DECLARE", "GO",
];

fn collect_changes(tokens: &[Token], dialect: Dialect, found: &mut Vec<Found>) {
    let Some(first) = tokens.first() else {
        return;
    };
    let rest_from = |index: usize| tokens.get(index..).unwrap_or_default();
    if first.is_any(&["EXPLAIN", "DESCRIBE", "DESC", "ANALYZE", "ANALYSE"]) {
        let verb = at_top_level(tokens)
            .find(|(_, token)| token.is_any(&["UPDATE", "DELETE", "WITH"]))
            .map(|(index, _)| index);
        // Without `ANALYZE` the statement is only planned.
        if let Some(verb) = verb
            && tokens
                .iter()
                .take(verb)
                .any(|token| token.is_any(&["ANALYZE", "ANALYSE"]))
        {
            collect_changes(rest_from(verb), dialect, found);
        }
    } else if first.is("BEGIN") {
        let verb = at_top_level(tokens)
            .find(|(index, token)| {
                *index > 0
                    && token.is_any(&[
                        "UPDATE", "DELETE", "TRUNCATE", "DROP", "WITH", "SELECT", "INSERT",
                    ])
            })
            .map(|(index, _)| index);
        if let Some(verb) = verb {
            collect_changes(rest_from(verb), dialect, found);
        }
    } else if first.is("WITH") {
        collect_changes_after_with(tokens, dialect, found);
    } else if first.is_any(&["UPDATE", "DELETE", "TRUNCATE", "DROP"]) {
        let next = at_top_level(tokens)
            .find(|(index, token)| {
                dialect.is_sql_server && *index > 0 && token.is_any(SQL_SERVER_STARTERS)
            })
            .map_or(tokens.len(), |(index, _)| index);
        let statement = tokens.get(..next).unwrap_or_default();
        found.extend(if first.is("UPDATE") {
            update(statement, dialect)
        } else if first.is("DELETE") {
            delete(statement, dialect)
        } else if first.is("TRUNCATE") {
            truncate(statement, dialect)
        } else {
            drop_of(statement, dialect)
        });
        collect_changes(rest_from(next), dialect, found);
    } else if first.is("ALTER") && dialect.language == Language::ClickHouse {
        collect_mutations(tokens, found);
    }
}

/// `WITH name AS (...) ...`: the statement after the list, and in PostgreSQL the
/// writes inside it, each of which has to have a condition of its own.
fn collect_changes_after_with(tokens: &[Token], dialect: Dialect, found: &mut Vec<Found>) {
    let mut depth = 0usize;
    let mut body_start = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.is_symbol('(') {
            let opens_a_body = depth == 0
                && index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous))
                    .is_some_and(|previous| previous.is_any(&["AS", "MATERIALIZED"]));
            if opens_a_body {
                body_start = Some(index + 1);
            }
            depth += 1;
        } else if token.is_symbol(')') {
            depth = depth.saturating_sub(1);
            if depth == 0
                && let Some(start) = body_start.take()
            {
                collect_changes(tokens.get(start..index).unwrap_or_default(), dialect, found);
            }
        } else if depth == 0
            && index > 0
            && token.is_any(&[
                "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "VALUES",
            ])
            && !tokens.get(index + 1).is_some_and(|next| next.is("AS"))
        {
            collect_changes(tokens.get(index..).unwrap_or_default(), dialect, found);
            return;
        }
    }
}

fn at_top_level(tokens: &[Token]) -> impl Iterator<Item = (usize, &Token)> {
    let mut depth = 0usize;
    tokens.iter().enumerate().filter(move |(_, token)| {
        if token.is_symbol('(') {
            depth += 1;
            false
        } else if token.is_symbol(')') {
            depth = depth.saturating_sub(1);
            false
        } else {
            depth == 0
        }
    })
}

fn has_at_top_level(tokens: &[Token], word: &str) -> bool {
    at_top_level(tokens).any(|(_, token)| token.is(word))
}

/// Why no condition narrows the statement, or `None` when one does.
fn missing_condition(tokens: &[Token]) -> Option<&'static str> {
    if has_at_top_level(tokens, "LIMIT") {
        return None;
    }
    let Some(condition) = at_top_level(tokens)
        .find(|(_, token)| token.is("WHERE"))
        .map(|(index, _)| index + 1)
    else {
        return Some("without WHERE");
    };
    let condition = tokens.get(condition..).unwrap_or_default();
    let end = at_top_level(condition)
        .find(|(_, token)| {
            token.is_any(&[
                "ORDER",
                "RETURNING",
                "OPTION",
                "SETTINGS",
                "UPDATE",
                "DELETE",
            ])
        })
        .map_or(condition.len(), |(index, _)| index);
    let condition = match condition.get(..end) {
        // Another command of the same ClickHouse `ALTER` follows a comma.
        Some([condition @ .., comma]) if comma.is_symbol(',') => condition,
        Some(condition) => condition,
        None => &[],
    };
    is_always_true(condition).then_some("whose WHERE is always true")
}

fn is_always_true(condition: &[Token]) -> bool {
    let condition = without_outer_parentheses(condition);
    let alternatives = split_at(condition, "OR");
    if alternatives.len() > 1 {
        return alternatives.into_iter().any(is_always_true);
    }
    let requirements = split_at(condition, "AND");
    if requirements.len() > 1 {
        return requirements.into_iter().all(is_always_true);
    }
    if let [only] = condition {
        return only.is("TRUE")
            || (only.kind == TokenKind::Word
                && only.text.chars().all(|digit| digit.is_ascii_digit())
                && only.text.chars().any(|digit| digit != '0'));
    }
    let Some((equals, _)) = at_top_level(condition).find(|(_, token)| token.is_symbol('=')) else {
        return false;
    };
    let left = condition.get(..equals).unwrap_or_default();
    let right = match condition.get(equals + 1..).unwrap_or_default() {
        [second, right @ ..] if second.is_symbol('=') => right,
        right => right,
    };
    // Two `?` are two parameters, and each has a value of its own.
    !left.is_empty()
        && left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| !left.is_symbol('?') && left.says_the_same_as(right))
}

fn without_outer_parentheses(mut tokens: &[Token]) -> &[Token] {
    while let [first, inner @ .., last] = tokens {
        let is_one_group = first.is_symbol('(')
            && last.is_symbol(')')
            && inner
                .iter()
                .try_fold(0usize, |depth, token| match token.kind {
                    TokenKind::Symbol('(') => Some(depth + 1),
                    TokenKind::Symbol(')') => depth.checked_sub(1),
                    _ => Some(depth),
                })
                == Some(0);
        if !is_one_group {
            break;
        }
        tokens = inner;
    }
    tokens
}

fn split_at<'a>(tokens: &'a [Token], word: &str) -> Vec<&'a [Token]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, token) in at_top_level(tokens) {
        if token.is(word) {
            parts.push(tokens.get(start..index).unwrap_or_default());
            start = index + 1;
        }
    }
    parts.push(tokens.get(start..).unwrap_or_default());
    parts
}

/// Skips `words` from `index` on, in any order.
fn skip_words(tokens: &[Token], mut index: usize, words: &[&str]) -> usize {
    while tokens.get(index).is_some_and(|token| token.is_any(words)) {
        index += 1;
    }
    index
}

/// Skips SQL Server's `TOP (n)`, and says whether it leaves a fixed number of rows.
fn skip_top(tokens: &[Token], index: usize) -> (usize, bool) {
    if !tokens.get(index).is_some_and(|token| token.is("TOP")) {
        return (index, false);
    }
    let after = match tokens.get(index + 1) {
        Some(token) if token.is_symbol('(') => tokens
            .iter()
            .skip(index)
            .position(|token| token.is_symbol(')'))
            .map_or(tokens.len(), |closing| index + closing + 1),
        _ => index + 2,
    };
    match tokens.get(after) {
        Some(token) if token.is("PERCENT") => (after + 1, false),
        _ => (after, true),
    }
}

/// The name at `index`, with its parts joined by dots, and the index after it.
fn name_at(tokens: &[Token], mut index: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    loop {
        let part = tokens
            .get(index)
            .filter(|token| matches!(token.kind, TokenKind::Word | TokenKind::Name))?;
        name.push_str(&part.text);
        index += 1;
        // `DELETE t.* FROM t` is another spelling of `DELETE t FROM t`.
        let goes_on = tokens.get(index).is_some_and(|token| token.is_symbol('.'))
            && !tokens
                .get(index + 1)
                .is_some_and(|token| token.is_symbol('*'));
        if !goes_on {
            return Some((name, index));
        }
        name.push('.');
        index += 1;
    }
}

fn names_at(tokens: &[Token], mut index: usize) -> Vec<String> {
    let mut names = Vec::new();
    while let Some((name, after)) = name_at(tokens, index) {
        names.push(name);
        if !tokens.get(after).is_some_and(|token| token.is_symbol(',')) {
            break;
        }
        index = after + 1;
    }
    names
}

/// The table `name` stands for where the statement gave it as an alias.
fn table_behind(tokens: &[Token], name: String) -> String {
    for (index, token) in at_top_level(tokens) {
        if !token.is_any(&["UPDATE", "FROM", "JOIN", "USING"]) && !token.is_symbol(',') {
            continue;
        }
        let table_start = skip_words(tokens, index + 1, &["ONLY", "LOW_PRIORITY", "IGNORE"]);
        let Some((table, after)) = name_at(tokens, table_start) else {
            continue;
        };
        let alias = tokens.get(skip_words(tokens, after, &["AS"]));
        if alias.is_some_and(|alias| {
            matches!(alias.kind, TokenKind::Word | TokenKind::Name)
                && alias.text.eq_ignore_ascii_case(&name)
        }) {
            return table;
        }
    }
    name
}

fn change(
    operation: Operation,
    headline: impl Into<String>,
    names: Vec<String>,
    dialect: Dialect,
) -> Option<Found> {
    // Such a table, or table variable, lives no longer than the session.
    let is_temporary = |name: &String| dialect.is_sql_server && name.starts_with(['#', '@']);
    if names.is_empty() || names.iter().all(is_temporary) {
        return None;
    }
    Some(Found {
        operation,
        headline: headline.into(),
        target: Some(names.join(", ")),
    })
}

fn update(tokens: &[Token], dialect: Dialect) -> Option<Found> {
    // `UPDATE STATISTICS` and `ANALYZE TABLE t UPDATE HISTOGRAM` set nothing.
    if dialect.requires_a_condition() || !has_at_top_level(tokens, "SET") {
        return None;
    }
    let (mut index, takes_a_number_of_rows) = skip_top(tokens, 1);
    if takes_a_number_of_rows {
        return None;
    }
    if tokens.get(index).is_some_and(|token| token.is("OR")) {
        index += 2;
    }
    index = skip_words(tokens, index, &["LOW_PRIORITY", "IGNORE", "ONLY"]);
    let reason = missing_condition(tokens.get(1..).unwrap_or_default())?;
    let tables = names_at(tokens, index)
        .into_iter()
        .map(|name| table_behind(tokens, name))
        .collect();
    change(
        Operation::Update,
        format!("UPDATE {reason}"),
        tables,
        dialect,
    )
}

fn delete(tokens: &[Token], dialect: Dialect) -> Option<Found> {
    if dialect.requires_a_condition() {
        return None;
    }
    let index = skip_words(tokens, 1, &["LOW_PRIORITY", "QUICK", "IGNORE"]);
    let (index, takes_a_number_of_rows) = skip_top(tokens, index);
    if takes_a_number_of_rows {
        return None;
    }
    let index = skip_words(tokens, index, &["FROM", "ONLY"]);
    let reason = missing_condition(tokens.get(1..).unwrap_or_default())?;
    let tables = names_at(tokens, index)
        .into_iter()
        .map(|name| table_behind(tokens, name))
        .collect();
    change(
        Operation::Delete,
        format!("DELETE {reason}"),
        tables,
        dialect,
    )
}

fn truncate(tokens: &[Token], dialect: Dialect) -> Option<Found> {
    if tokens
        .get(1)
        .is_some_and(|token| token.is_any(&["TEMPORARY", "TEMP"]))
    {
        return None;
    }
    let index = skip_words(
        tokens,
        1,
        &[
            "ALL",
            "TABLES",
            "FROM",
            "TABLE",
            "DATABASE",
            "MATERIALIZED",
            "VIEW",
        ],
    );
    let index = skip_words(tokens, index, &["IF", "EXISTS", "ONLY"]);
    change(
        Operation::Truncate,
        "TRUNCATE",
        names_at(tokens, index),
        dialect,
    )
}

fn drop_of(tokens: &[Token], dialect: Dialect) -> Option<Found> {
    let index = skip_words(
        tokens,
        1,
        &["FOREIGN", "EXTERNAL", "DYNAMIC", "HYBRID", "ICEBERG"],
    );
    let kind = tokens.get(index)?;
    let operation = if kind.is_any(&["TABLE", "TABLES", "COLUMNFAMILY", "MEASUREMENT"]) {
        Operation::DropTable
    } else if kind.is("DATABASE") {
        Operation::DropDatabase
    } else if kind.is_any(&["SCHEMA", "KEYSPACE"]) {
        Operation::DropSchema
    } else {
        return None;
    };
    let headline = format!("DROP {}", kind.text.to_uppercase());
    let index = skip_words(tokens, index + 1, &["IF", "EXISTS"]);
    change(operation, headline, names_at(tokens, index), dialect)
}

/// ClickHouse writes them as `ALTER TABLE t DELETE WHERE ...` and `ALTER TABLE t
/// UPDATE a = 1 WHERE ...`, several to a statement if need be.
fn collect_mutations(tokens: &[Token], found: &mut Vec<Found>) {
    if !tokens.get(1).is_some_and(|token| token.is("TABLE")) {
        return;
    }
    let Some((table, after_name)) = name_at(tokens, skip_words(tokens, 2, &["IF", "EXISTS"]))
    else {
        return;
    };
    let mut first_command = after_name;
    if tokens.get(after_name).is_some_and(|token| token.is("ON")) {
        // ON CLUSTER name
        first_command = after_name + 3;
    }
    for (index, token) in at_top_level(tokens) {
        let begins_a_command = index == first_command
            || (index > first_command
                && index
                    .checked_sub(1)
                    .and_then(|previous| tokens.get(previous))
                    .is_some_and(|previous| previous.is_symbol(',')));
        let (operation, verb) = if token.is("DELETE") {
            (Operation::Delete, "DELETE")
        } else if token.is("UPDATE") {
            (Operation::Update, "UPDATE")
        } else {
            continue;
        };
        if begins_a_command
            && let Some(reason) = missing_condition(tokens.get(index + 1..).unwrap_or_default())
        {
            found.push(Found {
                operation,
                headline: format!("ALTER TABLE ... {verb} {reason}"),
                target: Some(table.clone()),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(driver: DatabaseDriver, text: &str) -> Vec<(Operation, String)> {
        whole_table_changes(driver, text)
            .into_iter()
            .map(|change| (change.operation, change.target.unwrap_or_default()))
            .collect()
    }

    #[track_caller]
    fn asks(driver: DatabaseDriver, text: &str, operation: Operation, target: &str) {
        assert_eq!(
            found(driver, text),
            [(operation, target.to_string())],
            "{driver}: {text}"
        );
    }

    #[track_caller]
    fn runs_at_once(driver: DatabaseDriver, text: &str) {
        let found = found(driver, text);
        assert!(found.is_empty(), "{driver}: {text}: {found:?}");
    }

    const SQL_DRIVERS: &[DatabaseDriver] = &[
        DatabaseDriver::MySQL,
        DatabaseDriver::MariaDb,
        DatabaseDriver::PostgreSQL,
        DatabaseDriver::CockroachDb,
        DatabaseDriver::SQLite,
        DatabaseDriver::SqlServer,
        DatabaseDriver::ClickHouse,
        DatabaseDriver::Trino,
        DatabaseDriver::Snowflake,
        DatabaseDriver::BigQuery,
    ];

    #[test]
    fn a_write_without_a_condition_is_found_in_every_dialect() {
        for driver in SQL_DRIVERS {
            asks(*driver, "DELETE FROM orders", Operation::Delete, "orders");
            asks(
                *driver,
                "delete from shop.orders;",
                Operation::Delete,
                "shop.orders",
            );
            asks(
                *driver,
                "UPDATE orders SET paid = 1",
                Operation::Update,
                "orders",
            );
            asks(
                *driver,
                "TRUNCATE TABLE orders",
                Operation::Truncate,
                "orders",
            );
            asks(
                *driver,
                "DROP TABLE IF EXISTS orders",
                Operation::DropTable,
                "orders",
            );
            asks(
                *driver,
                "DROP DATABASE shop",
                Operation::DropDatabase,
                "shop",
            );
            asks(*driver, "DROP SCHEMA shop", Operation::DropSchema, "shop");
        }
    }

    #[test]
    fn a_write_with_a_condition_and_everything_else_runs_at_once() {
        for driver in SQL_DRIVERS {
            for text in [
                "DELETE FROM orders WHERE id = 1",
                "UPDATE orders SET paid = 1 WHERE id IN (SELECT id FROM paid)",
                "SELECT * FROM orders",
                "SELECT 'DELETE FROM orders'",
                "SELECT * FROM orders FOR UPDATE",
                "INSERT INTO orders VALUES (1)",
                "INSERT INTO gone SELECT * FROM orders",
                "CREATE TABLE copy (id INT)",
                "DROP VIEW totals",
                "DROP INDEX by_date",
                "ALTER TABLE orders DROP COLUMN paid",
                "",
                " ; ; ",
                "-- DELETE FROM orders",
            ] {
                runs_at_once(*driver, text);
            }
        }
    }

    #[test]
    fn the_headline_says_what_is_wrong() {
        let headline = |text: &str| {
            whole_table_changes(DatabaseDriver::MySQL, text)
                .first()
                .map(|change| change.headline.clone())
        };
        assert_eq!(
            headline("DELETE FROM t").as_deref(),
            Some("DELETE without WHERE")
        );
        assert_eq!(
            headline("UPDATE t SET a = 1 WHERE 1 = 1").as_deref(),
            Some("UPDATE whose WHERE is always true")
        );
        assert_eq!(headline("truncate t").as_deref(), Some("TRUNCATE"));
        assert_eq!(headline("drop table t").as_deref(), Some("DROP TABLE"));
    }

    #[test]
    fn a_where_that_is_not_the_statements_own_does_not_count() {
        for text in [
            "UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = 1)",
            "UPDATE t SET note = 'WHERE id = 1'",
            "UPDATE t SET note = 'it''s WHERE id = 1'",
            "UPDATE t SET a = 1 -- WHERE id = 1",
            "UPDATE t SET a = 1 /* WHERE id = 1 */",
            "UPDATE t SET \"where\" = 1",
        ] {
            asks(DatabaseDriver::PostgreSQL, text, Operation::Update, "t");
            asks(DatabaseDriver::SQLite, text, Operation::Update, "t");
        }
        asks(
            DatabaseDriver::MySQL,
            "DELETE FROM t # WHERE id = 1",
            Operation::Delete,
            "t",
        );
        asks(
            DatabaseDriver::MySQL,
            "UPDATE t SET `where` = 1",
            Operation::Update,
            "t",
        );
        asks(
            DatabaseDriver::PostgreSQL,
            "UPDATE t SET note = $$ WHERE id = 1 $$",
            Operation::Update,
            "t",
        );
        asks(
            DatabaseDriver::PostgreSQL,
            "DELETE FROM t /* a /* b */ WHERE id = 1 */",
            Operation::Delete,
            "t",
        );
        asks(
            DatabaseDriver::SqlServer,
            "UPDATE t SET [where] = 1",
            Operation::Update,
            "t",
        );
    }

    #[test]
    fn a_condition_that_is_always_true_is_no_condition() {
        for condition in [
            "1=1",
            "1 = 1",
            "TRUE",
            "true",
            "1",
            "(1 = 1)",
            "((TRUE))",
            "'a' = 'a'",
            "id = id",
            "1 = 1 AND TRUE",
            "id = 5 OR 1 = 1",
            "(id = 5 OR (1 = 1))",
        ] {
            asks(
                DatabaseDriver::MySQL,
                &format!("DELETE FROM t WHERE {condition}"),
                Operation::Delete,
                "t",
            );
            asks(
                DatabaseDriver::PostgreSQL,
                &format!("UPDATE t SET a = 1 WHERE {condition} RETURNING id"),
                Operation::Update,
                "t",
            );
        }
        asks(
            DatabaseDriver::MySQL,
            "DELETE FROM t WHERE 1 = 1 ORDER BY id",
            Operation::Delete,
            "t",
        );
    }

    #[test]
    fn a_condition_that_may_be_false_is_one() {
        for condition in [
            "1 = 1 AND id = 5",
            "1 = 0",
            "0",
            "FALSE",
            "NOT TRUE",
            "'a' = 'b'",
            "'a' = 'A'",
            "id >= id",
            "a.id = id",
            "id = ?",
            "? = ?",
            "id BETWEEN 1 AND 1",
            "active",
            "(a = 1) OR (b = 1)",
            "id IN (SELECT id FROM u WHERE 1 = 1)",
        ] {
            runs_at_once(
                DatabaseDriver::MySQL,
                &format!("DELETE FROM t WHERE {condition}"),
            );
        }
    }

    #[test]
    fn a_fixed_number_of_rows_is_not_the_whole_table() {
        runs_at_once(DatabaseDriver::MySQL, "DELETE FROM t LIMIT 10");
        runs_at_once(
            DatabaseDriver::MySQL,
            "UPDATE t SET a = 1 ORDER BY id LIMIT 10",
        );
        runs_at_once(
            DatabaseDriver::MySQL,
            "DELETE FROM t WHERE 1 = 1 ORDER BY id LIMIT 10",
        );
        runs_at_once(DatabaseDriver::SqlServer, "DELETE TOP (10) FROM t");
        runs_at_once(DatabaseDriver::SqlServer, "UPDATE TOP (10) t SET a = 1");
        asks(
            DatabaseDriver::SqlServer,
            "DELETE TOP (100) PERCENT FROM t",
            Operation::Delete,
            "t",
        );
        asks(
            DatabaseDriver::MySQL,
            "UPDATE t SET a = (SELECT b FROM u LIMIT 1)",
            Operation::Update,
            "t",
        );
    }

    #[test]
    fn a_write_over_several_tables_needs_a_where_as_well() {
        let mysql = DatabaseDriver::MySQL;
        asks(
            mysql,
            "UPDATE orders o JOIN paid p ON p.id = o.id SET o.paid = 1",
            Operation::Update,
            "orders",
        );
        asks(
            mysql,
            "DELETE o FROM orders AS o JOIN paid p ON p.id = o.id",
            Operation::Delete,
            "orders",
        );
        asks(
            mysql,
            "DELETE a, b.* FROM a JOIN b ON a.id = b.id",
            Operation::Delete,
            "a, b",
        );
        runs_at_once(
            mysql,
            "DELETE o FROM orders o JOIN paid p ON p.id = o.id WHERE p.late = 1",
        );
        let postgres = DatabaseDriver::PostgreSQL;
        asks(
            postgres,
            "UPDATE orders SET paid = true FROM paid",
            Operation::Update,
            "orders",
        );
        runs_at_once(
            postgres,
            "UPDATE orders SET paid = true FROM paid WHERE paid.id = orders.id",
        );
        asks(
            postgres,
            "DELETE FROM ONLY orders USING paid",
            Operation::Delete,
            "orders",
        );
        asks(
            DatabaseDriver::SqlServer,
            "UPDATE o SET paid = 1 FROM [dbo].[orders] o JOIN paid p ON p.id = o.id",
            Operation::Update,
            "dbo.orders",
        );
    }

    #[test]
    fn each_write_of_a_with_answers_for_itself() {
        let postgres = DatabaseDriver::PostgreSQL;
        runs_at_once(
            postgres,
            "WITH late AS (SELECT id FROM paid) DELETE FROM orders WHERE id IN (SELECT id FROM late)",
        );
        runs_at_once(
            postgres,
            "WITH gone AS (DELETE FROM orders WHERE id = 1 RETURNING *) SELECT * FROM gone",
        );
        asks(
            postgres,
            "WITH late AS (SELECT id FROM paid WHERE id = 1) DELETE FROM orders",
            Operation::Delete,
            "orders",
        );
        asks(
            postgres,
            "WITH gone AS MATERIALIZED (DELETE FROM orders RETURNING *) SELECT * FROM gone WHERE id = 1",
            Operation::Delete,
            "orders",
        );
        asks(
            postgres,
            "WITH a AS (DELETE FROM orders RETURNING *) UPDATE totals SET n = 0 WHERE id = 1",
            Operation::Delete,
            "orders",
        );
    }

    #[test]
    fn explaining_a_write_asks_only_where_it_runs() {
        let postgres = DatabaseDriver::PostgreSQL;
        runs_at_once(postgres, "EXPLAIN DELETE FROM t");
        runs_at_once(postgres, "EXPLAIN (FORMAT JSON) UPDATE t SET a = 1");
        asks(
            postgres,
            "EXPLAIN ANALYZE DELETE FROM t",
            Operation::Delete,
            "t",
        );
        asks(
            postgres,
            "EXPLAIN (ANALYZE, FORMAT JSON) UPDATE t SET a = 1",
            Operation::Update,
            "t",
        );
        asks(
            DatabaseDriver::MariaDb,
            "ANALYZE FORMAT=JSON DELETE FROM t",
            Operation::Delete,
            "t",
        );
        runs_at_once(
            DatabaseDriver::MySQL,
            "ANALYZE TABLE t UPDATE HISTOGRAM ON a",
        );
    }

    #[test]
    fn every_statement_of_a_text_is_looked_at() {
        let changes = whole_table_changes(
            DatabaseDriver::MySQL,
            "SELECT 1;\nDELETE FROM a;\nUPDATE b SET c = ';' WHERE id = 1;\nTRUNCATE d, e;",
        );
        let said: Vec<(&str, &str)> = changes
            .iter()
            .map(|change| (change.statement.as_str(), change.headline.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                ("DELETE FROM a", "DELETE without WHERE"),
                ("TRUNCATE d, e", "TRUNCATE"),
            ]
        );
        assert_eq!(changes[1].target.as_deref(), Some("d, e"));
    }

    #[test]
    fn the_body_of_a_stored_routine_is_not_run_by_creating_it() {
        runs_at_once(
            DatabaseDriver::MySQL,
            "CREATE PROCEDURE wipe() BEGIN DELETE FROM a; DELETE FROM b; END",
        );
        runs_at_once(
            DatabaseDriver::PostgreSQL,
            "CREATE FUNCTION wipe() RETURNS void AS $$ BEGIN DELETE FROM a; END $$ LANGUAGE plpgsql",
        );
        runs_at_once(
            DatabaseDriver::MySQL,
            "CREATE TABLE a (b INT REFERENCES c (id) ON DELETE CASCADE)",
        );
    }

    #[test]
    fn what_mysql_runs_inside_a_comment_is_read() {
        runs_at_once(
            DatabaseDriver::MySQL,
            "DELETE FROM t /*!50000 WHERE id = 1 */",
        );
        asks(
            DatabaseDriver::MySQL,
            "/*!50000 DELETE FROM t */",
            Operation::Delete,
            "t",
        );
        asks(
            DatabaseDriver::MySQL,
            "DELETE LOW_PRIORITY QUICK FROM t",
            Operation::Delete,
            "t",
        );
    }

    #[test]
    fn a_backslash_before_a_quote_is_read_both_ways() {
        runs_at_once(
            DatabaseDriver::MySQL,
            r"UPDATE t SET path = 'C:\\' WHERE id = 1",
        );
        runs_at_once(
            DatabaseDriver::PostgreSQL,
            r"UPDATE t SET path = 'C:\' WHERE id = 1",
        );
        asks(
            DatabaseDriver::MySQL,
            r"UPDATE t SET note = 'it\'s WHERE id = 1'",
            Operation::Update,
            "t",
        );
    }

    #[test]
    fn a_statement_with_an_open_quote_is_still_read() {
        asks(
            DatabaseDriver::PostgreSQL,
            "DELETE FROM t RETURNING 'x",
            Operation::Delete,
            "t",
        );
    }

    #[test]
    fn a_name_is_shown_as_the_statement_spells_it() {
        asks(
            DatabaseDriver::MySQL,
            "DELETE FROM `Shop`.`Order Lines`",
            Operation::Delete,
            "Shop.Order Lines",
        );
        asks(
            DatabaseDriver::PostgreSQL,
            "TRUNCATE ONLY \"Orders\" RESTART IDENTITY CASCADE",
            Operation::Truncate,
            "Orders",
        );
        asks(
            DatabaseDriver::SQLite,
            "UPDATE OR IGNORE Заказы SET a = 1",
            Operation::Update,
            "Заказы",
        );
    }

    #[test]
    fn sql_server_needs_no_semicolon_between_statements() {
        let server = DatabaseDriver::SqlServer;
        asks(
            server,
            "DELETE FROM a\nSELECT * FROM b WHERE id = 1",
            Operation::Delete,
            "a",
        );
        asks(server, "BEGIN TRAN DELETE FROM a", Operation::Delete, "a");
        runs_at_once(server, "UPDATE STATISTICS a");
        runs_at_once(server, "DELETE FROM #work");
        runs_at_once(server, "DROP TABLE #work");
        runs_at_once(server, "DELETE @rows");
        runs_at_once(server, "DELETE FROM a OUTPUT deleted.id WHERE id = 1");
    }

    #[test]
    fn a_temporary_table_is_not_asked_about() {
        runs_at_once(DatabaseDriver::MySQL, "DROP TEMPORARY TABLE work");
    }

    #[test]
    fn clickhouse_mutations_are_read() {
        let clickhouse = DatabaseDriver::ClickHouse;
        asks(
            clickhouse,
            "ALTER TABLE shop.orders DELETE WHERE 1",
            Operation::Delete,
            "shop.orders",
        );
        asks(
            clickhouse,
            "ALTER TABLE orders ON CLUSTER main UPDATE paid = 1 WHERE 1 = 1",
            Operation::Update,
            "orders",
        );
        asks(
            clickhouse,
            "ALTER TABLE orders UPDATE a = 1 WHERE id = 1, DELETE WHERE true",
            Operation::Delete,
            "orders",
        );
        asks(
            clickhouse,
            "ALTER TABLE orders DELETE WHERE true, UPDATE a = 1 WHERE id = 1",
            Operation::Delete,
            "orders",
        );
        runs_at_once(clickhouse, "ALTER TABLE orders DELETE WHERE id = 1");
        runs_at_once(
            clickhouse,
            "ALTER TABLE orders UPDATE paid = 1 WHERE id = 1",
        );
        asks(
            clickhouse,
            "TRUNCATE ALL TABLES FROM shop",
            Operation::Truncate,
            "shop",
        );
    }

    #[test]
    fn a_server_that_demands_a_condition_is_left_to_refuse() {
        let cassandra = DatabaseDriver::Cassandra;
        runs_at_once(cassandra, "DELETE FROM shop.orders");
        runs_at_once(cassandra, "UPDATE shop.orders SET paid = true");
        asks(
            cassandra,
            "TRUNCATE shop.orders",
            Operation::Truncate,
            "shop.orders",
        );
        asks(
            cassandra,
            "DROP KEYSPACE shop",
            Operation::DropSchema,
            "shop",
        );
        runs_at_once(DatabaseDriver::DynamoDb, "DELETE FROM \"orders\"");
        asks(
            DatabaseDriver::InfluxDb,
            "DROP MEASUREMENT cpu",
            Operation::DropTable,
            "cpu",
        );
    }

    #[test]
    fn mongo_commands_with_an_empty_filter_are_found() {
        let mongo = DatabaseDriver::MongoDB;
        asks(mongo, "db.users.deleteMany({})", Operation::Delete, "users");
        asks(mongo, "db.users.deleteMany()", Operation::Delete, "users");
        asks(
            mongo,
            "db.users.updateMany({}, { $set: { a: 1 } });",
            Operation::Update,
            "users",
        );
        asks(mongo, "db.users.drop()", Operation::DropTable, "users");
        asks(
            mongo,
            "db.users.bulkWrite([{ deleteMany: { filter: {} } }])",
            Operation::Delete,
            "users",
        );
        for text in [
            "db.users.deleteMany({ active: false })",
            "db.users.updateMany({ a: 1 }, { $set: { a: 2 } })",
            "db.users.deleteOne({})",
            "db.users.find({})",
            "db.users.bulkWrite([{ deleteOne: { filter: {} } }])",
            "not a command",
        ] {
            runs_at_once(mongo, text);
        }
    }

    #[test]
    fn redis_flushes_are_found() {
        let redis = DatabaseDriver::Redis;
        asks(redis, "FLUSHDB", Operation::Truncate, "");
        asks(redis, "flushall async", Operation::Truncate, "");
        runs_at_once(redis, "DEL FLUSHALL");
        runs_at_once(redis, "GET key");
    }

    #[test]
    fn search_requests_over_a_whole_index_are_found() {
        for driver in [DatabaseDriver::Elasticsearch, DatabaseDriver::OpenSearch] {
            asks(driver, "DELETE /orders", Operation::DropTable, "orders");
            asks(
                driver,
                "POST /orders/_delete_by_query\n{\"query\": {\"match_all\": {}}}",
                Operation::Delete,
                "orders",
            );
            asks(
                driver,
                "POST /orders/_update_by_query",
                Operation::Update,
                "orders",
            );
            for text in [
                "DELETE /orders/_doc/1",
                "POST /orders/_delete_by_query\n{\"query\": {\"term\": {\"id\": 1}}}",
                "POST /orders/_delete_by_query?q=id:1",
                "GET /orders/_search",
            ] {
                runs_at_once(driver, text);
            }
        }
    }

    #[test]
    fn cypher_that_changes_everything_it_matches_is_found() {
        let neo4j = DatabaseDriver::Neo4j;
        asks(neo4j, "MATCH (n) DETACH DELETE n", Operation::Delete, "");
        asks(
            neo4j,
            "MATCH (n:Person) CALL (n) { DETACH DELETE n } IN TRANSACTIONS OF 1000 ROWS",
            Operation::Delete,
            "",
        );
        asks(
            neo4j,
            "MATCH (n:Person) SET n.seen = true",
            Operation::Update,
            "",
        );
        asks(neo4j, "DROP DATABASE shop", Operation::DropDatabase, "");
        for text in [
            "MATCH (n:Person {id: 1}) DETACH DELETE n",
            "MATCH (n:Person) WHERE n.id = 1 DELETE n",
            "MATCH (n) WITH n LIMIT 10 DELETE n",
            "MERGE (n:Person) ON MATCH SET n.seen = true",
            "CREATE (n:Person) SET n.id = 1",
            "MATCH (n) RETURN n.set",
        ] {
            runs_at_once(neo4j, text);
        }
    }

    #[test]
    fn a_key_value_store_has_no_statements() {
        runs_at_once(DatabaseDriver::Aerospike, "DELETE FROM t");
    }
}
