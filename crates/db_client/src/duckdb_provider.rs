use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use duckdb::arrow::array::{
    Array, ArrayRef, BinaryArray, LargeStringArray, StringArray, StructArray,
    TimestampMicrosecondArray, TimestampNanosecondArray,
};
use duckdb::arrow::datatypes::DataType;
use duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use duckdb::{Connection, InterruptHandle, Statement, ffi, params_from_iter};
use futures::channel::mpsc;
use futures::{SinkExt as _, StreamExt as _};
use smol::lock::Mutex as AsyncMutex;

use crate::MAX_RESULT_ROWS;
use crate::connection::{ConnectionConfig, DatabaseDriver};
use crate::interrupt::{
    Interrupt, Interrupted, RunningStatement, StatementCancelled, StatementTracker,
};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::Language;
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, FkInfo, ForeignKey, IndexInfo, ProcedureInfo,
    ProcedureKind, QueryResult, SequenceInfo, TableInfo, TableKind, TriggerInfo,
};

const DRIVER: DatabaseDriver = DatabaseDriver::DuckDb;

/// DuckDB takes 80% of the machine's memory unless it is told otherwise, and what
/// does not fit into this goes to its temporary directory. `SET memory_limit`
/// changes it.
const MEMORY_LIMIT: &str = "2GB";

/// `SET threads` changes the number.
const MOST_THREADS: usize = 8;

/// The files of a directory that get a view each.
const MOST_FILES: usize = 500;

const HOW_LONG_A_FILE_MAY_CLOSE: Duration = Duration::from_secs(60);

const BETWEEN_INTERRUPTS: Duration = Duration::from_millis(50);
const MOST_INTERRUPTS: usize = 100;

type Row = Vec<Option<String>>;

pub struct DuckDbProvider {
    /// Runs what the console sends and holds its transaction.
    console: Arc<Session>,
    /// Runs what has to be kept from writing.
    guarded: Arc<Session>,
    /// Reads the catalog, so that the tree answers while a query runs.
    tree: Arc<Session>,
    catalog: String,
    read_only: bool,
    held_since: Mutex<Option<Instant>>,
    note: Mutex<Option<(String, String)>>,
}

/// The database as this process has it open.
struct Instance {
    opened: Option<Opened>,
    refuses_writes: bool,
    /// The name DuckDB gave the database it was opened with.
    catalog: String,
}

/// Closes the database, and only then lets the file be opened again.
struct Opened {
    root: Option<Mutex<Connection>>,
    database: Option<Database>,
    file: Option<PathBuf>,
}

/// A database of [`INSTANCES`]. Every connection to it has to be closed first.
struct Database(ffi::duckdb_database);

// SAFETY: the handle is a pointer to an object that DuckDB guards with locks of its own,
// and only `Drop` changes it.
unsafe impl Send for Database {}
unsafe impl Sync for Database {}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: the handle came from DuckDB and is closed once.
        unsafe { ffi::duckdb_close(&mut self.0) };
    }
}

/// Instances made by one cache know each other's files, so that one cannot `ATTACH` what
/// another has open. The crate has no way to it but the C interface.
static INSTANCES: LazyLock<InstanceCache> = LazyLock::new(|| {
    // SAFETY: it takes nothing. The cache is never destroyed.
    InstanceCache(unsafe { ffi::duckdb_create_instance_cache() })
});

struct InstanceCache(ffi::duckdb_instance_cache);

// SAFETY: DuckDB guards the cache with a lock of its own.
unsafe impl Send for InstanceCache {}
unsafe impl Sync for InstanceCache {}

impl InstanceCache {
    /// Opens the database at `path`. The error is DuckDB's own text.
    fn open(&self, path: &str, settings: &[(&str, String)]) -> Result<(Database, Connection)> {
        let path = CString::new(path)?;
        let settings = settings
            .iter()
            .map(|(name, value)| Ok((CString::new(*name)?, CString::new(value.as_str())?)))
            .collect::<Result<Vec<_>>>()?;
        let mut database = Database(std::ptr::null_mut());
        // SAFETY: the strings outlive the calls, the settings are destroyed after the only
        // call that reads them, and the error is copied before it is freed.
        unsafe {
            let mut config: ffi::duckdb_config = std::ptr::null_mut();
            let mut message: *mut std::os::raw::c_char = std::ptr::null_mut();
            if ffi::duckdb_create_config(&mut config) != ffi::DuckDBSuccess {
                bail!("DuckDB cannot make a configuration");
            }
            let refused = settings.iter().find(|(name, value)| {
                ffi::duckdb_set_config(config, name.as_ptr(), value.as_ptr()) != ffi::DuckDBSuccess
            });
            let state = match refused {
                Some(_) => ffi::DuckDBError,
                None => ffi::duckdb_get_or_create_from_cache(
                    self.0,
                    path.as_ptr(),
                    &mut database.0,
                    config,
                    &mut message,
                ),
            };
            ffi::duckdb_destroy_config(&mut config);
            if let Some((name, value)) = refused {
                bail!("DuckDB refuses the setting {name:?} = {value:?}");
            }
            if state != ffi::DuckDBSuccess {
                if message.is_null() {
                    bail!("DuckDB does not say why the database cannot be opened");
                }
                let text = CStr::from_ptr(message).to_string_lossy().into_owned();
                ffi::duckdb_free(message.cast());
                bail!(text);
            }
            let connection = Connection::open_from_raw(database.0).map_err(failure)?;
            Ok((database, connection))
        }
    }
}

/// Files open in this process. The lock DuckDB takes on a file is one of the process,
/// so a second instance on the same file would get it as well and spoil the data.
static OPEN_FILES: LazyLock<OpenFiles> = LazyLock::new(OpenFiles::default);

#[derive(Default)]
struct OpenFiles {
    instances: Mutex<HashMap<PathBuf, Weak<Instance>>>,
    one_was_closed: Condvar,
}

struct Session {
    connection: Mutex<Connection>,
    interrupt: Arc<InterruptHandle>,
    tracker: StatementTracker,
    turn: AsyncMutex<()>,
    running: Mutex<Option<(String, Arc<AtomicBool>)>>,
    schema: Mutex<Option<String>>,
    // The last field, so that the connection is closed before the database is.
    instance: Arc<Instance>,
}

#[derive(Debug, PartialEq)]
enum Source {
    Memory,
    Database(PathBuf),
    /// A view is made in memory for each of these.
    Files(Vec<PathBuf>),
}

enum Part {
    Columns(Vec<String>),
    Rows(Vec<Row>),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The message alone: the crate gives every error a cause that says "unknown error code".
fn failure(error: duckdb::Error) -> anyhow::Error {
    anyhow!("{error}")
}

fn going_on(stopped: &AtomicBool) -> Result<()> {
    if stopped.load(Ordering::SeqCst) {
        return Err(StatementCancelled.into());
    }
    Ok(())
}

fn quote_path(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .with_context(|| format!("the path {} is not valid text", path.display()))?;
    Ok(DRIVER.quote_string(path))
}

impl Source {
    fn of(host: &str) -> Result<Self> {
        let host = host.trim();
        if host.is_empty() || host == ":memory:" {
            return Ok(Source::Memory);
        }
        let lower = host.to_lowercase();
        if lower.starts_with("md:") || lower.starts_with("motherduck:") {
            bail!(
                "MotherDuck is not supported: it needs an extension that is not part of the \
                 DuckDB built into the editor"
            );
        }
        if lower.contains("://") {
            bail!("only local files can be opened, and `{host}` is an address");
        }
        let path = std::path::absolute(host)
            .with_context(|| format!("`{host}` cannot be read as a path"))?;
        let Ok(metadata) = std::fs::metadata(&path) else {
            bail!(
                "there is no file at `{}`. To create a database, leave the path empty and run \
                 ATTACH '<path>' in the console, then connect to the file",
                path.display()
            );
        };
        if metadata.is_dir() {
            return Ok(Source::Files(data_files_of(&path)?));
        }
        if reader_of(&path).is_some() {
            return Ok(Source::Files(vec![path]));
        }
        Ok(Source::Database(path))
    }
}

/// The function that reads such a file, and the name of the file without what says so.
fn reader_of(path: &Path) -> Option<(&'static str, String)> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_lowercase();
    let unpacked = [".gz", ".zst"]
        .iter()
        .find_map(|packed| lower.strip_suffix(packed))
        .unwrap_or(&lower);
    [
        (".parquet", "read_parquet"),
        (".csv", "read_csv"),
        (".tsv", "read_csv"),
        (".json", "read_json"),
        (".jsonl", "read_json"),
        (".ndjson", "read_json"),
    ]
    .into_iter()
    .filter(|(ending, _)| *ending != ".parquet" || unpacked.len() == lower.len())
    .find_map(|(ending, reader)| {
        let stem = unpacked.strip_suffix(ending)?;
        let stem = name.get(..stem.len()).filter(|stem| !stem.is_empty())?;
        Some((reader, stem.to_string()))
    })
}

fn data_files_of(directory: &Path) -> Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(directory)
        .with_context(|| format!("cannot list `{}`", directory.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("cannot list `{}`", directory.display()))?
            .path();
        let is_hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if !is_hidden && path.is_file() && reader_of(&path).is_some() {
            files.push(path);
        }
    }
    ensure!(
        !files.is_empty(),
        "there are no Parquet, CSV or JSON files in `{}`",
        directory.display()
    );
    files.sort();
    if files.len() > MOST_FILES {
        log::warn!(
            "only the first {MOST_FILES} of {} data files get a view",
            files.len()
        );
        files.truncate(MOST_FILES);
    }
    Ok(files)
}

/// The statement for each file and the file it is for. A name that is taken gets the
/// format of its file, and a number where that is taken too.
fn view_statements(files: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
    let mut taken = HashSet::new();
    let mut statements = Vec::new();
    for path in files {
        let Some((reader, stem)) = reader_of(path) else {
            continue;
        };
        let format = reader.trim_start_matches("read_");
        let mut name = stem.clone();
        let mut number = 1;
        while !taken.insert(name.to_lowercase()) {
            name = if number == 1 {
                format!("{stem}_{format}")
            } else {
                format!("{stem}_{format}_{number}")
            };
            number += 1;
        }
        statements.push((
            path.clone(),
            format!(
                "CREATE VIEW {} AS SELECT * FROM {reader}({})",
                DRIVER.quote_identifier(&name),
                quote_path(path)?
            ),
        ));
    }
    Ok(statements)
}

fn settings(is_a_file: bool, read_only: bool) -> Vec<(&'static str, String)> {
    let threads = std::thread::available_parallelism()
        .map_or(2, |count| count.get() / 2)
        .clamp(1, MOST_THREADS);
    let mut settings = vec![
        ("memory_limit", MEMORY_LIMIT.to_string()),
        ("threads", threads.to_string()),
        // Nothing is downloaded unless the user runs `INSTALL`.
        ("autoinstall_known_extensions", "false".to_string()),
        ("autoload_known_extensions", "true".to_string()),
    ];
    if !is_a_file || read_only {
        // Otherwise it is `.tmp` in the working directory, or stands beside the file.
        let directory = std::env::temp_dir().join("db_client_duckdb");
        if let Some(directory) = directory.to_str() {
            settings.push(("temp_directory", directory.to_string()));
        }
    }
    if is_a_file {
        let mode = if read_only { "READ_ONLY" } else { "READ_WRITE" };
        settings.push(("access_mode", mode.to_string()));
        if read_only {
            // After it the temporary directory cannot be set any more.
            settings.push(("enable_external_access", "false".to_string()));
        }
    }
    settings
}

