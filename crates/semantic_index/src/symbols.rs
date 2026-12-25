use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use fuzzy::CharBag;
use rayon::prelude::*;
use sqlez::connection::Connection;
use sqlez::statement::Statement;

use crate::definitions::{self, Announced, Definition, Signature, Standing, Takes};
use crate::inventory::{self, Found, Looked, StockWriting};
use crate::languages::{self, Readable, Shipped};
use crate::measure;
use crate::modules::{self, InOneFile};
use crate::per_language;
use crate::refresh;
use crate::routes::Route;
use crate::said::{Said, What};
use crate::targets;
use crate::walk;
use crate::written_types::{Base, GO_INTERFACE, last_of};
use util::ResultExt as _;

/// How many files one round of the build pass parses before its symbols are
/// written and dropped.
///
/// The whole project's symbols held at once would be the largest thing the pass
/// ever allocates, and the step has a memory ceiling to meet. Writing in rounds
/// keeps only a round's worth in hand at a time.
const A_ROUND: usize = 256;

/// The project's symbols, in tables of their own.
///
/// Paths, kinds and language names are held once each and referred to by number,
/// and the symbols themselves carry no row identifier. Both are about room: at a
/// quarter of a million symbols, a forty character path written beside every one
/// of them would spend the whole space the plan allows on the paths alone, and a
/// second index over the file column would spend a fifth of it.
pub struct Symbols {
    pub(crate) connection: Connection,
    /// How many times others had written the store when that was last asked.
    written_by_others: Cell<Option<i64>>,
    /// Hears how far a build has got, between zero and one.
    pub tell_how_far: Option<Arc<dyn Fn(f32) + Send + Sync>>,
}

/// How far the write-ahead log beside a store is let grow before the space is
/// given back. A build rewrites every row in one transaction, and without a
/// bound the log keeps the size of the largest one for as long as the store is
/// open.
const LOG_KEPT_ON_DISK: u32 = 16 * 1024 * 1024;

/// What one build pass did.
#[derive(Debug, Clone, Default)]
pub struct Built {
    pub files: usize,
    pub symbols: usize,
    /// Reading and parsing every file and running its outline query.
    pub reading: Duration,
    /// Writing what was found, which is the part the store adds.
    pub writing: Duration,
    pub took: Duration,
    pub bytes: u64,
    pub cores: usize,
    /// The highest the process ever reached, from the kernel's own mark.
    pub the_most_memory: Option<u64>,
}

/// What one file says, beyond the definitions in it: everything the index needs
/// to decide what an occurrence of a name refers to.
///
/// Held together because it is read together and replaced together -- one file
/// changing invalidates all of it at once -- and because a resolution that had
/// to gather these from five places at query time would be doing project-wide
/// work per keystroke, which is the appetite this whole store exists to avoid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileFacts {
    /// The language the file was read as, which every question asked by name is
    /// narrowed by. `None` where whoever recorded the file did not say; such a
    /// file is left out of nothing.
    pub language: Option<String>,
    pub occurrences: Vec<Occurrence>,
    pub locals: Vec<Local>,
    /// Row ranges the language's build switches off, zero-based and inclusive
    /// like every other row here.
    pub gated: Vec<(u32, u32)>,
    /// Where the file sits in the language's own arrangement of code: for Rust,
    /// the crate and the module path. `None` for a file nothing reaches, which
    /// is not the same as one at the root.
    pub placement: Option<Placement>,
    pub imports: Vec<Import>,
    /// Names this file declares as a member of a type.
    ///
    /// Part of the same record as the rest, and replaced with it: a file whose
    /// occurrences were replaced while its members were not is a file the index
    /// answers about wrongly -- it would offer a member's name as a plain one.
    pub members: Vec<String>,
    /// What the types this file declares are built on: the traits its `impl`
    /// blocks are of, base classes, interfaces, embedded structs.
    pub bases: Vec<Base>,
    /// What the file says it is a part of and what it uses, where the language
    /// says so in lines of its own.
    pub said: Vec<Said>,
    /// The addresses that the program answers. Tests answer some too, which are not kept.
    pub routes: Vec<Route>,
}

/// One place a name is written, and what the index resolved it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub name: String,
    /// Zero-based, as tree-sitter and the LSP protocol both count.
    pub row: u32,
    pub column: u32,
    /// The file holding the declaration this occurrence refers to, where the
    /// index could tell. `None` means nothing resolved it -- which is not
    /// "it refers to nothing", and the difference is what keeps an unresolved
    /// occurrence from being counted as a reference to whatever was asked
    /// about.
    pub resolves_to: Option<String>,
}

/// A name bound locally, over the rows it is bound across.
///
/// Rows are zero-based and inclusive, as tree-sitter counts them and as
/// [`Occurrence`] carries them. Every row in this store is counted that way, on
/// purpose: an occurrence is compared against a local's range on every
/// question, and two conventions meeting there would be a silent off-by-one
/// that reads as a resolution bug rather than as a units bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub name: String,
    pub from_row: u32,
    pub to_row: u32,
}

/// Where a file sits in the language's arrangement of code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The crate, package or module group the file belongs to.
    pub unit: String,
    /// The path within it, as the language spells it.
    pub path: String,
}

/// A name a file brings into scope, what it means there, and where the line
/// that brings it in is written.
///
/// The position is not decoration: a rename that changed every use of a name
/// and left the `use` line spelling the old one does not compile, and the
/// references query deliberately does not capture an imported name -- it is a
/// plain identifier there, and capturing it would have widened the query to
/// every identifier in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub name: String,
    pub means: String,
    pub row: u32,
    pub column: u32,
    /// Whether the name stands for that path throughout the file. Not so for
    /// `thing` in `use a::thing as other`, which is only written there, nor for
    /// a `use` inside one function, nor for a name two `use` lines spell
    /// differently -- each is a place a rename has to change and none says what
    /// the bare name means elsewhere in the file.
    pub binds: bool,
}

/// How the project declares a name, once what only announces a declaration or
/// attaches to one is told from the declaration itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HowDeclared {
    Nowhere,
    /// The one place it is declared: its body where the project holds one, and
    /// otherwise the one line that announces it.
    Once(Definition),
    /// More than one thing has this name, and the name alone cannot say which.
    Several,
}

/// Every announcement of one name that says the same thing, counted.
struct Announcements {
    what: Announced,
    owner: Option<String>,
    times: usize,
    files: usize,
}

impl Announcements {
    /// Whether all of these announce `definition` and nothing else.
    ///
    /// C and C++ overload by parameters, which nothing here compares, so a file
    /// announcing one function twice may be announcing two. The same prototype
    /// in several files is only the ordinary way to share it.
    fn are_of(&self, definition: &Definition) -> bool {
        if self.owner != definition.owner {
            return false;
        }
        let is_a_function = definition.kind == "function_definition";
        match self.what {
            Announced::Type => {
                per_language::declares_a_type(&definition.language, &definition.kind)
            }
            Announced::Function => is_a_function && self.times == self.files,
            Announced::Method => is_a_function && self.times == 1,
            // What is no function is not overloaded.
            Announced::Value => {
                matches!(definition.kind.as_str(), "init_declarator" | "identifier")
            }
        }
    }
}

const DEFINES: i64 = 0;
const ANNOUNCES: [Announced; 4] = [
    Announced::Type,
    Announced::Function,
    Announced::Method,
    Announced::Value,
];
const FIRST_ANNOUNCED: i64 = 1;
const LAST_ANNOUNCED: i64 = ANNOUNCES.len() as i64;
const ATTACHES: i64 = LAST_ANNOUNCED + 1;

fn number_of(standing: Standing) -> i64 {
    match standing {
        Standing::Defines => DEFINES,
        Standing::Announces(what) => ANNOUNCES
            .iter()
            .position(|one| *one == what)
            .map_or(DEFINES, |at| at as i64 + FIRST_ANNOUNCED),
        Standing::Attaches => ATTACHES,
    }
}

fn standing_of(number: i64) -> Standing {
    if number == ATTACHES {
        return Standing::Attaches;
    }
    usize::try_from(number - FIRST_ANNOUNCED)
        .ok()
        .and_then(|at| ANNOUNCES.get(at))
        .map_or(Standing::Defines, |what| Standing::Announces(*what))
}

const WITHOUT_AN_END: i64 = 0xffff;

/// Both bounds in one number, and never zero, which is how sqlite reads a null.
fn number_of_what_it_takes(takes: Takes) -> i64 {
    let most = takes.most.map_or(WITHOUT_AN_END, i64::from);
    ((i64::from(takes.least) << 16) | most) + 1
}

fn what_it_takes_of(number: i64) -> Option<Takes> {
    let bounds = number.checked_sub(1).filter(|bounds| *bounds >= 0)?;
    let most = bounds & 0xffff;
    Some(Takes {
        least: u16::try_from(bounds >> 16).ok()?,
        most: match most {
            WITHOUT_AN_END => None,
            most => Some(u16::try_from(most).ok()?),
        },
    })
}

/// What [`read_definition`] reads, in the order it reads it.
const EVERY_DEFINITION: &str = "SELECT files.path, symbols.name, kinds.name, symbols.line,
            languages.name, symbols.standing, owners.name, given.name, of_a_go_method.name,
            symbols.takes
     FROM symbols
     JOIN files ON files.id = symbols.file
     JOIN kinds ON kinds.id = symbols.kind
     JOIN languages ON languages.id = symbols.language
     LEFT JOIN type_names AS owners ON owners.id = symbols.owner
     LEFT JOIN type_names AS given ON given.id = symbols.gives
     LEFT JOIN type_names AS of_a_go_method ON of_a_go_method.id = symbols.of_a_go_method";

/// The same without the signatures, which a search never shows: it is read again
/// on every save, and for every declaration of the project.
const EVERY_DEFINITION_TO_SEARCH: &str = "SELECT files.path, symbols.name, kinds.name,
            symbols.line, languages.name, symbols.standing, owners.name, NULL, NULL, NULL,
            symbols.file
     FROM symbols
     JOIN files ON files.id = symbols.file
     JOIN kinds ON kinds.id = symbols.kind
     JOIN languages ON languages.id = symbols.language
     LEFT JOIN type_names AS owners ON owners.id = symbols.owner";

/// The languages [`per_language::family_of`] names, for [`bind_family`] to fill.
const THE_FAMILY: &str = "(SELECT id FROM languages WHERE name IN (?, ?, ?))";
const _: () = assert!(per_language::MOST_IN_A_FAMILY == 3);

fn bind_family(statement: &Statement, first_place: i32, language: &str) -> Result<()> {
    for (place, name) in (first_place..).zip(per_language::family_of(language)) {
        statement.bind_text(place, name)?;
    }
    Ok(())
}

/// Leaves out what is written in files of another family.
fn written_in_the_family() -> String {
    format!("(files.language IS NULL OR files.language IN {THE_FAMILY})")
}

/// Which arrangement of tables this version reads. Raised whenever a column
/// changes meaning or leaves, so a store written before the change is rebuilt
/// from the files rather than read as though it agreed.
pub const SCHEMA_VERSION: u32 = 10;

const EVERY_TABLE: [&str; 16] = [
    "symbols",
    "files",
    "kinds",
    "languages",
    "occurrences",
    "locals",
    "gated",
    "placement",
    "imports",
    "members",
    "bases",
    "said",
    "routes",
    "type_names",
    "fingerprints",
    "stock",
];

/// Every question resolution asks is asked by name, and none of the tables is
/// keyed by one. Measured before these existed: a single question took 192 ms,
/// because each of the five lookups walked the whole table -- 182,171 symbols
/// in this project. The store is 99 MB without them; what they buy is the
/// difference between a question answered while the reader is still moving the
/// cursor and one that arrives after.
const INDEXES: [(&str, &str); 10] = [
    ("symbols_by_name", "symbols (name, standing)"),
    ("occurrences_by_name", "occurrences (name)"),
    ("locals_by_name", "locals (name)"),
    ("members_by_name", "members (name)"),
    ("imports_by_name", "imports (name)"),
    (
        "symbols_by_owner",
        "symbols (owner) WHERE owner IS NOT NULL",
    ),
    ("bases_by_type", "bases (type)"),
    ("bases_by_base", "bases (base)"),
    ("placement_by_unit", "placement (unit)"),
    ("said_by_means", "said (means)"),
];

impl Symbols {
    /// Opens the symbols kept at `path`, creating them if there are none.
    pub fn open(path: &Path) -> Result<Self> {
        let uri = path.to_str().context("the store's own path is not text")?;
        let connection = Connection::open_file(uri);
        // What lets [`Symbols::open_for_reading`] answer while this one writes.
        // A disk that cannot hold such a log still holds a store that works; it
        // is only that a reader then waits for the writer.
        for pragma in [
            "PRAGMA journal_mode = WAL".to_string(),
            format!("PRAGMA journal_size_limit = {LOG_KEPT_ON_DISK}"),
        ] {
            run(&connection, &pragma)
                .context("letting the store be read while it is written")
                .log_err();
        }
        Self::of(connection)
    }

    /// Opens a store another [`Symbols`] writes, to be asked questions of while
    /// it does. A question is answered from the last pass that finished: a pass
    /// is one transaction, and until it is committed nothing of it is seen here.
    ///
    /// The store has to have been opened by its writer first, which is what
    /// makes its tables.
    pub fn open_for_reading(path: &Path) -> Result<Self> {
        let uri = path.to_str().context("the store's own path is not text")?;
        let connection = Connection::open_file(uri);
        anyhow::ensure!(
            connection.persistent(),
            "the store could not be opened a second time for reading"
        );
        run(&connection, "PRAGMA query_only = ON").context("opening the store for reading")?;
        Ok(Self {
            connection,
            written_by_others: Cell::new(None),
            tell_how_far: None,
        })
    }

    /// Symbols that live only as long as the process, for tests.
    pub fn open_in_memory() -> Result<Self> {
        Self::of(Connection::open_memory(None))
    }

    fn of(connection: Connection) -> Result<Self> {
        let store = Self {
            connection,
            written_by_others: Cell::new(None),
            tell_how_far: None,
        };
        // Before the tables are made, not after: a migration that throws away
        // what an older version wrote has to run while those tables are still
        // the old ones, or it drops the ones just created and leaves the store
        // without them until the next open.
        store.migrate()?;
        store.prepare_tables()?;
        Ok(store)
    }

