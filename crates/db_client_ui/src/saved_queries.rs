use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use db_client::ConnectionId;
use editor::{Editor, EditorEvent};
use futures::channel::oneshot;
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Render, SharedString, Subscription, Task, Window,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use ui::{Button, ButtonCommon, Color, Label, LabelSize, cyberpunk, prelude::*};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::ModalView;

use crate::store::{DatabaseStore, DatabaseStoreEvent};
use crate::tracked::Tracked;

const SAVED_QUERIES_FILE: &str = "db_saved_queries.json";
/// The value of a parameter with one of these in its name is not written to the disk.
const SECRET_WORDS: &[&str] = &["password", "token", "secret"];

pub(crate) type SavedQueryId = Uuid;

/// What a console held at one time, kept under a name for its connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedQuery {
    pub(crate) id: SavedQueryId,
    pub(crate) connection_id: ConnectionId,
    pub(crate) name: String,
    pub(crate) text: String,
    /// What its parameters were last run with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) parameters: BTreeMap<String, String>,
}

pub(crate) fn is_secret_parameter(name: &str) -> bool {
    let name = name.to_lowercase();
    SECRET_WORDS.iter().any(|word| name.contains(word))
}

/// The queries as the file has them. One that cannot be read here, such as one of a newer
/// editor, is left in it as it is.
#[derive(Default, Serialize, Deserialize)]
struct StoredQueries {
    #[serde(default)]
    queries: Vec<Value>,
    #[serde(flatten)]
    others: Map<String, Value>,
}

impl StoredQueries {
    fn of(queries: &[SavedQuery]) -> Result<Self> {
        Ok(Self {
            queries: queries
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?,
            others: Map::new(),
        })
    }

    fn readable(&self) -> Vec<SavedQuery> {
        self.queries
            .iter()
            .filter_map(|query| match SavedQuery::deserialize(query) {
                Ok(query) => Some(query),
                Err(error) => {
                    log::warn!("a saved query cannot be read and is left as it is: {error}");
                    None
                }
            })
            .collect()
    }
}

/// One thing done to the saved queries. The file gets the change and not the whole list:
/// another editor may have written to it since this one read it.
#[derive(Debug, Clone)]
enum SavedQueryChange {
    Save(SavedQuery),
    Rename(SavedQueryId, String),
    Remember(SavedQueryId, BTreeMap<String, String>),
    Delete(SavedQueryId),
    DeleteOfConnection(ConnectionId),
}

impl SavedQueryChange {
    fn apply(&self, queries: &mut Vec<SavedQuery>) {
        match self {
            Self::Save(saved) => match queries.iter_mut().find(|query| query.id == saved.id) {
                Some(query) => query.clone_from(saved),
                None => queries.push(saved.clone()),
            },
            Self::Rename(id, name) => {
                if let Some(query) = queries.iter_mut().find(|query| query.id == *id) {
                    query.name.clone_from(name);
                }
            }
            Self::Remember(id, parameters) => {
                if let Some(query) = queries.iter_mut().find(|query| query.id == *id) {
                    query.parameters.clone_from(parameters);
                }
            }
            Self::Delete(id) => queries.retain(|query| query.id != *id),
            Self::DeleteOfConnection(id) => queries.retain(|query| query.connection_id != *id),
        }
    }

    fn apply_to_stored(&self, queries: &mut Vec<Value>) -> Result<()> {
        fn names(query: &Value, field: &str, id: &Uuid) -> bool {
            query
                .get(field)
                .and_then(Value::as_str)
                .and_then(|text| text.parse::<Uuid>().ok())
                == Some(*id)
        }
        let set = |queries: &mut Vec<Value>, id: &SavedQueryId, field: &str, value: Value| {
            let query = queries.iter_mut().find(|query| names(query, "id", id));
            if let Some(fields) = query.and_then(Value::as_object_mut) {
                fields.insert(field.to_string(), value);
            }
        };
        match self {
            Self::Save(saved) => {
                let written = serde_json::to_value(saved)?;
                match queries
                    .iter_mut()
                    .find(|query| names(query, "id", &saved.id))
                {
                    Some(query) => *query = written,
                    None => queries.push(written),
                }
            }
            Self::Rename(id, name) => set(queries, id, "name", Value::from(name.as_str())),
            Self::Remember(id, parameters) => {
                set(queries, id, "parameters", serde_json::to_value(parameters)?)
            }
            Self::Delete(id) => queries.retain(|query| !names(query, "id", id)),
            Self::DeleteOfConnection(id) => {
                queries.retain(|query| !names(query, "connection_id", id))
            }
        }
        Ok(())
    }
}

