use std::cell::RefCell;
use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use collections::{HashMap, HashSet};
use db_client::{ConnectionId, DatabaseDriver, QueryLanguage, TableInfo};
use editor::{CompletionContext, Editor, GotoDefinitionKind, RenameTarget, SemanticsProvider};
use futures::future::Shared;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, SharedString, Task, WeakEntity, Window,
};
use language::{
    Anchor, Bias, Buffer, BufferEvent, BufferId, BufferRow, BufferSnapshot, Language,
    LanguageServerId, PointUtf16, ToOffset as _,
};
use project::lsp_command::SignatureHelp;
use project::lsp_store::{BufferSemanticTokens, CacheInlayHints};
use project::{
    Completion, DebuggerHover, DocumentHighlight, Hover, InProcessCompletions, InProcessProject,
    InlayHint, InvalidationStrategy, LocationLink, Project, ProjectTransaction,
};

use crate::panel::{
    DbSemanticsProvider, LinksOpenIn, SQL_VALIDATION_DEBOUNCE, apply_sql_diagnostics,
    statement_bounds_at_offset,
};
use crate::sql_binder::SchemaLookup;
use crate::sql_completion_provider::{complete_sql, parse_table_refs, resolve_connection};
use crate::sql_validator::{SqlDiagnostic, tables_created_in, unknown_names};
use crate::store::{ActiveConnection, ConnectionStatus, DatabaseStore};
use util::ResultExt as _;

pub(crate) fn init(cx: &mut App) {
    let last_asked = Arc::new(LastAsked::default());
    project::register_in_process_completions(
        Arc::new(SqlInCode {
            last_asked: last_asked.clone(),
        }),
        cx,
    );
    cx.observe_new(
        move |editor: &mut Editor, _window: Option<&mut Window>, cx| {
            watch_names(editor, cx);
            let (Some(rest), Some(project)) = (editor.semantics_provider(), editor.project())
            else {
                return;
            };
            let project = project.downgrade();
            editor.set_semantics_provider(Some(Rc::new(SqlFirst {
                rest,
                project,
                last_asked: last_asked.clone(),
            })));
        },
    )
    .detach();
}

fn is_sql(language: &Arc<Language>) -> bool {
    language.name().as_ref() == "SQL"
}

/// The longest text that is read at every key.
const LONGEST_TEXT_READ: usize = 1024 * 1024;

/// The text of a buffer with everything but the SQL at `offset` blanked out, so that a
/// place in it is the same place in the buffer. What is put into the string there, as in
/// `SELECT {columns} FROM`, stands as a name. In a file that is SQL as a whole one of its
/// statements is left.
fn sql_around(snapshot: &BufferSnapshot, offset: usize) -> Option<String> {
    if snapshot.len() > LONGEST_TEXT_READ {
        return None;
    }
    if snapshot.language().is_some_and(is_sql) {
        let text = snapshot.text();
        let statement = statement_bounds_at_offset(&text, offset, None);
        let mut alone = String::with_capacity(text.len());
        push_blank(&mut alone, text.get(..statement.start)?, " ");
        alone.push_str(text.get(statement.clone())?);
        push_blank(&mut alone, text.get(statement.end..)?, " ");
        return Some(alone);
    }
    let from = snapshot.clip_offset(offset.saturating_sub(1), Bias::Left);
    let to = snapshot.clip_offset((offset + 1).min(snapshot.len()), Bias::Right);
    let pieces = pieces_of_sql(snapshot, from..to)
        // A cursor at the very end of a string is still in it.
        .find(|pieces| {
            pieces
                .iter()
                .any(|piece| piece.start <= offset && offset <= piece.end)
        })?;

    let text = snapshot.text();
    let mut alone = put_together(&text, &pieces)?;
    let rest = text.get(alone.len()..)?;
    push_blank(&mut alone, rest, " ");
    Some(alone)
}

/// The ranges that each piece of SQL in the strings of a program is written in.
fn pieces_of_sql(
    snapshot: &BufferSnapshot,
    range: Range<usize>,
) -> impl Iterator<Item = Vec<Range<usize>>> {
    snapshot
        .syntax_layers_for_range(range, false)
        .filter(|layer| is_sql(layer.language))
        .map(|layer| match layer.included_sub_ranges {
            Some(pieces) => pieces
                .iter()
                .map(|piece| piece.start.to_offset(snapshot)..piece.end.to_offset(snapshot))
                .collect::<Vec<_>>(),
            None => vec![layer.node().byte_range()],
        })
}

/// The SQL of some pieces with the text before them blanked out, up to where it ends.
fn put_together(text: &str, pieces: &[Range<usize>]) -> Option<String> {
    let mut alone = String::with_capacity(pieces.last()?.end);
    let mut open_quote = None;
    for piece in pieces {
        let between = text.get(alone.len()..piece.start)?;
        if between.starts_with('\\') {
            push_escapes(&mut alone, between, &mut open_quote);
        } else {
            let is_a_name = !alone.trim().is_empty();
            push_blank(&mut alone, between, if is_a_name { "_" } else { " " });
        }
        alone.push_str(text.get(piece.clone())?);
    }
    // The last thing in a string may be an escape: the quote after a name.
    let rest = text.get(alone.len()..)?;
    let escapes: usize = std::iter::successors(Some(0), |end: &usize| {
        let mut after = rest.get(*end..)?.strip_prefix('\\')?.chars();
        Some(end + 1 + after.next()?.len_utf8())
    })
    .last()
    .unwrap_or_default();
    push_escapes(&mut alone, rest.get(..escapes)?, &mut open_quote);
    Some(alone)
}

/// The escapes of a string as the SQL has them: a quote is right beside what it is around,
/// and any other is a space.
fn push_escapes(alone: &mut String, escapes: &str, open_quote: &mut Option<char>) {
    let mut characters = escapes.chars();
    while let Some(character) = characters.next() {
        let quote = match (character, characters.clone().next()) {
            ('\\', Some(quote @ ('"' | '\'' | '`'))) => quote,
            _ => {
                push_blank(alone, character.encode_utf8(&mut [0; 4]), " ");
                continue;
            }
        };
        characters.next();
        if open_quote.take_if(|open| *open == quote).is_some() {
            alone.extend([quote, ' ']);
        } else {
            alone.extend([' ', quote]);
            open_quote.get_or_insert(quote);
        }
    }
}

/// As many bytes as `text` has, on as many lines.
fn push_blank(alone: &mut String, text: &str, filler: &str) {
    for character in text.chars() {
        match character {
            '\n' => alone.push('\n'),
            _ => (0..character.len_utf8()).for_each(|_| alone.push_str(filler)),
        }
    }
}

/// The schema that statements in the code were last found to be about. It answers for a
/// statement that names no table yet.
#[derive(Default)]
struct LastAsked(Mutex<Option<(ConnectionId, String)>>);

/// One database of one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Schema {
    connection_id: ConnectionId,
    driver: DatabaseDriver,
    database: String,
}

fn tables_named_in(sql: &str) -> Vec<(Option<String>, String)> {
    let mut named: Vec<(Option<String>, String)> = parse_table_refs(sql)
        .into_iter()
        .map(|table| (table.schema, table.name))
        .collect();
    let words: Vec<&str> = sql.split_whitespace().collect();
    for pair in words.windows(2) {
        if let [word, table] = pair
            && word.eq_ignore_ascii_case("update")
        {
            let trimmed = |name: &str| name.trim_matches(['`', '"', '[', ']']).to_string();
            named.push(match table.rsplit_once('.') {
                Some((schema, table)) => (Some(trimmed(schema)), trimmed(table)),
                None => (None, trimmed(table)),
            });
        }
    }
    named
}