    fn prepare_tables(&self) -> Result<()> {
        // One statement per call: sqlez prepares every statement of a call
        // before running any of them, so an index prepared alongside the table
        // it is on would be prepared before that table exists.
        for statement in [
            "CREATE TABLE IF NOT EXISTS files (
                 id INTEGER PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE,
                 language INTEGER
             ) STRICT;",
            "CREATE TABLE IF NOT EXISTS kinds (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE
             ) STRICT;",
            "CREATE TABLE IF NOT EXISTS languages (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE
             ) STRICT;",
            // The names types are written by, wherever a declaration writes
            // one: as the type a member is of, as what a field or a function
            // gives, as a base. The whole signatures of Go methods are held
            // here too, being written over and over just the same.
            "CREATE TABLE IF NOT EXISTS type_names (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE
             ) STRICT;",
            // Keyed by file and by where in that file the symbol was found,
            // and holding no row identifier of its own: the rows of one file
            // then sit together, so replacing what a file defines is a walk
            // over a range rather than a lookup through a second index. That
            // index would have cost a fifth of the room the whole store is
            // allowed. `place` is there because nothing else about a symbol is
            // guaranteed unique -- two definitions can share a file, a line, a
            // name and a kind -- and a key that collides would fail a build
            // rather than record it.
            "CREATE TABLE IF NOT EXISTS symbols (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 kind INTEGER NOT NULL,
                 language INTEGER NOT NULL,
                 line INTEGER NOT NULL,
                 standing INTEGER NOT NULL,
                 owner INTEGER,
                 gives INTEGER,
                 of_a_go_method INTEGER,
                 takes INTEGER,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // What a file's reference query recognised, and what each
            // occurrence resolves to when the store knows. Clustered by file
            // for the same reason `symbols` is: replacing one file's rows is a
            // walk over a range rather than a lookup through a second index.
            //
            // `resolves_to` is the file a name was resolved to and is null
            // where nothing resolved it -- which is not the same as "resolved
            // to nothing", and a store that could not tell the two apart would
            // read every unresolved occurrence as a reference to whatever the
            // reader asked about.
            "CREATE TABLE IF NOT EXISTS occurrences (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 row INTEGER NOT NULL,
                 column INTEGER NOT NULL,
                 resolves_to INTEGER,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // A name bound locally, with the rows it is bound over. Ranges
            // rather than a bare set of names, because a set can only say "this
            // name is somebody's local somewhere" and make the index decline
            // the name everywhere -- which is what it does today and what
            // costs it two names in three.
            "CREATE TABLE IF NOT EXISTS locals (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 from_row INTEGER NOT NULL,
                 to_row INTEGER NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // Row ranges the language's build switches off. Kept per file
            // because that is the unit everything else here is replaced by.
            "CREATE TABLE IF NOT EXISTS gated (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 from_row INTEGER NOT NULL,
                 to_row INTEGER NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // Where a file sits in the language's own arrangement of code --
            // for Rust, which crate and which module path -- and what it
            // brings into scope. One row per file for the placement, many for
            // the imports.
            "CREATE TABLE IF NOT EXISTS placement (
                 file INTEGER PRIMARY KEY,
                 unit TEXT NOT NULL,
                 path TEXT NOT NULL
             ) STRICT, WITHOUT ROWID;",
            // Names the project declares as a member of a type -- a method, a
            // field, an associated item. Names rather than positions, because
            // the question asked of this table is whether a *name* is a member
            // anywhere: two module-level items of one name are told apart by
            // which module each is in, two members of one name only by the type
            // they are written on, and types are what this knows nothing about.
            "CREATE TABLE IF NOT EXISTS members (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            "CREATE TABLE IF NOT EXISTS imports (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 means TEXT NOT NULL,
                 row INTEGER NOT NULL,
                 column INTEGER NOT NULL,
                 binds INTEGER NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // Which type is built on which, as the declaration says it. `base`
            // is the last name alone, which is what the types built on one are
            // asked for by, and `written` is all of it.
            "CREATE TABLE IF NOT EXISTS bases (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 type INTEGER NOT NULL,
                 base INTEGER NOT NULL,
                 written INTEGER NOT NULL,
                 line INTEGER NOT NULL,
                 last_line INTEGER NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // What a file says of its package and of what it uses. Apart from
            // `imports`, which only holds Rust, and where every row is a place
            // a rename has to change.
            "CREATE TABLE IF NOT EXISTS said (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 what INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 means TEXT NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // The addresses that a program of the project answers.
            "CREATE TABLE IF NOT EXISTS routes (
                 file INTEGER NOT NULL,
                 place INTEGER NOT NULL,
                 method TEXT NOT NULL,
                 path TEXT NOT NULL,
                 handler TEXT NOT NULL,
                 row INTEGER NOT NULL,
                 PRIMARY KEY (file, place)
             ) STRICT, WITHOUT ROWID;",
            // What the files of a dependency looked like when they were read,
            // under whatever name their reader gave them. For a project, only
            // which program read it.
            "CREATE TABLE IF NOT EXISTS fingerprints (
                 name TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL
             ) STRICT, WITHOUT ROWID;",
            // What every file of a project looked like when it was last read,
            // those of no language among them: that a file is of none is worth
            // as little to find out again. Apart from `files`, which holds only
            // what the index can be asked about.
            "CREATE TABLE IF NOT EXISTS stock (
                 path TEXT PRIMARY KEY,
                 bytes INTEGER NOT NULL,
                 changed_at INTEGER NOT NULL,
                 touched_at INTEGER NOT NULL,
                 settled INTEGER NOT NULL,
                 contents BLOB
             ) STRICT, WITHOUT ROWID;",
        ] {
            run(&self.connection, statement).context("preparing the symbol tables")?;
        }

        self.index_by_name()
    }

    fn index_by_name(&self) -> Result<()> {
        for (name, what) in INDEXES {
            run(
                &self.connection,
                &format!("CREATE INDEX IF NOT EXISTS {name} ON {what}"),
            )
            .context("indexing what is asked for by name")?;
        }
        Ok(())
    }

    /// Empties the store to be filled anew, in the transaction that fills it.
    ///
    /// The indexes go too. Written along with the rows they are most of what
    /// filling a store costs, each name landing in another place of them, and
    /// they end up half empty; made at the end they are sorted once.
    fn clear(&self) -> Result<()> {
        for (name, _) in INDEXES {
            run(&self.connection, &format!("DROP INDEX IF EXISTS {name}"))
                .context("clearing the store")?;
        }
        for table in EVERY_TABLE {
            run(&self.connection, &format!("DELETE FROM {table}")).context("clearing the store")?;
        }
        Ok(())
    }

    /// Brings an older store up to what this version reads, or throws it away
    /// when it cannot.
    ///
    /// A store is a cache of what the files say, so the cheapest honest answer
    /// to "this file was written by a version that arranged things differently"
    /// is to build it again from the files. What must not happen is reading it
    /// as though it were current: a table missing a column that a query names
    /// fails the query, and a table whose rows mean something else answers
    /// wrongly and silently.
    fn migrate(&self) -> Result<()> {
        let held = self.version()?;
        if held == SCHEMA_VERSION {
            return Ok(());
        }
        anyhow::ensure!(
            held <= SCHEMA_VERSION,
            "this store was written by a newer version of the index (schema {held}, this reads \
             {SCHEMA_VERSION}); it is not read rather than read wrongly"
        );
        // Unconditionally, and not only for a store that already carried a
        // version: a store written before versions were recorded reads as
        // version zero, which is exactly the store whose tables may mean
        // something else. A store being made for the first time reads as zero
        // too, and dropping tables it does not have yet costs nothing --
        // migration runs before they are made.
        //
        // Every table, because they refer to one another by number: a file's
        // rows kept while the numbers they point at are handed out afresh would
        // be read as some other file's.
        for table in EVERY_TABLE {
            run(&self.connection, &format!("DROP TABLE IF EXISTS {table}"))
                .context("clearing what an older store held")?;
        }
        run(
            &self.connection,
            &format!("PRAGMA user_version = {SCHEMA_VERSION}"),
        )
        .context("recording which version wrote this store")
    }

    /// What version wrote this store. Zero for a store written before versions
    /// were recorded, which is also what SQLite answers for a new file.
    pub fn version(&self) -> Result<u32> {
        let mut statement = Statement::prepare(&self.connection, "PRAGMA user_version")?;
        let held = statement.maybe(|row| row.column_int64(0))?;
        Ok(held.unwrap_or_default() as u32)
    }

    /// Whether anything but this has written the store since the last time this
    /// was asked, as another window over the same project does. What is kept in
    /// memory of the store is then no longer what it says.
    pub fn was_written_by_others(&self) -> Result<bool> {
        let mut statement = Statement::prepare(&self.connection, "PRAGMA data_version")?;
        let now = statement.maybe(|row| row.column_int64(0))?;
        Ok(self.written_by_others.replace(now) != now)
    }

    /// How many rows have been written through this, for as long as it is open.
    pub(crate) fn rows_written(&self) -> Result<u64> {
        let mut statement = Statement::prepare(&self.connection, "SELECT total_changes()")?;
        let counted = statement.maybe(|row| row.column_int64(0))?;
        Ok(counted.unwrap_or_default() as u64)
    }

    pub(crate) fn fingerprint_of(&self, name: &str) -> Result<Option<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT fingerprint FROM fingerprints WHERE name = ?",
        )?;
        statement.bind_text(1, name)?;
        statement.maybe(|row| Ok(row.column_text(0)?.to_string()))
    }

    pub(crate) fn record_fingerprint(&self, name: &str, fingerprint: &str) -> Result<()> {
        let mut statement = Statement::prepare(
            &self.connection,
            "INSERT INTO fingerprints (name, fingerprint) VALUES (?, ?)
             ON CONFLICT (name) DO UPDATE SET fingerprint = excluded.fingerprint",
        )?;
        statement.bind_text(1, name)?;
        statement.bind_text(2, fingerprint)?;
        statement.exec()
    }

    /// The store as though these files alone declared anything in it. It can no
    /// longer be written through.
    pub(crate) fn narrowed_to<'a>(
        self,
        paths: impl IntoIterator<Item = &'a String>,
    ) -> Result<Self> {
        run(
            &self.connection,
            "CREATE TEMP TABLE within (file INTEGER PRIMARY KEY)",
        )
        .context("narrowing the store to some of its files")?;
        {
            let mut within = Statement::prepare(
                &self.connection,
                "INSERT OR IGNORE INTO within SELECT id FROM files WHERE path = ?",
            )?;
            for path in paths {
                within.reset();
                within.bind_text(1, path)?;
                within.exec()?;
            }
        }
        // sqlite looks among what a connection holds for itself first, so every
        // question asked of the table is asked of the view named after it.
        for table in ["symbols", "bases"] {
            run(
                &self.connection,
                &format!(
                    "CREATE TEMP VIEW {table} AS SELECT * FROM main.{table}
                     WHERE file IN (SELECT file FROM within)"
                ),
            )
            .context("narrowing the store to some of its files")?;
        }
        Ok(self)
    }

    /// Replaces everything recorded for one file.
    ///
    /// An empty list is not the same as never having read the file: it records
    /// that the file was read and defines nothing, which is what stops a later
    /// pass reading it again for no reason.
    pub fn record(&self, path: &str, found: &[Definition]) -> Result<()> {
        self.in_one_transaction(|store| {
            let mut writing = Writing::on(&store.connection)?;
            writing.replace(path, found)
        })
    }

    /// Drops everything recorded for one file, and says whether there was any.
    pub fn forget(&self, path: &str) -> Result<bool> {
        self.in_one_transaction(|store| {
            let mut writing = Writing::on(&store.connection)?;
            writing.forget(path)
        })
    }

    /// How many symbols the store holds.
    pub fn count(&self) -> Result<usize> {
        let mut statement = Statement::prepare(&self.connection, "SELECT COUNT(*) FROM symbols")?;
        let counted = statement.maybe(|row| row.column_int64(0))?;
        Ok(counted.unwrap_or_default() as usize)
    }

    /// How many files the store has read, whether they defined anything or not.
    pub fn files(&self) -> Result<usize> {
        let mut statement = Statement::prepare(&self.connection, "SELECT COUNT(*) FROM files")?;
        let counted = statement.maybe(|row| row.column_int64(0))?;
        Ok(counted.unwrap_or_default() as usize)
    }

    /// Every file the store has read, whether it defined anything or not.
    /// Not the same set as the files named by `everything()`: a file that
    /// defines nothing is still a file the index has an opinion about, namely
    /// that there is nothing in it.
    pub fn file_paths(&self) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(&self.connection, "SELECT path FROM files")?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Everything the store holds, which is what a search is built from. What a
    /// declaration gives is left out.
    pub fn everything(&self) -> Result<Vec<Definition>> {
        let mut statement = Statement::prepare(&self.connection, EVERY_DEFINITION_TO_SEARCH)?;
        statement.map(read_definition)
    }

    /// Everything the store holds for one file, in the order it was recorded.
    pub fn in_file(&self, path: &str) -> Result<Vec<Definition>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!("{EVERY_DEFINITION} WHERE files.path = ? ORDER BY symbols.place"),
        )?;
        statement.bind_text(1, path)?;
        statement.map(read_definition)
    }

    /// What one file itself declares under one name, and not what only speaks of
    /// it.
    pub(crate) fn defined_in_file(&self, path: &str, name: &str) -> Result<Vec<Definition>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "{EVERY_DEFINITION}
                 WHERE symbols.file = (SELECT id FROM files WHERE path = ?)
                   AND symbols.name = ? AND symbols.standing = ?
                 ORDER BY symbols.place"
            ),
        )?;
        statement.bind_text(1, path)?;
        statement.bind_text(2, name)?;
        statement.bind_int64(3, DEFINES)?;
        statement.map(read_definition)
    }

    /// Where a file sits in the language's arrangement of code, as a module
    /// tree worked it out.
    pub fn record_placement(&self, path: &str, placement: Option<&Placement>) -> Result<()> {
        self.in_one_transaction(|store| {
            let mut writing = FactWriting::on(&store.connection)?;
            writing.replace_placement(path, placement)
        })
    }

    /// Where every file the module tree reaches sits.
    pub(crate) fn placements(&self) -> Result<Vec<(String, Placement)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT files.path, placement.unit, placement.path
             FROM placement
             JOIN files ON files.id = placement.file",
        )?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Placement {
                    unit: row.column_text(1)?.to_string(),
                    path: row.column_text(2)?.to_string(),
                },
            ))
        })
    }

    /// The language a file was read as, or `None` for one never read.
    pub fn language_of(&self, path: &str) -> Result<Option<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT languages.name
             FROM files
             JOIN languages ON languages.id = files.language
             WHERE files.path = ?",
        )?;
        statement.bind_text(1, path)?;
        statement.maybe(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Marks which of a file's definitions are members of a type. Replaces what
    /// the file had marked before, the way every other per-file record does.
    pub fn record_members(&self, path: &str, names: &[String]) -> Result<()> {
        self.in_one_transaction(|store| {
            let mut writing = FactWriting::on(&store.connection)?;
            writing.replace_members(path, names)
        })
    }

    /// Replaces everything the store holds about how one file's names resolve.
    ///
    /// Separate from [`Symbols::record`] rather than folded into it, because a
    /// definitions pass and a resolution pass cost very different amounts and
    /// are not always both wanted: the outline pass runs over every file at
    /// startup, while resolution is asked for where a question is being
    /// answered.
    pub fn record_facts(&self, path: &str, facts: &FileFacts) -> Result<()> {
        self.in_one_transaction(|store| {
            let mut writing = FactWriting::on(&store.connection)?;
            writing.replace(path, facts)
        })
    }

    pub fn occurrences_in(&self, path: &str) -> Result<Vec<Occurrence>> {
        let mut statement = Statement::prepare(
            &self.connection,
            // Whether the target is null is asked for as its own column, because
            // sqlite hands a null text column back as an empty string: read
            // without this, every occurrence nothing resolved would come back
            // as one resolved to a file with no name, which is the difference
            // this table exists to keep.
            "SELECT occurrences.name, occurrences.row, occurrences.column, resolved.path,
                    occurrences.resolves_to IS NULL
             FROM occurrences
             JOIN files ON files.id = occurrences.file
             LEFT JOIN files AS resolved ON resolved.id = occurrences.resolves_to
             WHERE files.path = ?
             ORDER BY occurrences.place",
        )?;
        statement.bind_text(1, path)?;
        statement.map(|row| {
            Ok(Occurrence {
                name: row.column_text(0)?.to_string(),
                row: row.column_int64(1)? as u32,
                column: row.column_int64(2)? as u32,
                resolves_to: if row.column_int64(4)? == 1 {
                    None
                } else {
                    Some(row.column_text(3)?.to_string())
                },
            })
        })
    }

    pub fn locals_in(&self, path: &str) -> Result<Vec<Local>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT locals.name, locals.from_row, locals.to_row
             FROM locals
             JOIN files ON files.id = locals.file
             WHERE files.path = ?
             ORDER BY locals.place",
        )?;
        statement.bind_text(1, path)?;
        statement.map(|row| {
            Ok(Local {
                name: row.column_text(0)?.to_string(),
                from_row: row.column_int64(1)? as u32,
                to_row: row.column_int64(2)? as u32,
            })
        })
    }

    /// The names one file declares as a member of a type.
    ///
    /// Read per file rather than per name -- which is how the resolution gate
    /// asks -- because the question here is which of a file's declarations are
    /// not the file's own to export.
    pub fn members_in(&self, path: &str) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT members.name
             FROM members
             JOIN files ON files.id = members.file
             WHERE files.path = ?
             ORDER BY members.place",
        )?;
        statement.bind_text(1, path)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Whether the store has ever read this file.
    ///
    /// The one thing that tells "the index read this file and it declares
    /// nothing" apart from "the index has never seen this file", which are the
    /// same empty answer to every other question here.
    pub fn knows(&self, path: &str) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT COUNT(*) FROM files WHERE path = ?",
        )?;
        statement.bind_text(1, path)?;
        let counted = statement.maybe(|row| row.column_int64(0))?;
        Ok(counted.unwrap_or_default() > 0)
    }

    pub fn gated_in(&self, path: &str) -> Result<Vec<(u32, u32)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT gated.from_row, gated.to_row
             FROM gated
             JOIN files ON files.id = gated.file
             WHERE files.path = ?
             ORDER BY gated.place",
        )?;
        statement.bind_text(1, path)?;
        statement.map(|row| Ok((row.column_int64(0)? as u32, row.column_int64(1)? as u32)))
    }

    pub fn placement_of(&self, path: &str) -> Result<Option<Placement>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT placement.unit, placement.path
             FROM placement
             JOIN files ON files.id = placement.file
             WHERE files.path = ?",
        )?;
        statement.bind_text(1, path)?;
        statement.maybe(|row| {
            Ok(Placement {
                unit: row.column_text(0)?.to_string(),
                path: row.column_text(1)?.to_string(),
            })
        })
    }

    pub fn imports_in(&self, path: &str) -> Result<Vec<Import>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT imports.name, imports.means, imports.row, imports.column, imports.binds
             FROM imports
             JOIN files ON files.id = imports.file
             WHERE files.path = ?
             ORDER BY imports.place",
        )?;
        statement.bind_text(1, path)?;
        statement.map(|row| {
            Ok(Import {
                name: row.column_text(0)?.to_string(),
                means: row.column_text(1)?.to_string(),
                row: row.column_int64(2)? as u32,
                column: row.column_int64(3)? as u32,
                binds: row.column_int64(4)? == 1,
            })
        })
    }

    /// How a file of `language` finds this name declared.
    ///
    /// The first question any resolution asks: a name declared once means one
    /// thing, and a name declared twice means the index has to say which -- or
    /// say nothing.
    pub fn how_declared(&self, language: &str, name: &str) -> Result<HowDeclared> {
        let mut defining = self.declared_as(language, name, DEFINES..=DEFINES, 2)?;
        if let Some(only) = defining.pop() {
            let nothing_else = defining.is_empty()
                && self
                    .announcements_of(language, name)?
                    .iter()
                    .all(|announced| announced.are_of(&only));
            return Ok(match nothing_else {
                true => HowDeclared::Once(only),
                false => HowDeclared::Several,
            });
        }
        // What declares it in full is outside the project, or was written by a
        // macro. The one line that speaks of it is then the nearest there is.
        for standings in [FIRST_ANNOUNCED..=LAST_ANNOUNCED, ATTACHES..=ATTACHES] {
            let mut found = self.declared_as(language, name, standings, 2)?;
            if let Some(only) = found.pop() {
                return Ok(match found.is_empty() {
                    true => HowDeclared::Once(only),
                    false => HowDeclared::Several,
                });
            }
        }
        Ok(HowDeclared::Nowhere)
    }

    /// Every declaration [`Self::how_declared`] tells apart under this name, at
    /// most `most` of them: the bodies and whatever announces something no body
    /// here answers for, or what is left where the project holds no body.
    pub fn every_declaration(
        &self,
        language: &str,
        name: &str,
        most: usize,
    ) -> Result<Vec<Definition>> {
        let mut found = self.declared_as(language, name, DEFINES..=DEFINES, most)?;
        let owners: HashSet<Option<String>> = found.iter().map(|one| one.owner.clone()).collect();
        found.extend(
            self.declared_as(language, name, FIRST_ANNOUNCED..=LAST_ANNOUNCED, most)?
                .into_iter()
                .filter(|announced| !owners.contains(&announced.owner)),
        );
        if found.is_empty() {
            found = self.declared_as(language, name, ATTACHES..=ATTACHES, most)?;
        }
        found.truncate(most);
        Ok(found)
    }

    /// The declarations of a name that have one of these standings, at most
    /// `most` of them. Two are as many as it takes to know there is not one.
    fn declared_as(
        &self,
        language: &str,
        name: &str,
        standings: RangeInclusive<i64>,
        most: usize,
    ) -> Result<Vec<Definition>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "{EVERY_DEFINITION}
                 WHERE symbols.name = ? AND symbols.standing BETWEEN ? AND ?
                   AND symbols.language IN {THE_FAMILY}
                 LIMIT ?"
            ),
        )?;
        statement.bind_text(1, name)?;
        statement.bind_int64(2, *standings.start())?;
        statement.bind_int64(3, *standings.end())?;
        bind_family(&statement, 4, language)?;
        statement.bind_int64(4 + per_language::MOST_IN_A_FAMILY as i32, most as i64)?;
        statement.map(read_definition)
    }

    fn announcements_of(&self, language: &str, name: &str) -> Result<Vec<Announcements>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT symbols.standing, owners.name, COUNT(*), COUNT(DISTINCT symbols.file)
                 FROM symbols
                 LEFT JOIN type_names AS owners ON owners.id = symbols.owner
                 WHERE symbols.name = ? AND symbols.standing BETWEEN ? AND ?
                   AND symbols.language IN {THE_FAMILY}
                 GROUP BY symbols.standing, symbols.owner"
            ),
        )?;
        statement.bind_text(1, name)?;
        statement.bind_int64(2, FIRST_ANNOUNCED)?;
        statement.bind_int64(3, LAST_ANNOUNCED)?;
        bind_family(&statement, 4, language)?;
        let counted = statement.map(|row| {
            let Standing::Announces(what) = standing_of(row.column_int64(0)?) else {
                return Ok(None);
            };
            Ok(Some(Announcements {
                what,
                owner: read_type_name(row, 1)?,
                times: row.column_int64(2)? as usize,
                files: row.column_int64(3)? as usize,
            }))
        })?;
        Ok(counted.into_iter().flatten().collect())
    }

    /// The declarations that define a type of this name, at most `most` of them.
    pub(crate) fn types_named(
        &self,
        language: &str,
        name: &str,
        most: usize,
    ) -> Result<Vec<Definition>> {
        let mut found = self.declared_as(language, name, DEFINES..=DEFINES, most)?;
        found.retain(|one| per_language::declares_a_type(&one.language, &one.kind));
        Ok(found)
    }

    /// What files of `language` declare as a member of a type of this name --
    /// of any type of it, where there are several -- and only what is called
    /// `name` where one is given.
    pub(crate) fn members_of(
        &self,
        language: &str,
        owner: &str,
        name: Option<&str>,
        most: usize,
    ) -> Result<Vec<Definition>> {
        // The unary plus keeps sqlite from walking every declaration called
        // `new` to find the one a type has.
        let narrowed = match name {
            Some(_) => "AND +symbols.name = ?",
            None => "",
        };
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "{EVERY_DEFINITION}
                 WHERE symbols.owner = (SELECT id FROM type_names WHERE name = ?)
                   AND +symbols.language IN {THE_FAMILY} {narrowed}
                 LIMIT ?"
            ),
        )?;
        statement.bind_text(1, owner)?;
        bind_family(&statement, 2, language)?;
        let mut next = 2 + per_language::MOST_IN_A_FAMILY as i32;
        if let Some(name) = name {
            statement.bind_text(next, name)?;
            next += 1;
        }
        statement.bind_int64(next, most as i64)?;
        statement.map(read_definition)
    }

    /// What the types of this name say they are built on, with the file each
    /// says it in.
    pub(crate) fn bases_of(&self, language: &str, name: &str) -> Result<Vec<(String, Base)>> {
        self.bases_where("type", language, name)
    }

    /// The types that say they are built on something of this name, whatever it
    /// is qualified by.
    pub(crate) fn built_on(&self, language: &str, name: &str) -> Result<Vec<(String, Base)>> {
        self.bases_where("base", language, name)
    }

    fn bases_where(&self, column: &str, language: &str, name: &str) -> Result<Vec<(String, Base)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path, types.name, written.name, bases.line, bases.last_line
                 FROM bases
                 JOIN files ON files.id = bases.file
                 JOIN type_names AS types ON types.id = bases.type
                 JOIN type_names AS written ON written.id = bases.written
                 WHERE bases.{column} = (SELECT id FROM type_names WHERE name = ?) AND {}
                 ORDER BY files.path, bases.place",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Base {
                    of: row.column_text(1)?.to_string(),
                    written: row.column_text(2)?.to_string(),
                    line: row.column_int64(3)? as u32,
                    last_line: row.column_int64(4)? as u32,
                },
            ))
        })
    }

    /// What a file says of its package and of what it uses, in the order it says
    /// it.
    pub(crate) fn said_by(&self, path: &str) -> Result<Vec<Said>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT said.what, said.name, said.means
             FROM said
             JOIN files ON files.id = said.file
             WHERE files.path = ?
             ORDER BY said.place",
        )?;
        statement.bind_text(1, path)?;
        let read = statement.map(read_said)?;
        Ok(read.into_iter().flatten().collect())
    }

    /// Whether some file of the project says it is of this package.
    pub(crate) fn holds_the_package(&self, package: &str) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT 1 FROM said WHERE what = {} AND means = ? LIMIT 1",
                What::Package.number()
            ),
        )?;
        statement.bind_text(1, package)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    /// What the files of `language` import under this name, the most used first.
    pub fn imported_as(&self, language: &str, name: &str) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT said.means
                 FROM said
                 JOIN files ON files.id = said.file
                 WHERE said.what = {} AND said.name = ? AND files.language IN {THE_FAMILY}
                 GROUP BY said.means
                 ORDER BY COUNT(*) DESC, said.means",
                What::Imports.number()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// The files of `language` that say they are of this package.
    pub fn files_of_the_package(&self, language: &str, package: &str) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path
                 FROM said
                 JOIN files ON files.id = said.file
                 WHERE said.what = {} AND said.means = ? AND files.language IN {THE_FAMILY}
                 ORDER BY files.path",
                What::Package.number()
            ),
        )?;
        statement.bind_text(1, package)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// The files that go by this name, whatever directory they are in.
    pub fn files_called(&self, name: &str) -> Result<Vec<String>> {
        let ending = format!("/{name}");
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT path FROM files WHERE path = ? OR substr(path, ?) = ? ORDER BY path",
        )?;
        statement.bind_text(1, name)?;
        statement.bind_int64(2, -(ending.chars().count() as i64))?;
        statement.bind_text(3, &ending)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Whether a file right in this directory declares this name, and not as a member of
    /// some type.
    pub fn is_declared_in_directory(&self, directory: &str, name: &str) -> Result<bool> {
        let (from, to) = paths_below(directory);
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT 1
             FROM symbols
             JOIN files ON files.id = symbols.file
             WHERE symbols.name = ? AND symbols.owner IS NULL
               AND files.path >= ? AND files.path < ?
               AND instr(substr(files.path, ?), '/') = 0
             LIMIT 1",
        )?;
        statement.bind_text(1, name)?;
        statement.bind_text(2, &from)?;
        statement.bind_text(3, &to)?;
        statement.bind_int64(4, from.chars().count() as i64 + 1)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    /// What the files right in one directory declare.
    pub fn declared_in_directory(&self, directory: &str) -> Result<Vec<Definition>> {
        let (from, to) = paths_below(directory);
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "{EVERY_DEFINITION}
                 WHERE files.path >= ? AND files.path < ?
                   AND instr(substr(files.path, ?), '/') = 0 AND symbols.standing = ?
                 ORDER BY symbols.name, files.path, symbols.place"
            ),
        )?;
        statement.bind_text(1, &from)?;
        statement.bind_text(2, &to)?;
        statement.bind_int64(3, from.chars().count() as i64 + 1)?;
        statement.bind_int64(4, DEFINES)?;
        statement.map(read_definition)
    }

    /// The files of Go that declare a type which is an interface.
    pub(crate) fn files_declaring_go_interfaces(&self) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT DISTINCT files.path
             FROM symbols
             JOIN files ON files.id = symbols.file
             WHERE symbols.gives = (SELECT id FROM type_names WHERE name = ?)
               AND symbols.kind = (SELECT id FROM kinds WHERE name = 'type_spec')
             ORDER BY files.path",
        )?;
        statement.bind_text(1, GO_INTERFACE)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Every file of `language` and of those that share its names.
    pub(crate) fn files_of_the_family(&self, language: &str) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!("SELECT path FROM files WHERE language IN {THE_FAMILY}"),
        )?;
        bind_family(&statement, 1, language)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Every `#include` of the project, with the file it is written in.
    pub(crate) fn every_include(&self) -> Result<Vec<(String, Said)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT said.what, said.name, said.means, files.path
             FROM said
             JOIN files ON files.id = said.file
             WHERE said.what IN (?, ?)
             ORDER BY said.file, said.place",
        )?;
        statement.bind_int64(1, What::IncludesFromHere.number())?;
        statement.bind_int64(2, What::Includes.number())?;
        let read = statement.map(|row| {
            let path = row.column_text(3)?.to_string();
            Ok(read_said(row)?.map(|said| (path, said)))
        })?;
        Ok(read.into_iter().flatten().collect())
    }

    /// The addresses that the programs of the project answer, with the files that say so.
    pub fn every_route(&self) -> Result<Vec<(String, Route)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT files.path, routes.method, routes.path, routes.handler, routes.row
             FROM routes
             JOIN files ON files.id = routes.file
             ORDER BY files.path, routes.place",
        )?;
        statement.map(|row| {
            let route = Route {
                method: row.column_text(1)?.to_string(),
                path: row.column_text(2)?.to_string(),
                handler: row.column_text(3)?.to_string(),
                row: row.column_int64(4)? as u32,
            };
            Ok((row.column_text(0)?.to_string(), route))
        })
    }

    /// The files that are the module `path` of a crate.
    pub(crate) fn files_placed_at(&self, unit: &str, path: &str) -> Result<Vec<String>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT files.path
             FROM placement
             JOIN files ON files.id = placement.file
             WHERE placement.unit = ? AND placement.path = ?",
        )?;
        statement.bind_text(1, unit)?;
        statement.bind_text(2, path)?;
        statement.map(|row| Ok(row.column_text(0)?.to_string()))
    }

    /// Every declaration of a name, bodies and announcements alike, at most
    /// `most` of them.
    pub fn declared_or_announced(
        &self,
        language: &str,
        name: &str,
        most: usize,
    ) -> Result<Vec<Definition>> {
        self.declared_as(language, name, DEFINES..=LAST_ANNOUNCED, most)
    }

    /// Whether some file of the project sits in this crate.
    pub(crate) fn holds_the_unit(&self, unit: &str) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT 1 FROM placement WHERE unit = ? LIMIT 1",
        )?;
        statement.bind_text(1, unit)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    /// Whether some Rust file says `mod name`, which is what makes a file of
    /// that name a part of the project.
    pub(crate) fn declares_a_module(&self, name: &str) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT 1
             FROM symbols
             JOIN kinds ON kinds.id = symbols.kind
             WHERE symbols.name = ? AND kinds.name = 'mod_item'
             LIMIT 1",
        )?;
        statement.bind_text(1, name)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    /// Whether a file of `language` may meet this name as a member of a type.
    pub fn is_a_member_name(&self, language: &str, name: &str) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT 1
                 FROM members
                 JOIN files ON files.id = members.file
                 WHERE members.name = ? AND {}
                 LIMIT 1",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    /// Every place this name is written, across the files of `language` and of
    /// those that share its names, with the file it is written in.
    pub fn occurrences_named(
        &self,
        language: &str,
        name: &str,
    ) -> Result<Vec<(String, Occurrence)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path, occurrences.name, occurrences.row, occurrences.column,
                        resolved.path, occurrences.resolves_to IS NULL
                 FROM occurrences
                 JOIN files ON files.id = occurrences.file
                 LEFT JOIN files AS resolved ON resolved.id = occurrences.resolves_to
                 WHERE occurrences.name = ? AND {}
                 ORDER BY files.path, occurrences.place",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Occurrence {
                    name: row.column_text(1)?.to_string(),
                    row: row.column_int64(2)? as u32,
                    column: row.column_int64(3)? as u32,
                    resolves_to: if row.column_int64(5)? == 1 {
                        None
                    } else {
                        Some(row.column_text(4)?.to_string())
                    },
                },
            ))
        })
    }

    /// The files of `language` a name is written in, with the place each
    /// occurrence of it is kept at.
    pub(crate) fn places_named(&self, language: &str, name: &str) -> Result<Vec<(String, i64)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path, occurrences.place
                 FROM occurrences
                 JOIN files ON files.id = occurrences.file
                 WHERE occurrences.name = ? AND {}",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| Ok((row.column_text(0)?.to_string(), row.column_int64(1)?)))
    }

    /// Every file that brings this name in, and where the line that does it is
    /// written.
    pub fn imports_named(&self, language: &str, name: &str) -> Result<Vec<(String, Import)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path, imports.name, imports.means, imports.row, imports.column,
                        imports.binds
                 FROM imports
                 JOIN files ON files.id = imports.file
                 WHERE imports.name = ? AND {}
                 ORDER BY files.path, imports.place",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Import {
                    name: row.column_text(1)?.to_string(),
                    means: row.column_text(2)?.to_string(),
                    row: row.column_int64(3)? as u32,
                    column: row.column_int64(4)? as u32,
                    binds: row.column_int64(5)? == 1,
                },
            ))
        })
    }

    /// Every place this name is bound locally, with the file and the rows it is
    /// bound across.
    pub fn locals_named(&self, language: &str, name: &str) -> Result<Vec<(String, Local)>> {
        let mut statement = Statement::prepare(
            &self.connection,
            format!(
                "SELECT files.path, locals.name, locals.from_row, locals.to_row
                 FROM locals
                 JOIN files ON files.id = locals.file
                 WHERE locals.name = ? AND {}
                 ORDER BY files.path, locals.place",
                written_in_the_family()
            ),
        )?;
        statement.bind_text(1, name)?;
        bind_family(&statement, 2, language)?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Local {
                    name: row.column_text(1)?.to_string(),
                    from_row: row.column_int64(2)? as u32,
                    to_row: row.column_int64(3)? as u32,
                },
            ))
        })
    }

    /// Gives back the room that deleted rows left behind, so the size on disk is
    /// the size of what is held rather than of what has ever been held.
    pub fn compact(&self) -> Result<()> {
        run(&self.connection, "VACUUM").context("compacting")?;
        // The compacted store is written to the log first, and the file keeps
        // its old size until the log is folded into it.
        run(&self.connection, "PRAGMA wal_checkpoint(TRUNCATE)").context("compacting")
    }

    /// Empties the write-ahead log beside the store. It keeps the size of the
    /// largest pass until something is written again, which for a project that is
    /// only read may be never.
    pub fn fold_the_log(&self) -> Result<()> {
        run(&self.connection, "PRAGMA wal_checkpoint(TRUNCATE)").context("folding the log")
    }

    /// How much room the store takes.
    pub fn on_disk(path: &Path) -> Option<u64> {
        std::fs::metadata(path).ok().map(|about| about.len())
    }

    /// Runs `work` with the store's tables locked, committing what it did or
    /// undoing all of it. A half-written store is worse than an unwritten one,
    /// because the next pass would believe it.
    pub(crate) fn in_one_transaction<R>(&self, work: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        run(&self.connection, "BEGIN IMMEDIATE").context("beginning to write")?;
        self.finishing(work)
    }

    /// Runs `questions` against the store as one pass left it, however many of
    /// them there are and whatever a writer commits meanwhile.
    pub fn in_one_reading<R>(&self, questions: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        run(&self.connection, "BEGIN DEFERRED").context("beginning to read")?;
        self.finishing(questions)
    }

    fn finishing<R>(&self, work: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        match work(self) {
            Ok(done) => {
                run(&self.connection, "COMMIT").context("finishing with the store")?;
                Ok(done)
            }
            Err(trouble) => {
                // Reported rather than swallowed: a rollback that itself fails
                // leaves the store locked, and whoever comes next has to know
                // why.
                if let Err(and_then) = run(&self.connection, "ROLLBACK") {
                    log::error!("could not undo failed work on the symbol store: {and_then}");
                }
                Err(trouble)
            }
        }
    }
}

