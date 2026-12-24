use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use collections::HashMap;
use gpui::{App, Global, SharedString};

/// Work that ends sooner is not listed: a linter is done before its name could be read, and
/// it runs after every save.
pub const WORTH_TELLING_AFTER: Duration = Duration::from_millis(1500);

/// Asks a piece of work to stop.
pub type StopWork = Arc<dyn Fn(&mut App) + Send + Sync>;

/// One piece of work the editor is doing that a reader may be waiting on, or that keeps the
/// machine busy.
pub struct RunningWork {
    /// What it is, in the reader's terms: "Exporting to people.csv", not
    /// "ExportTask".
    pub name: SharedString,
    pub started: Instant,
    /// `None` for work that cannot be stopped, and it is why this is an
    /// `Option` rather than a closure that shrugs: a cross that does nothing
    /// is worse than no cross at all.
    stop: Option<StopWork>,
    /// A stop was asked for, and the work is on its way to the end.
    pub is_stopping: bool,
    progress: Progress,
    is_worth_telling: bool,
    /// Dead once the registration is dropped, which is how work that ended
    /// without anyone saying so leaves the list.
    alive: Weak<()>,
}

impl RunningWork {
    /// How far it has got, between zero and one. Nothing where the work has no
    /// countable end -- a scan finds out how much there is as it goes, and a
    /// bar that guesses is worse than no bar.
    pub fn how_far(&self) -> Option<f32> {
        self.progress.get()
    }

    pub fn can_be_stopped(&self) -> bool {
        self.stop.is_some()
    }
}

/// How far a piece of work has got, to be told from whatever thread does it.
#[derive(Clone)]
pub struct Progress(Arc<AtomicU32>);

impl Progress {
    const UNKNOWN: u32 = u32::MAX;
    const ALL_OF_IT: f32 = 10_000.0;

    fn unknown() -> Self {
        Self(Arc::new(AtomicU32::new(Self::UNKNOWN)))
    }

    pub fn set(&self, how_far: f32) {
        let how_far = (how_far.clamp(0.0, 1.0) * Self::ALL_OF_IT) as u32;
        self.0.store(how_far, Ordering::Relaxed);
    }

    fn get(&self) -> Option<f32> {
        match self.0.load(Ordering::Relaxed) {
            Self::UNKNOWN => None,
            how_far => Some(how_far as f32 / Self::ALL_OF_IT),
        }
    }
}

/// What the editor is doing right now, so that one list can show all of it.
///
/// Registered by whoever starts the work, because only they know what it is
/// called and whether it can be stopped. The list reads; it never guesses.
#[derive(Default)]
pub struct RunningWorkRegistry {
    work: HashMap<usize, RunningWork>,
    next: usize,
}

impl Global for RunningWorkRegistry {}

/// A registration that ends when it is dropped.
///
/// Held by whoever started the work, so that work which ends -- normally, by
/// failing, or by having its task dropped mid-flight -- leaves the list with
/// nobody having to remember to say so. A list of work that finished ten
/// minutes ago is worse than an empty one.
#[must_use = "the work is listed for as long as this is held"]
pub struct RunningWorkHandle {
    progress: Progress,
    /// Never read, and that is the point: the registry holds a weak reference
    /// to it, so this being dropped is what ends the registration.
    _alive: Arc<()>,
}

impl RunningWorkHandle {
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }
}

impl RunningWorkRegistry {
    /// Registers work, and hands back the registration that ends it.
    pub fn add(
        cx: &mut App,
        name: impl Into<SharedString>,
        stop: Option<StopWork>,
    ) -> RunningWorkHandle {
        let alive = Arc::new(());
        let progress = Progress::unknown();
        let registry = cx.default_global::<Self>();
        registry.forget_what_ended();
        let id = registry.next;
        registry.next += 1;
        registry.work.insert(
            id,
            RunningWork {
                name: name.into(),
                started: Instant::now(),
                stop,
                is_stopping: false,
                progress: progress.clone(),
                is_worth_telling: false,
                alive: Arc::downgrade(&alive),
            },
        );
        let is_alive = Arc::downgrade(&alive);
        cx.spawn(async move |cx| {
            cx.background_executor().timer(WORTH_TELLING_AFTER).await;
            if is_alive.strong_count() == 0 {
                return;
            }
            cx.update(|cx| {
                if let Some(work) = cx.default_global::<Self>().work.get_mut(&id) {
                    work.is_worth_telling = true;
                    cx.refresh_windows();
                }
            });
        })
        .detach();
        RunningWorkHandle {
            progress,
            _alive: alive,
        }
    }

