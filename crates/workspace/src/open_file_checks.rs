use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use collections::{HashMap, HashSet};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, Task, WeakEntity};
use language::Buffer;
use parking_lot::Mutex;

use crate::item::{ItemBufferKind, ItemHandle};
use crate::{Event, Workspace};

/// The largest file, in bytes, the editor's own checks read. A larger one is
/// data or generated, and reading it takes longer than the pause it is read in.
pub const LARGEST_FILE_CHECKED: usize = 1024 * 1024;

/// How many checks run at a time, over all of their kinds and all windows.
const WORKERS: usize = 2;

impl Workspace {
    /// The files that have a tab of their own. A project search opens every file
    /// it finds something in, and nobody reads those as files.
    pub fn open_files(&self, cx: &App) -> Vec<Entity<Buffer>> {
        let ids: HashSet<EntityId> = self
            .items(cx)
            .flat_map(|item| file_ids_of(item.as_ref(), cx))
            .collect();
        self.buffers_among(&ids, cx)
    }

    fn buffers_among(&self, ids: &HashSet<EntityId>, cx: &App) -> Vec<Entity<Buffer>> {
        if ids.is_empty() {
            return Vec::new();
        }
        self.project()
            .read(cx)
            .buffer_store()
            .read(cx)
            .buffers()
            .filter(|buffer| ids.contains(&buffer.entity_id()))
            .collect()
    }

    fn is_file_on_screen(&self, file: EntityId, cx: &App) -> bool {
        self.panes().iter().any(|pane| {
            pane.read(cx)
                .active_item()
                .is_some_and(|item| file_ids_of(item.as_ref(), cx).contains(&file))
        })
    }
}

fn file_ids_of(item: &dyn ItemHandle, cx: &App) -> Vec<EntityId> {
    if item.buffer_kind(cx) != ItemBufferKind::Singleton {
        return Vec::new();
    }
    item.project_item_model_ids(cx).into_vec()
}

/// Calls `on_file` once for each file that has a tab, now and later.
pub fn watch_open_files(
    workspace: &mut Workspace,
    cx: &mut Context<Workspace>,
    on_file: impl Fn(&Entity<Buffer>, &mut Context<Workspace>) + 'static,
) {
    let known: Rc<RefCell<HashSet<EntityId>>> = Rc::default();
    let watch = move |buffers: Vec<Entity<Buffer>>, cx: &mut Context<Workspace>| {
        for buffer in buffers {
            let id = buffer.entity_id();
            if !known.borrow_mut().insert(id) {
                continue;
            }
            cx.observe_release(&buffer, {
                let known = known.clone();
                move |_, _, _| {
                    known.borrow_mut().remove(&id);
                }
            })
            .detach();
            on_file(&buffer, cx);
        }
    };
    watch(workspace.open_files(cx), cx);
    cx.subscribe_self(move |workspace, event: &Event, cx| {
        if let Event::ItemAdded { item } = event {
            let ids = file_ids_of(item.as_ref(), cx).into_iter().collect();
            watch(workspace.buffers_among(&ids, cx), cx);
        }
    })
    .detach();
}

/// The check in flight for each file. A newer one replaces it, and so cancels
/// it. One per file rather than one in total: two files must not cancel each
/// other.
#[derive(Clone, Default)]
pub struct ChecksInFlight(Rc<RefCell<HashMap<EntityId, Task<()>>>>);

impl ChecksInFlight {
    pub fn replace(&self, file: EntityId, check: Task<()>) {
        self.0.borrow_mut().insert(file, check);
    }

    pub fn stop_when_closed(&self, buffer: &Entity<Buffer>, cx: &mut Context<Workspace>) {
        let in_flight = self.0.clone();
        let id = buffer.entity_id();
        cx.observe_release(buffer, move |_, _, _| {
            in_flight.borrow_mut().remove(&id);
        })
        .detach();
    }
}

/// Runs `check` in the background when its turn comes. Files on screen go
/// first. Dropping the task gives up its place, so a check that was replaced
/// before it started costs nothing.
pub fn check_in_turn<R: Send + 'static>(
    workspace: &WeakEntity<Workspace>,
    file: EntityId,
    check: impl Future<Output = R> + Send + 'static,
    cx: &mut AsyncApp,
) -> Task<R> {
    let is_on_screen = workspace
        .read_with(cx, |workspace, cx| workspace.is_file_on_screen(file, cx))
        .unwrap_or(false);
    let queue = cx.update(|cx| cx.default_global::<CheckQueue>().clone());
    cx.background_spawn(async move {
        let _turn = queue.turn(is_on_screen).await;
        check.await
    })
}

#[derive(Clone, Default)]
struct CheckQueue(Arc<Mutex<QueueState>>);

impl Global for CheckQueue {}

#[derive(Default)]
struct QueueState {
    running: usize,
    on_screen: VecDeque<oneshot::Sender<Turn>>,
    behind: VecDeque<oneshot::Sender<Turn>>,
}

impl QueueState {
    fn next_waiting(&mut self) -> Option<oneshot::Sender<Turn>> {
        loop {
            let next = self
                .on_screen
                .pop_front()
                .or_else(|| self.behind.pop_front())?;
            if !next.is_canceled() {
                return Some(next);
            }
        }
    }
}