/// Runs one statement that returns nothing.
/// The first path below a directory, and the first after all of them: `0` is what comes
/// after `/`.
fn paths_below(directory: &str) -> (String, String) {
    match directory.is_empty() {
        true => (String::new(), char::MAX.to_string()),
        false => (format!("{directory}/"), format!("{directory}0")),
    }
}

fn run(connection: &Connection, statement: &str) -> Result<()> {
    let mut prepared = connection.exec(statement)?;
    prepared()
}

fn read_definition(row: &mut Statement) -> Result<Definition> {
    Ok(Definition {
        path: row.column_text(0)?.to_string(),
        name: row.column_text(1)?.to_string(),
        kind: row.column_text(2)?.to_string(),
        line: row.column_int64(3)? as u32,
        language: row.column_text(4)?.to_string(),
        standing: standing_of(row.column_int64(5)?),
        owner: read_type_name(row, 6)?,
        signature: Signature {
            gives: read_type_name(row, 7)?,
            of_a_go_method: read_type_name(row, 8)?,
            takes: what_it_takes_of(row.column_int64(9)?),
        },
    })
}

/// Reads a definition of [`EVERY_DEFINITION_TO_SEARCH`] with the number of the
/// file it is in.
fn read_numbered(row: &mut Statement) -> Result<(i64, Definition)> {
    Ok((row.column_int64(10)?, read_definition(row)?))
}

