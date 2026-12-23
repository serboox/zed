use crate::console_statements::statement_separators;
use crate::dialect_words::{data_types_for, functions_for, keywords_for};
use crate::sql_ast::dialect_for_driver;
use crate::sql_binder::{self, ScopeBinding};
use crate::store::DatabaseStore;
use db_client::schema::TableKind;
use db_client::{ConnectionId, DatabaseDriver, QueryLanguage, couchbase, etcd};
use editor::{CompletionContext, CompletionProvider, Editor};
use gpui::{App, Context, Entity, Hsla, Task, WeakEntity, Window};
use language::{Anchor, Buffer, CodeLabel, ToOffset};
use project::lsp_store::CompletionDocumentation;
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};
use sqlparser::dialect::Dialect;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use theme::ActiveTheme as _;
use ui::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextKind {
    Tables,
    Columns,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableRef {
    pub(crate) name: String,
    pub(crate) alias: Option<String>,
    pub(crate) schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedContext {
    qualifier: Option<String>,
    kind: ContextKind,
    tables_in_scope: Vec<TableRef>,
    cte_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Schema,
    Table,
    View,
    Column,
    Trigger,
    Keyword,
    Function,
    Parameter,
}

impl ItemKind {
    fn rank(self) -> u8 {
        match self {
            ItemKind::Column | ItemKind::Parameter => 0,
            ItemKind::Table => 1,
            ItemKind::View => 2,
            ItemKind::Schema => 3,
            ItemKind::Trigger => 4,
            ItemKind::Function => 5,
            ItemKind::Keyword => 6,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ItemKind::Schema => "schema",
            ItemKind::Table => "table",
            ItemKind::View => "view",
            ItemKind::Column => "column",
            ItemKind::Trigger => "trigger",
            ItemKind::Keyword => "keyword",
            ItemKind::Function => "function",
            ItemKind::Parameter => "parameter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateItem {
    text: String,
    kind: ItemKind,
    detail: Option<String>,
}

/// Owned snapshot of the schema cache for the active connection, so candidate
/// building is a pure function (no GPUI context) and unit-testable.
#[derive(Debug, Default, Clone)]
struct SchemaSnapshot {
    databases: Vec<String>,
    tables: Vec<(String, bool)>,
    columns_by_table: HashMap<String, Vec<(String, String)>>,
    schema_objects: HashMap<String, Vec<(String, bool)>>,
    triggers: Vec<String>,
}

fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Text of the statement under the cursor: everything after the last `;`.
fn current_statement(text_before: &str) -> &str {
    match text_before.rfind(';') {
        Some(index) => &text_before[index + 1..],
        None => text_before,
    }
}

/// Text of the SQL statement under the cursor: everything after the last
/// separator, written or implied by where the grammar ends the statement above.
fn current_sql_statement<'a>(text_before: &'a str, dialect: Option<&dyn Dialect>) -> &'a str {
    match statement_separators(text_before, dialect).last() {
        Some(index) => &text_before[index + 1..],
        None => text_before,
    }
}

/// Identifier that sits immediately before a trailing `.` (after stripping the
/// word currently being typed). `from instruments.spl` -> `instruments`.
fn extract_qualifier(text_before: &str) -> Option<String> {
    let before_word = text_before.trim_end_matches(is_identifier_char);
    let before_dot = before_word.strip_suffix('.')?;
    let qualifier: String = before_dot
        .chars()
        .rev()
        .take_while(|c| is_identifier_char(*c))
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if qualifier.is_empty() {
        None
    } else {
        Some(qualifier)
    }
}

fn upper_words(statement: &str) -> Vec<String> {
    statement
        .split(|c: char| !is_identifier_char(c))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_uppercase())
        .collect()
}

/// Whether the cursor expects table-like names or column-like names, based on
/// the most recent significant clause keyword in the current statement.
fn clause_kind(statement_before: &str) -> ContextKind {
    let words = upper_words(statement_before);
    for word in words.iter().rev() {
        match word.as_str() {
            "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "DESCRIBE" | "DESC" => {
                return ContextKind::Tables;
            }
            "SELECT" | "WHERE" | "ON" | "SET" | "HAVING" | "USING" | "AND" | "OR" | "ORDER"
            | "GROUP" => {
                return ContextKind::Columns;
            }
            _ => {}
        }
    }
    ContextKind::Tables
}

/// Tables (with optional aliases) referenced in the FROM/JOIN clauses of the
/// current statement, used to resolve `alias.` and to scope column suggestions.
pub(crate) fn parse_table_refs(statement: &str) -> Vec<TableRef> {
    let tokens: Vec<&str> = statement
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    let stop = [
        "WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "OFFSET", "SET", "ON", "USING", "VALUES",
        "SELECT", "UNION",
    ];
    let mut refs = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let keyword = tokens[index].to_uppercase();
        let collecting = keyword == "FROM" || keyword == "JOIN" || keyword == "INTO";
        if !collecting {
            index += 1;
            continue;
        }
        index += 1;
        while index < tokens.len() {
            let raw = tokens[index];
            let upper = raw.to_uppercase();
            if stop.contains(&upper.as_str()) || upper == "JOIN" || upper == "FROM" {
                break;
            }
            let (schema, name) = split_qualified(raw);
            if name.is_empty() {
                index += 1;
                continue;
            }
            let mut table_ref = TableRef {
                name,
                alias: None,
                schema,
            };
            // Optional alias: `table alias` or `table AS alias`.
            let mut look = index + 1;
            if look < tokens.len() && tokens[look].eq_ignore_ascii_case("AS") {
                look += 1;
            }
            if look < tokens.len() {
                let candidate = tokens[look];
                let candidate_upper = candidate.to_uppercase();
                let is_keyword = stop.contains(&candidate_upper.as_str())
                    || candidate_upper == "JOIN"
                    || candidate_upper == "INNER"
                    || candidate_upper == "LEFT"
                    || candidate_upper == "RIGHT"
                    || candidate_upper == "FULL"
                    || candidate_upper == "CROSS"
                    || candidate_upper == "OUTER";
                if !is_keyword && candidate.chars().all(is_identifier_char) {
                    table_ref.alias = Some(candidate.to_string());
                    index = look;
                }
            }
            refs.push(table_ref);
            index += 1;
        }
    }
    refs
}

/// Splits a possibly-qualified name into its schema (the segment before the
/// last dot, if any) and the final name segment, trimming quotes and parens.
fn split_qualified(raw: &str) -> (Option<String>, String) {
    let trim = |s: &str| {
        s.trim_matches(|c: char| c == '`' || c == '"' || c == '(' || c == ')')
            .to_string()
    };
    match raw.rsplit_once('.') {
        Some((schema, name)) => {
            let schema = trim(schema);
            (
                if schema.is_empty() {
                    None
                } else {
                    Some(schema)
                },
                trim(name),
            )
        }
        None => (None, trim(raw)),
    }
}

/// Byte index just after the innermost unmatched `(` before the cursor, so
/// FROM/JOIN scoping prefers a subquery's tables over the outer query. Zero
/// when the cursor is not inside an open parenthesis.
pub(crate) fn innermost_scope_start(statement_before: &str) -> usize {
    let mut open_stack: Vec<usize> = Vec::new();
    for (index, ch) in statement_before.char_indices() {
        if ch == '(' {
            open_stack.push(index + ch.len_utf8());
        } else if ch == ')' {
            open_stack.pop();
        }
    }
    open_stack.last().copied().unwrap_or(0)
}