/// What to do about a file that is in use, or the error as it is.
fn explain_the_lock(message: &str, path: &Path) -> String {
    if message.contains("Unique file handle conflict") {
        return format!(
            "`{}` is attached in another connection of the editor. DETACH it there first",
            path.display()
        );
    }
    let is_locked = message.contains("Conflicting lock is held in ")
        || message.contains("being used by another process");
    if !is_locked {
        return message.to_string();
    }
    let holder = message
        .split_once("Conflicting lock is held in ")
        .map(|(_, holder)| {
            let end = holder
                .find(". However")
                .or_else(|| holder.find(". See also"))
                .unwrap_or(holder.len());
            format!(" ({})", holder.get(..end).unwrap_or(holder))
        })
        .unwrap_or_default();
    let advice = if message.contains("in read-only mode") {
        "It is only read there, so a connection marked read-only can open it as well."
    } else {
        "While a process may write to the file, no other one can open it, not even to read: \
         close it there first. If both only read it, mark the connection read-only here and \
         open the file read-only there."
    };
    format!(
        "`{}` is in use by another process{holder}. {advice}",
        path.display()
    )
}

impl OpenFiles {
    /// The instance that has `path` open, or a new one.
    fn open(&self, path: &Path, read_only: bool) -> Result<Arc<Instance>> {
        let key = std::fs::canonicalize(path)
            .with_context(|| format!("cannot find `{}`", path.display()))?;
        let mut instances = lock(&self.instances);
        let started = Instant::now();
        loop {
            match instances.get(&key).map(Weak::upgrade) {
                None => break,
                Some(Some(instance)) => {
                    drop(instances);
                    ensure!(
                        read_only || !instance.refuses_writes,
                        "`{}` is open read-only in another connection of the editor. Disconnect \
                         that one to open the file for writing",
                        path.display()
                    );
                    return Ok(instance);
                }
                Some(None) => {
                    ensure!(
                        started.elapsed() < HOW_LONG_A_FILE_MAY_CLOSE,
                        "`{}` is still being closed. Try again in a moment",
                        path.display()
                    );
                    instances = self
                        .one_was_closed
                        .wait_timeout(instances, Duration::from_millis(200))
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
            }
        }
        let text = path
            .to_str()
            .with_context(|| format!("the path {} is not valid text", path.display()))?;
        let (database, root) = INSTANCES
            .open(text, &settings(true, read_only))
            .map_err(|error| anyhow!(explain_the_lock(&error.to_string(), path)))?;
        let instance = Arc::new(Instance {
            catalog: name_of_the_catalog(&root)?,
            refuses_writes: read_only,
            opened: Some(Opened {
                root: Some(Mutex::new(root)),
                database: Some(database),
                file: Some(key.clone()),
            }),
        });
        instances.insert(key, Arc::downgrade(&instance));
        Ok(instance)
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        drop(self.root.take());
        drop(self.database.take());
        if let Some(file) = self.file.take() {
            lock(&OPEN_FILES.instances).remove(&file);
            OPEN_FILES.one_was_closed.notify_all();
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Closing writes the log into the file, which can take a while.
        if let Some(opened) = self.opened.take()
            && let Err(error) = std::thread::Builder::new()
                .name("duckdb-close".to_string())
                .spawn(move || drop(opened))
        {
            log::error!("a DuckDB database was closed without a thread of its own: {error}");
        }
    }
}

fn name_of_the_catalog(connection: &Connection) -> Result<String> {
    read_rows(
        connection,
        "-- name: CurrentCatalog :one
         SELECT current_database()",
        &[],
    )?
    .into_iter()
    .flatten()
    .next()
    .flatten()
    .context("DuckDB did not say which database it has opened")
}

fn open(source: &Source, read_only: bool) -> Result<Arc<Instance>> {
    let files: &[PathBuf] = match source {
        Source::Database(path) => return OPEN_FILES.open(path, read_only),
        Source::Memory => &[],
        Source::Files(files) => files,
    };
    // The database has to outlive its connection, so it comes first here.
    let (database, root) = INSTANCES.open(":memory:", &settings(false, read_only))?;
    let mut made = 0;
    for (path, statement) in view_statements(files)? {
        match root.execute_batch(&statement) {
            Ok(()) => made += 1,
            Err(error) if files.len() == 1 => {
                return Err(failure(error))
                    .with_context(|| format!("cannot read `{}`", path.display()));
            }
            Err(error) => log::warn!("no view for {}: {error}", path.display()),
        }
    }
    ensure!(
        files.is_empty() || made > 0,
        "none of the {} data files could be read; the log says why",
        files.len()
    );
    if read_only {
        let allowed = files
            .iter()
            .map(|path| quote_path(path))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        root.execute_batch(&format!(
            "SET allowed_paths = [{allowed}]; SET enable_external_access = false"
        ))
        .map_err(failure)?;
    }
    Ok(Arc::new(Instance {
        catalog: name_of_the_catalog(&root)?,
        refuses_writes: false,
        opened: Some(Opened {
            root: Some(Mutex::new(root)),
            database: Some(database),
            file: None,
        }),
    }))
}

impl Session {
    fn new(instance: &Arc<Instance>) -> Result<Arc<Self>> {
        let root = instance
            .opened
            .as_ref()
            .and_then(|opened| opened.root.as_ref())
            .context("the database is closed")?;
        let connection = lock(root).try_clone().map_err(failure)?;
        Ok(Arc::new(Self {
            interrupt: connection.interrupt_handle(),
            connection: Mutex::new(connection),
            tracker: StatementTracker::new(),
            turn: AsyncMutex::new(()),
            running: Mutex::new(None),
            schema: Mutex::new(None),
            instance: instance.clone(),
        }))
    }

    /// Runs `work` on a thread that may block, after everything that came before it.
    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Session, &Connection, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let arrival = self.tracker.arrive();
        let _turn = self.turn.lock().await;
        let running = self.tracker.start(arrival)?;
        let stopped = Arc::new(AtomicBool::new(false));
        *lock(&self.running) = Some((running.tag().to_string(), stopped.clone()));
        let _stop_when_dropped = StopWhenDropped(self);
        let answer = tokio::task::spawn_blocking({
            // The whole session: it keeps the database open until the thread is done.
            let session = self.clone();
            let stopped = stopped.clone();
            move || {
                let connection = lock(&session.connection);
                going_on(&stopped)?;
                work(&session, &connection, &stopped)
            }
        })
        .await
        .context("the thread that ran the statement failed")?;
        *lock(&self.running) = None;
        match answer {
            Err(_) if stopped.load(Ordering::SeqCst) => Err(StatementCancelled.into()),
            answer => answer,
        }
    }

    /// Stops the statement of this tag, or whichever runs, and says whether it was there.
    fn stop(&self, tag: Option<&str>) -> bool {
        let running = lock(&self.running);
        let Some((current, stopped)) = running.as_ref() else {
            return false;
        };
        if tag.is_some_and(|tag| tag != current) {
            return false;
        }
        stopped.store(true, Ordering::SeqCst);
        self.interrupt.interrupt();
        true
    }

    /// DuckDB forgets an interrupt that comes before the query has begun, so it is
    /// repeated until the statement ends.
    async fn stop_for_certain(&self, statement: &RunningStatement) {
        for _ in 0..MOST_INTERRUPTS {
            let is_over = self.tracker.running().as_ref() != Some(statement);
            if !self.stop(Some(&statement.tag)) && is_over {
                return;
            }
            tokio::time::sleep(BETWEEN_INTERRUPTS).await;
        }
        log::warn!("a DuckDB statement goes on after {MOST_INTERRUPTS} interrupts");
    }

    /// Only a change of the schema is sent, so that a `USE` of the user's own stays.
    fn enter_schema(&self, connection: &Connection, entry: &str) -> Result<()> {
        if entry.is_empty() || lock(&self.schema).as_deref() == Some(entry) {
            return Ok(());
        }
        let (catalog, schema) = self.instance.locate(entry);
        connection
            .execute_batch(&format!("USE {}", quoted_name(&[&catalog, &schema])))
            .map_err(failure)?;
        *lock(&self.schema) = Some(entry.to_string());
        Ok(())
    }
}

/// Stops the statement when nobody waits for it any more.
struct StopWhenDropped<'a>(&'a Session);

impl Drop for StopWhenDropped<'_> {
    fn drop(&mut self) {
        self.0.stop(None);
        *lock(&self.0.running) = None;
    }
}

impl Instance {
    /// The database and the schema that an entry of the tree stands for.
    fn locate(&self, entry: &str) -> (String, String) {
        let (catalog, schema) = split_schema_name(entry);
        (catalog.unwrap_or_else(|| self.catalog.clone()), schema)
    }

    fn entry_of(&self, catalog: &str, schema: &str) -> String {
        let part = |name: &str| {
            if name.contains(['.', '"']) {
                DRIVER.quote_identifier(name)
            } else {
                name.to_string()
            }
        };
        if catalog == self.catalog {
            part(schema)
        } else {
            format!("{}.{}", part(catalog), part(schema))
        }
    }
}

/// The parts of an entry of the tree: `schema` of the database that is open, or
/// `database.schema` of an attached one. A part with a dot in it stands in quotes.
pub(crate) fn split_schema_name(entry: &str) -> (Option<String>, String) {
    let mut parts = vec![String::new()];
    let mut in_quotes = false;
    let mut characters = entry.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if in_quotes && character == '"' && characters.peek() == Some(&'"') {
            characters.next();
        } else if character == '"' {
            in_quotes = !in_quotes;
            continue;
        } else if character == '.' && !in_quotes && parts.len() == 1 {
            parts.push(String::new());
            continue;
        }
        if let Some(part) = parts.last_mut() {
            part.push(character);
        }
    }
    let schema = parts.pop().unwrap_or_default();
    (parts.pop(), schema)
}

fn quoted_name(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|part| DRIVER.quote_identifier(part))
        .collect::<Vec<_>>()
        .join(".")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Code {
    /// A word outside quotes, in upper case.
    Word(String),
    /// A string or a name in quotes.
    Quoted,
    Symbol(char),
}

/// The code of a statement without its comments, and where it ends.
struct Script<'a> {
    text: &'a str,
    code: Vec<Code>,
}

/// The length of a quote that `text` begins with. An open one goes to the end.
fn quoted_length(text: &str, backslash_escapes: bool) -> usize {
    let mut characters = text.char_indices();
    let Some((_, quote)) = characters.next() else {
        return 0;
    };
    let mut characters = characters.peekable();
    while let Some((index, character)) = characters.next() {
        if character == '\\' && backslash_escapes {
            characters.next();
        } else if character == quote {
            if characters.peek().map(|(_, next)| *next) != Some(quote) {
                return index + quote.len_utf8();
            }
            characters.next();
        }
    }
    text.len()
}