/// Reads `what`, `name` and `means`, the first three columns.
fn read_said(row: &mut Statement) -> Result<Option<Said>> {
    let Some(what) = What::numbered(row.column_int64(0)?) else {
        return Ok(None);
    };
    Ok(Some(Said {
        what,
        name: row.column_text(1)?.to_string(),
        means: row.column_text(2)?.to_string(),
    }))
}

/// sqlite hands a null text column back as an empty string, and no type has an
/// empty name.
fn read_type_name(row: &mut Statement, column: i32) -> Result<Option<String>> {
    let name = row.column_text(column)?;
    Ok((!name.is_empty()).then(|| name.to_string()))
}

/// Every table that holds rows of a file, by the file's number.
const TABLES_KEPT_PER_FILE: [&str; 10] = [
    "symbols",
    "occurrences",
    "locals",
    "gated",
    "placement",
    "members",
    "imports",
    "bases",
    "said",
    "routes",
];

/// The prepared statements one write needs, so nothing is looked up twice.
pub(crate) struct Writing<'a> {
    files: Dictionary<'a>,
    kinds: Dictionary<'a>,
    languages: Dictionary<'a>,
    type_names: Dictionary<'a>,
    clear: Statement<'a>,
    write: Statement<'a>,
    unresolve: Statement<'a>,
    clear_everything: Vec<Statement<'a>>,
}

impl<'a> Writing<'a> {
    pub(crate) fn on(connection: &'a Connection) -> Result<Self> {
        Ok(Self {
            files: Dictionary::on(connection, "files", "path")?,
            kinds: Dictionary::on(connection, "kinds", "name")?,
            languages: Dictionary::on(connection, "languages", "name")?,
            type_names: Dictionary::on(connection, "type_names", "name")?,
            clear: Statement::prepare(connection, "DELETE FROM symbols WHERE file = ?")?,
            write: Statement::prepare(
                connection,
                "INSERT INTO symbols
                     (file, place, name, kind, language, line, standing, owner, gives,
                      of_a_go_method, takes)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?,
            // Only what a file declares can have been resolved to it, so its
            // own names are all there is to look under.
            unresolve: Statement::prepare(
                connection,
                "UPDATE occurrences SET resolves_to = NULL
                 WHERE name IN (SELECT name FROM symbols WHERE file = ?1) AND resolves_to = ?1",
            )?,
            clear_everything: TABLES_KEPT_PER_FILE
                .iter()
                .map(|table| {
                    Statement::prepare(connection, format!("DELETE FROM {table} WHERE file = ?"))
                })
                .collect::<Result<_>>()?,
        })
    }

    /// Replaces one file's symbols with these.
    pub(crate) fn replace(&mut self, path: &str, found: &[Definition]) -> Result<()> {
        let file = self.files.of(path)?;
        self.clear.reset();
        self.clear.bind_int64(1, file)?;
        self.clear.exec()?;
        for (place, one) in found.iter().enumerate() {
            let kind = self.kinds.of(&one.kind)?;
            let language = self.languages.of(&one.language)?;
            self.write.reset();
            self.write.bind_int64(1, file)?;
            self.write.bind_int64(2, place as i64)?;
            self.write.bind_text(3, &one.name)?;
            self.write.bind_int64(4, kind)?;
            self.write.bind_int64(5, language)?;
            self.write.bind_int64(6, one.line as i64)?;
            self.write.bind_int64(7, number_of(one.standing))?;
            for (column, written) in [
                (8, &one.owner),
                (9, &one.signature.gives),
                (10, &one.signature.of_a_go_method),
            ] {
                match written {
                    Some(name) => {
                        let number = self.type_names.of(name)?;
                        self.write.bind_int64(column, number)?;
                    }
                    None => self.write.bind_null(column)?,
                }
            }
            match one.signature.takes {
                Some(takes) => self.write.bind_int64(11, number_of_what_it_takes(takes))?,
                None => self.write.bind_null(11)?,
            }
            self.write.exec()?;
        }
        Ok(())
    }

    /// Drops a file and everything held about it, and says whether it was there
    /// at all.
    ///
    /// Nothing may be left under the file's number: the number is handed out
    /// again, and the next file to get it would inherit what was left.
    pub(crate) fn forget(&mut self, path: &str) -> Result<bool> {
        let Some(file) = self.files.known(path)? else {
            return Ok(false);
        };
        for clearing in std::iter::once(&mut self.unresolve).chain(&mut self.clear_everything) {
            clearing.reset();
            clearing.bind_int64(1, file)?;
            clearing.exec()?;
        }
        self.files.forget(file)?;
        Ok(true)
    }
}

/// Writes what one file's names resolve to, in one place so the five tables are
/// always replaced together: a file whose occurrences were replaced but whose
/// locals were not is a file the index would answer about wrongly.
pub(crate) struct FactWriting<'a> {
    files: Dictionary<'a>,
    languages: Dictionary<'a>,
    type_names: Dictionary<'a>,
    write_language: Statement<'a>,
    clear_occurrences: Statement<'a>,
    clear_locals: Statement<'a>,
    clear_gated: Statement<'a>,
    clear_placement: Statement<'a>,
    clear_imports: Statement<'a>,
    write_occurrence: Statement<'a>,
    write_local: Statement<'a>,
    write_gated: Statement<'a>,
    write_placement: Statement<'a>,
    write_import: Statement<'a>,
    clear_members: Statement<'a>,
    write_member: Statement<'a>,
    clear_bases: Statement<'a>,
    write_base: Statement<'a>,
    clear_said: Statement<'a>,
    write_said: Statement<'a>,
    clear_routes: Statement<'a>,
    write_route: Statement<'a>,
}

