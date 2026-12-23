use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use api_client::{
    Collection, CollectionId, Environment, EnvironmentId, Folder, FolderId, HistoryEntry, Request,
    RequestId, TreeOrder,
};
use credentials_provider::CredentialsProvider;
use gpui::{App, AsyncApp, Context, Entity, EventEmitter, Global, Subscription, Task};
use serde::{Deserialize, Serialize};
use util::ResultExt;
use uuid::Uuid;

use crate::saving::{ConfigDirectory, Kept, RequestSecret, Saving, StoreFile};

/// History is a flat log, not a database -- cap it so a heavily used client
/// doesn't grow the JSON file without bound. Oldest entries are dropped
/// first once the cap is hit.
const MAX_HISTORY_ENTRIES: usize = 500;

/// How much the kept requests and responses may hold together. Past it the
/// oldest bodies are dropped; their entries stay and say so.
const MAX_HISTORY_BODY_BYTES: usize = 50 * 1024 * 1024;

/// A tree is at most this many folder levels deep, mirroring
/// `db_client::MAX_FOLDER_DEPTH` — kept as an independent constant since
/// `api_client` has no reason to depend on `db_client`.
pub const MAX_FOLDER_DEPTH: usize = 5;

#[derive(Default, Serialize, Deserialize)]
struct StoredCollections {
    #[serde(default)]
    collections: Vec<Collection>,
    #[serde(default)]
    folders: Vec<Folder>,
    #[serde(default)]
    requests: Vec<Request>,
    /// How the tree is ordered on screen. A document written before this field
    /// existed reads as by-name, which is how a list of names is expected to
    /// read; the dragged order is kept in `order` either way, so switching back
    /// to it loses nothing.
    #[serde(default)]
    tree_order: TreeOrder,
}

#[derive(Serialize, Deserialize)]
struct StoredEnvironments {
    #[serde(default)]
    environments: Vec<Environment>,
    global: Environment,
}

impl Default for StoredEnvironments {
    fn default() -> Self {
        Self {
            environments: Vec::new(),
            global: Environment::global(),
        }
    }
}

/// What one file held, and whether the store may write it again.
struct Loaded<T> {
    value: T,
    writable: bool,
}

/// A file that cannot be read is moved aside, so that the next save does not
/// replace the only copy of it with an empty one. When it cannot be moved
/// either, it is left alone for the whole session.
fn load_from_disk<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> Loaded<T> {
    let error = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => {
                return Loaded {
                    value,
                    writable: true,
                };
            }
            Err(error) => anyhow::Error::from(error),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Loaded {
                value: T::default(),
                writable: true,
            };
        }
        Err(error) => anyhow::Error::from(error),
    };
    let aside = path.with_extension(format!("unreadable-{}.json", Uuid::new_v4()));
    let writable = match std::fs::rename(path, &aside) {
        Ok(()) => {
            log::error!("could not read {path:?}, kept it as {aside:?}: {error:#}");
            true
        }
        Err(rename_error) => {
            log::error!(
                "could not read {path:?}: {error:#}; it could not be moved aside \
                 ({rename_error}), so nothing will be saved to it"
            );
            false
        }
    };
    Loaded {
        value: T::default(),
        writable,
    }
}

/// One file as it stands at the moment of saving, turned into its text away
/// from the thread that draws the windows.
enum Snapshot {
    /// With the requests whose secret has no other place yet.
    Collections(StoredCollections, HashSet<RequestId>),
    Environments(StoredEnvironments),
    History(Vec<HistoryEntry>),
}

impl Snapshot {
    fn into_contents(self) -> Result<Vec<u8>> {
        Ok(match self {
            Snapshot::Collections(mut stored, only_in_the_file) => {
                for request in &mut stored.requests {
                    if !only_in_the_file.contains(&request.id) {
                        redact_auth_secret(request);
                    }
                }
                serde_json::to_vec_pretty(&stored)?
            }
            Snapshot::Environments(stored) => serde_json::to_vec_pretty(&stored)?,
            Snapshot::History(history) => serde_json::to_vec_pretty(&history)?,
        })
    }
}

/// Keychain key for a request's auth secret (Basic password, Bearer token, or
/// API key value — whichever `AuthConfig` variant it holds). One entry per
/// request, since a request has at most one auth config at a time.
fn request_credentials_url(id: RequestId) -> String {
    format!("api_client://request/{id}")
}

/// Clears any inline auth secret. The on-disk JSON must never hold a plaintext
/// secret — it lives in the OS keychain instead, mirroring
/// `db_client_ui::store::redact_password`.
fn redact_auth_secret(request: &mut Request) {
    use api_client::AuthConfig;
    match &mut request.auth {
        AuthConfig::Basic { password, .. } => password.clear(),
        AuthConfig::Bearer { token } => token.clear(),
        AuthConfig::ApiKey { value, .. } => value.clear(),
        AuthConfig::OAuth2(oauth2) => {
            oauth2.client_secret.clear();
            oauth2.access_token.clear();
            oauth2.refresh_token.clear();
        }
        AuthConfig::AwsSigV4(aws) => {
            aws.secret_key.clear();
            aws.session_token.clear();
        }
        AuthConfig::Jwt(jwt) => jwt.secret.clear(),
        AuthConfig::Inherit | AuthConfig::None => {}
    }
}

/// OAuth2 has three secret-shaped fields (client secret, access token,
/// refresh token) instead of the single secret every other `AuthConfig`
/// variant carries -- packed as a small JSON blob so it still fits through
/// `CredentialsProvider`'s one-secret-per-entry API.
#[derive(Serialize, Deserialize, Default)]
struct OAuth2Secrets {
    client_secret: String,
    access_token: String,
    refresh_token: String,
}

/// AWS SigV4's secret-shaped fields (the long-lived secret key and, for
/// temporary STS credentials, the session token) -- access key, region, and
/// service are not secret and stay in the plain persisted `AuthConfig`.
#[derive(Serialize, Deserialize, Default)]
struct AwsSigV4Secrets {
    secret_key: String,
    session_token: String,
}

/// What the keychain should hold for `request`, or `None` when it has no secret.
fn request_secret(request: &Request) -> Option<RequestSecret> {
    use api_client::AuthConfig;
    match &request.auth {
        AuthConfig::Basic { username, password } if !password.is_empty() => {
            Some((username.clone(), password.as_bytes().to_vec()))
        }
        AuthConfig::Bearer { token } if !token.is_empty() => {
            Some((String::new(), token.as_bytes().to_vec()))
        }
        AuthConfig::ApiKey { value, .. } if !value.is_empty() => {
            Some((String::new(), value.as_bytes().to_vec()))
        }
        AuthConfig::OAuth2(oauth2)
            if !oauth2.client_secret.is_empty()
                || !oauth2.access_token.is_empty()
                || !oauth2.refresh_token.is_empty() =>
        {
            let secrets = OAuth2Secrets {
                client_secret: oauth2.client_secret.clone(),
                access_token: oauth2.access_token.clone(),
                refresh_token: oauth2.refresh_token.clone(),
            };
            Some((String::new(), serde_json::to_vec(&secrets).log_err()?))
        }
        AuthConfig::AwsSigV4(aws)
            if !aws.secret_key.is_empty() || !aws.session_token.is_empty() =>
        {
            let secrets = AwsSigV4Secrets {
                secret_key: aws.secret_key.clone(),
                session_token: aws.session_token.clone(),
            };
            Some((String::new(), serde_json::to_vec(&secrets).log_err()?))
        }
        AuthConfig::Jwt(jwt) if !jwt.secret.is_empty() => {
            Some((String::new(), jwt.secret.as_bytes().to_vec()))
        }
        _ => None,
    }
}

/// The requests that come from the file with their secret in it: the key of a JWT was
/// kept there by earlier versions.
fn requests_with_a_plain_secret(requests: &[Request]) -> HashSet<RequestId> {
    requests
        .iter()
        .filter(|request| request_secret(request).is_some())
        .map(|request| request.id)
        .collect()
}

/// Reads back a request's auth secret and fills it into whichever `AuthConfig`
/// variant is already set on `request` (the variant/username/key themselves
/// are plain JSON fields, only the secret payload lives in the keychain).
/// Returns what the keychain holds.
async fn read_request_secret(
    provider: &Arc<dyn CredentialsProvider>,
    request: &mut Request,
    cx: &AsyncApp,
) -> Result<Option<RequestSecret>> {
    use api_client::AuthConfig;
    if matches!(request.auth, AuthConfig::Inherit | AuthConfig::None) {
        return Ok(None);
    }
    let Some((username, secret)) = provider
        .read_credentials(&request_credentials_url(request.id), cx)
        .await?
    else {
        return Ok(None);
    };
    let stored = (username.clone(), secret.clone());
    match &mut request.auth {
        AuthConfig::Basic {
            username: u,
            password,
        } if password.is_empty() => {
            *u = username;
            *password = String::from_utf8_lossy(&secret).into_owned();
        }
        AuthConfig::Bearer { token } if token.is_empty() => {
            *token = String::from_utf8_lossy(&secret).into_owned()
        }
        AuthConfig::ApiKey { value, .. } if value.is_empty() => {
            *value = String::from_utf8_lossy(&secret).into_owned()
        }
        AuthConfig::OAuth2(oauth2)
            if oauth2.access_token.is_empty() && oauth2.client_secret.is_empty() =>
        {
            if let Ok(secrets) = serde_json::from_slice::<OAuth2Secrets>(&secret) {
                oauth2.client_secret = secrets.client_secret;
                oauth2.access_token = secrets.access_token;
                oauth2.refresh_token = secrets.refresh_token;
            }
        }
        AuthConfig::AwsSigV4(aws) if aws.secret_key.is_empty() => {
            if let Ok(secrets) = serde_json::from_slice::<AwsSigV4Secrets>(&secret) {
                aws.secret_key = secrets.secret_key;
                aws.session_token = secrets.session_token;
            }
        }
        AuthConfig::Jwt(jwt) if jwt.secret.is_empty() => {
            jwt.secret = String::from_utf8_lossy(&secret).into_owned();
        }
        _ => {}
    }
    Ok(Some(stored))
}

pub enum ApiClientStoreEvent {
    TreeChanged,
    EnvironmentsChanged,
    HistoryChanged,
}

/// One entry of the Collection/Folder/Request tree, for the drag-and-drop
/// reordering API — mirrors `db_client_ui::store::TreeItemRef`. Collections
/// themselves are not reorderable in Phase 1 (a flat top-level list is
/// sufficient for the MVP), only folders and requests within one collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeItemRef {
    Folder(FolderId),
    Request(RequestId),
}

/// Where a dragged item lands relative to the anchor sibling it was dropped
/// next to. Mirrors `db_client_ui::store::RelativePosition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativePosition {
    Before,
    After,
}

/// The full request/response exchange behind one `HistoryEntry`. Kept only
/// in memory for the life of the running app -- `HistoryEntry` itself is
/// small enough to persist to disk and survive a restart, but headers,
/// bodies and the environment used are not worth writing to disk on every
/// send. Looked up by `HistoryEntry::id`, never by position in `history`,
/// since that position shifts as new entries arrive and old ones are
/// evicted.
#[derive(Debug, Clone)]
pub struct HistoryExchangeDetail {
    pub request: api_client::ResolvedRequest,
    pub outcome: HistoryExchangeOutcome,
    pub environment_name: Option<String>,
    /// The bodies were let go of to stay within `MAX_HISTORY_BODY_BYTES`.
    pub bodies_dropped: bool,
}

impl HistoryExchangeDetail {
    fn body_bytes(&self) -> usize {
        let request = self.request.body.as_ref().map_or(0, Vec::len);
        let response = match &self.outcome {
            HistoryExchangeOutcome::Success(response) => response.body.len(),
            HistoryExchangeOutcome::Error(_) => 0,
        };
        request + response
    }

    fn drop_bodies(&mut self) {
        self.bodies_dropped = true;
        // Left as an empty body rather than none, which is what a request sent
        // without one has.
        self.request.body = self.request.body.take().map(|_| Vec::new());
        if let HistoryExchangeOutcome::Success(response) = &mut self.outcome {
            response.body = Vec::new();
        }
    }
}

#[derive(Debug, Clone)]
pub enum HistoryExchangeOutcome {
    Success(crate::response_view::ResponseData),
    Error(String),
}

