use std::collections::HashMap;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use credentials_provider::CredentialsProvider;
use futures::FutureExt as _;
use gpui::{App, AsyncApp, Global, Task};
use release_channel::ReleaseChannel;

/// An environment variable whose presence indicates that the system keychain
/// should be used in development.
///
/// By default, running Zed in development uses the development credentials
/// provider. Setting this environment variable allows you to interact with the
/// system keychain (for instance, if you need to test something).
///
/// Only works in development. Setting this environment variable in other
/// release channels is a no-op.
static ZED_DEVELOPMENT_USE_KEYCHAIN: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("ZED_DEVELOPMENT_USE_KEYCHAIN").is_ok_and(|value| !value.is_empty())
});

pub struct ZedCredentialsProvider(pub Arc<dyn CredentialsProvider>);

impl Global for ZedCredentialsProvider {}

/// Returns the global [`CredentialsProvider`].
pub fn init_global(cx: &mut App) {
    let provider = new(cx);
    cx.set_global(ZedCredentialsProvider(provider));
}

pub fn global(cx: &App) -> Arc<dyn CredentialsProvider> {
    cx.try_global::<ZedCredentialsProvider>()
        .map(|provider| provider.0.clone())
        .unwrap_or_else(|| new(cx))
}

/// Starts writing a credential from code that already holds the app, such as a
/// quit handler: there a [`CredentialsProvider`] would panic, because it
/// borrows the app again through its `AsyncApp`.
pub fn start_write(url: String, username: String, password: Vec<u8>, cx: &App) -> Task<Result<()>> {
    if uses_development_provider(cx) {
        let file = DEVELOPMENT_CREDENTIALS.clone();
        let turn = file.next_turn();
        cx.background_executor().spawn(async move {
            file.write_in_turn(turn, &url, &username, &password)
                .map(|_| ())
        })
    } else {
        cx.write_credentials(&url, &username, &password)
    }
}

/// The same for taking a credential away.
pub fn start_delete(url: String, cx: &App) -> Task<Result<()>> {
    if uses_development_provider(cx) {
        let file = DEVELOPMENT_CREDENTIALS.clone();
        let turn = file.next_turn();
        cx.background_executor()
            .spawn(async move { file.delete_in_turn(turn, &url) })
    } else {
        cx.delete_credentials(&url)
    }
}

fn uses_development_provider(cx: &App) -> bool {
    match ReleaseChannel::try_global(cx) {
        Some(ReleaseChannel::Dev) => {
            // In development we default to using the development
            // credentials provider to avoid getting spammed by relentless
            // keychain access prompts.
            //
            // However, if the `ZED_DEVELOPMENT_USE_KEYCHAIN` environment
            // variable is set, we will use the actual keychain.
            !*ZED_DEVELOPMENT_USE_KEYCHAIN
        }
        Some(ReleaseChannel::Nightly | ReleaseChannel::Preview | ReleaseChannel::Stable) | None => {
            false
        }
    }
}

fn new(cx: &App) -> Arc<dyn CredentialsProvider> {
    if uses_development_provider(cx) {
        Arc::new(DevelopmentCredentialsProvider {
            file: DEVELOPMENT_CREDENTIALS.clone(),
        })
    } else {
        Arc::new(KeychainCredentialsProvider)
    }
}

/// A credentials provider that stores credentials in the system keychain.
struct KeychainCredentialsProvider;

impl CredentialsProvider for KeychainCredentialsProvider {
    fn read_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
        async move { cx.update(|cx| cx.read_credentials(url)).await }.boxed_local()
    }

    fn write_credentials<'a>(
        &'a self,
        url: &'a str,
        username: &'a str,
        password: &'a [u8],
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        async move {
            cx.update(move |cx| cx.write_credentials(url, username, password))
                .await
        }
        .boxed_local()
    }

    #[cfg(target_os = "macos")]
    fn write_credentials_if_not_exists<'a>(
        &'a self,
        url: &'a str,
        username: &'a str,
        password: &'a [u8],
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + 'a>> {
        async move {
            cx.update(move |cx| cx.write_credentials_if_not_exists(url, username, password))
                .await
        }
        .boxed_local()
    }

    fn delete_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        async move { cx.update(move |cx| cx.delete_credentials(url)).await }.boxed_local()
    }
}

type Credentials = HashMap<String, (String, Vec<u8>)>;

/// One per process: its lock is what keeps two writers from each rewriting the
/// file without the other's change.
static DEVELOPMENT_CREDENTIALS: LazyLock<Arc<DevelopmentCredentialsFile>> = LazyLock::new(|| {
    Arc::new(DevelopmentCredentialsFile::new(
        paths::config_dir().join("development_credentials"),
    ))
});

