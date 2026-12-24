use std::time::Duration;

use gpui::{
    Anchor, App, Context, DismissEvent, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, ParentElement, Render, ScrollHandle, Subscription, Task, WeakEntity, Window, px,
};
use project::running_work::RunningWorkRegistry;
use ui::{ButtonLike, PopoverMenu, Tooltip, WithScrollbar as _, prelude::*};
use util::time::duration_alt_display;

use crate::{HideStatusItem, StatusItemView, Workspace, WorkspaceLoadPhase, item::ItemHandle};

const A_SECOND: Duration = Duration::from_secs(1);

/// Status-bar button naming the work still in flight, and the list it opens.
///
/// The window chrome is painted before any of the start-up work finishes, so
/// without a signal a loading window looks blank and "ready" when it is not.
/// The list exists because several things run at once and the one number on
/// the button is their average: a reader who wants to know what is actually
/// holding them up, or to stop one of the things, has nowhere else to look.
pub struct SessionRestoreIndicator {
    workspace: WeakEntity<Workspace>,
    /// Draws the button again in a second. An animation would draw the whole
    /// window sixty times in that second, for minutes on end.
    ticking: Option<Task<()>>,
    _observation: Subscription,
}

struct Running {
    /// `None` for the editor's own start-up phases, which the registry knows
    /// nothing of.
    id: Option<usize>,
    name: SharedString,
    how_far: Option<f32>,
    lasts: Option<Duration>,
    can_be_stopped: bool,
    is_stopping: bool,
}

impl Running {
    fn told(&self) -> String {
        if self.is_stopping {
            return "stopping…".to_string();
        }
        let lasts = self.lasts.map(duration_alt_display);
        let how_far = self.how_far.map(in_percent);
        let told: Vec<String> = lasts.into_iter().chain(how_far).collect();
        told.join(" · ")
    }
}

fn in_percent(how_far: f32) -> String {
    format!("{}%", (how_far * 100.0).round() as u32)
}

