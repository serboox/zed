use std::{any::Any, fmt::Debug, ops::Not, sync::Arc, time::Duration};
use web_time::Instant;

use gpui::{
    Along, Anchor, App, AppContext as _, Axis as ScrollbarAxis, BorderStyle, Bounds, ContentMask,
    Context, Corners, CursorStyle, DispatchPhase, Div, Edges, Element, ElementId, Entity, EntityId,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InteractiveElement, IntoElement, IsZero,
    LayoutId, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    Pixels, Point, Position, Render, ScrollEvent, ScrollHandle, Size, Stateful,
    StatefulInteractiveElement, Style, StyleRefinement, Styled, Subscription, Task,
    UniformListDecoration, UniformListScrollHandle, Window, ease_in_out, fill,
    prelude::FluentBuilder as _, px, quad, relative, size,
};
use gpui_util::ResultExt;
use smallvec::SmallVec;
use theme::{ActiveTheme as _, Theme};

use std::ops::Range;

use crate::{
    scrollbars::{ScrollbarAutoHide, ScrollbarVisibility, ShowScrollbar},
    utils::inner_corner_radius,
};

const SCROLLBAR_HIDE_DELAY_INTERVAL: Duration = Duration::from_secs(1);
const SCROLLBAR_HIDE_DURATION: Duration = Duration::from_millis(400);
const SCROLLBAR_SHOW_DURATION: Duration = Duration::from_millis(50);

pub const EDITOR_SCROLLBAR_WIDTH: Pixels = ScrollbarStyle::Editor.to_pixels();
const SCROLLBAR_PADDING: Pixels = px(4.);
const BORDER_WIDTH: Pixels = px(1.);

pub mod scrollbars {
    use gpui::{App, Global};
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    /// When to show the scrollbar in the editor.
    ///
    /// Default: auto
    #[derive(Copy, Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum ShowScrollbar {
        /// Show the scrollbar if there's important information or
        /// follow the system's configured behavior.
        #[default]
        Auto,
        /// Match the system's configured behavior.
        System,
        /// Always show the scrollbar.
        Always,
        /// Never show the scrollbar.
        Never,
    }

    pub trait ScrollbarVisibility: 'static {
        fn visibility(&self, cx: &App) -> ShowScrollbar;
    }

    #[derive(Default)]
    pub struct ScrollbarAutoHide(pub bool);

    impl ScrollbarAutoHide {
        pub fn should_hide(&self) -> bool {
            self.0
        }
    }

    impl Global for ScrollbarAutoHide {}
}

