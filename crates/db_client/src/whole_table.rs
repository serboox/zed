use std::collections::HashMap;

use crate::connection::DatabaseDriver;
use crate::dialect::QueryLanguage;
use crate::mongo_provider::{BulkWriteOp, MongoStatement, parse_mongo_shell_statement};
use crate::read_only::{
    Language, Reading, alternative_quoted, dollar_quote, opens_a_line_comment,
    opens_an_alternative_quote, quoted, readings,
};
use crate::redis_provider::command_arguments;
use crate::{elasticsearch, etcd, neo4j, surrealql};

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
        QueryLanguage::SurrealQl => return surrealql::whole_table_changes(text),
        QueryLanguage::EtcdCommands => return etcd::whole_table_changes(text),
        QueryLanguage::KeyValue | QueryLanguage::TopicSelect => return Vec::new(),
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
    let command = command_arguments(text).ok()?.into_iter().next()?;
    if command.eq_ignore_ascii_case(b"FLUSHALL") {
        Some("FLUSHALL of every database")
    } else if command.eq_ignore_ascii_case(b"FLUSHDB") {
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
            DatabaseDriver::MySQL
            | DatabaseDriver::MariaDb
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore => Language::MySql,
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift => Language::Postgres,
            // SQLite reads quotes, brackets and comments the way SQL Server does.
            DatabaseDriver::SQLite | DatabaseDriver::SqlServer => Language::Sqlite,
            DatabaseDriver::ClickHouse => Language::ClickHouse,
            DatabaseDriver::Cassandra => Language::Cql,
            DatabaseDriver::Trino => Language::Trino,
            DatabaseDriver::DynamoDb => Language::PartiQl,
            DatabaseDriver::InfluxDb => Language::InfluxDb,
            DatabaseDriver::Snowflake => Language::Snowflake,
            DatabaseDriver::BigQuery => Language::BigQuery,
            DatabaseDriver::Databricks => Language::Databricks,
            DatabaseDriver::Oracle => Language::Oracle,
            DatabaseDriver::SapHana => Language::SapHana,
            DatabaseDriver::DuckDb => Language::DuckDb,
            DatabaseDriver::Couchbase => Language::SqlPlusPlus,
            DatabaseDriver::Redis
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Etcd
            | DatabaseDriver::SurrealDb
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
        self.is_sql_server
            || matches!(
                self.language,
                Language::Postgres | Language::DuckDb | Language::Databricks
            )
    }

    fn is_in_a_word(self, character: char) -> bool {
        character.is_alphanumeric()
            || character == '_'
            || (character == '$'
                && matches!(
                    self.language,
                    Language::MySql
                        | Language::Postgres
                        | Language::ClickHouse
                        | Language::Oracle
                        | Language::SapHana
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
    /// How far after a `(` the `)` that closes it stands.
    closes_after: Option<usize>,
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
        .map(|reading| {
            let (mut tokens, is_whole) = tokens_of(&characters, dialect, *reading);
            match_parentheses(&mut tokens);
            (tokens, is_whole)
        })
        .collect::<Vec<_>>();
    let any_is_whole = readings.iter().any(|(_, is_whole)| *is_whole);
    readings
        .into_iter()
        .filter(|(_, is_whole)| *is_whole || !any_is_whole)
        .map(|(tokens, _)| changes_in_tokens(&characters, &tokens, dialect))
        .find(|changes| !changes.is_empty())
        .unwrap_or_default()
}

/// Pairs the parentheses once for all who skip over them, so that no reader of a
/// deeply nested statement has to count them again at every level.
fn match_parentheses(tokens: &mut [Token]) {
    let mut open = Vec::new();
    let mut pairs = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Symbol('(') => open.push(index),
            TokenKind::Symbol(')') => pairs.extend(open.pop().map(|opening| (opening, index))),
            TokenKind::Symbol(';') => open.clear(),
            _ => {}
        }
    }
    for (opening, closing) in pairs {
        if let Some(token) = tokens.get_mut(opening) {
            token.closes_after = Some(closing - opening);
        }
    }
}

fn changes_in_tokens(
    characters: &[char],
    tokens: &[Token],
    dialect: Dialect,
) -> Vec<WholeTableChange> {
    let mut changes = Vec::new();
    let mut is_in_a_stored_body = false;
    for tokens in tokens.split(|token| token.is_symbol(';')) {
        let statements = if dialect.is_sql_server {
            sql_server_statements(tokens, &mut is_in_a_stored_body)
        } else if opens_a_stored_body(tokens) {
            break;
        } else {
            vec![tokens]
        };
        for statement in statements {
            for (shown, found) in changes_in_statement(statement, dialect) {
                let (Some(first), Some(last)) = (shown.first(), shown.last()) else {
                    continue;
                };
                changes.push(WholeTableChange {
                    operation: found.operation,
                    headline: found.headline,
                    target: found.target,
                    statement: characters
                        .get(first.start..last.end)
                        .unwrap_or_default()
                        .iter()
                        .collect(),
                });
            }
        }
    }
    changes
}