/// The length of a comment in `/* */`, which holds others in DuckDB.
fn comment_length(text: &str) -> usize {
    let mut depth = 0usize;
    let mut index = 0;
    while let Some(rest) = text.get(index..).filter(|rest| !rest.is_empty()) {
        if rest.starts_with("/*") {
            depth += 1;
            index += 2;
        } else if rest.starts_with("*/") {
            depth = depth.saturating_sub(1);
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    text.len()
}

/// The length of the `$tag$...$tag$` that `text` begins with.
fn dollar_quoted_length(text: &str) -> Option<usize> {
    let tag_length = text.get(1..)?.find('$')?;
    let tag = text.get(..tag_length + 2)?;
    let name = text.get(1..tag_length + 1)?;
    let is_a_tag = name
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_')
        && !name.starts_with(|first: char| first.is_ascii_digit());
    if !is_a_tag {
        return None;
    }
    let body = text.get(tag.len()..)?;
    Some(
        body.find(tag)
            .map_or(text.len(), |end| tag.len() + end + tag.len()),
    )
}

impl<'a> Script<'a> {
    fn read(sql: &'a str) -> Self {
        let mut code = Vec::new();
        let mut end = 0;
        let mut index = 0;
        while let Some(rest) = sql.get(index..)
            && let Some(first) = rest.chars().next()
        {
            if first.is_whitespace() {
                index += first.len_utf8();
                continue;
            }
            if rest.starts_with("--") {
                index += rest.find(['\n', '\r']).unwrap_or(rest.len());
                continue;
            }
            if rest.starts_with("/*") {
                index += comment_length(rest);
                continue;
            }
            let is_in_a_word = |character: char| character.is_alphanumeric() || character == '_';
            let (piece, length) = if matches!(first, '\'' | '"') {
                (Code::Quoted, quoted_length(rest, false))
            } else if matches!(first, 'e' | 'E') && rest.get(1..2) == Some("'") {
                let string = rest.get(1..).unwrap_or_default();
                (Code::Quoted, 1 + quoted_length(string, true))
            } else if let Some(length) =
                (first == '$').then(|| dollar_quoted_length(rest)).flatten()
            {
                (Code::Quoted, length)
            } else if is_in_a_word(first) {
                let length = rest
                    .find(|character: char| !is_in_a_word(character))
                    .unwrap_or(rest.len());
                let word = rest.get(..length).unwrap_or_default().to_uppercase();
                (Code::Word(word), length)
            } else {
                (Code::Symbol(first), first.len_utf8())
            };
            index += length;
            if piece != Code::Symbol(';') {
                end = index;
            }
            code.push(piece);
        }
        while code.last() == Some(&Code::Symbol(';')) {
            code.pop();
        }
        Self {
            text: sql.get(..end).unwrap_or(sql).trim_start(),
            code,
        }
    }

    /// The code of the last statement, whose answer is the answer of the script.
    fn last_statement(&self) -> &[Code] {
        self.code
            .rsplit(|code| *code == Code::Symbol(';'))
            .next()
            .unwrap_or_default()
    }

    fn has_one_statement(&self) -> bool {
        !self.code.contains(&Code::Symbol(';'))
    }

    fn has_any_word(&self, words: &[&str]) -> bool {
        self.code
            .iter()
            .any(|code| matches!(code, Code::Word(word) if words.contains(&word.as_str())))
    }

    /// Whether the answer to the last statement is rows of data, and not how many it changed.
    fn returns_rows(&self) -> bool {
        self.has_any_word(&["RETURNING"])
            || (first_word(self.last_statement()).is_some_and(|word| QUERIES.contains(&word))
                && !self.has_any_word(WRITES))
    }

    /// Whether the statement can stand in the `FROM` of another one and may be left
    /// before its last row: a write whose rows are not all read is rolled back.
    fn is_a_plain_read(&self) -> bool {
        self.has_one_statement()
            && first_word(&self.code).is_some_and(|word| QUERIES.contains(&word))
            && !self.has_any_word(WRITES)
    }
}

const WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "COPY"];

const QUERIES: &[&str] = &[
    "SELECT",
    "FROM",
    "WITH",
    "VALUES",
    "TABLE",
    "DESCRIBE",
    "SHOW",
    "SUMMARIZE",
    "PIVOT",
    "UNPIVOT",
];

fn first_word(code: &[Code]) -> Option<&str> {
    code.iter()
        .find(|code| **code != Code::Symbol('('))
        .and_then(|code| match code {
            Code::Word(word) => Some(word.as_str()),
            _ => None,
        })
}

#[derive(Debug, PartialEq, Eq)]
enum TransactionEffect {
    Begins,
    Ends,
    Leaves,
}

/// What a statement or a script does to the open transaction. DuckDB has no savepoints,
/// and a `COMMIT` that fails has rolled the transaction back.
fn effect_on_the_transaction(script: &Script<'_>) -> TransactionEffect {
    script.code.split(|code| *code == Code::Symbol(';')).fold(
        TransactionEffect::Leaves,
        |effect, statement| match first_word(statement) {
            Some("BEGIN" | "START") => TransactionEffect::Begins,
            Some("COMMIT" | "END" | "ROLLBACK" | "ABORT") => TransactionEffect::Ends,
            _ => effect,
        },
    )
}

/// The query with DuckDB itself turning every value into text, the way its shell prints
/// them. The crate cannot decode some of the types and loses digits of others.
fn as_text_query(sql: &str) -> String {
    format!("SELECT CAST(COLUMNS(*) AS VARCHAR) FROM (\n{sql}\n)")
}

/// The error of [`as_text_query`] with the lines counted as in the user's own text.
fn without_the_first_line(message: &str) -> String {
    let Some((before, after)) = message.split_once("LINE ") else {
        return message.to_string();
    };
    match after.split_once(':') {
        Some((number, rest)) => match number.parse::<usize>() {
            Ok(number) if number > 1 => format!("{before}LINE {}:{rest}", number - 1),
            _ => message.to_string(),
        },
        None => message.to_string(),
    }
}

/// Runs `sql` and hands its answer over part by part. Returns how many rows it changed
/// where it returned none.
fn run_statement(
    connection: &Connection,
    sql: &str,
    stopped: &AtomicBool,
    receive: &mut dyn FnMut(Part) -> Result<ControlFlow<()>>,
) -> Result<Option<u64>> {
    let script = Script::read(sql);
    ensure!(!script.code.is_empty(), "there is no statement to run");
    // Prepared as it stands first, so that the errors are about the user's own text.
    // It also keeps a `)` in it from ending the subquery below.
    let mut statement = connection.prepare(script.text).map_err(failure)?;
    going_on(stopped)?;

    if script.is_a_plain_read()
        && let Ok(mut as_text) = connection.prepare(&as_text_query(script.text))
    {
        going_on(stopped)?;
        drop(statement);
        let shifted = |error: duckdb::Error| anyhow!(without_the_first_line(&error.to_string()));
        as_text
            .stream_arrow([])
            .map(|_stream| ())
            .map_err(shifted)?;
        deliver(&as_text, stopped, &shifted, receive)?;
        return Ok(None);
    }

    let changed = statement.execute([]).map_err(failure)?;
    let columns = statement.column_names();
    let is_a_count = matches!(
        columns.as_slice(),
        [column] if column == "Count" || column == "Success"
    );
    if (is_a_count && !script.returns_rows()) || columns.is_empty() {
        return Ok(Some(changed as u64));
    }
    deliver(&statement, stopped, &failure, receive)?;
    Ok(None)
}

fn deliver(
    statement: &Statement<'_>,
    stopped: &AtomicBool,
    explain: &dyn Fn(duckdb::Error) -> anyhow::Error,
    receive: &mut dyn FnMut(Part) -> Result<ControlFlow<()>>,
) -> Result<()> {
    if receive(Part::Columns(statement.column_names()))?.is_break() {
        return Ok(());
    }
    while let Some(chunk) = statement.step().map_err(explain)? {
        going_on(stopped)?;
        if receive(Part::Rows(rows_of(&chunk)?))?.is_break() {
            break;
        }
    }
    Ok(())
}

fn rows_of(chunk: &StructArray) -> Result<Vec<Row>> {
    let mut columns = chunk
        .columns()
        .iter()
        .map(|column| Ok(texts_of(column.as_ref())?.into_iter()))
        .collect::<Result<Vec<_>>>()?;
    Ok((0..chunk.len())
        .map(|_| {
            columns
                .iter_mut()
                .map(|column| column.next().flatten())
                .collect()
        })
        .collect())
}

/// The values of a column as text. Mostly they are text already; the rest is what a
/// write returns and what cannot stand in a subquery.
fn texts_of(column: &dyn Array) -> Result<Vec<Option<String>>> {
    const UTC: &str = "+00:00";

    if *column.data_type() == DataType::Null {
        return Ok(vec![None; column.len()]);
    }
    if let Some(texts) = column.as_any().downcast_ref::<StringArray>() {
        return Ok(texts.iter().map(|text| text.map(str::to_string)).collect());
    }
    if let Some(texts) = column.as_any().downcast_ref::<LargeStringArray>() {
        return Ok(texts.iter().map(|text| text.map(str::to_string)).collect());
    }
    if let Some(blobs) = column.as_any().downcast_ref::<BinaryArray>() {
        return Ok(blobs.iter().map(|blob| blob.map(blob_text)).collect());
    }
    if let DataType::Timestamp(_, Some(zone)) = column.data_type()
        && zone.as_ref() != UTC
    {
        // The formatter knows offsets and no names of zones. The instants are in UTC.
        let values = column.as_any();
        let in_utc: Option<ArrayRef> = values
            .downcast_ref::<TimestampMicrosecondArray>()
            .map(|array| Arc::new(array.clone().with_timezone(UTC)) as ArrayRef)
            .or_else(|| {
                values
                    .downcast_ref::<TimestampNanosecondArray>()
                    .map(|array| Arc::new(array.clone().with_timezone(UTC)) as ArrayRef)
            });
        if let Some(in_utc) = in_utc {
            return texts_of(in_utc.as_ref());
        }
    }
    let options = FormatOptions::new()
        .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_timestamp_tz_format(Some("%Y-%m-%d %H:%M:%S%.f%:z"));
    let formatter = ArrayFormatter::try_new(column, &options)?;
    (0..column.len())
        .map(|row| {
            if column.is_null(row) {
                return Ok(None);
            }
            Ok(Some(formatter.value(row).try_to_string()?))
        })
        .collect()
}

/// Bytes the way DuckDB writes them: `\x00` for what is not printable.
fn blob_text(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b'\\' | b'\'' | b'"' => text.push_str(&format!("\\x{byte:02X}")),
            0x20..=0x7E => text.push(char::from(*byte)),
            _ => text.push_str(&format!("\\x{byte:02X}")),
        }
    }
    text
}

fn read_rows(connection: &Connection, sql: &str, parameters: &[&str]) -> Result<Vec<Row>> {
    let mut statement = connection.prepare(sql).map_err(failure)?;
    let mut rows = statement
        .query(params_from_iter(parameters.iter()))
        .map_err(failure)?;
    let width = rows
        .as_ref()
        .map_or(0, |statement| statement.column_count());
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(failure)? {
        let cells = (0..width)
            .map(|index| row.get::<_, Option<String>>(index).map_err(failure))
            .collect::<Result<Row>>()?;
        result.push(cells);
    }
    Ok(result)
}

fn text(row: &mut Row, index: usize) -> String {
    optional_text(row, index).unwrap_or_default()
}

fn optional_text(row: &mut Row, index: usize) -> Option<String> {
    row.get_mut(index).and_then(Option::take)
}

const COLUMNS: &str = "-- name: DescribeColumns :many
    SELECT table_name, column_name, data_type, is_nullable::VARCHAR, column_default,
           CASE WHEN is_generated THEN generation_expression END
    FROM duckdb_columns()
    WHERE database_name = $1 AND schema_name = $2 AND ($3::VARCHAR = '' OR table_name = $3)
    ORDER BY table_name, column_index";

const KEY_COLUMNS: &str = "-- name: DescribeKeys :many
    SELECT table_name, constraint_type, unnest(constraint_column_names)
    FROM duckdb_constraints()
    WHERE database_name = $1 AND schema_name = $2 AND ($3::VARCHAR = '' OR table_name = $3)
      AND (constraint_type IN ('PRIMARY KEY', 'FOREIGN KEY')
           OR (constraint_type = 'UNIQUE' AND len(constraint_column_names) = 1))";

/// The columns of one table, or of all in the schema where `table` is empty.
fn read_columns(
    connection: &Connection,
    catalog: &str,
    schema: &str,
    table: &str,
) -> Result<HashMap<String, Vec<ColumnInfo>>> {
    let mut keys: HashMap<(String, String), &'static str> = HashMap::new();
    for mut row in read_rows(connection, KEY_COLUMNS, &[catalog, schema, table])? {
        let key = match text(&mut row, 1).as_str() {
            "PRIMARY KEY" => "PRI",
            "UNIQUE" => "UNI",
            _ => "MUL",
        };
        let known = keys
            .entry((text(&mut row, 0), text(&mut row, 2)))
            .or_insert(key);
        if key == "PRI" || (key == "UNI" && *known == "MUL") {
            *known = key;
        }
    }
    let mut tables: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
    for mut row in read_rows(connection, COLUMNS, &[catalog, schema, table])? {
        let table = text(&mut row, 0);
        let name = text(&mut row, 1);
        let generated = optional_text(&mut row, 5);
        let column = ColumnInfo {
            column_key: keys
                .get(&(table.clone(), name.clone()))
                .map(|key| key.to_string()),
            name,
            data_type: text(&mut row, 2),
            is_nullable: text(&mut row, 3) == "true",
            default_value: optional_text(&mut row, 4),
            extra: generated
                .map(|expression| format!("GENERATED ALWAYS AS ({expression})"))
                .unwrap_or_default(),
        };
        tables.entry(table).or_default().push(column);
    }
    Ok(tables)
}