struct DevelopmentCredentialsFile {
    path: PathBuf,
    last_read: Mutex<Option<ReadCredentials>>,
    turns: AtomicU64,
    /// The latest turn that wrote each credential.
    written_in: Mutex<HashMap<String, u64>>,
}

struct ReadCredentials {
    modified_at: SystemTime,
    length: u64,
    credentials: Credentials,
}

impl DevelopmentCredentialsFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_read: Mutex::new(None),
            turns: AtomicU64::new(1),
            written_in: Mutex::new(HashMap::new()),
        }
    }

    /// Taken where a write is asked for, since the threads that carry the writes
    /// out may reach the file in another order.
    fn next_turn(&self) -> u64 {
        self.turns.fetch_add(1, Ordering::Relaxed)
    }

    fn load(&self) -> Result<Credentials> {
        let json = std::fs::read(&self.path)?;
        Ok(serde_json::from_slice(&json)?)
    }

    fn read(&self, url: &str) -> Option<(String, Vec<u8>)> {
        let mut last_read = self
            .last_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let metadata = std::fs::metadata(&self.path).ok()?;
        let modified_at = metadata.modified().ok();
        let is_current = last_read.as_ref().is_some_and(|read| {
            Some(read.modified_at) == modified_at && read.length == metadata.len()
        });
        if !is_current {
            let credentials = self.load().unwrap_or_default();
            let Some(modified_at) = modified_at else {
                return credentials.get(url).cloned();
            };
            *last_read = Some(ReadCredentials {
                modified_at,
                length: metadata.len(),
                credentials,
            });
        }
        last_read.as_ref()?.credentials.get(url).cloned()
    }

    /// Returns whether the file had to change. It does not where a later turn
    /// has already written this credential.
    fn write_in_turn(&self, turn: u64, url: &str, username: &str, password: &[u8]) -> Result<bool> {
        let mut last_read = self
            .last_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut written_in = self
            .written_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if written_in.get(url).is_some_and(|latest| *latest > turn) {
            return Ok(false);
        }
        // Read again rather than taken from `last_read`: another process may
        // have written since, and its credentials must survive this write.
        let mut credentials = self.load().unwrap_or_default();
        if credentials
            .get(url)
            .is_some_and(|(stored_username, stored_password)| {
                stored_username == username && stored_password == password
            })
        {
            written_in.insert(url.to_string(), turn);
            return Ok(false);
        }
        credentials.insert(url.to_string(), (username.to_string(), password.to_vec()));
        *last_read = None;
        self.save(&credentials)?;
        written_in.insert(url.to_string(), turn);
        Ok(true)
    }

    fn delete(&self, url: &str) -> Result<()> {
        self.delete_in_turn(self.next_turn(), url)
    }

    fn delete_in_turn(&self, turn: u64, url: &str) -> Result<()> {
        let mut last_read = self
            .last_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut written_in = self
            .written_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if written_in.get(url).is_some_and(|latest| *latest > turn) {
            return Ok(());
        }
        written_in.insert(url.to_string(), turn);
        if !self.path.exists() {
            return Ok(());
        }
        let mut credentials = self.load()?;
        if credentials.remove(url).is_some() {
            *last_read = None;
            self.save(&credentials)?;
        }
        Ok(())
    }

    fn save(&self, credentials: &Credentials) -> Result<()> {
        replace_file(&self.path, &serde_json::to_vec(credentials)?)
    }
}

/// Replaces a file in one step, so that a reader or a crash sees either the old
/// contents or the new ones and never a part of them. Once this returns, the new
/// ones also survive a power cut.
pub fn replace_file(path: &Path, contents: &[u8]) -> Result<()> {
    // A link to a file kept elsewhere stays a link: its target is replaced.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut temporary_name = path
        .file_name()
        .context("the path to write has no file name")?
        .to_os_string();
    temporary_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary_path = path.with_file_name(temporary_name);

    let written = write_new_file(&temporary_path, contents, &path)
        .and_then(|()| std::fs::rename(&temporary_path, &path))
        .and_then(|()| sync_directory_of(&path));
    if written.is_err() {
        // Nothing to add to the error being returned when this fails as well.
        std::fs::remove_file(&temporary_path).ok();
    }
    written.with_context(|| format!("could not write {path:?}"))
}

static NEXT_TEMPORARY_FILE: AtomicUsize = AtomicUsize::new(0);

fn write_new_file(path: &Path, contents: &[u8], replaces: &Path) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    // Before the contents, which may be secrets the old file kept private.
    if let Ok(metadata) = std::fs::metadata(replaces) {
        file.set_permissions(metadata.permissions())?;
    }
    file.write_all(contents)?;
    file.sync_all()
}