impl<'a> FactWriting<'a> {
    pub(crate) fn on(connection: &'a Connection) -> Result<Self> {
        Ok(Self {
            files: Dictionary::on(connection, "files", "path")?,
            languages: Dictionary::on(connection, "languages", "name")?,
            type_names: Dictionary::on(connection, "type_names", "name")?,
            write_language: Statement::prepare(
                connection,
                "UPDATE files SET language = ? WHERE id = ?",
            )?,
            clear_occurrences: Statement::prepare(
                connection,
                "DELETE FROM occurrences WHERE file = ?",
            )?,
            clear_locals: Statement::prepare(connection, "DELETE FROM locals WHERE file = ?")?,
            clear_gated: Statement::prepare(connection, "DELETE FROM gated WHERE file = ?")?,
            clear_placement: Statement::prepare(
                connection,
                "DELETE FROM placement WHERE file = ?",
            )?,
            clear_imports: Statement::prepare(connection, "DELETE FROM imports WHERE file = ?")?,
            write_occurrence: Statement::prepare(
                connection,
                "INSERT INTO occurrences (file, place, name, row, column, resolves_to)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )?,
            write_local: Statement::prepare(
                connection,
                "INSERT INTO locals (file, place, name, from_row, to_row) VALUES (?, ?, ?, ?, ?)",
            )?,
            write_gated: Statement::prepare(
                connection,
                "INSERT INTO gated (file, place, from_row, to_row) VALUES (?, ?, ?, ?)",
            )?,
            write_placement: Statement::prepare(
                connection,
                "INSERT INTO placement (file, unit, path) VALUES (?, ?, ?)",
            )?,
            write_import: Statement::prepare(
                connection,
                "INSERT INTO imports (file, place, name, means, row, column, binds)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )?,
            clear_members: Statement::prepare(connection, "DELETE FROM members WHERE file = ?")?,
            write_member: Statement::prepare(
                connection,
                "INSERT INTO members (file, place, name) VALUES (?, ?, ?)",
            )?,
            clear_bases: Statement::prepare(connection, "DELETE FROM bases WHERE file = ?")?,
            write_base: Statement::prepare(
                connection,
                "INSERT INTO bases (file, place, type, base, written, line, last_line)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )?,
            clear_said: Statement::prepare(connection, "DELETE FROM said WHERE file = ?")?,
            write_said: Statement::prepare(
                connection,
                "INSERT INTO said (file, place, what, name, means) VALUES (?, ?, ?, ?, ?)",
            )?,
            clear_routes: Statement::prepare(connection, "DELETE FROM routes WHERE file = ?")?,
            write_route: Statement::prepare(
                connection,
                "INSERT INTO routes (file, place, method, path, handler, row)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )?,
        })
    }

    fn replace_members(&mut self, path: &str, names: &[String]) -> Result<()> {
        let file = self.files.of(path)?;
        self.clear_members.reset();
        self.clear_members.bind_int64(1, file)?;
        self.clear_members.exec()?;
        for (place, name) in names.iter().enumerate() {
            self.write_member.reset();
            self.write_member.bind_int64(1, file)?;
            self.write_member.bind_int64(2, place as i64)?;
            self.write_member.bind_text(3, name)?;
            self.write_member.exec()?;
        }
        Ok(())
    }

    pub(crate) fn replace_placement(
        &mut self,
        path: &str,
        placement: Option<&Placement>,
    ) -> Result<()> {
        let file = self.files.of(path)?;
        self.clear_placement.reset();
        self.clear_placement.bind_int64(1, file)?;
        self.clear_placement.exec()?;
        if let Some(placement) = placement {
            self.write_placement.reset();
            self.write_placement.bind_int64(1, file)?;
            self.write_placement.bind_text(2, &placement.unit)?;
            self.write_placement.bind_text(3, &placement.path)?;
            self.write_placement.exec()?;
        }
        Ok(())
    }

    pub(crate) fn replace(&mut self, path: &str, facts: &FileFacts) -> Result<()> {
        let file = self.files.of(path)?;
        if let Some(language) = &facts.language {
            let language = self.languages.of(language)?;
            self.write_language.reset();
            self.write_language.bind_int64(1, language)?;
            self.write_language.bind_int64(2, file)?;
            self.write_language.exec()?;
        }
        self.replace_members(path, &facts.members)?;
        self.replace_placement(path, facts.placement.as_ref())?;
        for clearing in [
            &mut self.clear_occurrences,
            &mut self.clear_locals,
            &mut self.clear_gated,
            &mut self.clear_imports,
            &mut self.clear_bases,
            &mut self.clear_said,
            &mut self.clear_routes,
        ] {
            clearing.reset();
            clearing.bind_int64(1, file)?;
            clearing.exec()?;
        }

        for (place, one) in facts.occurrences.iter().enumerate() {
            // A file named as the target has to be in `files` before it can be
            // pointed at, and it may be a file nothing has read yet.
            let resolved = match &one.resolves_to {
                Some(target) => Some(self.files.of(target)?),
                None => None,
            };
            self.write_occurrence.reset();
            self.write_occurrence.bind_int64(1, file)?;
            self.write_occurrence.bind_int64(2, place as i64)?;
            self.write_occurrence.bind_text(3, &one.name)?;
            self.write_occurrence.bind_int64(4, one.row as i64)?;
            self.write_occurrence.bind_int64(5, one.column as i64)?;
            match resolved {
                Some(target) => self.write_occurrence.bind_int64(6, target)?,
                None => self.write_occurrence.bind_null(6)?,
            };
            self.write_occurrence.exec()?;
        }

        for (place, one) in facts.locals.iter().enumerate() {
            self.write_local.reset();
            self.write_local.bind_int64(1, file)?;
            self.write_local.bind_int64(2, place as i64)?;
            self.write_local.bind_text(3, &one.name)?;
            self.write_local.bind_int64(4, one.from_row as i64)?;
            self.write_local.bind_int64(5, one.to_row as i64)?;
            self.write_local.exec()?;
        }

        for (place, (from_row, to_row)) in facts.gated.iter().enumerate() {
            self.write_gated.reset();
            self.write_gated.bind_int64(1, file)?;
            self.write_gated.bind_int64(2, place as i64)?;
            self.write_gated.bind_int64(3, *from_row as i64)?;
            self.write_gated.bind_int64(4, *to_row as i64)?;
            self.write_gated.exec()?;
        }

        for (place, one) in facts.imports.iter().enumerate() {
            self.write_import.reset();
            self.write_import.bind_int64(1, file)?;
            self.write_import.bind_int64(2, place as i64)?;
            self.write_import.bind_text(3, &one.name)?;
            self.write_import.bind_text(4, &one.means)?;
            self.write_import.bind_int64(5, one.row as i64)?;
            self.write_import.bind_int64(6, one.column as i64)?;
            self.write_import.bind_int64(7, i64::from(one.binds))?;
            self.write_import.exec()?;
        }

        for (place, one) in facts.bases.iter().enumerate() {
            let built = self.type_names.of(&one.of)?;
            let base = self.type_names.of(last_of(&one.written))?;
            let written = self.type_names.of(&one.written)?;
            self.write_base.reset();
            self.write_base.bind_int64(1, file)?;
            self.write_base.bind_int64(2, place as i64)?;
            self.write_base.bind_int64(3, built)?;
            self.write_base.bind_int64(4, base)?;
            self.write_base.bind_int64(5, written)?;
            self.write_base.bind_int64(6, i64::from(one.line))?;
            self.write_base.bind_int64(7, i64::from(one.last_line))?;
            self.write_base.exec()?;
        }

        for (place, one) in facts.said.iter().enumerate() {
            self.write_said.reset();
            self.write_said.bind_int64(1, file)?;
            self.write_said.bind_int64(2, place as i64)?;
            self.write_said.bind_int64(3, one.what.number())?;
            self.write_said.bind_text(4, &one.name)?;
            self.write_said.bind_text(5, &one.means)?;
            self.write_said.exec()?;
        }

        for (place, one) in facts.routes.iter().enumerate() {
            self.write_route.reset();
            self.write_route.bind_int64(1, file)?;
            self.write_route.bind_int64(2, place as i64)?;
            self.write_route.bind_text(3, &one.method)?;
            self.write_route.bind_text(4, &one.path)?;
            self.write_route.bind_text(5, &one.handler)?;
            self.write_route.bind_int64(6, i64::from(one.row))?;
            self.write_route.exec()?;
        }
        Ok(())
    }
}

/// Writes which file each occurrence was resolved to.
pub(crate) struct TargetWriting<'a> {
    files: Dictionary<'a>,
    write: Statement<'a>,
}

impl<'a> TargetWriting<'a> {
    pub(crate) fn on(connection: &'a Connection) -> Result<Self> {
        Ok(Self {
            files: Dictionary::on(connection, "files", "path")?,
            write: Statement::prepare(
                connection,
                "UPDATE occurrences SET resolves_to = ? WHERE file = ? AND place = ?",
            )?,
        })
    }

    pub(crate) fn set(&mut self, path: &str, place: i64, target: Option<&str>) -> Result<()> {
        let file = self.files.of(path)?;
        let target = match target {
            Some(target) => Some(self.files.of(target)?),
            None => None,
        };
        self.write.reset();
        match target {
            Some(target) => self.write.bind_int64(1, target)?,
            None => self.write.bind_null(1)?,
        }
        self.write.bind_int64(2, file)?;
        self.write.bind_int64(3, place)?;
        self.write.exec()
    }
}

/// One of the tables that hold a name once and hand out a number for it.
struct Dictionary<'a> {
    find: Statement<'a>,
    add: Statement<'a>,
    remove: Statement<'a>,
    numbered: HashMap<String, i64>,
}

impl<'a> Dictionary<'a> {
    fn on(connection: &'a Connection, table: &str, column: &str) -> Result<Self> {
        Ok(Self {
            find: Statement::prepare(
                connection,
                format!("SELECT id FROM {table} WHERE {column} = ?"),
            )?,
            add: Statement::prepare(
                connection,
                format!("INSERT INTO {table} ({column}) VALUES (?)"),
            )?,
            remove: Statement::prepare(connection, format!("DELETE FROM {table} WHERE id = ?"))?,
            numbered: HashMap::new(),
        })
    }

    /// The number this name already has, or `None` where it has none.
    fn known(&mut self, name: &str) -> Result<Option<i64>> {
        if let Some(number) = self.numbered.get(name) {
            return Ok(Some(*number));
        }
        self.find.reset();
        self.find.bind_text(1, name)?;
        let found = self.find.maybe(|row| row.column_int64(0))?;
        if let Some(number) = found {
            self.numbered.insert(name.to_string(), number);
        }
        Ok(found)
    }

    /// The number for this name, giving it one if it has none.
    fn of(&mut self, name: &str) -> Result<i64> {
        if let Some(number) = self.known(name)? {
            return Ok(number);
        }
        self.add.reset();
        self.add.bind_text(1, name)?;
        self.add.exec()?;
        self.find.reset();
        self.find.bind_text(1, name)?;
        let number = self
            .find
            .maybe(|row| row.column_int64(0))?
            .context("a name just written to a dictionary is not in it")?;
        self.numbered.insert(name.to_string(), number);
        Ok(number)
    }

    fn forget(&mut self, number: i64) -> Result<()> {
        self.remove.reset();
        self.remove.bind_int64(1, number)?;
        self.remove.exec()?;
        self.numbered.retain(|_, held| *held != number);
        Ok(())
    }
}

/// Reads the project and fills the store with its symbols, in the place of
/// whatever it held.
///
/// `cores` is how many threads the pass may use, and the whole pass is one
/// transaction: an index built halfway is worse than one not built at all.
pub fn build(root: &Path, cores: usize, into: &Symbols) -> Result<Built> {
    build_from(root, cores, into, &walk::files_under(root))
}

/// The same from the files somebody else has listed.
pub(crate) fn build_from(
    root: &Path,
    cores: usize,
    into: &Symbols,
    files: &[PathBuf],
) -> Result<Built> {
    let started = Instant::now();
    anyhow::ensure!(
        !Shipped::languages().is_empty(),
        "no built-in language has an outline query to run"
    );
    let pool = refresh::background_pool(cores)?;

    let mut built = Built {
        cores,
        ..Built::default()
    };
    // What every Rust file declares, kept for the pass that follows: which
    // module a declaration is in is not knowable while the files are still
    // being read one at a time, and reading them again to find out would
    // double the most expensive part of the build.
    let mut declared: Vec<(String, Vec<Definition>)> = Vec::new();
    let mut in_modules: HashMap<String, InOneFile> = HashMap::new();
    let nothing_held = HashMap::new();
    into.in_one_transaction(|store| {
        store.clear()?;
        {
            let mut writing = Writing::on(&store.connection)?;
            let mut facts = FactWriting::on(&store.connection)?;
            let mut stock = StockWriting::on(store)?;
            for (number, round) in files.chunks(A_ROUND).enumerate() {
                if let Some(tell) = &into.tell_how_far {
                    tell((number * A_ROUND) as f32 / files.len() as f32);
                }
                let reading_started = Instant::now();
                let looked: Vec<Looked> = pool.install(|| {
                    round
                        .par_iter()
                        .filter_map(|path| inventory::look_at(root, path, &nothing_held))
                        .collect()
                });
                built.reading += reading_started.elapsed();

                let writing_started = Instant::now();
                for Looked { path, found, .. } in looked {
                    match found {
                        Found::Reads(one, held) => {
                            built.files += 1;
                            built.symbols += one.found.len();
                            built.bytes += one.bytes;
                            writing.replace(&path, &one.found)?;
                            facts.replace(&path, &one.facts)?;
                            stock.remember(&path, &held)?;
                            if one.is_rust() {
                                in_modules.extend(one.in_modules.map(|read| (path.clone(), read)));
                                declared.push((path, one.found));
                            }
                        }
                        Found::OfNoLanguage(held) => stock.remember(&path, &held)?,
                        Found::AsHeld | Found::SaysTheSame(_) | Found::CannotBeRead => {}
                    }
                }
                built.writing += writing_started.elapsed();
            }
        }

        // Inside the same transaction, so that whoever reads the store while
        // this runs never meets files whose occurrences point nowhere yet.
        if !declared.is_empty() {
            let rust = languages::readable_named(targets::ARRANGED_BY_MODULES)?;
            targets::resolve_the_whole_project(
                &mut modules::Files {
                    root,
                    rust,
                    all_files: &modules::rust_files_among(root, files, rust),
                    already_read: std::mem::take(&mut in_modules),
                },
                store,
                &declared,
            )?;
        }

        let writing_started = Instant::now();
        store.index_by_name()?;
        inventory::sign(store)?;
        built.writing += writing_started.elapsed();
        Ok(())
    })?;

    built.took = started.elapsed();
    built.the_most_memory = measure::the_most_memory_so_far();
    Ok(built)
}

/// One file, read.
pub(crate) struct Read {
    pub(crate) path: String,
    bytes: u64,
    pub(crate) found: Vec<Definition>,
    /// Without where the file sits and what its names resolve to: neither is
    /// known from one file.
    pub(crate) facts: FileFacts,
    /// What a module tree takes from the file, where it is one of Rust.
    in_modules: Option<InOneFile>,
}

impl Read {
    pub(crate) fn is_rust(&self) -> bool {
        self.facts.language.as_deref() == Some(targets::ARRANGED_BY_MODULES)
    }
}

/// Finds what the contents of one file say. `None` for a file that cannot be
/// parsed at all: one file fewer, not a reason to abandon the pass.
pub(crate) fn read(named: &str, contents: &[u8], language: &Readable) -> Option<Read> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language.grammar).ok()?;
    // One tree for every question asked of the file, parsing being the most of
    // what a file costs.
    let tree = languages::parsed(&mut parser, &language.name, contents);
    let found = tree
        .as_ref()
        .map(|tree| definitions::in_tree(named, contents, language, tree))
        .unwrap_or_default();
    let resolution = tree
        .as_ref()
        .and_then(|tree| {
            crate::references::resolution_in_parsed(named, &language.name, contents, tree)
                .ok()
                .flatten()
        })
        .unwrap_or_default();
    let in_modules = tree
        .filter(|_| language.name == targets::ARRANGED_BY_MODULES)
        .map(|tree| InOneFile::read(tree.root_node(), contents));
    Some(Read {
        path: named.to_string(),
        bytes: contents.len() as u64,
        found,
        in_modules,
        facts: FileFacts {
            language: Some(language.name.clone()),
            occurrences: resolution
                .occurrences
                .into_iter()
                .map(|found| Occurrence {
                    name: found.name,
                    row: found.row,
                    column: found.column,
                    resolves_to: None,
                })
                .collect(),
            locals: resolution.locals,
            gated: resolution.gated,
            placement: None,
            imports: resolution.imports,
            members: resolution.members,
            bases: resolution.bases,
            said: resolution.said,
            routes: match crate::tests_of::is_a_test_file(&language.name, named) {
                true => Vec::new(),
                false => resolution.routes,
            },
        },
    })
}

/// Every symbol of the project, held in memory to be searched.
///
/// The store answers what the project holds; this answers it quickly. Names are
/// kept as they were written, paths and kinds once each, and every name carries
/// the set of letters it contains so a query that cannot possibly match is
/// rejected without looking at the name at all.
#[derive(Default)]
pub struct Catalogue {
    /// By the number the store gives each, which is the order it hands them
    /// out in, so that a file put in later is where a catalogue read from
    /// nothing would have it.
    files: BTreeMap<i64, CataloguedFile>,
    kinds: Interned,
    languages: Interned,
    owners: Interned,
    count: usize,
}

struct CataloguedFile {
    path: Box<str>,
    entries: Vec<Entry>,
}

struct Entry {
    name: Box<str>,
    letters: CharBag,
    kind: u32,
    language: u32,
    line: u32,
    standing: Standing,
    owner: Option<u32>,
}

/// What a pass over some files changes in a [`Catalogue`].
#[derive(Debug, Default)]
pub struct CatalogueChanges {
    left: HashSet<String>,
    arrived: Vec<(i64, Definition)>,
}

impl CatalogueChanges {
    /// Reads what the store holds of these files now, which for a file that is
    /// gone is nothing.
    pub fn read_from<'a>(
        store: &Symbols,
        files: impl IntoIterator<Item = &'a String>,
    ) -> Result<Self> {
        let mut statement = Statement::prepare(
            &store.connection,
            format!(
                "{EVERY_DEFINITION_TO_SEARCH}
                 WHERE symbols.file = (SELECT id FROM files WHERE path = ?)
                 ORDER BY symbols.place"
            ),
        )?;
        let mut changes = Self::default();
        for path in files {
            statement.reset();
            statement.bind_text(1, path)?;
            changes.arrived.extend(statement.map(read_numbered)?);
            changes.left.insert(path.clone());
        }
        Ok(changes)
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }
}

