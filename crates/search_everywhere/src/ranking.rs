use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use fuzzy::StringMatchCandidate;
use gpui::BackgroundExecutor;

use crate::AT_MOST;

/// How near a name is to what was typed, the nearest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Closeness {
    Exact,
    /// It begins with what was typed and has this many more letters.
    Prefix {
        more: usize,
    },
    Loose,
}

impl Closeness {
    pub(crate) fn of(name: &str, query: &str) -> Self {
        let mut name = name.chars().flat_map(char::to_lowercase);
        let mut typed = query.chars().flat_map(char::to_lowercase);
        if query.is_empty() || !typed.all(|letter| name.next() == Some(letter)) {
            return Self::Loose;
        }
        match name.count() {
            0 => Self::Exact,
            more => Self::Prefix { more },
        }
    }

    /// A file is as often named without its extension as with it.
    pub(crate) fn of_a_file(name: &str, query: &str) -> Self {
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        Self::of(name, query).min(Self::of(stem, query))
    }

    /// A command is named without its namespace too. That is never exact, since a name such as
    /// "toggle" is one of many commands and says nothing of any of them.
    pub(crate) fn of_a_command(shown: &str, query: &str) -> Self {
        let own_name = shown.split_once(": ").map_or(shown, |(_, name)| name);
        match Self::of(own_name, query) {
            Self::Loose => Self::of(shown, query),
            _ => Self::Prefix {
                more: shown.chars().count().saturating_sub(query.chars().count()),
            },
        }
    }
}

/// What can be looked for by its names.
pub(crate) trait Named: Send + Sync + 'static {
    /// What the fuzzy match reads, each on its own.
    fn read_as(&self) -> Vec<String>;

    fn closeness(&self, query: &str) -> Closeness;

    /// Whether each of several words, in lower case, is somewhere in what it says of itself.
    fn holds_every(&self, _words: &[String]) -> bool {
        false
    }
}

/// A list to look through as somebody types, prepared once.
pub(crate) struct Searched<T> {
    pub(crate) all: Vec<T>,
    candidates: Arc<Vec<StringMatchCandidate>>,
}

impl<T: Named> Searched<T> {
    pub(crate) fn new(all: Vec<T>) -> Self {
        let candidates = all
            .iter()
            .enumerate()
            .flat_map(|(at, one)| {
                one.read_as()
                    .into_iter()
                    .map(move |name| StringMatchCandidate::new(at, &name))
            })
            .collect();
        Self {
            all,
            candidates: Arc::new(candidates),
        }
    }

    /// The places in the list of what to offer for `query`, the closest first. A loose match has
    /// to have at least the score `least_score`.
    ///
    /// The names that begin with the query are looked for apart from the fuzzy match, which keeps
    /// only its best few and may rate a loose match of a short name above them.
    pub(crate) async fn closest(
        self: Arc<Self>,
        query: String,
        least_score: f64,
        cancel: Arc<AtomicBool>,
        executor: BackgroundExecutor,
    ) -> Vec<usize> {
        let loose = fuzzy::match_strings(
            self.candidates.clone(),
            &query,
            false,
            true,
            AT_MOST,
            cancel,
            executor.clone(),
        );
        let close = executor.spawn({
            let query = query.clone();
            async move {
                let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
                let mut close: Vec<(Closeness, usize)> = self
                    .all
                    .iter()
                    .enumerate()
                    .filter_map(|(at, one)| {
                        let closeness = one.closeness(&query);
                        let wanted = closeness != Closeness::Loose
                            || (words.len() > 1 && one.holds_every(&words));
                        wanted.then_some((closeness, at))
                    })
                    .collect();
                close.sort_unstable();
                close.truncate(AT_MOST);
                close
            }
        });
        let (loose, close) = futures::join!(loose, close);
        let loose = loose
            .into_iter()
            .filter(|matched| matched.score >= least_score)
            .map(|matched| matched.candidate_id);
        let mut offered = HashSet::new();
        close
            .into_iter()
            .map(|(_, at)| at)
            .chain(loose)
            .filter(|at| offered.insert(*at))
            .take(AT_MOST)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[test]
    fn a_name_is_exact_or_begins_with_what_was_typed_or_is_loose() {
        for (name, query, closeness) in [
            ("orders", "orders", Closeness::Exact),
            ("Orders", "oRDERS", Closeness::Exact),
            ("orders_archive", "orders", Closeness::Prefix { more: 8 }),
            ("reorders", "orders", Closeness::Loose),
            ("ord", "orders", Closeness::Loose),
            ("orders", "", Closeness::Loose),
            ("Заказы", "заказ", Closeness::Prefix { more: 1 }),
            ("UI Font Size", "ui font", Closeness::Prefix { more: 5 }),
        ] {
            assert_eq!(Closeness::of(name, query), closeness, "{name} for {query}");
        }
        for (name, query, closeness) in [
            ("orders.rs", "orders", Closeness::Exact),
            ("orders.rs", "orders.rs", Closeness::Exact),
            ("orders.rs", "order", Closeness::Prefix { more: 1 }),
            (".gitignore", "git", Closeness::Loose),
            ("Makefile", "make", Closeness::Prefix { more: 4 }),
        ] {
            assert_eq!(
                Closeness::of_a_file(name, query),
                closeness,
                "{name} for {query}"
            );
        }
        for (name, query, closeness) in [
            ("editor: format", "format", Closeness::Prefix { more: 8 }),
            ("editor: format", "editor: f", Closeness::Prefix { more: 5 }),
            ("editor: format", "mat", Closeness::Loose),
        ] {
            assert_eq!(
                Closeness::of_a_command(name, query),
                closeness,
                "{name} for {query}"
            );
        }
    }

    struct Table(&'static str);

    impl Named for Table {
        fn read_as(&self) -> Vec<String> {
            vec![self.0.to_string()]
        }

        fn closeness(&self, query: &str) -> Closeness {
            Closeness::of(self.0, query)
        }
    }

    #[gpui::test]
    async fn what_begins_with_the_query_is_never_lost_among_the_loose_matches(
        cx: &mut TestAppContext,
    ) {
        let mut names: Vec<Table> = (0..AT_MOST * 3).map(|_| Table("o_r_d_e_r")).collect();
        names.push(Table("order_lines_of_the_year_before_the_last_one"));
        names.push(Table("order"));
        let last = names.len() - 1;
        let found = Arc::new(Searched::new(names))
            .closest("order".to_string(), 0., Arc::default(), cx.executor())
            .await;
        assert_eq!(found.len(), AT_MOST);
        assert_eq!(found.get(..2), Some([last, last - 1].as_slice()));
    }
}