/// Which of the schemas that are known a statement in the code is about: the one that has
/// the most of its tables. Nothing says which connection the code itself uses.
fn schema_of(store: &DatabaseStore, sql: &str, last_asked: &LastAsked) -> Option<Schema> {
    let named = tables_named_in(sql);
    let mut last_asked = last_asked.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mut best: Option<((usize, bool, bool, bool), Schema)> = None;
    for conn in store.connections().iter().filter(|conn| speaks_sql(conn)) {
        for (database, tables) in &conn.expanded_databases {
            let known = how_many_are_in(&named, database, tables);
            let was_asked = last_asked
                .as_ref()
                .is_some_and(|(id, last)| *id == conn.config.id && last == database);
            if known == 0 && !was_asked {
                continue;
            }
            let rank = (
                known,
                was_asked,
                matches!(conn.status, ConnectionStatus::Connected),
                conn.config.starting_database().as_deref() == Some(database.as_str()),
            );
            if best.as_ref().is_none_or(|(before, _)| rank > *before) {
                best = Some((
                    rank,
                    Schema {
                        connection_id: conn.config.id,
                        driver: conn.config.driver,
                        database: database.clone(),
                    },
                ));
            }
        }
    }
    if let Some(((known, ..), schema)) = best {
        if known > 0 {
            *last_asked = Some((schema.connection_id, schema.database.clone()));
        }
        return Some(schema);
    }
    // No table is named yet, and nothing was asked before: the connection in use.
    let conn = store.active_connection().filter(|conn| speaks_sql(conn))?;
    let database = conn
        .config
        .starting_database()
        .filter(|database| conn.expanded_databases.contains_key(database))
        .or_else(|| {
            // With one schema there is nothing to choose from.
            let mut known = conn.expanded_databases.keys();
            known.next().filter(|_| known.next().is_none()).cloned()
        })?;
    Some(Schema {
        connection_id: conn.config.id,
        driver: conn.config.driver,
        database,
    })
}

/// Marks what the SQL in the code of an editor names and what none of the schemas it can
/// be about has.
const NAMES_SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 1102);

/// More schemas with the same tables than this are not asked.
const MOST_SCHEMAS: usize = 8;

/// A piece of SQL in a program, as it is told apart from the text around it.
struct SqlInAString {
    starts_at: usize,
    sql: String,
    /// What of it is written there as it is read. The rest is put in when the program runs.
    written: Vec<Range<usize>>,
}

#[derive(Default)]
struct NamesOfAnEditor {
    /// What was found in each statement, for as long as the schemas stay as they are.
    found: HashMap<String, Vec<SqlDiagnostic>>,
    schemas: u64,
    created: HashSet<String>,
    is_marked: bool,
    looking: Option<Task<()>>,
}

fn watch_names(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(buffer) = editor
        .buffer()
        .read(cx)
        .as_singleton()
        .filter(|_| editor.mode().is_full())
    else {
        return;
    };
    let names = Rc::new(RefCell::new(NamesOfAnEditor::default()));
    let look = {
        let buffer = buffer.downgrade();
        move |cx: &mut App| {
            let looking = cx.spawn({
                let (buffer, names) = (buffer.clone(), Rc::downgrade(&names));
                async move |cx| {
                    cx.background_executor()
                        .timer(SQL_VALIDATION_DEBOUNCE)
                        .await;
                    if let (Some(buffer), Some(names)) = (buffer.upgrade(), names.upgrade()) {
                        mark_unknown_names(&buffer, &names, cx).await;
                    }
                }
            });
            names.borrow_mut().looking = Some(looking);
        }
    };
    look(cx);
    if let Some(store) = DatabaseStore::global(cx) {
        let look = look.clone();
        cx.observe(&store, move |_, _, cx| look(cx)).detach();
    }
    cx.subscribe(&buffer, move |_, _, event, cx| {
        if matches!(event, BufferEvent::Edited { .. } | BufferEvent::Reparsed) {
            look(cx);
        }
    })
    .detach();
}

async fn mark_unknown_names(
    buffer: &Entity<Buffer>,
    names: &RefCell<NamesOfAnEditor>,
    cx: &mut AsyncApp,
) {
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let version = snapshot.version().clone();
    let reading = cx.background_spawn(async move {
        let strings = sql_in_strings(&snapshot);
        let created: HashSet<String> = strings
            .iter()
            .filter(|one| may_create_tables(&one.sql))
            .flat_map(|one| tables_created_in(&one.sql, DatabaseDriver::MySQL))
            .collect();
        (strings, created)
    });
    let (strings, created) = reading.await;
    let Some(store) = cx.update(|cx| DatabaseStore::global(cx)) else {
        return;
    };
    let schemas = store.read_with(cx, |store, _| what_is_known(store));
    if names.borrow().schemas != schemas || names.borrow().created != created {
        let mut names = names.borrow_mut();
        names.schemas = schemas;
        names.created = created.clone();
        names.found.clear();
    }

    let mut diagnostics = Vec::new();
    let mut still_there = HashMap::default();
    for one in strings {
        let known = names.borrow_mut().found.remove(&one.sql);
        let is_known = known.is_some();
        let found = known.unwrap_or_else(|| {
            store.read_with(cx, |store, _| {
                unknown_in_every_schema(store, &one, &created)
            })
        });
        diagnostics.extend(found.iter().cloned().map(|mut diagnostic| {
            diagnostic.range.start += one.starts_at;
            diagnostic.range.end += one.starts_at;
            diagnostic
        }));
        still_there.insert(one.sql, found);
        if !is_known {
            // A file full of statements must not hold up a frame.
            smol::future::yield_now().await;
        }
    }
    names.borrow_mut().found = still_there;
    let is_as_it_was = buffer.read_with(cx, |buffer, _| buffer.version() == version);
    let was_marked = names.borrow().is_marked;
    if is_as_it_was && (was_marked || !diagnostics.is_empty()) {
        names.borrow_mut().is_marked = !diagnostics.is_empty();
        apply_sql_diagnostics(buffer, NAMES_SERVER_ID, diagnostics, cx);
    }
}

fn may_create_tables(sql: &str) -> bool {
    sql.split(|letter: char| !letter.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("create") || word.eq_ignore_ascii_case("into"))
}

fn sql_in_strings(snapshot: &BufferSnapshot) -> Vec<SqlInAString> {
    if snapshot.len() > LONGEST_TEXT_READ || snapshot.language().is_none_or(is_sql) {
        return Vec::new();
    }
    let text = snapshot.text();
    let is_php = snapshot
        .language()
        .is_some_and(|language| language.name().as_ref() == "PHP");
    pieces_of_sql(snapshot, 0..snapshot.len())
        .filter_map(|pieces| {
            let starts_at = pieces.first()?.start;
            let written: Vec<Range<usize>> = pieces
                .iter()
                .map(|piece| piece.start - starts_at..piece.end - starts_at)
                .collect();
            let mut sql = put_together(text.get(starts_at..)?, &written)?;
            let ends_at = starts_at + sql.len();
            if goes_on(&text, ends_at, is_php) || is_added_to(&text, starts_at) {
                if sql.ends_with(is_of_a_word) {
                    // What is put behind it may be the rest of a name, or one more table.
                    return None;
                }
                // It stands where a name can: for a value, or for one more table.
                sql.push_str("__");
            }
            let has_half_a_name = pieces.windows(2).any(|pair| {
                let between = text.get(pair[0].end..pair[1].start).unwrap_or_default();
                let ends = text.get(pair[0].clone()).unwrap_or_default();
                let begins = text.get(pair[1].clone()).unwrap_or_default();
                !between.starts_with('\\')
                    && (ends.ends_with(is_of_a_word) || begins.starts_with(is_of_a_word))
            });
            if has_half_a_name {
                return None;
            }
            Some(SqlInAString {
                starts_at,
                sql: with_values_for_placeholders(sql),
                written,
            })
        })
        .collect()
}

