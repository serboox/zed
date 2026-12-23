use anyhow::Result;

use crate::connection::DatabaseDriver;

/// Why a request was refused for not being a read. A type of its own, so a
/// caller can tell a refusal from a query that failed.
#[derive(Debug)]
pub struct NotARead(pub String);

impl std::fmt::Display for NotARead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for NotARead {}

/// Whether `error` is a refusal for not being a read.
pub fn is_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<NotARead>())
}

macro_rules! refuse {
    ($($message:tt)*) => {
        return Err(NotARead(format!($($message)*)).into())
    };
}

/// The query languages a read-only request can be checked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    MySql,
    Postgres,
    Sqlite,
    ClickHouse,
    Cql,
    Trino,
    PartiQl,
    /// InfluxQL and the SQL of version 3: which one a server takes is its own to say.
    InfluxDb,
    Snowflake,
    BigQuery,
    Databricks,
    Oracle,
    SapHana,
    DuckDb,
    /// The SQL++ of Couchbase.
    SqlPlusPlus,
}

/// Words a read may start with, per language. Anything else is refused.
fn starters(language: Language) -> &'static [&'static str] {
    match language {
        Language::MySql => &["SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN"],
        Language::Postgres => &["SELECT", "WITH", "SHOW", "EXPLAIN", "TABLE", "VALUES"],
        Language::Sqlite => &["SELECT", "WITH", "EXPLAIN", "VALUES"],
        Language::ClickHouse => &[
            "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "EXISTS",
        ],
        Language::Cql => &["SELECT", "DESCRIBE", "DESC"],
        Language::Trino => &[
            "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES",
        ],
        Language::PartiQl => &["SELECT"],
        Language::InfluxDb => &["SELECT", "WITH", "SHOW", "EXPLAIN", "DESCRIBE"],
        Language::Snowflake => &[
            "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES",
        ],
        Language::BigQuery => &["SELECT", "WITH", "EXPLAIN"],
        Language::Databricks => &[
            "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES", "TABLE",
        ],
        // `EXPLAIN` writes the plan down, which `check_tokens` keeps to the table for it.
        Language::Oracle | Language::SapHana => &["SELECT", "WITH", "EXPLAIN"],
        Language::DuckDb => &[
            "SELECT",
            "WITH",
            "FROM",
            "SHOW",
            "DESCRIBE",
            "DESC",
            "EXPLAIN",
            "VALUES",
            "TABLE",
            "SUMMARIZE",
            "PIVOT",
            "UNPIVOT",
        ],
        // `PROFILE` runs the statement after it, whose words are looked at as well.
        Language::SqlPlusPlus => &[
            "SELECT", "WITH", "FROM", "EXPLAIN", "INFER", "ADVISE", "PROFILE",
        ],
    }
}

/// Words that change data, schema, sessions, locks, files or the server, in any
/// of the dialects. One of them anywhere outside a quoted string refuses the
/// request, even where it would be harmless: a false refusal costs a rewrite, a
/// false pass costs data.
const REFUSED_WORDS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "REPLACE",
    "MERGE",
    "UPSERT",
    "TRUNCATE",
    "DROP",
    "ALTER",
    "CREATE",
    "RENAME",
    "GRANT",
    "REVOKE",
    "SET",
    "RESET",
    "CALL",
    "DO",
    "EXEC",
    "EXECUTE",
    "PREPARE",
    "DEALLOCATE",
    "LOAD",
    "IMPORT",
    "COPY",
    "INTO",
    "OUTFILE",
    "DUMPFILE",
    "LOCK",
    "UNLOCK",
    "HANDLER",
    "FLUSH",
    "KILL",
    "PURGE",
    "INSTALL",
    "UNINSTALL",
    "OPTIMIZE",
    "REPAIR",
    "ANALYZE",
    "ANALYSE",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "COMMENT",
    "SECURITY",
    "LISTEN",
    "NOTIFY",
    "UNLISTEN",
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "XA",
    "SHUTDOWN",
    "RESTART",
    "ATTACH",
    "DETACH",
    "PRAGMA",
    "CHECKPOINT",
    "DISCARD",
    "REFRESH",
    "SYSTEM",
    "SETTINGS",
    "BATCH",
    "APPLY",
    "FOR",
    "USE",
    "NEXTVAL",
    "SETVAL",
    "SET_CONFIG",
    "GET_LOCK",
    "RELEASE_LOCK",
    "RELEASE_ALL_LOCKS",
    "LO_IMPORT",
    "LO_EXPORT",
    "LO_UNLINK",
    "LO_CREATE",
    "LO_PUT",
    "LO_FROM_BYTEA",
    "QUERY_TO_XML",
    "LOAD_EXTENSION",
    "WRITEFILE",
    "READFILE",
    "EDIT",
];

/// ClickHouse table functions and engines that reach outside the server: they
/// send requests or open files, which `readonly=1` does not stop.
const CLICKHOUSE_REFUSED_WORDS: &[&str] = &[
    "URL",
    "URLCLUSTER",
    "S3",
    "S3CLUSTER",
    "GCS",
    "AZUREBLOBSTORAGE",
    "AZUREBLOBSTORAGECLUSTER",
    "HDFS",
    "HDFSCLUSTER",
    "FILE",
    "FILECLUSTER",
    "REMOTE",
    "REMOTESECURE",
    "CLUSTERALLREPLICAS",
    "MYSQL",
    "POSTGRESQL",
    "SQLITE",
    "MONGODB",
    "REDIS",
    "JDBC",
    "ODBC",
    "EXECUTABLE",
    "INPUT",
    "ICEBERG",
    "DELTALAKE",
    "HUDI",
];

/// `TABLE(catalog.system.query(query => '...'))` hands its text to another
/// database as it is, where it may do anything.
const TRINO_REFUSED_WORDS: &[&str] = &["TABLE"];

/// Functions that do more than read, by name and by how the name begins.
struct RefusedFunctions {
    names: &'static [&'static str],
    prefixes: &'static [&'static str],
}

