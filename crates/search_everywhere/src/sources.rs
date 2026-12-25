use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use futures::future::join_all;
use gpui::{
    App, AppContext as _, BackgroundExecutor, Entity, Global, SharedString, Task, WeakEntity,
    Window,
};
use project::Project;
use ui::IconName;
use workspace::Workspace;

use crate::AT_MOST;
use crate::ranking::{Closeness, Named, Searched};

/// Something the window finds besides files, symbols, commands and text, contributed by the crate
/// that has it, which this one does not depend on.
pub trait SearchSource: Send + Sync {
    /// Everything there is to find. It is asked for once, when the window opens, so the answer
    /// comes from memory, and what takes long belongs into the task.
    ///
    /// The workspace is being updated at that moment, so reading it here panics.
    fn entries(&self, project: &Entity<Project>, cx: &mut App) -> Task<Vec<SearchEntry>>;
}

#[derive(Default)]
struct SearchSources(Vec<Arc<dyn SearchSource>>);

impl Global for SearchSources {}

pub fn register_search_source(source: Arc<dyn SearchSource>, cx: &mut App) {
    cx.default_global::<SearchSources>().0.push(source);
}

/// Below this score the letters of the query are scattered over the name. There are so many
/// entries that a few always match like that, and they stand before the commands and the text.
const LEAST_SCORE: f64 = 0.05;

type Act = Arc<dyn Fn(&WeakEntity<Workspace>, &mut Window, &mut App) + Send + Sync>;

type DistanceTo = Arc<dyn Fn(&str) -> Option<usize> + Send + Sync>;

/// What a key does with an entry.
#[derive(Clone)]
pub struct EntryAction {
    /// Said after the name of the key, such as "to open".
    pub words: SharedString,
    pub act: Act,
}

#[derive(Clone)]
pub struct SearchEntry {
    /// What it is, such as "Table".
    pub kind: SharedString,
    pub name: SharedString,
    /// Another name it is found by, such as the key of a setting.
    pub other_name: Option<SharedString>,
    /// Where it is from, such as the database and the connection of a table.
    pub from: SharedString,
    pub icon: IconName,
    pub on_enter: EntryAction,
    pub on_secondary_enter: Option<EntryAction>,
    /// The line to show beside the list: a file and a zero-based row.
    pub line: Option<(PathBuf, u32)>,
    /// How far it is from what was typed, for what is found by more than its names, as the
    /// address `/users/42` finds `/users/{id}`.
    pub distance_to: Option<DistanceTo>,
}

impl SearchEntry {
    /// `open` is called once the window is closed.
    pub fn new(
        kind: impl Into<SharedString>,
        name: impl Into<SharedString>,
        from: impl Into<SharedString>,
        icon: IconName,
        open: impl Fn(&WeakEntity<Workspace>, &mut Window, &mut App) + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            other_name: None,
            from: from.into(),
            icon,
            on_enter: EntryAction {
                words: "to open".into(),
                act: Arc::new(open),
            },
            on_secondary_enter: None,
            line: None,
            distance_to: None,
        }
    }

    pub fn also_named(mut self, other_name: impl Into<SharedString>) -> Self {
        let other_name = other_name.into();
        self.other_name = (!other_name.trim().is_empty()).then_some(other_name);
        self
    }
}

impl Named for SearchEntry {
    fn read_as(&self) -> Vec<String> {
        [Some(&self.name), self.other_name.as_ref()]
            .into_iter()
            .flatten()
            .map(|name| name.to_string())
            .collect()
    }

    fn closeness(&self, query: &str) -> Closeness {
        let of_the_other = self
            .other_name
            .as_ref()
            .map_or(Closeness::Loose, |name| Closeness::of(name, query));
        let distance = self.distance_to.as_ref().and_then(|to| to(query));
        let by_more = distance.map_or(Closeness::Loose, |more| Closeness::Prefix { more });
        Closeness::of(&self.name, query)
            .min(of_the_other)
            .min(by_more)
    }

    fn holds_every(&self, words: &[String]) -> bool {
        let said = [
            Some(&self.name),
            self.other_name.as_ref(),
            Some(&self.kind),
            Some(&self.from),
        ]
        .into_iter()
        .flatten()
        .map(|text| text.to_lowercase())
        .collect::<Vec<_>>();
        words
            .iter()
            .all(|word| said.iter().any(|text| text.contains(word.as_str())))
    }
}

/// What all the sources have.
pub(crate) struct Catalogue {
    entries: Arc<Searched<SearchEntry>>,
    of_each_source: Vec<Range<usize>>,
}

impl Catalogue {
    pub(crate) fn of(project: &Entity<Project>, cx: &mut App) -> Task<Arc<Self>> {
        let sources = cx
            .try_global::<SearchSources>()
            .map(|sources| sources.0.clone())
            .unwrap_or_default();
        let asked: Vec<_> = sources
            .iter()
            .map(|source| source.entries(project, cx))
            .collect();
        cx.background_spawn(async move { Arc::new(Self::new(join_all(asked).await)) })
    }

    fn new(sources: Vec<Vec<SearchEntry>>) -> Self {
        let mut entries = Vec::new();
        let mut of_each_source = Vec::new();
        for source in sources {
            let start = entries.len();
            entries.extend(source);
            if entries.len() > start {
                of_each_source.push(start..entries.len());
            }
        }
        Self {
            entries: Arc::new(Searched::new(entries)),
            of_each_source,
        }
    }

    /// The entries to offer for `query`, the closest first. With nothing typed each source shows
    /// its first few, or the longest one would hide the others.
    pub(crate) async fn closest(
        self: Arc<Self>,
        query: String,
        cancel: Arc<AtomicBool>,
        executor: BackgroundExecutor,
    ) -> Vec<SearchEntry> {
        let places = match query.is_empty() {
            true => {
                let share = AT_MOST / self.of_each_source.len().max(1);
                self.of_each_source
                    .iter()
                    .flat_map(|entries| entries.clone().take(share))
                    .collect()
            }
            false => {
                let entries = self.entries.clone();
                entries.closest(query, LEAST_SCORE, cancel, executor).await
            }
        };
        places
            .into_iter()
            .filter_map(|at| self.entries.all.get(at).cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn letters_scattered_over_a_long_name_are_not_a_match(cx: &mut TestAppContext) {
        for (query, name, is_offered) in [
            ("orderitems", "order_items", true),
            ("ufs", "UI Font Size", true),
            ("orders", "load_orders_of_the_day", true),
            ("size", "terminal.font_size", true),
            (
                "orders",
                "title_bar.show_onboarding_banner_in_projects",
                false,
            ),
            ("main", "terminal.max_scroll_history_lines", false),
        ] {
            let entry = SearchEntry::new("Setting", name, "", IconName::Settings, |_, _, _| {});
            let found = Arc::new(Catalogue::new(vec![vec![entry]]))
                .closest(query.to_string(), Arc::default(), cx.executor())
                .await;
            assert_eq!(!found.is_empty(), is_offered, "{name} for {query}");
        }
    }
}
