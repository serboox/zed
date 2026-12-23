use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use api_client::RequestId;
use gpui::{App, Task};

/// How long after the last change the files are written.
pub(crate) const SAVE_AFTER: Duration = Duration::from_millis(500);

/// The longest a change waits while others keep following it.
pub(crate) const SAVE_WITHIN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreFile {
    Collections,
    Environments,
    History,
}

impl StoreFile {
    pub(crate) const ALL: [StoreFile; 3] = [
        StoreFile::Collections,
        StoreFile::Environments,
        StoreFile::History,
    ];

    pub(crate) fn path(self) -> PathBuf {
        paths::config_dir().join(match self {
            StoreFile::Collections => "api_collections.json",
            StoreFile::Environments => "api_environments.json",
            StoreFile::History => "api_history.json",
        })
    }
}

/// The username and the secret of one request, as the keychain holds them.
pub(crate) type RequestSecret = (String, Vec<u8>);

/// What the keychain has for one request. Nothing is said of a request it has nothing for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kept {
    This(RequestSecret),
    /// A write has not ended yet, or it failed: this or the one before it.
    OneOrAnother,
}

/// Where the store is kept between sessions.
pub(crate) trait SaveDestination: Send + Sync {
    /// Called away from the thread that draws the windows.
    fn write_file(&self, file: StoreFile, contents: &[u8]) -> Result<()>;

    /// An empty secret takes away the one that is kept.
    fn write_secret(&self, url: String, secret: RequestSecret, cx: &App) -> Task<Result<()>>;
}

pub(crate) struct ConfigDirectory;

impl SaveDestination for ConfigDirectory {
    fn write_file(&self, file: StoreFile, contents: &[u8]) -> Result<()> {
        zed_credentials_provider::replace_file(&file.path(), contents)
    }

    fn write_secret(&self, url: String, secret: RequestSecret, cx: &App) -> Task<Result<()>> {
        let (username, password) = secret;
        if password.is_empty() {
            return zed_credentials_provider::start_delete(url, cx);
        }
        zed_credentials_provider::start_write(url, username, password, cx)
    }
}

/// Writes the files one at a time and never an older version over a newer one,
/// whatever order the background threads reach it in.
pub(crate) struct OrderedWriter {
    destination: Arc<dyn SaveDestination>,
    written: Mutex<[u64; StoreFile::ALL.len()]>,
}

impl OrderedWriter {
    pub(crate) fn new(destination: Arc<dyn SaveDestination>) -> Self {
        Self {
            destination,
            written: Mutex::new([0; StoreFile::ALL.len()]),
        }
    }

    pub(crate) fn write(&self, file: StoreFile, version: u64, contents: &[u8]) -> Result<()> {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        let written = &mut written[file as usize];
        if *written >= version {
            return Ok(());
        }
        self.destination.write_file(file, contents)?;
        *written = version;
        Ok(())
    }

    pub(crate) fn write_secret(
        &self,
        url: String,
        secret: RequestSecret,
        cx: &App,
    ) -> Task<Result<()>> {
        self.destination.write_secret(url, secret, cx)
    }
}

/// The versions of one file. A version counts as saved only once it is on disk,
/// so quitting in the middle of a write still knows to wait for it.
#[derive(Default, Clone, Copy)]
struct FileVersions {
    changed: u64,
    started: u64,
    saved: u64,
    left_alone: bool,
}

/// What has changed since it was last written, and what is being written.
#[derive(Default)]
pub(crate) struct Saving {
    /// `None` leaves everything in memory, which is what a test wants.
    writer: Option<Arc<OrderedWriter>>,
    files: [FileVersions; StoreFile::ALL.len()],
    unsaved_since: Option<Instant>,
    pub(crate) timer: Option<Task<()>>,
    /// What the keychain is known to hold, so that only a changed secret is
    /// written to it, and one that is no longer wanted is taken away.
    pub(crate) stored_secrets: HashMap<RequestId, Kept>,
    pub(crate) secrets_to_write: VecDeque<(RequestId, RequestSecret)>,
    pub(crate) writing_secrets: bool,
    /// The requests whose secret an earlier version left in the file. It stays there
    /// until the keychain is known to hold it.
    pub(crate) secrets_only_in_the_file: HashSet<RequestId>,
}

impl Saving {
    pub(crate) fn new(destination: Arc<dyn SaveDestination>) -> Self {
        Self {
            writer: Some(Arc::new(OrderedWriter::new(destination))),
            ..Self::default()
        }
    }

    /// Whether the keychain has exactly this, `None` being nothing at all.
    pub(crate) fn keeps(&self, id: RequestId, secret: Option<&RequestSecret>) -> bool {
        match (self.stored_secrets.get(&id), secret) {
            (None, None) => true,
            (Some(Kept::This(kept)), Some(secret)) => kept == secret,
            _ => false,
        }
    }

    pub(crate) fn writer(&self) -> Option<Arc<OrderedWriter>> {
        self.writer.clone()
    }

    /// Notes a change and returns how long it may wait to be written.
    pub(crate) fn note_change(&mut self, file: StoreFile, now: Instant) -> Duration {
        self.files[file as usize].changed += 1;
        let deadline = *self.unsaved_since.get_or_insert(now) + SAVE_WITHIN;
        SAVE_AFTER.min(deadline.saturating_duration_since(now))
    }

    /// Never writes this file again: it holds something the store could neither
    /// read nor move aside.
    pub(crate) fn leave_alone(&mut self, file: StoreFile) {
        self.files[file as usize].left_alone = true;
    }