/// What a call may still do where the statement itself cannot write.
///
/// PostgreSQL, CockroachDB, MySQL, MariaDB, SQLite, ClickHouse and Trino refuse
/// a write by themselves in the read-only mode the providers use, so for them
/// this names only what that mode lets pass: signals, locks, files, other
/// servers, and what a rollback does not undo. For the rest it is the guard.
fn refused_functions(language: Language) -> RefusedFunctions {
    let (names, prefixes): (&[&str], &[&str]) = match language {
        Language::MySql => (
            &[
                "GET_LOCK",
                "RELEASE_LOCK",
                "RELEASE_ALL_LOCKS",
                "LOAD_FILE",
                "NEXTVAL",
                "SETVAL",
                "SYS_EXEC",
                "SYS_EVAL",
                "SYS_SET",
            ],
            &[
                "ASYNCHRONOUS_CONNECTION_FAILOVER_",
                "AUDIT_LOG_",
                "GROUP_REPLICATION_",
                "KEYRING_KEY_",
                "SERVICE_GET_",
                "SERVICE_RELEASE_",
                "VERSION_TOKENS_",
            ],
        ),
        Language::Postgres => (
            &[
                "NEXTVAL",
                "SETVAL",
                "SET_CONFIG",
                "LO_CREAT",
                "LO_CREATE",
                "LO_EXPORT",
                "LO_FROM_BYTEA",
                "LO_IMPORT",
                "LO_PUT",
                "LO_TRUNCATE",
                "LO_TRUNCATE64",
                "LO_UNLINK",
                "LOWRITE",
                "GIN_CLEAN_PENDING_LIST",
                // Of QuestDB, which has no read-only mode to refuse them.
                "CANCEL_QUERY",
                "FLUSH_QUERY_CACHE",
                "HYDRATE_TABLE_METADATA",
                "RELOAD_CONFIG",
                "SIMULATE_CRASH",
            ],
            &[
                "GP_ADD_",
                "GP_ADJUST_",
                "GP_EXPAND_",
                "GP_INJECT_",
                "GP_REMOVE_",
                "GP_REQUEST_",
                "GP_SWITCH_",
                "GP_TERMINATE_",
                "GP_TRUNCATE_",
                "YB_CANCEL_",
                "YB_INCREMENT_",
                "YB_QUERY_DIAGNOSTICS",
                "YB_RESET_",
                "BRIN_DESUMMARIZE",
                "BRIN_SUMMARIZE",
                "DBLINK",
                "HEAP_FORCE_",
                "PG_ADVISORY",
                "PG_BACKUP_",
                "PG_CANCEL",
                "PG_CLEAR_",
                "PG_COPY_",
                "PG_CREATE",
                "PG_DROP",
                "PG_FILE_",
                "PG_IMPORT",
                "PG_LOG_",
                "PG_LOGICAL_EMIT",
                "PG_LOGICAL_SLOT_GET",
                "PG_PROMOTE",
                "PG_RELOAD",
                "PG_REPLICATION",
                "PG_RESTORE_",
                "PG_ROTATE",
                "PG_START",
                "PG_STAT_CLEAR",
                "PG_STAT_RESET",
                "PG_STAT_STATEMENTS_RESET",
                "PG_STOP",
                "PG_SWITCH",
                "PG_SYNC_",
                "PG_TERMINATE",
                "PG_TRY_ADVISORY",
                "PG_WAL_REPLAY",
                "PG_WRITE",
            ],
        ),
        Language::Sqlite => (
            &[
                "LOAD_EXTENSION",
                "WRITEFILE",
                "READFILE",
                "EDIT",
                "FTS3_TOKENIZER",
            ],
            &[],
        ),
        // `generateSerialID` moves a counter that lives in Keeper.
        Language::ClickHouse => (
            CLICKHOUSE_REFUSED_FUNCTIONS,
            &[
                "AZUREBLOBSTORAGE",
                "DELTALAKE",
                "GCS",
                "HDFS",
                "HUDI",
                "ICEBERG",
                "PAIMON",
                "S3",
            ],
        ),
        // Each hands its text to another database, whatever the text does there.
        Language::Trino => (&["QUERY", "RAW_QUERY", "PROCEDURE"], &[]),
        Language::Snowflake => (&["GETNEXTVAL", "EXECUTE_AI_EVALUATION"], &["SYSTEM$"]),
        // The service does not promise that what it sends on only reads.
        Language::BigQuery => (&["EXTERNAL_QUERY"], &[]),
        // The second hands its text to another database.
        Language::Databricks => (&["HTTP_REQUEST", "REMOTE_QUERY"], &[]),
        // The logs and the profiles go to files, and three of these run the text they
        // are given.
        Language::DuckDb => (
            &[
                "NEXTVAL",
                "CHECKPOINT",
                "FORCE_CHECKPOINT",
                "ADD_GRAMMAR_EXTENSION",
                "REMOVE_GRAMMAR_EXTENSION",
                "CREATE_EXTERNAL_RESOURCE",
                "DESTROY_EXTERNAL_RESOURCE",
                "REGISTER_EXTERNAL_RESOURCE",
                "ENABLE_LOGGING",
                "DISABLE_LOGGING",
                "TRUNCATE_DUCKDB_LOGS",
                "WRITE_LOG",
                "ENABLE_PROFILING",
                "DISABLE_PROFILING",
                "QUERY",
                "JSON_EXECUTE_SERIALIZED_SQL",
                "MYSQL_EXECUTE",
                "POSTGRES_EXECUTE",
                "POSTGRES_ATTACH",
                "SQLITE_ATTACH",
            ],
            &[],
        ),
        Language::SqlPlusPlus => (&["CURL"], &[]),
        // The others of Oracle stand in packages, which `check_calls` looks at.
        Language::Oracle => (&["HTTPURITYPE"], &[]),
        Language::SapHana | Language::Cql | Language::PartiQl | Language::InfluxDb => (&[], &[]),
    };
    RefusedFunctions { names, prefixes }
}

/// The packages of Oracle whose functions only work something out. Among the others
/// are those that send requests, write files, take locks and run text as a statement.
const HARMLESS_ORACLE_PACKAGES: &[&str] = &[
    "DBMS_LOB",
    "DBMS_METADATA",
    "DBMS_RANDOM",
    "DBMS_ROWID",
    "DBMS_XPLAN",
    "UTL_I18N",
    "UTL_MATCH",
    "UTL_RAW",
];

const CLICKHOUSE_REFUSED_FUNCTIONS: &[&str] = &[
    "ARROWFLIGHT",
    "EXECUTABLE",
    "FILE",
    "FILECLUSTER",
    "GENERATESERIALID",
    "INPUT",
    "JDBC",
    "MONGODB",
    "MYSQL",
    "ODBC",
    "POSTGRESQL",
    "REDIS",
    "REMOTE",
    "REMOTESECURE",
    "SQLITE",
    "URL",
    "URLCLUSTER",
    "YTSAURUS",
];

/// Pipe syntax can end a query with one, as in `FROM t |> EXPORT DATA ...`.
const BIGQUERY_REFUSED_WORDS: &[&str] = &["EXPORT", "UNDROP", "ASSERT"];

/// Function-name prefixes that act on the server rather than read it.
const REFUSED_PREFIXES: &[&str] = &[
    "PG_TERMINATE",
    "PG_CANCEL",
    "PG_RELOAD",
    "PG_ROTATE",
    "PG_ADVISORY",
    "PG_TRY_ADVISORY",
    "PG_CREATE",
    "PG_DROP",
    "PG_REPLICATION",
    "PG_PROMOTE",
    "PG_SWITCH",
    "PG_START",
    "PG_STOP",
    "PG_LOGICAL",
    "PG_FILE",
    "PG_WRITE",
    "PG_IMPORT",
    "PG_NOTIFY",
    "DBLINK",
    // CockroachDB's own functions: some of them stop a node.
    "CRDB_INTERNAL",
    "CANCEL_QUERY",
    "FLUSH_QUERY_CACHE",
    "HYDRATE_TABLE",
    "RELOAD_CONFIG",
    "GP_TERMINATE",
    "GP_INJECT",
    "YB_CANCEL",
];

/// Refuses `text` unless it is provably a single statement that only reads.
///
/// This is the first of two guards: the providers also run whatever passes
/// here where the database itself refuses writes. The check is deliberately
/// narrower than any dialect's grammar, so that the text it sees and the text
/// the server parses cannot disagree about what is a string and what is code:
/// comments of every kind, backslashes and `$` outside a string are refused
/// outright, since each is somewhere a dialect hides code that a simpler
/// reader takes for a string (`/*! DROP */` in MySQL, `$$'$$; DROP` in
/// PostgreSQL, `\'`, `#` comments).
pub fn check_sql(text: &str, language: Language) -> Result<()> {
    let statement = text.trim();
    let statement = statement
        .strip_suffix(';')
        .map(str::trim_end)
        .unwrap_or(statement);
    if statement.is_empty() {
        refuse!("there is no statement to run");
    }
    if statement.contains('\\') {
        refuse!("backslashes are refused in a read-only query");
    }

    if language == Language::BigQuery
        && ["'''", "\"\"\""]
            .iter()
            .any(|mark| statement.contains(mark))
    {
        refuse!("triple quotes are refused in a read-only query");
    }

    let backtick_is_a_quote = matches!(
        language,
        Language::MySql
            | Language::Sqlite
            | Language::ClickHouse
            | Language::BigQuery
            | Language::Databricks
            | Language::SqlPlusPlus
    );
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut characters = statement.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\'' | '"' => skip_quoted(character, &mut characters)?,
            '`' if backtick_is_a_quote => skip_quoted('`', &mut characters)?,
            '`' => refuse!("backticks are refused in a read-only query for this database"),
            ';' => refuse!("only one statement can be run at a time"),
            '#' => refuse!("comments are refused in a read-only query"),
            '$' => refuse!("`$` is refused outside a string in a read-only query"),
            '-' if characters.peek() == Some(&'-') => {
                refuse!("comments are refused in a read-only query")
            }
            // InfluxQL writes a regular expression between slashes, and a quote in
            // one opens no string.
            '/' if language == Language::InfluxDb => {
                refuse!("`/` is refused outside a string in a read-only query")
            }
            // Snowflake's `->>` hands a result on to another statement.
            '>' if language == Language::Snowflake && characters.peek() == Some(&'>') => {
                refuse!("only one statement can be run at a time")
            }
            '/' if matches!(characters.peek(), Some('*') | Some('/')) => {
                refuse!("comments are refused in a read-only query")
            }
            character if character.is_control() && !matches!(character, '\n' | '\r' | '\t') => {
                refuse!("control characters are refused in a read-only query")
            }
            character if character.is_alphanumeric() || character == '_' => {
                word.push(character);
                continue;
            }
            _ => {}
        }
        end_word(&mut word, &mut words);
    }
    end_word(&mut word, &mut words);

    let Some(first) = words.first() else {
        refuse!("there is no statement to run");
    };
    if !starters(language).contains(&first.as_str()) {
        refuse!(
            "only reads can be run here, and `{first}` does not start one (allowed: {})",
            starters(language).join(", ")
        );
    }
    if let Some(refused) = words.iter().find(|word| {
        REFUSED_WORDS.contains(&word.as_str())
            || (language == Language::ClickHouse
                && CLICKHOUSE_REFUSED_WORDS.contains(&word.as_str()))
            || (language == Language::Trino && TRINO_REFUSED_WORDS.contains(&word.as_str()))
            || (language == Language::BigQuery && BIGQUERY_REFUSED_WORDS.contains(&word.as_str()))
            || REFUSED_PREFIXES
                .iter()
                .any(|prefix| word.starts_with(prefix))
    }) {
        refuse!("`{refused}` can change data or the server, so it is refused in a read-only query");
    }
    // Comments and backslashes are gone by here, so every reading is the same.
    let (tokens, _) = tokens_of(statement, language, Reading::default())?;
    check_calls(&tokens, language)
}