/// Nothing where there is no file, and nothing but a line in the log where it is broken.
fn read_file(path: &Path) -> Result<Vec<SavedQuery>> {
    let bytes = match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        bytes => bytes.with_context(|| format!("could not read {path:?}"))?,
    };
    match serde_json::from_slice::<StoredQueries>(&bytes) {
        Ok(stored) => Ok(stored.readable()),
        Err(error) => {
            log::warn!("{path:?} is broken, so no saved query is shown: {error}");
            Ok(Vec::new())
        }
    }
}

/// Applies one change to what is in the file now, and returns what it holds afterwards.
/// `known` takes the place of a file that is gone or broken; a broken one is put aside.
fn change_file(
    path: &Path,
    change: &SavedQueryChange,
    known: &[SavedQuery],
) -> Result<Vec<SavedQuery>> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    // Held until the end: two editors that read before either has written would each lose
    // what the other did.
    let turn = std::fs::File::create(path.with_extension("lock"))?;
    // Not every file system has locks, and most of the time there is one editor.
    turn.lock().log_err();

    let mut stored = match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => StoredQueries::of(known)?,
        bytes => {
            let bytes = bytes.with_context(|| format!("could not read {path:?}"))?;
            match serde_json::from_slice(&bytes) {
                Ok(stored) => stored,
                Err(error) => {
                    let aside = path.with_extension("broken.json");
                    log::warn!("{path:?} is broken and put aside as {aside:?}: {error}");
                    std::fs::rename(path, aside)?;
                    StoredQueries::of(known)?
                }
            }
        }
    };
    change.apply_to_stored(&mut stored.queries)?;
    zed_credentials_provider::replace_file(path, &serde_json::to_vec_pretty(&stored)?)?;
    Ok(stored.readable())
}

/// The saved queries of every connection, and the file they are in.
pub(crate) struct SavedQueries {
    queries: Tracked<Vec<SavedQuery>>,
    /// `None` under test, which must not touch the reader's own.
    path: Option<PathBuf>,
    /// The last piece of work on that file. Each one waits for the one before it.
    work: Task<()>,
    unfinished_work: usize,
}

impl Default for SavedQueries {
    fn default() -> Self {
        Self {
            queries: Tracked::default(),
            path: None,
            work: Task::ready(()),
            unfinished_work: 0,
        }
    }
}

impl SavedQueries {
    pub(crate) fn revision(&self) -> u64 {
        self.queries.revision()
    }

    /// By name, the way a tree lists them.
    pub(crate) fn of_connection(&self, id: ConnectionId) -> Vec<&SavedQuery> {
        let mut queries: Vec<&SavedQuery> = self
            .queries
            .iter()
            .filter(|query| query.connection_id == id)
            .collect();
        queries.sort_by_cached_key(|query| query.name.to_lowercase());
        queries
    }

    pub(crate) fn get(&self, id: SavedQueryId) -> Option<&SavedQuery> {
        self.queries.iter().find(|query| query.id == id)
    }
}

impl DatabaseStore {
    pub(crate) fn saved_queries_path() -> PathBuf {
        paths::config_dir().join(SAVED_QUERIES_FILE)
    }

    pub(crate) fn open_saved_queries(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.saved_queries.path = Some(path);
        self.work_on_saved_queries("The saved queries could not be read", read_file, cx);
        cx.on_app_quit(|store, _| {
            std::mem::replace(&mut store.saved_queries.work, Task::ready(()))
        })
        .detach();
    }