/// The `;` after such a statement's `BEGIN` separate the lines of its body, which
/// creating it does not run.
fn opens_a_stored_body(statement: &[Token]) -> bool {
    let begins_with = |words: &[&str]| statement.first().is_some_and(|first| first.is_any(words));
    // The declarations of a package of Oracle come before its first `BEGIN`.
    if begins_with(&["CREATE"]) && statement.iter().take(5).any(|token| token.is("PACKAGE")) {
        return true;
    }
    begins_with(&["CREATE", "ALTER"])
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
                closes_after: None,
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
            let opens_an_escaped_string = matches!(language, Language::Postgres | Language::DuckDb)
                && at(index) == Some('\'')
                && text.eq_ignore_ascii_case("E");
            let is_an_alternative = opens_an_alternative_quote(&text, at(index), language);
            if opens_an_escaped_string || is_an_alternative {
                let read = if is_an_alternative {
                    alternative_quoted(characters, index)
                } else {
                    quoted(characters, index, '\'', true)
                };
                let Some((text, end)) = read else {
                    return (tokens, false);
                };
                index = end;
                tokens.push(Token {
                    kind: TokenKind::Text,
                    text,
                    start,
                    end,
                    closes_after: None,
                });
                continue;
            }
            tokens.push(Token {
                kind: TokenKind::Word,
                text,
                start,
                end: index,
                closes_after: None,
            });
            continue;
        }
        let quote = match character {
            '\'' => Some((TokenKind::Text, '\'', reading.escapes_in_strings)),
            '"' => Some((TokenKind::Name, '"', reading.escapes_in_double_quotes)),
            '`' => Some((
                TokenKind::Name,
                '`',
                matches!(
                    language,
                    Language::ClickHouse | Language::BigQuery | Language::SqlPlusPlus
                ),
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
                closes_after: None,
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
                closes_after: None,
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
/// before. Nearly all are reserved, so a name spelled like one stands in brackets.
const SQL_SERVER_STARTERS: &[&str] = &[
    "ALTER",
    "BACKUP",
    "BEGIN",
    "BREAK",
    "CLOSE",
    "COMMIT",
    "CONTINUE",
    "CREATE",
    "DBCC",
    "DEALLOCATE",
    "DECLARE",
    "DELETE",
    "DENY",
    "DROP",
    "ELSE",
    "END",
    "EXEC",
    "EXECUTE",
    "FETCH",
    "GO",
    "GOTO",
    "GRANT",
    "IF",
    "INSERT",
    "KILL",
    "MERGE",
    "OPEN",
    "PRINT",
    "RAISERROR",
    "RESTORE",
    "RETURN",
    "REVOKE",
    "ROLLBACK",
    "SAVE",
    "SELECT",
    "SET",
    "TRUNCATE",
    "UPDATE",
    "USE",
    "WAITFOR",
    "WHILE",
    "WITH",
];

/// Cuts a text without `;` into its statements. The body of a stored routine goes
/// on to the end of the batch, and creating the routine does not run it.
fn sql_server_statements<'a>(
    tokens: &'a [Token],
    is_in_a_stored_body: &mut bool,
) -> Vec<&'a [Token]> {
    // The server is only asked for the plan of what follows.
    if tokens.first().is_some_and(|first| first.is("EXPLAIN")) {
        return Vec::new();
    }
    let mut statements = Vec::new();
    let mut start = 0;
    let mut starter: Option<&Token> = None;
    let mut awaits_its_verb = false;
    let mut awaits_its_set = false;
    let mut open_cases = 0usize;
    for (index, token) in at_top_level(tokens) {
        if *is_in_a_stored_body {
            if token.is("GO") {
                *is_in_a_stored_body = false;
                start = index;
                starter = Some(token);
            }
            continue;
        }
        if token.is("CASE") {
            open_cases += 1;
            continue;
        }
        if open_cases > 0 {
            if token.is("END") {
                open_cases -= 1;
            }
            continue;
        }
        if awaits_its_set && token.is("SET") {
            awaits_its_set = false;
            continue;
        }
        if !begins_a_sql_server_statement(tokens, index, starter) {
            continue;
        }
        awaits_its_set = token.is("UPDATE")
            && !tokens
                .get(index + 1)
                .is_some_and(|next| next.is("STATISTICS"));
        if awaits_its_verb && token.is_any(&["SELECT", "INSERT", "UPDATE", "DELETE", "MERGE"]) {
            awaits_its_verb = false;
            starter = Some(token);
            continue;
        }
        statements.push(tokens.get(start..index).unwrap_or_default());
        start = index;
        starter = Some(token);
        awaits_its_verb = token.is("WITH");
        *is_in_a_stored_body = begins_a_routine(tokens.get(index..).unwrap_or_default());
    }
    if !*is_in_a_stored_body {
        statements.push(tokens.get(start..).unwrap_or_default());
    }
    statements
}

fn begins_a_routine(tokens: &[Token]) -> bool {
    let kind = match tokens {
        [create, or, alter, kind, ..]
            if create.is("CREATE") && or.is("OR") && alter.is("ALTER") =>
        {
            kind
        }
        [verb, kind, ..] if verb.is_any(&["CREATE", "ALTER"]) => kind,
        _ => return false,
    };
    kind.is_any(&["PROC", "PROCEDURE", "FUNCTION", "TRIGGER"])
}

/// Whether the word at `index` begins a statement, and is not a part of the one
/// that `starter` began: `ON DELETE CASCADE`, `FOR UPDATE`, `GRANT DELETE`.
fn begins_a_sql_server_statement(tokens: &[Token], index: usize, starter: Option<&Token>) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    if !token.is_any(SQL_SERVER_STARTERS) {
        return false;
    }
    let previous = index
        .checked_sub(1)
        .and_then(|previous| tokens.get(previous));
    let next = tokens.get(index + 1);
    let next_is = |word: &str| next.is_some_and(|next| next.is(word));
    let next_opens = next.is_some_and(|next| next.is_symbol('('));
    let second_opens = tokens
        .get(index + 2)
        .is_some_and(|second| second.is_symbol('('));
    let is_part_of_another = if token.is("SET") {
        // `ON DELETE SET NULL` and `THEN UPDATE SET`
        previous.is_some_and(|previous| previous.is_any(&["UPDATE", "DELETE"]))
    } else if token.is("WITH") {
        // Anything but `WITH name AS (` and `WITH name (column) AS (` is a hint
        // or an option.
        next_opens || !(second_opens || tokens.get(index + 2).is_some_and(|second| second.is("AS")))
    } else if token.is("IF") {
        // `DROP TABLE IF EXISTS name`
        next_is("EXISTS") && !second_opens
    } else if token.is("UPDATE") {
        // `IF UPDATE(column)` in a trigger
        next_opens
    } else if token.is("MERGE") {
        // `INNER MERGE JOIN`
        next_is("JOIN")
    } else {
        false
    };
    if is_part_of_another {
        return false;
    }
    let Some(previous) = previous else {
        return true;
    };
    match previous.kind {
        // A label ends with a colon.
        TokenKind::Symbol(symbol) => matches!(symbol, ')' | ':'),
        // `SET NOCOUNT ON` is over with its `ON`.
        TokenKind::Word if previous.is("ON") => starter.is_some_and(|starter| starter.is("SET")),
        TokenKind::Word => !previous.is_any(&[
            "ON", "AFTER", "OF", "FOR", "THEN", "AS", "GRANT", "DENY", "REVOKE",
        ]),
        TokenKind::Name | TokenKind::Text => true,
    }
}