fn is_of_a_word(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

/// Whether a program puts something behind the SQL that ends at a place: a value in the
/// string itself, or another string.
fn goes_on(text: &str, ends_at: usize, is_php: bool) -> bool {
    let rest = text.get(ends_at..).unwrap_or_default();
    if rest.starts_with(['{', '$', '#', '\\']) {
        return true;
    }
    let behind = rest.trim_start_matches(['"', '\'', '`']).trim_start();
    let another = behind.trim_start_matches(|letter: char| letter.is_ascii_alphabetic());
    let is_another_string =
        behind.len() - another.len() <= 2 && another.starts_with(['"', '\'', '`']);
    let out_of_brackets =
        behind.trim_start_matches(|letter: char| letter == ')' || letter.is_whitespace());
    out_of_brackets.starts_with('+') || is_php && behind.starts_with('.') || is_another_string
}

/// Whether the string that some SQL begins in goes to a variable that more is added to.
fn is_added_to(text: &str, starts_at: usize) -> bool {
    let before = text.get(..starts_at).unwrap_or_default();
    let before = before.trim_end_matches(|letter: char| {
        letter.is_ascii_alphabetic() || matches!(letter, '"' | '\'' | '`' | '@' | '$')
    });
    let before = before.trim_end_matches(|letter: char| letter.is_whitespace() || letter == '(');
    let Some(assigned) = before.strip_suffix('=') else {
        return false;
    };
    let assigned = assigned.trim_end_matches([':', '+', ' ', '\t']);
    let name_starts_at = assigned
        .rfind(|letter: char| !letter.is_alphanumeric() && letter != '_')
        .map_or(0, |at| {
            let letter = assigned.get(at..).and_then(|rest| rest.chars().next());
            at + letter.map_or(1, char::len_utf8)
        });
    let name = assigned.get(name_starts_at..).unwrap_or_default();
    if name.is_empty() {
        return false;
    }
    text.match_indices(name).any(|(at, _)| {
        let rest = text.get(at + name.len()..).unwrap_or_default();
        let before = text.get(..at).unwrap_or_default();
        if before.ends_with(is_of_a_word) || rest.starts_with(is_of_a_word) {
            return false;
        }
        let rest = rest.trim_start();
        rest.starts_with("+=")
            || rest.starts_with(".=")
            || rest
                .strip_prefix('=')
                .and_then(|rest| rest.trim_start().strip_prefix(name))
                .is_some_and(|rest| rest.trim_start().starts_with('+'))
    })
}

/// `%s` and `%(id)s` as strings of the same length: they stand for a value, and no dialect
/// reads them.
fn with_values_for_placeholders(sql: String) -> String {
    static PLACEHOLDER: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"%(?:\(\w+\))?[sdifvq]\b").log_err());
    let Some(pattern) = PLACEHOLDER.as_ref().filter(|_| sql.contains('%')) else {
        return sql;
    };
    pattern
        .replace_all(&sql, |found: &regex::Captures| {
            let length = found.get(0).map_or(0, |whole| whole.len());
            format!("'{}'", "x".repeat(length.saturating_sub(2)))
        })
        .into_owned()
}

/// Tells the schemas apart from what they were before.
fn what_is_known(store: &DatabaseStore) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for conn in store.connections() {
        conn.config.id.hash(&mut hasher);
        for (database, tables) in &conn.expanded_databases {
            database.hash(&mut hasher);
            for table in tables {
                table.name.hash(&mut hasher);
            }
        }
        for (database, views) in &conn.db_views {
            (database, views).hash(&mut hasher);
        }
        for (table, columns) in &conn.expanded_tables {
            // Columns that are read again are kept in another place.
            (table, Arc::as_ptr(columns).addr(), columns.len()).hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// A schema that says of no table that it is missing while its views are not read.
struct SchemaWithItsViews<'a>(&'a ActiveConnection);

impl SchemaLookup for SchemaWithItsViews<'_> {
    fn table_has_column(&self, database: &str, table: &str, column: &str) -> bool {
        self.0.table_has_column(database, table, column)
    }

    fn has_schema_for_database(&self, database: &str) -> bool {
        self.0.db_views.contains_key(database) && self.0.has_schema_for_database(database)
    }

    fn table_exists(&self, database: &str, table: &str) -> bool {
        self.0.table_exists(database, table)
    }

    fn has_columns_for_table(&self, database: &str, table: &str) -> bool {
        self.0.has_columns_for_table(database, table)
    }
}

/// What a statement names and none of the schemas that have the most of its tables has.
/// Nothing says which of them the program uses.
fn unknown_in_every_schema(
    store: &DatabaseStore,
    one: &SqlInAString,
    created: &HashSet<String>,
) -> Vec<SqlDiagnostic> {
    let named = tables_named_in(&one.sql);
    let mut schemas: Vec<(usize, &ActiveConnection, &String)> = Vec::new();
    for conn in store.connections().iter().filter(|conn| speaks_sql(conn)) {
        for (database, tables) in &conn.expanded_databases {
            schemas.push((how_many_are_in(&named, database, tables), conn, database));
        }
    }
    let most = schemas.iter().map(|(known, ..)| *known).max().unwrap_or(0);
    schemas.retain(|(known, ..)| *known == most);
    if most == 0 || schemas.len() > MOST_SCHEMAS {
        return Vec::new();
    }
    let mut unknown: Option<Vec<SqlDiagnostic>> = None;
    for (_, conn, database) in schemas {
        let mut found = unknown_names(
            &one.sql,
            conn.config.driver,
            Some(database),
            &SchemaWithItsViews(conn),
            created,
        );
        found.retain(|diagnostic| {
            one.written.iter().any(|piece| {
                piece.start <= diagnostic.range.start && diagnostic.range.end <= piece.end
            })
        });
        if let Some(unknown) = &mut unknown {
            unknown.retain(|one| found.iter().any(|other| other.range == one.range));
        } else {
            unknown = Some(found);
        }
        if unknown.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
    }
    let mut unknown = unknown.unwrap_or_default();
    unknown.dedup_by(|one, other| one.range == other.range);
    unknown
}

fn how_many_are_in(
    named: &[(Option<String>, String)],
    database: &str,
    tables: &[TableInfo],
) -> usize {
    named
        .iter()
        .filter(|(schema, name)| {
            schema
                .as_ref()
                .is_none_or(|schema| schema.eq_ignore_ascii_case(database))
                && tables
                    .iter()
                    .any(|table| table.name.eq_ignore_ascii_case(name))
        })
        .count()
}

fn speaks_sql(conn: &ActiveConnection) -> bool {
    matches!(
        conn.config.driver.query_language(),
        QueryLanguage::Sql | QueryLanguage::Cql | QueryLanguage::PartiQl
    )
}

/// Completes the SQL in the strings of a program, and in the SQL files of a project, by the
/// schemas the Database Explorer knows.
struct SqlInCode {
    last_asked: Arc<LastAsked>,
}