fn get_scrollbar_state<T>(
    mut config: Scrollbars<T>,
    parent_style: &StyleRefinement,
    caller_location: &'static std::panic::Location,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ScrollbarStateWrapper<T>>
where
    T: ScrollableHandle,
{
    let element_id = config.id.take().unwrap_or_else(|| caller_location.into());
    let track_color = config.track_color;
    let theme = config.theme.clone();
    let track_corner_radii = inner_corner_radii(parent_style, window.rem_size());
    let has_border = config.border;
    let reveal_policy = config.reveal_policy;

    let state = window.use_keyed_state(element_id, cx, |_, cx| {
        let parent_id = cx.entity_id();
        ScrollbarStateWrapper(
            cx.new(|cx| ScrollbarState::new_from_config(config, track_corner_radii, parent_id, cx)),
        )
    });

    state.update(cx, |state, cx| {
        state.0.update(cx, |state, _cx| {
            state.update_colors(track_color, has_border);
            state.theme = theme;
            state.track_corner_radii = track_corner_radii;
            state.reveal_policy = reveal_policy;
        })
    });
    state
}

pub trait WithScrollbar: Sized {
    type Output;

    /// The scrollbar tracks are rounded to fit the element's corner radii and borders,
    /// which are read when this is called, so set them beforehand.
    fn custom_scrollbars<T>(
        self,
        config: Scrollbars<T>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::Output
    where
        T: ScrollableHandle;

    // TODO: account for these cases properly
    // #[track_caller]
    // fn horizontal_scrollbar(self, window: &mut Window, cx: &mut App) -> Self::Output {
    //     self.custom_scrollbars(
    //         Scrollbars::new(ScrollAxes::Horizontal).ensure_id(core::panic::Location::caller()),
    //         window,
    //         cx,
    //     )
    // }

    // #[track_caller]
    // fn vertical_scrollbar(self, window: &mut Window, cx: &mut App) -> Self::Output {
    //     self.custom_scrollbars(
    //         Scrollbars::new(ScrollAxes::Vertical).ensure_id(core::panic::Location::caller()),
    //         window,
    //         cx,
    //     )
    // }

    #[track_caller]
    fn vertical_scrollbar_for<ScrollHandle: ScrollableHandle + Clone>(
        self,
        scroll_handle: &ScrollHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::Output {
        self.custom_scrollbars(
            Scrollbars::new(ScrollAxes::Vertical)
                .tracked_scroll_handle(scroll_handle)
                .ensure_id(core::panic::Location::caller()),
            window,
            cx,
        )
    }
}

impl WithScrollbar for Stateful<Div> {
    type Output = Self;

    #[track_caller]
    fn custom_scrollbars<T>(
        mut self,
        config: Scrollbars<T>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::Output
    where
        T: ScrollableHandle,
    {
        let scrollbar = get_scrollbar_state(
            config,
            self.style(),
            std::panic::Location::caller(),
            window,
            cx,
        );
        render_scrollbar(scrollbar, self, cx)
    }
}

impl WithScrollbar for Div {
    type Output = Stateful<Div>;

    #[track_caller]
    fn custom_scrollbars<T>(
        mut self,
        config: Scrollbars<T>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::Output
    where
        T: ScrollableHandle,
    {
        let scrollbar = get_scrollbar_state(
            config,
            self.style(),
            std::panic::Location::caller(),
            window,
            cx,
        );
        // We know this ID stays consistent as long as the element is rendered for
        // consecutive frames, which is sufficient for our use case here
        let scrollbar_entity_id = scrollbar.entity_id();

        render_scrollbar(
            scrollbar,
            self.id(("track-scroll", scrollbar_entity_id)),
            cx,
        )
    }
}

/// Content masks are rectangular, so the parent's rounded corners don't clip the track.
/// Rounding the track by the parent's inner radii keeps it from showing past the parent's border.
fn inner_corner_radii(style: &StyleRefinement, rem_size: Pixels) -> Corners<Pixels> {
    let to_pixels =
        |length: Option<gpui::AbsoluteLength>| length.unwrap_or_default().to_pixels(rem_size);
    let radii = &style.corner_radii;
    let borders = &style.border_widths;
    let top = to_pixels(borders.top);
    let right = to_pixels(borders.right);
    let bottom = to_pixels(borders.bottom);
    let left = to_pixels(borders.left);
    let inner = |radius, border_a: Pixels, border_b: Pixels| {
        inner_corner_radius(
            to_pixels(radius),
            border_a.max(border_b),
            Pixels::ZERO,
            Pixels::ZERO,
        )
    };
    Corners {
        top_left: inner(radii.top_left, top, left),
        top_right: inner(radii.top_right, top, right),
        bottom_right: inner(radii.bottom_right, bottom, right),
        bottom_left: inner(radii.bottom_left, bottom, left),
    }
}

fn render_scrollbar<T>(
    scrollbar: Entity<ScrollbarStateWrapper<T>>,
    div: Stateful<Div>,
    cx: &App,
) -> Stateful<Div>
where
    T: ScrollableHandle,
{
    let state = &scrollbar.read(cx).0;

    div.when_some(state.read(cx).handle_to_track(), |this, handle| {
        this.track_scroll(handle).when_some(
            state.read(cx).visible_axes(),
            |this, axes| match axes {
                ScrollAxes::Horizontal => this.overflow_x_scroll(),
                ScrollAxes::Vertical => this.overflow_y_scroll(),
                ScrollAxes::Both => this.overflow_scroll(),
            },
        )
    })
    .when_some(
        state
            .read(cx)
            .space_to_reserve_for(ScrollbarAxis::Horizontal),
        |this, space| this.pb(space),
    )
    .when_some(
        state.read(cx).space_to_reserve_for(ScrollbarAxis::Vertical),
        |this, space| this.pr(space),
    )
    .child(state.clone())
}

impl<T: ScrollableHandle> UniformListDecoration for ScrollbarStateWrapper<T> {
    fn compute(
        &self,
        _visible_range: Range<usize>,
        _bounds: Bounds<Pixels>,
        _scroll_offset: Point<Pixels>,
        _item_height: Pixels,
        _item_count: usize,
        _window: &mut Window,
        _cx: &mut App,
    ) -> gpui::AnyElement {
        ScrollbarElement {
            state: self.0.clone(),
        }
        .into_any_element()
    }
}

// impl WithScrollbar for UniformList {
//     type Output = Self;

//     #[track_caller]
//     fn custom_scrollbars<S, T>(
//         self,
//         config: Scrollbars<S, T>,
//         window: &mut Window,
//         cx: &mut App,
//     ) -> Self::Output
//     where
//         S: ScrollbarVisibilitySetting,
//         T: ScrollableHandle,
//     {
//         let scrollbar = get_scrollbar_state(config, std::panic::Location::caller(), window, cx);
//         self.when_some(
//             scrollbar.read_with(cx, |wrapper, cx| {
//                 wrapper
//                     .0
//                     .read(cx)
//                     .handle_to_track::<UniformListScrollHandle>()
//                     .cloned()
//             }),
//             |this, handle| this.track_scroll(handle),
//         )
//         .with_decoration(scrollbar)
//     }
// }

#[derive(Copy, Clone, PartialEq, Eq)]
enum ShowBehavior {
    Always,
    Autohide,
    Never,
}

impl ShowBehavior {
    fn from_setting(setting: ShowScrollbar, cx: &App) -> Self {
        match setting {
            ShowScrollbar::Never => Self::Never,
            ShowScrollbar::Auto => Self::Autohide,
            ShowScrollbar::System => {
                if cx
                    .try_global::<ScrollbarAutoHide>()
                    .is_some_and(ScrollbarAutoHide::should_hide)
                {
                    Self::Autohide
                } else {
                    Self::Always
                }
            }
            ShowScrollbar::Always => Self::Always,
        }
    }
}

pub enum ScrollAxes {
    Horizontal,
    Vertical,
    Both,
}

impl ScrollAxes {
    fn apply_to<T>(self, point: Point<T>, value: T) -> Point<T>
    where
        T: Debug + Default + PartialEq + Clone,
    {
        match self {
            Self::Horizontal => point.apply_along(ScrollbarAxis::Horizontal, |_| value.clone()),
            Self::Vertical => point.apply_along(ScrollbarAxis::Vertical, |_| value.clone()),
            Self::Both => Point::new(value.clone(), value),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
enum ReservedSpace {
    #[default]
    None,
    Thumb,
    Track,
    StableTrack,
}

impl ReservedSpace {
    fn is_visible(&self) -> bool {
        *self != ReservedSpace::None
    }

    fn needs_scroll_track(&self) -> bool {
        matches!(self, Self::Track | Self::StableTrack)
    }

    fn needs_space_reserved(&self, max_offset: Pixels) -> bool {
        match self {
            Self::StableTrack => true,
            Self::Track => !max_offset.is_zero(),
            _ => false,
        }
    }
}

#[derive(Clone)]
enum Handle<T: ScrollableHandle> {
    Tracked(T),
    Untracked(fn() -> T),
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum ScrollbarStyle {
    #[default]
    Regular,
    Editor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollbarRevealPolicy {
    #[default]
    ScrollOrContentChange,
    ScrollOnly,
}

impl ScrollbarRevealPolicy {
    fn should_reveal(self, geometry_changed: bool, scroll_position_changed: bool) -> bool {
        match self {
            Self::ScrollOrContentChange => geometry_changed,
            Self::ScrollOnly => scroll_position_changed,
        }
    }
}

impl ScrollbarStyle {
    pub const fn to_pixels(&self) -> Pixels {
        match self {
            ScrollbarStyle::Regular => px(6.),
            ScrollbarStyle::Editor => px(15.),
        }
    }
}

#[derive(Clone)]
pub struct Scrollbars<T: ScrollableHandle = ScrollHandle> {
    id: Option<ElementId>,
    get_visibility: fn(&App) -> ShowScrollbar,
    tracked_entity: Option<Option<EntityId>>,
    scrollable_handle: Handle<T>,
    visibility: Point<ReservedSpace>,
    style: Option<ScrollbarStyle>,
    reveal_policy: ScrollbarRevealPolicy,
    track_color: Option<Hsla>,
    theme: Option<Arc<Theme>>,
    border: bool,
}

impl Scrollbars {
    pub fn new(show_along: ScrollAxes) -> Self {
        Self::new_with_setting(show_along, |_| ShowScrollbar::default())
    }

    pub fn always_visible(show_along: ScrollAxes) -> Self {
        Self::new_with_setting(show_along, |_| ShowScrollbar::Always)
    }

    pub fn for_settings<S: ScrollbarVisibility + Default>() -> Scrollbars {
        Scrollbars::new_with_setting(ScrollAxes::Both, |cx| S::default().visibility(cx))
    }
}

impl Scrollbars {
    fn new_with_setting(show_along: ScrollAxes, get_visibility: fn(&App) -> ShowScrollbar) -> Self {
        Self {
            id: None,
            get_visibility,
            scrollable_handle: Handle::Untracked(ScrollHandle::new),
            tracked_entity: None,
            visibility: show_along.apply_to(Default::default(), ReservedSpace::Thumb),
            style: None,
            reveal_policy: ScrollbarRevealPolicy::default(),
            track_color: None,
            theme: None,
            border: false,
        }
    }
}

impl<ScrollHandle: ScrollableHandle> Scrollbars<ScrollHandle> {
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }

    fn ensure_id(mut self, id: impl Into<ElementId>) -> Self {
        if self.id.is_none() {
            self.id = Some(id.into());
        }
        self
    }

    /// Notify the current context whenever this scrollbar gets a scroll event
    pub fn notify_content(mut self) -> Self {
        self.tracked_entity = Some(None);
        self
    }

    /// Set a parent model which should be notified whenever this scrollbar gets a scroll event.
    pub fn tracked_entity(mut self, entity_id: EntityId) -> Self {
        self.tracked_entity = Some(Some(entity_id));
        self
    }

    pub fn tracked_scroll_handle<TrackedHandle: ScrollableHandle>(
        self,
        tracked_scroll_handle: &TrackedHandle,
    ) -> Scrollbars<TrackedHandle> {
        let Self {
            id,
            tracked_entity: tracked_entity_id,
            visibility,
            get_visibility,
            track_color,
            theme,
            border,
            style,
            reveal_policy,
            ..
        } = self;

        Scrollbars {
            scrollable_handle: Handle::Tracked(tracked_scroll_handle.clone()),
            id,
            tracked_entity: tracked_entity_id,
            visibility,
            track_color,
            theme,
            border,
            get_visibility,
            style,
            reveal_policy,
        }
    }

    pub fn show_along(mut self, along: ScrollAxes) -> Self {
        self.visibility = along.apply_to(self.visibility, ReservedSpace::Thumb);
        self
    }

    pub fn style(mut self, style: ScrollbarStyle) -> Self {
        self.style = Some(style);
        self
    }

    pub fn reveal_policy(mut self, reveal_policy: ScrollbarRevealPolicy) -> Self {
        self.reveal_policy = reveal_policy;
        self
    }

    pub fn with_track_along(mut self, along: ScrollAxes, background_color: Hsla) -> Self {
        self.visibility = along.apply_to(self.visibility, ReservedSpace::Track);
        self.track_color = Some(background_color);
        self
    }

    pub fn theme(mut self, theme: Arc<Theme>) -> Self {
        self.theme = Some(theme);
        self
    }

    pub fn with_stable_track_along(mut self, along: ScrollAxes, background_color: Hsla) -> Self {
        self.visibility = along.apply_to(self.visibility, ReservedSpace::StableTrack);
        self.track_color = Some(background_color);
        self.border = true;
        self
    }
}

#[derive(PartialEq, Clone, Debug)]
enum VisibilityState {
    Visible,
    Animating { showing: bool, delta: f32 },
    ThumbHidden,
    Hidden,
    Disabled,
}

enum AnimationState {
    InProgress {
        current_delta: f32,
        animation_duration: Duration,
        showing: bool,
    },
    Stale,
}

const DELTA_MAX: f32 = 1.0;

/// How much of a document is on screen, and how far down it the reader is.
///
/// Both are fractions of the whole, so they mean the same thing whatever the
/// track they are drawn along turns out to be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ThumbShare {
    /// The share of the document the viewport holds, which is the share of the
    /// track the thumb takes.
    on_screen: f32,
    /// How far through the scrollable distance the reader is, from 0 to 1.
    scrolled: f32,
}

impl VisibilityState {
    fn from_behavior(behavior: ShowBehavior) -> Self {
        match behavior {
            ShowBehavior::Always => Self::Visible,
            ShowBehavior::Never => Self::Disabled,
            ShowBehavior::Autohide => Self::for_show(),
        }
    }

    fn for_show() -> Self {
        Self::Animating {
            showing: true,
            delta: Default::default(),
        }
    }

    fn for_autohide() -> Self {
        Self::Animating {
            showing: Default::default(),
            delta: Default::default(),
        }
    }

    fn is_visible(&self) -> bool {
        matches!(
            self,
            Self::Visible | Self::Animating { .. } | Self::ThumbHidden
        )
    }

    #[inline]
    fn is_disabled(&self) -> bool {
        *self == VisibilityState::Disabled
    }

    fn animation_state(&self) -> Option<AnimationState> {
        match self {
            Self::ThumbHidden => Some(AnimationState::Stale),
            Self::Animating { showing, delta } => Some(AnimationState::InProgress {
                current_delta: *delta,
                animation_duration: if *showing {
                    SCROLLBAR_SHOW_DURATION
                } else {
                    SCROLLBAR_HIDE_DURATION
                },
                showing: *showing,
            }),
            _ => None,
        }
    }

    fn set_delta(&mut self, new_delta: f32, keep_track_visible: bool) {
        match self {
            Self::Animating { showing, delta } if new_delta >= DELTA_MAX => {
                if *showing {
                    *self = Self::Visible;
                } else if keep_track_visible {
                    *self = Self::ThumbHidden;
                } else {
                    *self = Self::Hidden;
                }
            }
            Self::Animating { delta, .. } => *delta = new_delta,
            _ => {}
        }
    }

    fn toggle_visible(&self, show_behavior: ShowBehavior) -> Self {
        match self {
            Self::Hidden | Self::ThumbHidden => {
                if show_behavior == ShowBehavior::Autohide {
                    Self::for_show()
                } else {
                    Self::Visible
                }
            }
            Self::Animating {
                showing: false,
                delta: progress,
            } => Self::Animating {
                showing: true,
                delta: DELTA_MAX - progress,
            },
            _ => self.clone(),
        }
    }
}

enum ParentHoverEvent {
    Within,
    Entered,
    Exited,
    Outside,
}

#[derive(Clone)]
struct TrackColors {
    background: Hsla,
    has_border: bool,
}

/// Lets scrollbars observe settings without `ui` depending on the settings crate.
struct ScrollbarSettingsChanged;

impl gpui::Global for ScrollbarSettingsChanged {}

pub fn observe_scrollbar_settings<T: gpui::Global>(cx: &mut App) {
    cx.observe_global::<T>(|cx| cx.set_global(ScrollbarSettingsChanged))
        .detach();
    cx.observe_global::<ScrollbarAutoHide>(|cx| cx.set_global(ScrollbarSettingsChanged))
        .detach();
}

/// This is used to ensure notifies within the state do not notify the parent
/// unintentionally.
struct ScrollbarStateWrapper<T: ScrollableHandle>(Entity<ScrollbarState<T>>);

/// A scrollbar state that should be persisted across frames.
struct ScrollbarState<T: ScrollableHandle = ScrollHandle> {
    thumb_state: ThumbState,
    notify_id: Option<EntityId>,
    manually_added: bool,
    scroll_handle: T,
    show_behavior: ShowBehavior,
    get_visibility: fn(&App) -> ShowScrollbar,
    visibility: Point<ReservedSpace>,
    track_color: Option<TrackColors>,
    theme: Option<Arc<Theme>>,
    track_corner_radii: Corners<Pixels>,
    reveal_policy: ScrollbarRevealPolicy,
    show_state: VisibilityState,
    style: ScrollbarStyle,
    mouse_in_parent: bool,
    last_prepaint_state: Option<ScrollbarPrepaintState>,
    _auto_hide_task: Option<Task<()>>,
    _settings_subscription: Subscription,
}

impl<T: ScrollableHandle> ScrollbarState<T> {
    fn new_from_config(
        config: Scrollbars<T>,
        track_corner_radii: Corners<Pixels>,
        parent_id: EntityId,
        cx: &mut Context<Self>,
    ) -> Self {
        let (manually_added, scroll_handle) = match config.scrollable_handle {
            Handle::Tracked(handle) => (true, handle),
            Handle::Untracked(func) => (false, func()),
        };

        let show_behavior = ShowBehavior::from_setting((config.get_visibility)(cx), cx);
        ScrollbarState {
            thumb_state: Default::default(),
            notify_id: config.tracked_entity.map(|id| id.unwrap_or(parent_id)),
            manually_added,
            scroll_handle,
            visibility: config.visibility,
            track_color: config.track_color.map(|color| TrackColors {
                background: color,
                has_border: config.border,
            }),
            theme: config.theme,
            track_corner_radii,
            show_behavior,
            get_visibility: config.get_visibility,
            style: config.style.unwrap_or_default(),
            reveal_policy: config.reveal_policy,
            show_state: VisibilityState::from_behavior(show_behavior),
            mouse_in_parent: true,
            last_prepaint_state: None,
            _auto_hide_task: None,
            _settings_subscription: cx
                .observe_global::<ScrollbarSettingsChanged>(Self::settings_changed),
        }
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        self.set_show_behavior(
            ShowBehavior::from_setting((self.get_visibility)(cx), cx),
            cx,
        );
    }

    /// Schedules a scrollbar auto hide if no auto hide is currently in progress yet.
    fn schedule_auto_hide(&mut self, cx: &mut Context<Self>) {
        if self._auto_hide_task.is_none() {
            self._auto_hide_task = (self.visible() && self.show_behavior == ShowBehavior::Autohide)
                .then(|| {
                    cx.spawn(async move |scrollbar_state, cx| {
                        cx.background_executor()
                            .timer(SCROLLBAR_HIDE_DELAY_INTERVAL)
                            .await;
                        scrollbar_state
                            .update(cx, |state, cx| {
                                if state.thumb_state == ThumbState::Inactive {
                                    state.set_visibility(VisibilityState::for_autohide(), cx);
                                }
                                state._auto_hide_task.take();
                            })
                            .log_err();
                    })
                });
        }
    }

    fn restart_auto_hide(&mut self, cx: &mut Context<Self>) {
        self._auto_hide_task.take();
        self.schedule_auto_hide(cx);
    }

    fn show_scrollbars(&mut self, cx: &mut Context<Self>) {
        let visibility = self.show_state.toggle_visible(self.show_behavior);
        self.set_visibility(visibility, cx);
        self.restart_auto_hide(cx);
    }

    fn set_show_behavior(&mut self, behavior: ShowBehavior, cx: &mut Context<Self>) {
        if self.show_behavior != behavior {
            self.show_behavior = behavior;
            let visibility = if behavior == ShowBehavior::Autohide && self.visible() {
                self.show_state.clone()
            } else {
                VisibilityState::from_behavior(behavior)
            };
            self.set_visibility(visibility, cx);
            self.restart_auto_hide(cx);
            cx.notify();
        }
    }

    fn set_visibility(&mut self, visibility: VisibilityState, cx: &mut Context<Self>) {
        if self.show_state != visibility {
            self.show_state = visibility;
            cx.notify();
        }
    }

    #[inline]
    fn visible_axes(&self) -> Option<ScrollAxes> {
        match (&self.visibility.x, &self.visibility.y) {
            (ReservedSpace::None, ReservedSpace::None) => None,
            (ReservedSpace::None, _) => Some(ScrollAxes::Vertical),
            (_, ReservedSpace::None) => Some(ScrollAxes::Horizontal),
            _ => Some(ScrollAxes::Both),
        }
    }

    fn space_to_reserve_for(&self, axis: ScrollbarAxis) -> Option<Pixels> {
        (self.show_state.is_disabled().not()
            && self
                .visibility
                .along(axis)
                .needs_space_reserved(self.scroll_handle().max_offset().along(axis)))
        .then(|| self.space_to_reserve())
    }

    fn space_to_reserve(&self) -> Pixels {
        self.style.to_pixels() + 2 * SCROLLBAR_PADDING
    }

    fn handle_to_track<Handle: ScrollableHandle>(&self) -> Option<&Handle> {
        (!self.manually_added)
            .then(|| (self.scroll_handle() as &dyn Any).downcast_ref::<Handle>())
            .flatten()
    }

    fn scroll_handle(&self) -> &T {
        &self.scroll_handle
    }

    fn set_offset(&mut self, offset: Point<Pixels>, cx: &mut Context<Self>) {
        self.scroll_handle.set_offset(offset);
        self.notify_parent(cx);
        cx.notify();
    }

    fn is_dragging(&self) -> bool {
        self.thumb_state.is_dragging()
    }

    fn set_dragging(&mut self, axis: ScrollbarAxis, drag_offset: Pixels, cx: &mut Context<Self>) {
        self.set_thumb_state(ThumbState::Dragging(axis, drag_offset), cx);
        self.scroll_handle().drag_started();
    }

    fn update_hovered_thumb(
        &mut self,
        position: &Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_thumb_state(
            if let Some(&ScrollbarLayout { axis, .. }) =
                self.last_prepaint_state.as_ref().and_then(|state| {
                    state
                        .thumb_for_position(position)
                        .filter(|thumb| thumb.cursor_hitbox.is_hovered(window))
                })
            {
                ThumbState::Hover(axis)
            } else {
                ThumbState::Inactive
            },
            cx,
        );
    }

    fn set_thumb_state(&mut self, state: ThumbState, cx: &mut Context<Self>) {
        if self.thumb_state != state {
            if state == ThumbState::Inactive {
                self.schedule_auto_hide(cx);
            } else {
                self.set_visibility(self.show_state.toggle_visible(self.show_behavior), cx);
                self._auto_hide_task.take();
            }
            self.thumb_state = state;
            cx.notify();
        }
    }

    fn update_parent_hovered(&mut self, window: &Window) -> ParentHoverEvent {
        let last_parent_hovered = self.mouse_in_parent;
        self.mouse_in_parent = self.parent_hovered(window);
        let state_changed = self.mouse_in_parent != last_parent_hovered;
        match (self.mouse_in_parent, state_changed) {
            (true, true) => ParentHoverEvent::Entered,
            (true, false) => ParentHoverEvent::Within,
            (false, true) => ParentHoverEvent::Exited,
            (false, false) => ParentHoverEvent::Outside,
        }
    }

    fn update_colors(&mut self, track_color: Option<Hsla>, has_border: bool) {
        self.track_color = track_color.map(|color| TrackColors {
            background: color,
            has_border,
        });
    }

    fn parent_hovered(&self, window: &Window) -> bool {
        self.last_prepaint_state
            .as_ref()
            .is_some_and(|state| state.parent_bounds_hitbox.is_hovered(window))
    }

    fn hit_for_position(&self, position: &Point<Pixels>) -> Option<&ScrollbarLayout> {
        self.last_prepaint_state
            .as_ref()
            .and_then(|state| state.hit_for_position(position))
    }

    fn thumb_for_axis(&self, axis: ScrollbarAxis) -> Option<&ScrollbarLayout> {
        self.last_prepaint_state
            .as_ref()
            .and_then(|state| state.thumbs.iter().find(|thumb| thumb.axis == axis))
    }

    /// What each axis's thumb should say, in fractions of nothing in
    /// particular: how much of the document is on screen, and how far down it
    /// the reader is.
    ///
    /// Fractions rather than pixels because the track the thumb is laid along
    /// is not the viewport it describes -- the scrollbar is attached to one
    /// element and reads another's handle, and the two need not be the same
    /// height. Measured in the viewport and then laid along the track, the
    /// thumb moves at the wrong speed by exactly the ratio between them.
    fn thumb_ranges(
        &self,
    ) -> impl Iterator<Item = (ScrollbarAxis, ThumbShare, ReservedSpace)> + '_ {
        let max_offset = self.scroll_handle().max_offset();
        let viewport_size = self.scroll_handle().viewport().size;
        let current_offset = self.scroll_handle().offset();

        [ScrollbarAxis::Horizontal, ScrollbarAxis::Vertical]
            .into_iter()
            .filter(|&axis| self.visibility.along(axis).is_visible())
            .flat_map(move |axis| {
                let max_offset = max_offset.along(axis);
                let viewport_size = viewport_size.along(axis);
                if max_offset.is_zero() || viewport_size.is_zero() {
                    return None;
                }
                let content_size = viewport_size + max_offset;
                let current_offset = current_offset
                    .along(axis)
                    .clamp(-max_offset, Pixels::ZERO)
                    .abs();
                Some((
                    axis,
                    ThumbShare {
                        on_screen: viewport_size / content_size,
                        scrolled: current_offset / max_offset,
                    },
                    self.visibility.along(axis),
                ))
            })
    }

    fn visible(&self) -> bool {
        self.show_state.is_visible()
    }

    #[inline]
    fn disabled(&self) -> bool {
        self.show_state.is_disabled()
    }

    fn notify_parent(&self, cx: &mut App) {
        if let Some(entity_id) = self.notify_id {
            cx.notify(entity_id);
        }
    }
}

impl<T: ScrollableHandle> Render for ScrollbarState<T> {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ScrollbarElement { state: cx.entity() }
    }
}

pub struct ScrollbarElement<T: ScrollableHandle> {
    state: Entity<ScrollbarState<T>>,
}

impl<T: ScrollableHandle> ScrollbarElement<T> {
    // Counter GPUI's paint-time `overflow_scroll` shift so the thumb stays
    // pinned to the viewport regardless of scroll position -- but ONLY when
    // this scrollbar's wrapper is the element GPUI actually scrolls. A real
    // `gpui::ScrollHandle` is the only handle that drives a `div`'s
    // `overflow_scroll` via `track_scroll`; there the scrollbar is a child of
    // that div and moves with the offset, so the shift must be countered.
    //
    // Every other handle scrolls its own content while the scrollbar wrapper
    // stays put: `uniform_list`/`ListState` scroll their items internally, and
    // the terminal / memory views paint the scrollbar as a decoration over a
    // non-scrolling container. Countering a shift that never happens would
    // drift the track with the offset and make a thumb drag feed back on itself
    // (`compute_click_offset` subtracts this same shifted track origin from the
    // cursor) -- the visible "bounce". `shifts_scrollbar_with_scroll` tells the
    // two cases apart.
    //
    // When compensation applies it must be read fresh on every
    // `prepaint`/`paint` call rather than captured once in `Render::render`: a
    // fast scroll can fire several offset updates on the scrolled content's own
    // element (applied immediately by GPUI, no entity notify needed) before
    // this entity's `render` runs again, so a value cached at render time lags
    // behind the content it's supposed to track -- the visible symptom was the
    // scrollbar's own track jumping to the wrong position on every such frame
    // ("shaking") whenever the user scrolled quickly.
    fn origin(&self, shifted_with_scroll: bool, cx: &App) -> Point<Pixels> {
        if shifted_with_scroll {
            -self.state.read(cx).scroll_handle().offset()
        } else {
            Point::default()
        }
    }

    // A scrollbar given a `ScrollHandle` can sit inside the element that handle
    // scrolls, where it is shifted with the content, or beside it in a wrapper
    // that stays put. Only the first needs countering: with the shift undone it
    // lies within the scrolled element, while a wrapper encloses that element.
    //
    // `Window::element_offset` cannot answer this. A cached view, such as a
    // pane, restarts it at the view's own origin, so it is more than the scroll.
    fn is_shifted_with_scroll(&self, bounds: Bounds<Pixels>, cx: &App) -> bool {
        const TOLERANCE: Pixels = px(1.);
        let handle = self.state.read(cx).scroll_handle();
        if !handle.shifts_scrollbar_with_scroll() {
            return false;
        }
        let unshifted = Bounds::new(bounds.origin - handle.offset(), bounds.size);
        unshifted.is_contained_within(&handle.viewport().dilate(TOLERANCE))
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
enum ThumbState {
    #[default]
    Inactive,
    Hover(ScrollbarAxis),
    Dragging(ScrollbarAxis, Pixels),
}

impl ThumbState {
    fn is_dragging(&self) -> bool {
        matches!(*self, ThumbState::Dragging(..))
    }
}

impl ScrollableHandle for UniformListScrollHandle {
    fn max_offset(&self) -> Point<Pixels> {
        self.0.borrow().base_handle.max_offset()
    }

    fn set_offset(&self, point: Point<Pixels>) {
        self.0.borrow().base_handle.set_offset(point);
    }

    fn offset(&self) -> Point<Pixels> {
        self.0.borrow().base_handle.offset()
    }

    fn viewport(&self) -> Bounds<Pixels> {
        self.0.borrow().base_handle.bounds()
    }
}

impl ScrollableHandle for ListState {
    fn max_offset(&self) -> Point<Pixels> {
        self.max_offset_for_scrollbar()
    }

    fn set_offset(&self, point: Point<Pixels>) {
        self.set_offset_from_scrollbar(point);
    }

    fn offset(&self) -> Point<Pixels> {
        self.scroll_px_offset_for_scrollbar()
    }

    fn drag_started(&self) {
        self.scrollbar_drag_started();
    }

    fn drag_ended(&self) {
        self.scrollbar_drag_ended();
    }

    fn viewport(&self) -> Bounds<Pixels> {
        self.viewport_bounds()
    }
}

impl ScrollableHandle for ScrollHandle {
    fn max_offset(&self) -> Point<Pixels> {
        self.max_offset()
    }

    fn set_offset(&self, point: Point<Pixels>) {
        self.set_offset(point);
    }

    fn offset(&self) -> Point<Pixels> {
        self.offset()
    }

    fn viewport(&self) -> Bounds<Pixels> {
        self.bounds()
    }

    fn shifts_scrollbar_with_scroll(&self) -> bool {
        true
    }
}

pub trait ScrollableHandle: 'static + Any + Sized + Clone {
    fn max_offset(&self) -> Point<Pixels>;
    fn set_offset(&self, point: Point<Pixels>);
    fn offset(&self) -> Point<Pixels>;
    fn viewport(&self) -> Bounds<Pixels>;
    fn drag_started(&self) {}
    fn drag_ended(&self) {}

    /// Whether GPUI's `overflow_scroll` shifts this scrollbar element itself at
    /// paint time, so `ScrollbarElement::origin` must counter that shift to keep
    /// the thumb pinned to the viewport. Only a real `gpui::ScrollHandle` drives
    /// a `div`'s `overflow_scroll` (via `track_scroll`), making the scrollbar a
    /// shifted child -- so only `ScrollHandle` overrides this to `true`. Every
    /// other handle scrolls its own content (`uniform_list` / `ListState`) or
    /// paints the scrollbar as a decoration over a non-scrolling container
    /// (terminal, memory view); the scrollbar never moves, and countering a
    /// shift that never happens drifts the track and makes a thumb drag feed
    /// back on itself (the "bounce"). Hence the default is `false`.
    fn shifts_scrollbar_with_scroll(&self) -> bool {
        false
    }

    fn scrollable_along(&self, axis: ScrollbarAxis) -> bool {
        self.max_offset().along(axis) > Pixels::ZERO
    }
    fn content_size(&self) -> Size<Pixels> {
        self.viewport().size + self.max_offset().into()
    }
}

enum ScrollbarMouseEvent {
    TrackClick,
    ThumbDrag(Pixels),
}

struct ScrollbarLayout {
    thumb_bounds: Bounds<Pixels>,
    track_bounds: Bounds<Pixels>,
    cursor_hitbox: Hitbox,
    reserved_space: ReservedSpace,
    track_config: Option<(Bounds<Pixels>, TrackColors)>,
    axis: ScrollbarAxis,
}

impl ScrollbarLayout {
    fn compute_click_offset(
        &self,
        event_position: Point<Pixels>,
        max_offset: Point<Pixels>,
        event_type: ScrollbarMouseEvent,
    ) -> Pixels {
        let Self {
            track_bounds,
            thumb_bounds,
            axis,
            ..
        } = self;
        let axis = *axis;

        let viewport_size = track_bounds.size.along(axis);
        let thumb_size = thumb_bounds.size.along(axis);
        let thumb_offset = match event_type {
            ScrollbarMouseEvent::TrackClick => thumb_size / 2.,
            ScrollbarMouseEvent::ThumbDrag(thumb_offset) => thumb_offset,
        };

        let thumb_start =
            (event_position.along(axis) - track_bounds.origin.along(axis) - thumb_offset)
                .clamp(px(0.), viewport_size - thumb_size);

        let max_offset = max_offset.along(axis);
        let percentage = if viewport_size > thumb_size {
            thumb_start / (viewport_size - thumb_size)
        } else {
            0.
        };

        -max_offset * percentage
    }
}

impl PartialEq for ScrollbarLayout {
    fn eq(&self, other: &Self) -> bool {
        if self.axis != other.axis {
            return false;
        }

        let axis = self.axis;
        let thumb_offset =
            self.thumb_bounds.origin.along(axis) - self.track_bounds.origin.along(axis);
        let other_thumb_offset =
            other.thumb_bounds.origin.along(axis) - other.track_bounds.origin.along(axis);

        thumb_offset == other_thumb_offset
            && self.thumb_bounds.size.along(axis) == other.thumb_bounds.size.along(axis)
    }
}

pub struct ScrollbarPrepaintState {
    parent_bounds_hitbox: Hitbox,
    thumbs: SmallVec<[ScrollbarLayout; 2]>,
    position: ScrollbarPosition,
    shifted_with_scroll: bool,
}

impl ScrollbarPrepaintState {
    fn thumb_for_position(&self, position: &Point<Pixels>) -> Option<&ScrollbarLayout> {
        self.thumbs
            .iter()
            .find(|info| info.thumb_bounds.contains(position))
    }

    fn hit_for_position(&self, position: &Point<Pixels>) -> Option<&ScrollbarLayout> {
        self.thumbs.iter().find(|info| {
            if info.reserved_space.needs_scroll_track() {
                info.track_bounds.contains(position)
            } else {
                info.thumb_bounds.contains(position)
            }
        })
    }

    fn should_show_scrollbars(
        &self,
        previous: Option<&Self>,
        reveal_policy: ScrollbarRevealPolicy,
    ) -> bool {
        let Some(previous) = previous else {
            return true;
        };
        let scroll_position_changed = self.thumbs.iter().any(|thumb| {
            self.position
                .changed_independently_of_content(previous.position, thumb.axis)
        });

        reveal_policy.should_reveal(self != previous, scroll_position_changed)
    }
}

impl PartialEq for ScrollbarPrepaintState {
    fn eq(&self, other: &Self) -> bool {
        self.thumbs == other.thumbs
    }
}

#[derive(Clone, Copy)]
struct ScrollbarPosition {
    offset: Point<Pixels>,
    max_offset: Point<Pixels>,
}

impl ScrollbarPosition {
    fn changed_independently_of_content(self, previous: Self, axis: ScrollbarAxis) -> bool {
        let offset_delta = self.offset.along(axis) - previous.offset.along(axis);
        if offset_delta == Pixels::ZERO {
            return false;
        }

        let max_offset_delta = self.max_offset.along(axis) - previous.max_offset.along(axis);
        offset_delta != -max_offset_delta
    }
}

impl<T: ScrollableHandle> Element for ScrollbarElement<T> {
    type RequestLayoutState = ();
    type PrepaintState = Option<(ScrollbarPrepaintState, Option<f32>)>;

    fn id(&self) -> Option<ElementId> {
        Some(("scrollbar_animation", self.state.entity_id()).into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let scrollbar_style = Style {
            position: Position::Absolute,
            inset: Edges::default(),
            size: size(relative(1.), relative(1.)).map(Into::into),
            ..Default::default()
        };

        (window.request_layout(scrollbar_style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let shifted_with_scroll = self.is_shifted_with_scroll(bounds, cx);
        let origin = self.origin(shifted_with_scroll, cx);
        let prepaint_state =
            self.state
                .read(cx)
                .disabled()
                .not()
                .then(|| ScrollbarPrepaintState {
                    shifted_with_scroll,
                    position: {
                        let scroll_handle = self.state.read(cx).scroll_handle();
                        ScrollbarPosition {
                            offset: scroll_handle.offset(),
                            max_offset: scroll_handle.max_offset(),
                        }
                    },
                    thumbs: {
                        let state = self.state.read(cx);
                        let thumb_ranges = state.thumb_ranges().collect::<SmallVec<[_; 2]>>();
                        let width = state.style.to_pixels();
                        let track_color = state.track_color.as_ref();

                        let additional_padding = if thumb_ranges.len() == 2 {
                            width
                        } else {
                            Pixels::ZERO
                        };

                        thumb_ranges
                            .into_iter()
                            .map(|(axis, thumb_range, reserved_space)| {
                                let track_anchor = match axis {
                                    ScrollbarAxis::Horizontal => Anchor::BottomLeft,
                                    ScrollbarAxis::Vertical => Anchor::TopRight,
                                };

                                let scroll_track_bounds = Bounds::from_anchor_and_size(
                                    track_anchor,
                                    origin + bounds.corner(track_anchor),
                                    bounds.size.apply_along(axis.invert(), |_| {
                                        width
                                            + match state.style {
                                                ScrollbarStyle::Regular => 2 * SCROLLBAR_PADDING,
                                                ScrollbarStyle::Editor => Pixels::ZERO,
                                            }
                                    }),
                                );

                                let has_border =
                                    track_color.is_some_and(|track_colors| track_colors.has_border);

                                // Rounded style needs a bit of padding, whereas for editor scrollbars,
                                // we want the full length of the track
                                let thumb_container_bounds = match state.style {
                                    ScrollbarStyle::Regular => {
                                        scroll_track_bounds.dilate(-SCROLLBAR_PADDING)
                                    }
                                    ScrollbarStyle::Editor if has_border => scroll_track_bounds
                                        .extend(match axis {
                                            ScrollbarAxis::Horizontal => Edges {
                                                top: -BORDER_WIDTH,
                                                ..Default::default()
                                            },

                                            ScrollbarAxis::Vertical => Edges {
                                                left: -BORDER_WIDTH,
                                                ..Default::default()
                                            },
                                        }),
                                    ScrollbarStyle::Editor => scroll_track_bounds,
                                };

                                const MINIMUM_THUMB_SIZE: Pixels = px(25.);
                                let available_space =
                                    thumb_container_bounds.size.along(axis) - additional_padding;

                                // Both in the track's own pixels: the thumb is
                                // the share of the track the viewport is of the
                                // document, and it slides along whatever room
                                // that leaves. The floor is applied here too,
                                // so a thumb that had to be made bigger still
                                // stops at the end rather than past it.
                                let thumb_size = MINIMUM_THUMB_SIZE
                                    .max(available_space * thumb_range.on_screen)
                                    .min(available_space);
                                let thumb_offset =
                                    (available_space - thumb_size) * thumb_range.scrolled;
                                let thumb_end = thumb_offset + thumb_size;
                                let thumb_bounds = Bounds::new(
                                    thumb_container_bounds
                                        .origin
                                        .apply_along(axis, |origin| origin + thumb_offset),
                                    thumb_container_bounds
                                        .size
                                        .apply_along(axis, |_| thumb_end - thumb_offset),
                                );

                                let needs_scroll_track = reserved_space.needs_scroll_track();

                                ScrollbarLayout {
                                    thumb_bounds,
                                    track_bounds: thumb_container_bounds,
                                    axis,
                                    cursor_hitbox: window.insert_hitbox(
                                        if needs_scroll_track {
                                            if has_border && state.style == ScrollbarStyle::Editor {
                                                scroll_track_bounds
                                            } else {
                                                thumb_container_bounds
                                            }
                                        } else {
                                            thumb_bounds
                                        },
                                        HitboxBehavior::BlockMouseExceptScroll,
                                    ),
                                    track_config: track_color
                                        .filter(|_| needs_scroll_track)
                                        .map(|color| (scroll_track_bounds, color.clone())),
                                    reserved_space,
                                }
                            })
                            .collect()
                    },
                    parent_bounds_hitbox: window.insert_hitbox(
                        Bounds::new(origin + bounds.origin, bounds.size),
                        HitboxBehavior::Normal,
                    ),
                });
        if prepaint_state.as_ref().is_some_and(|state| {
            let scrollbar_state = self.state.read(cx);
            state.should_show_scrollbars(
                scrollbar_state.last_prepaint_state.as_ref(),
                scrollbar_state.reveal_policy,
            )
        }) {
            self.state.update(cx, |state, cx| state.show_scrollbars(cx));
        }

        prepaint_state.map(|state| {
            let autohide_delta = self
                .state
                .read(cx)
                .show_state
                .animation_state()
                .map(|state| match state {
                    AnimationState::InProgress {
                        current_delta,
                        animation_duration: delta_duration,
                        showing: should_invert,
                    } => {
                        if cx.reduce_motion() {
                            self.state.update(cx, |state, _| {
                                let has_border = state
                                    .track_color
                                    .as_ref()
                                    .is_some_and(|track_colors| track_colors.has_border);
                                state.show_state.set_delta(DELTA_MAX, has_border)
                            });
                            if should_invert { 0.0 } else { DELTA_MAX }
                        } else {
                            window.with_element_state(id.unwrap(), |state, window| {
                                let state = state.unwrap_or_else(|| Instant::now());
                                let current = Instant::now();

                                let new_delta = DELTA_MAX.min(
                                    current_delta
                                        + (current - state).div_duration_f32(delta_duration),
                                );
                                self.state.update(cx, |state, _| {
                                    let has_border = state
                                        .track_color
                                        .as_ref()
                                        .is_some_and(|track_colors| track_colors.has_border);
                                    state.show_state.set_delta(new_delta, has_border)
                                });

                                window.request_animation_frame();
                                let delta = if should_invert {
                                    DELTA_MAX - current_delta
                                } else {
                                    current_delta
                                };
                                (ease_in_out(delta), current)
                            })
                        }
                    }
                    AnimationState::Stale => 1.0,
                });

            (state, autohide_delta)
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        Bounds { origin, size }: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint_state: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((prepaint_state, autohide_fade)) = prepaint_state.take() else {
            return;
        };

        let bounds = Bounds::new(
            self.origin(prepaint_state.shifted_with_scroll, cx) + origin,
            size,
        );
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let capture_phase;

            if self.state.read(cx).visible() {
                let state = self.state.read(cx);
                let colors = state.theme.as_ref().unwrap_or_else(|| cx.theme()).colors();
                let thumb_state = &state.thumb_state;
                let style = state.style;
                let track_corner_radii = state.track_corner_radii;

                if thumb_state.is_dragging() {
                    capture_phase = DispatchPhase::Capture;
                } else {
                    capture_phase = DispatchPhase::Bubble;
                }

                for ScrollbarLayout {
                    thumb_bounds,
                    cursor_hitbox,
                    axis,
                    reserved_space,
                    track_config,
                    ..
                } in &prepaint_state.thumbs
                {
                    const MAXIMUM_OPACITY: f32 = 0.7;
                    let (thumb_base_color, hovered) = match thumb_state {
                        ThumbState::Dragging(dragged_axis, _) if dragged_axis == axis => {
                            (colors.scrollbar_thumb_active_background, false)
                        }
                        ThumbState::Hover(hovered_axis) if hovered_axis == axis => {
                            (colors.scrollbar_thumb_hover_background, true)
                        }
                        _ => (colors.scrollbar_thumb_background, false),
                    };

                    let blend_color = track_config
                        .as_ref()
                        .map(|(_, track_colors)| track_colors.background)
                        .unwrap_or(colors.surface_background);

                    let blending_color = if hovered || reserved_space.needs_scroll_track() {
                        blend_color
                    } else {
                        blend_color.min(blend_color.alpha(MAXIMUM_OPACITY))
                    };

                    let mut thumb_color = blending_color.blend(thumb_base_color);

                    if !hovered && let Some(fade) = autohide_fade {
                        thumb_color.fade_out(fade);
                    }

                    if let Some((track_bounds, track_colors)) = track_config {
                        let has_border = track_colors.has_border;

                        let mut track_color = track_colors.background;
                        if let Some(fade) = autohide_fade
                            && !has_border
                        {
                            track_color.fade_out(fade);
                        }

                        let track_corners = match axis {
                            ScrollbarAxis::Horizontal => Corners {
                                bottom_left: track_corner_radii.bottom_left,
                                bottom_right: track_corner_radii.bottom_right,
                                ..Default::default()
                            },
                            ScrollbarAxis::Vertical => Corners {
                                top_right: track_corner_radii.top_right,
                                bottom_right: track_corner_radii.bottom_right,
                                ..Default::default()
                            },
                        };

                        // Quad radii are clamped to half the quad's size, so a thin track
                        // can't follow a larger parent curve. Paint a quad thick enough
                        // to hold the full radii and crop it back to the track.
                        let largest_radius = track_corners
                            .top_left
                            .max(track_corners.top_right)
                            .max(track_corners.bottom_right)
                            .max(track_corners.bottom_left);
                        let extension = (largest_radius * 2.
                            - track_bounds.size.along(axis.invert()))
                        .max(Pixels::ZERO);
                        let painted_bounds = track_bounds.extend(match axis {
                            ScrollbarAxis::Horizontal => Edges {
                                top: extension,
                                ..Default::default()
                            },
                            ScrollbarAxis::Vertical => Edges {
                                left: extension,
                                ..Default::default()
                            },
                        });

                        window.with_content_mask(
                            Some(ContentMask {
                                bounds: *track_bounds,
                            }),
                            |window| {
                                window.paint_quad(fill(painted_bounds, track_color).corner_radii(
                                    track_corners.clamp_radii_for_quad_size(painted_bounds.size),
                                ));
                            },
                        );

                        // Painted separately because the crop would remove a border on the extended quad.
                        if has_border {
                            window.paint_quad(quad(
                                *track_bounds,
                                Corners::default(),
                                Hsla::transparent_black(),
                                match axis {
                                    ScrollbarAxis::Horizontal => Edges {
                                        top: BORDER_WIDTH,
                                        ..Default::default()
                                    },
                                    ScrollbarAxis::Vertical => Edges {
                                        left: BORDER_WIDTH,
                                        ..Default::default()
                                    },
                                },
                                colors.border_variant.opacity(0.6),
                                BorderStyle::Solid,
                            ));
                        }
                    }

                    window.paint_quad(quad(
                        *thumb_bounds,
                        match style {
                            ScrollbarStyle::Regular => Corners::all(Pixels::MAX)
                                .clamp_radii_for_quad_size(thumb_bounds.size),
                            ScrollbarStyle::Editor => Corners::default(),
                        },
                        thumb_color,
                        Edges::default(),
                        Hsla::transparent_black(),
                        BorderStyle::default(),
                    ));

                    if thumb_state.is_dragging() {
                        window.set_window_cursor_style(CursorStyle::Arrow);
                    } else {
                        window.set_cursor_style(CursorStyle::Arrow, cursor_hitbox);
                    }
                }
            } else {
                capture_phase = DispatchPhase::Bubble;
            }

            self.state.update(cx, |state, _| {
                state.last_prepaint_state = Some(prepaint_state)
            });

            window.on_mouse_event({
                let state = self.state.clone();

                move |event: &MouseDownEvent, phase, _, cx| {
                    state.update(cx, |state, cx| {
                        let Some(scrollbar_layout) = (phase == capture_phase
                            && event.button == MouseButton::Left)
                            .then(|| state.hit_for_position(&event.position))
                            .flatten()
                        else {
                            return;
                        };

                        let ScrollbarLayout {
                            thumb_bounds, axis, ..
                        } = scrollbar_layout;

                        if thumb_bounds.contains(&event.position) {
                            let offset =
                                event.position.along(*axis) - thumb_bounds.origin.along(*axis);
                            state.set_dragging(*axis, offset, cx);
                        } else {
                            let scroll_handle = state.scroll_handle();
                            let click_offset = scrollbar_layout.compute_click_offset(
                                event.position,
                                scroll_handle.max_offset(),
                                ScrollbarMouseEvent::TrackClick,
                            );
                            state.set_offset(
                                scroll_handle.offset().apply_along(*axis, |_| click_offset),
                                cx,
                            );
                        };

                        cx.stop_propagation();
                    });
                }
            });

            window.on_mouse_event({
                let state = self.state.clone();

                move |event: &ScrollEvent, phase, window, cx| {
                    state.update(cx, |state, cx| {
                        if phase.capture() && state.parent_hovered(window) {
                            state.update_hovered_thumb(&event.position, window, cx)
                        }
                    });
                }
            });

            window.on_mouse_event({
                let state = self.state.clone();

                move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != capture_phase {
                        return;
                    }

                    match state.read(cx).thumb_state {
                        ThumbState::Dragging(axis, drag_state) if event.dragging() => {
                            if let Some(scrollbar_layout) = state.read(cx).thumb_for_axis(axis) {
                                let scroll_handle = state.read(cx).scroll_handle();
                                let drag_offset = scrollbar_layout.compute_click_offset(
                                    event.position,
                                    scroll_handle.max_offset(),
                                    ScrollbarMouseEvent::ThumbDrag(drag_state),
                                );
                                let new_offset =
                                    scroll_handle.offset().apply_along(axis, |_| drag_offset);

                                state.update(cx, |state, cx| state.set_offset(new_offset, cx));
                                cx.stop_propagation();
                            }
                        }
                        _ => state.update(cx, |state, cx| {
                            match state.update_parent_hovered(window) {
                                hover @ ParentHoverEvent::Entered
                                | hover @ ParentHoverEvent::Within
                                    if event.pressed_button.is_none() =>
                                {
                                    if matches!(hover, ParentHoverEvent::Entered) {
                                        state.show_scrollbars(cx);
                                    }
                                    state.update_hovered_thumb(&event.position, window, cx);
                                    if state.thumb_state != ThumbState::Inactive {
                                        cx.stop_propagation();
                                    }
                                }
                                ParentHoverEvent::Exited => {
                                    state.set_thumb_state(ThumbState::Inactive, cx);
                                }
                                _ => {}
                            }
                        }),
                    }
                }
            });

            window.on_mouse_event({
                let state = self.state.clone();
                move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != capture_phase {
                        return;
                    }

                    state.update(cx, |state, cx| {
                        if state.is_dragging() {
                            state.scroll_handle().drag_ended();
                        }

                        if !state.parent_hovered(window) {
                            state.schedule_auto_hide(cx);
                            return;
                        }

                        state.update_hovered_thumb(&event.position, window, cx);
                    });
                }
            });
        })
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;
    use gpui::{TestAppContext, point};

    struct TestScrollbarSetting(ShowScrollbar);

    impl gpui::Global for TestScrollbarSetting {}

    fn new_scrollbar_state(
        setting: ShowScrollbar,
        cx: &mut TestAppContext,
    ) -> Entity<ScrollbarState<UniformListScrollHandle>> {
        cx.update(|cx| {
            cx.set_global(TestScrollbarSetting(setting));
            observe_scrollbar_settings::<TestScrollbarSetting>(cx);
        });
        cx.new(|cx| {
            ScrollbarState::new_from_config(
                Scrollbars::new_with_setting(ScrollAxes::Both, |cx| {
                    cx.global::<TestScrollbarSetting>().0
                })
                .tracked_scroll_handle(&UniformListScrollHandle::new()),
                Corners::default(),
                cx.entity_id(),
                cx,
            )
        })
    }

    #[gpui::test]
    fn test_settings_change_updates_scrollbar_with_custom_handle(cx: &mut TestAppContext) {
        let state = new_scrollbar_state(ShowScrollbar::Always, cx);
        cx.update(|cx| cx.set_global(TestScrollbarSetting(ShowScrollbar::Never)));
        state.read_with(cx, |state, _| {
            assert_eq!(state.show_state, VisibilityState::Disabled);
        });
    }

    #[gpui::test]
    fn test_switching_to_auto_keeps_visible_scrollbar(cx: &mut TestAppContext) {
        let state = new_scrollbar_state(ShowScrollbar::Always, cx);
        cx.update(|cx| cx.set_global(TestScrollbarSetting(ShowScrollbar::Auto)));
        state.read_with(cx, |state, _| {
            assert_eq!(state.show_state, VisibilityState::Visible);
        });

        cx.executor().advance_clock(SCROLLBAR_HIDE_DELAY_INTERVAL);
        state.read_with(cx, |state, _| {
            assert_eq!(state.show_state, VisibilityState::for_autohide());
        });
    }

    #[gpui::test]
    fn test_settings_change_cancels_pending_auto_hide(cx: &mut TestAppContext) {
        let state = new_scrollbar_state(ShowScrollbar::Auto, cx);
        state.update(cx, |state, cx| state.schedule_auto_hide(cx));

        cx.update(|cx| cx.set_global(TestScrollbarSetting(ShowScrollbar::Always)));
        cx.executor().advance_clock(SCROLLBAR_HIDE_DELAY_INTERVAL);
        state.read_with(cx, |state, _| {
            assert_eq!(state.show_state, VisibilityState::Visible);
        });
    }

    #[gpui::test]
    fn test_auto_hide_change_updates_system_scrollbar(cx: &mut TestAppContext) {
        let state = new_scrollbar_state(ShowScrollbar::System, cx);
        state.read_with(cx, |state, _| {
            assert!(state.show_behavior == ShowBehavior::Always);
        });

        cx.update(|cx| cx.set_global(ScrollbarAutoHide(true)));
        state.read_with(cx, |state, _| {
            assert!(state.show_behavior == ShowBehavior::Autohide);
        });
    }

    #[test]
    fn default_reveal_policy_reveals_for_content_changes() {
        assert_eq!(
            ScrollbarRevealPolicy::default(),
            ScrollbarRevealPolicy::ScrollOrContentChange
        );
        assert!(ScrollbarRevealPolicy::default().should_reveal(true, false));
    }

    #[test]
    fn scroll_only_reveal_policy_ignores_content_changes() {
        assert!(!ScrollbarRevealPolicy::ScrollOnly.should_reveal(true, false));
        assert!(ScrollbarRevealPolicy::ScrollOnly.should_reveal(false, true));
    }

    #[test]
    fn scrollbar_position_detects_user_scrolling() {
        let previous = ScrollbarPosition {
            offset: point(px(0.), px(-100.)),
            max_offset: point(px(0.), px(500.)),
        };
        let current = ScrollbarPosition {
            offset: point(px(0.), px(-120.)),
            max_offset: previous.max_offset,
        };

        assert!(current.changed_independently_of_content(previous, ScrollbarAxis::Vertical));
    }

    #[test]
    fn scrollbar_position_ignores_content_growth() {
        let previous = ScrollbarPosition {
            offset: point(px(0.), px(-100.)),
            max_offset: point(px(0.), px(500.)),
        };
        let current = ScrollbarPosition {
            offset: previous.offset,
            max_offset: point(px(0.), px(520.)),
        };

        assert!(!current.changed_independently_of_content(previous, ScrollbarAxis::Vertical));
    }

    #[test]
    fn scrollbar_position_ignores_content_growth_while_anchored_to_bottom() {
        let previous = ScrollbarPosition {
            offset: point(px(0.), px(-500.)),
            max_offset: point(px(0.), px(500.)),
        };
        let current = ScrollbarPosition {
            offset: point(px(0.), px(-520.)),
            max_offset: point(px(0.), px(520.)),
        };

        assert!(!current.changed_independently_of_content(previous, ScrollbarAxis::Vertical));
    }

    #[test]
    fn scrollbar_position_detects_scrolling_during_content_growth() {
        let previous = ScrollbarPosition {
            offset: point(px(0.), px(-500.)),
            max_offset: point(px(0.), px(500.)),
        };
        let current = ScrollbarPosition {
            offset: point(px(0.), px(-510.)),
            max_offset: point(px(0.), px(520.)),
        };

        assert!(current.changed_independently_of_content(previous, ScrollbarAxis::Vertical));
    }

    #[gpui::test]
    fn test_custom_theme_applies_to_track_border(cx: &mut TestAppContext) {
        let custom_border_variant = gpui::red();
        let custom_theme = cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);

            let mut custom_theme = cx.theme().as_ref().clone();
            assert_ne!(custom_theme.colors().border_variant, custom_border_variant);
            custom_theme.styles.colors.border_variant = custom_border_variant;
            Arc::new(custom_theme)
        });

        struct BorderedScrollbarView {
            scroll_handle: ScrollHandle,
            theme: Arc<Theme>,
        }

        impl Render for BorderedScrollbarView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let track_bg = self.theme.colors().editor_background;
                gpui::div()
                    .flex()
                    .flex_col()
                    .size(px(100.))
                    .custom_scrollbars(
                        Scrollbars::always_visible(ScrollAxes::Vertical)
                            .tracked_scroll_handle(&self.scroll_handle)
                            .theme(self.theme.clone())
                            .with_stable_track_along(ScrollAxes::Vertical, track_bg),
                        window,
                        cx,
                    )
                    .child(
                        gpui::div()
                            .id("scroll-body")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(gpui::div().h(px(400.)).w_full()),
                    )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| BorderedScrollbarView {
            scroll_handle: ScrollHandle::new(),
            theme: custom_theme,
        });
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        cx.update(|window, _| {
            let border_colors = window
                .painted_quads()
                .into_iter()
                .filter(|quad| !quad.border_color.is_transparent())
                .map(|quad| quad.border_color)
                .collect::<Vec<_>>();
            assert_eq!(border_colors, [custom_border_variant.opacity(0.6)]);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{Modifiers, TestAppContext, div, point, size, uniform_list};

    use super::*;

    #[derive(Clone)]
    struct MockHandle(Rc<RefCell<MockHandleState>>);

    struct MockHandleState {
        offset: Point<Pixels>,
        max_offset: Point<Pixels>,
        viewport: Bounds<Pixels>,
    }

    impl MockHandle {
        fn new(viewport_size: Size<Pixels>, content_size: Size<Pixels>) -> Self {
            let max_offset = Point::new(
                (content_size.width - viewport_size.width).max(Pixels::ZERO),
                (content_size.height - viewport_size.height).max(Pixels::ZERO),
            );
            Self(Rc::new(RefCell::new(MockHandleState {
                offset: Point::default(),
                max_offset,
                viewport: Bounds::new(Point::default(), viewport_size),
            })))
        }
    }

    impl ScrollableHandle for MockHandle {
        fn max_offset(&self) -> Point<Pixels> {
            self.0.borrow().max_offset
        }

        fn set_offset(&self, point: Point<Pixels>) {
            self.0.borrow_mut().offset = point;
        }

        fn offset(&self) -> Point<Pixels> {
            self.0.borrow().offset
        }

        fn viewport(&self) -> Bounds<Pixels> {
            self.0.borrow().viewport
        }
    }

    // A real div using `.custom_scrollbars(...)` (the generic, non-uniform-list
    // path used by e.g. the ERD diagram), with a fixed-size inner child much
    // larger than the frame so both axes genuinely overflow. Uses a real
    // `gpui::ScrollHandle` (not the local `MockHandle`, which cannot drive
    // GPUI's own `track_scroll`/`overflow_scroll` machinery) so this exercises
    // the actual Taffy layout/paint path, not a reimplementation, while
    // keeping a handle to the `ScrollbarState` entity for inspecting its real,
    // painted thumb geometry.
    struct GenericScrollbarFrame {
        handle: ScrollHandle,
        state: Option<Entity<ScrollbarState<ScrollHandle>>>,
    }

    impl Render for GenericScrollbarFrame {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let parent_id = cx.entity_id();
            let state = self.state.get_or_insert_with(|| {
                cx.new(|cx| {
                    ScrollbarState::new_from_config(
                        Scrollbars::always_visible(ScrollAxes::Both)
                            .tracked_scroll_handle(&self.handle),
                        Corners::default(),
                        parent_id,
                        cx,
                    )
                })
            });
            let wrapper = cx.new(|_| ScrollbarStateWrapper(state.clone()));

            div().id("frame").w(px(400.)).h(px(300.)).child(
                render_scrollbar(
                    wrapper,
                    div()
                        .id("content")
                        .size_full()
                        .child(div().w(px(2000.)).h(px(2000.))),
                    cx,
                )
                .overflow_scroll()
                .track_scroll(&self.handle),
            )
        }
    }

    /// A pane laid out the way the markdown preview is: the scrollbar hangs off
    /// the outer element and the thing that scrolls is a child of it, with a
    /// strip above it. The two are therefore different heights, which is the
    /// case the thumb has to survive.
    struct PaneWithAStripAboveIt {
        handle: ScrollHandle,
        state: Option<Entity<ScrollbarState<ScrollHandle>>>,
    }

    /// How tall the strip above the scrolled area is.
    const STRIP: Pixels = px(60.);
    const PANE: Size<Pixels> = Size {
        width: px(400.),
        height: px(300.),
    };
    const CONTENT: Pixels = px(2400.);

    impl Render for PaneWithAStripAboveIt {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let parent_id = cx.entity_id();
            let state = self.state.get_or_insert_with(|| {
                cx.new(|cx| {
                    ScrollbarState::new_from_config(
                        Scrollbars::always_visible(ScrollAxes::Vertical)
                            .tracked_scroll_handle(&self.handle),
                        Corners::default(),
                        parent_id,
                        cx,
                    )
                })
            });
            let wrapper = cx.new(|_| ScrollbarStateWrapper(state.clone()));

            div()
                .id("pane")
                .w(PANE.width)
                .h(PANE.height)
                .child(render_scrollbar(
                    wrapper,
                    div()
                        .id("pane-body")
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(div().id("strip").w_full().h(STRIP))
                        .child(
                            div()
                                .id("scrolled")
                                .w_full()
                                .flex_1()
                                .overflow_y_scroll()
                                .track_scroll(&self.handle)
                                .child(div().w_full().h(CONTENT)),
                        ),
                    cx,
                ))
        }
    }

    struct APaneScrolledInASliver {
        handle: ScrollHandle,
        state: Option<Entity<ScrollbarState<ScrollHandle>>>,
    }

    /// Shorter than the thumb is allowed to be.
    const SLIVER: Pixels = px(20.);

    impl Render for APaneScrolledInASliver {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let parent_id = cx.entity_id();
            let state = self.state.get_or_insert_with(|| {
                cx.new(|cx| {
                    ScrollbarState::new_from_config(
                        Scrollbars::always_visible(ScrollAxes::Vertical)
                            .tracked_scroll_handle(&self.handle),
                        Corners::default(),
                        parent_id,
                        cx,
                    )
                })
            });
            let wrapper = cx.new(|_| ScrollbarStateWrapper(state.clone()));

            div()
                .id("pane")
                .w(PANE.width)
                .h(PANE.height)
                .child(render_scrollbar(
                    wrapper,
                    div()
                        .id("pane-body")
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id("scrolled")
                                .w_full()
                                .h(SLIVER)
                                .overflow_y_scroll()
                                .track_scroll(&self.handle)
                                .child(div().w_full().h(CONTENT)),
                        )
                        .child(div().id("rest").w_full().flex_1()),
                    cx,
                ))
        }
    }

    /// A thumb has a floor so it stays big enough to grab. That floor belongs
    /// to the track it is drawn on, not to the viewport it describes: measured
    /// against a viewport shorter than the floor, the scrollbar decided the
    /// thumb would not fit and drew nothing at all -- on a document long
    /// enough to need it most.
    #[gpui::test]
    fn a_thumb_is_drawn_even_when_what_scrolls_is_shorter_than_the_thumb(cx: &mut TestAppContext) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = ScrollHandle::new();
        let view = cx.add_window(|_window, _cx| APaneScrolledInASliver {
            handle: handle.clone(),
            state: None,
        });
        let cx = &mut gpui::VisualTestContext::from_window(*view, cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert!(
            handle.max_offset().y > px(0.),
            "the fixture was meant to be scrollable"
        );

        let drawn = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    state
                        .thumb_for_axis(ScrollbarAxis::Vertical)
                        .map(|thumb| (thumb.thumb_bounds, thumb.track_bounds))
                })
            })
            .unwrap();

        let (thumb, track) = drawn.expect(
            "a document this long is exactly when a reader needs a thumb, and none was drawn",
        );
        assert!(
            thumb.size.height <= track.size.height + px(0.5),
            "the thumb is {:?} tall on a track of {:?}",
            thumb.size.height,
            track.size.height
        );
    }

    /// The thumb says where in the document the reader is. Drawn against a
    /// track that is not the height of what scrolls, it says it about the
    /// wrong length: it reaches the bottom of its track while the document
    /// still has most of itself left, and then has nowhere to go.
    #[gpui::test]
    fn a_thumb_reaches_the_end_of_its_track_only_when_the_content_ends(cx: &mut TestAppContext) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = ScrollHandle::new();
        let view = cx.add_window(|_window, _cx| PaneWithAStripAboveIt {
            handle: handle.clone(),
            state: None,
        });
        let cx = &mut gpui::VisualTestContext::from_window(*view, cx);

        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        };
        draw(cx);

        let thumb_and_track = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    let thumb = state
                        .thumb_for_axis(ScrollbarAxis::Vertical)
                        .expect("a vertical thumb");
                    (thumb.thumb_bounds, thumb.track_bounds)
                })
            })
            .unwrap()
        };

        let max = handle.max_offset().y;
        assert!(max > px(0.), "the fixture was meant to be scrollable");

        let (top_thumb, track) = thumb_and_track(cx);
        assert!(
            (top_thumb.top() - track.top()).abs() < px(1.),
            "unscrolled, the thumb starts at {:?} and the track at {:?}",
            top_thumb.top(),
            track.top()
        );

        handle.set_offset(point(px(0.), -max));
        draw(cx);
        let (bottom_thumb, track) = thumb_and_track(cx);
        assert!(
            (bottom_thumb.bottom() - track.bottom()).abs() < px(1.),
            "scrolled to the end, the thumb ends at {:?} and its track at {:?}",
            bottom_thumb.bottom(),
            track.bottom()
        );

        // And halfway down the document the thumb is halfway down its track.
        handle.set_offset(point(px(0.), -max / 2.));
        draw(cx);
        let (middle_thumb, track) = thumb_and_track(cx);
        let room = track.size.height - middle_thumb.size.height;
        let expected = track.top() + room / 2.;
        assert!(
            (middle_thumb.top() - expected).abs() < px(2.),
            "halfway through the document the thumb is at {:?}, where halfway \
             down its track is {:?}",
            middle_thumb.top(),
            expected
        );
    }

    // Reproduces the two real E2E findings for the generic (non-uniform-list)
    // `custom_scrollbars` path: scrolling one axis must not move or resize the
    // OTHER axis's thumb, and must not move the SAME axis's thumb along its
    // cross-axis (perpendicular) coordinate -- only its along-axis position
    // should track the scroll.
    #[gpui::test]
    fn generic_scrollbar_cross_axis_position_is_unaffected_by_scroll(cx: &mut TestAppContext) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = ScrollHandle::new();
        let view = cx.add_window(|_window, _cx| GenericScrollbarFrame {
            handle: handle.clone(),
            state: None,
        });
        let cx = &mut gpui::VisualTestContext::from_window(*view, cx);

        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let (h_before, v_before) = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    (
                        state
                            .thumb_for_axis(ScrollbarAxis::Horizontal)
                            .map(|t| t.thumb_bounds),
                        state
                            .thumb_for_axis(ScrollbarAxis::Vertical)
                            .map(|t| t.thumb_bounds),
                    )
                })
            })
            .unwrap();
        let h_before = h_before.expect("horizontal thumb should exist before scroll");
        let v_before = v_before.expect("vertical thumb should exist before scroll");

        // Scroll ONLY the vertical axis -- the horizontal thumb's entire
        // geometry (both axes of its bounds) must stay identical, since
        // nothing about the viewport width or horizontal content changed.
        handle.set_offset(point(px(0.), px(-500.)));
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let (h_after, v_after) = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    (
                        state
                            .thumb_for_axis(ScrollbarAxis::Horizontal)
                            .map(|t| t.thumb_bounds),
                        state
                            .thumb_for_axis(ScrollbarAxis::Vertical)
                            .map(|t| t.thumb_bounds),
                    )
                })
            })
            .unwrap();
        let h_after = h_after.expect("horizontal thumb should still exist after a vertical scroll");
        let v_after = v_after.expect("vertical thumb should still exist after a vertical scroll");

        assert_eq!(
            h_before, h_after,
            "scrolling vertically must not move or resize the horizontal thumb: before {:?}, after {:?}",
            h_before, h_after
        );
        assert_eq!(
            v_before.origin.x, v_after.origin.x,
            "the vertical thumb's cross-axis (horizontal) position must stay fixed across a \
             vertical scroll: before {:?}, after {:?}",
            v_before, v_after
        );
        assert_eq!(
            v_before.size.width, v_after.size.width,
            "the vertical thumb's width must stay fixed across a vertical scroll"
        );
        assert_ne!(
            v_before.origin.y, v_after.origin.y,
            "the vertical thumb's along-axis (vertical) position MUST move when scrolling \
             vertically -- this is the regression-proof half of the fix"
        );
    }

    // Mirrors `generic_scrollbar_cross_axis_position_is_unaffected_by_scroll`
    // with the axes swapped -- the exact real-world report was "the vertical
    // scrollbar shakes when you swipe horizontally". Also fires several
    // offset changes before a single draw, matching how a fast wheel scroll
    // dispatches multiple deltas well before the scrollbar entity's own
    // render cycle would otherwise catch up: `ScrollbarState::render` used to
    // capture the compensating origin once per render, so a rapid scroll
    // could paint several frames against a stale offset. The fix computes it
    // fresh on every `prepaint`/`paint` instead.
    #[gpui::test]
    fn generic_scrollbar_vertical_thumb_position_is_unaffected_by_a_fast_horizontal_scroll(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = ScrollHandle::new();
        let view = cx.add_window(|_window, _cx| GenericScrollbarFrame {
            handle: handle.clone(),
            state: None,
        });
        let cx = &mut gpui::VisualTestContext::from_window(*view, cx);

        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let v_before = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    state
                        .thumb_for_axis(ScrollbarAxis::Vertical)
                        .map(|t| t.thumb_bounds)
                })
            })
            .unwrap()
            .expect("vertical thumb should exist before scroll");

        // Several horizontal offset changes in a row, with no draw between
        // them -- exactly what a fast wheel scroll produces before the next
        // paint. Only the LAST one should matter to the final paint.
        handle.set_offset(point(px(-100.), px(0.)));
        handle.set_offset(point(px(-300.), px(0.)));
        handle.set_offset(point(px(-700.), px(0.)));
        handle.set_offset(point(px(-1000.), px(0.)));
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let v_after = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    state
                        .thumb_for_axis(ScrollbarAxis::Vertical)
                        .map(|t| t.thumb_bounds)
                })
            })
            .unwrap()
            .expect("vertical thumb should still exist after a horizontal scroll");

        assert_eq!(
            v_before.origin.x, v_after.origin.x,
            "the vertical thumb's on-screen horizontal position must not drift after a fast \
             horizontal scroll: before {:?}, after {:?}",
            v_before, v_after
        );
        assert_eq!(
            v_before.origin.y, v_after.origin.y,
            "the vertical thumb's on-screen vertical position must not move just because the \
             HORIZONTAL offset changed: before {:?}, after {:?}",
            v_before, v_after
        );
    }

    struct CachedFrameAwayFromTheCorner(Entity<GenericScrollbarFrame>);

    impl Render for CachedFrameAwayFromTheCorner {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().pl(px(40.)).pt(px(30.)).child(
                self.0
                    .clone()
                    .cached(StyleRefinement::default().w(px(400.)).h(px(300.))),
            )
        }
    }

    // A pane is a cached view that rarely starts at the window's corner, and a
    // wide table in a preview is scrolled inside one.
    #[gpui::test]
    fn a_thumb_stays_on_its_track_inside_a_cached_view_away_from_the_corner(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = ScrollHandle::new();
        let frame = cx.new(|_| GenericScrollbarFrame {
            handle: handle.clone(),
            state: None,
        });
        let window = cx.add_window({
            let frame = frame.clone();
            |_window, _cx| CachedFrameAwayFromTheCorner(frame)
        });
        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);

        let draw_and_read_tracks = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
            frame.read_with(cx, |frame, cx| {
                let state = frame.state.as_ref().expect("a drawn scrollbar").read(cx);
                [ScrollbarAxis::Horizontal, ScrollbarAxis::Vertical].map(|axis| {
                    state
                        .thumb_for_axis(axis)
                        .expect("both axes overflow")
                        .track_bounds
                })
            })
        };

        let before = draw_and_read_tracks(cx);
        assert_eq!(
            handle.bounds().origin,
            point(px(40.), px(30.)),
            "the frame was meant to start away from the window's corner"
        );
        handle.set_offset(point(px(-100.), px(-150.)));
        let after = draw_and_read_tracks(cx);

        assert_eq!(handle.offset(), point(px(-100.), px(-150.)));
        assert_eq!(before, after, "the tracks moved away with the content");
    }

    #[gpui::test]
    fn always_visible_thumb_survives_a_scroll(cx: &mut TestAppContext) {
        let handle = MockHandle::new(size(px(300.), px(250.)), size(px(300.), px(1000.)));
        let cx = cx.add_empty_window();

        let state = cx.update(|_window, cx| {
            cx.new(|cx| {
                let parent_id = cx.entity_id();
                ScrollbarState::new_from_config(
                    Scrollbars::always_visible(ScrollAxes::Both).tracked_scroll_handle(&handle),
                    Corners::default(),
                    parent_id,
                    cx,
                )
            })
        });

        state.update(cx, |state, _cx| {
            assert_eq!(
                state.thumb_ranges().count(),
                1,
                "vertical thumb should exist before scroll"
            );
            assert!(
                state.show_state.is_visible(),
                "should be visible before scroll (at rest)"
            );
        });

        // Simulate a scroll the same way a real mouse-wheel event does: only
        // the handle's offset changes.
        handle.set_offset(point(px(0.), px(-400.)));

        // Mirror what `prepaint` does on every render when the computed thumb
        // geometry changes, which a scroll always causes: re-arm visibility.
        state.update(cx, |state, cx| {
            state.show_scrollbars(cx);
        });

        state.update(cx, |state, _cx| {
            assert_eq!(
                state.thumb_ranges().count(),
                1,
                "vertical thumb must still exist after a scroll for an always-visible scrollbar"
            );
            assert!(
                state.show_state.is_visible(),
                "an always-visible scrollbar must remain visible after a scroll, not just at rest"
            );
        });
    }

    // A list-backed panel (db_client / project_panel / git_panel /
    // outline_panel) does NOT scroll its wrapper: the wrapper stays put and the
    // inner `uniform_list` scrolls its own items via its own `track_scroll`
    // handle. The scrollbar is therefore never shifted by `overflow_scroll`.
    // There is deliberately NO `.overflow_scroll()` / `.track_scroll()` on the
    // wrapper here -- that absence is the whole point of the scenario.
    struct UniformListDragFrame {
        handle: UniformListScrollHandle,
        state: Option<Entity<ScrollbarState<UniformListScrollHandle>>>,
        row_count: usize,
    }

    impl Render for UniformListDragFrame {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let parent_id = cx.entity_id();
            let state = self.state.get_or_insert_with(|| {
                cx.new(|cx| {
                    ScrollbarState::new_from_config(
                        Scrollbars::always_visible(ScrollAxes::Vertical)
                            .tracked_scroll_handle(&self.handle),
                        Corners::default(),
                        parent_id,
                        cx,
                    )
                })
            });
            let wrapper = cx.new(|_| ScrollbarStateWrapper(state.clone()));
            let handle = self.handle.clone();
            let row_count = self.row_count;

            div()
                .id("frame")
                .w(px(400.))
                .h(px(300.))
                .child(render_scrollbar(
                    wrapper,
                    div().id("content").size_full().child(
                        uniform_list("rows", row_count, move |range, _window, _cx| {
                            range
                                .map(|i| div().h(px(20.)).child(format!("row {i}")))
                                .collect::<Vec<_>>()
                        })
                        .w_full()
                        .h(px(300.))
                        .track_scroll(&handle),
                    ),
                    cx,
                ))
        }
    }

    // Real thumb-drag simulation for the non-scrolling-wrapper +
    // `UniformListScrollHandle` case (the Database Explorer tree). Dragging the
    // thumb straight down must scroll monotonically downward. Before the fix
    // `ScrollbarElement::origin` returned `-offset` even though this wrapper
    // never applies that offset, so every redraw shifted the track by the
    // offset and the NEXT drag frame's `compute_click_offset` (which subtracts
    // `track_bounds.origin`) fed back on itself: the recorded offsets
    // alternated between ~0 and ~-max on successive frames -- the visible
    // "bounce". The fix makes `origin` a no-op for list handles so the track
    // stays put and the drag maps monotonically.
    #[gpui::test]
    fn uniform_list_thumb_drag_scrolls_monotonically_without_bouncing(cx: &mut TestAppContext) {
        cx.update(|cx| theme::init(theme::LoadThemes::JustBase, cx));
        let handle = UniformListScrollHandle::new();
        let view = cx.add_window(|_window, _cx| UniformListDragFrame {
            handle: handle.clone(),
            state: None,
            row_count: 500,
        });
        let cx = &mut gpui::VisualTestContext::from_window(*view, cx);

        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        };

        // Two draws: the first lets the inner `uniform_list` establish its
        // scroll extent (viewport + max_offset) on the shared handle; the
        // second lets the scrollbar prepaint a real thumb against it.
        draw(cx);
        draw(cx);

        let thumb_center = view
            .update(cx, |frame, _window, cx| {
                frame.state.as_ref().unwrap().update(cx, |state, _cx| {
                    state
                        .thumb_for_axis(ScrollbarAxis::Vertical)
                        .map(|t| t.thumb_bounds.center())
                })
            })
            .unwrap()
            .expect("vertical thumb should exist before the drag");

        cx.simulate_mouse_down(thumb_center, MouseButton::Left, Modifiers::none());
        draw(cx);

        let mut offsets = Vec::new();
        for step in 1..=6 {
            let position = point(thumb_center.x, thumb_center.y + px(20. * step as f32));
            cx.simulate_mouse_move(position, Some(MouseButton::Left), Modifiers::none());
            draw(cx);
            offsets.push(handle.offset().y);
        }
        cx.simulate_mouse_up(thumb_center, MouseButton::Left, Modifiers::none());

        for pair in offsets.windows(2) {
            assert!(
                pair[1] < pair[0],
                "dragging the thumb straight down must scroll monotonically downward -- each \
                 offset strictly more negative than the last; a reversal is the bounce. \
                 Recorded offsets: {:?}",
                offsets
            );
        }
        assert!(
            *offsets.last().unwrap() < offsets[0],
            "the final scroll offset must be further down than the first: {:?}",
            offsets
        );
    }
}