/// Splits a statement into identifier tokens plus standalone `(` / `)` tokens.
fn tokens_with_parens(statement: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in statement.chars() {
        if is_identifier_char(ch) {
            current.push(ch);
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            if ch == '(' || ch == ')' {
                tokens.push(ch.to_string());
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Names of common table expressions defined by a leading `WITH a AS (...), b
/// AS (...)`, matched as an identifier directly followed by `AS (`.
fn parse_cte_names(statement: &str) -> Vec<String> {
    if !statement.trim_start().to_uppercase().starts_with("WITH") {
        return Vec::new();
    }
    let tokens = tokens_with_parens(statement);
    let mut names = Vec::new();
    for window in tokens.windows(3) {
        let [name, as_word, paren] = window else {
            continue;
        };
        if as_word.eq_ignore_ascii_case("AS")
            && paren == "("
            && name.chars().all(is_identifier_char)
            && !name.is_empty()
            && !name.eq_ignore_ascii_case("WITH")
            && !name.eq_ignore_ascii_case("RECURSIVE")
        {
            names.push(name.clone());
        }
    }
    names
}

fn parse_context(text_before: &str, dialect: Option<&dyn Dialect>) -> ParsedContext {
    let statement = current_sql_statement(text_before, dialect);
    let scope = &statement[innermost_scope_start(statement)..];
    ParsedContext {
        qualifier: extract_qualifier(text_before),
        kind: clause_kind(statement),
        tables_in_scope: parse_table_refs(scope),
        cte_names: parse_cte_names(statement),
    }
}

/// The AST binder's answer to "which tables/aliases are visible here" for the
/// statement containing `cursor_offset`, converted to the same [`TableRef`]
/// shape [`build_candidates`] already consumes -- so the existing
/// ranking/filtering logic needs no changes, only where its input tables come
/// from. A derived-table/CTE alias becomes a `TableRef` whose `name` equals
/// the alias itself; `extra_columns` carries that alias's own projected
/// column names, to be injected into the schema snapshot before completion
/// runs, since there is no real table to look them up from.
///
/// Returns `None` when the statement under the cursor doesn't fully parse --
/// most commonly because it is still being typed, since a dangling qualifier
/// (`alias.`) with nothing typed after it is not yet valid SQL. The caller
/// falls back to the heuristic scanner in that case, exactly as navigation
/// does.
fn ast_tables_in_scope(
    full_text: &str,
    driver: DatabaseDriver,
    cursor_offset: usize,
) -> Option<(Vec<TableRef>, HashMap<String, Vec<String>>)> {
    let bindings = sql_binder::scope_bindings_at(full_text, driver, cursor_offset)?;
    let mut table_refs = Vec::with_capacity(bindings.len());
    let mut extra_columns = HashMap::new();
    for (alias, binding) in bindings {
        match binding {
            ScopeBinding::Real { database, table } => {
                table_refs.push(TableRef {
                    name: table,
                    alias: Some(alias),
                    schema: database,
                });
            }
            ScopeBinding::Derived { columns } => {
                table_refs.push(TableRef {
                    name: alias.clone(),
                    alias: Some(alias.clone()),
                    schema: None,
                });
                extra_columns.insert(alias, columns);
            }
        }
    }
    Some((table_refs, extra_columns))
}

/// Resolves a qualifier to the referenced table: an alias maps to its table,
/// otherwise a direct table-name match maps to itself.
pub(crate) fn resolve_table_ref<'a>(
    qualifier: &str,
    tables: &'a [TableRef],
) -> Option<&'a TableRef> {
    tables
        .iter()
        .find(|t| {
            t.alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(qualifier))
        })
        .or_else(|| {
            tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(qualifier))
        })
}

fn resolve_table(qualifier: &str, tables: &[TableRef]) -> Option<String> {
    resolve_table_ref(qualifier, tables).map(|t| t.name.clone())
}

// Methods the Mongo provider actually executes -- see the method match in
// `db_client::mongo_provider`. Keeping this list in sync with that match is a
// hidden constraint: suggesting a method here the provider doesn't implement
// would autocomplete into a runtime "unsupported command" error.
const MONGO_SHELL_METHODS: &[&str] = &[
    "find",
    "findOne",
    "insertOne",
    "insertMany",
    "updateOne",
    "updateMany",
    "deleteOne",
    "deleteMany",
    "replaceOne",
    "findOneAndUpdate",
    "findOneAndDelete",
    "findOneAndReplace",
    "aggregate",
    "countDocuments",
    "count",
    "distinct",
    "bulkWrite",
    "drop",
    "createIndex",
    "dropIndex",
    "getIndexes",
    "stats",
    "estimatedDocumentCount",
    "renameCollection",
];

/// Redis commands (`COMMAND key [args...]`) are whitespace-tokenized, not
/// SQL, so the SQL-shaped `ParsedContext`/keyword tables above don't apply.
/// This offers command names at the start of a statement, and known key
/// names (from the connection's schema snapshot) right after the command.
fn redis_completions(
    text_before: &str,
    schema: &SchemaSnapshot,
    driver: DatabaseDriver,
) -> Vec<CandidateItem> {
    let statement = current_statement(text_before).trim_start();
    match statement.split_once(char::is_whitespace) {
        None => keywords_for(driver)
            .iter()
            .map(|command| CandidateItem {
                text: (*command).to_string(),
                kind: ItemKind::Function,
                detail: None,
            })
            .collect(),
        Some((_, after_command)) => {
            let key_part = after_command.trim_start();
            if key_part.contains(char::is_whitespace) {
                // Already past the first argument -- no more suggestions.
                return Vec::new();
            }
            schema
                .tables
                .iter()
                .map(|(name, _)| CandidateItem {
                    text: name.clone(),
                    kind: ItemKind::Table,
                    detail: None,
                })
                .collect()
        }
    }
}

/// A command first, then the words of a command that has commands of its own, and
/// after that keys and the flags of this very command.
fn etcd_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let line = text_before
        .rsplit(['\n', ';'])
        .next()
        .unwrap_or_default()
        .trim_start();
    let line = line.strip_prefix("etcdctl ").unwrap_or(line).trim_start();
    let offer = |text: String, kind: ItemKind| CandidateItem {
        text,
        kind,
        detail: None,
    };
    let Some((command, arguments)) = line.split_once(char::is_whitespace) else {
        return etcd::COMMANDS
            .iter()
            .map(|word| offer(word.to_string(), ItemKind::Function))
            .collect();
    };
    let arguments = arguments.trim_start();
    if let Some((_, subcommands)) = etcd::SUBCOMMANDS.iter().find(|(name, _)| *name == command) {
        if arguments.contains(char::is_whitespace) {
            return Vec::new();
        }
        return subcommands
            .iter()
            .map(|word| offer(word.to_string(), ItemKind::Keyword))
            .collect();
    }
    let flags = match command {
        "get" => etcd::GET_FLAGS,
        "put" => etcd::PUT_FLAGS,
        "del" => etcd::DELETE_FLAGS,
        _ => return Vec::new(),
    };
    let word = arguments
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    // Only the letters under the cursor are replaced, and not the dashes before.
    let after_dashes = word.starts_with("--");
    let flags = flags.iter().map(|flag| {
        let flag = if after_dashes {
            flag.trim_start_matches('-')
        } else {
            flag
        };
        offer(flag.to_string(), ItemKind::Keyword)
    });
    let keys = schema
        .tables
        .iter()
        .filter(|_| !word.starts_with('-'))
        .map(|(name, _)| offer(name.clone(), ItemKind::Table));
    keys.chain(flags).collect()
}

/// What SurrealQL itself gives a value to, without the `$` that is typed before.
const SURREALQL_PARAMETERS: &[&str] = &[
    "access", "after", "auth", "before", "event", "input", "parent", "session", "this", "token",
    "value",
];

/// Parameters after `$`, the rest of a function's name after `string::`, types where a
/// type is expected, and otherwise fields, tables, functions and keywords.
fn surrealql_completions(
    context: &ParsedContext,
    schema: &SchemaSnapshot,
    text_before: &str,
) -> Vec<CandidateItem> {
    let driver = DatabaseDriver::SurrealDb;
    let offer = |text: &str, kind: ItemKind| CandidateItem {
        text: text.to_string(),
        kind,
        detail: None,
    };
    let before_word = text_before.trim_end_matches(is_identifier_char);
    if before_word.ends_with('$') {
        return SURREALQL_PARAMETERS
            .iter()
            .map(|name| offer(name, ItemKind::Column))
            .collect();
    }
    if before_word.ends_with("::") {
        // Only the letters after the last `::` are replaced.
        let start = before_word
            .trim_end_matches(|character: char| is_identifier_char(character) || character == ':')
            .len();
        let path = &before_word[start..];
        return functions_for(driver)
            .into_iter()
            .filter_map(|function| function.strip_prefix(path))
            .map(|rest| offer(rest, ItemKind::Function))
            .collect();
    }
    // The id of a record, which nobody here knows.
    if before_word
        .strip_suffix(':')
        .is_some_and(|table| table.ends_with(is_identifier_char))
    {
        return Vec::new();
    }
    let word_before = before_word
        .trim_end()
        .rsplit(|character: char| !is_identifier_char(character))
        .next()
        .unwrap_or_default();
    if before_word.ends_with('<') || word_before.eq_ignore_ascii_case("TYPE") {
        return data_types_for(driver)
            .into_iter()
            .map(|name| offer(name, ItemKind::Keyword))
            .collect();
    }
    let mut items: Vec<CandidateItem> = tables_offering_columns(context)
        .iter()
        .filter_map(|table| schema.columns_by_table.get(table))
        .flatten()
        .map(|(name, data_type)| CandidateItem {
            text: name.clone(),
            kind: ItemKind::Column,
            detail: Some(data_type.clone()),
        })
        .collect();
    if context.qualifier.is_some() {
        return dedup_sorted(items);
    }
    items.extend(schema.tables.iter().map(|(name, is_view)| {
        offer(
            name,
            if *is_view {
                ItemKind::View
            } else {
                ItemKind::Table
            },
        )
    }));
    items.extend(
        functions_for(driver)
            .into_iter()
            .map(|name| offer(name, ItemKind::Function)),
    );
    items.extend(
        keywords_for(driver)
            .into_iter()
            .map(|name| offer(name, ItemKind::Keyword)),
    );
    dedup_sorted(items)
}

/// The columns of every topic, with what they hold.
const TOPIC_COLUMNS: &[(&str, &str)] = &[
    ("partition", "int"),
    ("offset", "bigint"),
    ("timestamp", "timestamp"),
    ("key", "text"),
    ("value", "text"),
    ("headers", "json"),
];