const TABLE_SCRIPT: &str = "-- name: GetTableDDL :many
    SELECT sql FROM (
        SELECT 1 AS part, table_name AS name, sql FROM duckdb_tables()
        WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
        UNION ALL
        SELECT 1, view_name, sql FROM duckdb_views()
        WHERE database_name = $1 AND schema_name = $2 AND view_name = $3
        UNION ALL
        SELECT 2, index_name, sql FROM duckdb_indexes()
        WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
        UNION ALL
        SELECT 3, trigger_name, sql FROM duckdb_triggers()
        WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
    ) WHERE sql IS NOT NULL
    ORDER BY part, name";

const SCHEMA_SCRIPT: &str = "-- name: GetSchemaDDL :many
    SELECT sql FROM (
        SELECT 1 AS part, sequence_name AS name, sql FROM duckdb_sequences()
        WHERE database_name = $1 AND schema_name = $2 AND NOT temporary
        UNION ALL
        SELECT 2, table_name, sql FROM duckdb_tables()
        WHERE database_name = $1 AND schema_name = $2 AND NOT internal AND NOT temporary
        UNION ALL
        SELECT 3, view_name, sql FROM duckdb_views()
        WHERE database_name = $1 AND schema_name = $2 AND NOT internal AND NOT temporary
        UNION ALL
        SELECT 4, index_name, sql FROM duckdb_indexes()
        WHERE database_name = $1 AND schema_name = $2
        UNION ALL
        SELECT 5, trigger_name, sql FROM duckdb_triggers()
        WHERE database_name = $1 AND schema_name = $2 AND NOT temporary
    ) WHERE sql IS NOT NULL
    ORDER BY part, name";

const TYPES: &str = "-- name: ListTypes :many
    SELECT type_name, logical_type, unnest(CASE WHEN len(labels) > 0 THEN labels ELSE [NULL] END)
    FROM duckdb_types()
    WHERE database_name = $1 AND schema_name = $2 AND NOT internal";

const MACROS: &str = "-- name: ListMacros :many
    SELECT function_name, function_type, array_to_string(parameters, ', '), macro_definition
    FROM duckdb_functions()
    WHERE database_name = $1 AND schema_name = $2 AND NOT internal
      AND function_type IN ('macro', 'table_macro')
    ORDER BY function_name";

fn statement_lines(rows: Vec<Row>) -> String {
    rows.into_iter()
        .flatten()
        .flatten()
        .map(|statement| format!("{};\n", statement.trim_end().trim_end_matches(';')))
        .collect()
}

/// `CREATE TYPE` of the types a schema has. The catalog keeps the values of an enum, and
/// of the others only what kind they are.
fn type_statements(rows: Vec<Row>) -> String {
    let mut types: Vec<(String, String, Vec<String>)> = Vec::new();
    for mut row in rows {
        let name = text(&mut row, 0);
        let label = optional_text(&mut row, 2);
        if types.last().is_none_or(|(last, _, _)| *last != name) {
            types.push((name, text(&mut row, 1), Vec::new()));
        }
        if let Some((_, _, labels)) = types.last_mut() {
            labels.extend(label);
        }
    }
    types
        .into_iter()
        .map(|(name, kind, labels)| {
            let name = DRIVER.quote_identifier(&name);
            if labels.is_empty() {
                return format!("-- The type {name} ({kind}) is not written out here.\n");
            }
            let labels: Vec<String> = labels
                .iter()
                .map(|label| DRIVER.quote_string(label))
                .collect();
            format!("CREATE TYPE {name} AS ENUM ({});\n", labels.join(", "))
        })
        .collect()
}

fn macros_of(rows: Vec<Row>) -> Vec<ProcedureInfo> {
    rows.into_iter()
        .map(|mut row| {
            let name = text(&mut row, 0);
            let table = if text(&mut row, 1) == "table_macro" {
                "TABLE "
            } else {
                ""
            };
            let parameters = text(&mut row, 2);
            let definition = optional_text(&mut row, 3).map(|definition| {
                format!(
                    "CREATE MACRO {}({parameters}) AS {table}{definition};",
                    DRIVER.quote_identifier(&name)
                )
            });
            ProcedureInfo {
                name,
                kind: ProcedureKind::Function,
                definition,
            }
        })
        .collect()
}

/// Rows of a name, whether it is unique, its kind and one of its columns, put together.
fn indexes_of(rows: Vec<Row>) -> Vec<IndexInfo> {
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for mut row in rows {
        let name = text(&mut row, 0);
        let column = optional_text(&mut row, 3);
        if indexes.last().is_none_or(|index| index.name != name) {
            indexes.push(IndexInfo {
                name,
                columns: Vec::new(),
                unique: text(&mut row, 1) == "true",
                index_type: text(&mut row, 2),
            });
        }
        if let Some(index) = indexes.last_mut() {
            index.columns.extend(column);
        }
    }
    indexes
}

impl DuckDbProvider {
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        let host = config.host.clone();
        let read_only = config.read_only;
        tokio::task::spawn_blocking(move || -> Result<Self> {
            let instance = open(&Source::of(&host)?, read_only)?;
            Ok(Self {
                console: Session::new(&instance)?,
                guarded: Session::new(&instance)?,
                tree: Session::new(&instance)?,
                catalog: instance.catalog.clone(),
                read_only,
                held_since: Mutex::new(None),
                note: Mutex::new(None),
            })
        })
        .await
        .context("the thread that opened the database failed")?
        .context("Failed to open the DuckDB database")
    }

    /// Reads the catalog with the database and the schema of `entry` as `$1` and `$2`,
    /// and `rest` after them.
    async fn catalog_rows(
        &self,
        entry: &str,
        rest: &[&str],
        sql: &'static str,
    ) -> Result<Vec<Row>> {
        let (catalog, schema) = self.tree.instance.locate(entry);
        let mut parameters = vec![catalog, schema];
        parameters.extend(rest.iter().map(|parameter| parameter.to_string()));
        self.tree
            .run(move |_, connection, _| {
                let parameters: Vec<&str> = parameters.iter().map(String::as_str).collect();
                read_rows(connection, sql, &parameters)
            })
            .await
    }

    /// Changes the schema outside the console's transaction, like the other drivers do.
    async fn change(&self, sql: String) -> Result<()> {
        ensure!(!self.read_only, "this connection is read-only");
        self.tree
            .run(move |_, connection, _| connection.execute_batch(&sql).map_err(failure))
            .await
    }

    fn name_of(&self, entry: &str, table: &str) -> String {
        let (catalog, schema) = self.tree.instance.locate(entry);
        quoted_name(&[&catalog, &schema, table])
    }

    /// Runs `sql` on the console's own connection, or where it is `guarded` in a read-only
    /// transaction of its own.
    async fn answer(
        &self,
        database: &str,
        sql: &str,
        guarded: bool,
        mut receive: impl FnMut(Part) -> Result<ControlFlow<()>> + Send + 'static,
    ) -> Result<Option<u64>> {
        let database = database.to_string();
        let sql = sql.to_string();
        if guarded {
            // The transaction keeps the databases as they are, but not `COPY` from writing
            // a file.
            crate::read_only::check_console_statement(&sql, Language::DuckDb)?;
            return self
                .guarded
                .run(move |session, connection, stopped| {
                    session.enter_schema(connection, &database)?;
                    connection
                        .execute_batch("BEGIN TRANSACTION READ ONLY")
                        .map_err(failure)?;
                    let answer = run_statement(connection, &sql, stopped, &mut receive);
                    // An interrupt that comes late must not hit the end of the transaction.
                    *lock(&session.running) = None;
                    if let Err(error) = connection.execute_batch("ROLLBACK") {
                        log::warn!("ending a read-only transaction of DuckDB: {error}");
                    }
                    answer
                })
                .await;
        }
        let effect = effect_on_the_transaction(&Script::read(&sql));
        let answer = self
            .console
            .run(move |session, connection, stopped| {
                session.enter_schema(connection, &database)?;
                run_statement(connection, &sql, stopped, &mut receive)
            })
            .await;
        match effect {
            TransactionEffect::Begins if answer.is_ok() => {
                *lock(&self.held_since) = Some(Instant::now());
            }
            TransactionEffect::Ends => *lock(&self.held_since) = None,
            TransactionEffect::Begins | TransactionEffect::Leaves => {}
        }
        answer
    }

    async fn collect(&self, database: &str, sql: &str, guarded: bool) -> Result<QueryResult> {
        struct Collected {
            columns: Vec<String>,
            rows: Vec<Row>,
            has_more: bool,
        }

        let start = Instant::now();
        let collected = Arc::new(Mutex::new(Collected {
            columns: Vec::new(),
            rows: Vec::new(),
            has_more: false,
        }));
        let changed = self
            .answer(database, sql, guarded, {
                let collected = collected.clone();
                move |part| {
                    let mut collected = lock(&collected);
                    match part {
                        Part::Columns(columns) => collected.columns = columns,
                        Part::Rows(rows) => collected.rows.extend(rows),
                    }
                    if collected.rows.len() <= MAX_RESULT_ROWS {
                        return Ok(ControlFlow::Continue(()));
                    }
                    collected.rows.truncate(MAX_RESULT_ROWS);
                    collected.has_more = true;
                    Ok(ControlFlow::Break(()))
                }
            })
            .await?;
        let (columns, rows, has_more) = {
            let mut collected = lock(&collected);
            (
                std::mem::take(&mut collected.columns),
                std::mem::take(&mut collected.rows),
                collected.has_more,
            )
        };
        *lock(&self.note) = has_more.then(|| {
            (
                sql.to_string(),
                format!("There are more rows than the {MAX_RESULT_ROWS} shown."),
            )
        });
        Ok(QueryResult {
            raw_documents: None,
            rows_affected: changed.unwrap_or(rows.len() as u64),
            columns,
            rows,
            execution_time_ms: start.elapsed().as_millis() as u64,
            timing: None,
        })
    }

    async fn stream(
        &self,
        database: &str,
        sql: &str,
        guarded: bool,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        // The thread of the query waits here for the sink, so that no more than a few
        // chunks are in memory.
        let (mut sender, mut receiver) = mpsc::channel::<Part>(1);
        let query =
            self.answer(
                database,
                sql,
                guarded,
                move |part| match futures::executor::block_on(sender.send(part)) {
                    Ok(()) => Ok(ControlFlow::Continue(())),
                    Err(_) => Ok(ControlFlow::Break(())),
                },
            );
        let session = if guarded {
            &self.guarded
        } else {
            &self.console
        };
        let delivery = async move {
            let delivered = async {
                let mut count = 0;
                while let Some(part) = receiver.next().await {
                    match part {
                        Part::Columns(columns) => sink.write_columns(&columns)?,
                        Part::Rows(rows) => {
                            for row in &rows {
                                sink.write_row(row)?;
                            }
                            count += rows.len() as u64;
                            sink.ready_for_more().await?;
                        }
                    }
                }
                anyhow::Ok(count)
            }
            .await;
            if delivered.is_err() {
                // Nobody takes the rows any more.
                session.stop(None);
            }
            delivered
        };
        let (query, delivered) = futures::join!(query, delivery);
        match (query, delivered) {
            (Err(error), Err(_)) if !error.is::<StatementCancelled>() => Err(error),
            (_, Err(error)) => Err(error),
            (query, Ok(count)) => query.map(|_| count),
        }
    }
}