/// Refuses `text` unless it is a single statement that starts as a read does
/// and calls nothing that acts on more than the rows it returns.
///
/// For the console of a connection marked read-only, where [`check_sql`] would
/// refuse too much of what people write: comments, backslashes and columns
/// named like keywords are fine here. In exchange it leaves refusing a write to
/// the database, so a provider may rely on it only where the server is in a
/// read-only mode, or where no statement that starts as a read can write.
pub fn check_statement(text: &str, language: Language) -> Result<()> {
    let mut some_reading_is_whole = false;
    for reading in readings(language) {
        let (tokens, is_whole) = tokens_of(text, language, *reading)?;
        check_tokens(&tokens, language)?;
        some_reading_is_whole |= is_whole;
    }
    if !some_reading_is_whole {
        refuse!("a quote or a comment is left open");
    }
    Ok(())
}

/// Words that begin a write, or turn a read into one. Not `REPLACE`, which is a
/// function in all of these languages and begins no statement that starts as a read.
const WRITING_WORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "TRUNCATE", "DROP", "ALTER", "CREATE",
    "RENAME", "GRANT", "REVOKE", "CALL", "EXECUTE", "LOAD", "COPY", "INTO", "EXPORT", "IMPORT",
    "ATTACH", "DETACH", "INSTALL",
];

/// `text` with a space after every two dashes. StarRocks and Doris open a comment with
/// any two of them, and MySQL only with a space behind: read both ways, nothing can be
/// hidden behind a quote that only one of them sees.
pub(crate) fn with_spaced_dashes(text: &str) -> String {
    text.replace("--", "-- ")
}

/// Refuses a statement of a console that is not a read by its words, comments and
/// backslashes and quotes read the way its language has them.
///
/// Between [`check_sql`], which refuses all of those, and [`check_statement`], which
/// leaves the writes to the server.
pub fn check_console_statement(text: &str, language: Language) -> Result<()> {
    check_statement(text, language)?;
    for reading in readings(language) {
        let (tokens, _) = tokens_of(text, language, *reading)?;
        let mut before = None;
        for token in &tokens {
            let belongs_to_something = before == Some(&Token::Symbol('.'));
            before = Some(token);
            let Token::Word(word) = token else {
                continue;
            };
            if WRITING_WORDS.contains(&word.as_str()) && !belongs_to_something {
                refuse!("`{word}` can change data, so it is refused in a read-only query");
            }
        }
    }
    Ok(())
}

/// Whether `text` starts as a read and yet does more than one: it calls a
/// function known for that, or holds a second statement.
///
/// It comes on top of a look at the words of the statement, which finds writes.
/// What a function written by a user does cannot be known from here.
pub fn does_more_than_it_says(driver: DatabaseDriver, text: &str) -> bool {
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
        DatabaseDriver::SQLite => Language::Sqlite,
        DatabaseDriver::ClickHouse => Language::ClickHouse,
        DatabaseDriver::Cassandra => Language::Cql,
        DatabaseDriver::Trino => Language::Trino,
        DatabaseDriver::DynamoDb => Language::PartiQl,
        DatabaseDriver::InfluxDb => Language::InfluxDb,
        DatabaseDriver::Snowflake => Language::Snowflake,
        DatabaseDriver::BigQuery => Language::BigQuery,
        DatabaseDriver::SqlServer => {
            return crate::mssql::check_console_reads_only(text).is_err();
        }
        DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => {
            return crate::elasticsearch::check_reads_only(text).is_err();
        }
        DatabaseDriver::Databricks => Language::Databricks,
        DatabaseDriver::Oracle => Language::Oracle,
        DatabaseDriver::SapHana => Language::SapHana,
        DatabaseDriver::DuckDb => Language::DuckDb,
        DatabaseDriver::Couchbase => Language::SqlPlusPlus,
        DatabaseDriver::SurrealDb => return crate::surrealql::check_reads_only(text).is_err(),
        // The look at the words of these is as strict as it gets.
        DatabaseDriver::Redis
        | DatabaseDriver::Valkey
        | DatabaseDriver::Kafka
        | DatabaseDriver::Etcd
        | DatabaseDriver::MongoDB
        | DatabaseDriver::Neo4j
        | DatabaseDriver::Aerospike => return false,
    };
    let any_two_dashes_open_a_comment =
        matches!(driver, DatabaseDriver::StarRocks | DatabaseDriver::Doris);
    check_statement(text, language).is_err()
        || (any_two_dashes_open_a_comment
            && check_statement(&with_spaced_dashes(text), language).is_err())
}

/// Whether a backslash escapes the character after it. In MySQL and PostgreSQL
/// that is a setting of the session (`NO_BACKSLASH_ESCAPES`, `ANSI_QUOTES`,
/// `standard_conforming_strings`), so the text cannot say it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Reading {
    pub(crate) escapes_in_strings: bool,
    pub(crate) escapes_in_double_quotes: bool,
}

/// Every way the server may read a text. A statement passes only when all of
/// them are harmless, so it does not matter which one the server takes.
pub(crate) fn readings(language: Language) -> &'static [Reading] {
    const PLAIN: Reading = Reading {
        escapes_in_strings: false,
        escapes_in_double_quotes: false,
    };
    const IN_STRINGS: Reading = Reading {
        escapes_in_strings: true,
        escapes_in_double_quotes: false,
    };
    const IN_BOTH: Reading = Reading {
        escapes_in_strings: true,
        escapes_in_double_quotes: true,
    };
    match language {
        Language::MySql => &[IN_BOTH, IN_STRINGS, PLAIN],
        Language::Postgres => &[PLAIN, IN_STRINGS],
        Language::ClickHouse | Language::BigQuery | Language::SqlPlusPlus => &[IN_BOTH],
        // In `r'C:\'` it does not.
        Language::Databricks => &[IN_BOTH, PLAIN],
        Language::Snowflake | Language::InfluxDb => &[IN_STRINGS],
        Language::Sqlite
        | Language::Cql
        | Language::Trino
        | Language::PartiQl
        | Language::Oracle
        | Language::SapHana
        | Language::DuckDb => &[PLAIN],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    /// A name in quotes. It is no keyword, but it may well be a function.
    Quoted(String),
    Text,
    Symbol(char),
}

impl Token {
    fn name(&self) -> Option<&str> {
        match self {
            Token::Word(name) | Token::Quoted(name) => Some(name),
            Token::Text | Token::Symbol(_) => None,
        }
    }

    fn is_word(&self, expected: &str) -> bool {
        matches!(self, Token::Word(word) if word == expected)
    }
}