/// Topics after the words that a topic follows, columns where a condition or a list
/// of columns is written, and the words of the language everywhere.
fn topic_select_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let statement = current_statement(text_before);
    let is_in_a_text = statement.matches('\'').count() % 2 == 1;
    if is_in_a_text {
        return Vec::new();
    }
    // A name with dots and dashes is several words to the editor, which replaces only
    // the last one: what was typed before it is left out of the offer.
    let open_quote = (statement.matches('"').count() % 2 == 1)
        .then(|| statement.rfind('"'))
        .flatten();
    let before_name = match open_quote {
        Some(quote) => &statement[..quote],
        None => statement.trim_end_matches(is_identifier_char),
    };
    let words = upper_words(before_name);
    let ends_a_word = before_name.ends_with(|last: char| last.is_whitespace());
    let wants_a_topic = ends_a_word
        && match words.last().map(String::as_str) {
            Some("FROM" | "DESCRIBE" | "TOPIC") => true,
            // At the end of a query it is a direction.
            Some("DESC") => words.len() == 1,
            _ => false,
        };
    if let Some(quote) = open_quote {
        let typed = &statement[quote + 1..];
        let kept = typed.trim_end_matches(is_identifier_char);
        return schema
            .tables
            .iter()
            .filter(|_| wants_a_topic)
            .filter_map(|(name, _)| name.strip_prefix(kept))
            .map(|rest| CandidateItem {
                text: rest.to_string(),
                kind: ItemKind::Table,
                detail: None,
            })
            .collect();
    }
    let mut items = Vec::new();
    if wants_a_topic {
        items.extend(schema.tables.iter().map(|(name, _)| CandidateItem {
            text: DatabaseDriver::Kafka.quote_identifier(name),
            kind: ItemKind::Table,
            detail: None,
        }));
    } else if clause_kind(before_name) == ContextKind::Columns {
        items.extend(TOPIC_COLUMNS.iter().map(|(name, holds)| CandidateItem {
            text: name.to_string(),
            kind: ItemKind::Column,
            detail: Some(holds.to_string()),
        }));
        items.extend(
            functions_for(DatabaseDriver::Kafka)
                .into_iter()
                .map(|function| CandidateItem {
                    text: function.to_string(),
                    kind: ItemKind::Function,
                    detail: None,
                }),
        );
    }
    items.extend(
        keywords_for(DatabaseDriver::Kafka)
            .into_iter()
            .map(|keyword| CandidateItem {
                text: keyword.to_string(),
                kind: ItemKind::Keyword,
                detail: topic_clause_detail(keyword).map(str::to_string),
            }),
    );
    dedup_sorted(items)
}

/// What a clause does to a scan, which no other SQL tells.
fn topic_clause_detail(keyword: &str) -> Option<&'static str> {
    match keyword {
        "ORDER" => Some("by timestamp: reads all and sorts; without it the last written first"),
        "SCAN" => Some("SCAN n or SCAN ALL: how many messages to look at"),
        "DEFAULT" | "PARTITIONER" => {
            Some("DEFAULT PARTITIONER: look for the key only where the default partitioner puts it")
        }
        _ => None,
    }
}

const SEARCH_REQUEST_METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "HEAD"];
const SEARCH_REQUEST_ENDPOINTS: &[&str] = &[
    "_search",
    "_count",
    "_mapping",
    "_settings",
    "_doc",
    "_bulk",
    "_cat/indices",
    "_cluster/health",
];

/// The request line of a search engine's console: a method, then a path made of
/// index names and endpoints. The JSON under it is left alone.
fn search_request_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let line = text_before.lines().next_back().unwrap_or_default();
    let line = if text_before.ends_with('\n') {
        ""
    } else {
        line
    };
    let Some((method, path)) = line.trim_start().split_once(char::is_whitespace) else {
        return SEARCH_REQUEST_METHODS
            .iter()
            .map(|method| CandidateItem {
                text: (*method).to_string(),
                kind: ItemKind::Keyword,
                detail: None,
            })
            .collect();
    };
    let is_a_path = SEARCH_REQUEST_METHODS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(method))
        && !path.trim_start().contains(char::is_whitespace);
    if !is_a_path {
        return Vec::new();
    }
    let indexes = schema.tables.iter().map(|(name, _)| CandidateItem {
        text: name.clone(),
        kind: ItemKind::Table,
        detail: None,
    });
    let endpoints = SEARCH_REQUEST_ENDPOINTS
        .iter()
        .map(|endpoint| CandidateItem {
            text: (*endpoint).to_string(),
            kind: ItemKind::Function,
            detail: None,
        });
    indexes.chain(endpoints).collect()
}

/// Labels right after `(:` or `(n:`, relationship types right after `[:` or
/// `[r:`, and the words of the language everywhere else. The tree lists both kinds
/// with their brackets on, which are left out of what is typed in.
fn cypher_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let before_word = text_before
        .trim_end_matches(|character: char| character.is_alphanumeric() || character == '_');
    if let Some(before_colon) = before_word.strip_suffix(':') {
        let bracket = before_colon
            .trim_end_matches(|character: char| {
                character.is_alphanumeric() || matches!(character, '_' | ':' | '|' | '&')
            })
            .chars()
            .next_back();
        let (opening, closing) = if bracket == Some('[') {
            ("[:", ']')
        } else {
            ("(:", ')')
        };
        return schema
            .tables
            .iter()
            .filter_map(|(name, _)| name.strip_prefix(opening)?.strip_suffix(closing))
            .map(|name| CandidateItem {
                text: name.to_string(),
                kind: ItemKind::Table,
                detail: None,
            })
            .collect();
    }
    let keywords = keywords_for(DatabaseDriver::Neo4j)
        .into_iter()
        .map(|word| (word, ItemKind::Keyword));
    let functions = functions_for(DatabaseDriver::Neo4j)
        .into_iter()
        .map(|word| (word, ItemKind::Function));
    keywords
        .chain(functions)
        .map(|(word, kind)| CandidateItem {
            text: word.to_string(),
            kind,
            detail: None,
        })
        .collect()
}

/// MongoDB shell queries (`db.<collection>.<method>(...)`) are JS
/// method-chaining, not SQL, so the SQL-shaped `ParsedContext`/keyword tables
/// above don't apply. This offers collection names right after `db.` and
/// method names right after `db.<collection>.`.
fn mongo_completions(text_before: &str, schema: &SchemaSnapshot) -> Vec<CandidateItem> {
    let statement = current_statement(text_before).trim_start();
    let Some(after_db) = statement.strip_prefix("db.") else {
        return Vec::new();
    };
    match after_db.split_once('.') {
        None => schema
            .tables
            .iter()
            .map(|(name, _)| CandidateItem {
                text: name.clone(),
                kind: ItemKind::Table,
                detail: None,
            })
            .collect(),
        Some(_) => MONGO_SHELL_METHODS
            .iter()
            .map(|method| CandidateItem {
                text: method.to_string(),
                kind: ItemKind::Function,
                detail: None,
            })
            .collect(),
    }
}

/// The tables whose columns the context can offer, in lower case: the one that
/// the qualifier names, or every table in scope.
fn tables_offering_columns(context: &ParsedContext) -> Vec<String> {
    match &context.qualifier {
        Some(qualifier) => vec![
            resolve_table(qualifier, &context.tables_in_scope)
                .unwrap_or_else(|| qualifier.clone())
                .to_lowercase(),
        ],
        None => context
            .tables_in_scope
            .iter()
            .map(|table| table.name.to_lowercase())
            .collect(),
    }
}

/// Pure candidate builder: turns a schema snapshot + parsed context + dialect
/// into the ordered list of suggestions, before any prefix filtering (the
/// editor filters interactively).
fn build_candidates(
    context: &ParsedContext,
    schema: &SchemaSnapshot,
    driver: DatabaseDriver,
    text_before: &str,
) -> Vec<CandidateItem> {
    if driver == DatabaseDriver::MongoDB {
        return mongo_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::RedisCommands {
        return redis_completions(text_before, schema, driver);
    }
    if driver.query_language() == QueryLanguage::EtcdCommands {
        return etcd_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::SurrealQl {
        return surrealql_completions(context, schema, text_before);
    }
    if driver.query_language() == QueryLanguage::SearchRequests {
        return search_request_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::TopicSelect {
        return topic_select_completions(text_before, schema);
    }
    if driver.query_language() == QueryLanguage::Cypher {
        return cypher_completions(text_before, schema);
    }

    let mut items: Vec<CandidateItem> = Vec::new();

    if let Some(qualifier) = &context.qualifier {
        // `schema.` -> the objects of that schema.
        if let Some(objects) = schema.schema_objects.get(qualifier) {
            for (name, is_view) in objects {
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: if *is_view {
                        ItemKind::View
                    } else {
                        ItemKind::Table
                    },
                    detail: None,
                });
            }
        }
        // `alias.`/`table.` -> that table's columns.
        for table in tables_offering_columns(context) {
            let Some(columns) = schema.columns_by_table.get(&table) else {
                continue;
            };
            for (name, data_type) in columns {
                // `hotel.META().id` is no SQL++; the key is `META(hotel).id`.
                if name == couchbase::KEY_COLUMN {
                    continue;
                }
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: ItemKind::Column,
                    detail: Some(data_type.clone()),
                });
            }
        }
        return dedup_sorted(items);
    }

    match context.kind {
        ContextKind::Columns => {
            for table in tables_offering_columns(context) {
                if let Some(columns) = schema.columns_by_table.get(&table) {
                    for (name, data_type) in columns {
                        items.push(CandidateItem {
                            text: name.clone(),
                            kind: ItemKind::Column,
                            detail: Some(data_type.clone()),
                        });
                    }
                }
            }
            for function in functions_for(driver) {
                items.push(CandidateItem {
                    text: function.to_string(),
                    kind: ItemKind::Function,
                    detail: None,
                });
            }
        }
        ContextKind::Tables => {
            for (name, is_view) in &schema.tables {
                items.push(CandidateItem {
                    text: name.clone(),
                    kind: if *is_view {
                        ItemKind::View
                    } else {
                        ItemKind::Table
                    },
                    detail: None,
                });
            }
            for cte in &context.cte_names {
                items.push(CandidateItem {
                    text: cte.clone(),
                    kind: ItemKind::Table,
                    detail: None,
                });
            }
            for database in &schema.databases {
                items.push(CandidateItem {
                    text: database.clone(),
                    kind: ItemKind::Schema,
                    detail: None,
                });
            }
            for trigger in &schema.triggers {
                items.push(CandidateItem {
                    text: trigger.clone(),
                    kind: ItemKind::Trigger,
                    detail: None,
                });
            }
        }
    }

    for keyword in keywords_for(driver) {
        items.push(CandidateItem {
            text: keyword.to_string(),
            kind: ItemKind::Keyword,
            detail: None,
        });
    }

    dedup_sorted(items)
}