/// The changes a statement makes, each with the part of it to show. A statement
/// nested in another is put aside instead of being gone into at once, since the
/// nesting may be deeper than the stack.
fn changes_in_statement(statement: &[Token], dialect: Dialect) -> Vec<(&[Token], Found)> {
    let mut changes = Vec::new();
    // What to show for a statement, where that is more than the statement itself.
    let mut pending = vec![(Some(statement), statement)];
    while let Some((shown, tokens)) = pending.pop() {
        let Some(first) = tokens.first() else {
            continue;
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
                pending.push((shown, rest_from(verb)));
            }
        } else if dialect.language == Language::MySql && first.is_any(&["PROFILE", "BATCH"]) {
            // SingleStore runs what it profiles, and TiDB runs in pieces what stands
            // behind `BATCH ON id LIMIT 1000`.
            let verb = at_top_level(tokens)
                .find(|(_, token)| token.is_any(&["UPDATE", "DELETE", "WITH"]))
                .map(|(index, _)| index);
            if let Some(verb) = verb {
                pending.push((shown, rest_from(verb)));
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
                pending.push((shown, rest_from(verb)));
            }
        } else if first.is("WITH") {
            let (bodies, verb) = parts_of_with(tokens);
            if let Some(verb) = verb {
                pending.push((shown, rest_from(verb)));
            }
            pending.extend(bodies.into_iter().rev().map(|body| (None, body)));
        } else if first.is("ALTER") && dialect.language == Language::ClickHouse {
            let mutations = mutations_of(tokens);
            let is_the_only_one = mutations.len() == 1;
            changes.extend(mutations.into_iter().map(|(command, found)| {
                let shown = shown.filter(|_| is_the_only_one).unwrap_or(command);
                (shown, found)
            }));
        } else {
            let found = if first.is("UPDATE") {
                update(tokens, dialect)
            } else if first.is("DELETE") {
                delete(tokens, dialect)
            } else if first.is("TRUNCATE") {
                truncate(tokens, dialect)
            } else if first.is("DROP") {
                drop_of(tokens, dialect)
            } else {
                None
            };
            changes.extend(found.map(|found| (shown.unwrap_or(tokens), found)));
        }
    }
    changes
}

/// `WITH name AS (...) ...`: what stands in the parentheses, which in PostgreSQL may
/// be writes, each in need of a condition of its own, and where the statement after
/// them begins.
fn parts_of_with(tokens: &[Token]) -> (Vec<&[Token]>, Option<usize>) {
    let mut bodies = Vec::new();
    let mut verb = None;
    for (index, token) in at_top_level(tokens) {
        let next = tokens.get(index + 1);
        if token.is_any(&["AS", "MATERIALIZED"])
            && let Some(length) = next.and_then(|next| next.closes_after)
        {
            let body = tokens.get(index + 2..index + 1 + length);
            bodies.push(body.unwrap_or_default());
        } else if index > 0
            && token.is_any(&[
                "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "VALUES",
            ])
            && !next.is_some_and(|next| next.is("AS"))
        {
            verb = Some(index);
            break;
        }
    }
    (bodies, verb)
}

/// The tokens outside parentheses, and not the parentheses.
fn at_top_level(tokens: &[Token]) -> impl Iterator<Item = (usize, &Token)> {
    let mut next = 0;
    std::iter::from_fn(move || {
        loop {
            let index = next;
            let token = tokens.get(index)?;
            next += 1;
            match token.kind {
                TokenKind::Symbol('(') => next = after_parentheses(tokens, index),
                TokenKind::Symbol(')') => {}
                _ => return Some((index, token)),
            }
        }
    })
}