pub struct ApiClientStore {
    pub collections: Vec<Collection>,
    pub tree_order: TreeOrder,
    pub folders: Vec<Folder>,
    pub requests: Vec<Request>,
    pub environments: Vec<Environment>,
    pub global_environment: Environment,
    pub active_environment_id: Option<EnvironmentId>,
    pub history: Vec<HistoryEntry>,
    /// Session-only detail for entries still recent enough to have one --
    /// see `HistoryExchangeDetail`. Kept in step with `history` by
    /// `record_history_entry`/`clear_history` rather than growing without
    /// bound.
    pub history_details: std::collections::HashMap<Uuid, HistoryExchangeDetail>,
    pub http_client: reqwest::Client,
    /// Whether the saved collections have been read from disk. Until then an
    /// empty tree means "not read yet", not "there are none".
    loaded: bool,
    saving: Saving,
    /// The ids in `history_details` from the oldest to the newest, and the bytes
    /// each one's bodies hold.
    history_body_sizes: VecDeque<(Uuid, usize)>,
    max_history_body_bytes: usize,
    _subscriptions: [Subscription; 2],
}

pub struct GlobalApiClientStore(pub Entity<ApiClientStore>);

impl Global for GlobalApiClientStore {}

impl EventEmitter<ApiClientStoreEvent> for ApiClientStore {}

impl ApiClientStore {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Tests must stay hermetic: never touch the real config dir or OS
        // keychain global, mirroring `DatabaseStore::new`.
        if !cfg!(test) {
            cx.spawn(async move |this, cx| {
                let (collections, environments, history) = cx
                    .background_executor()
                    .spawn(async {
                        (
                            load_from_disk::<StoredCollections>(&StoreFile::Collections.path()),
                            load_from_disk::<StoredEnvironments>(&StoreFile::Environments.path()),
                            load_from_disk::<Vec<HistoryEntry>>(&StoreFile::History.path()),
                        )
                    })
                    .await;
                let unwritable = [
                    (StoreFile::Collections, collections.writable),
                    (StoreFile::Environments, environments.writable),
                    (StoreFile::History, history.writable),
                ]
                .into_iter()
                .filter_map(|(file, writable)| (!writable).then_some(file));
                let StoredCollections {
                    collections,
                    folders,
                    mut requests,
                    tree_order,
                } = collections.value;
                let environments = environments.value;
                let history = history.value;
                let provider = cx.update(|cx| zed_credentials_provider::global(cx));
                let mut stored_secrets = std::collections::HashMap::new();
                let secrets_in_the_file = requests_with_a_plain_secret(&requests);
                for request in &mut requests {
                    let stored = read_request_secret(&provider, request, cx).await.log_err();
                    if let Some(stored) = stored.flatten() {
                        stored_secrets.insert(request.id, Kept::This(stored));
                    }
                }
                this.update(cx, |store, cx| {
                    // Anything made while the files were being read goes after
                    // what they held, rather than being replaced by it.
                    store.collections.splice(0..0, collections);
                    store.tree_order = tree_order;
                    store.folders.splice(0..0, folders);
                    store.requests.splice(0..0, requests);
                    store.environments.splice(0..0, environments.environments);
                    store.global_environment = environments.global;
                    store.history.extend(history);
                    store.history.truncate(MAX_HISTORY_ENTRIES);
                    store.saving.stored_secrets = stored_secrets;
                    store.take_secrets_out_of_the_file(secrets_in_the_file, cx);
                    for file in unwritable {
                        store.saving.leave_alone(file);
                    }
                    store.loaded = true;
                    store.save_now(cx);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        let this = cx.weak_entity();
        let subscriptions = [
            cx.on_app_quit(Self::save_before_quitting),
            cx.on_window_closed(move |cx, _| {
                this.update(cx, |store, cx| store.save_now(cx)).ok();
            }),
        ];

        Self {
            collections: Vec::new(),
            tree_order: TreeOrder::default(),
            folders: Vec::new(),
            requests: Vec::new(),
            environments: Vec::new(),
            global_environment: Environment::global(),
            active_environment_id: None,
            history: Vec::new(),
            history_details: std::collections::HashMap::new(),
            http_client: reqwest::Client::new(),
            loaded: cfg!(test),
            saving: match cfg!(test) {
                true => Saving::default(),
                false => Saving::new(Arc::new(ConfigDirectory)),
            },
            history_body_sizes: VecDeque::new(),
            max_history_body_bytes: MAX_HISTORY_BODY_BYTES,
            _subscriptions: subscriptions,
        }
    }

    /// Whether the saved collections have been read from disk yet.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Where a request sits in the tree, as `Collection/Folder/.../Request`.
    pub fn path_of(&self, request: &Request) -> String {
        let mut parts = vec![request.name.clone()];
        let mut folder_id = request.folder_id;
        // Bounded by the number of folders, so a parent loop in a hand-edited
        // file cannot spin forever.
        for _ in 0..=self.folders.len() {
            let Some(id) = folder_id else {
                break;
            };
            let Some(folder) = self.folders.iter().find(|folder| folder.id == id) else {
                break;
            };
            parts.push(folder.name.clone());
            folder_id = folder.parent_id;
        }
        if let Some(collection) = self
            .collections
            .iter()
            .find(|collection| collection.id == request.collection_id)
        {
            parts.push(collection.name.clone());
        }
        parts.reverse();
        parts.join("/")
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalApiClientStore>()
            .map(|global| global.0.clone())
    }

    fn persist_collections(&mut self, cx: &mut Context<Self>) {
        self.save_after_a_pause(StoreFile::Collections, cx);
    }

    fn persist_environments(&mut self, cx: &mut Context<Self>) {
        self.save_after_a_pause(StoreFile::Environments, cx);
    }

    fn persist_history(&mut self, cx: &mut Context<Self>) {
        self.save_after_a_pause(StoreFile::History, cx);
    }

    #[cfg(test)]
    pub(crate) fn keep_history_bodies_within(&mut self, bytes: usize) {
        self.max_history_body_bytes = bytes;
    }

    #[cfg(test)]
    pub(crate) fn save_to(&mut self, destination: Arc<dyn crate::saving::SaveDestination>) {
        self.saving = Saving::new(destination);
    }

    fn save_after_a_pause(&mut self, file: StoreFile, cx: &mut Context<Self>) {
        if self.saving.writer().is_none() {
            return;
        }
        let wait = self
            .saving
            .note_change(file, cx.background_executor().now());
        self.saving.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |store, cx| store.save_now(cx)).ok();
        }));
    }

    /// Writes every change that is still waiting for a pause in the typing.
    pub fn save_now(&mut self, cx: &mut Context<Self>) {
        // Until the files are read the store holds next to nothing, and saving
        // it would replace them with that.
        if !self.loaded || self.saving.writer().is_none() {
            return;
        }
        let writes = self.start_writing_files(false, cx);
        if writes.is_empty() {
            return;
        }
        for (file, version, write) in writes {
            cx.spawn(async move |this, cx| {
                let succeeded = write.await.log_err().is_some();
                this.update(cx, |store, _| {
                    store.saving.finish_file(file, version, succeeded)
                })
                .ok();
            })
            .detach();
        }
        self.write_changed_secrets(cx);
    }

    /// The returned future does all that is left: while the app quits, nothing
    /// spawned on the main thread runs any more.
    fn save_before_quitting(&mut self, cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let mut files = Vec::new();
        let mut secrets = Vec::new();
        if self.loaded
            && let Some(writer) = self.saving.writer()
        {
            files = self.start_writing_files(true, cx);
            secrets = self
                .changed_secrets()
                .into_iter()
                .map(|(id, secret)| writer.write_secret(request_credentials_url(id), secret, cx))
                .collect();
        }
        async move {
            for (_, _, write) in files {
                write.await.log_err();
            }
            for write in secrets {
                write.await.log_err();
            }
        }
    }

    fn start_writing_files(
        &mut self,
        quitting: bool,
        cx: &mut Context<Self>,
    ) -> Vec<(StoreFile, u64, Task<Result<()>>)> {
        let Some(writer) = self.saving.writer() else {
            return Vec::new();
        };
        self.saving
            .start_files(quitting)
            .into_iter()
            .map(|(file, version)| {
                let snapshot = self.snapshot(file);
                let writer = writer.clone();
                let write = cx
                    .background_executor()
                    .spawn(async move { writer.write(file, version, &snapshot.into_contents()?) });
                (file, version, write)
            })
            .collect()
    }

    fn snapshot(&self, file: StoreFile) -> Snapshot {
        match file {
            StoreFile::Collections => Snapshot::Collections(
                StoredCollections {
                    collections: self.collections.clone(),
                    folders: self.folders.clone(),
                    requests: self.requests.clone(),
                    tree_order: self.tree_order,
                },
                self.saving.secrets_only_in_the_file.clone(),
            ),
            StoreFile::Environments => Snapshot::Environments(StoredEnvironments {
                environments: self.environments.clone(),
                global: self.global_environment.clone(),
            }),
            StoreFile::History => Snapshot::History(self.history.clone()),
        }
    }

    /// Has the file written again without the secrets it came with. Those the keychain
    /// does not have yet leave it once they are there.
    fn take_secrets_out_of_the_file(
        &mut self,
        in_the_file: HashSet<RequestId>,
        cx: &mut Context<Self>,
    ) {
        if in_the_file.is_empty() {
            return;
        }
        self.saving.secrets_only_in_the_file = self
            .requests
            .iter()
            .filter(|request| in_the_file.contains(&request.id))
            .filter(|request| {
                !self
                    .saving
                    .keeps(request.id, request_secret(request).as_ref())
            })
            .map(|request| request.id)
            .collect();
        self.persist_collections(cx);
    }

    /// The secrets the keychain does not hold as they are, an empty one for each that
    /// it holds and that is gone from its request, or whose request is gone.
    fn changed_secrets(&self) -> Vec<(RequestId, RequestSecret)> {
        let current: std::collections::HashMap<RequestId, RequestSecret> = self
            .requests
            .iter()
            .filter_map(|request| Some((request.id, request_secret(request)?)))
            .collect();
        let gone = self
            .saving
            .stored_secrets
            .keys()
            .filter(|id| !current.contains_key(id))
            .map(|id| (*id, RequestSecret::default()))
            .collect::<Vec<_>>();
        current
            .into_iter()
            .filter(|(id, secret)| !self.saving.keeps(*id, Some(secret)))
            .chain(gone)
            .collect()
    }