    /// Everything that has been running for a while, oldest first, so that a
    /// list of it does not reorder itself under the reader's pointer.
    ///
    /// Work whose registration has been dropped is left out here rather than
    /// removed, because reading must not need `&mut App` -- a list reads this
    /// while drawing.
    pub fn all(cx: &App) -> Vec<(usize, &RunningWork)> {
        let Some(registry) = cx.try_global::<Self>() else {
            return Vec::new();
        };
        let mut listed: Vec<(usize, &RunningWork)> = registry
            .work
            .iter()
            .filter(|(_, work)| work.is_worth_telling && work.alive.strong_count() > 0)
            .map(|(id, work)| (*id, work))
            .collect();
        listed.sort_by_key(|(id, _)| *id);
        listed
    }

    /// Asks one piece of work to stop. Does nothing where it cannot be
    /// stopped, or where it has already ended -- both of which a reader can
    /// reach by clicking a cross a moment too late.
    pub fn stop(cx: &mut App, id: usize) {
        let registry = cx.default_global::<Self>();
        registry.forget_what_ended();
        let stop = registry.work.get_mut(&id).and_then(|work| {
            work.is_stopping |= work.stop.is_some();
            work.stop.clone()
        });
        if let Some(stop) = stop {
            stop(cx);
        }
    }

    fn forget_what_ended(&mut self) {
        self.work.retain(|_, work| work.alive.strong_count() > 0);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use gpui::TestAppContext;

    use super::*;

    fn listed(cx: &mut TestAppContext) -> Vec<(String, Option<f32>, bool, bool)> {
        cx.run_until_parked();
        cx.update(|cx| {
            RunningWorkRegistry::all(cx)
                .into_iter()
                .map(|(_, work)| {
                    (
                        work.name.to_string(),
                        work.how_far(),
                        work.can_be_stopped(),
                        work.is_stopping,
                    )
                })
                .collect()
        })
    }

    #[gpui::test]
    fn what_takes_a_while_is_listed_until_it_ends(cx: &mut TestAppContext) {
        let short = cx.update(|cx| RunningWorkRegistry::add(cx, "a linter", None));
        let long = cx.update(|cx| RunningWorkRegistry::add(cx, "an index", None));
        assert_eq!(listed(cx), []);
        drop(short);
        cx.executor().advance_clock(WORTH_TELLING_AFTER);
        assert_eq!(listed(cx), [("an index".to_string(), None, false, false)]);

        let progress = long.progress();
        std::thread::spawn(move || progress.set(0.25))
            .join()
            .expect("the thread ends");
        assert_eq!(
            listed(cx),
            [("an index".to_string(), Some(0.25), false, false)]
        );
        drop(long);
        assert_eq!(listed(cx), []);
    }

    #[gpui::test]
    fn work_is_asked_to_stop_and_stays_until_it_has(cx: &mut TestAppContext) {
        let asked = Arc::new(AtomicUsize::new(0));
        let stop: StopWork = Arc::new({
            let asked = asked.clone();
            move |_| {
                asked.fetch_add(1, Ordering::Relaxed);
            }
        });
        let endless = cx.update(|cx| RunningWorkRegistry::add(cx, "an index", None));
        let export = cx.update(|cx| RunningWorkRegistry::add(cx, "an export", Some(stop)));
        cx.executor().advance_clock(WORTH_TELLING_AFTER);
        cx.run_until_parked();
        cx.update(|cx| {
            let all: Vec<usize> = RunningWorkRegistry::all(cx)
                .iter()
                .map(|(id, _)| *id)
                .collect();
            for id in all {
                RunningWorkRegistry::stop(cx, id);
            }
        });
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert_eq!(
            listed(cx),
            [
                ("an index".to_string(), None, false, false),
                ("an export".to_string(), None, true, true)
            ]
        );
        drop((endless, export));
        assert_eq!(listed(cx), []);
    }
}