impl Catalogue {
    /// Takes a catalogue over symbols already in hand.
    pub fn of(symbols: impl IntoIterator<Item = Definition>) -> Self {
        let mut catalogue = Self::default();
        let mut numbered: HashMap<String, i64> = HashMap::new();
        for one in symbols {
            let next = numbered.len() as i64;
            let file = *numbered.entry(one.path.clone()).or_insert(next);
            catalogue.add(file, one);
        }
        catalogue
    }

    /// Takes a catalogue over everything a store holds.
    pub fn read_from(store: &Symbols) -> Result<Self> {
        let mut statement = Statement::prepare(
            &store.connection,
            format!("{EVERY_DEFINITION_TO_SEARCH} ORDER BY symbols.file, symbols.place"),
        )?;
        let mut catalogue = Self::default();
        statement.map(|row| {
            let (file, one) = read_numbered(row)?;
            catalogue.add(file, one);
            Ok(())
        })?;
        Ok(catalogue)
    }

    /// Puts in what some files declare now, in the place of what they did.
    pub fn bring_in_line(&mut self, changes: CatalogueChanges) {
        let count = &mut self.count;
        self.files.retain(|_, file| {
            let stays = !changes.left.contains(&*file.path);
            if !stays {
                *count -= file.entries.len();
            }
            stays
        });
        for (file, one) in changes.arrived {
            self.add(file, one);
        }
    }

    fn add(&mut self, file: i64, one: Definition) {
        let entry = Entry {
            letters: CharBag::from(one.name.as_str()),
            name: one.name.into_boxed_str(),
            kind: self.kinds.of(one.kind),
            language: self.languages.of(one.language),
            line: one.line,
            standing: one.standing,
            owner: one.owner.map(|owner| self.owners.of(owner)),
        };
        self.files
            .entry(file)
            .or_insert_with(|| CataloguedFile {
                path: one.path.into_boxed_str(),
                entries: Vec::new(),
            })
            .entries
            .push(entry);
        self.count += 1;
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Every symbol with the number of its file, in the order a store holds
    /// them.
    fn entries(&self) -> impl Iterator<Item = (i64, &Entry)> {
        self.files
            .iter()
            .flat_map(|(file, held)| held.entries.iter().map(move |entry| (*file, entry)))
    }

    /// The name of every symbol, in the order they are held. What a prepared
    /// list of searches is drawn from, so the searches are of names that really
    /// are in the project.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries().map(|(_, entry)| entry.name.as_ref())
    }

    /// The symbols whose name contains the query's letters in order, at most
    /// `most` of them.
    ///
    /// This is the half of a search that has to look at every symbol; ranking is
    /// left to whoever shows the results, so that they are ranked by the same
    /// matcher as everything else the editor offers. Where more match than are
    /// asked for, the shortest names win -- a search for `new` should not lose
    /// `new` itself to `renewSubscription` because the latter was recorded
    /// first.
    pub fn candidates(&self, query: &str, most: usize) -> Vec<Definition> {
        self.candidates_among(query, most, |_| true)
    }

    /// The same, for a name about to be written in a file of `language`: only
    /// what such a file can name, and only declarations -- an `impl` block is
    /// something to go to and not something to type.
    pub fn names_to_write(&self, language: &str, query: &str, most: usize) -> Vec<Definition> {
        let can_be_named: Vec<bool> = self
            .languages
            .held
            .iter()
            .map(|held| per_language::share_names(language, held))
            .collect();
        self.candidates_among(query, most, |entry| {
            entry.standing != Standing::Attaches
                && can_be_named
                    .get(entry.language as usize)
                    .copied()
                    .unwrap_or_default()
        })
    }

    fn candidates_among(
        &self,
        query: &str,
        most: usize,
        wanted_at_all: impl Fn(&Entry) -> bool,
    ) -> Vec<Definition> {
        if most == 0 {
            return Vec::new();
        }
        let wanted: Vec<char> = query.chars().map(folded).collect();
        if wanted.is_empty() {
            // Nothing to match on, so nothing to prefer: the first of them, in
            // the order the store holds them.
            return self
                .entries()
                .filter(|(_, entry)| wanted_at_all(entry))
                .take(most)
                .map(|(file, entry)| self.definition(file, entry))
                .collect();
        }
        let letters = CharBag::from(&wanted[..]);

        let mut matched: Vec<(i64, &Entry)> = self
            .entries()
            .filter(|(_, entry)| entry.letters.is_superset(letters))
            .filter(|(_, entry)| wanted_at_all(entry))
            .filter(|(_, entry)| holds_in_order(&entry.name, &wanted))
            .collect();
        util::truncate_to_bottom_n_sorted_by(
            &mut matched,
            most,
            &|(file, one), (other_file, other)| {
                one.name
                    .len()
                    .cmp(&other.name.len())
                    .then_with(|| one.name.cmp(&other.name))
                    .then_with(|| file.cmp(other_file))
                    .then_with(|| one.line.cmp(&other.line))
            },
        );
        matched
            .into_iter()
            .map(|(file, entry)| self.definition(file, entry))
            .collect()
    }

    /// Every symbol whose name is exactly `name`.
    ///
    /// Not the same question as [`Self::candidates`], which ranks by fuzzy
    /// score and cuts the list off: a caller that has to see *all* the
    /// declarations of one name -- to find that there is exactly one of them
    /// in some package, or that there are two and it must decline -- cannot
    /// take a truncated list and be right about it.
    ///
    /// One pass over the catalogue, with the same letter-bag rejection the
    /// fuzzy search uses, so a name nothing could match costs nothing to ask
    /// about.
    pub fn exactly_named(&self, name: &str) -> Vec<Definition> {
        if name.is_empty() {
            return Vec::new();
        }
        let wanted: Vec<char> = name.chars().map(folded).collect();
        let letters = CharBag::from(&wanted[..]);
        self.entries()
            .filter(|(_, entry)| entry.letters.is_superset(letters))
            .filter(|(_, entry)| entry.name.as_ref() == name)
            .map(|(file, entry)| self.definition(file, entry))
            .collect()
    }

    fn definition(&self, file: i64, entry: &Entry) -> Definition {
        let held = |from: &Interned, at: u32| {
            from.held
                .get(at as usize)
                .map(|held| held.to_string())
                .unwrap_or_default()
        };
        Definition {
            path: self
                .files
                .get(&file)
                .map(|held| held.path.to_string())
                .unwrap_or_default(),
            name: entry.name.to_string(),
            kind: held(&self.kinds, entry.kind),
            line: entry.line,
            language: held(&self.languages, entry.language),
            standing: entry.standing,
            owner: entry.owner.map(|owner| held(&self.owners, owner)),
            signature: Signature::default(),
        }
    }
}

/// Strings held once and referred to by number.
#[derive(Default)]
struct Interned {
    held: Vec<Arc<str>>,
    numbered: HashMap<Arc<str>, u32>,
}

impl Interned {
    fn of(&mut self, value: String) -> u32 {
        if let Some(at) = self.numbered.get(value.as_str()) {
            return *at;
        }
        let value: Arc<str> = value.into();
        let at = self.held.len() as u32;
        self.held.push(value.clone());
        self.numbered.insert(value, at);
        at
    }
}

/// Whether `name` contains every one of `wanted` in order, ignoring case.
fn holds_in_order(name: &str, wanted: &[char]) -> bool {
    let mut still_wanted = wanted.iter();
    let mut next = still_wanted.next();
    for letter in name.chars().map(folded) {
        match next {
            Some(looking_for) if *looking_for == letter => next = still_wanted.next(),
            Some(_) => {}
            None => return true,
        }
    }
    next.is_none()
}