#[async_trait]
impl DbProvider for DuckDbProvider {
    async fn ping(&self) -> Result<()> {
        self.tree
            .run(|_, connection, _| connection.execute_batch("SELECT 1").map_err(failure))
            .await
            .context("Ping failed")
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let catalog = self.catalog.clone();
        let rows = self
            .tree
            .run(move |_, connection, _| {
                read_rows(
                    connection,
                    "-- name: ListSchemas :many
                     SELECT database_name, schema_name
                     FROM duckdb_schemas()
                     WHERE database_name NOT IN ('system', 'temp')
                       AND schema_name NOT IN ('information_schema', 'pg_catalog')
                     ORDER BY database_name <> $1, database_name, schema_name <> 'main',
                              schema_name",
                    &[&catalog],
                )
            })
            .await
            .context("Failed to list schemas")?;
        Ok(rows
            .into_iter()
            .map(|mut row| DatabaseInfo {
                name: self
                    .tree
                    .instance
                    .entry_of(&text(&mut row, 0), &text(&mut row, 1)),
            })
            .collect())
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let rows = self
            .catalog_rows(
                database,
                &[],
                "-- name: ListTables :many
                 SELECT name, kind FROM (
                     SELECT table_name AS name, 'table' AS kind FROM duckdb_tables()
                     WHERE database_name = $1 AND schema_name = $2
                       AND NOT internal AND NOT temporary
                     UNION ALL
                     SELECT view_name, 'view' FROM duckdb_views()
                     WHERE database_name = $1 AND schema_name = $2
                       AND NOT internal AND NOT temporary
                 ) ORDER BY name",
            )
            .await
            .context("Failed to list tables")?;
        Ok(rows
            .into_iter()
            .map(|mut row| TableInfo {
                name: text(&mut row, 0),
                kind: if text(&mut row, 1) == "view" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let (catalog, schema) = self.tree.instance.locate(database);
        let name = table.to_string();
        let mut tables = self
            .tree
            .run(move |_, connection, _| read_columns(connection, &catalog, &schema, &name))
            .await
            .context("Failed to describe table")?;
        tables
            .remove(table)
            .with_context(|| format!("there is no table `{table}` in `{database}`"))
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let (catalog, schema) = self.tree.instance.locate(database);
        let mut columns = self
            .tree
            .run(move |_, connection, _| read_columns(connection, &catalog, &schema, ""))
            .await
            .context("Failed to describe the schema")?;
        columns.retain(|table, _| tables.contains(table));
        Ok(columns)
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let (catalog, schema) = self.tree.instance.locate(database);
        let types = self.catalog_rows(database, &[], TYPES).await?;
        let objects = self.catalog_rows(database, &[], SCHEMA_SCRIPT).await?;
        let mut script = if schema == "main" {
            String::new()
        } else {
            format!(
                "CREATE SCHEMA IF NOT EXISTS {};\n",
                quoted_name(&[&catalog, &schema])
            )
        };
        script.push_str(&type_statements(types));
        script.push_str(&statement_lines(objects));
        for created in self.list_procedures(database).await? {
            script.push_str(&created.definition.unwrap_or_default());
            script.push('\n');
        }
        if script.is_empty() {
            script = format!("-- The schema {} is empty.\n", quoted_name(&[&schema]));
        }
        Ok(script)
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let script = statement_lines(
            self.catalog_rows(database, &[table], TABLE_SCRIPT)
                .await
                .context("Failed to read the definition of the table")?,
        );
        ensure!(
            !script.is_empty(),
            "there is no table `{table}` in `{database}`"
        );
        Ok(script)
    }

    async fn list_views(&self, database: &str) -> Result<Vec<String>> {
        Ok(self
            .list_tables(database)
            .await?
            .into_iter()
            .filter(|table| matches!(table.kind, TableKind::View))
            .map(|table| table.name)
            .collect())
    }

    /// The keys are here as well: DuckDB keeps an index for each and does not list it.
    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let mut rows = self
            .catalog_rows(
                database,
                &[table],
                "-- name: ListKeyIndexes :many
                 SELECT constraint_name, 'true', constraint_type, unnest(constraint_column_names)
                 FROM duckdb_constraints()
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
                   AND constraint_type IN ('PRIMARY KEY', 'UNIQUE')",
            )
            .await
            .context("Failed to list keys")?;
        rows.extend(
            self.catalog_rows(
                database,
                &[table],
                "-- name: ListIndexes :many
                 SELECT index_name, is_unique::VARCHAR, 'ART', unnest(expressions::VARCHAR[])
                 FROM duckdb_indexes()
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3",
            )
            .await
            .context("Failed to list indexes")?,
        );
        Ok(indexes_of(rows))
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        let rows = self
            .catalog_rows(
                database,
                &[table],
                "-- name: ListForeignKeys :many
                 SELECT constraint_name, unnest(constraint_column_names), referenced_table,
                        unnest(referenced_column_names)
                 FROM duckdb_constraints()
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
                   AND constraint_type = 'FOREIGN KEY'",
            )
            .await
            .context("Failed to list foreign keys")?;
        Ok(rows
            .into_iter()
            .map(|mut row| FkInfo {
                name: text(&mut row, 0),
                from_column: text(&mut row, 1),
                to_table: text(&mut row, 2),
                to_column: text(&mut row, 3),
            })
            .collect())
    }

    /// A key of DuckDB never leaves the schema of its table.
    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let rows = self
            .catalog_rows(
                database,
                &[],
                "-- name: ListKeysBetweenTables :many
                 SELECT constraint_name, table_name, unnest(constraint_column_names),
                        referenced_table, unnest(referenced_column_names)
                 FROM duckdb_constraints()
                 WHERE database_name = $1 AND schema_name = $2
                   AND constraint_type = 'FOREIGN KEY'",
            )
            .await
            .context("Failed to list the foreign keys of the schema")?;
        Ok(ForeignKey::from_lines(rows.into_iter().map(|mut row| {
            ForeignKey {
                name: text(&mut row, 0),
                from_database: database.to_string(),
                from_table: text(&mut row, 1),
                to_database: database.to_string(),
                to_table: text(&mut row, 3),
                columns: vec![(text(&mut row, 2), text(&mut row, 4))],
            }
        })))
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let rows = self
            .catalog_rows(
                database,
                &[table],
                "-- name: ListCheckConstraints :many
                 SELECT constraint_name, expression
                 FROM duckdb_constraints()
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
                   AND constraint_type = 'CHECK'
                 ORDER BY constraint_index",
            )
            .await
            .context("Failed to list check constraints")?;
        Ok(rows
            .into_iter()
            .map(|mut row| CheckConstraintInfo {
                name: text(&mut row, 0),
                expression: text(&mut row, 1),
            })
            .collect())
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        Ok(macros_of(
            self.catalog_rows(database, &[], MACROS)
                .await
                .context("Failed to list macros")?,
        ))
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let rows = self
            .catalog_rows(
                database,
                &[table],
                "-- name: ListTriggers :many
                 SELECT trigger_name, event_manipulation, action_timing, sql
                 FROM duckdb_triggers()
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3
                 ORDER BY trigger_name",
            )
            .await
            .context("Failed to list triggers")?;
        Ok(rows
            .into_iter()
            .map(|mut row| TriggerInfo {
                name: text(&mut row, 0),
                event: text(&mut row, 1),
                timing: text(&mut row, 2),
                table_name: table.to_string(),
                definition: optional_text(&mut row, 3),
            })
            .collect())
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        let rows = self
            .catalog_rows(
                database,
                &[],
                "-- name: ListSequences :many
                 SELECT sequence_name, last_value::VARCHAR, increment_by::VARCHAR
                 FROM duckdb_sequences()
                 WHERE database_name = $1 AND schema_name = $2 AND NOT temporary
                 ORDER BY sequence_name",
            )
            .await
            .context("Failed to list sequences")?;
        Ok(rows
            .into_iter()
            .map(|mut row| SequenceInfo {
                name: text(&mut row, 0),
                current_value: text(&mut row, 1).parse().ok(),
                increment: text(&mut row, 2).parse().ok(),
            })
            .collect())
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        self.change(format!("DELETE FROM {}", self.name_of(database, table)))
            .await
            .context("Failed to truncate table")
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let is_a_view = self
            .list_views(database)
            .await?
            .iter()
            .any(|view| view == table);
        let kind = if is_a_view { "VIEW" } else { "TABLE" };
        self.change(format!("DROP {kind} {}", self.name_of(database, table)))
            .await
            .context("Failed to drop table")
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let is_a_view = self
            .list_views(database)
            .await?
            .iter()
            .any(|view| view == old_name);
        let kind = if is_a_view { "VIEW" } else { "TABLE" };
        self.change(format!(
            "ALTER {kind} {} RENAME TO {}",
            self.name_of(database, old_name),
            DRIVER.quote_identifier(new_name)
        ))
        .await
        .context("Failed to rename table")
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.collect(database, sql, self.read_only).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream(database, sql, self.read_only, sink).await
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        crate::read_only::check_sql(query, Language::DuckDb)?;
        self.collect(database, query, true).await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.collect(database, sql, true).await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.stream(database, sql, true, sink).await
    }

    fn holds_transactions(&self) -> bool {
        !self.read_only
    }

    /// `abandoned_after` has nothing to do here: the transaction lives in this process
    /// and ends with it, and what it wrote is not in the file until it is committed.
    async fn begin_transaction(
        &self,
        _database: &str,
        _abandoned_after: Option<Duration>,
    ) -> Result<()> {
        ensure!(!self.read_only, "this connection is read-only");
        ensure!(
            self.transaction_open_since().is_none(),
            "a transaction is already open on this connection"
        );
        self.console
            .run(|_, connection, _| {
                connection
                    .execute_batch("BEGIN TRANSACTION")
                    .map_err(failure)
            })
            .await
            .context("Failed to begin transaction")?;
        *lock(&self.held_since) = Some(Instant::now());
        Ok(())
    }

    async fn commit_transaction(&self) -> Result<()> {
        ensure!(
            lock(&self.held_since).take().is_some(),
            "no transaction is open on this connection"
        );
        self.console
            .run(|_, connection, _| {
                let committed = connection.execute_batch("COMMIT").map_err(failure);
                if committed.is_err() {
                    // One that is broken has to be rolled back before the next can begin.
                    if let Err(error) = connection.execute_batch("ROLLBACK") {
                        log::debug!("nothing was left of the transaction: {error}");
                    }
                }
                committed
            })
            .await
            .context("Failed to commit transaction")
    }

    async fn rollback_transaction(&self) -> Result<()> {
        if lock(&self.held_since).take().is_none() {
            return Ok(());
        }
        self.console
            .run(
                |_, connection, _| match connection.execute_batch("ROLLBACK") {
                    Err(error) if !error.to_string().contains("no transaction is active") => {
                        Err(failure(error))
                    }
                    _ => Ok(()),
                },
            )
            .await
            .context("Failed to roll back transaction")
    }

    fn transaction_open_since(&self) -> Option<Instant> {
        *lock(&self.held_since)
    }

    fn take_notes(&self, sql: &str) -> Vec<String> {
        let mut note = lock(&self.note);
        if note.as_ref().is_some_and(|(noted, _)| noted == sql) {
            note.take().map(|(_, note)| note).into_iter().collect()
        } else {
            Vec::new()
        }
    }

    fn can_interrupt(&self) -> bool {
        true
    }

    /// There is no session to end apart from the statement, so both ways are the same.
    async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
        let mut answer = Interrupted::NothingRunning;
        for session in [&self.console, &self.guarded] {
            if let Some(statement) = session.tracker.cancel() {
                answer = Interrupted::Requested;
                session.stop_for_certain(&statement).await;
            }
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn connect(host: &Path, read_only: bool) -> Result<DuckDbProvider> {
        DuckDbProvider::connect(&ConnectionConfig {
            driver: DRIVER,
            host: host.to_str().expect("a test path is text").to_string(),
            read_only,
            ..ConnectionConfig::default()
        })
        .await
    }

    async fn in_memory() -> DuckDbProvider {
        connect(Path::new(""), false)
            .await
            .expect("a database in memory opens")
    }

    async fn run(provider: &DuckDbProvider, sql: &str) -> QueryResult {
        match provider.execute_query("main", sql).await {
            Ok(result) => result,
            Err(error) => panic!("{sql}: {error:#}"),
        }
    }

    async fn refusal(provider: &DuckDbProvider, sql: &str) -> String {
        match provider.execute_query("main", sql).await {
            Ok(_) => panic!("it was let through: {sql}"),
            Err(error) => format!("{error:#}"),
        }
    }

    fn cell(result: &QueryResult) -> Option<&str> {
        result.rows.first()?.first()?.as_deref()
    }

    /// A file with a small shop in it, closed again.
    async fn a_shop(directory: &Path) -> PathBuf {
        let path = directory.join("shop.duckdb");
        let memory = in_memory().await;
        run(
            &memory,
            &format!("ATTACH {} AS made", quote_path(&path).expect("a path")),
        )
        .await;
        run(
            &memory,
            "CREATE TABLE made.main.orders (id INTEGER PRIMARY KEY, city VARCHAR, total DECIMAL(10, 2))",
        )
        .await;
        run(
            &memory,
            "INSERT INTO made.main.orders VALUES (1, 'Rīga', 10.50), (2, NULL, 0.05)",
        )
        .await;
        run(&memory, "DETACH made").await;
        path
    }

    #[test]
    fn a_path_says_what_is_opened() {
        assert_eq!(Source::of(" ").expect("memory"), Source::Memory);
        assert_eq!(Source::of(":memory:").expect("memory"), Source::Memory);
        for (host, expected) in [
            ("md:shop", "MotherDuck is not supported"),
            ("s3://bucket/a.parquet", "only local files"),
            ("/no/such/shop.duckdb", "there is no file"),
        ] {
            let error = Source::of(host).expect_err(host).to_string();
            assert!(error.contains(expected), "{host}: {error}");
        }
    }

    #[test]
    fn a_data_file_is_known_by_its_name() {
        for (name, expected) in [
            ("Orders.CSV", Some(("read_csv", "Orders"))),
            ("orders.csv.gz", Some(("read_csv", "orders"))),
            ("a.b.ndjson", Some(("read_json", "a.b"))),
            ("t.parquet", Some(("read_parquet", "t"))),
            ("t.parquet.gz", None),
            (".csv", None),
            ("shop.duckdb", None),
        ] {
            assert_eq!(
                reader_of(Path::new(name)),
                expected.map(|(reader, stem)| (reader, stem.to_string())),
                "{name}"
            );
        }
    }

    #[test]
    fn views_of_files_with_the_same_name_get_names_of_their_own() {
        let files: Vec<PathBuf> = ["/d/a.csv", "/d/a.json", "/d/a.tsv", "/d/it's \"b\".parquet"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let statements: Vec<String> = view_statements(&files)
            .expect("the paths are text")
            .into_iter()
            .map(|(_, statement)| statement)
            .collect();
        assert_eq!(
            statements,
            [
                "CREATE VIEW \"a\" AS SELECT * FROM read_csv('/d/a.csv')",
                "CREATE VIEW \"a_json\" AS SELECT * FROM read_json('/d/a.json')",
                "CREATE VIEW \"a_csv\" AS SELECT * FROM read_csv('/d/a.tsv')",
                "CREATE VIEW \"it's \"\"b\"\"\" AS SELECT * FROM read_parquet('/d/it''s \"b\".parquet')",
            ]
        );
    }

    #[test]
    fn the_code_of_a_script_ends_before_its_semicolon_and_its_last_comment() {
        let script =
            Script::read("-- all\nSELECT ';', $$a;b$$, E'\\'', \"x;\" /* ; /* */ */ ; -- x");
        assert_eq!(script.text, "-- all\nSELECT ';', $$a;b$$, E'\\'', \"x;\"");
        assert!(script.has_one_statement());
        assert!(script.is_a_plain_read());
        assert!(Script::read(" ; -- nothing").code.is_empty());
        for (sql, is_a_plain_read) in [
            ("FROM t", true),
            ("(SELECT 1) UNION ALL (SELECT 2)", true),
            ("WITH a AS (SELECT 1) SELECT * FROM a", true),
            ("WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a", false),
            ("SELECT 1; SELECT 2", false),
            ("EXPLAIN SELECT 1", false),
            ("INSERT INTO t VALUES ($1)", false),
        ] {
            assert_eq!(
                Script::read(sql).is_a_plain_read(),
                is_a_plain_read,
                "{sql}"
            );
        }
    }

    #[test]
    fn a_statement_begins_or_ends_the_transaction() {
        for (sql, effect) in [
            ("begin", TransactionEffect::Begins),
            ("START TRANSACTION;", TransactionEffect::Begins),
            ("/* done */ COMMIT", TransactionEffect::Ends),
            ("ABORT", TransactionEffect::Ends),
            (
                "BEGIN; INSERT INTO t VALUES (1); COMMIT;",
                TransactionEffect::Ends,
            ),
            ("SELECT 'BEGIN'", TransactionEffect::Leaves),
        ] {
            assert_eq!(
                effect_on_the_transaction(&Script::read(sql)),
                effect,
                "{sql}"
            );
        }
    }

    #[test]
    fn an_entry_of_the_tree_names_the_attached_database() {
        for (entry, catalog, schema) in [
            ("main", None, "main"),
            ("other.main", Some("other"), "main"),
            ("\"v1.2\".\"a \"\"b\"\"\"", Some("v1.2"), "a \"b\""),
        ] {
            assert_eq!(
                split_schema_name(entry),
                (catalog.map(str::to_string), schema.to_string()),
                "{entry}"
            );
        }
    }

    #[test]
    fn a_locked_file_is_explained() {
        let path = Path::new("/d/shop.duckdb");
        let writer = explain_the_lock(
            "IO Error: Could not set lock on file \"/d/shop.duckdb\": Conflicting lock is held in \
             /usr/bin/python3 (PID 42). See also https://duckdb.org/docs/current/connect/concurrency",
            path,
        );
        assert!(writer.contains("(/usr/bin/python3 (PID 42))"), "{writer}");
        assert!(writer.contains("close it there first"), "{writer}");
        let reader = explain_the_lock(
            "IO Error: Could not set lock on file \"/d/shop.duckdb\": Conflicting lock is held in \
             /usr/bin/python3 (PID 42). However, you would be able to open this database in \
             read-only mode, e.g. by using the -readonly parameter in the CLI. See also https://a",
            path,
        );
        assert!(
            reader.contains("marked read-only can open it as well"),
            "{reader}"
        );
        assert_eq!(explain_the_lock("IO Error: no", path), "IO Error: no");
        assert!(
            explain_the_lock("Resource Error: Unique file handle conflict: x", path)
                .contains("DETACH it there first")
        );
    }

    #[test]
    fn an_error_counts_the_lines_of_the_users_text() {
        assert_eq!(
            without_the_first_line("Conversion Error: x\nLINE 3: SELECT a"),
            "Conversion Error: x\nLINE 2: SELECT a"
        );
        assert_eq!(without_the_first_line("LINE one"), "LINE one");
    }

    #[tokio::test]
    async fn every_type_is_shown_without_loss() {
        let provider = in_memory().await;
        for (value, expected) in [
            ("true", "true"),
            (
                "170141183460469231731687303715884105727::HUGEINT",
                "170141183460469231731687303715884105727",
            ),
            (
                "340282366920938463463374607431768211455::UHUGEINT",
                "340282366920938463463374607431768211455",
            ),
            (
                "[340282366920938463463374607431768211455::UHUGEINT]",
                "[340282366920938463463374607431768211455]",
            ),
            (
                "'12345678901234567890.123456789012345678'::DECIMAL(38, 18)",
                "12345678901234567890.123456789012345678",
            ),
            ("0.1::DOUBLE", "0.1"),
            ("DATE '2024-02-29'", "2024-02-29"),
            ("'2024-02-29 12:34:56'::TIMESTAMP_S", "2024-02-29 12:34:56"),
            (
                "'2024-02-29 12:34:56.123'::TIMESTAMP_MS",
                "2024-02-29 12:34:56.123",
            ),
            (
                "'2024-02-29 12:34:56.123456789'::TIMESTAMP_NS",
                "2024-02-29 12:34:56.123456789",
            ),
            ("TIME '12:34:56.5'", "12:34:56.5"),
            ("'12:34:56.123456789'::TIME_NS", "12:34:56.123456789"),
            ("'12:34:56+02'::TIMETZ", "12:34:56+02"),
            ("INTERVAL '14 months 3 days'", "1 year 2 months 3 days"),
            (
                "'4ac7a9e9-607c-4c8a-84f3-843f0191e3fd'::UUID",
                "4ac7a9e9-607c-4c8a-84f3-843f0191e3fd",
            ),
            ("'\\xAA\\x00b'::BLOB", "\\xAA\\x00b"),
            ("'0101'::BIT", "0101"),
            ("'b'::ENUM('a', 'b')", "b"),
            ("[1, NULL, 3]", "[1, NULL, 3]"),
            ("[[1, 2], [3]]", "[[1, 2], [3]]"),
            ("[1, 2]::INTEGER[2]", "[1, 2]"),
            ("{'a': 1, 'b': NULL}", "{'a': 1, 'b': NULL}"),
            ("MAP {'k': 1}", "{k=1}"),
            ("union_value(number := 5)", "5"),
            ("'{\"a\": 1}'::JSON", "{\"a\": 1}"),
            ("42::VARIANT", "42"),
            ("'žluťoučký 🦆'", "žluťoučký 🦆"),
        ] {
            let result = run(&provider, &format!("SELECT {value} AS value")).await;
            assert_eq!(result.columns, ["value"], "{value}");
            assert_eq!(cell(&result), Some(expected), "{value}");
        }
        let point = run(&provider, "SELECT 'POINT (1 2)'::GEOMETRY").await;
        assert!(
            cell(&point).is_some_and(|text| text.starts_with("POINT")),
            "{point:?}"
        );
        assert_eq!(cell(&run(&provider, "SELECT NULL").await), None);
        let instant = run(
            &provider,
            "SET TimeZone = 'UTC'; SELECT '2024-02-29 12:00:00+02'::TIMESTAMPTZ",
        )
        .await;
        assert!(
            cell(&instant).is_some_and(|text| text.starts_with("2024-02-29 10:00:00")),
            "{instant:?}"
        );
    }

    #[tokio::test]
    async fn a_query_keeps_its_names_its_order_and_its_columns_when_empty() {
        let provider = in_memory().await;
        let descending = run(
            &provider,
            "FROM range(5000) AS t(number) SELECT number AS \"My Number\", 'x' AS b ORDER BY number DESC -- last",
        )
        .await;
        assert_eq!(descending.columns, ["My Number", "b"]);
        assert_eq!(descending.rows.len(), MAX_RESULT_ROWS);
        let first: Vec<_> = descending
            .rows
            .iter()
            .take(2)
            .map(|row| row[0].as_deref())
            .collect();
        assert_eq!(first, [Some("4999"), Some("4998")]);

        let empty = run(&provider, "SELECT 1 AS a, 'x' AS b WHERE false;").await;
        assert_eq!(empty.columns, ["a", "b"]);
        assert!(empty.rows.is_empty());

        for sql in [
            "SHOW DATABASES",
            "DESCRIBE SELECT 1 AS a",
            "SUMMARIZE SELECT 1 AS a",
            "VALUES (1)",
            "PRAGMA database_list",
            "EXPLAIN SELECT 1",
        ] {
            assert!(!run(&provider, sql).await.rows.is_empty(), "{sql}");
        }
    }

    #[tokio::test]
    async fn a_result_that_is_cut_off_says_so_once() {
        let provider = in_memory().await;
        let sql = "FROM range(501)";
        assert_eq!(run(&provider, sql).await.rows.len(), MAX_RESULT_ROWS);
        assert!(provider.take_notes("SELECT 1").is_empty());
        assert_eq!(
            provider.take_notes(sql),
            ["There are more rows than the 500 shown."]
        );
        assert!(provider.take_notes(sql).is_empty());
        run(&provider, "FROM range(500)").await;
        assert!(provider.take_notes("FROM range(500)").is_empty());
    }

    #[tokio::test]
    async fn an_error_is_about_the_users_own_text() {
        let provider = in_memory().await;
        let error = refusal(&provider, "SELECT 1,\n  nothing FROM range(1)").await;
        assert!(error.contains("nothing"), "{error}");
        assert!(error.contains("LINE 2:"), "{error}");
        assert!(!error.contains("COLUMNS"), "{error}");
        let error = refusal(
            &provider,
            "SELECT 1) ; CREATE TABLE t (a INTEGER); SELECT (1",
        )
        .await;
        assert!(error.contains("Parser Error"), "{error}");
        assert!(
            provider
                .list_tables("main")
                .await
                .expect("the tree")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_write_says_how_many_rows_it_changed() {
        let provider = in_memory().await;
        let created = run(&provider, "CREATE TABLE t (id INTEGER, v VARCHAR)").await;
        assert!(created.columns.is_empty(), "{created:?}");
        assert_eq!(created.rows_affected, 0);
        let inserted = run(
            &provider,
            "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        )
        .await;
        assert!(inserted.columns.is_empty(), "{inserted:?}");
        assert_eq!(inserted.rows_affected, 3);
        let nothing = run(&provider, "UPDATE t SET v = 'x' WHERE id = 9").await;
        assert_eq!(nothing.rows_affected, 0);
        let returned = run(&provider, "DELETE FROM t WHERE id > 1 RETURNING id, v").await;
        assert_eq!(returned.columns, ["id", "v"]);
        assert_eq!(returned.rows.len(), 2);
        assert_eq!(
            cell(&run(&provider, "SELECT count(*) FROM t").await),
            Some("1")
        );
        let counted = run(&provider, "SELECT 5 AS \"Count\"").await;
        assert_eq!(cell(&counted), Some("5"));

        run(&provider, "UPDATE t SET v = 'by row' WHERE rowid = 0").await;
        assert_eq!(
            cell(&run(&provider, "SELECT v FROM t").await),
            Some("by row")
        );
    }

    #[tokio::test]
    async fn the_tree_shows_what_a_schema_has() {
        let provider = in_memory().await;
        for sql in [
            "CREATE SCHEMA shop",
            "CREATE TYPE shop.mood AS ENUM ('it''s', 'ok')",
            "CREATE SEQUENCE shop.numbers START 5 INCREMENT 2",
            "CREATE TABLE shop.cities (id INTEGER PRIMARY KEY, name VARCHAR UNIQUE)",
            "CREATE TABLE shop.orders (
                 id BIGINT DEFAULT 7,
                 city INTEGER REFERENCES shop.cities (id),
                 total DECIMAL(10, 2) NOT NULL CHECK (total > 0),
                 doubled DECIMAL(12, 2) GENERATED ALWAYS AS (total * 2),
                 PRIMARY KEY (id, total)
             )",
            "CREATE INDEX by_city ON shop.orders (city)",
            "CREATE VIEW shop.big AS SELECT * FROM shop.orders WHERE total > 100",
            "CREATE MACRO shop.twice(x) AS x * 2",
            "CREATE MACRO shop.first_rows(n) AS TABLE SELECT * FROM shop.orders LIMIT n",
            "ATTACH ':memory:' AS other",
            "CREATE TABLE other.main.far (a INTEGER)",
        ] {
            run(&provider, sql).await;
        }

        let schemas: Vec<String> = provider
            .list_databases()
            .await
            .expect("the schemas")
            .into_iter()
            .map(|schema| schema.name)
            .collect();
        assert_eq!(schemas, ["main", "shop", "other.main"]);
        let far = provider.list_tables("other.main").await.expect("tables");
        assert_eq!(far.len(), 1);
        assert_eq!(far[0].name, "far");

        let tables = provider.list_tables("shop").await.expect("tables");
        let names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
        assert_eq!(names, ["big", "cities", "orders"]);
        assert!(matches!(tables[0].kind, TableKind::View));

        let columns = provider
            .describe_table("shop", "orders")
            .await
            .expect("columns");
        let described: Vec<(&str, &str, bool, Option<&str>)> = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.is_nullable,
                    column.column_key.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                ("id", "BIGINT", false, Some("PRI")),
                ("city", "INTEGER", true, Some("MUL")),
                ("total", "DECIMAL(10,2)", false, Some("PRI")),
                ("doubled", "DECIMAL(12,2)", true, None),
            ]
        );
        assert_eq!(columns[0].default_value.as_deref(), Some("7"));
        assert!(
            columns[3].extra.starts_with("GENERATED ALWAYS AS"),
            "{:?}",
            columns[3]
        );
        let all = provider
            .describe_database("shop", &["cities".to_string(), "big".to_string()])
            .await
            .expect("all columns");
        assert_eq!(all.len(), 2);
        assert_eq!(all["cities"][1].column_key.as_deref(), Some("UNI"));
        assert!(provider.describe_table("shop", "nothing").await.is_err());

        let indexes = provider
            .list_indexes("shop", "orders")
            .await
            .expect("indexes");
        let key = indexes
            .iter()
            .find(|index| index.index_type == "PRIMARY KEY")
            .expect("the key is listed");
        assert_eq!(key.columns, ["id", "total"]);
        let by_city = indexes
            .iter()
            .find(|index| index.name == "by_city")
            .expect("the index is listed");
        assert_eq!(by_city.columns, ["city"]);
        assert!(!by_city.unique);

        let keys = provider
            .list_foreign_keys("shop", "orders")
            .await
            .expect("foreign keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(
            (
                keys[0].from_column.as_str(),
                keys[0].to_table.as_str(),
                keys[0].to_column.as_str()
            ),
            ("city", "cities", "id")
        );
        run(
            &provider,
            "CREATE TABLE shop.parcels (
                 order_id BIGINT, order_total DECIMAL(10,2),
                 FOREIGN KEY (order_id, order_total) REFERENCES shop.orders (id, total)
             )",
        )
        .await;
        let between: Vec<_> = provider
            .list_keys_between_tables("shop")
            .await
            .expect("the keys of the schema")
            .into_iter()
            .map(|key| (key.from_table, key.to_table, key.columns))
            .collect();
        let pair = |from: &str, to: &str| (from.to_string(), to.to_string());
        assert_eq!(
            between,
            [
                (
                    "orders".to_string(),
                    "cities".to_string(),
                    vec![pair("city", "id")]
                ),
                (
                    "parcels".to_string(),
                    "orders".to_string(),
                    vec![pair("order_id", "id"), pair("order_total", "total")]
                ),
            ]
        );
        let checks = provider
            .list_check_constraints("shop", "orders")
            .await
            .expect("checks");
        assert_eq!(checks.len(), 1);
        assert!(checks[0].expression.contains("total > 0"), "{checks:?}");

        let macros = provider.list_procedures("shop").await.expect("macros");
        let definitions: Vec<&str> = macros
            .iter()
            .filter_map(|created| created.definition.as_deref())
            .collect();
        assert_eq!(definitions.len(), 2, "{macros:?}");
        assert!(definitions[0].starts_with("CREATE MACRO \"first_rows\"(n) AS TABLE SELECT"));

        run(&provider, "SELECT nextval('shop.numbers')").await;
        let sequences = provider.list_sequences("shop").await.expect("sequences");
        assert_eq!(sequences[0].current_value, Some(5));
        assert_eq!(sequences[0].increment, Some(2));

        let table = provider
            .get_table_ddl("shop", "orders")
            .await
            .expect("the definition");
        assert!(table.contains("CREATE TABLE"), "{table}");
        assert!(table.contains("CREATE INDEX by_city"), "{table}");
        let schema = provider
            .get_database_ddl("shop")
            .await
            .expect("the definitions");
        for part in [
            "CREATE SCHEMA IF NOT EXISTS",
            "CREATE TYPE \"mood\" AS ENUM ('it''s', 'ok');",
            "CREATE SEQUENCE",
            "CREATE VIEW",
            "CREATE MACRO \"twice\"(x)",
        ] {
            assert!(schema.contains(part), "{part} is not in {schema}");
        }
    }

    #[tokio::test]
    async fn a_table_is_renamed_emptied_and_dropped_in_its_own_schema() {
        let provider = in_memory().await;
        run(&provider, "CREATE SCHEMA shop").await;
        run(&provider, "CREATE TABLE shop.\"a b\" AS SELECT 1 AS id").await;
        run(&provider, "CREATE VIEW shop.seen AS SELECT 1 AS id").await;
        provider
            .rename_table("shop", "a b", "c\"d")
            .await
            .expect("renamed");
        provider
            .truncate_table("shop", "c\"d")
            .await
            .expect("emptied");
        assert_eq!(
            cell(&run(&provider, "SELECT count(*) FROM shop.\"c\"\"d\"").await),
            Some("0")
        );
        provider.drop_table("shop", "c\"d").await.expect("dropped");
        provider
            .drop_table("shop", "seen")
            .await
            .expect("a view is dropped");
        assert!(
            provider
                .list_tables("shop")
                .await
                .expect("tables")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_statement_runs_in_the_schema_of_the_console() {
        let provider = in_memory().await;
        run(&provider, "CREATE SCHEMA shop").await;
        provider
            .execute_query("shop", "CREATE TABLE here (a INTEGER)")
            .await
            .expect("created");
        assert_eq!(provider.list_tables("shop").await.expect("tables").len(), 1);
        run(&provider, "USE shop").await;
        run(&provider, "SELECT * FROM here").await;
    }

    #[tokio::test]
    async fn a_transaction_is_held_until_it_ends() {
        let provider = in_memory().await;
        run(&provider, "CREATE TABLE t (id INTEGER)").await;
        assert!(provider.holds_transactions());
        provider
            .begin_transaction("main", None)
            .await
            .expect("it begins");
        assert!(provider.begin_transaction("main", None).await.is_err());
        run(&provider, "INSERT INTO t VALUES (1)").await;
        let seen_outside = provider
            .execute_read_only("main", "SELECT count(*) FROM t")
            .await
            .expect("a read beside it");
        assert_eq!(cell(&seen_outside), Some("0"));
        provider.rollback_transaction().await.expect("rolled back");
        assert_eq!(
            cell(&run(&provider, "SELECT count(*) FROM t").await),
            Some("0")
        );
        provider
            .rollback_transaction()
            .await
            .expect("nothing to roll back");

        run(&provider, "BEGIN").await;
        assert!(provider.transaction_open_since().is_some());
        run(&provider, "INSERT INTO t VALUES (1)").await;
        provider.commit_transaction().await.expect("committed");
        assert!(provider.transaction_open_since().is_none());
        assert_eq!(
            cell(&run(&provider, "SELECT count(*) FROM t").await),
            Some("1")
        );
        assert!(provider.commit_transaction().await.is_err());
    }

    #[tokio::test]
    async fn a_long_query_is_stopped_and_the_tree_answers_meanwhile() {
        let provider = in_memory().await;
        run(&provider, "CREATE TABLE t (id INTEGER)").await;
        assert_eq!(
            provider
                .interrupt(Interrupt::Statement)
                .await
                .expect("nothing to stop"),
            Interrupted::NothingRunning
        );
        for is_guarded in [false, true] {
            let sql = "SELECT count(*) FROM range(10000000) a, range(10000000) b \
                       WHERE hash(a.range + b.range) = 1";
            let query = async {
                if is_guarded {
                    provider.execute_guarded("main", sql).await
                } else {
                    provider.execute_query("main", sql).await
                }
            };
            let stop = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let tables = provider.list_tables("main").await.expect("the tree");
                assert_eq!(tables.len(), 1);
                provider.interrupt(Interrupt::Statement).await
            };
            let (answer, stopped) = tokio::time::timeout(Duration::from_secs(60), async {
                futures::join!(query, stop)
            })
            .await
            .expect("the query stops");
            assert_eq!(stopped.expect("asked"), Interrupted::Requested);
            let error = answer.expect_err("it was stopped");
            assert!(crate::interrupt::is_interruption(&error), "{error:#}");
            run(&provider, "SELECT 1").await;
            provider
                .execute_guarded("main", "SELECT 1")
                .await
                .expect("the connection goes on");
        }
    }

    #[derive(Default)]
    struct Counter {
        columns: Vec<String>,
        rows: usize,
        fails_after: Option<usize>,
    }

    impl RowSink for Counter {
        fn write_columns(&mut self, columns: &[String]) -> Result<()> {
            self.columns = columns.to_vec();
            Ok(())
        }

        fn write_row(&mut self, _row: &[Option<String>]) -> Result<()> {
            self.rows += 1;
            ensure!(self.fails_after != Some(self.rows), "the disk is full");
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_export_gets_every_row_and_stops_with_its_sink() {
        let provider = in_memory().await;
        let mut sink = Counter::default();
        let count = provider
            .execute_query_streaming("main", "SELECT range AS n FROM range(100000)", &mut sink)
            .await
            .expect("streamed");
        assert_eq!((count, sink.rows), (100_000, 100_000));
        assert_eq!(sink.columns, ["n"]);

        let mut sink = Counter {
            fails_after: Some(10),
            ..Counter::default()
        };
        let error = provider
            .execute_guarded_streaming("main", "FROM range(10000000000)", &mut sink)
            .await
            .expect_err("the sink fails");
        assert_eq!(error.to_string(), "the disk is full");
        run(&provider, "SELECT 1").await;
    }

    #[tokio::test]
    async fn a_file_is_shared_within_the_process_and_kept_after_it() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = a_shop(directory.path()).await;
        let first = connect(&path, false).await.expect("it opens");
        let same_file = directory.path().join(".").join("shop.duckdb");
        let second = connect(&same_file, false).await.expect("and once more");
        run(&first, "INSERT INTO orders VALUES (3, 'Ventspils', 1)").await;
        assert_eq!(
            cell(&run(&second, "SELECT count(*) FROM orders").await),
            Some("3")
        );
        let reader = connect(&path, true).await.expect("a reader beside them");
        assert_eq!(
            cell(&run(&reader, "SELECT count(*) FROM orders").await),
            Some("3")
        );
        assert!(!reader.holds_transactions());
        drop((first, second, reader));

        let again = connect(&path, true).await.expect("it opens after a close");
        let rows = run(&again, "SELECT city, total FROM orders ORDER BY id")
            .await
            .rows;
        assert_eq!(
            rows[0],
            [Some("Rīga".to_string()), Some("10.50".to_string())]
        );
        assert_eq!(rows[1], [None, Some("0.05".to_string())]);
        let error = connect(&path, false)
            .await
            .err()
            .expect("a reader is there")
            .chain()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(
            error.contains("open read-only in another connection"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_file_that_is_open_cannot_be_attached_in_another_connection() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = a_shop(directory.path()).await;
        let attach = format!("ATTACH {} AS shop", quote_path(&path).expect("a path"));
        let memory = in_memory().await;

        let opened = connect(&path, false).await.expect("it opens");
        let error = refusal(&memory, &attach).await;
        assert!(error.contains("already attached"), "{error}");
        drop(opened);
        // The database closes on a thread of its own.
        drop(connect(&path, false).await.expect("it opens after a close"));
        let mut attached = memory.execute_query("main", &attach).await;
        for _ in 0..100 {
            if attached.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            attached = memory.execute_query("main", &attach).await;
        }
        attached.expect("it is free");

        let error = connect(&path, false).await.err().expect("it is attached");
        assert!(format!("{error:#}").contains("DETACH it there first"));
        let one_more = in_memory().await;
        run(&one_more, "CREATE TABLE t (a INTEGER)").await;
        assert!(
            memory.list_tables("main").await.expect("tables").is_empty(),
            "every connection has a database of its own"
        );
    }

    #[tokio::test]
    async fn a_read_only_connection_refuses_every_way_to_write() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = a_shop(directory.path()).await;
        let made = directory.path().join("made.csv");
        let target = quote_path(&made).expect("a path");
        // Alone it has the file read-only; beside a writer only its transaction is.
        for has_a_writer in [false, true] {
            let writer = if has_a_writer {
                Some(connect(&path, false).await.expect("a writer"))
            } else {
                None
            };
            let provider = connect(&path, true).await.expect("a reader");
            for sql in [
                "INSERT INTO orders VALUES (9, 'x', 1)".to_string(),
                "UPDATE orders SET total = 1".to_string(),
                "DELETE FROM orders".to_string(),
                "CREATE TABLE more (a INTEGER)".to_string(),
                "DROP TABLE orders".to_string(),
                "WITH a AS (SELECT 1) INSERT INTO orders SELECT 9, 'x', 1".to_string(),
                "SELECT 1; DELETE FROM orders".to_string(),
                format!("COPY orders TO {target}"),
                format!("EXPLAIN ANALYZE COPY orders TO {target}"),
                format!("EXPORT DATABASE {target}"),
                format!("ATTACH {target} AS made"),
                "INSTALL httpfs".to_string(),
                "LOAD httpfs".to_string(),
                "SET memory_limit = '1GB'".to_string(),
                "PRAGMA threads = 1".to_string(),
                "CHECKPOINT".to_string(),
                "FROM checkpoint()".to_string(),
                "BEGIN".to_string(),
                format!("CALL enable_logging(storage = 'file', storage_path = {target})"),
            ] {
                refusal(&provider, &sql).await;
                assert!(!made.exists(), "{sql}");
            }
            assert!(provider.truncate_table("main", "orders").await.is_err());
            assert!(provider.drop_table("main", "orders").await.is_err());
            assert!(provider.begin_transaction("main", None).await.is_err());
            assert_eq!(
                cell(&run(&provider, "SELECT count(*) FROM orders -- all").await),
                Some("2")
            );
            drop(writer);
        }
    }

    #[tokio::test]
    async fn the_engine_itself_refuses_what_the_words_would_let_through() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = a_shop(directory.path()).await;
        let other = directory.path().join("other.csv");
        std::fs::write(&other, "a\n1\n").expect("a file");
        let provider = connect(&path, true).await.expect("a reader");
        for sql in [
            "DELETE FROM orders".to_string(),
            format!("FROM {}", quote_path(&other).expect("a path")),
            format!(
                "COPY (SELECT 1) TO {}",
                quote_path(&directory.path().join("made.csv")).expect("a path")
            ),
        ] {
            let refused = provider
                .guarded
                .run(move |_, connection, _| connection.execute_batch(&sql).map_err(failure))
                .await;
            assert!(refused.is_err());
        }
    }

    #[tokio::test]
    async fn data_files_are_opened_as_views() {
        let directory = tempfile::tempdir().expect("a directory");
        let memory = in_memory().await;
        let parquet = directory.path().join("it's sales.parquet");
        run(
            &memory,
            &format!(
                "COPY (SELECT 1 AS id, 2.5 AS total) TO {} (FORMAT parquet)",
                quote_path(&parquet).expect("a path")
            ),
        )
        .await;
        std::fs::write(directory.path().join("cities.csv"), "id,name\n1,Rīga\n").expect("a file");
        std::fs::write(
            directory.path().join("events.json"),
            "[{\"id\": 1, \"tags\": [\"a\", \"b\"]}]",
        )
        .expect("a file");
        std::fs::write(directory.path().join("notes.txt"), "nothing").expect("a file");

        for read_only in [false, true] {
            let provider = connect(directory.path(), read_only)
                .await
                .expect("a directory opens");
            let names: Vec<String> = provider
                .list_tables("main")
                .await
                .expect("the views")
                .into_iter()
                .map(|table| table.name)
                .collect();
            assert_eq!(names, ["cities", "events", "it's sales"]);
            assert_eq!(
                cell(&run(&provider, "SELECT name FROM cities").await),
                Some("Rīga")
            );
            assert_eq!(
                cell(&run(&provider, "SELECT tags FROM events").await),
                Some("[a, b]")
            );
            assert_eq!(
                cell(&run(&provider, "SELECT total FROM \"it's sales\"").await),
                Some("2.5")
            );
        }
        let one = connect(&parquet, false).await.expect("one file opens");
        assert_eq!(one.list_tables("main").await.expect("the view").len(), 1);

        let empty = tempfile::tempdir().expect("a directory");
        assert!(connect(empty.path(), false).await.is_err());
    }

    #[tokio::test]
    async fn nothing_is_downloaded_unasked_and_the_limits_can_be_changed() {
        let provider = in_memory().await;
        let setting = |name: &str| format!("SELECT current_setting('{name}')");
        assert_eq!(
            cell(&run(&provider, &setting("autoinstall_known_extensions")).await),
            Some("false")
        );
        let limit = run(&provider, &setting("memory_limit")).await;
        assert_eq!(cell(&limit), Some("1.8 GiB"));
        run(&provider, "SET memory_limit = '512MiB'").await;
        assert_eq!(
            cell(&run(&provider, &setting("memory_limit")).await),
            Some("512.0 MiB")
        );
        for extension in ["json", "parquet", "icu"] {
            let loaded = run(
                &provider,
                &format!(
                    "SELECT loaded FROM duckdb_extensions() WHERE extension_name = '{extension}'"
                ),
            )
            .await;
            assert_eq!(cell(&loaded), Some("true"), "{extension}");
        }
    }

    #[tokio::test]
    async fn a_plan_is_answered_in_json() {
        let provider = in_memory().await;
        for sql in [
            DRIVER.explain_query("SELECT 1 AS a"),
            DRIVER.explain_analyze_query("SELECT 1 AS a"),
        ] {
            let result = run(&provider, &sql.expect("DuckDB explains")).await;
            assert_eq!(result.columns, ["explain_key", "explain_value"]);
            let plan = result.rows[0][1].as_deref().expect("a plan");
            let plan: serde_json::Value = serde_json::from_str(plan).expect("JSON");
            let operators = plan.get("operator").unwrap_or(&plan);
            assert!(operators[0].get("name").is_some(), "{plan:#}");
        }
    }

    #[cfg(unix)]
    const FILE_TO_HOLD: &str = "DUCKDB_TEST_FILE_TO_HOLD";

    /// The other process of the test below. By itself it does nothing.
    #[cfg(unix)]
    #[test]
    fn holds_a_file_for_another_test() {
        let Ok(path) = std::env::var(FILE_TO_HOLD) else {
            return;
        };
        let connection = Connection::open(&path).expect("the file opens");
        std::fs::write(format!("{path}.ready"), "").expect("a marker");
        // Until the test closes the other end of the pipe.
        std::io::stdin()
            .read_line(&mut String::new())
            .expect("the pipe is read");
        drop(connection);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test may wait for the process it starts"
    )]
    async fn a_file_that_another_process_holds_is_refused_with_its_name() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = a_shop(directory.path()).await;
        let mut other = std::process::Command::new(std::env::current_exe().expect("this test"))
            .args([
                "--exact",
                "duckdb_provider::tests::holds_a_file_for_another_test",
                "--nocapture",
            ])
            .env(FILE_TO_HOLD, &path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("another process");
        let marker = directory.path().join("shop.duckdb.ready");
        for _ in 0..200 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut errors = Vec::new();
        for read_only in [false, true] {
            errors.push(match connect(&path, read_only).await {
                Ok(_) => "it opened".to_string(),
                Err(error) => format!("{error:#}"),
            });
        }
        drop(other.stdin.take());
        other.wait().expect("it ends");
        for error in errors {
            assert!(error.contains("in use by another process"), "{error}");
            assert!(error.contains("close it there first"), "{error}");
        }
        connect(&path, false).await.expect("it is free again");
    }
}