/// The index after the `)` that closes the `(` at `opening`, or after the last token
/// where it is left open.
fn after_parentheses(tokens: &[Token], opening: usize) -> usize {
    tokens
        .get(opening)
        .and_then(|token| token.closes_after)
        .map_or(tokens.len(), |length| opening + length + 1)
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
            ]) || token.is_symbol(',')
        })
        .map_or(condition.len(), |(index, _)| index);
    is_always_true(condition.get(..end).unwrap_or_default()).then_some("whose WHERE is always true")
}

/// Goes over the condition once and keeps the parentheses it is in on a stack of its
/// own: they may be nested deeper than the calls of a program can be.
fn is_always_true(condition: &[Token]) -> bool {
    struct Level {
        end: usize,
        operand_start: usize,
        /// What the parentheses that make up the operand came to.
        operand: Option<bool>,
        every_requirement: bool,
        some_alternative: bool,
    }

    impl Level {
        fn new(start: usize, end: usize) -> Self {
            Self {
                end,
                operand_start: start,
                operand: None,
                every_requirement: true,
                some_alternative: false,
            }
        }

        fn end_operand(&mut self, condition: &[Token], index: usize) {
            let is_true = self.operand.take().unwrap_or_else(|| {
                let operand = condition.get(self.operand_start..index);
                is_a_true_comparison(operand.unwrap_or_default())
            });
            self.every_requirement &= is_true;
            self.operand_start = index + 1;
        }

        fn end_alternative(&mut self) {
            self.some_alternative |= self.every_requirement;
            self.every_requirement = true;
        }
    }

    let joins = |token: &Token| token.is_any(&["AND", "OR"]);
    let mut level = Level::new(0, condition.len());
    let mut outer_levels: Vec<Level> = Vec::new();
    let mut index = 0;
    loop {
        if index >= level.end {
            level.end_operand(condition, level.end);
            level.end_alternative();
            let Some(outer) = outer_levels.pop() else {
                return level.some_alternative;
            };
            index = level.end + 1;
            let is_true = level.some_alternative;
            level = outer;
            level.operand = Some(is_true);
            continue;
        }
        let Some(token) = condition.get(index) else {
            return false;
        };
        if joins(token) {
            level.end_operand(condition, index);
            if token.is("OR") {
                level.end_alternative();
            }
            index += 1;
        } else if token.is_symbol('(') {
            let after = after_parentheses(condition, index).min(level.end);
            let is_the_operand = index == level.operand_start
                && token.closes_after.is_some()
                && (after == level.end || condition.get(after).is_some_and(joins));
            if is_the_operand {
                outer_levels.push(level);
                level = Level::new(index + 1, after - 1);
                index += 1;
            } else {
                index = after;
            }
        } else {
            index += 1;
        }
    }
}