impl InProcessCompletions for SqlInCode {
    fn completions(
        &self,
        _project: &InProcessProject,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        _context: &CompletionContext,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Completion>>> {
        let nothing = || Task::ready(Ok(Vec::new()));
        let Some(store) = DatabaseStore::global(cx) else {
            return nothing();
        };
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let Some(sql) = sql_around(&snapshot, offset) else {
            return nothing();
        };
        let is_a_sql_file = snapshot.language().is_some_and(is_sql);
        let schema = schema_of(store.read(cx), &sql, &self.last_asked).or_else(|| {
            // The words of the language are of use there whatever is known of the schema.
            let (connection_id, driver, database) = is_a_sql_file
                .then(|| resolve_connection(store.read(cx), None))
                .flatten()?;
            Some(Schema {
                connection_id,
                driver,
                database,
            })
        });
        let (Some(schema), Some(before)) = (schema, sql.get(..offset)) else {
            return nothing();
        };
        let quote = match is_a_sql_file {
            true => None,
            false => Quote::around(&snapshot, &sql, offset),
        };
        let word: usize = before
            .chars()
            .rev()
            .take_while(|character| character.is_alphanumeric() || *character == '_')
            .map(char::len_utf8)
            .sum();
        let range = snapshot.anchor_before(offset - word)..snapshot.anchor_after(offset);
        let mut completions = complete_sql(
            &store,
            (schema.connection_id, schema.driver, schema.database),
            before,
            &sql,
            range,
            cx,
        );
        if let Some(quote) = quote {
            for completion in &mut completions {
                // A name in quotes of its own would end the string it is written in.
                if completion.new_text.contains(quote.character) {
                    completion.new_text =
                        completion.new_text.replace(quote.character, &quote.written);
                }
            }
        }
        Task::ready(Ok(completions))
    }

    fn is_trigger(&self, buffer: &Entity<Buffer>, position: Anchor, text: &str, cx: &App) -> bool {
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.language().is_some_and(is_sql) {
            // As in a console, where the tables are offered right after `FROM `.
            return true;
        }
        let typed_at = snapshot
            .offset_for_anchor(&position)
            .saturating_sub(text.len());
        text == "."
            && snapshot
                .language_at(typed_at)
                .is_some_and(|language| is_sql(language))
    }
}

/// The quote that ends the string around some SQL.
struct Quote {
    character: char,
    /// What stands for it inside that string: nothing where nothing can.
    written: String,
}

impl Quote {
    /// `None` where the string ends with something else, as a heredoc does.
    fn around(snapshot: &BufferSnapshot, sql: &str, offset: usize) -> Option<Self> {
        let start = sql.len() - sql.trim_start().len();
        let mut before = snapshot
            .reversed_chars_at(start)
            .skip_while(|character| character.is_whitespace())
            .peekable();
        let character = before
            .next()
            .filter(|character| matches!(character, '"' | '\'' | '`'))?;
        let mut repeated = 1;
        while before.next_if_eq(&character).is_some() {
            repeated += 1;
        }
        let prefix: String = before
            .take_while(|character| {
                character.is_ascii_alphabetic() || matches!(character, '#' | '@' | '$')
            })
            .take(3)
            .collect();
        let is_go = snapshot
            .language()
            .is_some_and(|language| language.name().as_ref() == "Go");
        let is_raw = match character {
            '`' => is_go,
            // `r"…"` of Rust and Python, where other letters may stand beside it.
            _ => {
                prefix.len() < 3
                    && prefix.contains(['r', 'R'])
                    && prefix
                        .chars()
                        .all(|letter| "rbfuc".contains(letter.to_ascii_lowercase()))
            }
        };
        let is_last = snapshot.chars_at(offset).next() == Some(character);
        // One of them does not end `"""…"""` or `r#"…"#`.
        let is_harmless = prefix.starts_with('#') || (repeated >= 3 && !is_last);
        let written = if is_harmless {
            character.to_string()
        } else if prefix.contains('@') {
            // `$@"…"` of C#.
            format!("{character}{character}")
        } else if is_raw {
            String::new()
        } else {
            format!("\\{character}")
        };
        Some(Self { character, written })
    }
}

/// Answers for the SQL in a program, and leaves everything else to `rest`.
struct SqlFirst {
    rest: Rc<dyn SemanticsProvider>,
    project: WeakEntity<Project>,
    last_asked: Arc<LastAsked>,
}

/// SQL in a program, and who knows the schema it is about.
struct Asked {
    schema: DbSemanticsProvider,
    snapshot: BufferSnapshot,
    sql: String,
    offset: usize,
}

impl SqlFirst {
    fn asked(&self, buffer: &Entity<Buffer>, position: Anchor, cx: &App) -> Option<Asked> {
        let store = DatabaseStore::global(cx)?;
        let snapshot = buffer.read(cx).snapshot();
        let offset = snapshot.offset_for_anchor(&position);
        let sql = sql_around(&snapshot, offset)?;
        let schema = schema_of(store.read(cx), &sql, &self.last_asked)?;
        Some(Asked {
            schema: DbSemanticsProvider {
                connection_id: schema.connection_id,
                store: store.downgrade(),
                opens_in: LinksOpenIn::Project(self.project.clone()),
                database: Some(schema.database),
            },
            snapshot,
            sql,
            offset,
        })
    }
}

impl SemanticsProvider for SqlFirst {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        let known = self.asked(buffer, position, cx).and_then(|asked| {
            asked
                .schema
                .hover_in(&asked.snapshot, &asked.sql, asked.offset, cx)
        });
        match known {
            Some(hover) => Some(Task::ready(Some(vec![hover]))),
            None => self.rest.hover(buffer, position, cx),
        }
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Option<Vec<LocationLink>>>>> {
        let is_about_the_name = matches!(
            kind,
            GotoDefinitionKind::Symbol | GotoDefinitionKind::Declaration
        );
        if is_about_the_name
            && let Some(asked) = self.asked(buffer, position, cx)
            && let Some(found) =
                asked
                    .schema
                    .definitions_in(buffer, &asked.snapshot, asked.sql, asked.offset, cx)
        {
            return Some(found);
        }
        self.rest.definitions(buffer, position, kind, cx)
    }