    /// One at a time, so that two values of one secret cannot land in the wrong
    /// order.
    fn write_changed_secrets(&mut self, cx: &mut Context<Self>) {
        self.saving.secrets_to_write = self.changed_secrets().into();
        if self.saving.secrets_to_write.is_empty() || self.saving.writing_secrets {
            return;
        }
        self.saving.writing_secrets = true;
        cx.spawn(async move |this, cx| {
            while let Ok(Some((id, secret, write))) =
                this.update(cx, |store, cx| store.start_next_secret(cx))
            {
                if write.await.log_err().is_none() {
                    continue;
                }
                this.update(cx, |store, cx| {
                    match secret.1.is_empty() {
                        true => store.saving.stored_secrets.remove(&id),
                        false => store.saving.stored_secrets.insert(id, Kept::This(secret)),
                    };
                    let is_the_current_one = store
                        .requests
                        .iter()
                        .find(|request| request.id == id)
                        .is_none_or(|request| {
                            store.saving.keeps(id, request_secret(request).as_ref())
                        });
                    if is_the_current_one && store.saving.secrets_only_in_the_file.remove(&id) {
                        store.persist_collections(cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    fn start_next_secret(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(RequestId, RequestSecret, Task<Result<()>>)> {
        let writer = self.saving.writer()?;
        while let Some((id, secret)) = self.saving.secrets_to_write.pop_front() {
            let wanted = (!secret.1.is_empty()).then_some(&secret);
            if self.saving.keeps(id, wanted) {
                continue;
            }
            // Not known until the write ends: a secret put back to what it was
            // meanwhile has to be written again, and one that is cleared has to go.
            self.saving.stored_secrets.insert(id, Kept::OneOrAnother);
            let write = writer.write_secret(request_credentials_url(id), secret.clone(), cx);
            return Some((id, secret, write));
        }
        self.saving.writing_secrets = false;
        None
    }

    /// Changes how the tree is ordered, and remembers it for the next session.
    pub fn set_tree_order(&mut self, order: TreeOrder, cx: &mut Context<Self>) {
        if self.tree_order == order {
            return;
        }
        self.tree_order = order;
        cx.emit(ApiClientStoreEvent::TreeChanged);
        self.persist_collections(cx);
        cx.notify();
    }

    // ----- Collections -----

    pub fn create_collection(&mut self, name: String, cx: &mut Context<Self>) -> CollectionId {
        let mut collection = Collection::new(name);
        collection.order = self.next_collection_order();
        let id = collection.id;
        self.collections.push(collection);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        id
    }

    fn next_collection_order(&self) -> i64 {
        self.collections
            .iter()
            .map(|collection| collection.order)
            .max()
            .map_or(0, |order| order + 1)
    }

    /// Reorders `collection_id` among all top-level collections by swapping
    /// order with the neighbor in `direction` (-1 up, +1 down). No-op at the
    /// boundary. Mirrors `reorder_folder`/`reorder_request`, but collections
    /// have no `parent_id` to scope siblings by -- the whole list is one
    /// sibling group.
    pub fn reorder_collection(
        &mut self,
        collection_id: CollectionId,
        direction: i64,
        cx: &mut Context<Self>,
    ) {
        let Some(order) = self
            .collections
            .iter()
            .find(|collection| collection.id == collection_id)
            .map(|collection| collection.order)
        else {
            return;
        };
        let mut siblings: Vec<(CollectionId, i64)> = self
            .collections
            .iter()
            .map(|collection| (collection.id, collection.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == collection_id) else {
            return;
        };
        let target = position as i64 + direction;
        if target < 0 || target as usize >= siblings.len() {
            return;
        }
        let (neighbor_id, neighbor_order) = siblings[target as usize];
        for collection in self.collections.iter_mut() {
            if collection.id == collection_id {
                collection.order = neighbor_order;
            } else if collection.id == neighbor_id {
                collection.order = order;
            }
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Moves `collection_id` to sit immediately before/after `anchor_id`
    /// among the top-level collections. Mirrors `reposition_item`'s
    /// insert-among-siblings shape, but for the flat collection list rather
    /// than folder/request `TreeItemRef`s.
    pub fn reposition_collection(
        &mut self,
        collection_id: CollectionId,
        anchor_id: CollectionId,
        position: RelativePosition,
        cx: &mut Context<Self>,
    ) -> bool {
        if collection_id == anchor_id {
            return false;
        }
        let mut siblings: Vec<(CollectionId, i64)> = self
            .collections
            .iter()
            .map(|collection| (collection.id, collection.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(item_index) = siblings.iter().position(|(id, _)| *id == collection_id) else {
            return false;
        };
        let (item, _) = siblings.remove(item_index);
        let Some(anchor_index) = siblings.iter().position(|(id, _)| *id == anchor_id) else {
            return false;
        };
        let insert_at = match position {
            RelativePosition::Before => anchor_index,
            RelativePosition::After => anchor_index + 1,
        };
        siblings.insert(insert_at, (item, 0));

        for (index, (id, _)) in siblings.into_iter().enumerate() {
            if let Some(collection) = self.collections.iter_mut().find(|c| c.id == id) {
                collection.order = index as i64;
            }
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    pub fn rename_collection(&mut self, id: CollectionId, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(collection) = self.collections.iter_mut().find(|c| c.id == id) else {
            return;
        };
        collection.name = trimmed.to_string();
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Mutates a collection's variable list -- the counterpart of
    /// `update_environment` for `pm.collectionVariables.set()` write-backs
    /// from a pre-request/test script.
    pub fn update_collection(
        &mut self,
        id: CollectionId,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Collection),
    ) {
        let Some(collection) = self.collections.iter_mut().find(|c| c.id == id) else {
            return;
        };
        update(collection);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Removes a collection only when it holds no folders and no requests, so
    /// a delete never silently destroys saved requests. Returns whether it ran.
    pub fn delete_collection(&mut self, id: CollectionId, cx: &mut Context<Self>) -> bool {
        let is_empty = !self.folders.iter().any(|f| f.collection_id == id)
            && !self.requests.iter().any(|r| r.collection_id == id);
        if !is_empty || !self.collections.iter().any(|c| c.id == id) {
            return false;
        }
        self.collections.retain(|c| c.id != id);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    /// How much a collection holds, so a reader can be told what deleting it
    /// takes with it.
    pub fn collection_contents(&self, id: CollectionId) -> (usize, usize) {
        let folders = self
            .folders
            .iter()
            .filter(|folder| folder.collection_id == id)
            .count();
        let requests = self
            .requests
            .iter()
            .filter(|request| request.collection_id == id)
            .count();
        (folders, requests)
    }

    /// Removes a collection with everything inside it. The guarded
    /// [`Self::delete_collection`] is for a collection already known to be
    /// empty; this is what a reader asking to delete a full one means.
    pub fn delete_collection_with_contents(
        &mut self,
        id: CollectionId,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .collections
            .iter()
            .any(|collection| collection.id == id)
        {
            return false;
        }
        self.requests.retain(|request| request.collection_id != id);
        self.folders.retain(|folder| folder.collection_id != id);
        self.collections.retain(|collection| collection.id != id);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    // ----- Folder tree helpers (mirror db_client_ui::store's) -----

    pub fn folder_depth(&self, folder_id: FolderId) -> usize {
        let mut depth = 0;
        let mut current = Some(folder_id);
        let mut visited = std::collections::HashSet::new();
        while let Some(id) = current {
            if !visited.insert(id) {
                break;
            }
            let Some(folder) = self.folders.iter().find(|f| f.id == id) else {
                break;
            };
            depth += 1;
            current = folder.parent_id;
        }
        depth
    }

    fn subtree_height(&self, folder_id: FolderId) -> usize {
        let children: Vec<FolderId> = self
            .folders
            .iter()
            .filter(|f| f.parent_id == Some(folder_id))
            .map(|f| f.id)
            .collect();
        1 + children
            .into_iter()
            .map(|child| self.subtree_height(child))
            .max()
            .unwrap_or(0)
    }

    fn is_descendant_of(&self, folder_id: FolderId, ancestor: FolderId) -> bool {
        let mut current = Some(folder_id);
        let mut visited = std::collections::HashSet::new();
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            if !visited.insert(id) {
                break;
            }
            current = self
                .folders
                .iter()
                .find(|f| f.id == id)
                .and_then(|f| f.parent_id);
        }
        false
    }

    pub fn next_order_in(&self, collection_id: CollectionId, parent_id: Option<FolderId>) -> i64 {
        let max_folder = self
            .folders
            .iter()
            .filter(|f| f.collection_id == collection_id && f.parent_id == parent_id)
            .map(|f| f.order)
            .max();
        let max_request = self
            .requests
            .iter()
            .filter(|r| r.collection_id == collection_id && r.folder_id == parent_id)
            .map(|r| r.order)
            .max();
        max_folder.max(max_request).map_or(0, |order| order + 1)
    }

    pub fn create_folder(
        &mut self,
        collection_id: CollectionId,
        name: String,
        parent_id: Option<FolderId>,
        cx: &mut Context<Self>,
    ) -> Option<FolderId> {
        if let Some(parent) = parent_id {
            if self.folder_depth(parent) >= MAX_FOLDER_DEPTH {
                return None;
            }
        }
        let order = self.next_order_in(collection_id, parent_id);
        let folder = Folder::new(collection_id, name, parent_id, order);
        let id = folder.id;
        self.folders.push(folder);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        Some(id)
    }

    pub fn rename_folder(&mut self, id: FolderId, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
            return;
        };
        folder.name = trimmed.to_string();
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    pub fn folder_is_empty(&self, id: FolderId) -> bool {
        !self.folders.iter().any(|f| f.parent_id == Some(id))
            && !self.requests.iter().any(|r| r.folder_id == Some(id))
    }

    /// Removes a folder only when it is empty. Returns false and changes
    /// nothing for a missing or non-empty folder.
    pub fn delete_folder(&mut self, id: FolderId, cx: &mut Context<Self>) -> bool {
        if !self.folders.iter().any(|f| f.id == id) || !self.folder_is_empty(id) {
            return false;
        }
        self.folders.retain(|f| f.id != id);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    /// How much a folder holds, counting nested folders and every request under
    /// them, so deleting it can say what goes.
    pub fn folder_contents(&self, id: FolderId) -> (usize, usize) {
        let descendants = self.folder_and_descendants(id);
        let folders = descendants.len() - 1;
        let requests = self
            .requests
            .iter()
            .filter(|request| {
                request
                    .folder_id
                    .is_some_and(|folder_id| descendants.contains(&folder_id))
            })
            .count();
        (folders, requests)
    }

    fn folder_and_descendants(&self, id: FolderId) -> Vec<FolderId> {
        let mut collected = vec![id];
        let mut index = 0;
        while index < collected.len() {
            let current = collected[index];
            for folder in &self.folders {
                if folder.parent_id == Some(current) && !collected.contains(&folder.id) {
                    collected.push(folder.id);
                }
            }
            index += 1;
        }
        collected
    }

    /// Removes a folder with everything inside it, nested folders included.
    pub fn delete_folder_with_contents(&mut self, id: FolderId, cx: &mut Context<Self>) -> bool {
        if !self.folders.iter().any(|folder| folder.id == id) {
            return false;
        }
        let doomed = self.folder_and_descendants(id);
        self.requests.retain(|request| {
            !request
                .folder_id
                .is_some_and(|folder_id| doomed.contains(&folder_id))
        });
        self.folders.retain(|folder| !doomed.contains(&folder.id));
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    pub fn create_request(
        &mut self,
        collection_id: CollectionId,
        name: String,
        folder_id: Option<FolderId>,
        cx: &mut Context<Self>,
    ) -> RequestId {
        let order = self.next_order_in(collection_id, folder_id);
        let mut request = Request::new(collection_id, name);
        request.folder_id = folder_id;
        request.order = order;
        let id = request.id;
        self.requests.push(request);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        id
    }

    pub fn delete_request(&mut self, id: RequestId, cx: &mut Context<Self>) {
        self.requests.retain(|r| r.id != id);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Clones `id` into a new request in the same collection/folder, right
    /// after the original in sibling order, with every field copied
    /// (headers, body, auth, scripts) except its id and name -- mirrors how
    /// `create_request` assigns a fresh id/order, but starts from an existing
    /// request instead of a blank one.
    pub fn duplicate_request(
        &mut self,
        id: RequestId,
        cx: &mut Context<Self>,
    ) -> Option<RequestId> {
        let source = self.requests.iter().find(|r| r.id == id)?.clone();
        let order = self.next_order_in(source.collection_id, source.folder_id);
        let mut duplicate = source.clone();
        duplicate.id = RequestId::new_v4();
        duplicate.name = format!("Copy of {}", source.name);
        duplicate.order = order;
        let new_id = duplicate.id;
        self.requests.push(duplicate);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        Some(new_id)
    }

    pub fn rename_request(&mut self, id: RequestId, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(request) = self.requests.iter_mut().find(|r| r.id == id) else {
            return;
        };
        request.name = trimmed.to_string();
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Marks a request as on its way out, or takes the mark off again.
    ///
    /// The request keeps working: the mark is about which request somebody
    /// should reach for next time, not about whether this one still sends.
    pub fn set_request_deprecated(
        &mut self,
        id: RequestId,
        deprecated: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.requests.iter_mut().find(|r| r.id == id) else {
            return;
        };
        if request.deprecated == deprecated {
            return;
        }
        request.deprecated = deprecated;
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Marks `id` and everything under it, folders and requests alike.
    ///
    /// A folder is a statement about what it holds, so marking one has to
    /// reach the whole subtree; leaving the requests alone would put a
    /// struck-through folder above rows that say they are current.
    pub fn set_folder_deprecated(
        &mut self,
        id: FolderId,
        deprecated: bool,
        cx: &mut Context<Self>,
    ) {
        let subtree = self.folder_subtree(id);
        let mut changed = false;

        for folder in self
            .folders
            .iter_mut()
            .filter(|folder| subtree.contains(&folder.id))
        {
            changed |= folder.deprecated != deprecated;
            folder.deprecated = deprecated;
        }
        for request in self.requests.iter_mut().filter(|request| {
            request
                .folder_id
                .is_some_and(|folder_id| subtree.contains(&folder_id))
        }) {
            changed |= request.deprecated != deprecated;
            request.deprecated = deprecated;
        }

        if !changed {
            return;
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Marks `id` and everything in it: its folders, however deep, and its
    /// requests, including the ones that sit in no folder at all.
    ///
    /// A collection is the outermost folder of this panel, so the row a reader
    /// right-clicks at the top level is this one.
    pub fn set_collection_deprecated(
        &mut self,
        id: CollectionId,
        deprecated: bool,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;

        if let Some(collection) = self.collections.iter_mut().find(|c| c.id == id) {
            changed |= collection.deprecated != deprecated;
            collection.deprecated = deprecated;
        } else {
            return;
        }
        for folder in self
            .folders
            .iter_mut()
            .filter(|folder| folder.collection_id == id)
        {
            changed |= folder.deprecated != deprecated;
            folder.deprecated = deprecated;
        }
        for request in self
            .requests
            .iter_mut()
            .filter(|request| request.collection_id == id)
        {
            changed |= request.deprecated != deprecated;
            request.deprecated = deprecated;
        }

        if !changed {
            return;
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// `id` together with every folder below it.
    fn folder_subtree(&self, id: FolderId) -> HashSet<FolderId> {
        let mut subtree = HashSet::from_iter([id]);
        // The tree is stored as parent links, so a pass that adds nothing is
        // the only way to know the whole subtree has been reached. A cycle in
        // the stored data cannot make this run forever: a pass only ever adds.
        loop {
            let found: Vec<FolderId> = self
                .folders
                .iter()
                .filter(|folder| {
                    folder
                        .parent_id
                        .is_some_and(|parent| subtree.contains(&parent))
                })
                .map(|folder| folder.id)
                .collect();
            let before = subtree.len();
            subtree.extend(found);
            if subtree.len() == before {
                return subtree;
            }
        }
    }

    pub fn update_request(
        &mut self,
        id: RequestId,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Request),
    ) {
        let Some(request) = self.requests.iter_mut().find(|r| r.id == id) else {
            return;
        };
        update(request);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Reorders `folder_id` among its sibling folders by swapping order with
    /// the neighbor in `direction` (-1 up, +1 down). No-op at the boundary.
    pub fn reorder_folder(&mut self, folder_id: FolderId, direction: i64, cx: &mut Context<Self>) {
        let Some((collection_id, parent, order)) = self
            .folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| (f.collection_id, f.parent_id, f.order))
        else {
            return;
        };
        let mut siblings: Vec<(FolderId, i64)> = self
            .folders
            .iter()
            .filter(|f| f.collection_id == collection_id && f.parent_id == parent)
            .map(|f| (f.id, f.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == folder_id) else {
            return;
        };
        let target = position as i64 + direction;
        if target < 0 || target as usize >= siblings.len() {
            return;
        }
        let (neighbor_id, neighbor_order) = siblings[target as usize];
        for folder in self.folders.iter_mut() {
            if folder.id == folder_id {
                folder.order = neighbor_order;
            } else if folder.id == neighbor_id {
                folder.order = order;
            }
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Reorders `request_id` among its sibling requests by swapping order with
    /// the neighbor in `direction` (-1 up, +1 down). No-op at the boundary.
    pub fn reorder_request(
        &mut self,
        request_id: RequestId,
        direction: i64,
        cx: &mut Context<Self>,
    ) {
        let Some((collection_id, parent, order)) = self
            .requests
            .iter()
            .find(|r| r.id == request_id)
            .map(|r| (r.collection_id, r.folder_id, r.order))
        else {
            return;
        };
        let mut siblings: Vec<(RequestId, i64)> = self
            .requests
            .iter()
            .filter(|r| r.collection_id == collection_id && r.folder_id == parent)
            .map(|r| (r.id, r.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == request_id) else {
            return;
        };
        let target = position as i64 + direction;
        if target < 0 || target as usize >= siblings.len() {
            return;
        }
        let (neighbor_id, neighbor_order) = siblings[target as usize];
        for request in self.requests.iter_mut() {
            if request.id == request_id {
                request.order = neighbor_order;
            } else if request.id == neighbor_id {
                request.order = order;
            }
        }
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }

    fn tree_item_parent(&self, item: TreeItemRef) -> Option<(CollectionId, Option<FolderId>)> {
        match item {
            TreeItemRef::Folder(id) => self
                .folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| (f.collection_id, f.parent_id)),
            TreeItemRef::Request(id) => self
                .requests
                .iter()
                .find(|r| r.id == id)
                .map(|r| (r.collection_id, r.folder_id)),
        }
    }

    fn combined_siblings(
        &self,
        collection_id: CollectionId,
        parent_id: Option<FolderId>,
    ) -> Vec<TreeItemRef> {
        let mut siblings: Vec<(TreeItemRef, i64)> = self
            .folders
            .iter()
            .filter(|f| f.collection_id == collection_id && f.parent_id == parent_id)
            .map(|f| (TreeItemRef::Folder(f.id), f.order))
            .chain(
                self.requests
                    .iter()
                    .filter(|r| r.collection_id == collection_id && r.folder_id == parent_id)
                    .map(|r| (TreeItemRef::Request(r.id), r.order)),
            )
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        siblings.into_iter().map(|(item, _)| item).collect()
    }

    fn set_tree_item_order(&mut self, item: TreeItemRef, parent_id: Option<FolderId>, order: i64) {
        match item {
            TreeItemRef::Folder(id) => {
                if let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) {
                    folder.parent_id = parent_id;
                    folder.order = order;
                }
            }
            TreeItemRef::Request(id) => {
                if let Some(request) = self.requests.iter_mut().find(|r| r.id == id) {
                    request.folder_id = parent_id;
                    request.order = order;
                }
            }
        }
    }

    /// Moves `item` to sit immediately `position` (before/after) `anchor`
    /// among `anchor`'s siblings, reparenting `item` under `anchor`'s parent
    /// if it wasn't already there. Rejects moves that would create a cycle,
    /// push a folder subtree past `MAX_FOLDER_DEPTH`, or cross collections
    /// (a request/folder always stays inside its own collection in Phase 1).
    /// Mirrors `db_client_ui::store::DatabaseStore::reposition_item`.
    pub fn reposition_item(
        &mut self,
        item: TreeItemRef,
        anchor: TreeItemRef,
        position: RelativePosition,
        cx: &mut Context<Self>,
    ) -> bool {
        if item == anchor {
            return false;
        }
        let Some((item_collection, _)) = self.tree_item_parent(item) else {
            return false;
        };
        let Some((target_collection, target_parent)) = self.tree_item_parent(anchor) else {
            return false;
        };
        if item_collection != target_collection {
            return false;
        }
        if let TreeItemRef::Folder(item_id) = item {
            if let Some(parent) = target_parent {
                if parent == item_id || self.is_descendant_of(parent, item_id) {
                    return false;
                }
                if self.folder_depth(parent) + self.subtree_height(item_id) > MAX_FOLDER_DEPTH {
                    return false;
                }
            } else if self.subtree_height(item_id) > MAX_FOLDER_DEPTH {
                return false;
            }
        }

        let mut siblings = self.combined_siblings(target_collection, target_parent);
        siblings.retain(|sibling| *sibling != item);
        let Some(anchor_index) = siblings.iter().position(|sibling| *sibling == anchor) else {
            return false;
        };
        let insert_at = match position {
            RelativePosition::Before => anchor_index,
            RelativePosition::After => anchor_index + 1,
        };
        siblings.insert(insert_at, item);

        for (index, sibling) in siblings.into_iter().enumerate() {
            self.set_tree_item_order(sibling, target_parent, index as i64);
        }

        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    /// Reparents `item` to be the last child of `folder_id`, for a drop
    /// directly onto a folder row (as opposed to `reposition_item`, which
    /// needs a sibling to anchor against and so can't target an empty
    /// folder). Rejects the same cases `reposition_item` does: a folder
    /// dropped into its own subtree, exceeding `MAX_FOLDER_DEPTH`, or a
    /// cross-collection move. Mirrors
    /// `db_client_ui::store::DatabaseStore::move_folder`/`move_connection_to_folder`.
    pub fn move_item_into_folder(
        &mut self,
        item: TreeItemRef,
        folder_id: FolderId,
        cx: &mut Context<Self>,
    ) -> bool {
        if item == TreeItemRef::Folder(folder_id) {
            return false;
        }
        let Some((item_collection, _)) = self.tree_item_parent(item) else {
            return false;
        };
        let Some(target_collection) = self
            .folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| f.collection_id)
        else {
            return false;
        };
        if item_collection != target_collection {
            return false;
        }
        if let TreeItemRef::Folder(item_id) = item {
            if folder_id == item_id || self.is_descendant_of(folder_id, item_id) {
                return false;
            }
            if self.folder_depth(folder_id) + self.subtree_height(item_id) > MAX_FOLDER_DEPTH {
                return false;
            }
        }

        let siblings = self.combined_siblings(target_collection, Some(folder_id));
        let order = siblings.len() as i64;
        self.set_tree_item_order(item, Some(folder_id), order);

        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
        true
    }

    // ----- Environments -----

    pub fn create_environment(&mut self, name: String, cx: &mut Context<Self>) -> EnvironmentId {
        let environment = Environment::new(name);
        let id = environment.id;
        self.environments.push(environment);
        cx.emit(ApiClientStoreEvent::EnvironmentsChanged);
        cx.notify();
        self.persist_environments(cx);
        id
    }

    pub fn delete_environment(&mut self, id: EnvironmentId, cx: &mut Context<Self>) {
        self.environments.retain(|e| e.id != id);
        if self.active_environment_id == Some(id) {
            self.active_environment_id = None;
        }
        // A request pinned to an environment that is gone is pinned to nothing,
        // and one that was sent to it has nowhere to be sent: both are dropped
        // rather than left pointing at a name that no longer exists.
        let mut requests_repinned = false;
        for request in &mut self.requests {
            let pinned = request.pinned_environments();
            let left = pinned
                .iter()
                .copied()
                .filter(|pinned| *pinned != id)
                .collect::<Vec<_>>();
            if left.len() != pinned.len() {
                request.pin_to_environments(left);
                requests_repinned = true;
            }
            if request.chosen_environment() == Some(id) {
                request.choose_environment(None);
                requests_repinned = true;
            }
            if request.compared_with() == Some(id) {
                request.compare_with(None);
                requests_repinned = true;
            }
        }
        cx.emit(ApiClientStoreEvent::EnvironmentsChanged);
        cx.notify();
        self.persist_environments(cx);
        if requests_repinned {
            self.persist_collections(cx);
        }
    }

    pub fn set_active_environment(&mut self, id: Option<EnvironmentId>, cx: &mut Context<Self>) {
        self.active_environment_id = id;
        cx.emit(ApiClientStoreEvent::EnvironmentsChanged);
        cx.notify();
    }

    pub fn active_environment(&self) -> Option<&Environment> {
        self.active_environment_id
            .and_then(|id| self.environments.iter().find(|e| e.id == id))
    }

    pub fn environment_by_id(&self, id: EnvironmentId) -> Option<&Environment> {
        self.environments
            .iter()
            .find(|environment| environment.id == id)
    }

    /// The environment a request's variables actually resolve against:
    /// its own pinned environment when it has one, falling back to
    /// whichever environment is currently active store-wide.
    pub fn effective_environment_for(&self, request: &Request) -> Option<&Environment> {
        // What the reader chose for this request, and the active environment
        // otherwise. A pinned environment is one the picker keeps at hand, not
        // one anything is sent to.
        request
            .chosen_environment()
            .and_then(|id| self.environment_by_id(id))
            .or_else(|| self.active_environment())
    }

    /// Sends this request to `environment_id` from now on, or back to whichever
    /// environment is active when given `None`. Leaves its pins alone.
    pub fn choose_request_environment(
        &mut self,
        request_id: RequestId,
        environment_id: Option<EnvironmentId>,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.requests.iter_mut().find(|r| r.id == request_id) else {
            return;
        };
        request.choose_environment(environment_id);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Asks for the next send of this request to be compared against
    /// `environment_id`, or for no comparison when given `None`. Nothing is
    /// sent here: the comparison waits for Send.
    pub fn set_request_comparison_environment(
        &mut self,
        request_id: RequestId,
        environment_id: Option<EnvironmentId>,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.requests.iter_mut().find(|r| r.id == request_id) else {
            return;
        };
        request.compare_with(environment_id);
        cx.notify();
        self.persist_collections(cx);
    }

    /// The files this request's body sends, to be read before `what_to_send` is
    /// asked for them -- reading them here would be a disk read on the thread
    /// that draws the window.
    pub fn files_to_send(&self, request_id: RequestId) -> Vec<std::path::PathBuf> {
        let Some(request) = self.requests.iter().find(|r| r.id == request_id) else {
            return Vec::new();
        };
        api_client::files_a_body_needs(&request.body)
    }

    /// What it takes to send this request against one environment: the client
    /// and the request with every `{{token}}` in it resolved. Handed out rather
    /// than sent here, so whoever asked can await it in their own window.
    ///
    /// `files` is what [`Self::files_to_send`] named, already read.
    pub fn what_to_send(
        &self,
        request_id: RequestId,
        environment_id: EnvironmentId,
        files: &api_client::FilesForABody,
    ) -> Option<(reqwest::Client, api_client::ResolvedRequest)> {
        // An environment that has been deleted is not one to send against: the
        // request would go out resolved against nothing at all and come back
        // labelled with a name that no longer exists.
        self.environment_by_id(environment_id)?;
        let request = self.requests.iter().find(|r| r.id == request_id)?;
        let context = self.variable_context_for_environment(request, environment_id);
        let dynamic = api_client::SystemDynamicVariableSource;
        let resolve = |text: &str| {
            api_client::resolve(text, &context, &dynamic, api_client::ResolveMode::ForSend)
        };
        Some((
            self.http_client.clone(),
            api_client::build_resolved_request_with_files(request, &resolve, files),
        ))
    }

    /// Adds or removes one pinned environment, leaving the rest alone. Several
    /// are what comparing across environments works from.
    pub fn toggle_request_pinned_environment(
        &mut self,
        request_id: RequestId,
        environment_id: EnvironmentId,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.requests.iter_mut().find(|r| r.id == request_id) else {
            return;
        };
        request.toggle_pinned_environment(environment_id);
        cx.notify();
        self.persist_collections(cx);
    }

    /// Every environment a request is pinned to, resolved to the environments
    /// themselves and skipping any that have since been deleted.
    pub fn pinned_environments_for(&self, request_id: RequestId) -> Vec<Environment> {
        let Some(request) = self.requests.iter().find(|r| r.id == request_id) else {
            return Vec::new();
        };
        request
            .pinned_environments()
            .into_iter()
            .filter_map(|id| self.environment_by_id(id).cloned())
            .collect()
    }

    /// Mutates an environment's variable list (add/edit/remove/reorder — the
    /// caller decides via `update`), then persists. Pass `None` for the
    /// global environment.
    pub fn update_environment(
        &mut self,
        id: Option<EnvironmentId>,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Environment),
    ) {
        let environment = match id {
            None => &mut self.global_environment,
            Some(id) => {
                let Some(environment) = self.environments.iter_mut().find(|e| e.id == id) else {
                    return;
                };
                environment
            }
        };
        update(environment);
        cx.emit(ApiClientStoreEvent::EnvironmentsChanged);
        cx.notify();
        self.persist_environments(cx);
    }

    // ----- History -----

    /// Appends a history entry and evicts the oldest ones past
    /// `MAX_HISTORY_ENTRIES`, newest-first in `self.history`. Any
    /// `history_details` entry whose owning `HistoryEntry` was just evicted
    /// is dropped along with it, so the detail map never outlives the entry
    /// it belongs to.
    pub fn record_history_entry(&mut self, entry: HistoryEntry, cx: &mut Context<Self>) {
        self.history.insert(0, entry);
        self.history.truncate(MAX_HISTORY_ENTRIES);
        let live_ids: std::collections::HashSet<Uuid> =
            self.history.iter().map(|entry| entry.id).collect();
        self.history_details.retain(|id, _| live_ids.contains(id));
        self.history_body_sizes
            .retain(|(id, _)| live_ids.contains(id));
        cx.emit(ApiClientStoreEvent::HistoryChanged);
        cx.notify();
        self.persist_history(cx);
    }

    /// Records the full request/response detail behind a history entry --
    /// see `HistoryExchangeDetail`. Called alongside `record_history_entry`
    /// for the entry it belongs to; a stale or unknown `entry_id` is simply
    /// never looked up, so there is nothing to guard against here.
    pub fn record_history_detail(&mut self, entry_id: Uuid, detail: HistoryExchangeDetail) {
        self.history_body_sizes.retain(|(id, _)| *id != entry_id);
        self.history_body_sizes
            .push_back((entry_id, detail.body_bytes()));
        self.history_details.insert(entry_id, detail);

        let mut held: usize = self.history_body_sizes.iter().map(|(_, size)| size).sum();
        while held > self.max_history_body_bytes
            && let Some((oldest, size)) = self.history_body_sizes.pop_front()
        {
            held -= size;
            if size > 0
                && let Some(detail) = self.history_details.get_mut(&oldest)
            {
                detail.drop_bodies();
            }
        }
    }

    /// The full exchange behind a history entry, if it is still recent
    /// enough to have one -- `None` both for an entry that predates this
    /// session (loaded from disk without detail) and for one evicted past
    /// `MAX_HISTORY_ENTRIES`.
    pub fn history_detail(&self, entry_id: Uuid) -> Option<&HistoryExchangeDetail> {
        self.history_details.get(&entry_id)
    }

    pub fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.history.clear();
        self.history_details.clear();
        self.history_body_sizes.clear();
        cx.emit(ApiClientStoreEvent::HistoryChanged);
        cx.notify();
        self.persist_history(cx);
    }

    /// Builds the `{{token}}` resolution context for `request`: its own
    /// collection's variables, the active environment (if any), and the
    /// global environment -- the exact precedence
    /// `variable_resolution::VariableContext` documents.
    pub fn variable_context_for(&self, request: &Request) -> api_client::VariableContext<'_> {
        api_client::VariableContext {
            environment: self.effective_environment_for(request),
            collection: self
                .collections
                .iter()
                .find(|c| c.id == request.collection_id),
            global: &self.global_environment,
        }
    }

    /// Same as `variable_context_for`, but resolves against an explicitly
    /// chosen environment instead of the request's pinned/active one --
    /// used by the response-diff tab's "compare against another
    /// environment" mode, where the user picks a one-off environment for a
    /// single comparison request without changing what the request would
    /// normally resolve against.
    pub fn variable_context_for_environment(
        &self,
        request: &Request,
        environment_id: EnvironmentId,
    ) -> api_client::VariableContext<'_> {
        api_client::VariableContext {
            environment: self.environment_by_id(environment_id),
            collection: self
                .collections
                .iter()
                .find(|c| c.id == request.collection_id),
            global: &self.global_environment,
        }
    }

    /// Adds a whole imported collection (its folders and requests included)
    /// as brand-new tree entries. Used by both the cURL-paste importer
    /// (a synthetic one-request collection) and the Postman Collection v2.1
    /// importer (a full folder/request tree).
    pub fn import_collection(
        &mut self,
        collection: Collection,
        folders: Vec<Folder>,
        requests: Vec<Request>,
        cx: &mut Context<Self>,
    ) {
        self.collections.push(collection);
        self.folders.extend(folders);
        self.requests.extend(requests);
        cx.emit(ApiClientStoreEvent::TreeChanged);
        cx.notify();
        self.persist_collections(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saving::test_support::RecordedSaves;
    use crate::saving::{SAVE_AFTER, SAVE_WITHIN};
    use gpui::{AppContext as _, TestAppContext};

    fn new_store(cx: &mut TestAppContext) -> Entity<ApiClientStore> {
        cx.new(|cx| ApiClientStore::new(cx))
    }

    /// A store with one saved request, everything it would write to disk
    /// recorded, and nothing left to write.
    fn saving_store(
        cx: &mut TestAppContext,
    ) -> (Entity<ApiClientStore>, RequestId, Arc<RecordedSaves>) {
        let store = new_store(cx);
        let saves = Arc::new(RecordedSaves::default());
        let request_id = store.update(cx, |store, cx| {
            let collection_id = store.create_collection("A".into(), cx);
            let request_id = store.create_request(collection_id, "Get users".into(), None, cx);
            store.save_to(saves.clone());
            request_id
        });
        (store, request_id, saves)
    }

    fn type_url(
        store: &Entity<ApiClientStore>,
        request_id: RequestId,
        url: &str,
        cx: &mut TestAppContext,
    ) {
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| request.url = url.to_string());
        });
        cx.run_until_parked();
    }

    fn set_token(
        store: &Entity<ApiClientStore>,
        request_id: RequestId,
        token: &str,
        cx: &mut TestAppContext,
    ) {
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.auth = api_client::AuthConfig::Bearer {
                    token: token.to_string(),
                };
            });
        });
    }

    fn pause(length: std::time::Duration, cx: &mut TestAppContext) {
        cx.executor().advance_clock(length);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn typing_is_written_once_when_it_pauses(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        for length in 1..=20 {
            type_url(&store, request_id, &"u".repeat(length), cx);
            pause(SAVE_AFTER / 10, cx);
        }
        assert_eq!(saves.writes_of(StoreFile::Collections).len(), 0);

        pause(SAVE_AFTER, cx);
        let writes = saves.writes_of(StoreFile::Collections);
        assert_eq!(writes.len(), 1);
        assert!(writes[0].contains(&format!("\"{}\"", "u".repeat(20))));

        pause(SAVE_WITHIN * 2, cx);
        assert_eq!(
            saves.writes_of(StoreFile::Collections).len(),
            1,
            "nothing changed since, so nothing is written again"
        );
    }

    #[gpui::test]
    fn typing_that_never_pauses_is_still_written(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        let step = SAVE_AFTER / 2;
        let steps = (SAVE_WITHIN.as_millis() / step.as_millis()) as usize;
        for length in 1..=steps + 1 {
            type_url(&store, request_id, &"u".repeat(length), cx);
            pause(step, cx);
        }
        assert_eq!(saves.writes_of(StoreFile::Collections).len(), 1);
    }

    #[gpui::test]
    fn the_last_edit_survives_quitting(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        cx.executor().set_block_on_ticks(usize::MAX..=usize::MAX);
        type_url(&store, request_id, "https://last.example.com", cx);
        set_token(&store, request_id, "last-token", cx);
        store.update(cx, |store, cx| {
            store.create_environment("Last environment".into(), cx);
        });

        cx.update(|cx| cx.shutdown());

        let collections = saves.writes_of(StoreFile::Collections);
        assert!(
            collections
                .last()
                .expect("written")
                .contains("https://last.example.com")
        );
        assert!(
            !collections.last().expect("written").contains("last-token"),
            "a secret never goes into the file"
        );
        assert!(
            saves
                .writes_of(StoreFile::Environments)
                .last()
                .expect("written")
                .contains("Last environment")
        );
        assert_eq!(
            saves.secrets(),
            vec![(
                request_credentials_url(request_id),
                (String::new(), b"last-token".to_vec())
            )]
        );
    }

    #[gpui::test]
    fn a_write_that_failed_is_made_again(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        saves.fail_file_writes(true);
        type_url(&store, request_id, "https://kept.example.com", cx);
        pause(SAVE_AFTER, cx);
        assert!(saves.writes_of(StoreFile::Collections).is_empty());

        saves.fail_file_writes(false);
        store.update(cx, |store, cx| store.save_now(cx));
        cx.run_until_parked();
        assert!(saves.writes_of(StoreFile::Collections)[0].contains("https://kept.example.com"));
    }

    #[gpui::test]
    fn only_a_changed_secret_is_written(cx: &mut TestAppContext) {
        let (store, first, saves) = saving_store(cx);
        let second = store.update(cx, |store, cx| {
            let collection_id = store.collections[0].id;
            store.create_request(collection_id, "Second".into(), None, cx)
        });
        set_token(&store, first, "one", cx);
        set_token(&store, second, "two", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().len(), 2);

        type_url(&store, first, "https://example.com", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().len(), 2, "no secret changed");

        set_token(&store, second, "three", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(
            saves.secrets()[2..],
            [(
                request_credentials_url(second),
                (String::new(), b"three".to_vec())
            )]
        );
    }

    #[gpui::test]
    fn a_cleared_secret_and_that_of_a_deleted_request_are_taken_away(cx: &mut TestAppContext) {
        let (store, first, saves) = saving_store(cx);
        let second = store.update(cx, |store, cx| {
            let collection_id = store.collections[0].id;
            store.create_request(collection_id, "Second".into(), None, cx)
        });
        set_token(&store, first, "one", cx);
        set_token(&store, second, "two", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().len(), 2);

        set_token(&store, first, "", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(
            saves.secrets()[2..],
            [(request_credentials_url(first), RequestSecret::default())]
        );
        store.update(cx, |store, cx| store.delete_request(second, cx));
        pause(SAVE_AFTER, cx);
        assert_eq!(
            saves.secrets()[3..],
            [(request_credentials_url(second), RequestSecret::default())]
        );
        type_url(&store, first, "https://example.com", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().len(), 4, "and not a second time");
    }

    #[gpui::test]
    fn a_secret_cleared_while_it_is_written_or_after_that_failed_is_taken_away(
        cx: &mut TestAppContext,
    ) {
        let (store, request_id, saves) = saving_store(cx);
        set_token(&store, request_id, "one", cx);
        pause(SAVE_AFTER, cx);
        let nothing = (
            request_credentials_url(request_id),
            RequestSecret::default(),
        );

        // The keychain refuses the second value, so it still has the first.
        saves.refuse_secrets(true);
        set_token(&store, request_id, "two", cx);
        pause(SAVE_AFTER, cx);
        saves.refuse_secrets(false);
        set_token(&store, request_id, "", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().last(), Some(&nothing));

        let takes = SAVE_AFTER * 4;
        saves.take_for_a_secret(takes);
        set_token(&store, request_id, "three", cx);
        pause(SAVE_AFTER, cx);
        assert_eq!(
            saves
                .secrets()
                .last()
                .map(|(_, secret)| secret.1.as_slice()),
            Some(b"three".as_slice()),
            "it is being written"
        );
        set_token(&store, request_id, "", cx);
        pause(SAVE_AFTER, cx);
        pause(takes, cx);
        let written = saves.secrets();
        assert_eq!(written.last(), Some(&nothing), "{written:?}");
    }

    #[gpui::test]
    fn a_key_the_keychain_already_has_leaves_the_file_at_the_next_start(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.auth = api_client::AuthConfig::Jwt(api_client::JwtAuthConfig {
                    secret: "a key".into(),
                    ..Default::default()
                });
            });
            // As it is read at the start, after a session that ended between the two
            // writes.
            store
                .saving
                .stored_secrets
                .insert(request_id, Kept::This((String::new(), b"a key".to_vec())));
            let in_the_file = requests_with_a_plain_secret(&store.requests);
            assert_eq!(in_the_file.len(), 1);
            store.take_secrets_out_of_the_file(in_the_file, cx);
        });
        pause(SAVE_AFTER, cx);
        let written = saves.writes_of(StoreFile::Collections);
        assert!(!written.is_empty());
        assert!(
            written.iter().all(|file| !file.contains("a key")),
            "{written:?}"
        );
        assert!(saves.secrets().is_empty(), "it is there already");
    }

    #[gpui::test]
    fn a_key_changed_while_the_old_one_is_written_stays_in_the_file(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        let set_key = |key: &str, cx: &mut TestAppContext| {
            store.update(cx, |store, cx| {
                store.update_request(request_id, cx, |request| {
                    request.auth = api_client::AuthConfig::Jwt(api_client::JwtAuthConfig {
                        secret: key.into(),
                        ..Default::default()
                    });
                });
            });
        };
        set_key("first key", cx);
        store.update(cx, |store, cx| {
            let in_the_file = requests_with_a_plain_secret(&store.requests);
            store.take_secrets_out_of_the_file(in_the_file, cx);
        });
        let takes = SAVE_AFTER * 4;
        saves.take_for_a_secret(takes);
        pause(SAVE_AFTER, cx);
        assert_eq!(saves.secrets().len(), 1, "it is being written");

        set_key("second key", cx);
        saves.refuse_secrets(true);
        pause(SAVE_AFTER, cx);
        pause(takes, cx);
        pause(SAVE_AFTER, cx);
        let written = saves.writes_of(StoreFile::Collections);
        assert!(
            written
                .last()
                .is_some_and(|file| file.contains("second key")),
            "the keychain has only the first one: {written:?}"
        );
    }

    #[gpui::test]
    fn the_key_of_a_jwt_leaves_the_file_once_the_keychain_has_it(cx: &mut TestAppContext) {
        let (store, request_id, saves) = saving_store(cx);
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.auth = api_client::AuthConfig::Jwt(api_client::JwtAuthConfig {
                    secret: "a key".into(),
                    ..Default::default()
                });
            });
            let in_the_file = requests_with_a_plain_secret(&store.requests);
            store.take_secrets_out_of_the_file(in_the_file, cx);
        });
        pause(SAVE_AFTER, cx);
        let written = saves.writes_of(StoreFile::Collections);
        assert!(
            written.first().is_some_and(|file| file.contains("a key")),
            "it is nowhere else yet"
        );
        assert_eq!(
            saves.secrets(),
            [(
                request_credentials_url(request_id),
                (String::new(), b"a key".to_vec())
            )]
        );
        pause(SAVE_AFTER, cx);
        let written = saves.writes_of(StoreFile::Collections);
        assert!(written.len() > 1);
        assert!(
            written.last().is_some_and(|file| !file.contains("a key")),
            "{written:?}"
        );
    }

    fn detail_holding(bytes: usize) -> HistoryExchangeDetail {
        HistoryExchangeDetail {
            request: api_client::ResolvedRequest {
                method: "GET".into(),
                url: "https://api.example.com".into(),
                headers: Vec::new(),
                body: None,
            },
            outcome: HistoryExchangeOutcome::Success(crate::response_view::ResponseData {
                status: 200,
                status_text: "OK".into(),
                elapsed_ms: 1,
                size_bytes: bytes,
                headers: vec![("X-Kept".into(), "yes".into())],
                body: vec![b'x'; bytes],
                cookies: Vec::new(),
                timings: api_client::Timings::default(),
            }),
            environment_name: None,
            bodies_dropped: false,
        }
    }

    #[gpui::test]
    fn the_oldest_bodies_go_first_and_their_entries_stay(cx: &mut TestAppContext) {
        let store = new_store(cx);
        store.update(cx, |store, cx| {
            store.keep_history_bodies_within(100);
            let ids: Vec<Uuid> = (0..4)
                .map(|_| {
                    let entry = HistoryEntry::new(
                        RequestId::new_v4(),
                        "GET".into(),
                        "https://api.example.com".into(),
                        Some(200),
                        0,
                    );
                    let id = entry.id;
                    store.record_history_detail(id, detail_holding(40));
                    store.record_history_entry(entry, cx);
                    id
                })
                .collect();

            assert_eq!(store.history.len(), 4);
            let dropped: Vec<bool> = ids
                .iter()
                .map(|id| {
                    let detail = store
                        .history_detail(*id)
                        .expect("the entry keeps its detail");
                    let HistoryExchangeOutcome::Success(response) = &detail.outcome else {
                        panic!("recorded as a success");
                    };
                    assert_eq!(response.size_bytes, 40);
                    assert_eq!(response.headers.len(), 1);
                    assert_eq!(response.body.is_empty(), detail.bodies_dropped);
                    detail.bodies_dropped
                })
                .collect();
            assert_eq!(dropped, vec![true, true, false, false]);
        });
    }

    /// A collection is the outermost folder of this panel, and the row a reader
    /// right-clicks at the top level, so it takes the mark the same way -- down
    /// to the requests that sit in no folder at all.
    #[gpui::test]
    fn marking_a_collection_reaches_everything_in_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (collection, loose, foldered, elsewhere) = store.update(cx, |store, cx| {
            let collection = store.create_collection("Bot".into(), cx);
            let folder = store
                .create_folder(collection, "posts".into(), None, cx)
                .expect("folder");
            let other = store.create_collection("Kept".into(), cx);
            (
                collection,
                store.create_request(collection, "ping".into(), None, cx),
                store.create_request(collection, "publish".into(), Some(folder), cx),
                store.create_request(other, "current".into(), None, cx),
            )
        });

        store.update(cx, |store, cx| {
            store.set_collection_deprecated(collection, true, cx)
        });
        store.read_with(cx, |store, _| {
            assert!(
                store
                    .collections
                    .iter()
                    .find(|c| c.id == collection)
                    .is_some_and(|c| c.deprecated),
                "the collection itself carries the mark"
            );
            assert!(
                store.folders.iter().all(|folder| folder.deprecated),
                "so does the folder in it"
            );
            let marked: Vec<_> = store
                .requests
                .iter()
                .filter(|request| request.deprecated)
                .map(|request| request.id)
                .collect();
            assert!(
                marked.contains(&loose) && marked.contains(&foldered),
                "a request in the collection is on its way out whether or not \
                 it sits in a folder"
            );
            assert!(
                !marked.contains(&elsewhere),
                "another collection has nothing to do with this one"
            );
        });

        store.update(cx, |store, cx| {
            store.set_collection_deprecated(collection, false, cx)
        });
        store.read_with(cx, |store, _| {
            assert!(
                store.requests.iter().all(|request| !request.deprecated)
                    && store.folders.iter().all(|folder| !folder.deprecated),
                "taking the mark off reaches as far as putting it on"
            );
        });
    }

    /// Marking a folder is a statement about everything it holds, so it has to
    /// reach the requests and the folders below it, and taking the mark off
    /// has to reach just as far.
    #[gpui::test]
    fn marking_a_folder_reaches_everything_under_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (outer, inner, near, deep, elsewhere) = store.update(cx, |store, cx| {
            let collection = store.create_collection("Bot".into(), cx);
            let outer = store
                .create_folder(collection, "v1".into(), None, cx)
                .expect("folder");
            let inner = store
                .create_folder(collection, "posts".into(), Some(outer), cx)
                .expect("nested folder");
            let other = store
                .create_folder(collection, "v2".into(), None, cx)
                .expect("sibling folder");
            (
                outer,
                inner,
                store.create_request(collection, "list".into(), Some(outer), cx),
                store.create_request(collection, "publish".into(), Some(inner), cx),
                store.create_request(collection, "current".into(), Some(other), cx),
            )
        });

        let marked = |store: &ApiClientStore| {
            (
                store
                    .folders
                    .iter()
                    .filter(|folder| folder.deprecated)
                    .count(),
                store
                    .requests
                    .iter()
                    .filter(|request| request.deprecated)
                    .map(|request| request.id)
                    .collect::<Vec<_>>(),
            )
        };

        store.update(cx, |store, cx| store.set_folder_deprecated(outer, true, cx));
        store.read_with(cx, |store, _| {
            let (folders, requests) = marked(store);
            assert_eq!(
                folders, 2,
                "the folder it was asked about and the one in it"
            );
            assert!(
                requests.contains(&near) && requests.contains(&deep),
                "a request under the folder, however deep, is on its way out too"
            );
            assert!(
                !requests.contains(&elsewhere),
                "a request in another folder has nothing to do with this one"
            );
            assert!(
                store
                    .folders
                    .iter()
                    .find(|folder| folder.id == inner)
                    .is_some_and(|folder| folder.deprecated),
                "the folder inside is marked, not only the one clicked"
            );
        });

        store.update(cx, |store, cx| {
            store.set_folder_deprecated(outer, false, cx)
        });
        store.read_with(cx, |store, _| {
            let (folders, requests) = marked(store);
            assert_eq!(
                folders, 0,
                "taking the mark off reaches as far as putting it on"
            );
            assert!(requests.is_empty(), "and so do the requests under it");
        });
    }

    /// A reader deleting a full collection means the whole thing. The guarded
    /// call refuses a non-empty one, which is why the menu entry used to do
    /// nothing at all.
    #[gpui::test]
    fn deleting_a_collection_with_contents_takes_everything_in_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (doomed, kept) = store.update(cx, |store, cx| {
            let doomed = store.create_collection("Doomed".into(), cx);
            let folder = store
                .create_folder(doomed, "icons".into(), None, cx)
                .expect("folder");
            let nested = store
                .create_folder(doomed, "nested".into(), Some(folder), cx)
                .expect("nested folder");
            store.create_request(doomed, "one".into(), Some(folder), cx);
            store.create_request(doomed, "two".into(), Some(nested), cx);
            store.create_request(doomed, "root".into(), None, cx);

            let kept = store.create_collection("Kept".into(), cx);
            store.create_request(kept, "survivor".into(), None, cx);
            (doomed, kept)
        });

        store.read_with(cx, |store, _| {
            assert_eq!(store.collection_contents(doomed), (2, 3));
        });
        assert!(
            !store.update(cx, |store, cx| store.delete_collection(doomed, cx)),
            "the guarded call has to keep refusing a full collection"
        );

        assert!(store.update(cx, |store, cx| {
            store.delete_collection_with_contents(doomed, cx)
        }));
        store.read_with(cx, |store, _| {
            assert!(
                store.collections.iter().all(|c| c.id != doomed),
                "the collection has to be gone"
            );
            assert!(store.folders.iter().all(|f| f.collection_id != doomed));
            assert!(store.requests.iter().all(|r| r.collection_id != doomed));
            assert_eq!(
                store
                    .requests
                    .iter()
                    .filter(|r| r.collection_id == kept)
                    .count(),
                1,
                "another collection must not be touched"
            );
        });
    }

    #[gpui::test]
    fn deleting_a_folder_with_contents_takes_its_nested_folders_too(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (collection, folder, sibling) = store.update(cx, |store, cx| {
            let collection = store.create_collection("Contract".into(), cx);
            let folder = store
                .create_folder(collection, "icons".into(), None, cx)
                .expect("folder");
            let nested = store
                .create_folder(collection, "flags".into(), Some(folder), cx)
                .expect("nested folder");
            store.create_request(collection, "one".into(), Some(folder), cx);
            store.create_request(collection, "two".into(), Some(nested), cx);
            let sibling = store
                .create_folder(collection, "orders".into(), None, cx)
                .expect("sibling folder");
            store.create_request(collection, "kept".into(), Some(sibling), cx);
            (collection, folder, sibling)
        });

        store.read_with(cx, |store, _| {
            assert_eq!(store.folder_contents(folder), (1, 2));
        });
        assert!(
            !store.update(cx, |store, cx| store.delete_folder(folder, cx)),
            "the guarded call has to keep refusing a full folder"
        );

        assert!(store.update(cx, |store, cx| {
            store.delete_folder_with_contents(folder, cx)
        }));
        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .folders
                    .iter()
                    .filter(|f| f.collection_id == collection)
                    .map(|f| f.id)
                    .collect::<Vec<_>>(),
                vec![sibling],
                "only the sibling folder survives"
            );
            assert_eq!(
                store
                    .requests
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["kept"],
                "a request outside the folder must not be swept up"
            );
        });
    }

    #[test]
    fn contents_are_described_for_a_reader() {
        assert_eq!(crate::panel::describe_contents(0, 1), "1 request");
        assert_eq!(crate::panel::describe_contents(0, 3), "3 requests");
        assert_eq!(crate::panel::describe_contents(2, 0), "2 folders");
        assert_eq!(
            crate::panel::describe_contents(1, 5),
            "1 folder and 5 requests"
        );
    }

    #[gpui::test]
    fn create_and_delete_collection(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let id = store.update(cx, |store, cx| {
            store.create_collection("Payments".into(), cx)
        });
        store.read_with(cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].id, id);
        });
        let deleted = store.update(cx, |store, cx| store.delete_collection(id, cx));
        assert!(deleted);
        store.read_with(cx, |store, _| assert!(store.collections.is_empty()));
    }

    #[gpui::test]
    fn deleting_a_non_empty_collection_is_a_no_op(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| {
            store.create_collection("Payments".into(), cx)
        });
        store.update(cx, |store, cx| {
            store.create_request(collection_id, "List".into(), None, cx)
        });
        let deleted = store.update(cx, |store, cx| store.delete_collection(collection_id, cx));
        assert!(!deleted);
        store.read_with(cx, |store, _| assert_eq!(store.collections.len(), 1));
    }

    #[gpui::test]
    fn folder_depth_guard_rejects_a_sixth_nesting_level(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let mut parent = None;
        for level in 0..MAX_FOLDER_DEPTH {
            parent = store.update(cx, |store, cx| {
                store.create_folder(collection_id, format!("L{level}"), parent, cx)
            });
            assert!(parent.is_some(), "level {level} should be allowed");
        }
        let rejected = store.update(cx, |store, cx| {
            store.create_folder(collection_id, "too-deep".into(), parent, cx)
        });
        assert!(rejected.is_none());
    }

    #[gpui::test]
    fn delete_folder_only_removes_an_empty_folder(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let folder_id = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "Auth".into(), None, cx)
            })
            .unwrap();
        store.update(cx, |store, cx| {
            store.create_request(collection_id, "Login".into(), Some(folder_id), cx)
        });
        let removed = store.update(cx, |store, cx| store.delete_folder(folder_id, cx));
        assert!(
            !removed,
            "a folder with a request inside must not be deleted"
        );

        let empty_folder_id = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "Empty".into(), None, cx)
            })
            .unwrap();
        let removed = store.update(cx, |store, cx| store.delete_folder(empty_folder_id, cx));
        assert!(removed);
    }

    #[gpui::test]
    fn reorder_request_swaps_with_its_neighbor(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let first = store.update(cx, |store, cx| {
            store.create_request(collection_id, "First".into(), None, cx)
        });
        let second = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Second".into(), None, cx)
        });
        store.update(cx, |store, cx| store.reorder_request(first, 1, cx));
        store.read_with(cx, |store, _| {
            let first_order = store.requests.iter().find(|r| r.id == first).unwrap().order;
            let second_order = store
                .requests
                .iter()
                .find(|r| r.id == second)
                .unwrap()
                .order;
            assert!(first_order > second_order);
        });
    }

    #[gpui::test]
    fn reorder_at_the_boundary_is_a_no_op(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let only = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Only".into(), None, cx)
        });
        store.update(cx, |store, cx| store.reorder_request(only, -1, cx));
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.requests.iter().find(|r| r.id == only).unwrap().order,
                0
            );
        });
    }

    #[gpui::test]
    fn reposition_item_reorders_same_parent_siblings(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let a = store.update(cx, |store, cx| {
            store.create_request(collection_id, "A".into(), None, cx)
        });
        let b = store.update(cx, |store, cx| {
            store.create_request(collection_id, "B".into(), None, cx)
        });
        let c = store.update(cx, |store, cx| {
            store.create_request(collection_id, "C".into(), None, cx)
        });

        let moved = store.update(cx, |store, cx| {
            store.reposition_item(
                TreeItemRef::Request(a),
                TreeItemRef::Request(c),
                RelativePosition::After,
                cx,
            )
        });
        assert!(moved);
        store.read_with(cx, |store, _| {
            let mut ordered: Vec<_> = store.requests.iter().map(|r| (r.id, r.order)).collect();
            ordered.sort_by_key(|(_, order)| *order);
            let ids: Vec<_> = ordered.into_iter().map(|(id, _)| id).collect();
            assert_eq!(ids, vec![b, c, a]);
        });
    }

    #[gpui::test]
    fn reposition_item_moves_a_request_into_a_different_folder(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let folder_a = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "A".into(), None, cx)
            })
            .unwrap();
        let folder_b = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "B".into(), None, cx)
            })
            .unwrap();
        let request = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Req".into(), Some(folder_a), cx)
        });
        let anchor = store.update(cx, |store, cx| {
            store.create_request(collection_id, "AnchorInB".into(), Some(folder_b), cx)
        });

        let moved = store.update(cx, |store, cx| {
            store.reposition_item(
                TreeItemRef::Request(request),
                TreeItemRef::Request(anchor),
                RelativePosition::Before,
                cx,
            )
        });
        assert!(moved);
        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .requests
                    .iter()
                    .find(|r| r.id == request)
                    .unwrap()
                    .folder_id,
                Some(folder_b)
            );
        });
    }

    #[gpui::test]
    fn reposition_item_rejects_moving_a_folder_into_its_own_descendant(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let parent = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "Parent".into(), None, cx)
            })
            .unwrap();
        let child = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "Child".into(), Some(parent), cx)
            })
            .unwrap();
        let anchor_in_child = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "AnchorInChild".into(), Some(child), cx)
            })
            .unwrap();

        let moved = store.update(cx, |store, cx| {
            store.reposition_item(
                TreeItemRef::Folder(parent),
                TreeItemRef::Folder(anchor_in_child),
                RelativePosition::Before,
                cx,
            )
        });
        assert!(!moved);
    }

    #[gpui::test]
    fn a_request_s_pinned_environment_overrides_the_globally_active_one(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let staging_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let production_id = store.update(cx, |store, cx| {
            store.create_environment("Production".into(), cx)
        });
        store.update(cx, |store, cx| {
            store.update_environment(Some(staging_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://staging.example.com".into(),
                ));
            });
            store.update_environment(Some(production_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://prod.example.com".into(),
                ));
            });
            store.set_active_environment(Some(production_id), cx);
        });

        let collection = api_client::Collection::new("Sample".into());
        let mut request = api_client::Request::new(collection.id, "Get users".into());
        request.pinned_environment_id = Some(staging_id);

        store.read_with(cx, |store, _| {
            let effective = store.effective_environment_for(&request).unwrap();
            assert_eq!(
                effective.id, staging_id,
                "a pinned environment must win over the globally active one"
            );
        });

        // Unpinned requests keep resolving against whatever is active.
        let mut unpinned_request = request;
        unpinned_request.pinned_environment_id = None;
        store.read_with(cx, |store, _| {
            let effective = store.effective_environment_for(&unpinned_request).unwrap();
            assert_eq!(effective.id, production_id);
        });
    }

    /// The Diff tab's "vs Environment" comparison must resolve against
    /// whichever environment the user explicitly picked for that one-off
    /// comparison -- never silently falling back to the request's own
    /// pinned environment or the store's globally active one, which would
    /// make the comparison compare the wrong thing without any visible
    /// indication of the mistake.
    #[gpui::test]
    fn variable_context_for_environment_ignores_the_pinned_and_active_environment(
        cx: &mut TestAppContext,
    ) {
        let store = new_store(cx);
        let staging_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let production_id = store.update(cx, |store, cx| {
            store.create_environment("Production".into(), cx)
        });
        let comparison_id = store.update(cx, |store, cx| {
            store.create_environment("Comparison".into(), cx)
        });
        store.update(cx, |store, cx| {
            store.update_environment(Some(staging_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://staging.example.com".into(),
                ));
            });
            store.update_environment(Some(comparison_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://comparison.example.com".into(),
                ));
            });
            store.set_active_environment(Some(production_id), cx);
        });

        let collection = api_client::Collection::new("Sample".into());
        let mut request = api_client::Request::new(collection.id, "Get users".into());
        request.pinned_environment_id = Some(staging_id);

        store.read_with(cx, |store, _| {
            let context = store.variable_context_for_environment(&request, comparison_id);
            assert_eq!(
                context.environment.map(|environment| environment.id),
                Some(comparison_id),
                "the explicitly picked comparison environment must win over both the pinned and active environment"
            );
        });
    }

    #[gpui::test]
    fn setting_a_request_s_pinned_environment_persists_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let env_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.choose_request_environment(request_id, Some(env_id), cx);
        });
        store.read_with(cx, |store, _| {
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(request.pinned_environment_id, Some(env_id));
        });
        store.update(cx, |store, cx| {
            store.choose_request_environment(request_id, None, cx);
        });
        store.read_with(cx, |store, _| {
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(request.pinned_environment_id, None);
        });
    }

    /// An environment can be deleted from under a request that was pinned to it.
    /// The pin has to go with it, and what a send follows is the next pin the
    /// reader made -- not whichever environment happens to be active.
    #[gpui::test]
    fn deleting_an_environment_takes_the_pins_to_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (doomed, production, elsewhere) = store.update(cx, |store, cx| {
            (
                store.create_environment("Doomed".into(), cx),
                store.create_environment("Production".into(), cx),
                store.create_environment("Elsewhere".into(), cx),
            )
        });
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.set_active_environment(Some(elsewhere), cx);
            store.toggle_request_pinned_environment(request_id, doomed, cx);
            store.toggle_request_pinned_environment(request_id, production, cx);
            store.choose_request_environment(request_id, Some(doomed), cx);
        });

        store.update(cx, |store, cx| store.delete_environment(doomed, cx));

        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .pinned_environments_for(request_id)
                    .iter()
                    .map(|environment| environment.id)
                    .collect::<Vec<_>>(),
                vec![production],
                "the pin to the deleted environment goes with it"
            );
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(
                request.pinned_environments(),
                vec![production],
                "and it is gone from the request itself, not merely hidden"
            );
            assert_eq!(
                request.chosen_environment(),
                None,
                "the request is no longer sent to an environment that is gone"
            );
            assert_eq!(
                store
                    .effective_environment_for(request)
                    .map(|environment| environment.id),
                Some(elsewhere),
                "so it follows the active environment until the reader chooses again"
            );
        });
    }

    /// The same request read before the deletion has been noticed: a request
    /// sent to an environment that is gone has to fall back rather than send
    /// itself nowhere.
    #[gpui::test]
    fn a_send_falls_back_when_the_chosen_environment_is_gone(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let (doomed, elsewhere) = store.update(cx, |store, cx| {
            (
                store.create_environment("Doomed".into(), cx),
                store.create_environment("Elsewhere".into(), cx),
            )
        });
        store.update(cx, |store, cx| {
            store.set_active_environment(Some(elsewhere), cx)
        });
        let collection = api_client::Collection::new("Sample".into());
        let mut request = api_client::Request::new(collection.id, "Get users".into());
        request.choose_environment(Some(doomed));
        // Straight off the environment list, so the request keeps the stale
        // choice the way a collection saved before the deletion would.
        store.update(cx, |store, _| {
            store
                .environments
                .retain(|environment| environment.id != doomed)
        });

        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .effective_environment_for(&request)
                    .map(|environment| environment.id),
                Some(elsewhere)
            );
        });
    }

    /// An environment that has been deleted is nothing to send against: the
    /// request would go out resolved against nothing and come back labelled with
    /// a name that no longer exists.
    #[gpui::test]
    fn what_to_send_refuses_an_environment_that_is_gone(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let doomed = store.update(cx, |store, cx| {
            store.create_environment("Doomed".into(), cx)
        });
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.url = "https://example.com/ping".into();
            });
        });

        store.read_with(cx, |store, _| {
            assert!(
                store
                    .what_to_send(request_id, doomed, &Default::default())
                    .is_some(),
                "an environment that is there is one to send against"
            );
        });

        store.update(cx, |store, cx| store.delete_environment(doomed, cx));
        store.read_with(cx, |store, _| {
            assert!(
                store
                    .what_to_send(request_id, doomed, &Default::default())
                    .is_none()
            );
        });
    }

    /// The reason the files are named and read before the build: a body made of
    /// one has to reach the wire. A caller that builds without them sends a
    /// request with no body at all, and the reader is told nothing.
    #[gpui::test]
    fn what_to_send_carries_the_file_a_body_is_made_of(cx: &mut TestAppContext) {
        let holding = tempfile::tempdir().expect("a directory to write into");
        let path = holding.path().join("upload.bin");
        std::fs::write(&path, b"the bytes on disk").expect("the file to be written");

        let store = cx.new(|cx| ApiClientStore::new(cx));
        let environment_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Upload".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.url = "https://example.com/upload".into();
                request.body = api_client::RequestBody::Binary { path: path.clone() };
            });
        });

        let paths = store.read_with(cx, |store, _| store.files_to_send(request_id));
        assert_eq!(paths, vec![path], "the store has to name the file to read");
        // Read outside the app's own async machinery: the read lands on a
        // blocking pool the test scheduler does not drive, and awaiting it in a
        // `gpui` task is a forbidden park rather than a wait.
        let files = smol::block_on(api_client::FilesForABody::read_them(paths));

        let (_, resolved) = store
            .read_with(cx, |store, _| {
                store.what_to_send(request_id, environment_id, &files)
            })
            .expect("an environment that is there is one to send against");

        assert_eq!(
            resolved.body.as_deref(),
            Some(b"the bytes on disk".as_ref())
        );
        assert!(
            resolved.headers.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("content-type") && value == "application/octet-stream"
            }),
            "{:?}",
            resolved.headers
        );
    }

    #[gpui::test]
    fn pinning_an_environment_is_not_choosing_it(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let staging_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let production_id = store.update(cx, |store, cx| {
            store.create_environment("Production".into(), cx)
        });
        let other_id = store.update(cx, |store, cx| store.create_environment("Local".into(), cx));
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.set_active_environment(Some(other_id), cx);
            store.toggle_request_pinned_environment(request_id, staging_id, cx);
            store.toggle_request_pinned_environment(request_id, production_id, cx);
        });

        store.read_with(cx, |store, _| {
            assert_eq!(
                store
                    .pinned_environments_for(request_id)
                    .iter()
                    .map(|environment| environment.id)
                    .collect::<Vec<_>>(),
                vec![staging_id, production_id],
                "pinning a second environment must not drop the first"
            );
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(
                store.effective_environment_for(request).map(|it| it.id),
                Some(other_id),
                "and pinning must not send the request anywhere: it still follows \
                 the active environment"
            );
        });

        store.update(cx, |store, cx| {
            store.choose_request_environment(request_id, Some(production_id), cx);
        });
        store.read_with(cx, |store, _| {
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(
                store.effective_environment_for(request).map(|it| it.id),
                Some(production_id),
                "choosing one is what sends the request there"
            );
            assert_eq!(
                request.pinned_environments(),
                vec![staging_id, production_id],
                "and choosing must leave the pins as they were"
            );
        });

        store.update(cx, |store, cx| {
            store.toggle_request_pinned_environment(request_id, production_id, cx);
        });
        store.read_with(cx, |store, _| {
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(
                request.pinned_environments(),
                vec![staging_id],
                "unpinning takes the pin"
            );
            assert_eq!(
                store.effective_environment_for(request).map(|it| it.id),
                Some(production_id),
                "and leaves where the request is sent alone"
            );
        });

        store.update(cx, |store, cx| {
            store.choose_request_environment(request_id, None, cx);
        });
        store.read_with(cx, |store, _| {
            let request = store.requests.iter().find(|r| r.id == request_id).unwrap();
            assert_eq!(
                store.effective_environment_for(request).map(|it| it.id),
                Some(other_id),
                "and with no choice the request follows the active environment again"
            );
        });
    }

    /// A pin whose environment has since been deleted must simply not show up,
    /// rather than leaving a hole the caller has to guess the meaning of.
    #[gpui::test]
    fn a_pin_to_a_deleted_environment_is_skipped(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let staging_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        let collection = api_client::Collection::new("Sample".into());
        let collection_id = collection.id;
        store.update(cx, |store, _| store.collections.push(collection));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.toggle_request_pinned_environment(request_id, staging_id, cx);
            store.environments.retain(|it| it.id != staging_id);
        });
        store.read_with(cx, |store, _| {
            assert!(store.pinned_environments_for(request_id).is_empty());
        });
    }

    #[gpui::test]
    fn active_environment_lookup_and_variable_update(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let env_id = store.update(cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        store.update(cx, |store, cx| {
            store.set_active_environment(Some(env_id), cx)
        });
        store.update(cx, |store, cx| {
            store.update_environment(Some(env_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://staging.example.com".into(),
                ));
            });
        });
        store.read_with(cx, |store, _| {
            let active = store.active_environment().unwrap();
            assert_eq!(active.id, env_id);
            assert!(active.variable("base_url").is_some());
        });
    }

    #[gpui::test]
    fn import_collection_adds_the_collection_its_folders_and_its_requests(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection = api_client::Collection::new("Imported".into());
        let collection_id = collection.id;
        let folder = api_client::Folder::new(collection_id, "Auth".into(), None, 0);
        let folder_id = folder.id;
        let mut request = api_client::Request::new(collection_id, "Login".into());
        request.folder_id = Some(folder_id);

        store.update(cx, |store, cx| {
            store.import_collection(collection, vec![folder], vec![request], cx);
        });

        store.read_with(cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].id, collection_id);
            assert_eq!(store.folders.len(), 1);
            assert_eq!(store.requests.len(), 1);
            assert_eq!(store.requests[0].folder_id, Some(folder_id));
        });
    }

    #[gpui::test]
    fn new_collections_are_ordered_after_existing_ones(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let first = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let second = store.update(cx, |store, cx| store.create_collection("B".into(), cx));
        store.read_with(cx, |store, _| {
            let first = store.collections.iter().find(|c| c.id == first).unwrap();
            let second = store.collections.iter().find(|c| c.id == second).unwrap();
            assert!(second.order > first.order);
        });
    }

    #[gpui::test]
    fn reorder_collection_swaps_with_its_neighbor(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let first = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let second = store.update(cx, |store, cx| store.create_collection("B".into(), cx));

        store.update(cx, |store, cx| store.reorder_collection(second, -1, cx));

        store.read_with(cx, |store, _| {
            let first = store.collections.iter().find(|c| c.id == first).unwrap();
            let second = store.collections.iter().find(|c| c.id == second).unwrap();
            assert!(second.order < first.order, "B must now sort before A");
        });
    }

    #[gpui::test]
    fn reorder_collection_at_the_boundary_is_a_no_op(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let first = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let order_before = store.read_with(cx, |store, _| store.collections[0].order);

        store.update(cx, |store, cx| store.reorder_collection(first, -1, cx));

        store.read_with(cx, |store, _| {
            assert_eq!(store.collections[0].order, order_before);
        });
    }

    #[gpui::test]
    fn reposition_collection_moves_it_next_to_a_different_collection(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let a = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let b = store.update(cx, |store, cx| store.create_collection("B".into(), cx));
        let c = store.update(cx, |store, cx| store.create_collection("C".into(), cx));

        let moved = store.update(cx, |store, cx| {
            store.reposition_collection(c, a, RelativePosition::Before, cx)
        });
        assert!(moved);

        store.read_with(cx, |store, _| {
            let mut ordered = store.collections.clone();
            ordered.sort_by_key(|collection| collection.order);
            let order: Vec<CollectionId> = ordered.into_iter().map(|c| c.id).collect();
            assert_eq!(order, vec![c, a, b]);
        });
    }

    #[gpui::test]
    fn duplicate_request_copies_every_field_except_id_and_name(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let request_id = store.update(cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.url = "https://api.example.com/users".into();
                request.headers.push(api_client::Header {
                    key: "Accept".into(),
                    value: "application/json".into(),
                    enabled: true,
                    description: None,
                });
            });
        });

        let duplicate_id = store
            .update(cx, |store, cx| store.duplicate_request(request_id, cx))
            .expect("duplicate_request must succeed for an existing request");

        store.read_with(cx, |store, _| {
            assert_eq!(store.requests.len(), 2);
            let original = store.requests.iter().find(|r| r.id == request_id).unwrap();
            let duplicate = store
                .requests
                .iter()
                .find(|r| r.id == duplicate_id)
                .unwrap();
            assert_ne!(duplicate.id, original.id);
            assert_eq!(duplicate.name, "Copy of Get users");
            assert_eq!(duplicate.url, original.url);
            assert_eq!(duplicate.headers.len(), original.headers.len());
            assert_eq!(duplicate.headers[0].key, original.headers[0].key);
            assert_eq!(duplicate.headers[0].value, original.headers[0].value);
            assert_eq!(duplicate.collection_id, original.collection_id);
            assert_eq!(duplicate.folder_id, original.folder_id);
        });
    }

    #[gpui::test]
    fn duplicate_request_is_none_for_an_unknown_id(cx: &mut TestAppContext) {
        let store = new_store(cx);
        let missing = RequestId::new_v4();
        let duplicate = store.update(cx, |store, cx| store.duplicate_request(missing, cx));
        assert!(duplicate.is_none());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept_beside_the_new_one() {
        let directory = tempfile::tempdir().expect("a directory");
        let path = directory.path().join("api_collections.json");

        let missing = load_from_disk::<StoredCollections>(&path);
        assert!(missing.writable);
        assert!(missing.value.requests.is_empty());

        std::fs::write(&path, b"{\"collections\": [").expect("written");
        let broken = load_from_disk::<StoredCollections>(&path);
        assert!(broken.writable);
        assert!(broken.value.collections.is_empty());
        assert!(!path.exists());
        let kept = std::fs::read_dir(directory.path())
            .expect("listed")
            .map(|entry| entry.expect("an entry").path())
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            std::fs::read(&kept[0]).expect("read"),
            b"{\"collections\": ["
        );
    }
}