/// Makes a rename last. Only Unix can open a directory to ask for that.
fn sync_directory_of(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(directory) if cfg!(unix) => std::fs::File::open(directory)?.sync_all(),
        _ => Ok(()),
    }
}

/// A credentials provider that stores credentials in a local file.
///
/// This MUST only be used in development, as this is not a secure way of storing
/// credentials on user machines.
///
/// Its existence is purely to work around the annoyance of having to constantly
/// re-allow access to the system keychain when developing Zed.
struct DevelopmentCredentialsProvider {
    file: Arc<DevelopmentCredentialsFile>,
}

impl CredentialsProvider for DevelopmentCredentialsProvider {
    fn read_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
        let file = self.file.clone();
        let url = url.to_string();
        cx.background_executor()
            .spawn(async move { Ok(file.read(&url)) })
            .boxed_local()
    }

    fn write_credentials<'a>(
        &'a self,
        url: &'a str,
        username: &'a str,
        password: &'a [u8],
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        let file = self.file.clone();
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        let turn = file.next_turn();
        cx.background_executor()
            .spawn(async move {
                file.write_in_turn(turn, &url, &username, &password)
                    .map(|_| ())
            })
            .boxed_local()
    }

    fn delete_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        let file = self.file.clone();
        let url = url.to_string();
        cx.background_executor()
            .spawn(async move { file.delete(&url) })
            .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl DevelopmentCredentialsFile {
        fn write(&self, url: &str, username: &str, password: &[u8]) -> Result<bool> {
            self.write_in_turn(self.next_turn(), url, username, password)
        }
    }

    /// A directory of its own for one test, removed when the test ends.
    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "zed_credentials_provider_{name}_{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn credentials_file(&self) -> DevelopmentCredentialsFile {
            DevelopmentCredentialsFile::new(self.0.join("development_credentials"))
        }

        fn file_names(&self) -> Vec<String> {
            std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn a_secret_that_did_not_change_does_not_rewrite_the_file() {
        let directory = TestDirectory::new("unchanged");
        let file = directory.credentials_file();
        assert!(file.write("one", "user", b"secret").unwrap());
        assert!(!file.write("one", "user", b"secret").unwrap());
        assert!(file.write("one", "user", b"other").unwrap());
        assert_eq!(file.read("one"), Some(("user".into(), b"other".to_vec())));
    }

    #[test]
    fn a_write_keeps_what_another_process_wrote() {
        let directory = TestDirectory::new("two_processes");
        let ours = directory.credentials_file();
        let theirs = directory.credentials_file();
        ours.write("ours", "", b"1").unwrap();
        assert_eq!(ours.read("theirs"), None);
        theirs.write("theirs", "", b"2").unwrap();
        ours.write("ours", "", b"3").unwrap();
        assert_eq!(ours.read("theirs"), Some((String::new(), b"2".to_vec())));
        assert_eq!(theirs.read("ours"), Some((String::new(), b"3".to_vec())));
    }

    #[test]
    fn deleting_removes_only_the_named_credential() {
        let directory = TestDirectory::new("delete");
        let file = directory.credentials_file();
        file.write("one", "", b"1").unwrap();
        file.write("two", "", b"2").unwrap();
        file.delete("one").unwrap();
        assert_eq!(file.read("one"), None);
        assert_eq!(file.read("two"), Some((String::new(), b"2".to_vec())));
    }

    #[test]
    fn a_write_that_arrives_late_does_not_undo_a_newer_one() {
        let directory = TestDirectory::new("late");
        let file = directory.credentials_file();
        let earlier = file.next_turn();
        let later = file.next_turn();
        assert!(file.write_in_turn(later, "one", "", b"new").unwrap());
        assert!(!file.write_in_turn(earlier, "one", "", b"old").unwrap());
        assert!(file.write_in_turn(earlier, "two", "", b"2").unwrap());
        assert_eq!(file.read("one"), Some((String::new(), b"new".to_vec())));
    }

    #[test]
    fn replacing_a_file_leaves_no_temporary_file_behind() {
        let directory = TestDirectory::new("temporary");
        let path = directory.0.join("kept.json");
        replace_file(&path, b"first").unwrap();
        replace_file(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(directory.file_names(), vec!["kept.json".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_permissions_and_a_link_to_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = TestDirectory::new("link");
        let target = directory.0.join("target.json");
        let link = directory.0.join("link.json");
        std::fs::write(&target, b"first").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        replace_file(&link, b"second").unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"second");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
