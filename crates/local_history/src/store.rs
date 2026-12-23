use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result};
use sqlez::connection::Connection;
use sqlez::statement::Statement;
use util::ResultExt as _;

/// Changes of one kind that follow each other this closely are one change: an autosave
/// writes the same thought several times.
const ONE_CHANGE_TAKES: i64 = 15_000;
pub(crate) const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// So that one file that is written all the time does not push out the others.
const MOST_VERSIONS_OF_A_FILE: i64 = 200;
pub(crate) const MOST_BYTES_KEPT: u64 = 500 * 1024 * 1024;

/// Where the text of a version comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    SavedHere,
    /// Written by another program: an agent, a formatter, git.
    ChangedOutside,
    /// What there was before the first change that was seen.
    Before,
    Committed,
}

const EVERY_SOURCE: [Source; 4] = [
    Source::SavedHere,
    Source::ChangedOutside,
    Source::Before,
    Source::Committed,
];

impl Source {
    fn number(self) -> i64 {
        EVERY_SOURCE
            .iter()
            .position(|one| *one == self)
            .map_or(0, |at| at as i64)
    }

    fn numbered(number: i64) -> Self {
        usize::try_from(number)
            .ok()
            .and_then(|at| EVERY_SOURCE.get(at).copied())
            .unwrap_or(Source::ChangedOutside)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Source::SavedHere => "Saved in the editor",
            Source::ChangedOutside => "Changed by another program",
            Source::Before => "As it was before the change",
            Source::Committed => "Last commit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) id: i64,
    /// Milliseconds since the epoch.
    pub(crate) at: i64,
    pub(crate) source: Source,
}

/// The earlier texts of files, each packed on its own.
pub(crate) struct Store {
    connection: Connection,
}

impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory).context("making the folder of the history")?;
            // Whatever the files themselves allow, their copies are for their owner alone.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                    .context("closing the folder of the history to others")?;
            }
        }
        let connection = Connection::open_file(path.to_str().context("the path is not text")?);
        let store = Self { connection };
        for statement in [
            "PRAGMA auto_vacuum = INCREMENTAL",
            "PRAGMA journal_mode = WAL",
            "PRAGMA synchronous = NORMAL",
            "PRAGMA journal_size_limit = 4194304",
            // Another window of the editor may be writing.
            "PRAGMA busy_timeout = 2000",
            "CREATE TABLE IF NOT EXISTS versions (
                 id INTEGER PRIMARY KEY,
                 path TEXT NOT NULL,
                 at INTEGER NOT NULL,
                 source INTEGER NOT NULL,
                 contents BLOB NOT NULL
             ) STRICT",
            "CREATE INDEX IF NOT EXISTS versions_of_a_file ON versions (path, id)",
        ] {
            store.run(statement)?;
        }
        Ok(store)
    }

    fn run(&self, statement: &str) -> Result<()> {
        self.connection.exec(statement)?().with_context(|| format!("running {statement}"))
    }

    /// Keeps a text unless it is the one kept last. Returns whether it was new.
    ///
    /// Lines end in `\n` whatever they do in the file: an open buffer knows them no other
    /// way, and a text that differs in nothing else is no other version.
    pub(crate) fn record(&self, path: &str, text: &str, source: Source, at: i64) -> Result<bool> {
        let mut text = text.to_string();
        text::LineEnding::normalize(&mut text);
        let mut newest = Statement::prepare(
            &self.connection,
            "SELECT id, at, source, contents FROM versions WHERE path = ? ORDER BY id DESC LIMIT 1",
        )?;
        newest.bind_text(1, path)?;
        let newest = newest.maybe(|row| {
            Ok((
                row.column_int64(0)?,
                row.column_int64(1)?,
                Source::numbered(row.column_int64(2)?),
                row.column_blob(3)?.to_vec(),
            ))
        })?;
        let packed = zstd::encode_all(text.as_bytes(), 3)?;
        if let Some((id, before, its_source, contents)) = newest {
            if unpacked(&contents)? == text {
                return Ok(false);
            }
            let is_one_change = its_source == source
                && matches!(source, Source::SavedHere | Source::ChangedOutside)
                && (0..ONE_CHANGE_TAKES).contains(&(at - before));
            if is_one_change && self.has_one_before(path, id)? {
                let mut replace = Statement::prepare(
                    &self.connection,
                    "UPDATE versions SET contents = ? WHERE id = ?",
                )?;
                replace.bind_blob(1, &packed)?;
                replace.bind_int64(2, id)?;
                replace.exec()?;
                return Ok(true);
            }
        }
        let mut insert = Statement::prepare(
            &self.connection,
            "INSERT INTO versions (path, at, source, contents) VALUES (?, ?, ?, ?)",
        )?;
        insert.bind_text(1, path)?;
        insert.bind_int64(2, at)?;
        insert.bind_int64(3, source.number())?;
        insert.bind_blob(4, &packed)?;
        insert.exec()?;
        let mut forget = Statement::prepare(
            &self.connection,
            "DELETE FROM versions WHERE path = ? AND id <= (
                 SELECT id FROM versions WHERE path = ? ORDER BY id DESC LIMIT 1 OFFSET ?
             )",
        )?;
        forget.bind_text(1, path)?;
        forget.bind_text(2, path)?;
        forget.bind_int64(3, MOST_VERSIONS_OF_A_FILE)?;
        forget.exec()?;
        Ok(true)
    }

    fn has_one_before(&self, path: &str, id: i64) -> Result<bool> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT 1 FROM versions WHERE path = ? AND id < ? LIMIT 1",
        )?;
        statement.bind_text(1, path)?;
        statement.bind_int64(2, id)?;
        Ok(statement.maybe(|row| row.column_int64(0))?.is_some())
    }

    pub(crate) fn knows(&self, path: &str) -> Result<bool> {
        self.has_one_before(path, i64::MAX)
    }

    /// The newest first.
    pub(crate) fn versions_of(&self, path: &str, most: usize) -> Result<Vec<Version>> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT id, at, source FROM versions WHERE path = ? ORDER BY id DESC LIMIT ?",
        )?;
        statement.bind_text(1, path)?;
        statement.bind_int64(2, most as i64)?;
        statement.map(|row| {
            Ok(Version {
                id: row.column_int64(0)?,
                at: row.column_int64(1)?,
                source: Source::numbered(row.column_int64(2)?),
            })
        })
    }

    /// The newest version of every file below a folder, the last changed first.
    pub(crate) fn newest_below(&self, folder: &str, most: usize) -> Result<Vec<(String, Version)>> {
        let folder = folder.trim_end_matches(std::path::MAIN_SEPARATOR);
        let from = format!("{folder}{}", std::path::MAIN_SEPARATOR);
        // The first text that no longer begins like this.
        let to = format!("{folder}{}", (std::path::MAIN_SEPARATOR as u8 + 1) as char);
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT path, id, at, source FROM versions
             WHERE id IN (
                 SELECT MAX(id) FROM versions WHERE path >= ? AND path < ? GROUP BY path
             )
             ORDER BY id DESC LIMIT ?",
        )?;
        statement.bind_text(1, &from)?;
        statement.bind_text(2, &to)?;
        statement.bind_int64(3, most as i64)?;
        statement.map(|row| {
            Ok((
                row.column_text(0)?.to_string(),
                Version {
                    id: row.column_int64(1)?,
                    at: row.column_int64(2)?,
                    source: Source::numbered(row.column_int64(3)?),
                },
            ))
        })
    }

    pub(crate) fn text_of(&self, id: i64) -> Result<String> {
        let mut statement = Statement::prepare(
            &self.connection,
            "SELECT contents FROM versions WHERE id = ?",
        )?;
        statement.bind_int64(1, id)?;
        let contents = statement
            .maybe(|row| Ok(row.column_blob(0)?.to_vec()))?
            .context("this version is no longer kept")?;
        unpacked(&contents)
    }

    /// Forgets what is older than `kept_for`, and the oldest of the rest while there is
    /// more than `most_bytes`.
    pub(crate) fn trim(&self, now: i64, kept_for: Duration, most_bytes: u64) -> Result<()> {
        let mut too_old =
            Statement::prepare(&self.connection, "DELETE FROM versions WHERE at < ?")?;
        too_old.bind_int64(1, now.saturating_sub(kept_for.as_millis() as i64))?;
        too_old.exec()?;
        let mut too_many = Statement::prepare(
            &self.connection,
            "DELETE FROM versions WHERE id <= (
                 SELECT MAX(id) FROM (
                     SELECT id, SUM(LENGTH(contents)) OVER (ORDER BY id DESC) AS bytes
                     FROM versions
                 ) WHERE bytes > ?
             )",
        )?;
        too_many.bind_int64(1, most_bytes as i64)?;
        too_many.exec()?;
        self.run("PRAGMA incremental_vacuum").log_err();
        Ok(())
    }
}