fn dedup_sorted(mut items: Vec<CandidateItem>) -> Vec<CandidateItem> {
    items.sort_by_cached_key(|item| (item.kind.rank(), item.text.to_lowercase()));
    items.dedup_by(|a, b| a.text == b.text && a.kind == b.kind);
    items
}

pub struct SqlCompletionProvider {
    store: WeakEntity<DatabaseStore>,
    connection_id: ConnectionId,
}

impl SqlCompletionProvider {
    pub fn new(store: WeakEntity<DatabaseStore>, connection_id: ConnectionId) -> Self {
        Self {
            store,
            connection_id,
        }
    }

    fn text_before(buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> String {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        snapshot.text_for_range(0..offset).collect()
    }

    fn compute_replace_range(buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> Range<Anchor> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let text_before: String = snapshot.text_for_range(0..offset).collect();
        let start = snapshot.anchor_before(offset - trailing_identifier_byte_len(&text_before));
        let end = snapshot.anchor_after(offset);
        start..end
    }
}

#[derive(Clone, Copy)]
struct IconColors {
    accent: Hsla,
    muted: Hsla,
    default: Hsla,
}

/// Type icon for a suggestion. Keywords stay icon-less so they read as plain
/// language tokens rather than schema objects.
fn icon_for(kind: ItemKind) -> Option<IconName> {
    match kind {
        ItemKind::Schema => Some(IconName::DatabaseZap),
        ItemKind::Table => Some(IconName::ListTree),
        ItemKind::View => Some(IconName::Eye),
        ItemKind::Column => Some(IconName::SquareDot),
        ItemKind::Trigger => Some(IconName::BoltFilled),
        ItemKind::Function => Some(IconName::Code),
        ItemKind::Keyword | ItemKind::Parameter => None,
    }
}

fn icon_color_for(kind: ItemKind, colors: &IconColors) -> Option<Hsla> {
    match kind {
        ItemKind::Schema | ItemKind::Table | ItemKind::View => Some(colors.accent),
        ItemKind::Column => Some(colors.muted),
        ItemKind::Trigger | ItemKind::Function => Some(colors.default),
        ItemKind::Keyword | ItemKind::Parameter => None,
    }
}

/// What stands after a `:` in Oracle and SAP HANA: the parameters used elsewhere in the
/// console, and the two rows that a trigger of Oracle sees. `None` anywhere else.
fn parameter_completions(
    text_before: &str,
    full_text: &str,
    driver: DatabaseDriver,
) -> Option<Vec<CandidateItem>> {
    if !matches!(driver, DatabaseDriver::Oracle | DatabaseDriver::SapHana) {
        return None;
    }
    let before_word = text_before.trim_end_matches(is_identifier_char);
    let before_mark = before_word.strip_suffix(':')?;
    if before_mark.ends_with(':') {
        return None;
    }
    let typed = &text_before[before_word.len()..];
    let mut names = crate::panel::extract_query_parameters(full_text);
    names.retain(|name| name != typed);
    let is_in_a_trigger = upper_words(full_text).iter().any(|word| word == "TRIGGER");
    if driver == DatabaseDriver::Oracle && is_in_a_trigger {
        names.extend(["NEW".to_string(), "OLD".to_string()]);
    }
    let items = names.into_iter().map(|text| CandidateItem {
        text,
        kind: ItemKind::Parameter,
        detail: None,
    });
    Some(dedup_sorted(items.collect()))
}

/// The quote that the name being written at the end of `text_before` starts with.
fn open_quote(text_before: &str) -> Option<char> {
    text_before
        .trim_end_matches(is_identifier_char)
        .chars()
        .next_back()
        .filter(|character| matches!(character, '"' | '`'))
}

/// What accepting `item` writes. A name from the catalogue is put in quotes where the
/// database would not find it without them, unless the quote is typed already; a name
/// that the query itself gives, listed in `as_typed`, stays as it is.
fn text_to_write(
    item: &CandidateItem,
    driver: DatabaseDriver,
    text_before: &str,
    as_typed: &HashSet<String>,
) -> String {
    let is_from_the_catalogue = matches!(
        item.kind,
        ItemKind::Schema | ItemKind::Table | ItemKind::View | ItemKind::Column | ItemKind::Trigger
    ) && !as_typed.contains(&item.text);
    if is_from_the_catalogue && open_quote(text_before).is_none() {
        driver.write_identifier(&item.text)
    } else {
        item.text.clone()
    }
}

fn make_completion(
    item: &CandidateItem,
    new_text: String,
    replace_range: Range<Anchor>,
    colors: &IconColors,
) -> Completion {
    let detail = match (&item.detail, item.kind) {
        (Some(data_type), ItemKind::Column) => format!("column · {data_type}"),
        _ => item.kind.label().to_string(),
    };
    Completion {
        replace_range,
        new_text,
        label: CodeLabel::plain(item.text.clone(), None),
        documentation: Some(CompletionDocumentation::SingleLine(detail.into())),
        // The one source of no language server that says how the menu sorts it. By name
        // alone every keyword would stand before `orders`.
        source: CompletionSource::Dap {
            sort_text: item.kind.rank().to_string(),
        },
        icon_path: icon_for(item.kind).map(|icon| icon.path().into()),
        icon_color: icon_color_for(item.kind, colors),
        match_start: None,
        snippet_deduplication_key: None,
        insert_text_mode: None,
        confirm: None,
        group: None,
    }
}

/// Connection used for completion: the editor's bound connection when it is
/// connected, otherwise the store's active connection. Returns its id, dialect,
/// and the database to complete against.
pub(crate) fn resolve_connection(
    store: &DatabaseStore,
    preferred: Option<ConnectionId>,
) -> Option<(ConnectionId, DatabaseDriver, String)> {
    let conn = preferred
        .and_then(|id| store.connections().iter().find(|c| c.config.id == id))
        .filter(|c| matches!(c.status, crate::store::ConnectionStatus::Connected))
        .or_else(|| store.active_connection())?;
    let database = conn
        .config
        .starting_database()
        .filter(|d| !d.is_empty())
        .or_else(|| {
            conn.databases
                .as_ref()
                .and_then(|list| list.first())
                .map(|info| info.name.clone())
        })
        .unwrap_or_default();
    Some((conn.config.id, conn.config.driver, database))
}

fn read_schema_snapshot(
    store: &DatabaseStore,
    id: ConnectionId,
    database: &str,
    qualifier_schema: Option<&str>,
    context: &ParsedContext,
) -> SchemaSnapshot {
    let Some(conn) = store.connections().iter().find(|c| c.config.id == id) else {
        return SchemaSnapshot::default();
    };
    let mut snapshot = SchemaSnapshot::default();
    if let Some(databases) = &conn.databases {
        snapshot.databases = databases.iter().map(|d| d.name.clone()).collect();
    }
    let mut object_set: HashMap<String, bool> = HashMap::new();
    if let Some(tables) = conn.expanded_databases.get(database) {
        for table in tables {
            object_set.insert(table.name.clone(), matches!(table.kind, TableKind::View));
        }
    }
    if let Some(views) = conn.db_views.get(database) {
        for view in views {
            object_set.insert(view.clone(), true);
        }
    }
    snapshot.tables = object_set.into_iter().collect();

    if let Some(schema_name) = qualifier_schema {
        let mut objects: HashMap<String, bool> = HashMap::new();
        if let Some(tables) = conn.expanded_databases.get(schema_name) {
            for table in tables {
                objects.insert(table.name.clone(), matches!(table.kind, TableKind::View));
            }
        }
        if let Some(views) = conn.db_views.get(schema_name) {
            for view in views {
                objects.insert(view.clone(), true);
            }
        }
        // Found by the name as it was typed, whatever case the catalogue has it in.
        let typed = context.qualifier.as_deref().unwrap_or(schema_name);
        snapshot
            .schema_objects
            .insert(typed.to_string(), objects.into_iter().collect());
    }

    // Only what the context asks for: a connection can hold the columns of a
    // thousand tables, and this runs on every keystroke.
    let wanted: HashSet<String> = tables_offering_columns(context).into_iter().collect();
    for ((table_database, table), columns) in &conn.expanded_tables {
        let table = table.to_lowercase();
        if !wanted.contains(&table) {
            continue;
        }
        // Several databases can have a table of this name; the one being
        // queried knows best which columns it has.
        if table_database != database && snapshot.columns_by_table.contains_key(&table) {
            continue;
        }
        snapshot.columns_by_table.insert(
            table,
            columns
                .iter()
                .map(|c| (c.name.clone(), c.data_type.clone()))
                .collect(),
        );
    }
    for triggers in conn.table_triggers.values() {
        for trigger in triggers {
            snapshot.triggers.push(trigger.name.clone());
        }
    }
    snapshot
}

/// What can be written at the end of `text_before`, the beginning of `full_text`, as far
/// as the schema is known. Nothing is asked of the server, unless nothing at all is known.
pub(crate) fn complete_sql(
    store: &Entity<DatabaseStore>,
    (connection_id, driver, database): (ConnectionId, DatabaseDriver, String),
    text_before: &str,
    full_text: &str,
    replace_range: Range<Anchor>,
    cx: &mut App,
) -> Vec<Completion> {
    // Try the AST binder first: it scopes tables through subqueries,
    // derived tables, and CTEs exactly like real SQL rather than by
    // offset heuristics. It only succeeds when the whole statement fully
    // parses, which a dangling `alias.` mid-keystroke never does — the
    // heuristic context below is then what actually drives completion,
    // not a fallback bolted on as an afterthought.
    let cursor_offset = text_before.len();
    let dialect = dialect_for_driver(driver);
    let heuristic_context = parse_context(text_before, dialect.as_deref());
    let in_scope = ast_tables_in_scope(full_text, driver, cursor_offset).or_else(|| {
        // In `SELECT o. FROM orders o` the only thing missing is the name that is about to
        // be written, and in `SELECT "to FROM orders` the quote that ends it. With any name
        // and that quote in place the tables after the cursor count too.
        let after = full_text.get(cursor_offset..)?;
        let name = match text_before.ends_with(is_identifier_char) {
            true => "",
            false => "x",
        };
        let quote = open_quote(text_before).map(String::from);
        [quote.as_deref(), Some("")]
            .into_iter()
            .flatten()
            .map(|quote| format!("{name}{quote}"))
            .filter(|missing| !missing.is_empty())
            .find_map(|missing| {
                let text = format!("{text_before}{missing}{after}");
                ast_tables_in_scope(&text, driver, cursor_offset)
            })
    });
    let (context, extra_columns) = match in_scope {
        Some((tables_in_scope, extra_columns)) => (
            ParsedContext {
                qualifier: heuristic_context.qualifier,
                kind: heuristic_context.kind,
                tables_in_scope,
                cte_names: heuristic_context.cte_names,
            },
            extra_columns,
        ),
        None => (heuristic_context, HashMap::new()),
    };

    let icon_colors = {
        let colors = cx.theme().colors();
        IconColors {
            accent: colors.text_accent,
            muted: colors.text_muted,
            default: colors.text,
        }
    };

    // Read the cached schema synchronously so completion is instant — no
    // per-keystroke database round-trip. A full prefetch fills the index in
    // the background on connect; if it has not landed for this connection
    // yet, trigger it once here and answer with whatever is cached now.
    let qualifier_schema = context.qualifier.as_ref().and_then(|qualifier| {
        let databases = store
            .read(cx)
            .connections()
            .iter()
            .find(|c| c.config.id == connection_id)
            .and_then(|c| c.databases.as_ref())?;
        databases
            .iter()
            .find(|database| database.name == *qualifier)
            .or_else(|| {
                databases
                    .iter()
                    .find(|database| database.name.eq_ignore_ascii_case(qualifier))
            })
            .map(|database| database.name.clone())
    });

    let mut snapshot = read_schema_snapshot(
        store.read(cx),
        connection_id,
        &database,
        qualifier_schema.as_deref(),
        &context,
    );
    let has_columns = store
        .read(cx)
        .connections()
        .iter()
        .any(|conn| conn.config.id == connection_id && !conn.expanded_tables.is_empty());
    if snapshot.tables.is_empty() && snapshot.databases.is_empty() && !has_columns {
        store
            .update(cx, |store, cx| {
                store.prefetch_full_schema(connection_id, cx)
            })
            .detach();
    }
    // A derived-table/CTE alias has no real table to look up columns
    // from, so its own projected names are injected as a synthetic
    // entry keyed by the alias — the data type is unknowable for a
    // computed projection, so it is left blank rather than guessed.
    let mut as_typed: HashSet<String> = context.cte_names.iter().cloned().collect();
    for (alias, columns) in extra_columns {
        as_typed.extend(columns.iter().cloned());
        snapshot.columns_by_table.insert(
            alias.to_lowercase(),
            columns
                .into_iter()
                .map(|name| (name, String::new()))
                .collect(),
        );
    }

    let candidates = parameter_completions(text_before, full_text, driver)
        .unwrap_or_else(|| build_candidates(&context, &snapshot, driver, text_before));
    candidates
        .iter()
        .map(|item| {
            let new_text = text_to_write(item, driver, text_before, &as_typed);
            make_completion(item, new_text, replace_range.clone(), &icon_colors)
        })
        .collect()
}

impl CompletionProvider for SqlCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        let Some(store) = self.store.upgrade() else {
            return Task::ready(Ok(vec![]));
        };