fn is_a_true_comparison(condition: &[Token]) -> bool {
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
        Some(token) if token.is_symbol('(') => after_parentheses(tokens, index + 1),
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

/// `names` with the table in place of a name that the statement gave it as an alias.
fn tables_behind(tokens: &[Token], names: Vec<String>) -> Vec<String> {
    let mut tables: HashMap<String, String> = HashMap::new();
    for (index, token) in at_top_level(tokens) {
        if !token.is_any(&["UPDATE", "FROM", "JOIN", "USING"]) && !token.is_symbol(',') {
            continue;
        }
        let table_start = skip_words(tokens, index + 1, &["ONLY", "LOW_PRIORITY", "IGNORE"]);
        let Some((table, after)) = name_at(tokens, table_start) else {
            continue;
        };
        let alias = tokens.get(skip_words(tokens, after, &["AS"]));
        if let Some(alias) =
            alias.filter(|alias| matches!(alias.kind, TokenKind::Word | TokenKind::Name))
        {
            tables
                .entry(alias.text.to_ascii_lowercase())
                .or_insert(table);
        }
    }
    names
        .into_iter()
        .map(|name| match tables.get(&name.to_ascii_lowercase()) {
            Some(table) => table.clone(),
            None => name,
        })
        .collect()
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
    if dialect.requires_a_condition()
        || !has_at_top_level(tokens, "SET")
        || names_its_records(tokens, dialect)
    {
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
    let tables = tables_behind(tokens, names_at(tokens, index));
    change(
        Operation::Update,
        format!("UPDATE {reason}"),
        tables,
        dialect,
    )
}

/// SQL++ takes documents by their keys: `DELETE FROM t USE KEYS "a"`.
fn names_its_records(tokens: &[Token], dialect: Dialect) -> bool {
    dialect.language == Language::SqlPlusPlus
        && has_at_top_level(tokens, "USE")
        && has_at_top_level(tokens, "KEYS")
}

fn delete(tokens: &[Token], dialect: Dialect) -> Option<Found> {
    if dialect.requires_a_condition() || names_its_records(tokens, dialect) {
        return None;
    }
    let index = skip_words(tokens, 1, &["LOW_PRIORITY", "QUICK", "IGNORE"]);
    let (index, takes_a_number_of_rows) = skip_top(tokens, index);
    if takes_a_number_of_rows {
        return None;
    }
    let index = skip_words(tokens, index, &["FROM", "ONLY"]);
    let reason = missing_condition(tokens.get(1..).unwrap_or_default())?;
    let tables = tables_behind(tokens, names_at(tokens, index));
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
    // Only QuestDB of its family has it.
    if dialect.language == Language::Postgres && tokens.get(1).is_some_and(|token| token.is("ALL"))
    {
        return Some(Found {
            operation: Operation::DropDatabase,
            headline: "DROP ALL TABLES".to_string(),
            target: None,
        });
    }
    let index = skip_words(
        tokens,
        1,
        &["FOREIGN", "EXTERNAL", "DYNAMIC", "HYBRID", "ICEBERG"],
    );
    let verb = tokens.first()?;
    let kind = tokens.get(index)?;
    let operation = if kind.is_any(&[
        "TABLE",
        "TABLES",
        "COLUMNFAMILY",
        "MEASUREMENT",
        "COLLECTION",
    ]) {
        Operation::DropTable
    } else if kind.is_any(&["DATABASE", "CATALOG", "BUCKET", "NAMESPACE"]) {
        Operation::DropDatabase
    } else if kind.is_any(&["SCHEMA", "KEYSPACE", "SCOPE"]) {
        Operation::DropSchema
    } else {
        return None;
    };
    let headline = format!("{} {}", verb.text, kind.text).to_uppercase();
    let index = skip_words(tokens, index + 1, &["IF", "EXISTS"]);
    change(operation, headline, names_at(tokens, index), dialect)
}

/// ClickHouse writes them as `ALTER TABLE t DELETE WHERE ...` and `ALTER TABLE t
/// UPDATE a = 1 WHERE ...`, several to a statement if need be.
fn mutations_of(tokens: &[Token]) -> Vec<(&[Token], Found)> {
    if !tokens.get(1).is_some_and(|token| token.is("TABLE")) {
        return Vec::new();
    }
    let Some((table, after_name)) = name_at(tokens, skip_words(tokens, 2, &["IF", "EXISTS"]))
    else {
        return Vec::new();
    };
    let mut first_command = after_name;
    if tokens.get(after_name).is_some_and(|token| token.is("ON")) {
        // ON CLUSTER name
        first_command = after_name + 3;
    }
    let starts: Vec<usize> = at_top_level(tokens)
        .filter(|(index, token)| {
            let begins_a_command = *index == first_command
                || (*index > first_command
                    && index
                        .checked_sub(1)
                        .and_then(|previous| tokens.get(previous))
                        .is_some_and(|previous| previous.is_symbol(',')));
            begins_a_command && token.is_any(&["DELETE", "UPDATE"])
        })
        .map(|(index, _)| index)
        .collect();
    let ends = starts
        .iter()
        .skip(1)
        .map(|next| next - 1)
        .chain([tokens.len()]);
    starts
        .iter()
        .zip(ends)
        .filter_map(|(start, end)| {
            let command = tokens.get(*start..end)?;
            let (verb, rest) = command.split_first()?;
            let (operation, verb) = if verb.is("DELETE") {
                (Operation::Delete, "DELETE")
            } else {
                (Operation::Update, "UPDATE")
            };
            let reason = missing_condition(rest)?;
            let found = Found {
                operation,
                headline: format!("ALTER TABLE ... {verb} {reason}"),
                target: Some(table.clone()),
            };
            Some((command, found))
        })
        .collect()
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
        DatabaseDriver::TiDb,
        DatabaseDriver::StarRocks,
        DatabaseDriver::Doris,
        DatabaseDriver::SingleStore,
        DatabaseDriver::TimescaleDb,
        DatabaseDriver::YugabyteDb,
        DatabaseDriver::Greenplum,
        DatabaseDriver::QuestDb,
        DatabaseDriver::Redshift,
        DatabaseDriver::Databricks,
        DatabaseDriver::SapHana,
        DatabaseDriver::Oracle,
        DatabaseDriver::DuckDb,
        DatabaseDriver::Couchbase,
    ];

    #[test]
    fn dropping_all_tables_of_questdb_at_once_is_asked_about() {
        asks(
            DatabaseDriver::QuestDb,
            "DROP ALL TABLES;",
            Operation::DropDatabase,
            "",
        );
        runs_at_once(
            DatabaseDriver::QuestDb,
            "ALTER TABLE t DROP PARTITION LIST '2026-01-01'",
        );
    }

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
    fn a_write_run_by_another_word_is_found() {
        asks(
            DatabaseDriver::SingleStore,
            "PROFILE DELETE FROM t",
            Operation::Delete,
            "t",
        );
        asks(
            DatabaseDriver::TiDb,
            "BATCH ON id LIMIT 1000 DELETE FROM t WHERE TRUE",
            Operation::Delete,
            "t",
        );
        runs_at_once(DatabaseDriver::SingleStore, "PROFILE SELECT * FROM t");
        runs_at_once(
            DatabaseDriver::TiDb,
            "BATCH ON id LIMIT 1000 DELETE FROM t WHERE a = 1",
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
    fn sql_server_statements_are_found_behind_any_other() {
        let server = DatabaseDriver::SqlServer;
        for before in [
            "SELECT 1",
            "SELECT a FROM u WHERE id = 1",
            "DECLARE @a INT = 1",
            "IF EXISTS (SELECT 1 FROM x)",
            "IF NOT EXISTS (SELECT 1 FROM x) PRINT 'none' ELSE",
            "IF @a = 1",
            "BEGIN",
            "BEGIN TRY",
            "WHILE @a < 3",
            "SET NOCOUNT ON",
            "EXEC refresh @day = 1",
            "UPDATE STATISTICS u SET NOCOUNT ON",
            "UPDATE u SET a = 1 WHERE id = 1 SET NOCOUNT ON",
            "INSERT INTO log SELECT * FROM x WHERE id = 1",
            "UPDATE u SET a = CASE WHEN b = 1 THEN 1 ELSE 2 END WHERE id = 1",
            "CREATE TABLE u (id INT) ON [PRIMARY]",
            "ALTER TABLE u ADD FOREIGN KEY (a) REFERENCES v (a) ON DELETE SET NULL",
            "CREATE PROCEDURE wipe AS DELETE FROM u; DELETE FROM v\nGO",
            "again:",
        ] {
            for after in ["", " END", " SELECT * FROM u WHERE id = 1", "\nGO"] {
                let text = format!("{before} DELETE FROM t{after}");
                asks(server, &text, Operation::Delete, "t");
                runs_at_once(
                    server,
                    &format!("{before} DELETE FROM t WHERE id = 1{after}"),
                );
            }
        }
        let changes = whole_table_changes(
            server,
            "BEGIN DELETE FROM a IF @b = 1 UPDATE b SET c = 1 ELSE DROP TABLE IF EXISTS d END",
        );
        let statements: Vec<&str> = changes
            .iter()
            .map(|change| change.statement.as_str())
            .collect();
        assert_eq!(
            statements,
            [
                "DELETE FROM a",
                "UPDATE b SET c = 1",
                "DROP TABLE IF EXISTS d"
            ]
        );
        asks(
            server,
            "SELECT 1; WITH late AS (SELECT id FROM t WHERE id = 1) UPDATE t SET a = 1",
            Operation::Update,
            "t",
        );
    }

    #[test]
    fn a_sql_server_statement_is_not_begun_by_a_part_of_another() {
        for text in [
            "CREATE TABLE a (b INT REFERENCES c (id) ON DELETE CASCADE ON UPDATE CASCADE)",
            "ALTER TABLE a ADD FOREIGN KEY (b) REFERENCES c (id) ON DELETE CASCADE ON UPDATE SET NULL",
            "ALTER TABLE a ADD FOREIGN KEY (b) REFERENCES c (id) ON DELETE SET NULL ON UPDATE CASCADE",
            "SELECT * FROM a FOR UPDATE",
            "DECLARE c CURSOR FOR SELECT a FROM t FOR UPDATE OF a",
            "CREATE TRIGGER x ON a AFTER INSERT, DELETE AS DELETE FROM log",
            "CREATE OR ALTER TRIGGER x ON a INSTEAD OF DELETE AS IF UPDATE(b) DELETE FROM log",
            "CREATE PROC wipe AS BEGIN DELETE FROM a; DELETE FROM b END",
            "GRANT SELECT, DELETE ON a TO b",
            "DENY DELETE ON a TO b",
            "REVOKE UPDATE ON a FROM b",
            "MERGE a USING b ON a.id = b.id WHEN MATCHED THEN DELETE",
            "MERGE a USING b ON a.id = b.id WHEN MATCHED THEN UPDATE SET c = 1;",
            "SELECT [delete], a.[update], @delete FROM [truncate]",
            "SELECT 1 AS [delete]",
            "UPDATE a SET b = 1 FROM a INNER MERGE JOIN c ON a.id = c.id WHERE c.id = 1",
            "DELETE FROM a WITH (TABLOCK) WHERE id = 1",
            "EXPLAIN DELETE FROM a",
        ] {
            runs_at_once(DatabaseDriver::SqlServer, text);
        }
    }

    /// The question is worked out on the thread that draws, so none of these may
    /// take a time that grows with the square of the length.
    #[test]
    fn a_long_script_is_read_in_reasonable_time() {
        const LENGTH: usize = 1_000_000;
        let nested = |open: &str, inner: &str, close: &str| {
            let levels = LENGTH / (open.len() + close.len());
            format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
        };
        let repeated = |part: &str| part.repeat(LENGTH / part.len());
        let server = DatabaseDriver::SqlServer;
        let mysql = DatabaseDriver::MySQL;
        let postgres = DatabaseDriver::PostgreSQL;
        let clickhouse = DatabaseDriver::ClickHouse;
        let neo4j = DatabaseDriver::Neo4j;
        for (driver, text, expected) in [
            (
                neo4j,
                format!("MATCH (n) WHERE {} DELETE n", nested("(", "n.id = 1", ")")),
                Some(0),
            ),
            (
                neo4j,
                format!("MATCH (n) WHERE {} true DELETE n", repeated("n.id = 1 OR ")),
                Some(1),
            ),
            (
                neo4j,
                format!("{} DELETE n", repeated("MATCH (n)-->(m) WITH m AS n ")),
                Some(1),
            ),
            (
                mysql,
                format!("DELETE FROM t WHERE {}", nested("(", "1 = 1", ")")),
                Some(1),
            ),
            (
                mysql,
                format!("DELETE FROM t WHERE {}", nested("(", "id = 1", ")")),
                Some(0),
            ),
            (
                mysql,
                format!(
                    "DELETE FROM t WHERE {}",
                    nested("(a = 1 OR (", "b = 1", "))")
                ),
                Some(0),
            ),
            (
                mysql,
                format!("DELETE FROM t WHERE {}", nested("f(", "id", ")")),
                Some(0),
            ),
            (
                mysql,
                format!("DELETE FROM t WHERE {} id = 1", repeated("(a = 1) AND ")),
                Some(0),
            ),
            (
                mysql,
                format!("DELETE FROM t WHERE {}", repeated("(")),
                None,
            ),
            (
                mysql,
                format!("DELETE {} x FROM t", repeated("a, ")),
                Some(1),
            ),
            (mysql, repeated("DELETE FROM t WHERE id = 1;"), Some(0)),
            (
                postgres,
                nested("WITH a AS (", "DELETE FROM t", ") DELETE FROM t"),
                None,
            ),
            (
                postgres,
                format!("WITH {} SELECT 1", repeated("a AS (DELETE FROM t), ")),
                None,
            ),
            (server, repeated("DELETE FROM t "), None),
            (
                server,
                repeated("IF @a = 1 DELETE FROM t WHERE id = 1 "),
                Some(0),
            ),
            (server, repeated("SELECT CASE "), Some(0)),
            (server, repeated("WITH a AS (SELECT 1) "), Some(0)),
            (
                clickhouse,
                format!(
                    "ALTER TABLE t {} DELETE WHERE 1",
                    repeated("DELETE WHERE 1, ")
                ),
                None,
            ),
        ] {
            let start = std::time::Instant::now();
            let changes = whole_table_changes(driver, &text);
            let shown: usize = changes.iter().map(|change| change.statement.len()).sum();
            let beginning: String = text.chars().take(60).collect();
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "{driver}: {beginning}: {:?}",
                start.elapsed()
            );
            assert!(shown <= 2 * text.len(), "{driver}: {beginning}: {shown}");
            if let Some(expected) = expected {
                assert_eq!(changes.len(), expected, "{driver}: {beginning}");
            }
        }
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
    fn a_change_inside_a_block_is_found_and_a_string_hides_none() {
        let oracle = DatabaseDriver::Oracle;
        asks(
            oracle,
            "BEGIN UPDATE t SET a = q'[it's; WHERE]'; END;",
            Operation::Update,
            "t",
        );
        runs_at_once(oracle, "DELETE FROM t WHERE a = q'{it's}'");
        runs_at_once(
            oracle,
            "CREATE OR REPLACE PACKAGE BODY k IS a NUMBER; PROCEDURE p IS BEGIN DELETE FROM t; \
             END; END;",
        );
        asks(
            DatabaseDriver::SapHana,
            "DO BEGIN x = 1; DELETE FROM t; END;",
            Operation::Delete,
            "t",
        );
    }

    #[test]
    fn a_change_of_every_key_of_etcd_is_found() {
        let etcd = DatabaseDriver::Etcd;
        asks(
            etcd,
            "del /registry/ --prefix",
            Operation::Delete,
            "/registry/",
        );
        asks(etcd, "del \"\" --prefix", Operation::Delete, "");
        asks(etcd, "etcdctl del --from-key ''", Operation::Delete, "");
        runs_at_once(etcd, "del /config --prefix");
        runs_at_once(etcd, "del \"\"");
        runs_at_once(etcd, "get \"\" --prefix");
    }

    #[test]
    fn a_record_named_by_its_key_is_not_the_whole_table() {
        let surreal = DatabaseDriver::SurrealDb;
        asks(surreal, "DELETE person;", Operation::Delete, "person");
        asks(
            surreal,
            "UPDATE person CONTENT { a: 1 }",
            Operation::Update,
            "person",
        );
        asks(
            surreal,
            "REMOVE TABLE IF EXISTS person",
            Operation::DropTable,
            "person",
        );
        runs_at_once(surreal, "DELETE person:tobie");
        runs_at_once(surreal, "UPDATE ONLY person:tobie SET a = 1");
        runs_at_once(surreal, "DELETE person WHERE a = 1");
        let couchbase = DatabaseDriver::Couchbase;
        runs_at_once(couchbase, "DELETE FROM orders USE KEYS \"a\"");
        asks(
            couchbase,
            "DROP COLLECTION shop.live.orders",
            Operation::DropTable,
            "shop.live.orders",
        );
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
            for query in [
                "?q=*:*",
                "?q=*",
                "?q=%2A%3A%2A",
                "?conflicts=proceed&q=(*:*)",
                "?q=id:1+OR+*",
                "\n{\"query\": {\"query_string\": {\"query\": \"*\"}}}",
                "\n{\"query\": {\"query_string\": {\"query\": \"*:*\"}}}",
                "\n{\"query\": {\"bool\": {}}}",
                "\n{\"query\": {\"bool\": {\"must\": [], \"filter\": []}}}",
                "\n{\"query\": {\"bool\": {\"must\": {\"match_all\": {}}}}}",
                "\n{\"query\": {\"bool\": {\"should\": [{\"match_all\": {}}, {\"term\": {\"id\": 1}}]}}}",
                "\n{\"query\": {\"constant_score\": {\"filter\": {\"match_all\": {}}}}}",
                "?q=*:*\n{\"query\": {\"term\": {\"id\": 1}}}",
            ] {
                asks(
                    driver,
                    &format!("POST /orders/_delete_by_query{query}"),
                    Operation::Delete,
                    "orders",
                );
            }
            for query in [
                "?q=*:*&max_docs=10",
                "?q=name:*",
                "?q=*+AND+id:1",
                "?q=id:1\n{\"query\": {\"match_all\": {}}}",
                "\n{\"query\": {\"query_string\": {\"query\": \"id:1\"}}}",
                "\n{\"query\": {\"bool\": {\"filter\": [{\"term\": {\"id\": 1}}]}}}",
                "\n{\"query\": {\"bool\": {\"must\": [{\"match_all\": {}}, {\"term\": {\"id\": 1}}]}}}",
                "\n{\"query\": {\"bool\": {\"must_not\": [{\"term\": {\"id\": 1}}]}}}",
                "\n{\"query\": {\"bool\": {\"should\": [{\"term\": {\"id\": 1}}]}}}",
            ] {
                runs_at_once(driver, &format!("POST /orders/_delete_by_query{query}"));
            }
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
    fn a_condition_on_another_variable_does_not_narrow_a_cypher_change() {
        let neo4j = DatabaseDriver::Neo4j;
        for text in [
            "MATCH (a:Anchor) WHERE a.id = 1 MATCH (n:Example) DETACH DELETE n",
            "MATCH (a:Anchor {id: 1}) MATCH (n:Example) DELETE n",
            "MATCH (a:Anchor {id: 1}), (n:Example) DELETE a, n",
            "MATCH (n), (N {id: 1}) DELETE n",
            "MATCH (a), (n) WHERE a.id = 1 OR n.id = 1 DELETE n",
            "MATCH (a), (n) WHERE NOT (a.id = 1 AND n.id = 1) DELETE n",
            "MATCH (n) WHERE true DELETE n",
            "MATCH (n) WHERE n:Example DELETE n",
            "MATCH (n) OPTIONAL MATCH (n)-[r]-(m {id: 1}) DELETE n, r",
            "MATCH (n) OPTIONAL MATCH (n)--(m) WHERE m.id = 1 DELETE n",
            "MATCH (a {id: 1}) WITH a MATCH (n) WITH n AS found DELETE found",
            "MATCH (n {id: 1}) WITH n.id AS id MATCH (n) DELETE n",
            "MATCH (n) DELETE n RETURN count(*) LIMIT 1",
            "MATCH (n) CALL (n) { MATCH (n)--(m) WHERE m.id = 1 RETURN count(m) AS c } DELETE n",
            "MATCH (n) WITH collect(n) AS nodes UNWIND nodes AS node DELETE node",
            "MATCH (n) WITH collect(n) AS nodes FOREACH (node IN nodes | DELETE node)",
            "CALL { MATCH (n {id: 1}) RETURN n UNION MATCH (n) RETURN n } DELETE n",
        ] {
            asks(neo4j, text, Operation::Delete, "");
        }
        for text in [
            "MATCH (a {id: 1}), (n) SET n.seen = a.seen",
            "MATCH (a {id: 1}), (n) REMOVE n:Seen",
            "MATCH (n) CREATE (m {id: 1}) SET m.a = 1, n.b = 2",
        ] {
            asks(neo4j, text, Operation::Update, "");
        }
        for text in [
            "MATCH (a:Anchor {id: 1})-[r:KNOWS]->(n:Example) DELETE r, n",
            "MATCH (a:Anchor)-->(n:Example) WHERE a.id = 1 DELETE n",
            "MATCH (a:Anchor) WHERE a.id = 1 MATCH (a)-->(n) DELETE n",
            "MATCH (a), (n) WHERE a.id = 1 AND n.id = 1 DELETE a, n",
            "MATCH (n) WHERE (n.id = 1 OR n.id = 2) AND n.a STARTS WITH 'x' DELETE n",
            "MATCH (n WHERE n.id = 1) DELETE n",
            "MATCH (n $properties) DELETE n",
            "MATCH (n) WHERE EXISTS { MATCH (n)-->(m) WHERE m.id = 1 } DELETE n",
            "MATCH (n) WHERE NOT (n)--() DELETE n",
            "MATCH (n {id: 1}) OPTIONAL MATCH (n)-[r]-() DELETE r, n",
            "MATCH (n) OPTIONAL MATCH (n)--(m) WITH n, count(m) AS links WHERE links = 0 DELETE n",
            "UNWIND $ids AS id MATCH (n {id: id}) SET n.seen = true",
            "UNWIND $rows AS row MATCH (n) WHERE n.id = row.id SET n += row",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row MATCH (n {id: row.id}) DELETE n",
            "CALL { MATCH (n) RETURN n LIMIT 10 } DELETE n",
            "CALL db.index.fulltext.queryNodes('names', 'x') YIELD node DELETE node",
            "MATCH (`my node` {id: 1}) DELETE `my node`",
            "MATCH (n {id: 1}) SET n.a = 1, n:Seen REMOVE n.b",
            "ALTER USER reader SET PASSWORD 'x'",
        ] {
            runs_at_once(neo4j, text);
        }
    }

    #[test]
    fn a_key_value_store_has_no_statements() {
        runs_at_once(DatabaseDriver::Aerospike, "DELETE FROM t");
    }
}