fn unpacked(contents: &[u8]) -> Result<String> {
    String::from_utf8(zstd::decode_all(contents)?).context("a version that is not text")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "/work/shelf.rs";

    fn a_store() -> (tempfile::TempDir, Store) {
        let held = tempfile::tempdir().expect("a directory");
        let store = Store::open(&held.path().join("history/versions.db")).expect("a store");
        (held, store)
    }

    fn texts(store: &Store) -> Vec<(Source, String)> {
        store
            .versions_of(FILE, 100)
            .expect("the versions")
            .into_iter()
            .map(|one| (one.source, store.text_of(one.id).expect("its text")))
            .collect()
    }

    #[test]
    fn a_text_is_kept_once_and_the_newest_comes_first() {
        let (_held, store) = a_store();
        assert!(!store.knows(FILE).unwrap());
        assert!(store.record(FILE, "one", Source::Before, 0).unwrap());
        assert!(
            !store
                .record(FILE, "one", Source::ChangedOutside, 1)
                .unwrap()
        );
        assert!(
            store
                .record(FILE, "two", Source::ChangedOutside, 2)
                .unwrap()
        );
        assert!(
            store
                .record("/work/other.rs", "x", Source::SavedHere, 3)
                .unwrap()
        );
        assert!(store.knows(FILE).unwrap());
        assert_eq!(
            texts(&store),
            [
                (Source::ChangedOutside, "two".to_string()),
                (Source::Before, "one".to_string())
            ]
        );
    }

    #[test]
    fn the_files_below_a_folder_are_listed_by_their_last_change() {
        let (_held, store) = a_store();
        let path = |names: &[&str]| {
            let separator = std::path::MAIN_SEPARATOR.to_string();
            format!("{separator}{}", names.join(&separator))
        };
        for (at, file) in [
            path(&["work", "one.rs"]),
            path(&["work", "deep", "two.rs"]),
            path(&["work", "one.rs"]),
            path(&["workshop", "three.rs"]),
        ]
        .iter()
        .enumerate()
        {
            store
                .record(
                    file,
                    &format!("text {at}"),
                    Source::SavedHere,
                    at as i64 * 60_000,
                )
                .unwrap();
        }
        let listed: Vec<(String, String)> = store
            .newest_below(&path(&["work"]), 10)
            .unwrap()
            .into_iter()
            .map(|(file, version)| (file, store.text_of(version.id).unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                (path(&["work", "one.rs"]), "text 2".to_string()),
                (path(&["work", "deep", "two.rs"]), "text 1".to_string()),
            ]
        );
    }

    #[test]
    fn how_the_lines_of_a_file_end_makes_no_version_of_its_own() {
        let (_held, store) = a_store();
        assert!(
            store
                .record(FILE, "a\r\nb\r\n", Source::SavedHere, 0)
                .unwrap()
        );
        assert!(
            !store
                .record(FILE, "a\nb\n", Source::Before, 60_000)
                .unwrap()
        );
        assert_eq!(texts(&store), [(Source::SavedHere, "a\nb\n".to_string())]);
    }

    #[test]
    fn saves_that_follow_each_other_are_one_version_and_what_was_before_them_stays() {
        let (_held, store) = a_store();
        for (at, text, source) in [
            (0, "start", Source::SavedHere),
            (1_000, "a", Source::SavedHere),
            (2_000, "ab", Source::SavedHere),
            (3_000, "agent", Source::ChangedOutside),
            (60_000, "agent again", Source::ChangedOutside),
        ] {
            store.record(FILE, text, source, at).unwrap();
        }
        let kept: Vec<String> = texts(&store).into_iter().map(|(_, text)| text).collect();
        assert_eq!(kept, ["agent again", "agent", "ab", "start"]);
    }

    #[test]
    fn old_versions_go_first_by_age_and_then_by_room() {
        let (_held, store) = a_store();
        let day = 24 * 60 * 60 * 1000;
        for number in 0..10 {
            store
                .record(
                    FILE,
                    &format!("text {number}"),
                    Source::SavedHere,
                    number * day,
                )
                .unwrap();
        }
        store
            .trim(9 * day, Duration::from_secs(4 * 24 * 60 * 60), u64::MAX / 4)
            .unwrap();
        assert_eq!(texts(&store).len(), 5);
        let one = zstd::encode_all("text 9".as_bytes(), 3).unwrap().len() as u64;
        store.trim(9 * day, KEPT_FOR, one * 2).unwrap();
        let kept: Vec<String> = texts(&store).into_iter().map(|(_, text)| text).collect();
        assert_eq!(kept, ["text 9", "text 8"]);
    }

    #[test]
    fn a_file_written_all_the_time_keeps_only_its_newest_versions() {
        let (_held, store) = a_store();
        store
            .record("/work/other.rs", "x", Source::Before, 0)
            .unwrap();
        for number in 0..MOST_VERSIONS_OF_A_FILE + 5 {
            store
                .record(
                    FILE,
                    &format!("{number}"),
                    Source::ChangedOutside,
                    number * 60_000,
                )
                .unwrap();
        }
        let kept = store.versions_of(FILE, 1000).unwrap();
        assert_eq!(kept.len() as i64, MOST_VERSIONS_OF_A_FILE);
        assert!(store.knows("/work/other.rs").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn the_history_is_for_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let (held, _store) = a_store();
        let mode = std::fs::metadata(held.path().join("history"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