    /// Keeps `text` under `name`. The query of the connection that has the name already
    /// gets the new text.
    pub(crate) fn save_query(
        &mut self,
        connection_id: ConnectionId,
        name: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let query = match self
            .saved_queries
            .of_connection(connection_id)
            .into_iter()
            .find(|query| query.name == name)
        {
            Some(replaced) => SavedQuery {
                text,
                ..replaced.clone()
            },
            None => SavedQuery {
                id: Uuid::new_v4(),
                connection_id,
                name,
                text,
                parameters: BTreeMap::new(),
            },
        };
        self.change_saved_queries(SavedQueryChange::Save(query), cx);
    }

    pub(crate) fn rename_saved_query(
        &mut self,
        id: SavedQueryId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.change_saved_queries(SavedQueryChange::Rename(id, name), cx);
    }

    pub(crate) fn remember_parameters(
        &mut self,
        id: SavedQueryId,
        values: impl IntoIterator<Item = (String, String)>,
        cx: &mut Context<Self>,
    ) {
        let values: BTreeMap<String, String> = values
            .into_iter()
            .filter(|(name, _)| !is_secret_parameter(name))
            .collect();
        let is_news = self
            .saved_queries
            .get(id)
            .is_some_and(|query| query.parameters != values);
        if is_news {
            self.change_saved_queries(SavedQueryChange::Remember(id, values), cx);
        }
    }

    pub(crate) fn delete_saved_query(&mut self, id: SavedQueryId, cx: &mut Context<Self>) {
        self.change_saved_queries(SavedQueryChange::Delete(id), cx);
    }

    pub(crate) fn delete_saved_queries_of(
        &mut self,
        connection_id: ConnectionId,
        cx: &mut Context<Self>,
    ) {
        if !self.saved_queries.of_connection(connection_id).is_empty() {
            self.change_saved_queries(SavedQueryChange::DeleteOfConnection(connection_id), cx);
        }
    }

    fn change_saved_queries(&mut self, change: SavedQueryChange, cx: &mut Context<Self>) {
        change.apply(&mut self.saved_queries.queries);
        cx.emit(DatabaseStoreEvent::SavedQueriesChanged);
        cx.notify();
        let known = self.saved_queries.queries.to_vec();
        self.work_on_saved_queries(
            "The saved queries could not be written to the disk",
            move |path| change_file(path, &change, &known),
            cx,
        );
    }