    fn link_candidate_range(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Range<Anchor>> {
        if let Some(asked) = self.asked(buffer, position, cx) {
            return asked
                .schema
                .link_range_in(&asked.snapshot, &asked.sql, asked.offset, cx);
        }
        self.rest.link_candidate_range(buffer, position, cx)
    }

    fn debugger_hover(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<DebuggerHover>>> {
        self.rest.debugger_hover(buffer, position, cx)
    }

    fn references(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Option<Vec<language::Location>>>>> {
        self.rest.references(buffer, position, cx)
    }

    fn signature_help(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<SignatureHelp>>>> {
        self.rest.signature_help(buffer, position, cx)
    }

    fn inline_values(
        &self,
        buffer: Entity<Buffer>,
        range: Range<Anchor>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<InlayHint>>>> {
        self.rest.inline_values(buffer, range, cx)
    }

    fn applicable_inlay_chunks(
        &self,
        buffer: &Entity<Buffer>,
        ranges: &[Range<Anchor>],
        cx: &mut App,
    ) -> Vec<Range<BufferRow>> {
        self.rest.applicable_inlay_chunks(buffer, ranges, cx)
    }

    fn invalidate_inlay_hints(&self, for_buffers: &HashSet<BufferId>, cx: &mut App) {
        self.rest.invalidate_inlay_hints(for_buffers, cx);
    }

    fn inlay_hints(
        &self,
        invalidate: InvalidationStrategy,
        buffer: Entity<Buffer>,
        ranges: Vec<Range<Anchor>>,
        known_chunks: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        cx: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<anyhow::Result<CacheInlayHints>>>> {
        self.rest
            .inlay_hints(invalidate, buffer, ranges, known_chunks, cx)
    }

    fn semantic_tokens(
        &self,
        buffer: Entity<Buffer>,
        cx: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        self.rest.semantic_tokens(buffer, cx)
    }

    fn supports_inlay_hints(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.rest.supports_inlay_hints(buffer, cx)
    }

    fn supports_semantic_tokens(&self, buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        self.rest.supports_semantic_tokens(buffer, cx)
    }

    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Vec<DocumentHighlight>>>> {
        self.rest.document_highlights(buffer, position, cx)
    }

    fn why_a_goto_finds_nothing(
        &self,
        kind: GotoDefinitionKind,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<SharedString> {
        self.rest
            .why_a_goto_finds_nothing(kind, buffer, position, cx)
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<RenameTarget>>> {
        self.rest.range_for_rename(buffer, position, cx)
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<ProjectTransaction>>> {
        self.rest
            .perform_rename(buffer, position, new_name, language_server_id, cx)
    }
}

/// What a table or one of its columns is, as far as the schema is known.
pub(crate) fn described(
    conn: &ActiveConnection,
    database: &str,
    table: &str,
    column: Option<&str>,
) -> Option<String> {
    const MOST_COLUMNS: usize = 40;
    let ((_, table), columns) = conn
        .expanded_tables
        .iter()
        .find(|((in_database, name), _)| in_database == database && name == table)
        .or_else(|| {
            conn.expanded_tables
                .iter()
                .find(|((in_database, name), _)| {
                    in_database.eq_ignore_ascii_case(database) && name.eq_ignore_ascii_case(table)
                })
        })?;
    let label = &conn.config.label;
    if let Some(column) = column {
        let column = columns
            .iter()
            .find(|known| known.name.eq_ignore_ascii_case(column))?;
        let emptiness = if column.is_nullable {
            "NULL"
        } else {
            "NOT NULL"
        };
        return Some(format!(
            "`{table}.{}` `{}` {emptiness}\n\n{database} · {label}",
            column.name, column.data_type
        ));
    }
    let width = |of: fn(&db_client::schema::ColumnInfo) -> &str| {
        columns
            .iter()
            .take(MOST_COLUMNS)
            .map(|column| of(column).chars().count())
            .max()
            .unwrap_or(0)
    };
    let names = width(|column| &column.name);
    let types = width(|column| &column.data_type);
    let mut lines: Vec<String> = columns
        .iter()
        .take(MOST_COLUMNS)
        .map(|column| {
            let mut notes = Vec::new();
            if !column.is_nullable {
                notes.push("NOT NULL");
            }
            match column.column_key.as_deref() {
                Some("PRI") => notes.push("primary key"),
                Some("UNI") => notes.push("unique"),
                _ => {}
            }
            format!(
                "{:names$}  {:types$}  {}",
                column.name,
                column.data_type,
                notes.join(", ")
            )
            .trim_end()
            .to_string()
        })
        .collect();
    if columns.len() > MOST_COLUMNS {
        lines.push(format!("… and {} more", columns.len() - MOST_COLUMNS));
    }
    Some(format!(
        "**{table}** · {database} · {label}\n\n```\n{}\n```",
        lines.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::GlobalDatabaseStore;
    use db_client::ConnectionConfig;
    use db_client::provider::DbProvider;
    use db_client::schema::{ColumnInfo, DatabaseInfo, QueryResult, TableInfo, TableKind};
    use editor::MultiBufferOffset;
    use gpui::{Focusable as _, TestAppContext, VisualTestContext};
    use language::LanguageRegistry;
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, OpenOptions};

    use crate::panel::DatabasePanel;

    struct TextsOfTables;

    #[async_trait::async_trait]
    impl DbProvider for TextsOfTables {
        async fn ping(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> anyhow::Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> anyhow::Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(
            &self,
            _database: &str,
            _table: &str,
        ) -> anyhow::Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(&self, _database: &str, _sql: &str) -> anyhow::Result<QueryResult> {
            anyhow::bail!("nothing is run here")
        }
        async fn get_table_ddl(&self, database: &str, table: &str) -> anyhow::Result<String> {
            Ok(format!("CREATE TABLE {database}.{table} (id int)"))
        }
    }

    fn grammar(name: &str) -> Arc<Language> {
        let (_, grammar) = grammars::native_grammars()
            .into_iter()
            .find(|(listed, _)| *listed == name)
            .unwrap_or_else(|| panic!("the grammar of {name}"));
        languages::language(name, grammar)
    }

    fn code(language: &str, text: &str, cx: &mut TestAppContext) -> Entity<Buffer> {
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.add(grammar("sql"));
        let language = grammar(language);
        registry.add(language.clone());
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(text, cx);
            buffer.set_language_registry(registry);
            buffer.set_language(Some(language), cx);
            buffer
        });
        cx.run_until_parked();
        buffer
    }

    /// Two servers: the shop in MySQL, and logs in Oracle, where a name that is not all in
    /// capitals is written in quotes.
    fn two_schemas(cx: &mut TestAppContext) -> (Entity<DatabaseStore>, [ConnectionId; 2]) {
        let store = cx.new(DatabaseStore::new);
        let ids = [
            (
                DatabaseDriver::MySQL,
                "Shop",
                "shop",
                [("orders", ["id", "total"]), ("users", ["id", "name"])],
            ),
            (
                DatabaseDriver::Oracle,
                "Logs",
                "public",
                [("events", ["id", "Written At"]), ("users", ["id", "seen"])],
            ),
        ]
        .map(|(driver, label, database, tables)| {
            store.update(cx, |store, cx| {
                let config = ConnectionConfig {
                    driver,
                    label: label.to_string(),
                    ..ConnectionConfig::default()
                };
                let id = config.id;
                store.add_connected_for_test(config, Arc::new(TextsOfTables), cx);
                let conn = store
                    .connections
                    .iter_mut()
                    .find(|conn| conn.config.id == id)
                    .expect("it was just added");
                conn.expanded_databases.insert(
                    database.to_string(),
                    tables
                        .iter()
                        .map(|(name, _)| TableInfo {
                            name: name.to_string(),
                            kind: TableKind::Table,
                        })
                        .collect(),
                );
                let views = match database {
                    "shop" => vec!["active_users".to_string()],
                    _ => Vec::new(),
                };
                conn.db_views.insert(database.to_string(), views);
                for (table, columns) in tables {
                    let columns: Vec<ColumnInfo> = columns
                        .iter()
                        .map(|name| ColumnInfo {
                            name: name.to_string(),
                            data_type: "int".to_string(),
                            is_nullable: *name != "id",
                            column_key: (*name == "id").then(|| "PRI".to_string()),
                            default_value: None,
                            extra: String::new(),
                        })
                        .collect();
                    conn.expanded_tables
                        .insert((database.to_string(), table.to_string()), columns.into());
                }
                id
            })
        });
        (store, ids)
    }

    #[gpui::test]
    fn a_quote_is_written_as_the_string_around_it_takes_it(cx: &mut TestAppContext) {
        for (language, text, expected) in [
            ("go", "package a\nvar q = `SELECT |`\n", Some(('`', ""))),
            (
                "go",
                "package a\nvar q = \"SELECT |\"\n",
                Some(('"', "\\\"")),
            ),
            ("python", "q = \"SELECT |\"\n", Some(('"', "\\\""))),
            ("python", "q = 'SELECT |'\n", Some(('\'', "\\'"))),
            ("python", "q = rf\"SELECT |\"\n", Some(('"', ""))),
            (
                "python",
                "q = \"\"\"\n  SELECT |\n\"\"\"\n",
                Some(('"', "\"")),
            ),
            ("python", "q = \"\"\"SELECT |\"\"\"\n", Some(('"', "\\\""))),
            ("rust", "let q = r#\"SELECT |\"#;\n", Some(('"', "\""))),
            ("rust", "let q = r\"SELECT |\";\n", Some(('"', ""))),
            ("rust", "let q = \"SELECT |\";\n", Some(('"', "\\\""))),
            ("csharp", "var q = $@\"SELECT |\";\n", Some(('"', "\"\""))),
            ("csharp", "var q = $\"SELECT |\";\n", Some(('"', "\\\""))),
            ("php", "<?php $q = <<<SQL\nSELECT |\nSQL;\n", None),
        ] {
            let offset = text.find('|').expect("the cursor");
            let text = text.replace('|', "");
            let start = text.find("SELECT").expect("the statement");
            let mut sql = " ".repeat(text.len());
            sql.replace_range(start..offset, &text[start..offset]);
            let buffer = code(language, &text, cx);
            let quote = buffer.read_with(cx, |buffer, _| {
                Quote::around(&buffer.snapshot(), &sql, offset)
            });
            assert_eq!(
                quote
                    .as_ref()
                    .map(|quote| (quote.character, quote.written.as_str())),
                expected,
                "{language}: {text}"
            );
        }
    }

    #[gpui::test]
    fn only_the_sql_at_a_place_is_left_and_every_place_stays_where_it_was(cx: &mut TestAppContext) {
        const GO: &str = "package a\n\nvar é = `SELECT id\nFROM orders`\nvar b = \"DELETE FROM users WHERE id = 1\"\n";
        const PYTHON: &str = "q = f'SELECT {columns} FROM {table} WHERE id = 1'\n";
        for (language, text, at, expected) in [
            ("go", GO, "orders", Some("SELECT id\nFROM orders")),
            ("go", GO, "`\nvar b", Some("SELECT id\nFROM orders")),
            ("go", GO, "users", Some("DELETE FROM users WHERE id = 1")),
            ("go", GO, "package", None),
            ("go", GO, "é", None),
            (
                "python",
                PYTHON,
                "WHERE",
                Some("SELECT _________ FROM _______ WHERE id = 1"),
            ),
            (
                "go",
                "package a\n\nvar q = \"SELECT \\\"Id\\\",\\tb FROM \\\"T\\\"\"\n",
                "FROM",
                Some("SELECT  \"Id\" ,  b FROM  \"T\""),
            ),
            (
                "sql",
                "SELECT 'é;';\nSELECT id FROM orders;\nSELECT 2",
                "orders",
                Some("SELECT id FROM orders"),
            ),
        ] {
            let buffer = code(language, text, cx);
            let offset = text.find(at).expect("it is there");
            let sql = buffer.read_with(cx, |buffer, _| sql_around(&buffer.snapshot(), offset));
            assert_eq!(sql.as_deref().map(str::trim), expected, "{language}: {at}");
            if let Some(sql) = sql {
                assert_eq!(sql.len(), text.len());
                assert!(
                    sql.bytes().zip(text.bytes()).all(|(kept, was)| {
                        kept == was || matches!(kept, b' ' | b'_') || was == b'\\'
                    }),
                    "{sql:?}"
                );
            }
        }
    }

    #[gpui::test]
    fn the_schema_that_has_the_tables_of_a_statement_is_asked(cx: &mut TestAppContext) {
        let (store, [shop, logs]) = two_schemas(cx);
        store.update(cx, |store, _| store.active_connection_id = None);
        let last_asked = LastAsked::default();
        let asked = |sql: &str, cx: &mut TestAppContext| {
            store.read_with(cx, |store, _| {
                schema_of(store, sql, &last_asked).map(|schema| schema.connection_id)
            })
        };
        assert_eq!(asked("SELECT * FROM nowhere", cx), None);
        assert_eq!(asked("SELECT * FROM events", cx), Some(logs));
        assert_eq!(
            asked("SELECT * FROM ", cx),
            Some(logs),
            "nothing is named yet, so it is the one asked before"
        );
        assert_eq!(asked("SELECT * FROM users", cx), Some(logs), "both have it");
        assert_eq!(
            asked("SELECT * FROM users u JOIN `orders` o ON 1 = 1", cx),
            Some(shop)
        );
        assert_eq!(asked("select 1 from users", cx), Some(shop));
        assert_eq!(asked("SELECT * FROM public.users", cx), Some(logs));
        assert_eq!(asked("UPDATE orders SET total = 1", cx), Some(shop));

        store.update(cx, |store, _| store.active_connection_id = Some(shop));
        let in_use = store.read_with(cx, |store, _| {
            schema_of(store, "SELECT * FROM ", &LastAsked::default())
        });
        assert_eq!(
            in_use.map(|schema| (schema.connection_id, schema.database)),
            Some((shop, "shop".to_string())),
            "the connection in use has a single schema"
        );
    }

    /// An editor over a Go file, in a project, with the two schemas known.
    async fn an_editor(
        text: &str,
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<Editor>, Entity<Buffer>, Entity<Project>) {
        an_editor_of("go", text, cx).await
    }

    async fn an_editor_of(
        language: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<Editor>, Entity<Buffer>, Entity<Project>) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        let (store, _) = two_schemas(cx);
        cx.update(|cx| cx.set_global(GlobalDatabaseStore(store)));
        let project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let buffer = code(language, text, cx);
        let window = cx.add_window({
            let (buffer, project) = (buffer.clone(), project.clone());
            |window, cx| Editor::for_buffer(buffer, Some(project), window, cx)
        });
        (window, buffer, project)
    }

    /// What is marked in a file, once nothing is typed any more.
    fn marked(buffer: &Entity<Buffer>, cx: &mut TestAppContext) -> Vec<(String, String)> {
        for _ in 0..2 {
            cx.executor().advance_clock(SQL_VALIDATION_DEBOUNCE * 2);
            cx.run_until_parked();
        }
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            snapshot
                .diagnostics_in_range::<_, usize>(0..snapshot.len(), false)
                .map(|entry| {
                    let text = snapshot.text_for_range(entry.range).collect();
                    (text, entry.diagnostic.message.to_string())
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn unknown_names_are_marked_in_the_sql_of_a_program(cx: &mut TestAppContext) {
        let column = |name: &str, table: &str| {
            (
                name.to_string(),
                format!("Unknown column `{name}` in `{table}`"),
            )
        };
        let go = |sql: &str| format!("package a\n\nvar q = `{sql}`\n");
        for (language, text, found) in [
            // Beside a table that is known, one that is not is named. Its columns may be any.
            (
                "go",
                go("SELECT nme FROM users JOIN elsewhere ON true"),
                vec![(
                    "elsewhere".to_string(),
                    "Unknown table `shop.elsewhere`".to_string(),
                )],
            ),
            (
                "go",
                go("SELECT id FROM orders WHERE id IN (SELECT seen_id FROM elsewhere)"),
                vec![(
                    "elsewhere".to_string(),
                    "Unknown table `shop.elsewhere`".to_string(),
                )],
            ),
            // Both schemas have `users`, and one of them has `seen`.
            (
                "go",
                go("SELECT nme, name, seen FROM users"),
                vec![column("nme", "users")],
            ),
            (
                "go",
                go("SELECT o.totl, o.id FROM orders o JOIN users u ON u.id = o.id"),
                vec![("totl".to_string(), "Unknown column `o.totl`".to_string())],
            ),
            (
                "go",
                go("SELECT total FROM ordrs JOIN users u ON u.id = 1"),
                vec![(
                    "ordrs".to_string(),
                    "Unknown table `shop.ordrs`".to_string(),
                )],
            ),
            (
                "go",
                go("INSERT INTO orders (id, totl) VALUES (?, ?)"),
                vec![column("totl", "orders")],
            ),
            (
                "go",
                go("UPDATE orders SET totl = 1 WHERE idd = 2 AND id = 3"),
                vec![column("totl", "orders"), column("idd", "orders")],
            ),
            (
                "go",
                go("DELETE FROM orders WHERE idd = 2"),
                vec![column("idd", "orders")],
            ),
            (
                "python",
                "q = \"SELECT total FROM orders WHERE id = %s AND idd = %(value)s\"\n".to_string(),
                vec![column("idd", "orders")],
            ),
            (
                "python",
                "q = f\"SELECT id, totl FROM orders WHERE id = {value} AND id > {other}\"\n"
                    .to_string(),
                vec![column("totl", "orders")],
            ),
        ] {
            let (_window, buffer, _project) = an_editor_of(language, &text, cx).await;
            assert_eq!(marked(&buffer, cx), found, "{text}");
        }
    }

    #[gpui::test]
    async fn what_may_be_right_is_not_marked(cx: &mut TestAppContext) {
        for (language, text) in [
            ("go", "SELECT a, b FROM nowhere"),
            (
                "go",
                "SELECT total AS sum_of FROM orders GROUP BY sum_of ORDER BY sum_of",
            ),
            (
                "go",
                "SELECT TIMESTAMPDIFF(MINUTE, id, total), total + INTERVAL 1 DAY FROM orders",
            ),
            (
                "go",
                "WITH late AS (SELECT id AS x FROM orders) SELECT x FROM late",
            ),
            ("go", "SELECT nme FROM users WHERE"),
            (
                "go",
                "CREATE TEMPORARY TABLE ids (x int); SELECT x FROM ids JOIN users ON users.id = x",
            ),
            ("go", "SELECT id FROM users JOIN active_users ON true"),
            ("go", "SELECT renamed FROM users AS u(renamed)"),
            ("go", "SELECT u, users FROM users u"),
            ("python", "SELECT extra FROM users {join}"),
            ("python", "SELECT {columns} FROM orders ORDER BY late"),
            ("python", "SELECT %s FROM orders ORDER BY late"),
            ("python", "SELECT id FROM {table} WHERE nme = 1"),
            ("python", "SELECT id FROM orders_{year} JOIN users ON true"),
        ] {
            let text = match language {
                "go" => format!("package a\n\nvar q = `{text}`\n"),
                _ => format!("q = f\"{text}\"\n"),
            };
            let (_window, buffer, _project) = an_editor_of(language, &text, cx).await;
            assert_eq!(marked(&buffer, cx), [], "{text}");
        }
        for (language, text) in [
            (
                "go",
                "package a\n\nvar q = \"SELECT extra FROM users \" + join\n",
            ),
            (
                "go",
                "package a\n\nfunc f() {\n\tq := `SELECT extra FROM users`\n\tq = q + join\n}\n",
            ),
            (
                "python",
                "q = \"SELECT extra FROM users\"\nif more:\n    q += \" JOIN extras USING (id)\"\n",
            ),
            (
                "python",
                "q = (\"SELECT extra FROM users \"\n     f\"JOIN extras USING (id)\")\n",
            ),
            (
                "python",
                "q = \"SELECT extra FROM users u\"\nq += \" JOIN extras USING (id)\"\n",
            ),
            (
                "python",
                "q = (\"SELECT extra FROM users \") + \"JOIN extras USING (id)\"\n",
            ),
        ] {
            let (_window, buffer, _project) = an_editor_of(language, text, cx).await;
            assert_eq!(marked(&buffer, cx), [], "{text}");
        }
    }

    #[gpui::test]
    async fn a_mark_goes_when_the_name_or_the_schema_is_right(cx: &mut TestAppContext) {
        let text = "package a\n\nvar q = `SELECT nme FROM orders`\n";
        let (_window, buffer, _project) = an_editor(text, cx).await;
        assert_eq!(marked(&buffer, cx).len(), 1);

        let at = text.find("nme").expect("it is written");
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(at..at + 3, "total")], None, cx);
        });
        assert_eq!(marked(&buffer, cx), []);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(at..at + 5, "price")], None, cx);
        });
        assert_eq!(marked(&buffer, cx).len(), 1);

        // A table that the program makes hides the one of the schema.
        let made = "var made = `CREATE TEMPORARY TABLE orders (price int)`\n";
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(buffer.len()..buffer.len(), made)], None, cx);
        });
        assert_eq!(marked(&buffer, cx), []);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(buffer.len() - made.len()..buffer.len(), "")], None, cx);
        });
        assert_eq!(marked(&buffer, cx).len(), 1);

        let store = cx
            .update(|cx| DatabaseStore::global(cx))
            .expect("the store is there");
        store.update(cx, |store, cx| {
            for conn in store.connections.iter_mut() {
                let orders = ("shop".to_string(), "orders".to_string());
                if let Some(columns) = conn.expanded_tables.remove(&orders) {
                    let mut columns = columns.to_vec();
                    let mut price = columns[0].clone();
                    price.name = "price".to_string();
                    columns.push(price);
                    conn.expanded_tables.insert(orders, columns.into());
                }
            }
            cx.notify();
        });
        assert_eq!(marked(&buffer, cx), []);
    }

    #[gpui::test]
    async fn the_sql_of_a_program_is_completed_by_the_schema(cx: &mut TestAppContext) {
        for (text, offered, not_offered, written) in [
            (
                "package a\n\nvar q = `SELECT o.| FROM orders o`\n",
                "total",
                "seen",
                "total",
            ),
            (
                "package a\n\nvar q = `SELECT | FROM orders`\n",
                "total",
                "seen",
                "total",
            ),
            (
                "package a\n\nvar q = `SELECT 1 FROM orders o WHERE o.to|`\n",
                "total",
                "seen",
                "total",
            ),
            (
                "package a\n\nvar q = \"SELECT e.| FROM events e\"\n",
                "Written At",
                "total",
                "\\\"Written At\\\"",
            ),
            (
                "package a\n\nvar q = \"SELECT \\\"Wri| FROM events e\"\n",
                "Written At",
                "total",
                "Written At",
            ),
            (
                "package a\n\nvar q = `SELECT e.| FROM events e`\n",
                "Written At",
                "total",
                "\"Written At\"",
            ),
        ] {
            let at = text.find('|').expect("the cursor");
            let (_window, buffer, project) = an_editor(&text.replace('|', ""), cx).await;
            let responses = project
                .update(cx, |project, cx| {
                    project.completions(
                        &buffer,
                        at,
                        CompletionContext {
                            trigger_kind: lsp::CompletionTriggerKind::INVOKED,
                            trigger_character: None,
                        },
                        cx,
                    )
                })
                .await
                .expect("the project answers");
            let completions: Vec<(String, String)> = responses
                .iter()
                .flat_map(|response| &response.completions)
                .map(|one| (one.label.text.clone(), one.new_text.clone()))
                .collect();
            assert_eq!(
                completions
                    .iter()
                    .find(|(label, _)| label == offered)
                    .map(|(_, written)| written.as_str()),
                Some(written),
                "{text}: {completions:?}"
            );
            assert!(!completions.iter().any(|(label, _)| label == not_offered));
        }
    }

    /// An editor in which `typed` has been typed at the `|` of a file of a project, with the
    /// Database Explorer beside it and the shop connected.
    async fn typing_in(
        path: &str,
        text: &str,
        typed: &str,
        cx: &mut TestAppContext,
    ) -> (Entity<Editor>, VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let (store, [shop, _]) = two_schemas(cx);
        store.update(cx, |store, _| store.active_connection_id = Some(shop));
        cx.update(|cx| cx.set_global(GlobalDatabaseStore(store)));

        let files = fs::FakeFs::new(cx.executor());
        files
            .insert_tree("/shop", serde_json::json!({ path: text.replace('|', "") }))
            .await;
        let project = Project::test(files, ["/shop".as_ref()], cx).await;
        project.read_with(cx, |project, _| {
            for language in ["go", "sql"] {
                project.languages().add(grammar(language));
            }
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let panel = workspace
            .update_in(&mut cx, |_, window, cx| {
                cx.spawn_in(window, async move |workspace, cx| {
                    DatabasePanel::load(workspace, cx.clone()).await
                })
            })
            .await
            .expect("the panel loads");
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel, window, cx);
        });
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    std::path::Path::new("/shop").join(path),
                    OpenOptions::default(),
                    window,
                    cx,
                )
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        cx.run_until_parked();

        let at = MultiBufferOffset(text.find('|').expect("the cursor"));
        editor.update_in(&mut cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([at..at]);
            });
        });
        cx.simulate_input(typed);
        cx.run_until_parked();
        (editor, cx)
    }

    /// Everything the menu could show, in no order.
    async fn offered_while_typing(
        path: &str,
        text: &str,
        typed: &str,
        cx: &mut TestAppContext,
    ) -> Vec<String> {
        let (editor, cx) = typing_in(path, text, typed, cx).await;
        editor.read_with(&cx, |editor, _| {
            editor
                .current_completions()
                .unwrap_or_default()
                .into_iter()
                .map(|completion| completion.new_text)
                .collect()
        })
    }

    #[gpui::test]
    async fn the_code_beside_the_database_explorer_is_still_completed(cx: &mut TestAppContext) {
        const GO: &str = "package main\n\nconst byCustomer = 1\n\nfunc main() {\n\t|\n}\n";
        let offered = offered_while_typing("main.go", GO, "byCus", cx).await;
        assert!(offered.contains(&"byCustomer".to_string()), "{offered:?}");
        assert!(!offered.contains(&"SELECT".to_string()), "{offered:?}");
    }

    #[gpui::test]
    async fn a_dot_in_the_sql_of_a_program_opens_the_menu(cx: &mut TestAppContext) {
        const GO: &str = "package main\n\nvar q = `SELECT o| FROM orders o`\n";
        let offered = offered_while_typing("main.go", GO, ".", cx).await;
        assert_eq!(offered, ["id", "total"]);
    }

    #[gpui::test]
    async fn the_menu_stays_closed_elsewhere_in_the_strings_of_a_program(cx: &mut TestAppContext) {
        for (text, typed) in [
            ("package main\n\nvar q = `an order|`\n", "."),
            ("package main\n\nvar q = `SELECT * FROM|`\n", " "),
        ] {
            let offered = offered_while_typing("main.go", text, typed, cx).await;
            assert_eq!(offered, Vec::<String>::new(), "{text}");
        }
    }

    #[gpui::test]
    async fn an_sql_file_of_a_project_is_completed_like_a_console(cx: &mut TestAppContext) {
        const SQL: &str = "SELECT seen FROM events;\nSELECT * FROM|;\n";
        let offered = offered_while_typing("report.sql", SQL, " ", cx).await;
        assert!(
            offered.iter().any(|name| name == "orders"),
            "the tables of the connection in use: {offered:?}"
        );
        assert!(!offered.iter().any(|name| name == "events"), "{offered:?}");
    }

    #[gpui::test]
    async fn the_tables_come_before_the_words_of_the_language(cx: &mut TestAppContext) {
        let (editor, mut cx) = typing_in("report.sql", "SELECT * FROM|", " ", cx).await;
        editor.update_in(&mut cx, |editor, window, cx| {
            editor
                .confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx)
                .expect("the menu is open")
                .detach();
        });
        cx.run_until_parked();
        editor.read_with(&cx, |editor, cx| {
            assert_eq!(editor.text(cx), "SELECT * FROM orders");
        });
    }

    #[gpui::test]
    async fn a_table_in_the_sql_of_a_program_leads_to_its_text_and_shows_its_columns(
        cx: &mut TestAppContext,
    ) {
        let text = "package a\n\nfunc orders() {}\n\nvar q = `SELECT total FROM orders`\n";
        let (window, buffer, _project) = an_editor(text, cx).await;
        let provider = window
            .read_with(cx, |editor, _| editor.semantics_provider())
            .expect("the window is open")
            .expect("somebody answers");
        let at = |place: usize, cx: &mut TestAppContext| {
            buffer.read_with(cx, |buffer, _| buffer.anchor_before(place))
        };
        let in_sql = at(text.rfind("orders").expect("the table") + 2, cx);

        let links = cx
            .update(|cx| provider.definitions(&buffer, in_sql, GotoDefinitionKind::Symbol, cx))
            .expect("it leads somewhere")
            .await
            .expect("the text is read")
            .expect("there is one");
        let [link] = links.as_slice() else {
            panic!("one place: {links:?}");
        };
        cx.update(|cx| {
            assert_eq!(
                link.target.buffer.read(cx).text(),
                "CREATE TABLE shop.orders (id int)"
            );
            let origin = link.origin.as_ref().expect("where it was written");
            let origin: String = buffer
                .read(cx)
                .text_for_range(origin.range.clone())
                .collect();
            assert_eq!(origin, "orders");
        });

        let card = |place: text::Anchor, cx: &mut TestAppContext| {
            cx.update(|cx| provider.hover(&buffer, place, cx))
        };
        let hovers = card(in_sql, cx)
            .expect("it is known")
            .await
            .expect("a card");
        assert_eq!(
            hovers[0].contents[0].text,
            "**orders** · shop · Shop\n\n```\nid     int  NOT NULL, primary key\ntotal  int\n```"
        );
        let column = at(text.find("total").expect("the column") + 1, cx);
        let hovers = card(column, cx)
            .expect("it is known")
            .await
            .expect("a card");
        assert_eq!(
            hovers[0].contents[0].text,
            "`orders.total` `int` NULL\n\nshop · Shop"
        );

        // The function of the same name is none of the schema's business.
        let in_go = at(text.find("orders").expect("the function") + 2, cx);
        let is_ours = |range: Option<Range<Anchor>>| range.is_some();
        assert!(is_ours(cx.update(|cx| {
            provider.link_candidate_range(&buffer, in_sql, cx)
        })));
        assert!(!is_ours(
            cx.update(|cx| provider.link_candidate_range(&buffer, in_go, cx))
        ));
    }
}