/// The statement in tokens, names in upper case, and whether it ended outside
/// every quote and comment.
fn tokens_of(text: &str, language: Language, reading: Reading) -> Result<(Vec<Token>, bool)> {
    let characters: Vec<char> = text.chars().collect();
    let at = |index: usize| characters.get(index).copied();
    let is_in_a_word = |character: char| {
        character.is_alphanumeric()
            || character == '_'
            || (character == '$'
                && matches!(
                    language,
                    Language::MySql
                        | Language::Postgres
                        | Language::ClickHouse
                        | Language::Oracle
                        | Language::SapHana
                ))
    };
    let mut tokens = Vec::new();
    let mut index = 0;
    while let Some(character) = at(index) {
        if opens_a_line_comment(&characters, index, language) {
            while let Some(skipped) = at(index).filter(|skipped| *skipped != '\n') {
                // PostgreSQL ends the comment at such a character, and others do not.
                if skipped == '\r' && at(index + 1) != Some('\n') {
                    refuse!(
                        "a comment with a bare carriage return is refused in a read-only query"
                    );
                }
                index += 1;
            }
            continue;
        }
        if character == '/' && at(index + 1) == Some('*') {
            index += 2;
            if language == Language::MySql
                && (at(index) == Some('!')
                    || (at(index) == Some('M') && at(index + 1) == Some('!')))
            {
                refuse!("the server runs what is in a `/*!` comment, so it is refused");
            }
            loop {
                match (at(index), at(index + 1)) {
                    (None, _) => return Ok((tokens, false)),
                    (Some('*'), Some('/')) => break,
                    (Some('/'), Some('*')) => {
                        refuse!("a comment inside a comment is refused in a read-only query")
                    }
                    _ => index += 1,
                }
            }
            index += 2;
            continue;
        }
        if character == '$'
            && let Some(tag) = dollar_quote(&characters, index, language)
        {
            let rest = characters.get(index + tag.len()..).unwrap_or_default();
            let Some(length) = rest
                .windows(tag.len())
                .position(|window| window == tag.as_slice())
            else {
                return Ok((tokens, false));
            };
            index += length + 2 * tag.len();
            tokens.push(Token::Text);
            continue;
        }
        if is_in_a_word(character) {
            let start = index;
            while at(index).is_some_and(is_in_a_word) {
                index += 1;
            }
            let word: String = characters
                .get(start..index)
                .unwrap_or_default()
                .iter()
                .collect();
            let word = word.to_uppercase();
            if opens_an_alternative_quote(&word, at(index), language) {
                let Some((_, end)) = alternative_quoted(&characters, index) else {
                    return Ok((tokens, false));
                };
                index = end;
                tokens.push(Token::Text);
                continue;
            }
            if at(index) == Some('\'')
                && word == "E"
                && matches!(language, Language::Postgres | Language::DuckDb)
            {
                let Some((_, end)) = quoted(&characters, index, '\'', true) else {
                    return Ok((tokens, false));
                };
                index = end;
                tokens.push(Token::Text);
                continue;
            }
            if word == "U"
                && at(index) == Some('&')
                && at(index + 1) == Some('"')
                && language == Language::Postgres
            {
                refuse!(
                    "a name written with escapes (`U&\"...\"`) is refused in a read-only query"
                );
            }
            tokens.push(Token::Word(word));
            continue;
        }
        let quote = match character {
            '\'' => Some(('\'', reading.escapes_in_strings)),
            '"' => Some(('"', reading.escapes_in_double_quotes)),
            '`' => Some((
                '`',
                matches!(
                    language,
                    Language::ClickHouse | Language::BigQuery | Language::SqlPlusPlus
                ),
            )),
            '[' if language == Language::Sqlite => Some((']', false)),
            _ => None,
        };
        if let Some((closing, backslash_escapes)) = quote {
            let Some((name, end)) = quoted(&characters, index, closing, backslash_escapes) else {
                return Ok((tokens, false));
            };
            index = end;
            tokens.push(if character == '\'' {
                Token::Text
            } else {
                Token::Quoted(name.to_uppercase())
            });
            continue;
        }
        if character.is_control() && !character.is_whitespace() {
            refuse!("control characters are refused in a read-only query");
        }
        if !character.is_whitespace() {
            tokens.push(Token::Symbol(character));
        }
        index += 1;
    }
    Ok((tokens, true))
}

pub(crate) fn opens_a_line_comment(characters: &[char], index: usize, language: Language) -> bool {
    let next = characters.get(index + 1).copied();
    match characters.get(index) {
        // To MySQL `--` is a comment only before a space: `1--1` is two.
        Some('-') if next == Some('-') => {
            language != Language::MySql
                || characters
                    .get(index + 2)
                    .is_none_or(|after| after.is_whitespace() || after.is_control())
        }
        Some('#') => match language {
            Language::MySql => true,
            Language::ClickHouse => matches!(next, Some('!' | ' ')),
            _ => false,
        },
        Some('/') if next == Some('/') => {
            matches!(language, Language::ClickHouse | Language::Cql)
        }
        _ => false,
    }
}

/// The `$tag$` that opens a string at `index`, if one does.
pub(crate) fn dollar_quote(
    characters: &[char],
    index: usize,
    language: Language,
) -> Option<Vec<char>> {
    if !matches!(
        language,
        Language::Postgres | Language::ClickHouse | Language::Cql | Language::DuckDb
    ) {
        return None;
    }
    let length = characters
        .get(index + 1..)?
        .iter()
        .position(|character| *character == '$')?;
    let tag = characters.get(index + 1..index + 1 + length)?;
    let is_a_tag = tag
        .iter()
        .all(|character| character.is_alphanumeric() || *character == '_')
        && (language != Language::Cql || tag.is_empty())
        && (!matches!(language, Language::Postgres | Language::DuckDb)
            || !tag.first().is_some_and(|first| first.is_ascii_digit()));
    is_a_tag.then(|| {
        characters
            .get(index..index + length + 2)
            .map(<[char]>::to_vec)
    })?
}

/// Whether `word` and the quote right after it open one of Oracle's strings that take
/// a quote as it is: `q'[it's]'`.
pub(crate) fn opens_an_alternative_quote(
    word: &str,
    next: Option<char>,
    language: Language,
) -> bool {
    language == Language::Oracle
        && next == Some('\'')
        && ["Q", "NQ"]
            .iter()
            .any(|mark| word.eq_ignore_ascii_case(mark))
}

/// The text of such a string, whose quote is at `quote`, and the index after its end.
pub(crate) fn alternative_quoted(characters: &[char], quote: usize) -> Option<(String, usize)> {
    let closing = match *characters.get(quote + 1)? {
        '[' => ']',
        '{' => '}',
        '<' => '>',
        '(' => ')',
        other => other,
    };
    let text = characters.get(quote + 2..)?;
    let length = text.windows(2).position(|pair| pair == [closing, '\''])?;
    Some((text.get(..length)?.iter().collect(), quote + length + 4))
}

/// The text of the quote that opens at `start`, and the index after its end.
pub(crate) fn quoted(
    characters: &[char],
    start: usize,
    closing: char,
    backslash_escapes: bool,
) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut index = start + 1;
    loop {
        let character = *characters.get(index)?;
        if character == '\\' && backslash_escapes {
            text.push(*characters.get(index + 1)?);
            index += 2;
        } else if character == closing {
            if characters.get(index + 1) != Some(&closing) {
                return Some((text, index + 1));
            }
            text.push(closing);
            index += 2;
        } else {
            text.push(character);
            index += 1;
        }
    }
}

fn check_tokens(tokens: &[Token], language: Language) -> Result<()> {
    let length = tokens
        .iter()
        .rposition(|token| *token != Token::Symbol(';'))
        .map_or(0, |last| last + 1);
    let tokens = tokens.get(..length).unwrap_or_default();
    if tokens.contains(&Token::Symbol(';')) {
        refuse!("only one statement can be run at a time");
    }
    let mut start = tokens
        .iter()
        .skip_while(|token| **token == Token::Symbol('('));
    let first = match start.next() {
        Some(Token::Word(word)) => word.as_str(),
        Some(_) => refuse!("only reads can be run here, and this does not start one"),
        None => refuse!("there is no statement to run"),
    };
    // `ANALYZE FORMAT=JSON` is MariaDB's `EXPLAIN ANALYZE`; `ANALYZE TABLE` writes.
    let describes_a_run = language == Language::MySql
        && first == "ANALYZE"
        && start.next().is_some_and(|token| token.is_word("FORMAT"));
    let changes_the_current_database = first == "USE"
        && matches!(
            language,
            Language::MySql | Language::Postgres | Language::Cql
        );
    if !starters(language).contains(&first) && !describes_a_run && !changes_the_current_database {
        refuse!(
            "only reads can be run here, and `{first}` does not start one (allowed: {})",
            starters(language).join(", ")
        );
    }
    // `EXPLAIN PLAN INTO t FOR ...` would write into any table.
    if first == "EXPLAIN"
        && matches!(language, Language::Oracle | Language::SapHana)
        && !(start.next().is_some_and(|token| token.is_word("PLAN"))
            && start.next().is_some_and(|token| token.is_word("FOR")))
    {
        refuse!("only `EXPLAIN PLAN FOR` can be run here, without a table to write into");
    }
    // `EXPLAIN ANALYZE` runs what it explains, `SET` and `PRAGMA` included.
    if first == "EXPLAIN" && language == Language::DuckDb && !explains_a_read(tokens) {
        refuse!("only a query can be explained in a read-only query");
    }
    // A read-only transaction does not keep the server from writing a file.
    if language == Language::MySql
        && let Some(target) = ["OUTFILE", "DUMPFILE"]
            .iter()
            .find(|target| tokens.iter().any(|token| token.is_word(target)))
    {
        refuse!("`{target}` writes a file on the server, so it is refused in a read-only query");
    }
    check_calls(tokens, language)
}