    /// Runs `work` on the file after everything asked for before it, and shows what the
    /// file holds then: another editor may have written to it as well.
    fn work_on_saved_queries(
        &mut self,
        failure: &'static str,
        work: impl FnOnce(&Path) -> Result<Vec<SavedQuery>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.saved_queries.path.clone() else {
            return;
        };
        let earlier = std::mem::replace(&mut self.saved_queries.work, Task::ready(()));
        let (outcome, done) = oneshot::channel();
        self.saved_queries.unfinished_work += 1;
        self.saved_queries.work = cx.background_executor().spawn(async move {
            earlier.await;
            // Nobody waits for it when the store is gone.
            outcome.send(work(&path)).ok();
        });
        cx.spawn(async move |this, cx| {
            let Ok(outcome) = done.await else {
                return;
            };
            this.update(cx, |store, cx| {
                let saved = &mut store.saved_queries;
                saved.unfinished_work = saved.unfinished_work.saturating_sub(1);
                match outcome {
                    Ok(queries) => {
                        // Before the last piece the file lacks what was changed since.
                        if saved.unfinished_work == 0 && *saved.queries != queries {
                            *saved.queries = queries;
                            cx.emit(DatabaseStoreEvent::SavedQueriesChanged);
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        let problem = format!("{failure}: {error:#}");
                        log::error!("{problem}");
                        cx.emit(DatabaseStoreEvent::SavedQueriesFailed(problem));
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamingFor {
    /// A name that is taken means that query, and gets the new text.
    Saving,
    /// A name that is taken stays with the query that has it.
    Renaming,
}

pub(crate) type OnName = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Asks for the name of a saved query.
pub(crate) struct QueryNameDialog {
    naming_for: NamingFor,
    name: Entity<Editor>,
    /// The first line of what is being named.
    statement: SharedString,
    taken: Vec<String>,
    on_name: OnName,
    _name_changes: Subscription,
}

impl QueryNameDialog {
    pub(crate) fn new(
        naming_for: NamingFor,
        current_name: &str,
        statement: impl Into<SharedString>,
        taken: Vec<String>,
        on_name: OnName,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Name of the query", window, cx);
            editor.set_text(current_name, window, cx);
            editor.select_all(&Default::default(), window, cx);
            editor
        });
        let name_changes = cx.subscribe(&name, |_, _, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                cx.notify();
            }
        });
        Self {
            naming_for,
            name,
            statement: statement.into(),
            taken,
            on_name,
            _name_changes: name_changes,
        }
    }

    fn typed_name(&self, cx: &App) -> String {
        self.name.read(cx).text(cx).trim().to_string()
    }

    fn is_taken(&self, cx: &App) -> bool {
        self.taken.contains(&self.typed_name(cx))
    }

    fn can_be_confirmed(&self, cx: &App) -> bool {
        !self.typed_name(cx).is_empty()
            && (self.naming_for == NamingFor::Saving || !self.is_taken(cx))
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_be_confirmed(cx) {
            (self.on_name.clone())(self.typed_name(cx), window, cx);
            cx.emit(DismissEvent);
        }
    }

    fn remark(&self, cx: &App) -> Option<&'static str> {
        self.is_taken(cx).then_some(match self.naming_for {
            NamingFor::Saving => "A query of this name is there already. It gets the new text.",
            NamingFor::Renaming => "Another query has this name.",
        })
    }
}

impl EventEmitter<DismissEvent> for QueryNameDialog {}

impl ModalView for QueryNameDialog {}

impl Focusable for QueryNameDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl Render for QueryNameDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, confirm) = match self.naming_for {
            NamingFor::Saving if self.is_taken(cx) => ("Save Query", "Replace"),
            NamingFor::Saving => ("Save Query", "Save"),
            NamingFor::Renaming => ("Rename Query", "Rename"),
        };
        crate::widgets::dialog_surface(title, window, cx)
            .key_context("QueryName")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .child(crate::widgets::dialog_header(
                title,
                "query-name-close",
                cx.listener(|_, _, _, cx| cx.emit(DismissEvent)),
                cx,
            ))
            .child(
                cyberpunk::dialog_body().child(
                    v_flex()
                        .w_full()
                        .px_3()
                        .pb_3()
                        .gap_2()
                        .child(cyberpunk::dialog_field(
                            "Name",
                            false,
                            cx,
                            self.name.clone(),
                        ))
                        .child(
                            Label::new(self.statement.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                        .when_some(self.remark(cx), |column, remark| {
                            column.child(
                                Label::new(remark)
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            )
                        }),
                ),
            )
            .child(
                cyberpunk::dialog_footer()
                    .child(
                        Button::new("query-name-cancel", "Cancel")
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Neutral.style())
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("query-name-confirm", confirm)
                            .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                            .style(cyberpunk::Rank::Accent.style())
                            .disabled(!self.can_be_confirmed(cx))
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_client::ConnectionConfig;
    use gpui::TestAppContext;

    struct TestFile(PathBuf);

    impl TestFile {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!("saved-queries-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).expect("a directory of its own");
            Self(directory)
        }

        fn path(&self) -> PathBuf {
            self.0.join(SAVED_QUERIES_FILE)
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.path()).expect("the file is there")
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn open_store(file: &TestFile, cx: &mut TestAppContext) -> Entity<DatabaseStore> {
        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| store.open_saved_queries(file.path(), cx));
        cx.run_until_parked();
        store
    }

    fn names(store: &Entity<DatabaseStore>, id: ConnectionId, cx: &TestAppContext) -> Vec<String> {
        store.read_with(cx, |store, _| {
            store
                .saved_queries
                .of_connection(id)
                .into_iter()
                .map(|query| query.name.clone())
                .collect()
        })
    }

    fn save(
        store: &Entity<DatabaseStore>,
        id: ConnectionId,
        name: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        store.update(cx, |store, cx| {
            store.save_query(id, name.to_string(), text.to_string(), cx)
        });
        cx.run_until_parked();
    }

    fn id_of(store: &Entity<DatabaseStore>, name: &str, cx: &TestAppContext) -> SavedQueryId {
        store.read_with(cx, |store, _| {
            store
                .saved_queries
                .queries
                .iter()
                .find(|query| query.name == name)
                .map(|query| query.id)
                .expect("a query of that name")
        })
    }

    #[gpui::test]
    fn a_new_store_reads_what_another_one_saved(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        let store = open_store(&file, cx);
        save(&store, connection, "late orders", "SELECT 1", cx);
        save(&store, connection, "Customers", "SELECT 2", cx);
        save(&store, Uuid::new_v4(), "of another", "SELECT 3", cx);

        let again = open_store(&file, cx);
        assert_eq!(
            names(&again, connection, cx),
            ["Customers", "late orders"],
            "by name, and those of this connection alone"
        );
        again.read_with(cx, |store, _| {
            let queries = store.saved_queries.of_connection(connection);
            assert_eq!(queries[1].text, "SELECT 1");
        });

        save(&again, connection, "late orders", "SELECT 10", cx);
        assert_eq!(names(&again, connection, cx).len(), 2);
        let again = open_store(&file, cx);
        again.read_with(cx, |store, _| {
            let queries = store.saved_queries.of_connection(connection);
            assert_eq!(queries[1].text, "SELECT 10", "the name has the new text");
        });
    }

    #[gpui::test]
    fn two_stores_that_write_after_each_other_lose_nothing(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        let first = open_store(&file, cx);
        save(&first, connection, "a", "SELECT :day", cx);
        save(&first, connection, "b", "SELECT 2", cx);
        let second = open_store(&file, cx);

        save(&first, connection, "of the first", "SELECT 3", cx);
        let (a, b) = (id_of(&first, "a", cx), id_of(&first, "b", cx));
        first.update(cx, |store, cx| {
            store.rename_saved_query(a, "renamed".to_string(), cx);
            store.delete_saved_query(b, cx);
        });
        cx.run_until_parked();

        // The second one still knows the old name and the query that is gone.
        assert_eq!(names(&second, connection, cx), ["a", "b"]);
        second.update(cx, |store, cx| {
            store.remember_parameters(a, [("day".to_string(), "monday".to_string())], cx);
            store.save_query(
                connection,
                "of the second".to_string(),
                "SELECT 4".to_string(),
                cx,
            );
        });
        cx.run_until_parked();
        let everything = ["of the first", "of the second", "renamed"];
        assert_eq!(names(&second, connection, cx), everything);

        let third = open_store(&file, cx);
        assert_eq!(names(&third, connection, cx), everything);
        third.read_with(cx, |store, _| {
            let query = store.saved_queries.get(a).expect("it is there");
            assert_eq!(query.parameters["day"], "monday");
        });
    }

    #[gpui::test]
    fn changes_made_at_once_are_all_shown_and_all_written(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        let store = open_store(&file, cx);
        store.update(cx, |store, cx| {
            for name in ["a", "b", "c"] {
                store.save_query(connection, name.to_string(), "SELECT 1".to_string(), cx);
            }
        });
        assert_eq!(
            names(&store, connection, cx),
            ["a", "b", "c"],
            "before the disk has answered"
        );
        cx.run_until_parked();
        assert_eq!(names(&store, connection, cx), ["a", "b", "c"]);
        assert_eq!(
            names(&open_store(&file, cx), connection, cx),
            ["a", "b", "c"]
        );
    }

    #[gpui::test]
    fn values_of_secret_parameters_are_not_written(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        let store = open_store(&file, cx);
        save(&store, connection, "sign in", "SELECT :a, :b", cx);
        let id = id_of(&store, "sign in", cx);
        store.update(cx, |store, cx| {
            let values = [
                ("name", "ann"),
                ("db_Password", "one"),
                ("apiToken", "two"),
                ("client_secret", "three"),
            ];
            let values = values.map(|(name, value)| (name.to_string(), value.to_string()));
            store.remember_parameters(id, values, cx);
        });
        cx.run_until_parked();
        let text = file.text();
        assert!(text.contains("ann"), "{text}");
        for secret in ["one", "two", "three", "db_Password"] {
            assert!(!text.contains(secret), "{secret} is in {text}");
        }
    }

    #[gpui::test]
    fn the_queries_of_a_deleted_connection_go_with_it(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let store = open_store(&file, cx);
        let [gone, kept] = [(); 2].map(|()| ConnectionConfig::default());
        let [gone_id, kept_id] = [gone.id, kept.id];
        store.update(cx, |store, cx| {
            store.add_connection(gone, cx);
            store.add_connection(kept, cx);
        });
        save(&store, gone_id, "a", "SELECT 1", cx);
        save(&store, kept_id, "b", "SELECT 2", cx);

        store.update(cx, |store, cx| store.remove_connection(gone_id, cx));
        cx.run_until_parked();

        let again = open_store(&file, cx);
        assert!(names(&again, gone_id, cx).is_empty());
        assert_eq!(names(&again, kept_id, cx), ["b"]);
    }

    #[gpui::test]
    fn what_cannot_be_read_stays_in_the_file(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        let sound = Uuid::new_v4();
        let written = serde_json::json!({
            "format": 7,
            "queries": [
                { "id": "from a newer editor", "folder": "reports" },
                { "id": sound, "connection_id": connection, "name": "a", "text": "SELECT 1" },
            ],
        });
        std::fs::write(file.path(), written.to_string()).expect("the file is written");

        let store = open_store(&file, cx);
        assert_eq!(names(&store, connection, cx), ["a"]);
        save(&store, connection, "b", "SELECT 2", cx);
        let text = file.text();
        for kept in ["from a newer editor", "reports", "\"format\": 7"] {
            assert!(text.contains(kept), "{kept} is not in {text}");
        }
        assert_eq!(names(&open_store(&file, cx), connection, cx), ["a", "b"]);
    }

    #[gpui::test]
    fn a_file_that_breaks_costs_nothing_that_is_known(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        std::fs::write(file.path(), "{\"queries\": [").expect("the file is written");
        let store = open_store(&file, cx);
        assert!(names(&store, connection, cx).is_empty());
        assert_eq!(file.text(), "{\"queries\": [", "reading changes nothing");

        save(&store, connection, "a", "SELECT 1", cx);
        let aside = file.path().with_extension("broken.json");
        assert_eq!(
            std::fs::read_to_string(&aside).expect("it is put aside"),
            "{\"queries\": ["
        );

        std::fs::write(file.path(), "no longer JSON").expect("the file is written");
        save(&store, connection, "b", "SELECT 2", cx);
        assert_eq!(names(&open_store(&file, cx), connection, cx), ["a", "b"]);

        std::fs::remove_file(file.path()).expect("the file is removed");
        save(&store, connection, "c", "SELECT 3", cx);
        assert_eq!(
            names(&open_store(&file, cx), connection, cx),
            ["a", "b", "c"]
        );
    }

    #[gpui::test]
    fn a_query_that_cannot_be_written_is_shown_and_told_about(cx: &mut TestAppContext) {
        let file = TestFile::new();
        let connection = Uuid::new_v4();
        std::fs::write(file.0.join("in the way"), "a file").expect("the file is written");
        let store = cx.new(DatabaseStore::new);
        let problems = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let problems = problems.clone();
            cx.subscribe(&store, move |_, event: &DatabaseStoreEvent, _| {
                if let DatabaseStoreEvent::SavedQueriesFailed(problem) = event {
                    problems.borrow_mut().push(problem.clone());
                }
            })
        });
        store.update(cx, |store, cx| {
            store.open_saved_queries(file.0.join("in the way").join(SAVED_QUERIES_FILE), cx)
        });
        cx.run_until_parked();
        save(&store, connection, "a", "SELECT 1", cx);
        assert_eq!(names(&store, connection, cx), ["a"]);
        let problems = problems.borrow();
        let [reading, writing] = problems.as_slice() else {
            panic!("the reader is told of both: {problems:?}");
        };
        assert!(reading.contains("could not be read"), "{reading}");
        assert!(writing.contains("could not be written"), "{writing}");
    }
}