    /// The files to write now, each with the version that is written. Quitting
    /// also takes the ones another write has started and not finished.
    pub(crate) fn start_files(&mut self, quitting: bool) -> Vec<(StoreFile, u64)> {
        self.unsaved_since = None;
        self.timer = None;
        StoreFile::ALL
            .into_iter()
            .filter_map(|file| {
                let versions = &mut self.files[file as usize];
                let already = match quitting {
                    true => versions.saved,
                    false => versions.started,
                };
                if versions.left_alone || versions.changed <= already {
                    return None;
                }
                versions.started = versions.changed;
                Some((file, versions.changed))
            })
            .collect()
    }

    pub(crate) fn finish_file(&mut self, file: StoreFile, version: u64, succeeded: bool) {
        let versions = &mut self.files[file as usize];
        if succeeded {
            versions.saved = versions.saved.max(version);
        } else {
            // Written again with the next change, or on the way out.
            versions.started = versions.saved;
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Keeps in memory everything the store would have put on disk.
    #[derive(Default)]
    pub(crate) struct RecordedSaves {
        files: Mutex<Vec<(StoreFile, String)>>,
        secrets: Mutex<Vec<(String, RequestSecret)>>,
        failing: std::sync::atomic::AtomicBool,
        refusing_secrets: std::sync::atomic::AtomicBool,
        a_secret_takes: Mutex<Duration>,
    }

    impl RecordedSaves {
        pub(crate) fn writes_of(&self, file: StoreFile) -> Vec<String> {
            self.files
                .lock()
                .unwrap()
                .iter()
                .filter(|(written, _)| *written == file)
                .map(|(_, contents)| contents.clone())
                .collect()
        }

        pub(crate) fn secrets(&self) -> Vec<(String, RequestSecret)> {
            self.secrets.lock().unwrap().clone()
        }

        pub(crate) fn fail_file_writes(&self, failing: bool) {
            self.failing
                .store(failing, std::sync::atomic::Ordering::SeqCst);
        }

        pub(crate) fn take_for_a_secret(&self, takes: Duration) {
            *self.a_secret_takes.lock().unwrap() = takes;
        }

        pub(crate) fn refuse_secrets(&self, refusing: bool) {
            self.refusing_secrets
                .store(refusing, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl SaveDestination for RecordedSaves {
        fn write_file(&self, file: StoreFile, contents: &[u8]) -> Result<()> {
            anyhow::ensure!(
                !self.failing.load(std::sync::atomic::Ordering::SeqCst),
                "the disk is full"
            );
            self.files
                .lock()
                .unwrap()
                .push((file, String::from_utf8(contents.to_vec())?));
            Ok(())
        }

        fn write_secret(&self, url: String, secret: RequestSecret, cx: &App) -> Task<Result<()>> {
            if self
                .refusing_secrets
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Task::ready(Err(anyhow::anyhow!("the keychain is locked")));
            }
            self.secrets.lock().unwrap().push((url, secret));
            let takes = *self.a_secret_takes.lock().unwrap();
            if takes.is_zero() {
                return Task::ready(Ok(()));
            }
            let written = cx.background_executor().timer(takes);
            cx.background_executor().spawn(async move {
                written.await;
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::RecordedSaves;
    use super::*;

    #[test]
    fn an_older_version_never_replaces_a_newer_one() {
        let saves = Arc::new(RecordedSaves::default());
        let writer = OrderedWriter::new(saves.clone());
        writer
            .write(StoreFile::Collections, 2, b"newer")
            .expect("written");
        writer
            .write(StoreFile::Collections, 1, b"older")
            .expect("skipped");
        writer
            .write(StoreFile::History, 1, b"another file")
            .expect("written");
        assert_eq!(saves.writes_of(StoreFile::Collections), vec!["newer"]);
        assert_eq!(saves.writes_of(StoreFile::History), vec!["another file"]);
    }

    #[test]
    fn steady_changes_do_not_put_the_save_off_for_ever() {
        let mut saving = Saving::new(Arc::new(RecordedSaves::default()));
        let start = Instant::now();
        assert_eq!(
            saving.note_change(StoreFile::Collections, start),
            SAVE_AFTER
        );
        let almost = start + SAVE_WITHIN - Duration::from_millis(100);
        assert_eq!(
            saving.note_change(StoreFile::Collections, almost),
            Duration::from_millis(100)
        );
        saving.start_files(false);
        assert_eq!(
            saving.note_change(StoreFile::Collections, almost),
            SAVE_AFTER
        );
    }

    #[test]
    fn quitting_waits_for_a_write_that_has_not_finished() {
        let mut saving = Saving::new(Arc::new(RecordedSaves::default()));
        saving.note_change(StoreFile::Collections, Instant::now());
        assert_eq!(saving.start_files(false), vec![(StoreFile::Collections, 1)]);
        assert_eq!(saving.start_files(false), Vec::new());
        assert_eq!(saving.start_files(true), vec![(StoreFile::Collections, 1)]);
        saving.finish_file(StoreFile::Collections, 1, true);
        assert_eq!(saving.start_files(true), Vec::new());
    }

    #[test]
    fn a_file_left_alone_is_never_written() {
        let mut saving = Saving::new(Arc::new(RecordedSaves::default()));
        saving.leave_alone(StoreFile::Collections);
        saving.note_change(StoreFile::Collections, Instant::now());
        saving.note_change(StoreFile::History, Instant::now());
        assert_eq!(saving.start_files(false), vec![(StoreFile::History, 1)]);
        assert_eq!(saving.start_files(true), vec![(StoreFile::History, 1)]);
    }
}