/// Whether what follows `EXPLAIN` of DuckDB and its options starts as a read.
fn explains_a_read(tokens: &[Token]) -> bool {
    let mut rest = tokens
        .iter()
        .skip_while(|token| !token.is_word("EXPLAIN"))
        .skip(1)
        .skip_while(|token| token.is_word("ANALYZE") || token.is_word("ANALYSE"))
        .peekable();
    if rest.peek() == Some(&&Token::Symbol('(')) {
        let mut depth = 0usize;
        for token in rest.by_ref() {
            match token {
                Token::Symbol('(') => depth += 1,
                Token::Symbol(')') => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
    }
    matches!(
        rest.find(|token| **token != Token::Symbol('(')),
        Some(Token::Word(word))
            if word != "EXPLAIN" && starters(Language::DuckDb).contains(&word.as_str())
    )
}

/// Refuses a call that does more than read, whether or not the function's name
/// is in quotes, and the forms that move a sequence without a call.
fn check_calls(tokens: &[Token], language: Language) -> Result<()> {
    let refused = refused_functions(language);
    for (index, token) in tokens.iter().enumerate() {
        let before = |distance: usize| {
            index
                .checked_sub(distance)
                .and_then(|position| tokens.get(position))
        };
        let Some(name) = token.name() else {
            continue;
        };
        let belongs_to_something = before(1) == Some(&Token::Symbol('.'));
        let has_sequences_with_a_column = matches!(
            language,
            Language::Snowflake | Language::Oracle | Language::SapHana
        );
        if has_sequences_with_a_column && name == "NEXTVAL" && belongs_to_something {
            refuse!("`{name}` moves a sequence, so it is refused in a read-only query");
        }
        if language == Language::SqlPlusPlus
            && name == "NEXTVAL"
            && tokens
                .get(index + 1)
                .is_some_and(|token| token.is_word("FOR"))
        {
            refuse!("`NEXTVAL FOR` moves a sequence, so it is refused in a read-only query");
        }
        if moves_a_sequence(tokens.get(index..).unwrap_or_default()) {
            refuse!("`NEXT VALUE FOR` moves a sequence, so it is refused in a read-only query");
        }
        if language == Language::Oracle
            && ["DBMS_", "UTL_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            && tokens.get(index + 1) == Some(&Token::Symbol('.'))
            && !HARMLESS_ORACLE_PACKAGES.contains(&name)
        {
            refuse!("`{name}` may do more than read, so it is refused in a read-only query");
        }
        if tokens.get(index + 1) != Some(&Token::Symbol('(')) {
            continue;
        }
        let is_internal_to_cockroach = language == Language::Postgres
            && belongs_to_something
            && before(2).and_then(Token::name) == Some("CRDB_INTERNAL");
        if is_internal_to_cockroach
            || refused.names.contains(&name)
            || refused
                .prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            refuse!("`{name}` does more than read, so it is refused in a read-only query");
        }
    }
    Ok(())
}

fn moves_a_sequence(tokens: &[Token]) -> bool {
    let mut tokens = tokens.iter();
    ["NEXT", "VALUE", "FOR"]
        .iter()
        .all(|word| tokens.next().is_some_and(|token| token.is_word(word)))
}

fn end_word(word: &mut String, words: &mut Vec<String>) {
    if !word.is_empty() {
        words.push(std::mem::take(word).to_ascii_uppercase());
    }
}

/// Moves past a quoted string or identifier opened by `quote`, where the only
/// escape is the quote doubled -- backslashes were refused before this runs.
fn skip_quoted(
    quote: char,
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<()> {
    while let Some(character) = characters.next() {
        if character == quote {
            if characters.peek() == Some(&quote) {
                characters.next();
                continue;
            }
            return Ok(());
        }
    }
    refuse!("a quote is left open")
}

/// Redis commands that read and do nothing else: no writes, no blocking, no
/// scripts, no server or connection state.
const REDIS_READS: &[&str] = &[
    "GET",
    "MGET",
    "GETRANGE",
    "STRLEN",
    "EXISTS",
    "TYPE",
    "TTL",
    "PTTL",
    "EXPIRETIME",
    "PEXPIRETIME",
    "HGET",
    "HMGET",
    "HGETALL",
    "HKEYS",
    "HVALS",
    "HLEN",
    "HEXISTS",
    "HSTRLEN",
    "HRANDFIELD",
    "HSCAN",
    "HTTL",
    "HPTTL",
    "HEXPIRETIME",
    "HPEXPIRETIME",
    // Valkey's, from version 9 on.
    "CLUSTERSCAN",
    "PHGET",
    "PHGETALL",
    "PHMGET",
    "PHPATHCOUNT",
    "PHPATHEXISTS",
    "PHPATHSCAN",
    "PHPREFIXES",
    "PHSCAN",
    "LRANGE",
    "LLEN",
    "LINDEX",
    "LPOS",
    "SMEMBERS",
    "SCARD",
    "SISMEMBER",
    "SMISMEMBER",
    "SRANDMEMBER",
    "SUNION",
    "SINTER",
    "SDIFF",
    "SINTERCARD",
    "SSCAN",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "ZRANGEBYLEX",
    "ZREVRANGE",
    "ZREVRANGEBYSCORE",
    "ZREVRANGEBYLEX",
    "ZRANK",
    "ZREVRANK",
    "ZSCORE",
    "ZMSCORE",
    "ZCARD",
    "ZCOUNT",
    "ZLEXCOUNT",
    "ZRANDMEMBER",
    "ZUNION",
    "ZINTER",
    "ZDIFF",
    "ZSCAN",
    "XRANGE",
    "XREVRANGE",
    "XLEN",
    "SCAN",
    "KEYS",
    "DBSIZE",
    "PING",
    "ECHO",
    "INFO",
    "TIME",
    "BITCOUNT",
    "BITPOS",
    "GETBIT",
    "GEOPOS",
    "GEODIST",
    "GEOHASH",
    "GEOSEARCH",
    "GEORADIUS_RO",
    "GEORADIUSBYMEMBER_RO",
    "SORT_RO",
    "LCS",
    "BITFIELD_RO",
    "SUBSTR",
    "XINFO",
    "XPENDING",
    "JSON.GET",
    "JSON.MGET",
    "JSON.TYPE",
    "JSON.STRLEN",
    "JSON.ARRLEN",
    "JSON.OBJKEYS",
    "JSON.OBJLEN",
];

/// Commands that read only for some subcommands, and the subcommands that do.
const REDIS_READ_SUBCOMMANDS: &[(&str, &[&str])] = &[
    // The last two are Valkey's.
    ("COMMANDLOG", &["GET", "LEN", "HELP"]),
    ("HOTKEYS", &["GET", "HELP"]),
    (
        "OBJECT",
        &["ENCODING", "FREQ", "IDLETIME", "REFCOUNT", "HELP"],
    ),
    ("MEMORY", &["USAGE", "STATS", "DOCTOR", "HELP"]),
];

/// Refuses a Redis command unless it only reads. The provider sends the whole
/// text as one command, so the command word decides what it does.
pub fn check_redis(text: &str) -> Result<()> {
    let mut tokens = text.split_whitespace();
    let Some(command) = tokens.next().map(str::to_ascii_uppercase) else {
        refuse!("there is no command to run");
    };
    if REDIS_READS.contains(&command.as_str()) {
        return Ok(());
    }
    if let Some((_, allowed)) = REDIS_READ_SUBCOMMANDS
        .iter()
        .find(|(name, _)| *name == command)
    {
        let subcommand = tokens
            .next()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        if allowed.contains(&subcommand.as_str()) {
            return Ok(());
        }
    }
    refuse!("`{command}` is not a Redis command that only reads, so it is refused")
}

/// Refuses an aggregation pipeline that writes its result somewhere: `$out`
/// and `$merge` anywhere in it, nested stages included.
pub fn check_mongo_pipeline(pipeline: &[mongodb::bson::Document]) -> Result<()> {
    fn writes(value: &mongodb::bson::Bson) -> bool {
        match value {
            mongodb::bson::Bson::Document(document) => document
                .iter()
                .any(|(key, value)| key == "$out" || key == "$merge" || writes(value)),
            mongodb::bson::Bson::Array(values) => values.iter().any(writes),
            _ => false,
        }
    }
    if pipeline
        .iter()
        .any(|stage| writes(&mongodb::bson::Bson::Document(stage.clone())))
    {
        refuse!("`$out` and `$merge` write the result into a collection, so they are refused");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_with_no_space_after_its_dashes_hides_nothing_in_a_warehouse() {
        let text = "SELECT 1 --'\n; DROP TABLE t; --'";
        assert!(does_more_than_it_says(DatabaseDriver::StarRocks, text));
        assert!(does_more_than_it_says(DatabaseDriver::Doris, text));
        // To MySQL it is one statement: a string subtracted twice.
        assert!(!does_more_than_it_says(DatabaseDriver::MySQL, text));
        assert!(!does_more_than_it_says(
            DatabaseDriver::Doris,
            "SELECT 1 --it is one"
        ));
    }

    fn reads(text: &str, language: Language) -> bool {
        check_sql(text, language).is_ok()
    }

    const ALL: [Language; 4] = [
        Language::MySql,
        Language::Postgres,
        Language::Sqlite,
        Language::ClickHouse,
    ];

    #[test]
    fn plain_reads_pass() {
        for language in ALL {
            assert!(reads("SELECT id, name FROM users WHERE id = 1", language));
            assert!(
                reads("  select * from t ;  ", language),
                "a trailing ; is fine"
            );
            assert!(reads("WITH x AS (SELECT 1 AS a) SELECT a FROM x", language));
            assert!(reads("SELECT 'DROP TABLE t; --' AS note", language));
            assert!(reads("SELECT 'it''s' AS quoted", language));
        }
        assert!(reads("SHOW TABLES", Language::MySql));
        assert!(reads("DESCRIBE users", Language::MySql));
        assert!(reads(
            "SELECT JSON_EXTRACT(doc, '$.name') FROM t",
            Language::MySql
        ));
        assert!(reads("EXPLAIN SELECT * FROM t", Language::Postgres));
        assert!(reads(
            "SELECT \"order\" FROM \"Orders\"",
            Language::Postgres
        ));
        assert!(reads("SELECT `order` FROM `orders`", Language::MySql));
        assert!(reads("SELECT * FROM users WHERE id = 1", Language::Cql));
    }

    #[test]
    fn every_kind_of_write_is_refused() {
        for language in ALL {
            for text in [
                "INSERT INTO t VALUES (1)",
                "UPDATE t SET a = 1",
                "DELETE FROM t",
                "REPLACE INTO t VALUES (1)",
                "TRUNCATE t",
                "DROP TABLE t",
                "ALTER TABLE t ADD c INT",
                "CREATE TABLE t (a INT)",
                "GRANT ALL ON t TO u",
                "CALL p()",
                "SET a = 1",
                "BEGIN",
                "COMMIT",
                "LOCK TABLES t WRITE",
                "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
                "SELECT * INTO new_table FROM t",
                "SELECT * FROM t INTO OUTFILE 'x'",
                "SELECT * FROM t FOR UPDATE",
                "EXPLAIN ANALYZE DELETE FROM t",
                "EXPLAIN ANALYZE SELECT * FROM t",
                "SELECT nextval('s')",
                "SELECT pg_terminate_backend(1)",
                "SELECT GET_LOCK('x', 1)",
                "SELECT * FROM dblink('x', 'DELETE FROM t')",
                "USE other",
                "VACUUM",
                "PRAGMA writable_schema = 1",
                "SELECT load_extension('/tmp/x.so')",
                "SELECT writefile('/tmp/x', 'data')",
                "EXPLAIN (ANALYZE) SELECT 1",
                "SELECT pg_notify('c', 'x')",
                "SELECT dblink_exec('x', 'DELETE FROM t')",
            ] {
                assert!(!reads(text, language), "{language:?} let through: {text}");
            }
        }
    }

    #[test]
    fn trino_reads_its_catalogs_and_hands_no_text_to_another_database() {
        for text in [
            "SELECT * FROM \"hive\".\"sales\".\"orders\"",
            "SHOW SCHEMAS FROM tpch",
            "VALUES 1, 2",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
        ] {
            assert!(reads(text, Language::Trino), "{text}");
        }
        for text in [
            "SELECT * FROM TABLE(pg.\"system\".query(query => 'SELECT f()'))",
            "SELECT * FROM TABLE(\"pg\".\"system\".\"query\"(query => 'x'))",
            "CALL system.runtime.kill_query('q')",
            "EXPLAIN ANALYZE DELETE FROM t",
            "SET SESSION a = 1",
            "EXECUTE mine",
            "SELECT 1; DROP TABLE t",
        ] {
            assert!(!reads(text, Language::Trino), "{text}");
        }
    }

    #[test]
    fn a_regular_expression_of_influxql_hides_no_statement() {
        for text in [
            "SELECT * FROM \"cpu\" WHERE time > now() - 1h LIMIT 5",
            "SHOW TAG KEYS FROM \"cpu\"",
        ] {
            assert!(reads(text, Language::InfluxDb), "{text}");
        }
        for text in [
            "SELECT * FROM a WHERE b =~ /'/; DROP MEASUREMENT a; SELECT * FROM a WHERE b = 'x'",
            "SELECT * INTO copy FROM cpu",
            "DELETE FROM cpu",
            "DROP MEASUREMENT cpu",
            "KILL QUERY 1",
        ] {
            assert!(!reads(text, Language::InfluxDb), "{text}");
        }
    }

    #[test]
    fn partiql_reads_with_select_only() {
        assert!(reads(
            "SELECT * FROM \"orders\".\"by_day\" WHERE id = 1",
            Language::PartiQl
        ));
        for text in [
            "INSERT INTO \"orders\" VALUE {'id': 1}",
            "UPDATE \"orders\" SET a = 1 WHERE id = 1",
            "DELETE FROM \"orders\" WHERE id = 1",
            "EXISTS(SELECT * FROM \"orders\" WHERE id = 1)",
            "SELECT * FROM `x`",
        ] {
            assert!(!reads(text, Language::PartiQl), "{text}");
        }
    }

    #[test]
    fn a_warehouse_reads_one_statement_whose_strings_are_plain() {
        for text in [
            "SELECT \"SET\" FROM t WHERE a = 'DROP'",
            "SHOW TABLES IN SCHEMA a.b",
            "EXPLAIN USING TEXT SELECT 1",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
        ] {
            assert!(reads(text, Language::Snowflake), "{text}");
        }
        for text in [
            "SELECT 1 ->> UNDROP TABLE t",
            "SELECT $$'$$; DROP TABLE t; SELECT $$'$$",
            "SELECT 'a\\'; DROP TABLE t -- '",
            "SELECT 1 // it's\n; DROP TABLE t",
            "SELECT SYSTEM$CANCEL_ALL_QUERIES(1)",
            "SELECT s.NEXTVAL",
            "CALL p()",
            "PUT file:///etc/passwd @stage",
        ] {
            assert!(!reads(text, Language::Snowflake), "{text}");
        }
        for text in [
            "SELECT `set` FROM `my-project`.`sales`.`orders`",
            "EXPLAIN SELECT 1",
            "SELECT \"it's\"",
        ] {
            assert!(reads(text, Language::BigQuery), "{text}");
        }
        for text in [
            "SELECT '''a' '''; DROP TABLE t -- '",
            "SELECT 1 # it's",
            "SELECT 1 FROM t |> EXPORT DATA OPTIONS (uri = 'gs://b/*')",
            "SELECT r'\\' , 1",
            "CREATE TEMP TABLE t AS SELECT 1",
            "SHOW TABLES",
        ] {
            assert!(!reads(text, Language::BigQuery), "{text}");
        }
    }

    #[test]
    fn cockroach_functions_that_act_on_a_node_are_refused() {
        assert!(!reads(
            "SELECT crdb_internal.force_panic('x')",
            Language::Postgres
        ));
    }

    #[test]
    fn functions_of_the_databases_like_postgres_that_do_more_than_read_are_refused() {
        for sql in [
            "SELECT cancel_query(29)",
            "SELECT reload_config()",
            "SELECT gp_terminate_mpp_backends()",
            "SELECT yb_cancel_transaction('a')",
        ] {
            assert!(!reads(sql, Language::Postgres), "{sql}");
            assert!(!console_reads(sql, Language::Postgres), "{sql}");
        }
        for sql in [
            "SELECT query_id FROM query_activity()",
            "SELECT yb_hash_code(1)",
            "SELECT gp_segment_id FROM t",
        ] {
            assert!(reads(sql, Language::Postgres), "{sql}");
            assert!(console_reads(sql, Language::Postgres), "{sql}");
        }
    }

    #[test]
    fn writes_hidden_where_a_dialect_reads_code_are_refused() {
        for language in ALL {
            for text in [
                // A second statement after a read.
                "SELECT 1; DROP TABLE t",
                "SELECT 1;DELETE FROM t;",
                // MySQL runs the inside of `/*! ... */`.
                "SELECT 1 /*! ; DROP TABLE t */",
                "SELECT /*+ hint */ 1",
                // A comment that one reader ends where another does not.
                "SELECT 1 # '\n; DROP TABLE t; -- '",
                "SELECT 1 -- '\nDELETE FROM t",
                // PostgreSQL dollar quoting holds a quote the simple reader
                // would take for the start of a string.
                "SELECT $$'$$; DROP TABLE t; --'",
                "SELECT $tag$ x $tag$",
                // Backslash escapes mean different things per dialect.
                "SELECT 'a\\'; DROP TABLE t; --'",
                "SELECT E'\\x41'",
                // An open quote hides whatever follows it.
                "SELECT 'never closed",
            ] {
                assert!(!reads(text, language), "{language:?} let through: {text}");
            }
        }
        assert!(
            !reads("SELECT `a` FROM t", Language::Postgres),
            "a backtick is not a quote to PostgreSQL"
        );
        assert!(!reads("SELECT * FROM t // x", Language::Cql));
    }

    #[test]
    fn only_a_read_may_start_the_statement() {
        assert!(!reads("SHOW TABLES", Language::Sqlite));
        assert!(!reads("OPTIMIZE TABLE t", Language::ClickHouse));
        assert!(!reads("SYSTEM FLUSH LOGS", Language::ClickHouse));
        for reaches_out in [
            "SELECT * FROM url('https://example.com/x', 'JSONEachRow')",
            "SELECT * FROM s3('https://bucket/x.csv')",
            "SELECT * FROM remote('host', db.t)",
            "SELECT * FROM file('x.csv')",
            "SELECT * FROM mysql('host:3306', 'db', 't', 'u', 'p')",
        ] {
            assert!(!reads(reaches_out, Language::ClickHouse), "{reaches_out}");
        }
        assert!(
            reads("SELECT url FROM `pages`", Language::MySql),
            "only ClickHouse refuses these"
        );
        assert!(!reads("INSERT INTO t (a) VALUES (1)", Language::Cql));
        assert!(!reads(
            "BEGIN BATCH DELETE FROM t WHERE a = 1 APPLY BATCH",
            Language::Cql
        ));
        assert!(!reads("", Language::MySql));
        assert!(!reads(" ; ", Language::MySql));
    }

    #[test]
    fn a_function_with_side_effects_is_refused_however_its_name_is_written() {
        for (text, language) in [
            (
                "SELECT * FROM TABLE(GETNEXTVAL(order_ids))",
                Language::Snowflake,
            ),
            (
                "SELECT * FROM TABLE(\"GETNEXTVAL\"(order_ids))",
                Language::Snowflake,
            ),
            ("SELECT s.\"NEXTVAL\"", Language::Snowflake),
            (
                "SELECT \"SYSTEM$CANCEL_ALL_QUERIES\"(1)",
                Language::Snowflake,
            ),
            ("SELECT \"pg_terminate_backend\"(1)", Language::Postgres),
            (
                "SELECT pg_catalog.\"nextval\" ('order_ids')",
                Language::Postgres,
            ),
            ("SELECT `get_lock`('a', 1)", Language::MySql),
            ("SELECT load_file('/etc/passwd')", Language::MySql),
            ("SELECT * FROM `url`('https://a')", Language::ClickHouse),
            ("SELECT generateSerialID('a')", Language::ClickHouse),
            (
                "SELECT * FROM EXTERNAL_QUERY('a', 'SELECT f()')",
                Language::BigQuery,
            ),
        ] {
            assert!(!reads(text, language), "{language:?} let through: {text}");
        }
        assert!(
            reads("SELECT \"nextval\", nextvalue FROM t", Language::Postgres),
            "a column of that name is no call"
        );
    }

    fn console_reads(text: &str, language: Language) -> bool {
        check_statement(text, language).is_ok()
    }

    #[test]
    fn a_read_only_console_takes_what_people_write() {
        for (text, language) in [
            ("-- the orders\nSELECT 1; ", Language::MySql),
            ("# the orders\nSELECT 1", Language::MySql),
            (
                "SELECT /*+ NO_MERGE(t) */ * FROM t /* why */",
                Language::MySql,
            ),
            ("SELECT * FROM t WHERE a LIKE '%\\_b%'", Language::MySql),
            ("SELECT 'it\\'s', \"a\\\"b\", 'C:\\\\'", Language::MySql),
            (
                "SELECT comment, start, `set` FROM t FOR UPDATE",
                Language::MySql,
            ),
            ("(SELECT 1) UNION (SELECT 2)", Language::MySql),
            ("SELECT 1--1", Language::MySql),
            ("USE shop", Language::MySql),
            ("ANALYZE FORMAT=JSON SELECT 1", Language::MySql),
            ("SELECT SLEEP(1), url FROM t", Language::MySql),
            ("SELECT '\\d+', E'it\\'s' FROM t", Language::Postgres),
            ("SELECT $$it's; DROP$$, $a$ $$ $a$", Language::Postgres),
            ("SELECT * FROM t WHERE id = $1", Language::Postgres),
            ("SELECT a # 1, b[1] FROM t -- '", Language::Postgres),
            ("EXPLAIN (ANALYZE) SELECT 1", Language::Postgres),
            ("SELECT * FROM crdb_internal.ranges", Language::Postgres),
            ("SELECT lo_get(1), pg_backend_pid()", Language::Postgres),
            ("SELECT [it's] FROM t", Language::Sqlite),
            ("SELECT file, url FROM t // why", Language::ClickHouse),
            ("SELECT 'a\\'b' FROM t", Language::ClickHouse),
            ("SELECT comment FROM t -- why", Language::Cql),
            ("SELECT '\\' AS a -- why", Language::Trino),
            ("SELECT * FROM TABLE(sequence(1, 3))", Language::Trino),
            ("SELECT * FROM \"orders\" -- why", Language::PartiQl),
        ] {
            assert!(
                console_reads(text, language),
                "{language:?} refused: {text}: {:?}",
                check_statement(text, language)
            );
        }
    }

    #[test]
    fn a_read_only_console_hides_no_second_statement_and_no_side_effect() {
        for (text, language) in [
            ("", Language::MySql),
            ("INSERT INTO t VALUES (1)", Language::MySql),
            ("BEGIN", Language::MySql),
            ("START TRANSACTION READ WRITE", Language::MySql),
            ("SET SESSION TRANSACTION READ WRITE", Language::MySql),
            ("ANALYZE TABLE t", Language::MySql),
            ("SELECT 1; COMMIT; DROP TABLE t", Language::MySql),
            ("SELECT 1 /*! ; DROP TABLE t */", Language::MySql),
            ("SELECT 1 /*M! ; DROP TABLE t */", Language::MySql),
            // The string ends in a different place in either mode.
            ("SELECT 'a\\'; DROP TABLE t; -- '", Language::MySql),
            ("SELECT \"a\\\"; DROP TABLE t; -- \"", Language::MySql),
            ("SELECT '\\''; DROP TABLE t; -- '", Language::MySql),
            ("SELECT 1 INTO OUTFILE '/tmp/a'", Language::MySql),
            ("SELECT NEXT VALUE FOR order_ids", Language::MySql),
            ("SELECT `nextval`(order_ids)", Language::MySql),
            ("SELECT GET_LOCK /* why */ ('a', 1)", Language::MySql),
            ("SELECT 'open", Language::MySql),
            ("SELECT 'a\\'; DROP TABLE t; -- '", Language::Postgres),
            ("SELECT E'a\\''; DROP TABLE t; -- '", Language::Postgres),
            ("SELECT $$'$$; DROP TABLE t; --'", Language::Postgres),
            ("SELECT 1 --\r; DROP TABLE t", Language::Postgres),
            ("SELECT /* /* */ 1", Language::Postgres),
            (
                "SELECT U&\"pg_terminate\\005fbackend\"(1)",
                Language::Postgres,
            ),
            ("SELECT \"pg_terminate_backend\"(1)", Language::Postgres),
            ("SELECT crdb_internal.force_panic('a')", Language::Postgres),
            ("SELECT writefile('/tmp/a', 'b')", Language::Sqlite),
            ("PRAGMA writable_schema = 1", Language::Sqlite),
            ("ATTACH '/tmp/a' AS a", Language::Sqlite),
            ("SELECT * FROM url('https://a')", Language::ClickHouse),
            ("SELECT * FROM s3Cluster('a', 'b')", Language::ClickHouse),
            ("DELETE FROM t WHERE a = 1", Language::Cql),
            (
                "SELECT * FROM TABLE(pg.system.query(query => 'SELECT f()'))",
                Language::Trino,
            ),
            (
                "SELECT * FROM TABLE(\"pg\".\"system\".\"query\"(query => 'x'))",
                Language::Trino,
            ),
            ("DELETE FROM \"orders\" WHERE id = 1", Language::PartiQl),
        ] {
            assert!(
                !console_reads(text, language),
                "{language:?} let through: {text}"
            );
        }
    }

    #[test]
    fn redis_reads_pass_and_everything_else_is_refused() {
        for text in [
            "GET key",
            "hgetall user:1",
            "SCAN 0 MATCH a*",
            "OBJECT ENCODING k",
            "MEMORY USAGE k",
            "BITFIELD_RO k GET u8 0",
            "ZRANGEBYSCORE z 0 10",
            "XRANGE s - +",
            "SMEMBERS set",
            "LRANGE list 0 -1",
        ] {
            assert!(check_redis(text).is_ok(), "{text}");
        }
        for text in [
            "SET k v",
            "DEL k",
            "GETDEL k",
            "GETEX k PX 1",
            "GETSET k v",
            "EVAL \"return 1\" 0",
            "FCALL f 0",
            "SORT k STORE d",
            "FLUSHALL",
            "CONFIG SET x y",
            "CLIENT KILL x",
            "SUBSCRIBE c",
            "MONITOR",
            "OBJECT",
            "MEMORY PURGE",
            "SELECT 1",
            "",
        ] {
            assert!(check_redis(text).is_err(), "let through: {text}");
        }
    }

    #[test]
    fn a_pipeline_that_writes_its_result_is_refused() {
        use mongodb::bson::doc;
        assert!(check_mongo_pipeline(&[doc! { "$match": { "a": 1 } }]).is_ok());
        assert!(check_mongo_pipeline(&[doc! { "$match": {} }, doc! { "$out": "copy" }]).is_err());
        assert!(check_mongo_pipeline(&[doc! { "$merge": { "into": "copy" } }]).is_err());
        assert!(
            check_mongo_pipeline(&[doc! {
                "$facet": { "a": [ { "$merge": { "into": "copy" } } ] }
            }])
            .is_err(),
            "nested stages are looked into as well"
        );
    }

    #[test]
    fn the_console_of_each_new_language_reads_and_does_not_write() {
        for (language, text) in [
            (
                Language::Databricks,
                "-- the orders\nSELECT `update`, 'it\\'s' FROM main.shop.orders",
            ),
            (Language::Databricks, "SHOW TABLES IN main.shop"),
            (Language::Oracle, "SELECT t.\"DROP\", v$x FROM t /* all */;"),
            (Language::Oracle, "EXPLAIN PLAN FOR SELECT 1 FROM dual"),
            (
                Language::Oracle,
                "SELECT q'[it's; DROP]', nq'!a!' FROM dual",
            ),
            (
                Language::Oracle,
                "SELECT dbms_lob.substr(a, 10), REPLACE(b, 'a') FROM t",
            ),
            (Language::SapHana, "SELECT TOP 5 * FROM \"SHOP\".\"ORDERS\""),
            (Language::DuckDb, "FROM orders SELECT $$it's DROP$$"),
            (Language::DuckDb, "SUMMARIZE orders"),
            (Language::DuckDb, "PIVOT orders ON city USING sum(total)"),
            (Language::DuckDb, "EXPLAIN ANALYZE FROM orders"),
            (
                Language::DuckDb,
                "EXPLAIN (ANALYZE, FORMAT JSON) (SELECT 1 /* one */)",
            ),
            (
                Language::SqlPlusPlus,
                "SELECT META(o).id, \"DROP\" FROM `shop`.live.orders AS o",
            ),
            (
                Language::SqlPlusPlus,
                "PROFILE SELECT REPLACE(a, 'b', 'c') FROM orders USE KEYS \"k\"",
            ),
            (
                Language::SqlPlusPlus,
                "INFER orders WITH {\"sample_size\": 10}",
            ),
        ] {
            if let Err(error) = check_console_statement(text, language) {
                panic!("{language:?}: {text}: {error}");
            }
        }
        for (language, text) in [
            (Language::Databricks, "SELECT '\\'; DROP TABLE t -- '"),
            (
                Language::Databricks,
                "SELECT remote_query('a', query => 'b')",
            ),
            (Language::Oracle, "SELECT orders_seq.NEXTVAL FROM dual"),
            (
                Language::Oracle,
                "SELECT utl_http.request('http://a') FROM dual",
            ),
            (Language::Oracle, "SELECT q'[it's' FROM dual"),
            (Language::Oracle, "SELECT q'[a]' FROM dual; DROP TABLE t"),
            (
                Language::Oracle,
                "EXPLAIN PLAN INTO orders FOR SELECT 1 FROM dual",
            ),
            (Language::SapHana, "SELECT s.NEXTVAL FROM DUMMY"),
            (Language::SapHana, "SELECT * FROM t FOR UPDATE"),
            (Language::DuckDb, "SELECT $$'$$; DROP TABLE t; SELECT $$'$$"),
            (Language::DuckDb, "EXPLAIN ANALYZE DELETE FROM t"),
            (Language::DuckDb, "EXPLAIN ANALYZE PRAGMA database_list"),
            (Language::DuckDb, "EXPLAIN (ANALYZE) SET threads = 1"),
            (Language::DuckDb, "EXPLAIN ANALYZE COPY t TO 'a.csv'"),
            (
                Language::DuckDb,
                "SELECT * FROM query('SELECT nextval(''s'')')",
            ),
            (
                Language::DuckDb,
                "CALL enable_logging(storage = 'file', storage_path = 'a')",
            ),
            (
                Language::DuckDb,
                "FROM enable_logging(storage = 'file', storage_path = 'a')",
            ),
            (
                Language::DuckDb,
                "WITH x AS (SELECT $$'$$) DELETE FROM t WHERE a = $$'$$",
            ),
            (Language::SqlPlusPlus, "SELECT CURL('http://a')"),
            (Language::SqlPlusPlus, "SELECT NEXTVAL FOR ids"),
            (Language::SqlPlusPlus, "PROFILE DELETE FROM orders"),
            (
                Language::SqlPlusPlus,
                "SELECT 1 AS `a\\``; DROP COLLECTION t; -- `",
            ),
            (Language::SqlPlusPlus, "UPSERT INTO t VALUES ('a', {})"),
        ] {
            assert!(
                check_console_statement(text, language).is_err(),
                "{language:?}: {text}"
            );
        }
    }
}