/// Every piece of work in flight: the editor's own start-up phases, then
/// whatever else registered itself.
///
/// The phases come first and carry no cross. Loading the editor's modules
/// cannot be abandoned half way -- a window without its file tree is not a
/// window anybody asked for.
fn everything_running(workspace: &WeakEntity<Workspace>, cx: &App) -> Vec<Running> {
    let phases = workspace
        .read_with(cx, |workspace, _| {
            WorkspaceLoadPhase::ALL
                .into_iter()
                .filter(|phase| workspace.phase_is_running(*phase))
                .map(|phase| (phase.label(), workspace.how_far_through_phase(phase)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let phases = phases.into_iter().map(|(label, how_far)| Running {
        id: None,
        name: SharedString::from(label),
        how_far: Some(how_far),
        lasts: None,
        can_be_stopped: false,
        is_stopping: false,
    });
    let registered = RunningWorkRegistry::all(cx)
        .into_iter()
        .map(|(id, work)| Running {
            id: Some(id),
            name: work.name.clone(),
            how_far: work.how_far(),
            lasts: Some(work.started.elapsed()),
            can_be_stopped: work.can_be_stopped(),
            is_stopping: work.is_stopping,
        });
    phases.chain(registered).collect()
}

/// How far along everything is, as one number between zero and one.
///
/// Work with no countable end is left out of the average rather than counted
/// as nothing: a scan that cannot say how much is left would otherwise hold
/// the number down for as long as it ran, which reads as no progress at all.
fn how_far_along(running: &[Running]) -> Option<f32> {
    let known: Vec<f32> = running.iter().filter_map(|one| one.how_far).collect();
    (!known.is_empty()).then(|| known.iter().sum::<f32>() / known.len() as f32)
}

impl SessionRestoreIndicator {
    pub fn new(workspace: Entity<Workspace>, cx: &mut Context<Self>) -> Self {
        let observation = cx.observe(&workspace, |_, _, cx| cx.notify());
        Self {
            workspace: workspace.downgrade(),
            ticking: None,
            _observation: observation,
        }
    }

    fn draw_again_in_a_second(&mut self, cx: &mut Context<Self>) {
        if self.ticking.is_some() {
            return;
        }
        self.ticking = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(A_SECOND).await;
            this.update(cx, |this, cx| {
                this.ticking = None;
                cx.notify();
            })
            .ok();
        }));
    }
}

impl Render for SessionRestoreIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = everything_running(&self.workspace, cx);
        let Some(leading) = running.first() else {
            // Nothing running is nothing to say, and a button that is always
            // there but usually blank is a hole in the bar.
            return Empty.into_any_element();
        };
        self.draw_again_in_a_second(cx);

        let others = running.len() - 1;
        let button = ButtonLike::new("running-work")
            .child(
                Icon::new(IconName::ArrowCircle)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(
                div().max_w(px(260.)).child(
                    Label::new(leading.name.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .children(how_far_along(&running).map(|how_far| {
                Label::new(in_percent(how_far))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            }))
            .when(others > 0, |button| {
                // Said only when there is more than one thing, because that is
                // the only time it tells the reader anything -- and it is what
                // makes clicking worth doing.
                button.child(
                    Label::new(format!("+{others}"))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            });

        let (indicator, workspace) = (cx.entity(), self.workspace.clone());
        div()
            .id("running-work-indicator")
            .debug_selector(|| "running-work-indicator".to_string())
            .child(
                PopoverMenu::new("running-work-list")
                    .trigger_with_tooltip(button, Tooltip::text("Show what is running"))
                    .menu(move |_, cx| {
                        let workspace = workspace.clone();
                        Some(cx.new(|cx| RunningWorkList::new(&indicator, workspace, cx)))
                    })
                    .anchor(Anchor::BottomRight)
                    .attach(Anchor::TopRight),
            )
            .into_any_element()
    }
}

impl StatusItemView for SessionRestoreIndicator {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

/// What runs, for how long, how far it has got, and what stops it.
struct RunningWorkList {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    _observation: Subscription,
}

impl RunningWorkList {
    fn new(
        indicator: &Entity<SessionRestoreIndicator>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        // The button counts the seconds for both.
        let observation = cx.observe(indicator, |this, _, cx| {
            if everything_running(&this.workspace, cx).is_empty() {
                cx.emit(DismissEvent);
            }
            cx.notify();
        });
        Self {
            workspace,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            _observation: observation,
        }
    }

    fn render_row(&self, index: usize, one: &Running, cx: &mut Context<Self>) -> impl IntoElement {
        let name = one.name.clone();
        h_flex()
            .debug_selector({
                let name = one.name.clone();
                move || format!("running-work-row: {name}")
            })
            .py_0p5()
            .gap_2()
            .justify_between()
            .child(
                v_flex()
                    .id(("running-work-name", index))
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(name.clone()).size(LabelSize::Small).truncate())
                    .child(
                        Label::new(one.told())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text(name)),
            )
            // Only where stopping is something the work can actually do.
            .children(
                one.id
                    .filter(|_| one.can_be_stopped && !one.is_stopping)
                    .map(|id| {
                        IconButton::new(("stop-running-work", id), IconName::Stop)
                            .style(ButtonStyle::Outlined)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Error)
                            .tooltip(Tooltip::text("Stop"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                RunningWorkRegistry::stop(cx, id);
                                cx.notify();
                            }))
                    }),
            )
    }
}

impl EventEmitter<DismissEvent> for RunningWorkList {}

impl Focusable for RunningWorkList {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RunningWorkList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = everything_running(&self.workspace, cx);
        let rows: Vec<_> = running
            .iter()
            .enumerate()
            .map(|(index, one)| self.render_row(index, one, cx).into_any_element())
            .collect();
        v_flex()
            .key_context("RunningWorkList")
            .track_focus(&self.focus_handle)
            .debug_selector(|| "running-work-list".to_string())
            .elevation_2(cx)
            .w(px(340.))
            .child(
                v_flex()
                    .id("running-work-rows")
                    .max_h(px(320.))
                    .p_2()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .children(rows),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use fs::FakeFs;
    use gpui::{
        Bounds, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase,
        VisualTestContext, point,
    };
    use project::Project;
    use project::running_work::{RunningWorkHandle, StopWork, WORTH_TELLING_AFTER};

    use super::*;
    use crate::MultiWorkspace;

    async fn a_window_with_the_indicator(cx: &mut TestAppContext) -> VisualTestContext {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let handle = cx.entity();
            let indicator = cx.new(|cx| SessionRestoreIndicator::new(handle, cx));
            workspace.status_bar().update(cx, |status_bar, cx| {
                status_bar.add_right_item(indicator, window, cx);
            });
        });
        cx.run_until_parked();
        cx
    }

    fn started(
        name: &str,
        stop: Option<StopWork>,
        cx: &mut VisualTestContext,
    ) -> RunningWorkHandle {
        cx.update(|_, cx| RunningWorkRegistry::add(cx, name.to_string(), stop))
    }

    fn after(time: Duration, cx: &mut VisualTestContext) {
        cx.executor().advance_clock(time);
        cx.run_until_parked();
    }

    fn is_inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
        inner.origin.x >= outer.origin.x
            && inner.origin.y >= outer.origin.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }

    #[gpui::test]
    async fn what_runs_is_listed_and_stopped_from_the_status_bar(cx: &mut TestAppContext) {
        let mut cx = a_window_with_the_indicator(cx).await;
        let cx = &mut cx;
        let asked = Arc::new(AtomicUsize::new(0));
        let stop: StopWork = Arc::new({
            let asked = asked.clone();
            move |_| {
                asked.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut running: Vec<_> = (0..12)
            .map(|number| started(&format!("An index {number}"), None, cx))
            .collect();
        running.push(started("An export", Some(stop), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("running-work-indicator").is_none());

        after(WORTH_TELLING_AFTER, cx);
        let button = cx
            .debug_bounds("running-work-indicator")
            .expect("the button in the status bar");
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        let list = cx.debug_bounds("running-work-list").expect("the list");
        let window = cx.update(|window, _| Bounds {
            origin: point(px(0.), px(0.)),
            size: window.viewport_size(),
        });
        assert!(is_inside(list, window), "{list:?} in {window:?}");
        let first = cx
            .debug_bounds("running-work-row: An index 0")
            .expect("the first row");
        assert!(is_inside(first, list), "{first:?} in {list:?}");

        // Down to the end, and back.
        for (wheel, row) in [
            (px(-2000.), "running-work-row: An export"),
            (px(2000.), "running-work-row: An index 0"),
            (px(-2000.), "running-work-row: An export"),
        ] {
            cx.simulate_event(ScrollEvent {
                position: list.center(),
                delta: ScrollDelta::Pixels(point(px(0.), wheel)),
                touch_phase: TouchPhase::Moved,
                ..Default::default()
            });
            cx.run_until_parked();
            let row_at = cx.debug_bounds(row).expect("the row");
            assert!(is_inside(row_at, list), "{row}: {row_at:?} in {list:?}");
        }

        let stop = cx.debug_bounds("ICON-Stop").expect("what stops the export");
        assert!(is_inside(stop, list), "{stop:?} in {list:?}");
        cx.simulate_click(stop.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert!(
            cx.debug_bounds("ICON-Stop").is_none(),
            "what is stopping already is not stopped again"
        );
        assert!(cx.debug_bounds("running-work-row: An export").is_some());

        drop(running);
        after(A_SECOND, cx);
        assert!(cx.debug_bounds("running-work-indicator").is_none());
        assert!(cx.debug_bounds("running-work-list").is_none());
    }

    #[test]
    fn what_cannot_be_counted_is_left_out_of_the_number() {
        let one = |how_far, lasts, is_stopping| Running {
            id: Some(1),
            name: "An index".into(),
            how_far,
            lasts,
            can_be_stopped: true,
            is_stopping,
        };
        let a_while = Some(Duration::from_secs(65));
        assert_eq!(how_far_along(&[one(None, None, false)]), None);
        assert_eq!(
            how_far_along(&[
                one(None, None, false),
                one(Some(0.5), None, false),
                one(Some(1.), None, false)
            ]),
            Some(0.75)
        );
        assert_eq!(one(None, a_while, false).told(), "1m 5s");
        assert_eq!(one(Some(0.4), a_while, false).told(), "1m 5s · 40%");
        assert_eq!(one(Some(0.4), None, false).told(), "40%");
        assert_eq!(one(Some(0.4), a_while, true).told(), "stopping…");
    }
}