/// One character, folded for comparison. The same fold the editor's own matcher
/// uses, so a query that finds a symbol here finds it there too.
fn folded(letter: char) -> char {
    letter.to_lowercase().next().unwrap_or(letter)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(name: &str, path: &str, kind: &str) -> Definition {
        Definition {
            path: path.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            line: 1,
            language: "go".to_string(),
            standing: Default::default(),
            owner: None,
            signature: Default::default(),
        }
    }

    /// The fuzzy search ranks and truncates, which is right for a search box
    /// and wrong for a caller that has to know whether a name is declared once
    /// or twice.
    #[test]
    fn every_declaration_of_one_name_comes_back_and_nothing_else_does() {
        let catalogue = Catalogue::of([
            declared("Symbol", "internal/models/instrument.go", "type_spec"),
            declared("Symbol", "internal/models/result.go", "field_identifier"),
            declared("Symbol", "client/pkg/models/model.go", "type_spec"),
            declared(
                "SymbolsReaderFunc",
                "internal/models/instrument.go",
                "type_spec",
            ),
            declared(
                "processSymbol",
                "internal/process/job.go",
                "method_declaration",
            ),
        ]);

        let mut found: Vec<(String, String)> = catalogue
            .exactly_named("Symbol")
            .into_iter()
            .map(|one| (one.path, one.kind))
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![
                (
                    "client/pkg/models/model.go".to_string(),
                    "type_spec".to_string()
                ),
                (
                    "internal/models/instrument.go".to_string(),
                    "type_spec".to_string()
                ),
                (
                    "internal/models/result.go".to_string(),
                    "field_identifier".to_string()
                ),
            ],
            "a name that merely contains the letters is not this name"
        );
    }

    #[test]
    fn a_name_nothing_declares_comes_back_empty() {
        let catalogue = Catalogue::of([declared("Symbol", "one.go", "type_spec")]);
        assert!(catalogue.exactly_named("Sym").is_empty());
        assert!(catalogue.exactly_named("").is_empty());
        assert!(catalogue.exactly_named("symbol").is_empty());
    }

    fn facts() -> FileFacts {
        FileFacts {
            language: Some("rust".to_string()),
            occurrences: vec![
                Occurrence {
                    name: "thing".to_string(),
                    row: 4,
                    column: 8,
                    resolves_to: Some("src/lib.rs".to_string()),
                },
                Occurrence {
                    name: "thing".to_string(),
                    row: 9,
                    column: 2,
                    resolves_to: None,
                },
            ],
            locals: vec![Local {
                name: "thing".to_string(),
                from_row: 20,
                to_row: 28,
            }],
            gated: vec![(40, 52)],
            placement: Some(Placement {
                unit: "semantic_index".to_string(),
                path: "symbols".to_string(),
            }),
            imports: vec![Import {
                name: "Definition".to_string(),
                means: "crate::definitions::Definition".to_string(),
                row: 6,
                column: 4,
                binds: true,
            }],
            members: vec!["read".to_string()],
            bases: vec![Base {
                of: "Thing".to_string(),
                written: "shop::Doable".to_string(),
                line: 7,
                last_line: 12,
            }],
            said: vec![Said {
                what: What::ImportsAll,
                name: String::new(),
                means: "crate::definitions".to_string(),
            }],
            routes: vec![Route {
                method: "GET".to_string(),
                path: "/things/{id}".to_string(),
                handler: "things::read".to_string(),
                row: 30,
            }],
        }
    }

    #[test]
    fn what_a_file_resolves_survives_the_round_trip() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record_facts("src/other.rs", &facts())
            .expect("recording");

        let read = store.occurrences_in("src/other.rs").expect("occurrences");
        assert_eq!(read, facts().occurrences);
        assert_eq!(
            store.locals_in("src/other.rs").expect("locals"),
            facts().locals
        );
        assert_eq!(
            store.gated_in("src/other.rs").expect("gated"),
            facts().gated
        );
        assert_eq!(
            store.placement_of("src/other.rs").expect("placement"),
            facts().placement
        );
        assert_eq!(
            store.imports_in("src/other.rs").expect("imports"),
            facts().imports
        );
        assert!(
            store.is_a_member_name("rust", "read").expect("members"),
            "a file's members are recorded with the rest of what it says"
        );
        let recorded = vec![("src/other.rs".to_string(), facts().bases[0].clone())];
        assert_eq!(store.bases_of("rust", "Thing").expect("bases"), recorded);
        assert_eq!(store.said_by("src/other.rs").expect("said"), facts().said);
        assert_eq!(
            store.every_route().expect("routes"),
            [("src/other.rs".to_string(), facts().routes[0].clone())]
        );
        assert_eq!(
            store.built_on("rust", "Doable").expect("types"),
            recorded,
            "a base is found by its last name, however it is qualified"
        );
    }

    // An occurrence nothing resolved is not an occurrence resolved to nothing.
    // A store that could not tell the two apart would let every unresolved
    // name count as a reference to whatever was asked about, which is the
    // failure that measured 0.9% precision.
    #[test]
    fn an_unresolved_occurrence_stays_unresolved_rather_than_becoming_a_reference() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record_facts("src/other.rs", &facts())
            .expect("recording");
        let read = store.occurrences_in("src/other.rs").expect("occurrences");
        assert_eq!(read[0].resolves_to.as_deref(), Some("src/lib.rs"));
        assert_eq!(read[1].resolves_to, None);
    }

    // One file changing invalidates everything the store knew about how its
    // names resolve, so all five tables are replaced together. A file whose
    // occurrences were replaced but whose locals were not is a file the index
    // answers about wrongly.
    #[test]
    fn recording_a_file_again_replaces_everything_it_held() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record_facts("src/other.rs", &facts())
            .expect("recording");
        store
            .record_facts("src/other.rs", &FileFacts::default())
            .expect("recording an empty pass");

        assert!(
            store
                .occurrences_in("src/other.rs")
                .expect("occurrences")
                .is_empty()
        );
        assert!(store.locals_in("src/other.rs").expect("locals").is_empty());
        assert!(store.gated_in("src/other.rs").expect("gated").is_empty());
        assert_eq!(store.placement_of("src/other.rs").expect("placement"), None);
        assert!(
            store
                .imports_in("src/other.rs")
                .expect("imports")
                .is_empty()
        );
        assert!(
            !store.is_a_member_name("rust", "read").expect("members"),
            "recording a file again replaces its members too, not only its occurrences"
        );
        assert!(store.bases_of("rust", "Thing").expect("bases").is_empty());
        assert!(store.said_by("src/other.rs").expect("said").is_empty());
        assert!(store.every_route().expect("routes").is_empty());
    }

    // A store this version opened says so, so the next version can tell what it
    // is looking at rather than guess from which columns happen to be there.
    #[test]
    fn a_new_store_records_which_version_wrote_it() {
        let store = Symbols::open_in_memory().expect("a store");
        assert_eq!(store.version().expect("the version"), SCHEMA_VERSION);
    }

    // The tables resolution needs are there from the first open, so nothing
    // has to check for them before writing.
    #[test]
    fn the_tables_resolution_needs_are_there() {
        let store = Symbols::open_in_memory().expect("a store");
        for table in [
            "occurrences",
            "locals",
            "gated",
            "placement",
            "imports",
            "bases",
            "type_names",
        ] {
            let mut statement = Statement::prepare(
                &store.connection,
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .expect("asking sqlite what it has");
            statement.bind_text(1, table).expect("binding the name");
            let found = statement
                .maybe(|row| row.column_int64(0))
                .expect("a count")
                .unwrap_or_default();
            assert_eq!(found, 1, "{table} is not in a store this version opened");
        }
    }

    // A store written by a version that arranged things differently is rebuilt
    // from the files, not read as though it agreed. Read as current, a table
    // whose rows mean something else answers wrongly and silently -- which is
    // the one outcome a cache must never have.
    #[test]
    fn a_store_from_an_older_version_is_cleared_rather_than_believed() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/lib.rs",
                &[symbol("src/lib.rs", "thing", "function", 1)],
            )
            .expect("recording a definition");
        run(&store.connection, "PRAGMA user_version = 0").expect("pretending to be older");
        run(
            &store.connection,
            "INSERT INTO occurrences (file, place, name, row, column, resolves_to)
             VALUES (1, 0, 'thing', 4, 2, NULL)",
        )
        .expect("what the older version had recorded");

        // The two steps an open does, in the order it does them.
        store.migrate().expect("migrating");
        store.prepare_tables().expect("preparing the tables again");

        assert_eq!(store.version().expect("the version"), SCHEMA_VERSION);
        assert!(
            store
                .occurrences_in("src/lib.rs")
                .expect("the table is there to be read")
                .is_empty(),
            "an older store's resolution is thrown away and rebuilt, not read as though it agreed"
        );
    }

    // The other direction is refused rather than mangled: a store from a newer
    // version may hold columns this one would misread.
    #[test]
    fn a_store_from_a_newer_version_is_refused() {
        let store = Symbols::open_in_memory().expect("a store");
        run(
            &store.connection,
            &format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1),
        )
        .expect("pretending to be newer");
        let refused = store.migrate();
        assert!(
            refused.is_err(),
            "a store from a newer version has to be refused, not read"
        );
    }

    #[test]
    fn a_store_narrowed_to_some_files_answers_as_though_it_held_no_others() {
        let (_project, store) = built_from(&[
            (
                "near.h",
                "struct bin { int size; };\nstruct shelf : bin {};\n",
            ),
            (
                "far.h",
                "struct bin { int depth; };\nstruct crate : bin {};\n",
            ),
        ]);
        let answers = |store: &Symbols| {
            let types = store.types_named("cpp", "bin", 10).expect("the types");
            let members = store.members_of("cpp", "bin", None, 10).expect("members");
            let built = store.built_on("cpp", "bin").expect("what is built on it");
            (types.len(), members.len(), built.len())
        };
        assert_eq!(answers(&store), (2, 2, 2));
        let store = store
            .narrowed_to(&["near.h".to_string(), "gone.h".to_string()])
            .expect("the same store");
        assert_eq!(answers(&store), (1, 1, 1));
    }

    #[test]
    fn a_fingerprint_is_the_last_one_recorded() {
        let store = Symbols::open_in_memory().expect("a store");
        assert_eq!(store.fingerprint_of("one").expect("none"), None);
        for fingerprint in ["first", "second"] {
            store
                .record_fingerprint("one", fingerprint)
                .expect("recording it");
            assert_eq!(
                store.fingerprint_of("one").expect("the one recorded"),
                Some(fingerprint.to_string())
            );
        }
    }

    fn symbol(path: &str, name: &str, kind: &str, line: u32) -> Definition {
        Definition {
            path: path.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            line,
            language: "rust".to_string(),
            standing: Default::default(),
            owner: None,
            signature: Default::default(),
        }
    }

    fn a_project() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a directory to put a project in");
        let at = root.path();
        std::fs::create_dir_all(at.join("src")).expect("a directory in it");
        std::fs::write(
            at.join("src/one.rs"),
            "pub struct Thing {\n    field: u32,\n}\n\npub fn work() {}\n",
        )
        .expect("the first file");
        std::fs::write(at.join("src/two.rs"), "pub fn other() {}\n").expect("the second file");
        // Read, and defines nothing.
        std::fs::write(at.join("src/three.rs"), "// only a comment\n").expect("the third file");
        // Of no language with an outline query, so it is read by nothing.
        std::fs::write(at.join("notes.txt"), "nothing to parse here\n").expect("the text file");
        std::fs::write(at.join(".gitignore"), "built/\n").expect("the ignore file");
        std::fs::create_dir_all(at.join("built")).expect("an ignored directory");
        std::fs::write(at.join("built/output.rs"), "pub fn never() {}\n").expect("an ignored file");
        root
    }

    #[test]
    fn a_file_s_symbols_come_back_as_they_were_recorded() {
        let store = Symbols::open_in_memory().expect("a store");
        let found = vec![
            symbol("src/one.rs", "Thing", "struct_item", 1),
            symbol("src/one.rs", "work", "function_item", 5),
        ];
        store.record("src/one.rs", &found).expect("recording");

        assert_eq!(store.count().expect("the count"), 2);
        assert_eq!(store.files().expect("the files"), 1);
        assert_eq!(store.in_file("src/one.rs").expect("the file"), found);
        assert_eq!(store.everything().expect("everything").len(), 2);
    }

    #[test]
    fn recording_a_file_again_replaces_what_it_had() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/one.rs",
                &[
                    symbol("src/one.rs", "Thing", "struct_item", 1),
                    symbol("src/one.rs", "work", "function_item", 5),
                ],
            )
            .expect("the first recording");
        store
            .record(
                "src/one.rs",
                &[symbol("src/one.rs", "Renamed", "struct_item", 1)],
            )
            .expect("the second recording");

        let held = store.in_file("src/one.rs").expect("the file");
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held[0].name, "Renamed");
        assert_eq!(
            store.count().expect("the count"),
            1,
            "the symbols it no longer defines are gone, not kept beside the new ones"
        );
        assert_eq!(store.files().expect("the files"), 1, "still the one file");
    }

    /// Nothing about a symbol is unique on its own, so the store keys rows by
    /// where in the file they were found. Without that, two definitions sharing
    /// a file, a line, a name and a kind would collide and fail the build
    /// instead of both being recorded.
    #[test]
    fn two_definitions_that_agree_on_everything_are_both_recorded() {
        let store = Symbols::open_in_memory().expect("a store");
        let twice = vec![
            symbol("src/one.rs", "work", "function_item", 1),
            symbol("src/one.rs", "work", "function_item", 1),
        ];
        store.record("src/one.rs", &twice).expect("recording");
        assert_eq!(store.count().expect("the count"), 2);
        assert_eq!(store.in_file("src/one.rs").expect("the file"), twice);
    }

    /// A file read and found to define nothing is not the same as a file never
    /// read: without the difference, a later pass would read it again every time.
    #[test]
    fn a_file_that_defines_nothing_is_still_known_to_have_been_read() {
        let store = Symbols::open_in_memory().expect("a store");
        store.record("src/empty.rs", &[]).expect("recording");
        assert_eq!(store.files().expect("the files"), 1);
        assert_eq!(store.count().expect("the count"), 0);
        assert!(store.in_file("src/empty.rs").expect("the file").is_empty());
    }

    #[test]
    fn forgetting_a_file_takes_its_symbols_with_it() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/one.rs",
                &[symbol("src/one.rs", "Thing", "struct_item", 1)],
            )
            .expect("recording one");
        store
            .record(
                "src/two.rs",
                &[symbol("src/two.rs", "Other", "struct_item", 1)],
            )
            .expect("recording another");

        assert!(store.forget("src/one.rs").expect("forgetting"));
        assert_eq!(store.files().expect("the files"), 1);
        assert_eq!(store.count().expect("the count"), 1);
        assert_eq!(
            store.everything().expect("everything")[0].name,
            "Other",
            "the other file is untouched"
        );
        assert!(
            !store.forget("src/never.rs").expect("forgetting nothing"),
            "a file the store never had is not a file it forgot"
        );
    }

    /// The reason the store is worth normalising at all: the plan allows about
    /// twenty-four bytes a symbol, and a forty character path recorded per
    /// symbol would spend all of it on the path alone.
    #[test]
    fn a_path_a_kind_and_a_language_are_each_held_once() {
        let store = Symbols::open_in_memory().expect("a store");
        let many: Vec<Definition> = (0..200)
            .map(|at| {
                symbol(
                    "src/one/rather/deeply/nested/module.rs",
                    "work",
                    "function_item",
                    at,
                )
            })
            .collect();
        store
            .record("src/one/rather/deeply/nested/module.rs", &many)
            .expect("recording");

        let counted = |table: &str| {
            let mut statement =
                Statement::prepare(&store.connection, format!("SELECT COUNT(*) FROM {table}"))
                    .expect("a count");
            statement
                .maybe(|row| row.column_int64(0))
                .expect("counting")
                .unwrap_or_default()
        };
        assert_eq!(store.count().expect("the count"), 200);
        assert_eq!(counted("files"), 1);
        assert_eq!(counted("kinds"), 1);
        assert_eq!(counted("languages"), 1);
    }

    /// The store's own claim about itself: a write that fails halfway leaves
    /// nothing behind, because the next pass would believe whatever it found.
    #[test]
    fn a_write_that_fails_halfway_leaves_the_store_as_it_was() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/one.rs",
                &[symbol("src/one.rs", "Thing", "struct_item", 1)],
            )
            .expect("recording one");

        let broken: Result<()> = store.in_one_transaction(|inner| {
            let mut writing = Writing::on(&inner.connection)?;
            writing.replace(
                "src/two.rs",
                &[symbol("src/two.rs", "Other", "struct_item", 1)],
            )?;
            anyhow::bail!("the pass gave up halfway")
        });
        assert!(broken.is_err());

        assert_eq!(store.count().expect("the count"), 1);
        assert_eq!(store.files().expect("the files"), 1);
        assert!(store.in_file("src/two.rs").expect("the file").is_empty());
        // And the store still writes afterwards, so the rollback released it.
        store
            .record(
                "src/three.rs",
                &[symbol("src/three.rs", "Third", "struct_item", 1)],
            )
            .expect("recording after the failure");
        assert_eq!(store.count().expect("the count"), 2);
    }

    /// A file's number is handed out again once the file is gone, so whatever
    /// was left under it would come back as the next file's own.
    #[test]
    fn a_file_forgotten_leaves_nothing_for_the_next_one_to_inherit() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/lib.rs",
                &[symbol("src/lib.rs", "thing", "function_item", 1)],
            )
            .expect("the file others refer to");
        store
            .record_facts("src/other.rs", &facts())
            .expect("a file that refers to it");
        store.forget("src/other.rs").expect("forgetting");
        store
            .record_facts("src/next.rs", &FileFacts::default())
            .expect("the next file");

        for path in ["src/other.rs", "src/next.rs"] {
            assert!(store.occurrences_in(path).expect("occurrences").is_empty());
            assert!(store.locals_in(path).expect("locals").is_empty());
            assert!(store.gated_in(path).expect("gated").is_empty());
            assert!(store.imports_in(path).expect("imports").is_empty());
            assert!(store.members_in(path).expect("members").is_empty());
            assert_eq!(store.placement_of(path).expect("placement"), None);
        }
    }

    #[test]
    fn an_occurrence_is_not_left_pointing_at_a_file_that_was_forgotten() {
        let store = Symbols::open_in_memory().expect("a store");
        store
            .record(
                "src/lib.rs",
                &[symbol("src/lib.rs", "thing", "function_item", 1)],
            )
            .expect("the declaring file");
        store
            .record_facts("src/other.rs", &facts())
            .expect("a file that refers to it");
        store.forget("src/lib.rs").expect("forgetting");
        let read = store.occurrences_in("src/other.rs").expect("occurrences");
        assert_eq!(read.len(), 2);
        assert!(read.iter().all(|one| one.resolves_to.is_none()), "{read:?}");
    }

    /// A project whose files are these, built.
    fn built_from(files: &[(&str, &str)]) -> (tempfile::TempDir, Symbols) {
        let project = tempfile::tempdir().expect("a directory to put a project in");
        for (name, contents) in files {
            let path = project.path().join(name);
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory).expect("the file's directory");
            }
            std::fs::write(path, contents).expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        build(project.path(), 2, &store).expect("the build");
        (project, store)
    }

    /// The one place a file of `language` finds `name` declared.
    fn the_one_place(store: &Symbols, language: &str, name: &str) -> Option<(String, u32)> {
        match store.how_declared(language, name).expect("an answer") {
            HowDeclared::Once(only) => Some((only.path, only.line)),
            HowDeclared::Nowhere | HowDeclared::Several => None,
        }
    }

    #[test]
    fn a_rust_type_with_impl_blocks_is_declared_once() {
        let (_project, store) = built_from(&[
            (
                "one.rs",
                "pub struct Shelf;\nimpl Shelf {\n    pub fn sweep(&self) {}\n}\n",
            ),
            ("two.rs", "impl Shelf {\n    pub fn dust(&self) {}\n}\n"),
        ]);
        assert_eq!(
            the_one_place(&store, "rust", "Shelf"),
            Some(("one.rs".to_string(), 1))
        );
        let headers: Vec<(String, u32)> = store
            .occurrences_named("rust", "Shelf")
            .expect("occurrences")
            .into_iter()
            .map(|(path, occurrence)| (path, occurrence.row))
            .collect();
        assert_eq!(
            headers,
            vec![("one.rs".to_string(), 1), ("two.rs".to_string(), 0)],
            "and an `impl` line is one of the places a rename has to change"
        );
    }

    #[test]
    fn two_rust_types_of_one_name_are_still_two() {
        let (_project, store) = built_from(&[
            ("one.rs", "pub struct Shelf;\nimpl Shelf {}\n"),
            ("two.rs", "pub struct Shelf;\n"),
        ]);
        assert_eq!(
            store.how_declared("rust", "Shelf").expect("an answer"),
            HowDeclared::Several
        );
    }

    #[test]
    fn a_java_class_with_constructors_is_declared_once() {
        let (_project, store) = built_from(&[(
            "Shelf.java",
            "class Shelf {\n    Shelf() {}\n    Shelf(int depth) {}\n}\n",
        )]);
        assert_eq!(
            the_one_place(&store, "java", "Shelf"),
            Some(("Shelf.java".to_string(), 1))
        );
    }

    #[test]
    fn a_c_function_is_found_at_its_body_and_at_its_prototype_where_there_is_none() {
        let (_project, store) = built_from(&[
            ("shelf.h", "int sweep(int given);\nint elsewhere(void);\n"),
            (
                "shelf.c",
                "int sweep(int given);\n\nint sweep(int given) { return given; }\n",
            ),
        ]);
        assert_eq!(
            the_one_place(&store, "c", "sweep"),
            Some(("shelf.c".to_string(), 3))
        );
        assert_eq!(
            the_one_place(&store, "c", "elsewhere"),
            Some(("shelf.h".to_string(), 2))
        );
    }

    #[test]
    fn two_c_bodies_of_one_name_are_still_two() {
        let (_project, store) = built_from(&[
            ("one.c", "static int sweep(void) { return 1; }\n"),
            ("two.c", "static int sweep(void) { return 2; }\n"),
        ]);
        assert_eq!(
            store.how_declared("c", "sweep").expect("an answer"),
            HowDeclared::Several
        );
    }

    #[test]
    fn a_c_struct_is_found_where_it_is_written_out() {
        let (_project, store) = built_from(&[
            (
                "shelf.c",
                "struct shelf;\nstruct shelf { int depth; };\n\
                 typedef struct label { int given; } label;\n",
            ),
            (
                "uses.c",
                "int depth_of(struct shelf *given) { struct shelf held = *given; return held.depth; }\n",
            ),
        ]);
        assert_eq!(
            the_one_place(&store, "c", "shelf"),
            Some(("shelf.c".to_string(), 2))
        );
        assert_eq!(
            the_one_place(&store, "c", "label"),
            Some(("shelf.c".to_string(), 3))
        );
    }

    #[test]
    fn a_c_variable_is_found_where_it_is_defined_however_many_headers_announce_it() {
        let (_project, store) = built_from(&[
            ("shelf.h", "extern int depth;\nextern int elsewhere;\n"),
            ("bin.h", "extern int depth;\n"),
            ("shelf.c", "#include \"shelf.h\"\nint depth = 1;\n"),
        ]);
        assert_eq!(
            the_one_place(&store, "c", "depth"),
            Some(("shelf.c".to_string(), 2))
        );
        assert_eq!(
            the_one_place(&store, "c", "elsewhere"),
            Some(("shelf.h".to_string(), 2))
        );
    }

    #[test]
    fn what_a_function_takes_survives_the_round_trip() {
        for takes in [
            None,
            Some(Takes {
                least: 0,
                most: Some(0),
            }),
            Some(Takes {
                least: 2,
                most: Some(7),
            }),
            Some(Takes {
                least: 1,
                most: None,
            }),
        ] {
            assert_eq!(
                what_it_takes_of(takes.map_or(0, number_of_what_it_takes)),
                takes
            );
        }
        let (_project, store) = built_from(&[(
            "Shelf.java",
            "class Shelf {\n    Shelf(int one) {}\n    int depth;\n}\n",
        )]);
        let takes: Vec<Option<u16>> = store
            .in_file("Shelf.java")
            .expect("the file's symbols")
            .into_iter()
            .map(|one| one.signature.takes.map(|takes| takes.least))
            .collect();
        assert_eq!(takes, vec![None, Some(1), None]);
    }

    #[test]
    fn a_cpp_method_is_found_at_the_body_written_outside_its_class() {
        let (_project, store) = built_from(&[
            (
                "shelf.h",
                "class Shelf {\npublic:\n    Shelf();\n    void sweep();\n    void dust();\n};\n",
            ),
            ("shelf.cpp", "Shelf::Shelf() {}\nvoid Shelf::sweep() {}\n"),
        ]);
        assert_eq!(
            the_one_place(&store, "cpp", "sweep"),
            Some(("shelf.cpp".to_string(), 2))
        );
        assert_eq!(
            the_one_place(&store, "cpp", "dust"),
            Some(("shelf.h".to_string(), 5)),
            "announced and given no body in this project"
        );
        assert_eq!(
            the_one_place(&store, "cpp", "Shelf"),
            Some(("shelf.h".to_string(), 1))
        );
    }

    /// The one body in the project belongs to one of the two classes, and the
    /// name alone does not say the reader meant that one.
    #[test]
    fn a_cpp_method_announced_by_another_class_too_is_not_settled_by_one_body() {
        let (_project, store) = built_from(&[
            (
                "shelf.h",
                "class Base {\n    virtual void sweep() = 0;\n};\n\
                 class Shelf : public Base {\n    void sweep();\n};\n",
            ),
            ("shelf.cpp", "void Shelf::sweep() {}\n"),
        ]);
        assert_eq!(
            store.how_declared("cpp", "sweep").expect("an answer"),
            HowDeclared::Several
        );
    }

    #[test]
    fn a_cpp_overload_without_a_body_keeps_the_name_ambiguous() {
        let (_project, store) = built_from(&[
            (
                "shelf.h",
                "void sweep(int given);\nvoid sweep(double given);\n",
            ),
            ("shelf.cpp", "void sweep(int given) {}\n"),
        ]);
        assert_eq!(
            store.how_declared("cpp", "sweep").expect("an answer"),
            HowDeclared::Several
        );
    }

    #[test]
    fn a_name_is_looked_for_in_the_language_of_the_file_asking() {
        let (_project, store) = built_from(&[
            ("one.rs", "pub fn sweep() {}\n"),
            ("two.go", "package shelf\n\nfunc sweep() {}\n"),
            ("Three.java", "class Three {\n    void sweep() {}\n}\n"),
            ("four.go", "package shelf\n\nfunc use() {\n\tsweep()\n}\n"),
        ]);
        assert_eq!(
            the_one_place(&store, "rust", "sweep"),
            Some(("one.rs".to_string(), 1))
        );
        assert_eq!(
            the_one_place(&store, "go", "sweep"),
            Some(("two.go".to_string(), 3))
        );
        assert_eq!(
            store.how_declared("python", "sweep").expect("an answer"),
            HowDeclared::Nowhere
        );
        assert!(
            store
                .occurrences_named("rust", "sweep")
                .expect("occurrences")
                .is_empty(),
            "the call in a Go file is not of the Rust function"
        );
    }

    #[test]
    fn c_finds_what_a_cpp_header_declares() {
        let (_project, store) = built_from(&[("shelf.hpp", "struct shelf { int depth; };\n")]);
        assert_eq!(
            the_one_place(&store, "c", "shelf"),
            Some(("shelf.hpp".to_string(), 1))
        );
    }

    #[test]
    fn a_menu_of_names_holds_only_what_the_file_can_write() {
        let named = |name: &str, language: &str, standing: Standing| Definition {
            language: language.to_string(),
            standing,
            ..symbol("one", name, "function_item", 1)
        };
        let catalogue = Catalogue::of([
            named("sweep_rust", "rust", Standing::Defines),
            named("sweep_c", "c", Standing::Defines),
            named("sweep_cpp", "cpp", Standing::Defines),
            named("Display sweep", "cpp", Standing::Attaches),
        ]);
        let mut offered: Vec<String> = catalogue
            .names_to_write("c", "sweep", 10)
            .into_iter()
            .map(|one| one.name)
            .collect();
        offered.sort();
        assert_eq!(offered, ["sweep_c", "sweep_cpp"]);
        assert_eq!(catalogue.names_to_write("rust", "sweep", 10).len(), 1);
        assert_eq!(
            catalogue.candidates("sweep", 10).len(),
            4,
            "a search of the project is of all of it"
        );
    }

    #[test]
    fn a_build_forgets_the_files_deleted_since_the_last_one() {
        let (project, store) = built_from(&[
            ("one.rs", "pub fn first() {}\n"),
            ("two.rs", "pub fn second() { first(); }\n"),
        ]);
        std::fs::remove_file(project.path().join("one.rs")).expect("deleting a file");
        build(project.path(), 2, &store).expect("the next session's build");

        assert_eq!(store.file_paths().expect("the files"), ["two.rs"]);
        assert_eq!(
            store.how_declared("rust", "first").expect("an answer"),
            HowDeclared::Nowhere
        );
    }

    #[test]
    fn a_store_can_be_read_while_a_pass_is_writing_it() {
        let held = tempfile::tempdir().expect("a directory for the store");
        let kept_at = held.path().join("symbols.db");
        let writer = Symbols::open(&kept_at).expect("the store");
        writer
            .record(
                "src/one.rs",
                &[symbol("src/one.rs", "first", "function_item", 1)],
            )
            .expect("the last finished pass");
        let reader = Symbols::open_for_reading(&kept_at).expect("the same store again");

        writer
            .in_one_transaction(|store| {
                let mut writing = Writing::on(&store.connection)?;
                writing.replace(
                    "src/one.rs",
                    &[symbol("src/one.rs", "second", "function_item", 1)],
                )?;
                assert_eq!(
                    the_one_place(&reader, "rust", "first"),
                    Some(("src/one.rs".to_string(), 1)),
                    "what the pass has not committed is not there to be read"
                );
                Ok(())
            })
            .expect("the pass");
        assert_eq!(the_one_place(&reader, "rust", "first"), None);
        assert_eq!(
            the_one_place(&reader, "rust", "second"),
            Some(("src/one.rs".to_string(), 1))
        );
        assert!(
            reader.record("src/two.rs", &[]).is_err(),
            "a store opened for reading is not written through"
        );
    }

    #[test]
    fn a_store_kept_on_disk_comes_back_as_it_was_left() {
        let held = tempfile::tempdir().expect("a directory for the store");
        let kept_at = held.path().join("symbols.db");
        let found = vec![
            symbol("src/one.rs", "Thing", "struct_item", 1),
            symbol("src/one.rs", "work", "function_item", 5),
        ];

        {
            let store = Symbols::open(&kept_at).expect("a store on disk");
            store.record("src/one.rs", &found).expect("recording");
            store.compact().expect("compacting");
        }

        let reopened = Symbols::open(&kept_at).expect("the same store again");
        assert_eq!(reopened.in_file("src/one.rs").expect("the file"), found);
        assert!(Symbols::on_disk(&kept_at).is_some_and(|size| size > 0));
    }

    #[test]
    fn the_build_pass_fills_the_store_from_the_project_and_nothing_it_ignores() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        let built = build(project.path(), 2, &store).expect("the build");

        assert_eq!(
            built.files, 3,
            "three Rust files; the text one and the ignored one are not read"
        );
        assert!(built.symbols >= 3, "found {}", built.symbols);
        assert_eq!(built.symbols, store.count().expect("the count"));
        assert_eq!(built.cores, 2);
        assert!(built.took > Duration::ZERO);
        assert!(built.bytes > 0);

        let names: Vec<String> = store
            .everything()
            .expect("everything")
            .into_iter()
            .map(|one| one.name)
            .collect();
        assert!(names.contains(&"Thing".to_string()), "{names:?}");
        assert!(names.contains(&"work".to_string()), "{names:?}");
        assert!(names.contains(&"other".to_string()), "{names:?}");
        assert!(
            !names.contains(&"never".to_string()),
            "an ignored file is not part of the project: {names:?}"
        );

        // The file that defines nothing was still read, so a later pass knows
        // not to read it again.
        assert_eq!(store.files().expect("the files"), 3);
        assert!(store.in_file("src/three.rs").expect("the file").is_empty());
    }

    #[test]
    fn a_script_with_no_suffix_is_read_by_what_its_first_line_says() {
        let root = tempfile::tempdir().expect("a directory to put a project in");
        let at = root.path();
        std::fs::create_dir_all(at.join("script")).expect("a directory in it");
        // How a repository's shell scripts are actually named: no suffix, and
        // the line the kernel reads saying what they are.
        std::fs::write(
            at.join("script/bootstrap"),
            "#!/usr/bin/env bash\nset -eu\n\nCACHE_DIR=/tmp/cache\n\nprepare() {\n    echo prepare\n}\n",
        )
        .expect("the script");
        // No suffix either, and nothing on its first line that claims it.
        std::fs::write(at.join("NOTES"), "just a note, not a script\n").expect("the note");

        let store = Symbols::open_in_memory().expect("a store");
        let built = build(at, 2, &store).expect("the build");
        assert_eq!(
            built.files, 1,
            "the script is read and the note is not, in {built:?}"
        );

        let names: Vec<String> = store
            .everything()
            .expect("everything")
            .into_iter()
            .map(|one| one.name)
            .collect();
        assert!(names.contains(&"prepare".to_string()), "{names:?}");
        assert!(names.contains(&"CACHE_DIR".to_string()), "{names:?}");
    }

    #[test]
    fn a_second_build_over_the_same_project_holds_the_same_symbols_and_no_more() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        let first = build(project.path(), 2, &store).expect("the first build");
        let again = build(project.path(), 2, &store).expect("the second build");

        assert_eq!(first.symbols, again.symbols);
        assert_eq!(store.count().expect("the count"), first.symbols);
        assert_eq!(store.files().expect("the files"), first.files);
    }

    fn a_catalogue_of(names: &[&str]) -> Catalogue {
        Catalogue::of(
            names
                .iter()
                .enumerate()
                .map(|(at, name)| symbol("src/one.rs", name, "function_item", at as u32 + 1)),
        )
    }

    #[test]
    fn a_search_finds_a_symbol_by_the_letters_of_its_name_in_order() {
        let catalogue = a_catalogue_of(&["take_stock", "the_whole_pass", "read_one"]);
        let found = catalogue.candidates("tst", 10);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "take_stock");

        // The letters have to be in order, not merely present. Both names hold
        // an `s` and an `a`, but in neither does an `a` follow an `s`.
        assert!(catalogue.candidates("sa", 10).is_empty());
    }

    #[test]
    fn a_query_whose_letters_are_not_all_there_finds_nothing() {
        let catalogue = a_catalogue_of(&["take_stock", "read_one"]);
        assert!(catalogue.candidates("zzz", 10).is_empty());
        assert!(catalogue.candidates("take_stockade", 10).is_empty());
    }

    #[test]
    fn case_is_ignored_on_both_sides_of_a_search() {
        let catalogue = a_catalogue_of(&["TakeStock", "readone"]);
        assert_eq!(catalogue.candidates("takestock", 10).len(), 1);
        assert_eq!(catalogue.candidates("TS", 10).len(), 1);
        assert_eq!(catalogue.candidates("READONE", 10).len(), 1);
    }

    /// A search for `new` must not lose `new` itself to a longer name that
    /// happened to be recorded first.
    #[test]
    fn the_cap_keeps_the_shortest_names_and_not_the_first_recorded() {
        let catalogue = a_catalogue_of(&[
            "renew_the_subscription",
            "newly_added_thing",
            "new",
            "newer",
        ]);
        let found = catalogue.candidates("new", 2);
        let names: Vec<&str> = found.iter().map(|one| one.name.as_str()).collect();
        assert_eq!(names, vec!["new", "newer"], "{found:?}");
        // And with room for all of them, all of them come back.
        assert_eq!(catalogue.candidates("new", 10).len(), 4);
    }

    #[test]
    fn a_search_with_no_room_for_an_answer_gives_none() {
        let catalogue = a_catalogue_of(&["work"]);
        assert!(catalogue.candidates("work", 0).is_empty());
    }

    #[test]
    fn an_empty_query_gives_back_what_there_is_up_to_the_cap() {
        let catalogue = a_catalogue_of(&["one", "two", "three"]);
        assert_eq!(catalogue.candidates("", 2).len(), 2);
        assert_eq!(catalogue.candidates("", 10).len(), 3);
        assert_eq!(catalogue.len(), 3);
        assert!(!catalogue.is_empty());
        assert!(Catalogue::of(Vec::new()).is_empty());
    }

    /// Paths are held once and still reported with every symbol that has one,
    /// which is what makes holding them once safe.
    #[test]
    fn every_result_carries_its_own_path_kind_and_language() {
        let catalogue = Catalogue::of(vec![
            symbol("src/one.rs", "work", "function_item", 5),
            symbol("src/two.rs", "work", "const_item", 9),
        ]);
        let mut found = catalogue.candidates("work", 10);
        found.sort_by(|one, other| one.path.cmp(&other.path));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].path, "src/one.rs");
        assert_eq!(found[0].kind, "function_item");
        assert_eq!(found[0].line, 5);
        assert_eq!(found[1].path, "src/two.rs");
        assert_eq!(found[1].kind, "const_item");
        assert_eq!(found[1].line, 9);
        assert!(found.iter().all(|one| one.language == "rust"));
    }

    #[test]
    fn a_name_that_is_not_ascii_is_searched_by_the_same_rules() {
        let catalogue = a_catalogue_of(&["Wörterbuch", "worker"]);
        assert_eq!(catalogue.candidates("wör", 10).len(), 1);
        assert_eq!(catalogue.candidates("WÖRTERBUCH", 10).len(), 1);
        assert_eq!(catalogue.candidates("wor", 10).len(), 1);
    }

    #[test]
    fn a_catalogue_read_from_a_store_holds_what_the_store_held() {
        let project = a_project();
        let store = Symbols::open_in_memory().expect("a store");
        let built = build(project.path(), 2, &store).expect("the build");
        let catalogue = Catalogue::read_from(&store).expect("a catalogue");
        assert_eq!(catalogue.len(), built.symbols);
        assert_eq!(catalogue.candidates("Thing", 10).len(), 1);
    }

    #[test]
    fn the_order_check_is_total_over_the_awkward_queries() {
        assert!(holds_in_order("anything", &[]));
        assert!(!holds_in_order("", &['a']));
        assert!(holds_in_order("", &[]));
        assert!(holds_in_order("aaa", &['a', 'a', 'a']));
        assert!(!holds_in_order("aa", &['a', 'a', 'a']));
    }
}