        let text_before = Self::text_before(buffer, buffer_position, cx);
        let replace_range = Self::compute_replace_range(buffer, buffer_position, cx);

        let Some((connection_id, driver, database)) =
            resolve_connection(store.read(cx), Some(self.connection_id))
        else {
            return Task::ready(Ok(vec![]));
        };

        let full_text: String = buffer.read(cx).snapshot().text();
        let completions = complete_sql(
            &store,
            (connection_id, driver, database),
            &text_before,
            &full_text,
            replace_range,
            cx,
        );

        Task::ready(Ok(vec![CompletionResponse {
            completions,
            display_options: CompletionDisplayOptions::default(),
            is_incomplete: false,
        }]))
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<Buffer>,
        _position: language::Anchor,
        text: &str,
        trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text == "." || trigger_in_words
    }

    fn resolve_completions(
        &self,
        _buffer: Entity<Buffer>,
        _completion_indices: Vec<usize>,
        _completions: Rc<RefCell<Box<[Completion]>>>,
        _cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<bool>> {
        Task::ready(Ok(false))
    }

    fn sort_completions(&self) -> bool {
        true
    }

    fn filter_completions(&self) -> bool {
        true
    }
}

// Byte length of the trailing identifier in `text`. Summing per-char byte
// lengths keeps a derived start offset on a UTF-8 boundary; mixing a byte
// offset with a char count lands mid-character and panics the rope.
fn trailing_identifier_byte_len(text: &str) -> usize {
    text.chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(|c| c.len_utf8())
        .sum()
}