impl CheckQueue {
    async fn turn(&self, is_on_screen: bool) -> Turn {
        loop {
            let turn = {
                let mut state = self.0.lock();
                if state.running < WORKERS {
                    state.running += 1;
                    return Turn(self.clone());
                }
                let (sender, receiver) = oneshot::channel();
                if is_on_screen {
                    state.on_screen.push_back(sender);
                } else {
                    state.behind.push_back(sender);
                }
                receiver
            };
            if let Ok(turn) = turn.await {
                return turn;
            }
        }
    }
}

/// One of the [`WORKERS`] places, handed to the next in line when dropped.
struct Turn(CheckQueue);

impl Drop for Turn {
    fn drop(&mut self) {
        let next = {
            let mut state = self.0.0.lock();
            let next = state.next_waiting();
            if next.is_none() {
                state.running -= 1;
            }
            next
        };
        if let Some(next) = next {
            // One that was cancelled just now hands the place back, and
            // dropping that passes it on to the one after.
            drop(next.send(Turn(self.0.clone())));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use fs::FakeFs;
    use gpui::{
        EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement as _, Render,
        SharedString, TestAppContext, Window, div,
    };
    use project::Project;
    use serde_json::json;
    use util::path;

    use super::*;
    use crate::item::Item;

    struct FileTab {
        buffer: Entity<Buffer>,
        kind: ItemBufferKind,
        focus_handle: FocusHandle,
    }

    impl Render for FileTab {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child("a file")
        }
    }

    impl Focusable for FileTab {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl EventEmitter<()> for FileTab {}

    impl Item for FileTab {
        type Event = ();

        fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
            "a file".into()
        }

        fn for_each_project_item(
            &self,
            cx: &App,
            each: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
        ) {
            each(self.buffer.entity_id(), self.buffer.read(cx));
        }

        fn buffer_kind(&self, _: &App) -> ItemBufferKind {
            self.kind
        }
    }

    #[gpui::test]
    async fn only_files_with_a_tab_of_their_own_are_watched(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let files: serde_json::Map<String, serde_json::Value> = (0..200)
            .map(|at| (format!("{at}.txt"), json!("text")))
            .collect();
        fs.insert_tree(path!("/project"), serde_json::Value::Object(files))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let watched: Rc<RefCell<Vec<EntityId>>> = Rc::default();
        workspace.update(cx, |workspace, cx| {
            let watched = watched.clone();
            watch_open_files(workspace, cx, move |buffer, _| {
                watched.borrow_mut().push(buffer.entity_id());
            });
        });

        let mut buffers = Vec::new();
        for at in 0..200 {
            let opened = project.update(cx, |project, cx| {
                project.open_local_buffer(format!("{}/{at}.txt", path!("/project")), cx)
            });
            buffers.push(opened.await.expect("the file opens"));
        }
        cx.run_until_parked();
        assert_eq!(
            watched.borrow().len(),
            0,
            "two hundred files a search opened"
        );

        for (kind, expected) in [
            (ItemBufferKind::Multibuffer, Vec::new()),
            (ItemBufferKind::Singleton, vec![buffers[7].entity_id()]),
            (ItemBufferKind::Singleton, vec![buffers[7].entity_id()]),
        ] {
            workspace.update_in(cx, |workspace, window, cx| {
                let tab = cx.new(|cx| FileTab {
                    buffer: buffers[7].clone(),
                    kind,
                    focus_handle: cx.focus_handle(),
                });
                workspace.add_item_to_active_pane(Box::new(tab), None, true, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(*watched.borrow(), expected, "after a {kind:?} tab");
        }
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.open_files(cx).len(), 1);
            assert!(workspace.is_file_on_screen(buffers[7].entity_id(), cx));
            assert!(!workspace.is_file_on_screen(buffers[8].entity_id(), cx));
        });
    }

    #[gpui::test]
    async fn no_more_checks_run_at_once_than_there_are_workers(cx: &mut TestAppContext) {
        let queue = CheckQueue::default();
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let checks: Vec<Task<()>> = (0..200)
            .map(|_| {
                let (queue, running) = (queue.clone(), running.clone());
                let (most, finished) = (most.clone(), finished.clone());
                let executor = cx.background_executor.clone();
                cx.background_executor.spawn(async move {
                    let _turn = queue.turn(false).await;
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    executor.timer(Duration::from_millis(1)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    finished.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for _ in 0..200 {
            cx.executor().advance_clock(Duration::from_millis(1));
            cx.run_until_parked();
        }
        assert_eq!(finished.load(Ordering::SeqCst), 200);
        assert_eq!(most.load(Ordering::SeqCst), WORKERS);
        assert_eq!(queue.0.lock().running, 0);
        drop(checks);
    }

    #[gpui::test]
    async fn a_file_on_screen_goes_first_and_a_cancelled_check_never_runs(cx: &mut TestAppContext) {
        let queue = CheckQueue::default();
        let busy = [queue.turn(false).await, queue.turn(false).await];
        let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let start = |name: &'static str, is_on_screen: bool| {
            let (queue, order) = (queue.clone(), order.clone());
            let check = cx.background_executor.spawn(async move {
                let _turn = queue.turn(is_on_screen).await;
                order.lock().push(name);
            });
            cx.run_until_parked();
            check
        };
        let behind = start("behind", false);
        let cancelled = start("cancelled", true);
        let on_screen = start("on screen", true);
        drop(cancelled);
        cx.run_until_parked();

        let [first, second] = busy;
        drop(first);
        on_screen.await;
        behind.await;
        drop(second);
        assert_eq!(*order.lock(), vec!["on screen", "behind"]);
        assert_eq!(queue.0.lock().running, 0);
    }
}