pub fn install_on_editor(
    editor: Entity<Editor>,
    store: WeakEntity<DatabaseStore>,
    connection_id: ConnectionId,
    cx: &mut App,
) {
    editor.update(cx, |editor, _cx| {
        let provider = Rc::new(SqlCompletionProvider::new(store, connection_id));
        editor.set_completion_provider(Some(provider));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(text_before: &str) -> ParsedContext {
        parse_context(text_before, None)
    }

    #[test]
    fn a_statement_without_a_semicolon_is_scoped_to_its_own_tables() {
        let dialect = sqlparser::dialect::MySqlDialect {};
        let text = "SELECT * FROM orders o\nSELECT * FROM users u WHERE u.";
        let context = parse_context(text, Some(&dialect));
        let aliases: Vec<_> = context
            .tables_in_scope
            .iter()
            .map(|table| table.alias.as_deref())
            .collect();
        assert_eq!(aliases, [Some("u")], "the statement above is not in scope");
        let glued = parse_context(text, None);
        assert!(
            glued.tables_in_scope.len() > 1,
            "without a grammar the two statements are one"
        );
    }

    #[test]
    fn ascii_identifier_length_is_byte_count() {
        assert_eq!(trailing_identifier_byte_len("SELECT * FROM use"), 3);
        assert_eq!(trailing_identifier_byte_len("col_name"), 8);
        assert_eq!(trailing_identifier_byte_len(""), 0);
    }

    #[test]
    fn multibyte_identifier_counts_bytes_not_chars() {
        assert_eq!(trailing_identifier_byte_len("таблица"), 14);
        assert_eq!(trailing_identifier_byte_len("SELECT поле"), 8);
    }

    #[test]
    fn current_statement_is_after_last_semicolon() {
        assert_eq!(current_statement("SELECT 1; SELECT 2"), " SELECT 2");
        assert_eq!(current_statement("SELECT 1"), "SELECT 1");
    }

    #[test]
    fn qualifier_is_identifier_before_dot() {
        assert_eq!(
            extract_qualifier("SELECT * FROM s.tab"),
            Some("s".to_string())
        );
        assert_eq!(extract_qualifier("SELECT u.").as_deref(), Some("u"));
        assert_eq!(extract_qualifier("SELECT col"), None);
        assert_eq!(extract_qualifier("SELECT "), None);
    }

    #[test]
    fn clause_kind_picks_latest_keyword() {
        assert_eq!(clause_kind("SELECT * FROM "), ContextKind::Tables);
        assert_eq!(clause_kind("SELECT "), ContextKind::Columns);
        assert_eq!(clause_kind("SELECT * FROM t WHERE "), ContextKind::Columns);
        assert_eq!(clause_kind("UPDATE "), ContextKind::Tables);
    }

    #[test]
    fn parse_table_refs_reads_aliases() {
        let refs = parse_table_refs("SELECT * FROM users u JOIN orders AS o ON u.id = o.user_id");
        assert_eq!(
            refs,
            vec![
                TableRef {
                    name: "users".to_string(),
                    alias: Some("u".to_string()),
                    schema: None,
                },
                TableRef {
                    name: "orders".to_string(),
                    alias: Some("o".to_string()),
                    schema: None,
                },
            ]
        );
    }

    #[test]
    fn parse_table_refs_keeps_schema_and_handles_no_alias() {
        let refs = parse_table_refs("SELECT * FROM instruments.splits");
        assert_eq!(
            refs,
            vec![TableRef {
                name: "splits".to_string(),
                alias: None,
                schema: Some("instruments".to_string()),
            }]
        );
    }

    #[test]
    fn resolve_table_maps_alias_then_name() {
        let refs = vec![TableRef {
            name: "users".to_string(),
            alias: Some("u".to_string()),
            schema: None,
        }];
        assert_eq!(resolve_table("u", &refs).as_deref(), Some("users"));
        assert_eq!(resolve_table("users", &refs).as_deref(), Some("users"));
        assert_eq!(resolve_table("x", &refs), None);
    }

    #[test]
    fn dialect_keywords_differ_by_driver() {
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"RETURNING"));
        assert!(!keywords_for(DatabaseDriver::MySQL).contains(&"RETURNING"));
        assert!(keywords_for(DatabaseDriver::MySQL).contains(&"AUTO_INCREMENT"));
        assert!(keywords_for(DatabaseDriver::MariaDb).contains(&"RETURNING"));
        assert!(keywords_for(DatabaseDriver::CockroachDb).contains(&"UPSERT"));
        assert!(keywords_for(DatabaseDriver::SqlServer).contains(&"TOP"));
        assert!(functions_for(DatabaseDriver::SqlServer).contains(&"GETDATE"));
        assert!(keywords_for(DatabaseDriver::SQLite).contains(&"AUTOINCREMENT"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"arrayJoin"));
    }

    // CQL is close enough to SQL structurally that CORE_KEYWORDS already
    // covers most of it; this only needed CQL's own extra clauses/functions.
    #[test]
    fn cassandra_gets_cql_specific_keywords_and_functions() {
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"ALLOW"));
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"FILTERING"));
        assert!(keywords_for(DatabaseDriver::Cassandra).contains(&"SELECT"));
        assert!(functions_for(DatabaseDriver::Cassandra).contains(&"TOKEN"));
        assert!(functions_for(DatabaseDriver::Cassandra).contains(&"WRITETIME"));
    }

    #[test]
    fn clickhouse_gets_its_own_query_clauses_and_array_aggregate_functions() {
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"FORMAT"));
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"SETTINGS"));
        assert!(keywords_for(DatabaseDriver::ClickHouse).contains(&"TOTALS"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"arrayMap"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"sumIf"));
        assert!(functions_for(DatabaseDriver::ClickHouse).contains(&"multiIf"));
    }

    #[test]
    fn postgres_gets_upsert_clauses_and_string_aggregation() {
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"DO"));
        assert!(keywords_for(DatabaseDriver::PostgreSQL).contains(&"RECURSIVE"));
        assert!(functions_for(DatabaseDriver::PostgreSQL).contains(&"STRING_AGG"));
    }

    // MongoDB shell queries are JS method-chaining, not SQL; before this fix
    // Mongo connections got the exact same SQL keyword/table suggestions as
    // every other driver (SELECT, FROM, WHERE...), which is nonsensical for
    // `db.<collection>.<method>(...)` syntax.
    #[test]
    fn mongodb_suggests_collections_after_db_dot_and_methods_after_the_collection() {
        let schema = sample_schema();
        let context = ctx("");

        let collection_items = build_candidates(&context, &schema, DatabaseDriver::MongoDB, "db.");
        assert!(
            collection_items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table),
            "typing `db.` should suggest collection names"
        );
        assert!(
            !collection_items.iter().any(|i| i.kind == ItemKind::Keyword),
            "MongoDB must not get SQL keyword suggestions"
        );

        let method_items =
            build_candidates(&context, &schema, DatabaseDriver::MongoDB, "db.users.");
        assert!(
            method_items
                .iter()
                .any(|i| i.text == "find" && i.kind == ItemKind::Function),
            "typing `db.users.` should suggest shell methods"
        );
        assert!(
            method_items
                .iter()
                .any(|i| i.text == "insertOne" && i.kind == ItemKind::Function)
        );
        assert!(
            !method_items
                .iter()
                .any(|i| i.kind == ItemKind::Table && i.text == "orders"),
            "collection names must not be suggested once a collection is already chosen"
        );

        assert!(
            build_candidates(&context, &schema, DatabaseDriver::MongoDB, "SELECT * FROM ")
                .is_empty(),
            "text that isn't a `db.` shell command has nothing sensible to suggest"
        );
    }

    // Redis commands (`GET key`, `HGETALL key`, ...) are whitespace-tokenized,
    // not SQL; before this fix Redis connections got the exact same SQL
    // keyword/table suggestions as every other driver, which is nonsensical
    // outside of a `COMMAND key` shape.
    #[test]
    fn redis_suggests_commands_then_keys_then_nothing_further() {
        let schema = sample_schema();
        let context = ctx("");

        let command_items = build_candidates(&context, &schema, DatabaseDriver::Redis, "");
        assert!(
            command_items
                .iter()
                .any(|i| i.text == "GET" && i.kind == ItemKind::Function),
            "an empty statement should suggest Redis command names"
        );
        assert!(
            !command_items.iter().any(|i| i.kind == ItemKind::Keyword),
            "Redis must not get SQL keyword suggestions"
        );

        let key_items = build_candidates(&context, &schema, DatabaseDriver::Redis, "GET ");
        assert!(
            key_items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table),
            "typing `GET ` should suggest known key names"
        );
        assert!(
            !key_items.iter().any(|i| i.kind == ItemKind::Function),
            "command names must not be suggested once a command is already chosen"
        );

        assert!(
            build_candidates(&context, &schema, DatabaseDriver::Redis, "GET users ").is_empty(),
            "there is nothing sensible to suggest past a command's first argument"
        );
    }

    #[test]
    fn valkey_is_offered_the_commands_of_redis_and_its_own() {
        let items = build_candidates(&ctx(""), &sample_schema(), DatabaseDriver::Valkey, "");
        for command in ["GET", "COMMANDLOG"] {
            assert!(items.iter().any(|item| item.text == command), "{command}");
        }
        assert!(!items.iter().any(|item| item.text == "SELECT"));
    }

    #[test]
    fn a_command_of_etcd_is_completed_word_by_word() {
        let schema = sample_schema();
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&ctx(""), &schema, DatabaseDriver::Etcd, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        assert!(texts("get a\nm").contains(&"member".to_string()));
        assert!(texts("member ").contains(&"list".to_string()));
        assert!(texts("get ").contains(&"users".to_string()));
        assert!(texts("get users ").contains(&"--prefix".to_string()));
        assert!(!texts("put users ").contains(&"--prefix".to_string()));
        assert_eq!(texts("alarm "), ["list"]);
        let after_dashes = texts("get users --pr");
        assert!(after_dashes.contains(&"prefix".to_string()));
        assert!(!after_dashes.contains(&"users".to_string()));
    }

    #[test]
    fn surrealql_is_completed_by_what_stands_before_the_cursor() {
        let schema = sample_schema();
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&ctx(before), &schema, DatabaseDriver::SurrealDb, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        let has = |before: &str, wanted: &str| texts(before).iter().any(|text| text == wanted);
        assert!(has("SEL", "SELECT"));
        assert!(has("SELECT * FROM us", "users"));
        assert!(has("SELECT * FROM users WHERE em", "email"));
        assert!(has("SELECT str", "string::len"));
        assert!(has("SELECT string::le", "len"));
        assert!(has("SELECT string::", "is::email"));
        assert!(!has("SELECT string::", "string::len"));
        assert!(has("RETURN $va", "value"));
        assert!(!has("RETURN $va", "VALUE"));
        assert!(has("DEFINE FIELD a ON users TYPE str", "string"));
        assert!(has("DEFINE FIELD a ON users TYPE option<", "datetime"));
        assert!(texts("SELECT * FROM users:to").is_empty());
        assert!(!has("SEL", "AUTO_INCREMENT"));
    }

    #[test]
    fn a_search_request_is_completed_on_its_first_line_only() {
        let schema = sample_schema();
        let context = ctx("");
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&context, &schema, DatabaseDriver::Elasticsearch, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        assert!(texts("").contains(&"GET".to_string()));
        assert!(!texts("").contains(&"SELECT".to_string()));
        let path = texts("GET /");
        assert!(path.contains(&"users".to_string()));
        assert!(path.contains(&"_search".to_string()));
        assert!(texts("GET /users/_search\n{ \"size\": ").is_empty());
        assert!(texts("GET /users/_search\n{}\n").contains(&"GET".to_string()));
    }

    #[test]
    fn a_cypher_pattern_is_completed_with_labels_or_types() {
        let mut schema = sample_schema();
        schema.tables = vec![
            ("(:Person)".to_string(), false),
            ("[:KNOWS]".to_string(), false),
        ];
        let context = ctx("");
        let texts = |before: &str| -> Vec<String> {
            build_candidates(&context, &schema, DatabaseDriver::Neo4j, before)
                .into_iter()
                .map(|item| item.text)
                .collect()
        };
        assert_eq!(texts("MATCH (n:Pe"), ["Person"]);
        assert_eq!(texts("MATCH (:"), ["Person"]);
        assert_eq!(texts("MATCH (n)-[r:"), ["KNOWS"]);
        assert_eq!(texts("MATCH (n)-[:LIKES|:KN"), ["KNOWS"]);
        let words = texts("MA");
        assert!(words.contains(&"MATCH".to_string()));
        assert!(!words.contains(&"SELECT".to_string()));
    }

    #[test]
    fn a_query_of_kafka_is_completed_with_topics_and_columns() {
        let mut schema = sample_schema();
        schema.tables = vec![
            ("orders".to_string(), false),
            ("shop.orders-v2".to_string(), false),
        ];
        let context = ctx("");
        let offered = |before: &str, kind: ItemKind| -> Vec<String> {
            build_candidates(&context, &schema, DatabaseDriver::Kafka, before)
                .into_iter()
                .filter(|item| item.kind == kind)
                .map(|item| item.text)
                .collect()
        };
        let topics = ["\"orders\"", "\"shop.orders-v2\""];
        for before in [
            "SELECT * FROM ",
            "SELECT * FROM o",
            "DESCRIBE ",
            "DESC ",
            "SHOW CONFIG FROM ",
        ] {
            assert_eq!(offered(before, ItemKind::Table), topics, "{before}");
        }
        assert!(offered("SELECT * FROM t ORDER BY offset DESC ", ItemKind::Table).is_empty());
        assert_eq!(
            offered("SELECT * FROM \"", ItemKind::Table),
            ["orders", "shop.orders-v2"]
        );
        assert_eq!(
            offered("SELECT * FROM \"shop.or", ItemKind::Table),
            ["orders-v2"]
        );
        let columns: Vec<&str> = TOPIC_COLUMNS.iter().map(|(name, _)| *name).collect();
        for before in [
            "SELECT ",
            "SELECT key, va",
            "SELECT * FROM \"orders\" WHERE ",
            "SELECT * FROM \"orders\" WHERE key = 'a' AND ",
            "SELECT * FROM \"orders\" ORDER BY ",
        ] {
            let mut found = offered(before, ItemKind::Column);
            found.sort_by_key(|name| columns.iter().position(|column| column == name));
            assert_eq!(found, columns, "{before}");
            assert!(offered(before, ItemKind::Table).is_empty(), "{before}");
        }
        let clause = build_candidates(
            &context,
            &schema,
            DatabaseDriver::Kafka,
            "SELECT * FROM t WHERE key = 'a' ",
        )
        .into_iter()
        .find(|item| item.text == "DEFAULT")
        .expect("the clause is offered");
        assert!(clause.detail.is_some_and(|detail| detail.contains("only")));
        assert_eq!(
            offered("SELECT * FROM t WHERE timestamp > ", ItemKind::Function),
            ["NOW"]
        );
        assert!(offered("", ItemKind::Keyword).contains(&"SHOW".to_string()));
        assert!(!offered("", ItemKind::Keyword).contains(&"JOIN".to_string()));
        for kind in [ItemKind::Keyword, ItemKind::Column, ItemKind::Table] {
            assert!(offered("SELECT * FROM t WHERE key = 'us", kind).is_empty());
        }
    }

    #[test]
    fn partiql_is_offered_no_joins() {
        assert!(keywords_for(DatabaseDriver::DynamoDb).contains(&"MISSING"));
        assert!(!keywords_for(DatabaseDriver::DynamoDb).contains(&"JOIN"));
        assert!(functions_for(DatabaseDriver::DynamoDb).contains(&"begins_with"));
        assert!(keywords_for(DatabaseDriver::Trino).contains(&"UNNEST"));
        assert!(keywords_for(DatabaseDriver::Trino).contains(&"SELECT"));
        assert!(keywords_for(DatabaseDriver::Snowflake).contains(&"QUALIFY"));
        assert!(functions_for(DatabaseDriver::BigQuery).contains(&"SAFE_CAST"));
        assert!(keywords_for(DatabaseDriver::Couchbase).contains(&"UNNEST"));
        assert!(functions_for(DatabaseDriver::Couchbase).contains(&"META"));
        assert!(keywords_for(DatabaseDriver::Databricks).contains(&"QUALIFY"));
        assert!(functions_for(DatabaseDriver::Databricks).contains(&"FROM_JSON"));
    }

    #[gpui::test]
    fn only_the_columns_of_the_tables_in_scope_are_read(cx: &mut gpui::TestAppContext) {
        let store = gpui::AppContext::new(cx, DatabaseStore::new);
        let config = db_client::ConnectionConfig::default();
        let id = config.id;
        store.update(cx, |store, _| {
            let mut conn = crate::store::ActiveConnection::new(config);
            let mut add = |database: &str, table: &str, column: &str| {
                let column = db_client::schema::ColumnInfo {
                    name: column.to_string(),
                    data_type: "int".to_string(),
                    is_nullable: false,
                    column_key: None,
                    default_value: None,
                    extra: String::new(),
                };
                conn.expanded_tables.insert(
                    (database.to_string(), table.to_string()),
                    vec![column].into(),
                );
            };
            add("shop", "Users", "current");
            for index in 0..20 {
                add(&format!("archive_{index}"), "users", "archived");
                add("shop", &format!("other_{index}"), "id");
            }
            store.connections.push(conn);
        });

        let read = |text: &str| {
            let context = ctx(text);
            store.read_with(cx, |store, _| {
                read_schema_snapshot(store, id, "shop", None, &context).columns_by_table
            })
        };
        let expected = HashMap::from([(
            "users".to_string(),
            vec![("current".to_string(), "int".to_string())],
        )]);
        assert_eq!(read("SELECT  FROM users u WHERE "), expected);
        assert_eq!(read("SELECT * FROM users u WHERE u."), expected);
        assert_eq!(read("SELECT * FROM users u WHERE users."), expected);
        assert!(read("SELECT * FROM nowhere WHERE ").is_empty());
    }

    fn sample_schema() -> SchemaSnapshot {
        let mut columns_by_table = HashMap::new();
        columns_by_table.insert(
            "users".to_string(),
            vec![
                ("id".to_string(), "int".to_string()),
                ("email".to_string(), "varchar".to_string()),
            ],
        );
        let mut schema_objects = HashMap::new();
        schema_objects.insert(
            "instruments".to_string(),
            vec![("splits".to_string(), false), ("prices".to_string(), false)],
        );
        SchemaSnapshot {
            databases: vec!["instruments".to_string(), "mysql".to_string()],
            tables: vec![("users".to_string(), false), ("orders".to_string(), false)],
            columns_by_table,
            schema_objects,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn a_name_of_oracle_is_quoted_only_where_it_has_to_be() {
        let item = |text: &str, kind| CandidateItem {
            text: text.to_string(),
            kind,
            detail: None,
        };
        let as_typed = HashSet::from(["recent".to_string()]);
        let written = |text: &str, kind, before: &str| {
            text_to_write(&item(text, kind), DatabaseDriver::Oracle, before, &as_typed)
        };
        let before = "SELECT * FROM ord";
        assert_eq!(written("ORDERS", ItemKind::Table, before), "ORDERS");
        assert_eq!(written("Orders", ItemKind::Table, before), "\"Orders\"");
        assert_eq!(written("DATE", ItemKind::Column, "SELECT "), "\"DATE\"");
        assert_eq!(written("recent", ItemKind::Table, before), "recent");
        assert_eq!(written("SELECT", ItemKind::Keyword, before), "SELECT");
        assert_eq!(
            written("Orders", ItemKind::Table, "SELECT * FROM \"Or"),
            "Orders",
            "the quote is typed already"
        );
        assert_eq!(
            text_to_write(
                &item("Orders", ItemKind::Table),
                DatabaseDriver::MySQL,
                before,
                &as_typed
            ),
            "Orders"
        );
    }

    #[test]
    fn a_colon_of_oracle_offers_the_parameters_of_the_console() {
        let offered = |before: &str, text: &str, driver| {
            parameter_completions(before, text, driver).map(|items| {
                items
                    .into_iter()
                    .map(|item| item.text)
                    .collect::<Vec<String>>()
            })
        };
        let text = "SELECT * FROM t WHERE a = :first AND b = :se";
        assert_eq!(
            offered(text, text, DatabaseDriver::Oracle),
            Some(vec!["first".to_string()])
        );
        assert_eq!(offered("SELECT a", text, DatabaseDriver::Oracle), None);
        assert_eq!(offered(text, text, DatabaseDriver::PostgreSQL), None);
        let trigger = "CREATE TRIGGER r BEFORE INSERT ON t FOR EACH ROW BEGIN :";
        assert_eq!(
            offered(trigger, trigger, DatabaseDriver::Oracle),
            Some(vec!["NEW".to_string(), "OLD".to_string()])
        );
    }

    #[test]
    fn a_block_of_oracle_is_completed_with_its_own_words() {
        for (driver, keywords, function) in [
            (
                DatabaseDriver::Oracle,
                ["ELSIF", "EXCEPTION", "PRAGMA"],
                "LISTAGG",
            ),
            (
                DatabaseDriver::SapHana,
                ["ELSEIF", "HANDLER", "SQLSCRIPT"],
                "STRING_AGG",
            ),
        ] {
            let offered = keywords_for(driver);
            for keyword in keywords {
                assert!(offered.contains(&keyword), "{driver}: {keyword}");
            }
            assert!(functions_for(driver).contains(&function), "{driver}");
        }
    }

    #[test]
    fn after_from_suggests_tables_and_keywords() {
        let context = ctx("SELECT * FROM ");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "users" && i.kind == ItemKind::Table)
        );
        assert!(
            items
                .iter()
                .any(|i| i.kind == ItemKind::Schema && i.text == "instruments")
        );
        assert!(items.iter().any(|i| i.kind == ItemKind::Keyword));
        // Tables rank before keywords.
        let first_keyword = items
            .iter()
            .position(|i| i.kind == ItemKind::Keyword)
            .unwrap();
        let first_table = items
            .iter()
            .position(|i| i.kind == ItemKind::Table)
            .unwrap();
        assert!(first_table < first_keyword);
    }

    #[test]
    fn alias_dot_suggests_that_tables_columns() {
        let context = ctx("SELECT * FROM users u WHERE u.");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "id" && i.kind == ItemKind::Column)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "email" && i.kind == ItemKind::Column)
        );
        // Only columns for a qualified completion.
        assert!(items.iter().all(|i| i.kind == ItemKind::Column));
    }

    #[test]
    fn schema_dot_suggests_schema_objects() {
        let context = ctx("SELECT * FROM instruments.");
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "splits" && i.kind == ItemKind::Table)
        );
        assert!(items.iter().any(|i| i.text == "prices"));
    }

    #[test]
    fn columns_context_includes_scoped_columns_and_functions() {
        let context = ctx("SELECT  FROM users u");
        // Cursor is right after SELECT (columns expected).
        let context = ParsedContext {
            qualifier: None,
            kind: ContextKind::Columns,
            tables_in_scope: context.tables_in_scope,
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "id" && i.kind == ItemKind::Column)
        );
        assert!(items.iter().any(|i| i.kind == ItemKind::Function));
    }

    #[test]
    fn cte_names_are_parsed_and_offered_as_tables() {
        let context = ctx("WITH recent AS (SELECT 1), totals AS (SELECT 2) SELECT * FROM ");
        assert_eq!(
            context.cte_names,
            vec!["recent".to_string(), "totals".to_string()]
        );
        let items = build_candidates(&context, &sample_schema(), DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "recent" && i.kind == ItemKind::Table)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "totals" && i.kind == ItemKind::Table)
        );
    }

    #[test]
    fn subquery_scope_prefers_inner_tables() {
        let context =
            ctx("SELECT * FROM outer_tbl o WHERE o.id IN (SELECT id FROM inner_tbl x WHERE x.");
        // The innermost open paren scopes to the subquery's tables.
        assert_eq!(
            context.tables_in_scope,
            vec![TableRef {
                name: "inner_tbl".to_string(),
                alias: Some("x".to_string()),
                schema: None,
            }]
        );
        assert_eq!(
            resolve_table("x", &context.tables_in_scope).as_deref(),
            Some("inner_tbl")
        );
    }

    #[test]
    fn where_columns_use_table_schema_qualifier() {
        // The table's own `schema.` qualifier is kept so columns load from the
        // right database, not the connection default.
        let context = ctx("SELECT * FROM instruments.splits AS s WHERE ");
        assert_eq!(context.kind, ContextKind::Columns);
        let table_ref = &context.tables_in_scope[0];
        assert_eq!(table_ref.name, "splits");
        assert_eq!(table_ref.schema.as_deref(), Some("instruments"));
        assert_eq!(table_ref.alias.as_deref(), Some("s"));
    }

    #[test]
    fn empty_prefix_in_where_still_yields_columns() {
        // No identifier typed after WHERE: candidates must still include the
        // in-scope table's columns (the editor filters interactively).
        let mut schema = sample_schema();
        schema.columns_by_table.insert(
            "splits".to_string(),
            vec![("ratio".to_string(), "double".to_string())],
        );
        let context = ParsedContext {
            qualifier: None,
            kind: ContextKind::Columns,
            tables_in_scope: vec![TableRef {
                name: "splits".to_string(),
                alias: None,
                schema: Some("instruments".to_string()),
            }],
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &schema, DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "ratio" && i.kind == ItemKind::Column)
        );
    }

    #[test]
    fn type_icons_cover_objects_but_not_keywords() {
        assert!(icon_for(ItemKind::Table).is_some());
        assert!(icon_for(ItemKind::Column).is_some());
        assert!(icon_for(ItemKind::View).is_some());
        assert!(icon_for(ItemKind::Schema).is_some());
        assert!(icon_for(ItemKind::Keyword).is_none());
    }

    #[test]
    fn ast_scope_resolves_a_real_table_through_a_join() {
        let text = "SELECT o.id FROM db.orders o JOIN db.customers c ON o.customer_id = c.id";
        let offset = text.rfind("o.customer_id").expect("marker present") + "o.".len();
        let (tables, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        assert!(tables.contains(&TableRef {
            name: "orders".to_string(),
            alias: Some("o".to_string()),
            schema: Some("db".to_string()),
        }));
        assert!(tables.contains(&TableRef {
            name: "customers".to_string(),
            alias: Some("c".to_string()),
            schema: Some("db".to_string()),
        }));
        assert!(extra_columns.is_empty());
    }

    #[test]
    fn ast_scope_exposes_a_derived_tables_own_projected_names_as_a_virtual_table() {
        let text = "SELECT q.a FROM (SELECT a, b AS c FROM real_table) q WHERE 1 = 1";
        let offset = text.find("q.a").expect("marker present") + "q.".len();
        let (tables, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        assert!(tables.contains(&TableRef {
            name: "q".to_string(),
            alias: Some("q".to_string()),
            schema: None,
        }));
        assert_eq!(
            extra_columns.get("q"),
            Some(&vec!["a".to_string(), "c".to_string()])
        );
    }

    #[test]
    fn ast_scope_end_to_end_offers_a_derived_tables_columns_via_build_candidates() {
        // Proves the whole pipeline a real completion request drives: AST
        // scope resolution feeds `TableRef`s into the same `build_candidates`
        // the heuristic path already uses, and the derived table's projected
        // names are injected into the schema snapshot exactly like
        // `completions()` does before calling it.
        let text = "SELECT q.a FROM (SELECT a, b AS c FROM real_table) q";
        let offset = text.find("q.a").expect("marker present") + "q.".len();
        let (tables_in_scope, extra_columns) =
            ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).expect("statement parses");
        let mut schema = sample_schema();
        for (alias, columns) in extra_columns {
            schema.columns_by_table.insert(
                alias.to_lowercase(),
                columns
                    .into_iter()
                    .map(|name| (name, String::new()))
                    .collect(),
            );
        }
        let context = ParsedContext {
            qualifier: Some("q".to_string()),
            kind: ContextKind::Columns,
            tables_in_scope,
            cte_names: Vec::new(),
        };
        let items = build_candidates(&context, &schema, DatabaseDriver::MySQL, "");
        assert!(
            items
                .iter()
                .any(|i| i.text == "a" && i.kind == ItemKind::Column)
        );
        assert!(
            items
                .iter()
                .any(|i| i.text == "c" && i.kind == ItemKind::Column)
        );
    }

    #[test]
    fn ast_scope_returns_none_for_a_statement_still_being_typed() {
        // The exact moment completion fires after typing `alias.` -- nothing
        // follows the dot yet, so the whole statement does not parse. The
        // heuristic scanner (unchanged, exercised by every other test in this
        // module) is the fallback for this case, not this function.
        let text = "SELECT * FROM db.orders o WHERE o.";
        assert!(ast_tables_in_scope(text, DatabaseDriver::MySQL, text.len()).is_none());
        // The pre-existing heuristic path is completely unaffected: it still
        // resolves the same in-scope table from the same (incomplete) text.
        let context = parse_context(text, None);
        assert_eq!(context.tables_in_scope[0].alias.as_deref(), Some("o"));
    }

    #[test]
    fn ast_scope_lookup_never_takes_a_connection_or_store_argument() {
        // `ast_tables_in_scope` takes only text/driver/offset -- there is no
        // connection or store parameter to withhold, which is itself the
        // proof this path can never require a live connection. Completion
        // reads the already-cached schema snapshot separately, exactly as it
        // already did before this change.
        let text = "SELECT o.id FROM db.orders o";
        let offset = text.find("o.id").expect("marker present") + "o.".len();
        assert!(ast_tables_in_scope(text, DatabaseDriver::MySQL, offset).is_some());
    }
}
