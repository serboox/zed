use std::time::Duration;

use collections::{HashMap, HashSet};
use fs::Fs;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, ScrollHandle,
    SharedString, Subscription, Task, WeakEntity, Window,
};
use language::LanguageServerName;
use language::language_settings::all_language_settings;
use project::project_settings::{LanguageServerStart, ProjectSettings};
use settings::{
    LspSettings, SemanticTokens, Settings as _, SettingsStore, update_settings_file_with_completion,
};
use task::{TaskId, TaskTemplate};
use terminal::Terminal;
use ui::cyberpunk::CyberpunkSurface as _;
use ui::{ButtonLike, KeyBinding, PopoverMenu, Tooltip, WithScrollbar, cyberpunk, prelude::*};
use util::ResultExt as _;
use workspace::Workspace;

use crate::configurations_file::Kind;
use crate::configurations_store::ConfigurationsStore;

/// The plaque's own height, from the mockup: it sits in a title bar, so it is
/// the bar's row and not a button's.
const PLAQUE_HEIGHT: f32 = 28.0;

/// How tall a gauge segment's content stands: two pixels short of
/// `cyberpunk::SEGMENT_HEIGHT`, because the frame's own hairline top and bottom
/// is part of that number. A gauge taller than the plaque beside it is a gauge
/// that outgrows the bar it sits in.
const SEGMENT_CONTENT_HEIGHT: f32 = 26.0;

/// The width the lit segment's label sits in, whichever of the three it is.
///
/// Sized for the longest of `Eco`, `Balanced` and `Performance`: eleven
/// characters of `LabelSize::Small`, whose type is 13px, and a character of the
/// UI face takes about three fifths of its type size. That estimate lands
/// within a pixel of what `Performance` actually paints, so it carries a margin
/// of its own -- the slot clips instead of ellipsising, and one a hair too
/// narrow is a word with both ends cut off and nothing else looking wrong.
/// `every_label_fits_the_slot_it_is_painted_in` is what keeps it honest.
///
/// Read as rems rather than pixels, so the slot grows with `ui_font_size` the
/// way the label inside it does. As a flat pixel width it held at the shipped
/// font size and clipped at larger ones.
///
/// Fixed rather than grown from the text, because a label that sizes its own
/// parent gives the gauge a different width in every mode, so pressing a
/// segment would resize the gauge and shift everything beside it in the bar.
const LABEL_SLOT_WIDTH: f32 = 11.0 * 13.0 * 0.6 + 8.0;

/// How often the pair looks to see whether the run it points at is still going.
/// Nothing in a terminal tells the title bar that a task has ended, so the pair
/// asks; a draw is only asked for when the answer changes.
const HOW_OFTEN_IT_LOOKS: Duration = Duration::from_secs(1);

/// Which way of running the switcher is pointing at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pointing {
    /// A configuration one of the project's files holds.
    Kept { kind: Kind, at: usize },
    /// A way that was run on the spot and is still remembered, named rather than
    /// numbered: the list of them shifts as things are run, evicted and pinned, and
    /// an index would quietly come to mean a different way.
    Remembered { label: String },
}

/// The one server whose cache priming is worth a switch of its own: it is the
/// only one this fork ships an `initialization_options` default for.
const RUST_ANALYZER: &str = "rust-analyzer";

/// How much the editor may spend on answering a question about the code.
///
/// Named for the cost, not the mechanism: the reader is choosing what to spend,
/// and the same three names name the same scale on every laptop power menu.
/// Three rather than two, because the choice between no types at all and every
/// hint repainting on each keystroke is not the one a reader wants to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnsweringMode {
    /// The index alone. Nothing starts on its own.
    Eco,
    /// A server for the language being read, for the one thing an index cannot
    /// work out.
    Balanced,
    /// Every hint a server can give, warmed before it is asked for.
    Performance,
}

/// What a mode is, spelled out in the settings it stands for.
///
/// A mode is not stored anywhere: it is read back out of these four values, so
/// editing `settings.json` by hand moves the lit segment as surely as pressing
/// one does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AnsweringCost {
    start: LanguageServerStart,
    prime_caches: bool,
    inlay_hints: bool,
    semantic_tokens: SemanticTokens,
}

impl AnsweringMode {
    const ALL: [Self; 3] = [Self::Eco, Self::Balanced, Self::Performance];

    fn costs(self) -> AnsweringCost {
        match self {
            Self::Eco => AnsweringCost {
                start: LanguageServerStart::ByHand,
                prime_caches: false,
                inlay_hints: false,
                semantic_tokens: SemanticTokens::Off,
            },
            Self::Balanced => AnsweringCost {
                start: LanguageServerStart::Automatically,
                prime_caches: false,
                inlay_hints: false,
                semantic_tokens: SemanticTokens::Off,
            },
            Self::Performance => AnsweringCost {
                start: LanguageServerStart::Automatically,
                prime_caches: true,
                inlay_hints: true,
                semantic_tokens: SemanticTokens::Combined,
            },
        }
    }

    /// The mode these settings are, if they are one of the three at all.
    fn matching(cost: AnsweringCost) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.costs() == cost)
    }

    /// The mode the editor is in right now. `None` when the settings are some
    /// mixture of their own, which is a state the reader is allowed to be in.
    fn in_effect(cx: &App) -> Option<Self> {
        Self::matching(AnsweringCost::in_effect(cx))
    }

    fn icon(self) -> IconName {
        match self {
            Self::Eco => IconName::ListTree,
            Self::Balanced => IconName::Code,
            // A flame rather than a sparkle: a sparkle means AI everywhere else
            // in this chrome, and this mode honestly burns.
            Self::Performance => IconName::Flame,
        }
    }

    /// What it costs, rather than what it does -- the cost is the part the
    /// reader is choosing between.
    fn tooltip(self) -> &'static str {
        match self {
            Self::Eco => "The editor answers from its own index. No language server starts.",
            Self::Balanced => {
                "A server starts for the language you are in. Types on hover, completion by type."
            }
            Self::Performance => {
                "Hints in the line, semantic colour, caches warmed before you ask. Costs the most."
            }
        }
    }

    /// Which stop of the load scale this mode paints in. The gauge is the one
    /// place in this chrome where a hue carries information rather than
    /// decoration, which is why the scale is declared in the palette rather
    /// than mixed here.
    fn load(self) -> cyberpunk::Load {
        match self {
            Self::Eco => cyberpunk::Load::Calm,
            Self::Balanced => cyberpunk::Load::Warm,
            Self::Performance => cyberpunk::Load::Hot,
        }
    }

    /// How far along the scale this mode sits, so a segment can tell whether the
    /// gauge is filled as far as it.
    fn stop(self) -> u8 {
        match self {
            Self::Eco => 0,
            Self::Balanced => 1,
            Self::Performance => 2,
        }
    }

    /// Shown on the lit segment alone: three labels do not fit in the bar, and
    /// one makes the state unmistakable. The longest of them decides the width
    /// of the slot all three sit in -- [`LABEL_SLOT_WIDTH`] -- so a name longer
    /// than `Performance` costs the bar width in every mode, not just its own.
    fn label(self) -> &'static str {
        match self {
            Self::Eco => "Eco",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    /// Names the label on the lit segment. The slot it sits in is a fixed
    /// width and clips without an ellipsis, so a label that outgrew it would be
    /// cut off with nothing else looking wrong -- this is what a test measures
    /// it against.
    fn label_selector(self) -> &'static str {
        match self {
            Self::Eco => "answering-mode-eco-label",
            Self::Balanced => "answering-mode-balanced-label",
            Self::Performance => "answering-mode-performance-label",
        }
    }

    /// Names the segment itself: the element it is, and the thing a test
    /// presses.
    fn segment_selector(self) -> &'static str {
        match self {
            Self::Eco => "answering-mode-eco",
            Self::Balanced => "answering-mode-balanced",
            Self::Performance => "answering-mode-performance",
        }
    }

    /// Names whether the segment is the lit one. `IconButton` paints the same
    /// bounds whichever colour its icon is, so this is the only place the lit
    /// state is legible from outside the render.
    fn state_selector(self, lit: bool) -> &'static str {
        match (self, lit) {
            (Self::Eco, true) => "answering-mode-eco-lit",
            (Self::Eco, false) => "answering-mode-eco-dim",
            (Self::Balanced, true) => "answering-mode-balanced-lit",
            (Self::Balanced, false) => "answering-mode-balanced-dim",
            (Self::Performance, true) => "answering-mode-performance-lit",
            (Self::Performance, false) => "answering-mode-performance-dim",
        }
    }

    /// Names a filled segment and the colour it is filled in -- the colour being
    /// the stop of the mode in effect, not this segment's own. A fill is a
    /// background, and a background paints the same bounds as no background at
    /// all, so this is the only place the level the gauge reads at is legible
    /// from outside the render.
    ///
    /// Written out rather than composed, because `debug_bounds` looks a selector
    /// up by a `&'static str` and a formatted one could not be passed to it.
    fn fill_selector(self, filled_in: Self) -> &'static str {
        match (self, filled_in) {
            (Self::Eco, Self::Eco) => "answering-mode-eco-fill-calm",
            (Self::Eco, Self::Balanced) => "answering-mode-eco-fill-warm",
            (Self::Eco, Self::Performance) => "answering-mode-eco-fill-hot",
            (Self::Balanced, Self::Eco) => "answering-mode-balanced-fill-calm",
            (Self::Balanced, Self::Balanced) => "answering-mode-balanced-fill-warm",
            (Self::Balanced, Self::Performance) => "answering-mode-balanced-fill-hot",
            (Self::Performance, Self::Eco) => "answering-mode-performance-fill-calm",
            (Self::Performance, Self::Balanced) => "answering-mode-performance-fill-warm",
            (Self::Performance, Self::Performance) => "answering-mode-performance-fill-hot",
        }
    }
}

impl AnsweringCost {
    fn in_effect(cx: &App) -> Self {
        let defaults = &all_language_settings(None, cx).defaults;
        Self {
            start: ProjectSettings::get_global(cx).global_lsp_settings.start,
            prime_caches: caches_are_primed(cx),
            inlay_hints: defaults.inlay_hints.enabled,
            semantic_tokens: defaults.semantic_tokens,
        }
    }
}

/// rust-analyzer primes its caches unless it is told not to, so an absent
/// setting reads as on.
fn caches_are_primed(cx: &App) -> bool {
    ProjectSettings::get_global(cx)
        .lsp
        .get(&LanguageServerName::new_static(RUST_ANALYZER))
        .and_then(|settings| settings.initialization_options.as_ref())
        .and_then(|options| options.pointer("/cachePriming/enable"))
        .and_then(|primed| primed.as_bool())
        .unwrap_or(true)
}

/// The switcher above the editor: what will run, and the two presses that run it.
///
/// It is the one control that answers "again, the same way" without opening
/// anything -- which is the whole point of keeping configurations at all.
pub struct ConfigurationsToolbar {
    store: Entity<ConfigurationsStore>,
    workspace: WeakEntity<Workspace>,
    pointing: Option<Pointing>,
    /// Whether a run was going on the last time the pair looked. Only the change
    /// matters: which pair to paint is read afresh in every draw, and this is
    /// what decides whether a draw is asked for at all.
    a_run_was_going_on: bool,
    /// Whether the window has focus, and whether any part of it is on screen.
    window_active: bool,
    window_visible: bool,
    watching_the_window: Option<[Subscription; 2]>,
    /// Looks at the run while somebody can see the answer change.
    watching_the_run: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

gpui::actions!(
    run_configurations,
    [
        /// Starts what the plaque in the title bar points at.
        RunSelected,
        /// Stops what the plaque in the title bar points at, with everything it
        /// started.
        StopSelected,
        /// Stops what the plaque in the title bar points at and starts it again,
        /// or starts it when it is not running. With nothing for the plaque to
        /// point at, reruns the last task.
        RestartSelected,
        /// Stops every run in the window, the ones the list does not know
        /// included.
        StopAllRunning
    ]
);

/// The plaque of each workspace, so that a key pressed anywhere in the window
/// reaches the one in its title bar.
#[derive(Default)]
struct Plaques(HashMap<gpui::EntityId, gpui::WeakEntity<ConfigurationsToolbar>>);

impl gpui::Global for Plaques {}

/// The plaque in `workspace`'s title bar, when it has one.
fn plaque_of(workspace: &Workspace, cx: &App) -> Option<Entity<ConfigurationsToolbar>> {
    cx.try_global::<Plaques>()?
        .0
        .get(&workspace.weak_handle().entity_id())?
        .upgrade()
}

/// Lets `act` loose on the plaque of `workspace`, once the action that asked
/// for it is over: the plaque reads and updates the workspace to find its runs,
/// and the workspace is still being updated by the action. Says whether the
/// workspace has a plaque.
fn on_the_plaque(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    act: impl FnOnce(&mut ConfigurationsToolbar, &mut Window, &mut Context<ConfigurationsToolbar>)
    + 'static,
) -> bool {
    let Some(plaque) = plaque_of(workspace, cx) else {
        return false;
    };
    window.defer(cx, move |window, cx| {
        plaque.update(cx, |plaque, cx| act(plaque, window, cx));
    });
    true
}

/// Points the plaque of `workspace` at a configuration, as a click on its row in the
/// list does, and starts it when `run` is set, as Enter does there. Says whether the
/// workspace has a plaque.
pub(crate) fn choose_on_the_plaque(
    workspace: &Workspace,
    pointing: Pointing,
    run: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    on_the_plaque(workspace, window, cx, move |plaque, window, cx| {
        plaque.point_at(pointing, cx);
        if run {
            plaque.run(window, cx);
        }
    })
}

/// Makes the keys do what the plaque's buttons do. A key with no plaque to act
/// on goes on to whatever else is bound to it.
pub(crate) fn register_the_keys(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &RunSelected, window, cx| {
        if !on_the_plaque(workspace, window, cx, |plaque, window, cx| {
            plaque.run(window, cx)
        }) {
            cx.propagate();
        }
    });
    workspace.register_action(|workspace, _: &StopSelected, window, cx| {
        if !on_the_plaque(workspace, window, cx, |plaque, _, cx| plaque.stop(cx)) {
            cx.propagate();
        }
    });
    workspace.register_action(|workspace, _: &StopAllRunning, window, cx| {
        if !on_the_plaque(workspace, window, cx, |plaque, _, cx| plaque.stop_all(cx)) {
            cx.propagate();
        }
    });
    workspace.register_action(|workspace, _: &RestartSelected, window, cx| {
        let points_at_something =
            plaque_of(workspace, cx).is_some_and(|plaque| plaque.read(cx).pointing.is_some());
        if points_at_something {
            on_the_plaque(workspace, window, cx, |plaque, window, cx| {
                plaque.restart_or_run(window, cx);
            });
        } else {
            window.dispatch_action(Box::new(zed_actions::Rerun::default()), cx);
        }
    });
}

impl ConfigurationsToolbar {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let weak_self = cx.weak_entity();
        let plaques = cx.default_global::<Plaques>();
        plaques.0.retain(|_, plaque| plaque.upgrade().is_some());
        plaques
            .0
            .insert(workspace.weak_handle().entity_id(), weak_self);
        let store = crate::configurations_store::store_for(workspace.project(), cx);
        let subscription = cx.observe(&store, |toolbar, _, cx| {
            toolbar.keep_pointing_at_something(cx);
            cx.notify();
        });
        let mut toolbar = Self {
            store,
            workspace: workspace.weak_handle(),
            pointing: None,
            a_run_was_going_on: false,
            window_active: false,
            window_visible: false,
            watching_the_window: None,
            watching_the_run: None,
            _subscriptions: vec![subscription],
        };
        toolbar.keep_pointing_at_something(cx);
        toolbar
    }

    /// Starts following the window the pair is drawn in, at the first draw: a
    /// pair that is never drawn has nothing to keep up to date.
    fn follow_the_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.watching_the_window.is_some() {
            return;
        }
        self.window_active = window.is_window_active();
        self.window_visible = window.visibility().is_visible();
        self.watching_the_window = Some([
            cx.observe_window_activation(window, |toolbar, window, cx| {
                toolbar.window_active = window.is_window_active();
                toolbar.look_while_it_matters(cx);
            }),
            cx.observe_window_visibility(window, |toolbar, visibility, _, cx| {
                toolbar.window_visible = visibility.is_visible();
                toolbar.look_while_it_matters(cx);
            }),
        ]);
        self.look_while_it_matters(cx);
    }

    /// A window without focus starts nothing, so there the pair only waits for
    /// a run that is going on to end; a window nobody can see waits for nothing.
    fn has_something_to_look_for(&self) -> bool {
        self.window_visible && (self.window_active || self.a_run_was_going_on)
    }

    fn look_while_it_matters(&mut self, cx: &mut Context<Self>) {
        if !self.window_visible {
            self.watching_the_run = None;
            return;
        }
        // A look already going on ends by itself, after one more look: a run
        // may have started since the last one.
        if self.watching_the_run.is_some() || !self.has_something_to_look_for() {
            return;
        }
        self.watching_the_run = Some(cx.spawn(async move |toolbar, cx| {
            loop {
                let goes_on = toolbar.update(cx, |toolbar, cx| {
                    let going_on = toolbar.the_run_it_points_at(cx).is_some();
                    if going_on != toolbar.a_run_was_going_on {
                        toolbar.a_run_was_going_on = going_on;
                        cx.notify();
                    }
                    let goes_on = toolbar.has_something_to_look_for();
                    if !goes_on {
                        toolbar.watching_the_run = None;
                    }
                    goes_on
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(HOW_OFTEN_IT_LOOKS).await;
            }
        }));
    }

    /// The first configuration the project keeps, or the newest way run on the
    /// spot, whenever what was pointed at is gone.
    fn keep_pointing_at_something(&mut self, cx: &App) {
        if self.what_it_points_at(cx).is_some() {
            return;
        }
        let store = self.store.read(cx);
        self.pointing = match store.of_kind(Kind::Task).configurations.is_empty() {
            false => Some(Pointing::Kept {
                kind: Kind::Task,
                at: 0,
            }),
            true => match store.of_kind(Kind::Debug).configurations.is_empty() {
                false => Some(Pointing::Kept {
                    kind: Kind::Debug,
                    at: 0,
                }),
                true => store.temporary().first().map(|task| Pointing::Remembered {
                    label: task.label.clone(),
                }),
            },
        };
    }

    /// The name of what will run, and whether it is written down anywhere.
    pub fn what_it_points_at(&self, cx: &App) -> Option<(SharedString, bool)> {
        let store = self.store.read(cx);
        match self.pointing.as_ref()? {
            Pointing::Kept { kind, at } => store
                .get(*kind, *at)
                .map(|configuration| (SharedString::from(configuration.shown_label()), true)),
            Pointing::Remembered { label } => store
                .temporary()
                .iter()
                .find(|task| &task.label == label)
                .map(|task| (SharedString::from(task.label.clone()), false)),
        }
    }

    fn point_at(&mut self, pointing: Pointing, cx: &mut Context<Self>) {
        self.pointing = Some(pointing);
        cx.notify();
    }

    /// The task this pointing would run, if it points at a task at all.
    fn task_at(&self, pointing: &Pointing, cx: &App) -> Option<TaskTemplate> {
        let store = self.store.read(cx);
        match pointing {
            Pointing::Kept { kind, at } => store.get(*kind, *at)?.task.clone(),
            Pointing::Remembered { label } => store
                .temporary()
                .iter()
                .find(|task| &task.label == label)
                .cloned(),
        }
    }

    /// The machine the configuration this pointing would run says it runs on. A
    /// temporary run names none.
    fn machine_at(&self, pointing: &Pointing, cx: &App) -> Option<crate::over_ssh::Machine> {
        match pointing {
            Pointing::Kept { kind, at } => self.store.read(cx).get(*kind, *at)?.machine(),
            Pointing::Remembered { .. } => None,
        }
    }

    /// The debug scenario this pointing would start, if it already is one. A
    /// temporary one is always a plain task, never a debug scenario.
    fn scenario_at(&self, pointing: &Pointing, cx: &App) -> Option<task::DebugScenario> {
        match pointing {
            Pointing::Kept { kind, at } => self
                .store
                .read(cx)
                .get(*kind, *at)
                .and_then(|configuration| configuration.scenario.clone()),
            Pointing::Remembered { .. } => None,
        }
    }

    /// Why a debugger cannot be derived for this pointing, or `None` when it
    /// can. A debug configuration is already what debugging is, so it always
    /// can -- there is nothing to derive from it. Nor can a task the project
    /// already keeps a matching debug configuration for: the command being
    /// opaque only means nothing can be derived from it, not that the project
    /// has nothing to debug it with.
    fn cannot_be_debugged(&self, pointing: &Pointing, cx: &App) -> Option<&'static str> {
        if self.scenario_at(pointing, cx).is_some() {
            return None;
        }
        if self.matching_debug_scenario(pointing, cx).is_some() {
            return None;
        }
        let Some(task) = self.task_at(pointing, cx) else {
            return crate::debugging::why_it_cannot_be_debugged("");
        };
        if crate::debugging::a_debugger_can_be_worked_out(&task) {
            return None;
        }
        crate::debugging::why_it_cannot_be_debugged(&task.command)
    }

    /// A debug configuration the project keeps whose label names the same
    /// thing this pointing's task does, for a command no locator can read
    /// anything from. Tried before giving up on debugging a task: a project
    /// that already wrote "Debug API" beside "Run API" meant the two to be
    /// pressed together, not to have the second one refuse.
    /// A debug session worked out from the configuration itself.
    ///
    /// The locators the editor already has read a command and say what it builds,
    /// but they read the *command* -- and a project run through a script that
    /// loads an environment and then execs the compiler hides the program in its
    /// arguments. What is handed to them is therefore the task with the wrapper
    /// taken off, which is the same run in every other respect.
    fn derive_a_scenario(
        &self,
        pointing: &Pointing,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Task<Option<task::DebugScenario>>> {
        let task = self.task_at(pointing, cx)?;
        let readable = crate::debugging::unwrapped(&task).unwrap_or_else(|| task.clone());
        let adapter = crate::debugging::adapter_for(&readable.command)?;
        let dap_store = self
            .workspace
            .upgrade()?
            .read(cx)
            .project()
            .read(cx)
            .dap_store();
        let label: SharedString = task.label.into();
        Some(dap_store.update(cx, |dap_store, cx| {
            dap_store.debug_scenario_for_build_task(
                readable,
                dap::adapters::DebugAdapterName(adapter.into()),
                label,
                cx,
            )
        }))
    }

    fn matching_debug_scenario(
        &self,
        pointing: &Pointing,
        cx: &App,
    ) -> Option<task::DebugScenario> {
        let task = self.task_at(pointing, cx)?;
        let store = self.store.read(cx);
        let mut named_for_it =
            store
                .of_kind(Kind::Debug)
                .configurations
                .iter()
                .filter(|configuration| {
                    configuration.scenario.is_some()
                        && crate::debugging::name_the_same_thing(&task.label, &configuration.label)
                });
        let only_one = named_for_it.next()?;
        // Two configurations named for the same thing leave nothing to choose
        // between them, and starting whichever the file happens to list first is
        // a coin toss the reader cannot see. The window that lists them is where
        // they pick, so this falls through to it.
        match named_for_it.next() {
            Some(_) => None,
            None => only_one.scenario.clone(),
        }
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pointing) = self.pointing.clone() {
            self.run_of(&pointing, window, cx);
        }
    }

    /// Starts `pointing`, whichever configuration the plaque shows: the list
    /// starts one after another from its own rows without moving the plaque.
    pub(crate) fn run_of(
        &mut self,
        pointing: &Pointing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(scenario) = self.scenario_at(pointing, cx) {
            // A debug configuration has only one way of being started.
            self.start_debugging(scenario, window, cx);
            return;
        }
        let Some(task) = self.task_at(pointing, cx) else {
            return;
        };
        let machine = self.machine_at(pointing, cx);
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            crate::configurations_view::run_a_task_on(&workspace, task, machine, cx).await;
        })
        .detach();
    }

    fn debug(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pointing) = self.pointing.clone() else {
            window.dispatch_action(
                Box::new(zed_actions::run_configurations::OpenRunConfigurations),
                cx,
            );
            return;
        };
        if let Some(scenario) = self.scenario_at(&pointing, cx) {
            self.start_debugging(scenario, window, cx);
            return;
        }
        if let Some(scenario) = self.matching_debug_scenario(&pointing, cx) {
            self.start_debugging(scenario, window, cx);
            return;
        }
        // Worked out from the configuration's own fields rather than from a
        // second entry written by hand: one configuration, two presses.
        if let Some(deriving) = self.derive_a_scenario(&pointing, cx) {
            cx.spawn_in(window, async move |toolbar, cx| {
                let derived = deriving.await;
                toolbar
                    .update_in(cx, |toolbar, window, cx| match derived {
                        Some(scenario) => toolbar.start_debugging(scenario, window, cx),
                        // The program was one a debugger knows, and it still could
                        // not be worked out. The window that lists configurations
                        // is where one is written by hand.
                        None => window.dispatch_action(
                            Box::new(zed_actions::run_configurations::OpenRunConfigurations),
                            cx,
                        ),
                    })
                    .log_err();
            })
            .detach();
            return;
        }
        // Neither a debug configuration of its own, nor one the project keeps
        // under a matching name; the window that lists them is where one is
        // written for it, rather than one being conjured here.
        window.dispatch_action(
            Box::new(zed_actions::run_configurations::OpenRunConfigurations),
            cx,
        );
    }

    /// The run of what the plaque points at that is still going on, if one is.
    ///
    /// A run is matched to its configuration by the hash of the template it was
    /// resolved from, which every `TaskId` carries: matching on the label
    /// instead would claim a run that another configuration happens to have
    /// substituted to the same words. When no terminal can be tied to this
    /// configuration the answer is `None`, so the pair keeps offering Run and
    /// Debug rather than offering to stop a run it cannot name.
    fn the_run_it_points_at(&self, cx: &App) -> Option<(Entity<Terminal>, TaskId)> {
        self.the_run_of(self.pointing.as_ref()?, cx)
    }

    fn the_run_of(&self, pointing: &Pointing, cx: &App) -> Option<(Entity<Terminal>, TaskId)> {
        let template = self.task_at(pointing, cx)?;
        let workspace = self.workspace.upgrade()?;
        let terminal = crate::run_instances::runs_of(workspace.read(cx), &template, cx)
            .into_iter()
            .next()?;
        let task_id = terminal.read(cx).task()?.spawned_task.id.clone();
        Some((terminal, task_id))
    }

    /// Every debug session this configuration started that is still alive.
    ///
    /// A run started through the debugger lives in the debugger, not in a
    /// terminal, so looking only there answers "nothing is running" about a
    /// program the reader can plainly see running. A session is told from its
    /// configuration by its label, which is one of: the label of the debug
    /// configuration itself; the label of the debug configuration a task is
    /// paired with; the label of the task, for a session worked out from it.
    /// Every session that carries one of them counts -- two can be going on
    /// at once.
    fn sessions_of(
        &self,
        pointing: &Pointing,
        cx: &App,
    ) -> Vec<Entity<project::debugger::session::Session>> {
        let mut labels: Vec<SharedString> = Vec::new();
        if let Some(scenario) = self.scenario_at(pointing, cx) {
            labels.push(scenario.label);
        }
        if let Some(scenario) = self.matching_debug_scenario(pointing, cx) {
            labels.push(scenario.label);
        }
        if let Some(task) = self.task_at(pointing, cx) {
            labels.push(task.label.into());
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        let project = workspace.read(cx).project().clone();
        project
            .read(cx)
            .dap_store()
            .read(cx)
            .sessions()
            .filter(|session| {
                let session = session.read(cx);
                !session.is_terminated()
                    && session.label().is_some_and(|label| labels.contains(&label))
            })
            .cloned()
            .collect()
    }

    /// Whether what this points at is running, by either way of starting it.
    fn it_is_running(&self, cx: &App) -> bool {
        self.pointing
            .as_ref()
            .is_some_and(|pointing| self.is_running_of(pointing, cx))
    }

    pub(crate) fn is_running_of(&self, pointing: &Pointing, cx: &App) -> bool {
        self.the_run_of(pointing, cx).is_some() || !self.sessions_of(pointing, cx).is_empty()
    }

    /// Every listed configuration that has a run going on.
    pub(crate) fn running(&self, cx: &App) -> Vec<Pointing> {
        self.listed(cx)
            .into_iter()
            .map(|(_, pointing)| pointing)
            .filter(|pointing| self.is_running_of(pointing, cx))
            .collect()
    }

    /// The running configurations Restart can start again: runs in a
    /// terminal. A debug session is stopped from here, and restarted from the
    /// debugger.
    pub(crate) fn restartable(&self, cx: &App) -> Vec<Pointing> {
        self.running(cx)
            .into_iter()
            .filter(|pointing| self.the_run_of(pointing, cx).is_some())
            .collect()
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(pointing) = self.pointing.clone() {
            self.stop_of(&pointing, cx);
        }
    }

    pub(crate) fn stop_of(&mut self, pointing: &Pointing, cx: &mut Context<Self>) {
        if let Some(stopping) = self.stop_every_run_of(pointing, cx) {
            stopping.detach();
        }
        for session in self.sessions_of(pointing, cx) {
            session
                .update(cx, |session, cx| session.shutdown(cx))
                .detach();
        }
    }

    /// The debug sessions still alive that were started by the reader, not by
    /// another session of the program being debugged.
    fn live_sessions(&self, cx: &App) -> Vec<Entity<project::debugger::session::Session>> {
        match self.workspace.upgrade() {
            Some(workspace) => crate::run_instances::live_sessions(workspace.read(cx), cx),
            None => Vec::new(),
        }
    }

    /// How many runs are going on in the window: every task that is still
    /// running, however it was started, and every debug session. The list of
    /// configurations knows only the runs it started itself, and a count that
    /// left the others out would say "2 running" beside a third that nothing on
    /// screen could stop.
    pub(crate) fn running_count(&self, cx: &App) -> usize {
        let runs = self
            .workspace
            .upgrade()
            .map(|workspace| crate::run_instances::running_terminals(workspace.read(cx), cx).len())
            .unwrap_or(0);
        runs + self.live_sessions(cx).len()
    }

    /// Stops every run at once, the ones the list does not know included.
    pub(crate) fn stop_all(&mut self, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let runs = crate::run_instances::running_terminals(workspace.read(cx), cx);
            crate::run_instances::stop_all_for_good(runs, cx).detach();
        }
        for session in self.live_sessions(cx) {
            session
                .update(cx, |session, cx| session.shutdown(cx))
                .detach();
        }
    }

    /// Restarts every configuration that runs in a terminal, each the way its
    /// own Restart does.
    pub(crate) fn restart_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for pointing in self.restartable(cx) {
            self.restart_of(&pointing, window, cx);
        }
    }

    /// Stops the run, waits for the process to be gone, and only then starts the
    /// same configuration again.
    ///
    /// Ending it here first is what keeps the second process from starting
    /// while the first still holds a port, which fails to bind rather than
    /// replacing it. The start is the configuration's own, not a `Rerun` of
    /// whatever the task history holds: the history forgets a task when its
    /// file is edited, and a restart that asked for a forgotten task would
    /// stop the run and then open a picker.
    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pointing) = self.pointing.clone() {
            self.restart_of(&pointing, window, cx);
        }
    }

    /// Restarts what the plaque points at when it runs in a terminal, starts it
    /// when it is not running, and leaves a debug session to the debugger, where
    /// it is restarted.
    fn restart_or_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pointing) = self.pointing.clone() else {
            return;
        };
        if self.the_run_of(&pointing, cx).is_some() {
            self.restart_of(&pointing, window, cx);
        } else if self.sessions_of(&pointing, cx).is_empty() {
            self.run_of(&pointing, window, cx);
        }
    }

    pub(crate) fn restart_of(
        &mut self,
        pointing: &Pointing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.the_run_of(pointing, cx).is_none() {
            return;
        }
        let Some(task) = self.task_at(pointing, cx) else {
            return;
        };
        let machine = self.machine_at(pointing, cx);
        let Some(gone) = self.stop_every_run_of(pointing, cx) else {
            return;
        };
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            gone.await;
            crate::configurations_view::run_a_task_on(&workspace, task, machine, cx).await;
        })
        .detach();
    }

    /// Stops every run of `pointing`, with everything each run started, and
    /// resolves once none of it is left.
    fn stop_every_run_of(&self, pointing: &Pointing, cx: &mut Context<Self>) -> Option<Task<bool>> {
        let template = self.task_at(pointing, cx)?;
        let workspace = self.workspace.upgrade()?;
        Some(workspace.update(cx, |workspace, cx| {
            crate::run_instances::stop_every_run_of(workspace, &template, cx)
        }))
    }

    fn start_debugging(
        &mut self,
        scenario: task::DebugScenario,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            crate::configurations_view::start_a_debug_session(&workspace, scenario, cx).await;
        })
        .detach();
    }

    /// Keeps the temporary that carries this name, wherever it now sits: the list
    /// the reader clicked in was made before they clicked, and what is
    /// remembered shifts as things are run and evicted.
    fn pin_named(&mut self, label: &str, cx: &mut Context<Self>) {
        let at = self
            .store
            .read(cx)
            .temporary()
            .iter()
            .position(|task| task.label == label);
        if let Some(at) = at {
            self.pin(at, cx);
        }
    }

    fn pin(&mut self, at: usize, cx: &mut Context<Self>) {
        let writing = self
            .store
            .update(cx, |store, cx| store.pin_temporary(at, cx));
        cx.spawn(async move |toolbar, cx| {
            writing.await.ok();
            toolbar
                .update(cx, |toolbar, cx| {
                    toolbar.keep_pointing_at_something(cx);
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    pub fn listed(&self, cx: &App) -> Vec<(SharedString, Pointing)> {
        listed_in(self.store.read(cx))
    }
}

/// What the dropdown lists: the ones the project keeps, then the ones run on
/// the spot, each with what pressing it would do.
pub(crate) fn listed_in(store: &ConfigurationsStore) -> Vec<(SharedString, Pointing)> {
    let mut listed = Vec::new();
    for kind in [Kind::Task, Kind::Debug] {
        for (at, configuration) in store.of_kind(kind).configurations.iter().enumerate() {
            listed.push((
                SharedString::from(configuration.shown_label()),
                Pointing::Kept { kind, at },
            ));
        }
    }
    for task in store.temporary() {
        listed.push((
            SharedString::from(task.label.clone()),
            Pointing::Remembered {
                label: task.label.clone(),
            },
        ));
    }
    listed
}

impl Render for ConfigurationsToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_the_window(window, cx);
        let pointing_at = self.what_it_points_at(cx);
        let toolbar = cx.entity();
        // `None` for the reason a nonexistent pointing "cannot" be debugged
        // reads as it being fine, which only ever shows up where the debug
        // button is not rendered at all.
        let cannot_be_debugged = self
            .pointing
            .as_ref()
            .and_then(|pointing| self.cannot_be_debugged(pointing, cx));
        // Both under one frame with a hairline between them: two bare icons
        // beside the plaque give no hint that either is pressable, and a frame
        // each reads as a fence. Two segments either way, so nothing on the bar
        // moves when a run starts or ends.
        let pair = pointing_at.as_ref().map(|_| match self.it_is_running(cx) {
            true => self.stop_and_restart(self.the_run_it_points_at(cx).is_some(), cx),
            false => self.run_and_debug(cannot_be_debugged, cx),
        });
        let running = self.running_count(cx);

        h_flex()
            .id("run-configurations-toolbar")
            .debug_selector(|| "run-configurations-toolbar".to_string())
            .flex_none()
            .gap_1()
            .items_center()
            .child(
                PopoverMenu::new("run-configurations-switcher")
                    // Centred on the plaque rather than hung off its left
                    // corner: the list is half again the plaque's width, so a
                    // left corner leaves it all on one side, reaching past the
                    // buttons beside the plaque and reading as theirs.
                    .anchor(gpui::Anchor::TopCenter)
                    .trigger_with_tooltip(
                        Self::plaque(pointing_at.clone(), cx),
                        Tooltip::text(match &pointing_at {
                            Some(_) => "What will run",
                            None => "Say how this project is run",
                        }),
                    )
                    .menu(move |window, cx| {
                        Some(ConfigurationsList::new(toolbar.clone(), window, cx))
                    }),
            )
            .when_some(pair, |plaque, pair| {
                // The count sits on the pair's corner rather than beside it:
                // the middle of the title bar is only so wide, and a word after
                // the pair is what it cuts off.
                plaque.child(
                    div()
                        .relative()
                        .child(ui::cyberpunk::segmented(pair))
                        .when(running > 1, |frame| frame.child(running_badge(running))),
                )
            })
    }
}

/// How many runs are going on, on the corner of the frame the run controls
/// stand in: a number, so it takes no more room than a corner, with the
/// accent that stands for data.
fn running_badge(running: usize) -> gpui::Stateful<gpui::Div> {
    let accent = cyberpunk::Accent::Cyan;
    div()
        .id("run-configurations-running-count")
        .debug_selector(|| "run-configurations-running-count".to_string())
        .absolute()
        .top(px(-3.))
        .right(px(-4.))
        .h(px(14.))
        .min_w(px(14.))
        .px(px(3.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(accent.border())
        .bg(cyberpunk::canvas())
        .text_size(px(9.))
        .text_color(accent.bright())
        .child(if running > 99 {
            "99+".to_string()
        } else {
            running.to_string()
        })
}

impl ConfigurationsToolbar {
    /// The pair while nothing is running: the two ways of starting this one
    /// configuration, which is the same configuration either way.
    fn run_and_debug(
        &self,
        cannot_be_debugged: Option<&'static str>,
        cx: &Context<Self>,
    ) -> [AnyElement; 2] {
        [
            // Wrapped in its own div, as the debug button below is: `IconButton`
            // paints another `IconName::PlayFilled` of its own inside the plaque
            // beside it, and a bare `ICON-PlayFilled` selector would land on
            // whichever one painted last rather than on this button.
            div()
                .debug_selector(|| "run-configurations-run-button".to_string())
                .child(
                    IconButton::new("run-configurations-run", IconName::PlayFilled)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Accent)
                        .tooltip(Tooltip::text("Run it"))
                        .on_click(cx.listener(|toolbar, _, window, cx| toolbar.run(window, cx))),
                )
                .into_any_element(),
            // Wrapped in its own div: `IconButton` has no `debug_selector` of
            // its own to tell a test which of the two states was painted, and a
            // `disabled` button otherwise looks identical to an enabled one on
            // bounds alone.
            div()
                .debug_selector(move || {
                    match cannot_be_debugged {
                        Some(_) => "run-configurations-debug-disabled",
                        None => "run-configurations-debug-enabled",
                    }
                    .to_string()
                })
                .child(
                    IconButton::new("run-configurations-debug", IconName::Debug)
                        .icon_size(IconSize::Small)
                        // Green while it can be pressed, muted while it cannot: a
                        // button that looks alive and does nothing is the fault
                        // this pair already had once.
                        .icon_color(match cannot_be_debugged {
                            Some(_) => Color::Muted,
                            None => Color::Success,
                        })
                        .disabled(cannot_be_debugged.is_some())
                        .tooltip(Tooltip::text(cannot_be_debugged.unwrap_or("Debug it")))
                        .on_click(cx.listener(|toolbar, _, window, cx| toolbar.debug(window, cx))),
                )
                .into_any_element(),
        ]
    }

    /// The pair while the run it points at is going on. The glyph changes along
    /// with the colour, so which state the pair is in survives a screen that
    /// shows no colour at all.
    ///
    /// A debug session is stopped from here and restarted from the debugger, so
    /// for one the second segment is there but cannot be pressed, and says
    /// where to go instead: a button that looks alive and does nothing is the
    /// fault the other pair already had once.
    fn stop_and_restart(&self, restartable: bool, cx: &Context<Self>) -> [AnyElement; 2] {
        let restart = match restartable {
            true => segment(
                "run-configurations-restart",
                IconName::Rerun,
                Color::Accent,
                "Stop the run and start it again",
                cx.listener(|toolbar, _, window, cx| toolbar.restart(window, cx)),
            ),
            false => div()
                .debug_selector(|| "run-configurations-restart-disabled".to_string())
                .child(
                    IconButton::new("run-configurations-restart", IconName::Rerun)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .disabled(true)
                        .tooltip(Tooltip::text(
                            "A debug session is restarted from the debugger",
                        )),
                )
                .into_any_element(),
        };
        [
            segment(
                "run-configurations-stop",
                IconName::Stop,
                Color::Error,
                "Stop the run",
                cx.listener(|toolbar, _, _window, cx| toolbar.stop(cx)),
            ),
            restart,
        ]
    }
}

/// One segment of the pair, named twice: once by what it is, so a test can press
/// it, and once by the colour it carries, so a test can read that colour back.
/// `IconButton` paints the same bounds whichever colour its icon is, and the
/// name is taken from the value the icon is coloured with rather than written
/// beside it.
fn segment(
    selector: &'static str,
    icon: IconName,
    colour: Color,
    tooltip: &'static str,
    pressed: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .debug_selector(move || format!("{selector}-button"))
        .child(
            div()
                .debug_selector(move || format!("{selector}-in-{}", named(colour)))
                .child(
                    IconButton::new(selector, icon)
                        .icon_size(IconSize::Small)
                        .icon_color(colour)
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(pressed),
                ),
        )
        .into_any_element()
}

/// What a theme colour is called, for a selector that has to say which one was
/// used.
fn named(colour: Color) -> &'static str {
    match colour {
        Color::Accent => "accent",
        Color::Error => "error",
        Color::Success => "success",
        Color::Muted => "muted",
        _ => "other",
    }
}

/// The load gauge: the three answering modes as one framed scale at the right of
/// the title bar, filled as far as the mode in effect and in that mode's colour.
///
/// A view of its own rather than a second render of [`ConfigurationsToolbar`]:
/// the two groups sit in different slots of the bar, and the gauge needs nothing
/// the toolbar holds -- the mode is read back out of the settings, and the only
/// thing carried here is the workspace whose servers a switch has to be applied
/// to.
pub struct AnsweringModeGauge {
    workspace: WeakEntity<Workspace>,
    _settings_changed: Subscription,
}

impl AnsweringModeGauge {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        Self {
            workspace: workspace.weak_handle(),
            // The mode is read out of the settings rather than held here, so the
            // gauge has to be redrawn whenever they move -- including when they
            // are edited by hand.
            _settings_changed: cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
        }
    }
}

impl Render for AnsweringModeGauge {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let in_effect = AnsweringMode::in_effect(cx);
        let gauge = cyberpunk::segmented(AnsweringMode::ALL.map(|mode| {
            let lit = in_effect == Some(mode);
            // Every stop up to the one in effect is tinted, and all of them in
            // that stop's colour: how far the gauge is filled and what the mode
            // costs are then one glance rather than two. Beyond it, nothing.
            let filled_in = in_effect.filter(|active| mode.stop() <= active.stop());
            let load = mode.load();
            let content = match lit {
                // A `ButtonLike` rather than an `IconButton`: the lit segment
                // carries a label beside its icon, which an `IconButton` has no
                // room for.
                true => ButtonLike::new(mode.segment_selector())
                    .style(ButtonStyle::Transparent)
                    .size(ButtonSize::None)
                    .height(px(SEGMENT_CONTENT_HEIGHT).into())
                    .tooltip(Tooltip::text(mode.tooltip()))
                    .on_click(cx.listener(move |gauge, _, _window, cx| gauge.switch_to(mode, cx)))
                    .child(
                        h_flex()
                            .h(px(SEGMENT_CONTENT_HEIGHT))
                            .px_1p5()
                            .gap_1()
                            .items_center()
                            .child(
                                Icon::new(mode.icon())
                                    .size(IconSize::Small)
                                    .color(Color::Custom(load.border())),
                            )
                            .child(
                                // A slot of one width for all three labels, the
                                // text centred in it and clipped rather than
                                // widening it: the gauge is then the same width
                                // whichever mode is lit, and pressing a segment
                                // moves nothing beside it.
                                div()
                                    .flex_none()
                                    .w(rems_from_px(LABEL_SLOT_WIDTH))
                                    .overflow_hidden()
                                    .flex()
                                    .justify_center()
                                    .child(
                                        div()
                                            .flex_none()
                                            .debug_selector(move || {
                                                mode.label_selector().to_string()
                                            })
                                            .child(
                                                // Single line, so a label the
                                                // slot cannot hold is cut off
                                                // at the sides rather than
                                                // wrapped onto a second line
                                                // the segment's own height
                                                // would then cut off instead.
                                                Label::new(mode.label())
                                                    .size(LabelSize::Small)
                                                    .single_line()
                                                    .color(Color::Custom(load.border())),
                                            ),
                                    ),
                            ),
                    )
                    .into_any_element(),
                false => IconButton::new(mode.segment_selector(), mode.icon())
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Custom(cyberpunk::text_tertiary()))
                    .tooltip(Tooltip::text(mode.tooltip()))
                    .on_click(cx.listener(move |gauge, _, _window, cx| gauge.switch_to(mode, cx)))
                    .into_any_element(),
            };
            // Three frames of the same bounds: the outer one is the segment, the
            // middle one says whether it is filled and in what colour, the inner
            // one says whether it is the lit one.
            div()
                .debug_selector(move || mode.segment_selector().to_string())
                .relative()
                .flex()
                .items_center()
                .h(px(SEGMENT_CONTENT_HEIGHT))
                .when_some(filled_in, |segment, active| {
                    segment.bg(active.load().fill())
                })
                .child(
                    div()
                        .when_some(filled_in, |fill, active| {
                            fill.debug_selector(move || mode.fill_selector(active).to_string())
                        })
                        .child(
                            div()
                                .debug_selector(move || mode.state_selector(lit).to_string())
                                .child(content),
                        ),
                )
                .when(lit, |segment| {
                    segment.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .w_full()
                            .h(px(2.))
                            .bg(load.border()),
                    )
                })
                .into_any_element()
        }));
        gauge.debug_selector(|| "answering-mode-gauge".to_string())
    }
}

impl AnsweringModeGauge {
    /// Writes the mode's settings, and only once they have landed asks the
    /// servers to match: the store decides what may start by reading the
    /// settings, so starting anything before the file is written starts nothing.
    fn switch_to(&mut self, mode: AnsweringMode, cx: &mut Context<Self>) {
        let costs = mode.costs();
        let written =
            update_settings_file_with_completion(<dyn Fs>::global(cx), cx, move |settings, _| {
                settings.global_lsp_settings.get_or_insert_default().start = Some(costs.start);
                let rust_analyzer = settings
                    .project
                    .lsp
                    .0
                    .entry(RUST_ANALYZER.into())
                    .or_insert_with(|| LspSettings {
                        binary: None,
                        settings: None,
                        initialization_options: None,
                        enable_lsp_tasks: true,
                        fetch: None,
                    });
                let options = rust_analyzer
                    .initialization_options
                    .get_or_insert_with(|| serde_json::json!({}));
                if let Some(options) = options.as_object_mut() {
                    options.insert(
                        "cachePriming".to_string(),
                        serde_json::json!({ "enable": costs.prime_caches }),
                    );
                }
                let defaults = &mut settings.project.all_languages.defaults;
                defaults.inlay_hints.get_or_insert_default().enabled = Some(costs.inlay_hints);
                defaults.semantic_tokens = Some(costs.semantic_tokens);
            });
        cx.spawn(async move |gauge, cx| {
            match written.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::error!("could not write the answering mode: {error:#}");
                    return;
                }
                Err(_) => return,
            }
            gauge
                .update(cx, |gauge, cx| gauge.match_the_servers_to(mode, cx))
                .log_err();
        })
        .detach();
    }

    /// The buffers already open keep whatever servers they have until they are
    /// told otherwise, so a switch that only wrote the settings would be a lie
    /// in both directions.
    fn match_the_servers_to(&self, mode: AnsweringMode, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let (lsp_store, open_buffers) = {
            let project = project.read(cx);
            (project.lsp_store(), project.opened_buffers(cx))
        };
        lsp_store.update(cx, |lsp_store, cx| match mode {
            // Not `stop_all_language_servers`: that latches the store shut until
            // every server is restarted, and asking for one by hand afterwards
            // would then do nothing.
            AnsweringMode::Eco => lsp_store
                .stop_language_servers_for_buffers(open_buffers, HashSet::default(), cx)
                .detach_and_log_err(cx),
            AnsweringMode::Balanced | AnsweringMode::Performance => {
                lsp_store.restart_all_language_servers(cx)
            }
        });
    }
}

impl ConfigurationsToolbar {
    /// The plaque itself: the glyph of what will run, its name, and the arrow
    /// that says there are others. Wide enough to read a name in, and no wider,
    /// since the bar's two ends have to fit beside it.
    fn plaque(pointing_at: Option<(SharedString, bool)>, cx: &App) -> ButtonLike {
        let (name, kept) = match pointing_at {
            Some((name, kept)) => (name, kept),
            None => (SharedString::from("Nothing to run yet"), true),
        };
        // A `ButtonLike` rather than a styled div: what opens the list has to be
        // clickable and toggleable for the popover to drive it, and a bare div is
        // neither.
        ButtonLike::new("run-configurations-plaque")
            .style(ButtonStyle::OutlinedCustom(cyberpunk::border_dim()))
            .size(ButtonSize::None)
            .height(px(PLAQUE_HEIGHT).into())
            .child(
                h_flex()
                    .debug_selector(|| "run-configurations-plaque".to_string())
                    .h(px(PLAQUE_HEIGHT))
                    // Half again the width the mockup drew it at: a
                    // configuration's name is longer than the mockup's example
                    // and was being cut off at the arrow.
                    .w(px(429.))
                    .min_w_0()
                    .max_w(px(510.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .child(
                        Icon::new(match kept {
                            true => IconName::PlayFilled,
                            false => IconName::PlayOutlined,
                        })
                        .size(IconSize::XSmall)
                        .color(match kept {
                            true => Color::Accent,
                            false => Color::Muted,
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .cyberpunk_monospace(cx)
                            .text_size(px(13.))
                            .text_color(match kept {
                                true => cyberpunk::text_primary(),
                                false => cyberpunk::text_secondary(),
                            })
                            .when(!kept, |name| name.italic())
                            .child(name),
                    )
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
    }
}

/// One row of the list: what it is called, what pointing at it means, and which
/// of the three kinds it is -- which is the whole of its look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAction {
    Run,
    Restart,
    Stop,
}

struct Row {
    name: SharedString,
    pointing: Pointing,
    kind: RowKind,
    /// Whether Shift-Enter on this row could derive a debug session, worked
    /// out once when the list is built rather than on every repaint.
    can_be_debugged: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) enum RowKind {
    /// A task one of the project's files holds.
    Kept,
    /// A debug configuration one of the project's files holds.
    Debugged,
    /// Run on the spot and still remembered.
    Temporary,
}

impl RowKind {
    pub(crate) fn of(pointing: &Pointing) -> Self {
        match pointing {
            Pointing::Kept {
                kind: Kind::Debug, ..
            } => RowKind::Debugged,
            Pointing::Kept { .. } => RowKind::Kept,
            Pointing::Remembered { .. } => RowKind::Temporary,
        }
    }

    fn heading(&self) -> &'static str {
        match self {
            RowKind::Temporary => "RUN ON THE SPOT",
            _ => "KEPT IN THE PROJECT",
        }
    }

    pub(crate) fn icon(&self) -> IconName {
        match self {
            RowKind::Kept => IconName::PlayFilled,
            RowKind::Debugged => IconName::Circle,
            RowKind::Temporary => IconName::PlayOutlined,
        }
    }
}

/// The list the plaque drops down. A view of its own rather than a context
/// menu: the rows carry a heading, two hints on the one that is chosen, and an
/// action of their own for keeping a temporary one, and a menu of entries can
/// carry none of that.
pub struct ConfigurationsList {
    toolbar: WeakEntity<ConfigurationsToolbar>,
    focus: FocusHandle,
    rows: Vec<Row>,
    /// The row the arrow keys are on, which is the one Enter runs.
    highlighted: usize,
    scroll: ScrollHandle,
}

impl EventEmitter<gpui::DismissEvent> for ConfigurationsList {}

impl Focusable for ConfigurationsList {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConfigurationsList {
    /// Every row is this tall, from the mockup: two lines of this list take the
    /// room one line of the form does, so a long list is still a list.
    const ROW_HEIGHT: f32 = 28.0;
    /// Half again the plaque, so a name the plaque truncates is readable here --
    /// the proportion the mockup drew, kept as the plaque itself grew.
    const WIDTH: f32 = 630.0;
    /// The list scrolls past this; the actions below the rule stay put.
    const MOST_ROWS_SHOWN: f32 = 12.0;

    fn new(
        toolbar: Entity<ConfigurationsToolbar>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let listed = toolbar.read(cx).listed(cx);
        let pointing = toolbar.read(cx).pointing.clone();
        let rows: Vec<Row> = listed
            .into_iter()
            .map(|(name, pointing)| Row {
                kind: RowKind::of(&pointing),
                can_be_debugged: toolbar.read(cx).cannot_be_debugged(&pointing, cx).is_none(),
                name,
                pointing,
            })
            .collect();
        // Opened on the row that would run, so Enter means what the plaque says.
        let highlighted = pointing
            .and_then(|pointing| rows.iter().position(|row| row.pointing == pointing))
            .unwrap_or(0);
        let list = cx.new(|cx| Self {
            toolbar: toolbar.downgrade(),
            focus: cx.focus_handle(),
            rows,
            highlighted,
            scroll: ScrollHandle::new(),
        });
        // Focused, or the arrow keys and Enter would go to whatever had the
        // focus before the list opened.
        list.read(cx).focus.clone().focus(window, cx);
        list
    }

    fn move_to(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.highlighted = row.min(self.rows.len() - 1);
        self.scroll.scroll_to_item(self.child_of(self.highlighted));
        cx.notify();
    }

    /// Where a row sits among the scroll container's children, which is its own
    /// place plus the headings drawn above it. Scrolling to the row's own index
    /// would land on a heading, and further off with every heading passed.
    fn child_of(&self, at: usize) -> usize {
        let mut children: usize = 0;
        let mut said: Option<&'static str> = None;
        for row in self.rows.iter().take(at + 1) {
            let heading = row.kind.heading();
            if said != Some(heading) {
                said = Some(heading);
                children += 1;
            }
            children += 1;
        }
        children.saturating_sub(1)
    }

    fn choose(&mut self, at: usize, debugging: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(at) else {
            return;
        };
        let pointing = row.pointing.clone();
        self.toolbar
            .update(cx, |toolbar, cx| {
                toolbar.point_at(pointing, cx);
                match debugging {
                    true => toolbar.debug(window, cx),
                    false => toolbar.run(window, cx),
                }
            })
            .log_err();
        cx.emit(gpui::DismissEvent);
    }

    /// Points the plaque at a row without running it, which is what clicking one
    /// means: the reader is choosing what the button will do next.
    fn point_at(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(at) else {
            return;
        };
        let pointing = row.pointing.clone();
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.point_at(pointing, cx))
            .log_err();
        cx.emit(gpui::DismissEvent);
    }

    fn keep_in_the_project(&mut self, label: SharedString, cx: &mut Context<Self>) {
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.pin_named(&label, cx))
            .log_err();
        cx.emit(gpui::DismissEvent);
    }

    /// The key that does this, if there is one. An unbound action gets no hint
    /// rather than an empty box where one would be.
    fn hint(
        selector: &'static str,
        action: &dyn gpui::Action,
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let binding = KeyBinding::for_action_in(action, focus, cx);
        binding.has_binding(window).then(|| {
            div()
                .debug_selector(move || selector.to_string())
                .child(binding)
                .into_any_element()
        })
    }

    fn render_row(&self, at: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(at) else {
            return div().into_any_element();
        };
        let temporary = row.kind == RowKind::Temporary;
        let chosen = at == self.highlighted;
        let keeping = temporary.then(|| row.name.clone());
        let can_be_debugged = row.can_be_debugged;
        let (running, restartable) = self
            .toolbar
            .read_with(cx, |toolbar, cx| {
                (
                    toolbar.is_running_of(&row.pointing, cx),
                    toolbar.the_run_of(&row.pointing, cx).is_some(),
                )
            })
            .unwrap_or((false, false));
        let controls = self.render_row_controls(at, running, restartable, cx);
        h_flex()
            .id(("configuration-row", at))
            .debug_selector(move || format!("CONFIGURATION-{at}"))
            .h(px(Self::ROW_HEIGHT))
            .w_full()
            .px_2()
            .gap_2()
            .items_center()
            .when(chosen, |row| row.bg(cyberpunk::row_chosen()))
            .when(!chosen, |row| {
                row.hover(|row| row.bg(cyberpunk::row_hovered()))
            })
            .child(
                Icon::new(row.kind.icon())
                    .size(IconSize::XSmall)
                    .color(match temporary {
                        true => Color::Muted,
                        false => Color::Accent,
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .cyberpunk_monospace(cx)
                    .text_size(px(13.))
                    .text_color(match temporary {
                        true => cyberpunk::text_secondary(),
                        false => cyberpunk::text_primary(),
                    })
                    .when(temporary, |name| name.italic())
                    .child(row.name.clone()),
            )
            // A temporary one is offered the thing it lacks: a place in the
            // project's own files.
            .when_some(keeping, |row, label| {
                row.child(
                    div()
                        .id(("keep-it", at))
                        .debug_selector(move || format!("KEEP-{at}"))
                        .text_size(px(12.))
                        .text_color(cyberpunk::Accent::Cyan.border())
                        .child("keep it")
                        .on_click(cx.listener(move |list, _, _, cx| {
                            list.keep_in_the_project(label.clone(), cx)
                        })),
                )
            })
            // The two presses, on the row they would act on. Shift-Enter is
            // left off a row whose command is opaque: it cannot derive a
            // session either, and a hint for a press that does nothing is a
            // promise the row cannot keep.
            .when(chosen, |row| {
                row.children(Self::hint(
                    "HINT-RUN",
                    &menu::Confirm,
                    &self.focus,
                    window,
                    cx,
                ))
                .when(can_be_debugged, |row| {
                    row.children(Self::hint(
                        "HINT-DEBUG",
                        &menu::SecondaryConfirm,
                        &self.focus,
                        window,
                        cx,
                    ))
                })
            })
            .child(controls)
            .on_click(cx.listener(move |list, _, _, cx| list.point_at(at, cx)))
            .into_any_element()
    }

    /// A row's own Run, or its Restart and Stop while it runs: several
    /// configurations are started and stopped from the list one after another
    /// without closing it or moving the plaque.
    fn render_row_controls(
        &self,
        at: usize,
        running: bool,
        restartable: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let button = |name: &'static str,
                      icon: IconName,
                      colour: Color,
                      tooltip: &'static str,
                      action: RowAction,
                      cx: &mut Context<Self>| {
            div()
                .debug_selector(move || format!("{name}-{at}"))
                .child(
                    IconButton::new((name, at), icon)
                        .icon_size(IconSize::XSmall)
                        .icon_color(colour)
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(cx.listener(move |list, _, window, cx| {
                            list.act_on_row(at, action, window, cx);
                        })),
                )
                .into_any_element()
        };
        let buttons = match running {
            true => {
                let mut buttons = Vec::new();
                if restartable {
                    buttons.push(button(
                        "ROW-RESTART",
                        IconName::Rerun,
                        Color::Accent,
                        "Stop this one and start it again",
                        RowAction::Restart,
                        cx,
                    ));
                }
                buttons.push(button(
                    "ROW-STOP",
                    IconName::Stop,
                    Color::Error,
                    "Stop this one",
                    RowAction::Stop,
                    cx,
                ));
                buttons
            }
            false => vec![button(
                "ROW-RUN",
                IconName::PlayFilled,
                Color::Success,
                "Start this one as well",
                RowAction::Run,
                cx,
            )],
        };
        cyberpunk::segmented(buttons).into_any_element()
    }

    /// One row below the list that acts on every configuration running at once.
    fn render_every_run_action(
        &self,
        selector: &'static str,
        icon: IconName,
        label: String,
        action: RowAction,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .h(px(Self::ROW_HEIGHT))
            .w_full()
            .px_2()
            .gap_2()
            .items_center()
            .hover(|row| row.bg(cyberpunk::row_hovered()))
            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .text_color(cyberpunk::text_secondary())
                    .child(label),
            )
            .on_click(cx.listener(move |list, _, window, cx| {
                list.toolbar
                    .update(cx, |toolbar, cx| match action {
                        RowAction::Stop => toolbar.stop_all(cx),
                        _ => toolbar.restart_all(window, cx),
                    })
                    .log_err();
                cx.notify();
            }))
            .into_any_element()
    }

    fn act_on_row(
        &mut self,
        at: usize,
        action: RowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.get(at) else {
            return;
        };
        let pointing = row.pointing.clone();
        self.toolbar
            .update(cx, |toolbar, cx| match action {
                RowAction::Run => toolbar.run_of(&pointing, window, cx),
                RowAction::Restart => toolbar.restart_of(&pointing, window, cx),
                RowAction::Stop => toolbar.stop_of(&pointing, cx),
            })
            .log_err();
        cx.notify();
    }

    fn render_action(
        &self,
        selector: &'static str,
        icon: IconName,
        label: &'static str,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .h(px(Self::ROW_HEIGHT))
            .w_full()
            .px_2()
            .gap_2()
            .items_center()
            .hover(|row| row.bg(cyberpunk::row_hovered()))
            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .text_color(cyberpunk::text_secondary())
                    .child(label),
            )
            .children(Self::hint(
                "HINT-ACTION",
                action.as_ref(),
                &self.focus,
                window,
                cx,
            ))
            .on_click(cx.listener(move |_, _, window, cx| {
                window.dispatch_action(action.boxed_clone(), cx);
                cx.emit(gpui::DismissEvent);
            }))
            .into_any_element()
    }
}

impl Render for ConfigurationsList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut said: Option<&'static str> = None;
        for at in 0..self.rows.len() {
            let heading = self.rows[at].kind.heading();
            if said != Some(heading) {
                said = Some(heading);
                rows.push(
                    div()
                        .px_2()
                        .pt_2()
                        .pb_1()
                        .text_size(px(11.))
                        .text_color(cyberpunk::text_tertiary())
                        .child(heading)
                        .into_any_element(),
                );
            }
            rows.push(self.render_row(at, window, cx));
        }
        let nothing_yet = self.rows.is_empty();
        let (running, restartable) = self
            .toolbar
            .read_with(cx, |toolbar, cx| {
                (toolbar.running_count(cx), toolbar.restartable(cx).len())
            })
            .unwrap_or((0, 0));

        v_flex()
            .key_context("RunConfigurationsList")
            .track_focus(&self.focus)
            .debug_selector(|| "run-configurations-list".to_string())
            .w(px(Self::WIDTH))
            .cyberpunk_surface()
            .on_action(cx.listener(|list, _: &menu::SelectNext, _, cx| {
                list.move_to(list.highlighted.saturating_add(1), cx)
            }))
            .on_action(cx.listener(|list, _: &menu::SelectPrevious, _, cx| {
                list.move_to(list.highlighted.saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|list, _: &menu::SelectFirst, _, cx| list.move_to(0, cx)))
            .on_action(
                cx.listener(|list, _: &menu::SelectLast, _, cx| list.move_to(usize::MAX, cx)),
            )
            .on_action(cx.listener(|list, _: &menu::Confirm, window, cx| {
                list.choose(list.highlighted, false, window, cx)
            }))
            .on_action(cx.listener(|list, _: &menu::SecondaryConfirm, window, cx| {
                list.choose(list.highlighted, true, window, cx)
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(gpui::DismissEvent)))
            .child(
                v_flex()
                    .id("configurations-rows")
                    .px(px(6.))
                    .track_scroll(&self.scroll)
                    .max_h(px(Self::ROW_HEIGHT * Self::MOST_ROWS_SHOWN))
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(nothing_yet, |list| {
                        list.child(
                            div()
                                .px_2()
                                .py_2()
                                .text_size(px(12.))
                                .text_color(cyberpunk::text_tertiary())
                                .child("This project has not been told how to run yet."),
                        )
                    })
                    .vertical_scrollbar_for(&self.scroll, window, cx),
            )
            // The rule keeps the list and the two ways out of it apart, so a
            // glance does not confuse one for the other.
            .child(
                div()
                    .w_full()
                    .h(px(1.))
                    .flex_none()
                    .bg(cyberpunk::border_dim()),
            )
            .when(restartable > 0, |list| {
                list.child(self.render_every_run_action(
                    "RESTART-ALL",
                    IconName::Rerun,
                    format!("Restart all {restartable} running"),
                    RowAction::Restart,
                    cx,
                ))
            })
            .when(running > 0, |list| {
                list.child(self.render_every_run_action(
                    "STOP-ALL",
                    IconName::Stop,
                    format!("Stop all {running} running"),
                    RowAction::Stop,
                    cx,
                ))
            })
            .child(self.render_action(
                "NEW-CONFIGURATION",
                IconName::Plus,
                "New configuration…",
                Box::new(zed_actions::run_configurations::CreateFromEntryPoint),
                window,
                cx,
            ))
            .child(self.render_action(
                "ALL-CONFIGURATIONS",
                IconName::Settings,
                "All configurations…",
                Box::new(zed_actions::run_configurations::OpenRunConfigurations),
                window,
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use terminal::TaskStatus;
    use terminal_view::terminal_panel::TerminalPanel;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            // A test app has no keymap of its own, and a list whose rows show
            // which key runs them has to be tested with those keys bound -- the
            // hints are read out of the keymap, and an empty one shows none.
            // The keys themselves are the same ones the shipped keymap carries.
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            // The terminal panel is where the runs live, and the pair reads it
            // to answer whether the thing it points at is running.
            terminal_view::init(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("down", menu::SelectNext, None),
                gpui::KeyBinding::new("up", menu::SelectPrevious, None),
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new(
                    "shift-enter",
                    menu::SecondaryConfirm,
                    Some("RunConfigurationsList"),
                ),
            ]);
        });
    }

    async fn a_toolbar(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ConfigurationsStore>,
        Entity<ConfigurationsToolbar>,
        VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".zed": {
                    "tasks.json": r#"[
                      { "label": "api server", "command": "go run ./cmd/api" },
                      { "label": "unit tests", "command": "go test ./..." }
                    ]"#,
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let workspace = window.root(&mut cx).unwrap();
        let toolbar = workspace.update_in(&mut cx, |workspace, _window, cx| {
            cx.new(|cx| ConfigurationsToolbar::new(workspace, cx))
        });
        cx.run_until_parked();
        let store = toolbar.read_with(&cx, |toolbar, _| toolbar.store.clone());
        (store, toolbar, cx)
    }

    /// The switcher opens on something to run, and says which of the two kinds it
    /// is: one the project keeps, or one run on the spot.
    #[gpui::test]
    async fn it_points_at_the_first_configuration_the_project_keeps(cx: &mut TestAppContext) {
        let (store, toolbar, mut cx) = a_toolbar(cx).await;

        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx)),
            Some((SharedString::from("api server"), true)),
            "the first one the file holds, and it is written down"
        );
        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar
                .listed(cx)
                .into_iter()
                .map(|(name, _)| name.to_string())
                .collect::<Vec<_>>()),
            vec!["api server".to_string(), "unit tests".to_string()],
        );

        // A way run on the spot joins the list, after the kept ones.
        store.update_in(&mut cx, |store, _window, cx| {
            store.remember_temporary(
                TaskTemplate {
                    label: "go run ./cmd/one-off".to_string(),
                    command: "go".to_string(),
                    ..TaskTemplate::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        let listed = toolbar.read_with(&cx, |toolbar, cx| toolbar.listed(cx));
        assert_eq!(
            listed
                .iter()
                .map(|(name, _)| name.to_string())
                .collect::<Vec<_>>(),
            vec![
                "api server".to_string(),
                "unit tests".to_string(),
                "go run ./cmd/one-off".to_string(),
            ],
            "the ones run on the spot come after the ones the project keeps"
        );

        // Pointing at it says, in the switcher itself, that it is not written down.
        let (_, pointing) = listed.last().cloned().expect("the temporary one");
        toolbar.update_in(&mut cx, |toolbar, _window, cx| {
            toolbar.point_at(pointing, cx)
        });
        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx)),
            Some((SharedString::from("go run ./cmd/one-off"), false))
        );
    }

    /// With nothing running there is nothing to see end, so a window without
    /// focus, or one nobody can see, has no reason to look every second.
    #[gpui::test]
    async fn the_pair_looks_at_the_run_only_while_it_matters(cx: &mut TestAppContext) {
        let (_, toolbar, mut cx) = a_toolbar(cx).await;
        let is_looking = |cx: &VisualTestContext| {
            toolbar.read_with(cx, |toolbar, _| toolbar.watching_the_run.is_some())
        };
        assert!(
            !is_looking(&cx),
            "never drawn, so nothing to keep up to date"
        );

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        toolbar.update_in(&mut cx, |toolbar, window, cx| {
            toolbar.follow_the_window(window, cx)
        });
        cx.run_until_parked();
        assert!(is_looking(&cx), "a run may start in the window in front");

        cx.deactivate_window();
        cx.executor().advance_clock(HOW_OFTEN_IT_LOOKS);
        cx.run_until_parked();
        assert!(!is_looking(&cx), "nothing runs and the window has no focus");

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(is_looking(&cx));

        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        cx.run_until_parked();
        assert!(!is_looking(&cx), "nobody can see the window");
        cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
        cx.run_until_parked();
        assert!(is_looking(&cx));
    }

    /// The window the plaque lives in during a test: the plaque is a strip in a
    /// title bar, so it is given a bar to sit in rather than a whole screen.
    struct BarWithThePlaque {
        toolbar: Entity<ConfigurationsToolbar>,
        gauge: Entity<AnsweringModeGauge>,
        /// With nothing focused, an action dispatched into this window reaches
        /// only the dispatch tree's own root and never the handler below, so the
        /// bar is given something to focus.
        focus_handle: FocusHandle,
    }

    impl Render for BarWithThePlaque {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.focus_handle)
                .w(px(900.))
                .h(px(600.))
                .child(
                    h_flex()
                        .h(px(40.))
                        .gap_1()
                        .child(self.toolbar.clone())
                        .child(self.gauge.clone()),
                )
        }
    }

    /// A bar with the plaque in it, over a project holding `tasks`.
    async fn a_bar_with_the_plaque(
        tasks: &str,
        cx: &mut TestAppContext,
    ) -> (
        Entity<ConfigurationsToolbar>,
        gpui::WindowHandle<BarWithThePlaque>,
        VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".zed": { "tasks.json": tasks } }),
        )
        .await;
        // Switching the answering mode writes the settings file, so the tests
        // need a file system to write it to that is not the real one.
        cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let workspace_window =
            cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut workspace_cx = VisualTestContext::from_window(workspace_window.into(), cx);
        let workspace = workspace_window.root(&mut workspace_cx).unwrap();
        let toolbar = workspace.update_in(&mut workspace_cx, |workspace, _window, cx| {
            cx.new(|cx| ConfigurationsToolbar::new(workspace, cx))
        });
        let gauge = workspace.update_in(&mut workspace_cx, |workspace, _window, cx| {
            cx.new(|cx| AnsweringModeGauge::new(workspace, cx))
        });
        let bar = cx.add_window(|_window, cx| BarWithThePlaque {
            toolbar: toolbar.clone(),
            gauge,
            focus_handle: cx.focus_handle(),
        });
        let cx = VisualTestContext::from_window(bar.into(), cx);
        cx.run_until_parked();
        (toolbar, bar, cx)
    }

    /// Everything a test about a run needs: the bar with the plaque in it, the
    /// workspace whose terminal panel the runs go into, and that panel.
    struct APlaqueOverRuns {
        toolbar: Entity<ConfigurationsToolbar>,
        workspace: Entity<Workspace>,
        panel: Entity<TerminalPanel>,
        bar: gpui::WindowHandle<BarWithThePlaque>,
    }

    async fn a_plaque_over_runs(
        tasks: &str,
        cx: &mut TestAppContext,
    ) -> (APlaqueOverRuns, VisualTestContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".zed": { "tasks.json": tasks } }),
        )
        .await;
        cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let workspace_window =
            cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut workspace_cx = VisualTestContext::from_window(workspace_window.into(), cx);
        let workspace = workspace_window.root(&mut workspace_cx).unwrap();
        let (toolbar, gauge, panel) =
            workspace.update_in(&mut workspace_cx, |workspace, window, cx| {
                let toolbar = cx.new(|cx| ConfigurationsToolbar::new(workspace, cx));
                let gauge = cx.new(|cx| AnsweringModeGauge::new(workspace, cx));
                let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                (toolbar, gauge, panel)
            });
        let bar = cx.add_window(|_window, cx| BarWithThePlaque {
            toolbar: toolbar.clone(),
            gauge,
            focus_handle: cx.focus_handle(),
        });
        let cx = VisualTestContext::from_window(bar.into(), cx);
        cx.run_until_parked();
        (
            APlaqueOverRuns {
                toolbar,
                workspace,
                panel,
                bar,
            },
            cx,
        )
    }

    /// The plaque over a project holding `tasks`, in a workspace that has the
    /// shipped keymap, so that a key pressed in it reaches the plaque the way a
    /// reader's does.
    async fn a_plaque_under_the_keymap(
        tasks: &str,
        cx: &mut TestAppContext,
    ) -> (APlaqueOverRuns, VisualTestContext, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("the shipped keymap loads");
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".zed": { "tasks.json": tasks } }),
        )
        .await;
        cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut workspace_cx = VisualTestContext::from_window(window.into(), cx);
        let (toolbar, gauge, panel) =
            workspace.update_in(&mut workspace_cx, |workspace, window, cx| {
                let toolbar = cx.new(|cx| ConfigurationsToolbar::new(workspace, cx));
                let gauge = cx.new(|cx| AnsweringModeGauge::new(workspace, cx));
                let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                let pane = workspace.active_pane().clone();
                window.focus(&gpui::Focusable::focus_handle(&pane, cx), cx);
                (toolbar, gauge, panel)
            });
        let bar = cx.add_window(|_window, cx| BarWithThePlaque {
            toolbar: toolbar.clone(),
            gauge,
            focus_handle: cx.focus_handle(),
        });
        let bar_cx = VisualTestContext::from_window(bar.into(), cx);
        workspace_cx.run_until_parked();
        (
            APlaqueOverRuns {
                toolbar,
                workspace,
                panel,
                bar,
            },
            bar_cx,
            workspace_cx,
        )
    }

    async fn wait_until_it_is_started(
        template: &TaskTemplate,
        over: &APlaqueOverRuns,
        cx: &mut VisualTestContext,
    ) -> bool {
        for _ in 0..300 {
            cx.run_until_parked();
            if the_history_holds(template, over, cx) {
                return true;
            }
            cx.background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
        false
    }

    /// The keys that stand for the plaque's buttons do what the buttons do.
    #[gpui::test]
    async fn the_keys_do_what_the_buttons_of_the_plaque_do(cx: &mut TestAppContext) {
        let (over, mut bar_cx, mut workspace_cx) = a_plaque_under_the_keymap(THREE_TASKS, cx).await;
        let shown = what_it_would_run(&over.toolbar, &bar_cx);
        let other = the_kept_configuration(&over.toolbar, 1, &bar_cx);

        workspace_cx.simulate_keystrokes("alt-f5");
        assert!(
            wait_until_it_is_started(&shown, &over, &mut bar_cx).await,
            "the key that stands for Run starts what the plaque shows"
        );

        let run = a_run_of(&shown, &over, &mut bar_cx).await;
        let another = a_run_of(&other, &over, &mut bar_cx).await;
        workspace_cx.simulate_keystrokes("alt-f6");
        assert!(
            wait_until_it_is_over(&run, &mut bar_cx).await,
            "the key that stands for Stop ends the run the plaque shows"
        );
        assert!(
            still_running(&another, &bar_cx),
            "and no other run along with it"
        );

        let again = a_run_of(&shown, &over, &mut bar_cx).await;
        workspace_cx.simulate_keystrokes("ctrl-alt-f6");
        assert!(
            wait_until_it_is_over(&again, &mut bar_cx).await,
            "the key that stands for Stop all ends the run of the plaque"
        );
        assert!(
            wait_until_it_is_over(&another, &mut bar_cx).await,
            "and every other one"
        );
    }

    /// Closing the window with runs going asks about them, by name; "Cancel"
    /// leaves them alone, and the other answer ends them with everything they
    /// started, even what a program put in a session of its own.
    #[gpui::test]
    async fn closing_the_window_asks_about_the_runs_and_ends_their_trees(cx: &mut TestAppContext) {
        let (over, mut bar_cx, mut workspace_cx) = a_plaque_under_the_keymap(THREE_TASKS, cx).await;
        let api = the_kept_configuration(&over.toolbar, 0, &bar_cx);
        let tests = the_kept_configuration(&over.toolbar, 1, &bar_cx);
        let with_a_child = a_run_of_command(
            &api,
            "sh",
            &["-c", "setsid sleep 120 & wait"],
            &over,
            &mut bar_cx,
        )
        .await;
        let plain = a_run_of(&tests, &over, &mut bar_cx).await;
        let root = with_a_child
            .read_with(&bar_cx, |terminal, _| {
                terminal
                    .pid_getter()
                    .map(|getter| getter.fallback_pid().as_u32())
            })
            .expect("the run has a process");
        let mut tree = Vec::new();
        for _ in 0..300 {
            bar_cx.run_until_parked();
            tree = crate::process_metrics::processes_under(root);
            if tree.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            tree.len() >= 2,
            "the program started something of its own: {tree:?}"
        );

        let closing = over
            .workspace
            .update_in(&mut workspace_cx, |workspace, window, cx| {
                workspace.prepare_to_close(workspace::CloseIntent::CloseWindow, window, cx)
            });
        workspace_cx.run_until_parked();
        let (said, names) = workspace_cx
            .pending_prompt()
            .expect("the window asks before it ends the runs");
        let mut names: Vec<&str> = names.lines().collect();
        names.sort();
        assert_eq!(said, "2 apps are still running");
        assert_eq!(names, ["api server", "unit tests"]);
        workspace_cx.simulate_prompt_answer("Cancel");
        assert!(!closing.await.unwrap(), "Cancel keeps the window");
        assert!(still_running(&with_a_child, &bar_cx) && still_running(&plain, &bar_cx));

        let closing = over
            .workspace
            .update_in(&mut workspace_cx, |workspace, window, cx| {
                workspace.prepare_to_close(workspace::CloseIntent::CloseWindow, window, cx)
            });
        workspace_cx.run_until_parked();
        workspace_cx.simulate_prompt_answer("Stop and close");
        assert!(closing.await.unwrap());
        assert!(wait_until_it_is_over(&with_a_child, &mut bar_cx).await);
        assert!(wait_until_it_is_over(&plain, &mut bar_cx).await);
        assert!(
            crate::process_metrics::still_running(&tree).is_empty(),
            "nothing the run started is left, the program in its own session included"
        );
    }

    /// A program that runs over ssh is ended the way a reader would end it, by
    /// the interrupt down its terminal, before the local client is killed: the
    /// client's death reaches the program over there only as a hangup. A run
    /// that is not over ssh is not sent the interrupt.
    #[gpui::test]
    async fn a_run_over_ssh_is_interrupted_before_its_client_is_killed(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        let (over, mut bar_cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let template = what_it_would_run(&over.toolbar, &bar_cx);
        let dir = std::env::temp_dir().join(format!("run-over-ssh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory for the stand-in");
        let script = "#!/bin/sh\nfor marker; do :; done\n\
                      trap 'echo interrupted > \"$marker\"; exit 0' INT\n\
                      sleep 60 &\nwait\n";
        let mut clients = Vec::new();
        for name in ["ssh", "not-ssh"] {
            let path = dir.join(name);
            std::fs::write(&path, script).expect("the stand-in is written");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("the stand-in can run");
            clients.push((path, dir.join(format!("{name}.marker"))));
        }
        let mut runs = Vec::new();
        for (client, marker) in &clients {
            let run = a_run_of_command(
                &template,
                client.to_str().expect("a path"),
                &["-t", "deploy@host", "--", marker.to_str().expect("a path")],
                &over,
                &mut bar_cx,
            )
            .await;
            runs.push(run);
        }
        // Each stand-in has put its trap in place once it has started its sleep.
        for run in &runs {
            let root = run
                .read_with(&bar_cx, |terminal, _| {
                    terminal
                        .pid_getter()
                        .map(|getter| getter.fallback_pid().as_u32())
                })
                .expect("the run has a process");
            for _ in 0..300 {
                bar_cx.run_until_parked();
                if crate::process_metrics::processes_under(root).len() >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        std::thread::sleep(Duration::from_millis(300));

        let stopping =
            bar_cx.update(|_window, cx| crate::run_instances::stop_all_for_good(runs.clone(), cx));
        assert!(stopping.await);

        let over_ssh = std::fs::read_to_string(&clients[0].1).unwrap_or_default();
        let not_over_ssh = std::fs::read_to_string(&clients[1].1).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(
            over_ssh.trim(),
            "interrupted",
            "the program over ssh was interrupted, and so ended on its own terms"
        );
        assert_eq!(
            not_over_ssh, "",
            "a program that is not over ssh was not sent the interrupt"
        );
    }

    /// A configuration that names a machine runs there when the plaque starts
    /// it, and runs here when it names none.
    #[gpui::test]
    async fn a_configuration_that_names_a_machine_runs_there_from_the_plaque(
        cx: &mut TestAppContext,
    ) {
        let (over, mut bar_cx) = a_plaque_over_runs(TASKS_ON_AND_OFF_A_MACHINE, cx).await;
        bar_cx.background_executor.allow_parking();
        for (at, over_ssh) in [(0, true), (1, false)] {
            over.toolbar.update_in(&mut bar_cx, |toolbar, window, cx| {
                let pointing = Pointing::Kept {
                    kind: Kind::Task,
                    at,
                };
                toolbar.run_of(&pointing, window, cx);
            });
            let prefix = if over_ssh { "remote" } else { "local" };
            let mut started = None;
            for _ in 0..300 {
                bar_cx.run_until_parked();
                started = over.workspace.read_with(&bar_cx, |workspace, cx| {
                    let inventory = workspace
                        .project()
                        .read(cx)
                        .task_store()
                        .read(cx)
                        .task_inventory()?;
                    let (_, task) = inventory.read(cx).last_scheduled_task(None)?;
                    task.resolved.label.starts_with(prefix).then(|| {
                        (
                            task.resolved.label.clone(),
                            task.resolved.command.clone(),
                            task.resolved.args.clone(),
                        )
                    })
                });
                if started.is_some() {
                    break;
                }
                bar_cx
                    .background_executor
                    .timer(Duration::from_millis(20))
                    .await;
            }
            let (_, command, args) = started.expect("the run started");
            assert_eq!(
                crate::over_ssh::remote_run_of(command.as_deref(), &args).is_some(),
                over_ssh,
                "a run that names a machine is sent there, one that names none is not: \
                 {command:?} {args:?}"
            );
        }
    }

    /// Restarting a configuration that names a machine starts it there again.
    #[gpui::test]
    async fn a_restart_sends_a_configuration_to_its_machine(cx: &mut TestAppContext) {
        let (over, mut bar_cx) = a_plaque_over_runs(TASKS_ON_AND_OFF_A_MACHINE, cx).await;
        let pointing = Pointing::Kept {
            kind: Kind::Task,
            at: 0,
        };
        let template = over
            .toolbar
            .read_with(&bar_cx, |toolbar, cx| toolbar.task_at(&pointing, cx))
            .expect("the configuration is there");
        let run = a_run_of(&template, &over, &mut bar_cx).await;

        over.toolbar.update_in(&mut bar_cx, |toolbar, window, cx| {
            toolbar.restart_of(&pointing, window, cx);
        });

        assert!(wait_until_it_is_over(&run, &mut bar_cx).await);
        // A run sent to a machine is labelled with it, so what the restart left
        // in the history is found by the start of its label.
        let mut scheduled = None;
        for _ in 0..300 {
            bar_cx.run_until_parked();
            scheduled = over.workspace.read_with(&bar_cx, |workspace, cx| {
                let inventory = workspace
                    .project()
                    .read(cx)
                    .task_store()
                    .read(cx)
                    .task_inventory()?;
                let (_, task) = inventory.read(cx).last_scheduled_task(None)?;
                task.resolved
                    .label
                    .starts_with("remote api")
                    .then(|| (task.resolved.command.clone(), task.resolved.args.clone()))
            });
            if scheduled.is_some() {
                break;
            }
            bar_cx
                .background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
        let (command, args) = scheduled.expect("the restart was scheduled");
        assert!(
            crate::over_ssh::remote_run_of(command.as_deref(), &args).is_some(),
            "the restart went to the machine: {command:?} {args:?}"
        );
    }

    /// An `ssh` that is killed cannot remove the socket of its connection, so
    /// ending the run does.
    #[gpui::test]
    async fn ending_a_run_over_ssh_takes_its_connection_socket_away(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        let (over, mut bar_cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        bar_cx.background_executor.allow_parking();
        let template = what_it_would_run(&over.toolbar, &bar_cx);
        let dir = std::env::temp_dir().join(format!("socket-over-ssh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory for the stand-in");
        let client = dir.join("ssh");
        std::fs::write(&client, "#!/bin/sh\nsleep 60 &\nwait\n").expect("the stand-in is written");
        std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755))
            .expect("the stand-in can run");
        let tag = crate::over_ssh::RunTag {
            token: "socketclean1".into(),
            control_path: dir.join("zed-ssh-socketclean1"),
        };
        std::fs::write(&tag.control_path, "").expect("the connection is there");
        let machine = crate::over_ssh::Machine::parse("deploy@host").expect("a machine");
        let (_, args) =
            crate::over_ssh::run_tagged_over_ssh(&machine, &tag, "sleep", &[], None, &[]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let run = a_run_of_command(
            &template,
            client.to_str().expect("a path"),
            &args,
            &over,
            &mut bar_cx,
        )
        .await;
        for _ in 0..100 {
            bar_cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }

        let stopping =
            bar_cx.update(|_window, cx| crate::run_instances::stop_all_for_good(vec![run], cx));
        assert!(stopping.await);

        let left = tag.control_path.exists();
        std::fs::remove_dir_all(&dir).ok();
        assert!(!left, "the socket of the ended run is gone");
    }

    /// The keys that used to rerun whatever ran last restart what the plaque
    /// shows; with nothing on the plaque they still rerun the last task.
    #[gpui::test]
    async fn the_rerun_keys_follow_the_plaque(cx: &mut TestAppContext) {
        let (over, mut bar_cx, mut workspace_cx) = a_plaque_under_the_keymap(THREE_TASKS, cx).await;
        let shown = what_it_would_run(&over.toolbar, &bar_cx);
        let run = a_run_of(&shown, &over, &mut bar_cx).await;

        workspace_cx.simulate_keystrokes("ctrl-alt-r");

        assert!(
            wait_until_it_is_over(&run, &mut bar_cx).await,
            "the rerun key restarts the run the plaque shows: the old one ends"
        );
        assert!(
            wait_until_it_is_started(&shown, &over, &mut bar_cx).await,
            "and the same configuration is started again"
        );

        let (over, _bar_cx, mut workspace_cx) = a_plaque_under_the_keymap("[]", cx).await;
        let asked_for_the_last_task = std::rc::Rc::new(std::cell::Cell::new(0));
        over.workspace.update(&mut workspace_cx, |workspace, _| {
            let counted = asked_for_the_last_task.clone();
            workspace.register_action(move |_, _: &zed_actions::Rerun, _, _| {
                counted.set(counted.get() + 1);
            });
        });
        workspace_cx.simulate_keystrokes("alt-t");
        workspace_cx.run_until_parked();
        assert_eq!(
            asked_for_the_last_task.get(),
            1,
            "with nothing for the plaque to point at, the key reruns the last task"
        );
    }

    /// Starts a run of `template` in the terminal panel, the way the workspace
    /// does: the resolved task carries the id the pair matches on, while the
    /// command is one a test can leave running and then kill.
    async fn a_run_of(
        template: &TaskTemplate,
        over: &APlaqueOverRuns,
        cx: &mut VisualTestContext,
    ) -> Entity<Terminal> {
        a_run_of_command(template, "sleep", &["60"], over, cx).await
    }

    async fn a_run_of_command(
        template: &TaskTemplate,
        program: &str,
        args: &[&str],
        over: &APlaqueOverRuns,
        cx: &mut VisualTestContext,
    ) -> Entity<Terminal> {
        // The run is a real process on a real PTY, and its exit arrives on that
        // PTY's own thread rather than on the executor.
        cx.background_executor.allow_parking();
        let resolved = template
            .resolve_task("run configurations", &task::TaskContext::default())
            .expect("the template resolves against an empty context");
        let mut spawned = resolved.resolved;
        spawned.command = Some(program.to_string());
        spawned.args = args.iter().map(|arg| arg.to_string()).collect();
        // The project is on a fake file system, so the run is given a directory
        // that really exists to start in.
        spawned.cwd = Some(std::env::temp_dir());
        let project = over
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        let terminal = project
            .update(cx, |project, cx| project.create_terminal_task(spawned, cx))
            .await
            .expect("the run starts");
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                terminal_view::TerminalView::new(
                    terminal.clone(),
                    over.workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
        });
        let pane = over
            .panel
            .read_with(cx, |panel, _| {
                panel.panes().first().map(|pane| (*pane).clone())
            })
            .expect("the terminal panel has a pane");
        pane.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(view), false, false, None, window, cx);
        });
        cx.run_until_parked();
        terminal
    }

    /// The template the plaque points at, which is what a run has to be tied to.
    fn what_it_would_run(
        toolbar: &Entity<ConfigurationsToolbar>,
        cx: &VisualTestContext,
    ) -> TaskTemplate {
        toolbar
            .read_with(cx, |toolbar, cx| {
                toolbar.task_at(toolbar.pointing.as_ref()?, cx)
            })
            .expect("the plaque points at a task")
    }

    fn still_running(terminal: &Entity<Terminal>, cx: &VisualTestContext) -> bool {
        terminal.read_with(cx, |terminal, _| {
            terminal
                .task()
                .is_some_and(|task| task.status == TaskStatus::Running)
        })
    }

    /// Waits, in real time, for `terminal`'s task to stop being the running one.
    /// The process is a real one and its exit arrives on the PTY's own thread,
    /// so there is nothing on the executor to pump instead.
    async fn wait_until_it_is_over(
        terminal: &Entity<Terminal>,
        cx: &mut VisualTestContext,
    ) -> bool {
        for _ in 0..300 {
            cx.run_until_parked();
            if !still_running(terminal, cx) {
                return true;
            }
            cx.background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
        false
    }

    fn draw_the_bar(window: gpui::WindowHandle<BarWithThePlaque>, cx: &mut VisualTestContext) {
        let _ = window;
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
    }

    const TASKS_ON_AND_OFF_A_MACHINE: &str = r#"[
      { "label": "remote api", "command": "sleep", "args": ["60"], "on": "nobody@127.0.0.1:1" },
      { "label": "local api", "command": "sleep", "args": ["61"] }
    ]"#;

    const THREE_TASKS: &str = r#"[
      { "label": "api server", "command": "go run ./cmd/api" },
      { "label": "unit tests", "command": "go test ./..." },
      { "label": "integration tests", "command": "go test -tags=integration ./..." }
    ]"#;

    /// What a fresh install answers with. Read out of the settings that ship
    /// rather than the suite's own, which deliberately start servers.
    #[test]
    fn a_fresh_install_answers_at_the_cheapest_of_the_three() {
        use settings::RootUserSettings as _;

        let shipped = settings::UserSettingsContent::parse_json_with_comments(
            settings::default_settings().as_ref(),
        )
        .expect("the settings that ship parse")
        .content;
        let defaults = &shipped.project.all_languages.defaults;

        let shipped_cost = AnsweringCost {
            start: shipped
                .global_lsp_settings
                .as_ref()
                .and_then(|lsp| lsp.start)
                .expect("the shipped settings say when a server may start"),
            prime_caches: shipped
                .project
                .lsp
                .0
                .get(RUST_ANALYZER)
                .and_then(|server| server.initialization_options.as_ref())
                .and_then(|options| options.pointer("/cachePriming/enable"))
                .and_then(|primed| primed.as_bool())
                .expect("the shipped settings say whether caches are primed"),
            inlay_hints: defaults
                .inlay_hints
                .as_ref()
                .and_then(|hints| hints.enabled)
                .expect("the shipped settings say whether hints are shown"),
            semantic_tokens: defaults
                .semantic_tokens
                .expect("the shipped settings say whether semantic tokens are asked for"),
        };

        assert_eq!(shipped_cost.start, LanguageServerStart::ByHand);
        assert_eq!(
            AnsweringMode::matching(shipped_cost),
            Some(AnsweringMode::Eco),
            "a fresh install is in the mode that starts nothing"
        );
    }

    /// Pressing a segment -- really pressing it, at the place it is painted --
    /// writes the four settings that mode stands for, and moves the lit segment
    /// to it.
    #[gpui::test]
    async fn pressing_a_segment_switches_the_answering_mode(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        draw_the_bar(bar, &mut cx);

        for mode in AnsweringMode::ALL {
            let segment = cx.debug_bounds(mode.segment_selector()).unwrap_or_else(|| {
                panic!("{} is painted beside the run pair", mode.segment_selector())
            });
            cx.simulate_click(segment.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            draw_the_bar(bar, &mut cx);

            assert_eq!(
                cx.update(|_window, cx| AnsweringCost::in_effect(cx)),
                mode.costs(),
                "pressing {} writes the settings that mode stands for",
                mode.segment_selector()
            );
            assert!(
                cx.debug_bounds(mode.state_selector(true)).is_some(),
                "{} is the lit segment once it has been pressed",
                mode.segment_selector()
            );
            for other in AnsweringMode::ALL
                .into_iter()
                .filter(|other| *other != mode)
            {
                assert!(
                    cx.debug_bounds(other.state_selector(false)).is_some(),
                    "{} is not lit while {} is",
                    other.segment_selector(),
                    mode.segment_selector()
                );
            }
        }
    }

    /// The gauge is one width in all three modes, so pressing a segment moves
    /// nothing beside it in the bar. Only the lit segment carries a label, so
    /// without a slot of a fixed width the gauge is as wide as whichever word is
    /// lit.
    #[gpui::test]
    async fn the_gauge_is_the_same_width_in_all_three_modes(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        draw_the_bar(bar, &mut cx);

        let mut widths = Vec::new();
        for mode in AnsweringMode::ALL {
            let segment = cx
                .debug_bounds(mode.segment_selector())
                .unwrap_or_else(|| panic!("{} is painted in the gauge", mode.segment_selector()));
            cx.simulate_click(segment.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            draw_the_bar(bar, &mut cx);

            let gauge = cx
                .debug_bounds("answering-mode-gauge")
                .expect("the gauge is painted");
            widths.push((mode, gauge.size.width));
        }

        let [(first_mode, first), ..] = widths.as_slice() else {
            panic!("one width per mode");
        };
        for (mode, width) in &widths {
            assert_eq!(
                width, first,
                "the gauge is {width:?} wide with {mode:?} lit and {first:?} wide with                  {first_mode:?} lit; pressing a segment must not resize it. All three: {widths:?}"
            );
        }
    }

    /// The gauge is filled as far as the segment in effect and no further, and
    /// every filled segment carries the colour of that stop rather than its own.
    /// Read off painted selectors, because a fill is a background and a
    /// background paints the same bounds as none at all.
    #[gpui::test]
    async fn the_fill_reaches_as_far_as_the_lit_segment(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        draw_the_bar(bar, &mut cx);

        for active in AnsweringMode::ALL {
            let segment = cx
                .debug_bounds(active.segment_selector())
                .unwrap_or_else(|| panic!("{} is painted in the gauge", active.segment_selector()));
            cx.simulate_click(segment.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            draw_the_bar(bar, &mut cx);

            for mode in AnsweringMode::ALL {
                let reached = mode.stop() <= active.stop();
                assert_eq!(
                    cx.debug_bounds(mode.fill_selector(active)).is_some(),
                    reached,
                    "with {} in effect, {} should{} be filled in that stop's colour",
                    active.segment_selector(),
                    mode.segment_selector(),
                    if reached { "" } else { " not" }
                );
                for other in AnsweringMode::ALL
                    .into_iter()
                    .filter(|other| *other != active)
                {
                    assert!(
                        cx.debug_bounds(mode.fill_selector(other)).is_none(),
                        "with {} in effect, {} must not be filled in {}'s colour",
                        active.segment_selector(),
                        mode.segment_selector(),
                        other.segment_selector()
                    );
                }
            }
        }
    }

    /// Settings that are a mixture of their own fill nothing: a gauge filled to
    /// some stop would be claiming a mode that is not in effect.
    #[gpui::test]
    async fn settings_matching_no_mode_fill_nothing(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.project.all_languages.defaults.semantic_tokens =
                        Some(SemanticTokens::Combined);
                });
            });
        });
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        assert_eq!(
            cx.update(|_window, cx| AnsweringMode::in_effect(cx)),
            None,
            "the suite's settings with semantic tokens added are none of the three"
        );
        for mode in AnsweringMode::ALL {
            for stop in AnsweringMode::ALL {
                assert!(
                    cx.debug_bounds(mode.fill_selector(stop)).is_none(),
                    "{} is filled while the settings match no mode",
                    mode.segment_selector()
                );
            }
        }
    }

    /// The selector a test reads the fill off names the stop the render actually
    /// paints, so the two cannot drift apart.
    #[test]
    fn each_mode_names_its_own_stop_of_the_scale() {
        for mode in AnsweringMode::ALL {
            let stop = match mode.load() {
                cyberpunk::Load::Calm => "calm",
                cyberpunk::Load::Warm => "warm",
                cyberpunk::Load::Hot => "hot",
            };
            let selector = mode.fill_selector(mode);
            assert!(
                selector.starts_with(mode.segment_selector()),
                "{selector} should name the segment it fills"
            );
            assert!(
                selector.ends_with(&format!("-fill-{stop}")),
                "{selector} should name the stop {mode:?} paints in"
            );
        }
    }

    /// The lit segment is read out of the settings, so editing them by hand
    /// moves it -- and settings that are a mixture of their own light none.
    #[gpui::test]
    async fn the_lit_segment_follows_the_settings(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        draw_the_bar(bar, &mut cx);

        // The suite starts servers automatically and asks for nothing else,
        // which is the middle mode.
        assert!(
            cx.debug_bounds(AnsweringMode::Balanced.state_selector(true))
                .is_some(),
            "the suite's own settings are the middle mode"
        );

        let everything = AnsweringMode::Performance.costs();
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.global_lsp_settings.get_or_insert_default().start =
                        Some(everything.start);
                    content.project.lsp.0.insert(
                        RUST_ANALYZER.into(),
                        LspSettings {
                            binary: None,
                            settings: None,
                            initialization_options: Some(
                                serde_json::json!({ "cachePriming": { "enable": true } }),
                            ),
                            enable_lsp_tasks: true,
                            fetch: None,
                        },
                    );
                    let defaults = &mut content.project.all_languages.defaults;
                    defaults.inlay_hints.get_or_insert_default().enabled = Some(true);
                    defaults.semantic_tokens = Some(everything.semantic_tokens);
                });
            });
        });
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        assert!(
            cx.debug_bounds(AnsweringMode::Performance.state_selector(true))
                .is_some(),
            "settings written by hand move the lit segment"
        );

        // One value away from any of the three, and none of them is the truth.
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.project.all_languages.defaults.semantic_tokens =
                        Some(SemanticTokens::Off);
                });
            });
        });
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        assert_eq!(
            cx.update(|_window, cx| AnsweringMode::in_effect(cx)),
            None,
            "settings that are none of the three are a state of their own"
        );
        for mode in AnsweringMode::ALL {
            assert!(
                cx.debug_bounds(mode.state_selector(false)).is_some(),
                "{} is not lit while the settings match no mode",
                mode.segment_selector()
            );
        }
    }

    /// Writes the settings a mode stands for, the same four the gauge itself
    /// writes when a segment is pressed.
    fn put_the_settings_in(mode: AnsweringMode, cx: &mut VisualTestContext) {
        let costs = mode.costs();
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.global_lsp_settings.get_or_insert_default().start = Some(costs.start);
                    content.project.lsp.0.insert(
                        RUST_ANALYZER.into(),
                        LspSettings {
                            binary: None,
                            settings: None,
                            initialization_options: Some(serde_json::json!({
                                "cachePriming": { "enable": costs.prime_caches }
                            })),
                            enable_lsp_tasks: true,
                            fetch: None,
                        },
                    );
                    let defaults = &mut content.project.all_languages.defaults;
                    defaults.inlay_hints.get_or_insert_default().enabled = Some(costs.inlay_hints);
                    defaults.semantic_tokens = Some(costs.semantic_tokens);
                });
            });
        });
        cx.run_until_parked();
    }

    /// Every label fits the slot it is painted in.
    ///
    /// The slot is one fixed width for all three and clips without an ellipsis,
    /// so a name too long for it loses both its ends and nothing else about the
    /// bar looks wrong: the gauge is still the same width in every mode, still
    /// lit on the right segment, and every other test in this file still
    /// passes. This is the only one that would notice.
    #[gpui::test]
    async fn every_label_fits_the_slot_it_is_painted_in(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;

        // The slot is declared in rems, so what it comes to in pixels is the
        // window's own rem size -- reading the constant as pixels would measure
        // the label against a slot the window never painted.
        let slot =
            cx.update(|window, _cx| rems_from_px(LABEL_SLOT_WIDTH).to_pixels(window.rem_size()));

        for mode in AnsweringMode::ALL {
            put_the_settings_in(mode, &mut cx);
            draw_the_bar(bar, &mut cx);

            let label = cx
                .debug_bounds(mode.label_selector())
                .unwrap_or_else(|| panic!("{} is lit and paints its label", mode.label()));
            assert!(
                label.size.width < slot,
                "{:?} is wider than the slot holding it, so it is painted with its \
                 ends cut off: {:?} against a slot of {slot:?}",
                mode.label(),
                label.size.width,
            );
        }
    }

    /// The list is the panel the mockup draws: as wide as a name needs, a
    /// heading over the rows, and the two presses shown on the row they would
    /// act on. Measured on what is painted, since a list that is laid out
    /// off-screen or at no width is a list nobody can use.
    #[gpui::test]
    async fn the_list_opens_as_the_mockup_has_it(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;

        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted in the bar");
        assert!(
            plaque.size.width >= px(200.),
            "the plaque has room for a name: {:?}",
            plaque.size
        );

        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        let list = cx
            .debug_bounds("run-configurations-list")
            .expect("clicking the plaque opens the list");
        assert!(
            (list.size.width - px(ConfigurationsList::WIDTH)).abs() < px(2.),
            "the list is as wide as the mockup has it: {:?}",
            list.size
        );
        assert!(
            list.size.width > plaque.size.width,
            "and wider than the plaque, so a truncated name is readable in it: \
             {:?} against {:?}",
            list.size.width,
            plaque.size.width
        );

        let first = cx
            .debug_bounds("CONFIGURATION-0")
            .expect("the project's first configuration is listed");
        assert!(
            (first.size.height - px(ConfigurationsList::ROW_HEIGHT)).abs() < px(2.),
            "a row is the height the mockup gives it: {:?}",
            first.size
        );
        assert!(
            first.origin.y >= list.origin.y && first.bottom() <= list.bottom(),
            "the rows are inside the panel: {first:?} against {list:?}"
        );

        // The two presses, on the row that would run.
        let run_hint = cx
            .debug_bounds("HINT-RUN")
            .expect("the chosen row says which key runs it");
        let debug_hint = cx
            .debug_bounds("HINT-DEBUG")
            .expect("and which key debugs it");
        assert!(
            (run_hint.center().y - first.center().y).abs() < px(4.),
            "the hints belong on the chosen row: {run_hint:?} against {first:?}"
        );
        assert!(
            debug_hint.origin.x > run_hint.origin.x,
            "run first, then debug, as the mockup has them"
        );
        assert!(
            debug_hint.right() <= first.right() + px(1.),
            "and both inside the row: {debug_hint:?} against {first:?}"
        );
        // A row that is not chosen carries no hints -- one row, one pair.
        assert!(
            cx.debug_bounds("CONFIGURATION-1").is_some(),
            "the second configuration is listed too"
        );

        // The two ways out of the list, under the rule that separates them.
        let new_one = cx
            .debug_bounds("NEW-CONFIGURATION")
            .expect("the list offers writing a new configuration");
        let all = cx
            .debug_bounds("ALL-CONFIGURATIONS")
            .expect("and opening the window with all of them");
        assert!(
            new_one.origin.y > first.bottom(),
            "the actions come after the rows: {new_one:?} against {first:?}"
        );
        assert!(
            all.origin.y >= new_one.bottom() - px(1.),
            "and in the order the mockup has them: {all:?} against {new_one:?}"
        );
    }

    /// Arrow keys move down the list and Enter runs what they land on -- through
    /// the real keymap, since the hints the rows show are only honest if the keys
    /// they name actually do it.
    #[gpui::test]
    async fn the_arrow_keys_and_enter_choose_a_row(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        let first = toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let second = toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx));
        assert_ne!(
            first, second,
            "Enter on the row below had to point the plaque at it"
        );
        draw_the_bar(bar, &mut cx);
        assert!(
            cx.debug_bounds("run-configurations-list").is_none(),
            "and choosing closes the list"
        );
    }

    /// A project with more configurations than the panel is tall scrolls them
    /// rather than growing past the screen, and the two actions stay put below
    /// the rule where they can always be reached.
    #[gpui::test]
    async fn a_long_list_scrolls_rather_than_growing(cx: &mut TestAppContext) {
        let many: Vec<String> = (0..30)
            .map(|at| format!(r#"{{ "label": "task {at}", "command": "true" }}"#))
            .collect();
        let tasks = format!("[{}]", many.join(","));
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(&tasks, cx).await;
        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        let list = cx
            .debug_bounds("run-configurations-list")
            .expect("the list opened");
        let most_rows = px(ConfigurationsList::ROW_HEIGHT * ConfigurationsList::MOST_ROWS_SHOWN);
        assert!(
            list.size.height < most_rows + px(120.),
            "thirty configurations must not make a panel taller than the screen: {:?}",
            list.size
        );
        let all = cx
            .debug_bounds("ALL-CONFIGURATIONS")
            .expect("the way to the window with all of them is still reachable");
        assert!(
            all.bottom() <= list.bottom() + px(1.),
            "and still inside the panel: {all:?} against {list:?}"
        );
    }

    /// Walking down a long list has to keep the row under the cursor in view.
    /// The headings sit among the rows in the same scroll container, so the row's
    /// own number is not its number among that container's children -- getting
    /// that wrong scrolls to a heading, and further off with every heading
    /// passed.
    #[gpui::test]
    async fn walking_down_a_long_list_keeps_the_row_in_view(cx: &mut TestAppContext) {
        let many: Vec<String> = (0..30)
            .map(|at| format!(r#"{{ "label": "task {at}", "command": "true" }}"#))
            .collect();
        let tasks = format!("[{}]", many.join(","));
        let (_toolbar, bar, mut cx) = a_bar_with_the_plaque(&tasks, cx).await;
        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        let list = cx
            .debug_bounds("run-configurations-list")
            .expect("the list opened");
        for step in 1..20 {
            cx.simulate_keystrokes("down");
            cx.run_until_parked();
            draw_the_bar(bar, &mut cx);
            let row = cx
                .debug_bounds(match step {
                    1 => "CONFIGURATION-1",
                    2 => "CONFIGURATION-2",
                    3 => "CONFIGURATION-3",
                    4 => "CONFIGURATION-4",
                    5 => "CONFIGURATION-5",
                    6 => "CONFIGURATION-6",
                    7 => "CONFIGURATION-7",
                    8 => "CONFIGURATION-8",
                    9 => "CONFIGURATION-9",
                    10 => "CONFIGURATION-10",
                    11 => "CONFIGURATION-11",
                    12 => "CONFIGURATION-12",
                    13 => "CONFIGURATION-13",
                    14 => "CONFIGURATION-14",
                    15 => "CONFIGURATION-15",
                    16 => "CONFIGURATION-16",
                    17 => "CONFIGURATION-17",
                    18 => "CONFIGURATION-18",
                    _ => "CONFIGURATION-19",
                })
                .unwrap_or_else(|| panic!("row {step} is painted once walked onto"));
            assert!(
                row.origin.y >= list.origin.y - px(1.) && row.bottom() <= list.bottom() + px(1.),
                "row {step} was walked onto but is outside the panel: {row:?} against {list:?}"
            );
        }
    }

    /// Keeping a temporary keeps the one the reader clicked. The list was made
    /// before they clicked, and what is remembered shifts in the meantime, so a
    /// row that remembers only where it sat would keep the wrong one.
    #[gpui::test]
    async fn keeping_a_temporary_keeps_the_one_that_was_clicked(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) = a_bar_with_the_plaque(THREE_TASKS, cx).await;
        let store = toolbar.read_with(&cx, |toolbar, _| toolbar.store.clone());
        store.update(&mut cx, |store, cx| {
            store.remember_temporary(
                TaskTemplate {
                    label: "ran on the spot".to_string(),
                    command: "true".to_string(),
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();

        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        // The temporary is the last row, after the three the project keeps.
        let keep = cx
            .debug_bounds("KEEP-3")
            .expect("a temporary row offers keeping it");

        // Something else is run in the meantime, so what was the first
        // temporary is now the second.
        store.update(&mut cx, |store, cx| {
            store.remember_temporary(
                TaskTemplate {
                    label: "ran later".to_string(),
                    command: "true".to_string(),
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();

        cx.simulate_click(keep.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let kept: Vec<String> = store.read_with(&cx, |store, _| {
            store
                .of_kind(Kind::Task)
                .configurations
                .iter()
                .map(|configuration| configuration.shown_label())
                .collect()
        });
        assert!(
            kept.iter().any(|label| label == "ran on the spot"),
            "the one that was clicked had to be the one kept, not whatever took \
             its place: {kept:?}"
        );
    }

    /// A project that has not been told how to run it yet still gets the plaque:
    /// it is the way in to writing the first configuration. What it must not
    /// offer is a run button with nothing behind it.
    #[gpui::test]
    async fn with_nothing_to_run_it_offers_the_way_in(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ "src": { "main.rs": "" } }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let workspace = window.root(&mut cx).unwrap();
        let toolbar = workspace.update_in(&mut cx, |workspace, _window, cx| {
            cx.new(|cx| ConfigurationsToolbar::new(workspace, cx))
        });
        cx.run_until_parked();

        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx)),
            None
        );

        cx.draw(
            gpui::Point::default(),
            gpui::size(px(900.), px(40.)),
            |_window, _cx| gpui::div().w_full().h_full().child(toolbar.clone()),
        );
        assert!(
            cx.debug_bounds("run-configurations-toolbar").is_some(),
            "the plaque has to be there for a project with nothing to run yet"
        );
        assert!(
            cx.debug_bounds("ICON-PlayFilled").is_none(),
            "a run button with nothing behind it must not be offered"
        );
    }

    /// The mockup's rule for a task nobody wrote a locator for: the debug
    /// button stays on the plaque, but disabled, rather than being pressable
    /// and quietly opening the configurations window instead of debugging
    /// anything. `IconButton` paints the same bounds whether it is disabled or
    /// not, so the two states are told apart by the `debug_selector` given to
    /// the `div` wrapping it, not by a difference in the bounds themselves.
    #[gpui::test]
    async fn an_opaque_command_paints_the_debug_button_disabled(cx: &mut TestAppContext) {
        let (_toolbar, _bar, mut cx) =
            a_bar_with_the_plaque(r#"[{ "label": "build", "command": "make build" }]"#, cx).await;

        assert!(
            cx.debug_bounds("run-configurations-debug-disabled")
                .is_some(),
            "no locator can read a Makefile target, so the button has to disable itself"
        );
        assert!(
            cx.debug_bounds("run-configurations-debug-enabled")
                .is_none(),
            "and not also paint as enabled"
        );
    }

    /// The other side of the same rule: a command a locator was written for
    /// keeps the button enabled, since a session genuinely can be derived
    /// from it.
    #[gpui::test]
    async fn a_derivable_command_keeps_the_debug_button_enabled(cx: &mut TestAppContext) {
        let (_toolbar, _bar, mut cx) =
            a_bar_with_the_plaque(r#"[{ "label": "tests", "command": "cargo test" }]"#, cx).await;

        assert!(
            cx.debug_bounds("run-configurations-debug-enabled")
                .is_some(),
            "cargo has a locator, so the button has to stay enabled"
        );
        assert!(
            cx.debug_bounds("run-configurations-debug-disabled")
                .is_none(),
            "and not also paint as disabled"
        );
    }

    /// The list's own version of the same rule: Shift-Enter is a promise the
    /// row makes, and a row for an opaque command cannot keep it, so the hint
    /// for it is left off -- while Enter, which the row can always honor,
    /// still shows.
    #[gpui::test]
    async fn an_opaque_command_shows_no_debug_hint_in_the_list(cx: &mut TestAppContext) {
        let (_toolbar, bar, mut cx) =
            a_bar_with_the_plaque(r#"[{ "label": "build", "command": "make build" }]"#, cx).await;
        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, &mut cx);

        assert!(
            cx.debug_bounds("HINT-RUN").is_some(),
            "Enter can still run an opaque command"
        );
        assert!(
            cx.debug_bounds("HINT-DEBUG").is_none(),
            "but Shift-Enter cannot derive a session for it, so the hint has to be withheld"
        );
    }

    /// A bar with the plaque in it, over a project holding both `tasks` and a
    /// `debug` file -- a pairing between the two can only be seen once both
    /// are read.
    async fn a_bar_with_the_plaque_and_debug_file(
        tasks: &str,
        debug: &str,
        cx: &mut TestAppContext,
    ) -> (
        Entity<ConfigurationsToolbar>,
        gpui::WindowHandle<BarWithThePlaque>,
        VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".zed": { "tasks.json": tasks, "debug.json": debug } }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let workspace_window =
            cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut workspace_cx = VisualTestContext::from_window(workspace_window.into(), cx);
        let workspace = workspace_window.root(&mut workspace_cx).unwrap();
        let toolbar = workspace.update_in(&mut workspace_cx, |workspace, _window, cx| {
            cx.new(|cx| ConfigurationsToolbar::new(workspace, cx))
        });
        let gauge = workspace.update_in(&mut workspace_cx, |workspace, _window, cx| {
            cx.new(|cx| AnsweringModeGauge::new(workspace, cx))
        });
        let bar = cx.add_window(|_window, cx| BarWithThePlaque {
            toolbar: toolbar.clone(),
            gauge,
            focus_handle: cx.focus_handle(),
        });
        let cx = VisualTestContext::from_window(bar.into(), cx);
        cx.run_until_parked();
        (toolbar, bar, cx)
    }

    /// Records every debug scenario it is asked to start, standing in for the
    /// real debugger subsystem: this crate only has to prove that pressing the
    /// button reaches `Workspace::start_debug_session` with the right
    /// configuration, not that a debug adapter actually launches.
    struct RecordedDebugSession(std::rc::Rc<std::cell::RefCell<Vec<task::DebugScenario>>>);

    impl workspace::DebuggerProvider for RecordedDebugSession {
        fn start_session(
            &self,
            definition: task::DebugScenario,
            _task_context: task::SharedTaskContext,
            _active_buffer: Option<Entity<language::Buffer>>,
            _worktree_id: Option<project::WorktreeId>,
            _window: &mut Window,
            _cx: &mut App,
        ) {
            self.0.borrow_mut().push(definition);
        }

        fn spawn_task_or_modal(
            &self,
            _workspace: &mut Workspace,
            _action: &zed_actions::Spawn,
            _window: &mut Window,
            _cx: &mut Context<Workspace>,
        ) {
        }

        fn task_scheduled(&self, _cx: &mut App) {}
        fn debug_scenario_scheduled(&self, _cx: &mut App) {}
        fn debug_scenario_scheduled_last(&self, _cx: &App) -> bool {
            false
        }
        fn active_thread_state(
            &self,
            _cx: &App,
        ) -> Option<project::debugger::session::ThreadStatus> {
            None
        }
    }

    /// The reported dead button: a wrapper script no locator can read anything
    /// from, paired in the project's own files with a debug configuration
    /// named for the same thing. Before the pairing existed, this command left
    /// the button disabled and a press could not have reached the debugger at
    /// all; the fix is proven by the button coming back to life and a real
    /// press on it starting the paired configuration.
    #[gpui::test]
    async fn two_debug_configurations_named_for_the_same_thing_pair_with_neither(
        cx: &mut TestAppContext,
    ) {
        const TASK: &str = r#"[{
            "label": "Run tests",
            "command": "$HOME/.envs/.zed/with-env",
            "args": ["go", "test", "./..."]
        }]"#;
        const ONE: &str = r#"[{
            "label": "Debug tests",
            "adapter": "Delve",
            "request": "launch",
            "mode": "test",
            "program": "./pkg"
        }]"#;
        const TWO: &str = r#"[
            {
                "label": "Debug tests",
                "adapter": "Delve",
                "request": "launch",
                "mode": "test",
                "program": "./pkg"
            },
            {
                "label": "Debug tests",
                "adapter": "Delve",
                "request": "launch",
                "mode": "test",
                "program": "./cmd"
            }
        ]"#;
        let points_at_the_task = Pointing::Kept {
            kind: Kind::Task,
            at: 0,
        };

        // The control: one configuration named for the same thing is exactly what
        // the pairing is for, and without this the test would pass even if the
        // pairing never found anything at all.
        let (toolbar, _bar, cx_one) = a_bar_with_the_plaque_and_debug_file(TASK, ONE, cx).await;
        assert!(
            toolbar
                .read_with(&cx_one, |toolbar, cx| toolbar
                    .matching_debug_scenario(&points_at_the_task, cx))
                .is_some(),
            "one configuration named for the same thing is what a task pairs with"
        );

        let (toolbar, _bar, cx_two) = a_bar_with_the_plaque_and_debug_file(TASK, TWO, cx).await;
        assert!(
            toolbar
                .read_with(&cx_two, |toolbar, cx| toolbar
                    .matching_debug_scenario(&points_at_the_task, cx))
                .is_none(),
            "with two configurations named for the same thing there is nothing to \
             choose between them, so pressing Debug must not start a coin toss"
        );
    }

    #[gpui::test]
    async fn a_matching_debug_configuration_makes_the_button_work(cx: &mut TestAppContext) {
        let (toolbar, _bar, mut cx) = a_bar_with_the_plaque_and_debug_file(
            r#"[{
                "label": "Run API",
                "command": "$HOME/.envs/.zed/with-env",
                "args": ["go", "run", "./cmd/api"]
            }]"#,
            r#"[{
                "label": "Debug API",
                "adapter": "Delve",
                "request": "launch",
                "mode": "debug",
                "program": "./cmd/api"
            }]"#,
            cx,
        )
        .await;

        assert!(
            !crate::debugging::can_be_derived_from("$HOME/.envs/.zed/with-env"),
            "no locator reads anything from the wrapper script -- the pairing is \
             the only thing that can enable the button"
        );
        assert!(
            cx.debug_bounds("run-configurations-debug-enabled")
                .is_some(),
            "a debug configuration named for the same thing has to enable the \
             button that an opaque command alone would leave disabled"
        );

        let recorded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let workspace = toolbar
            .read_with(&cx, |toolbar, _| toolbar.workspace.clone())
            .upgrade()
            .expect("the workspace is still open");
        workspace.update_in(&mut cx, |workspace, _window, _cx| {
            workspace.set_debugger_provider(RecordedDebugSession(recorded.clone()));
        });

        let debug_button = cx
            .debug_bounds("run-configurations-debug-enabled")
            .expect("the debug button is painted");
        let windows_before = cx.update(|_, cx| cx.windows().len());
        cx.simulate_click(debug_button.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        let started: Vec<String> = recorded
            .borrow()
            .iter()
            .map(|scenario| scenario.label.to_string())
            .collect();
        assert_eq!(
            started,
            vec!["Debug API".to_string()],
            "pressing the button had to start the debug configuration the \
             project keeps under the matching name, not merely allow the press"
        );
        assert_eq!(
            cx.update(|_, cx| cx.windows().len()),
            windows_before,
            "the fallback that opens the configurations window must not fire \
             once a matching debug configuration was found"
        );
    }

    /// The other dead button: pressing Run used to resolve the task and throw
    /// the result away in silence whenever a variable in it -- like an
    /// `$ZED_...` one nothing supplies -- could not be resolved. A press that
    /// does nothing at all is indistinguishable from one that never landed;
    /// the reader has to be told.
    #[gpui::test]
    async fn pressing_run_says_when_the_command_cannot_be_resolved(cx: &mut TestAppContext) {
        let (toolbar, _bar, mut cx) = a_bar_with_the_plaque(
            r#"[{ "label": "Run API", "command": "$ZED_CUSTOM_UNKNOWN_VARIABLE" }]"#,
            cx,
        )
        .await;

        let workspace = toolbar
            .read_with(&cx, |toolbar, _| toolbar.workspace.clone())
            .upgrade()
            .expect("the workspace is still open");
        assert!(
            workspace
                .read_with(&cx, |workspace, _| workspace.notification_ids())
                .is_empty(),
            "nothing has been said yet"
        );

        let run_button = cx
            .debug_bounds("run-configurations-run-button")
            .expect("the run button is painted");
        cx.simulate_click(run_button.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(
            !workspace
                .read_with(&cx, |workspace, _| workspace.notification_ids())
                .is_empty(),
            "pressing Run on a command that could not be resolved has to say \
             so -- doing nothing looks exactly like the press never landed"
        );
    }

    /// The template a configuration the project keeps would run.
    fn the_kept_configuration(
        toolbar: &Entity<ConfigurationsToolbar>,
        at: usize,
        cx: &VisualTestContext,
    ) -> TaskTemplate {
        toolbar
            .read_with(cx, |toolbar, cx| {
                toolbar
                    .store
                    .read(cx)
                    .get(Kind::Task, at)
                    .and_then(|configuration| configuration.task.clone())
            })
            .expect("the project keeps a configuration there")
    }

    /// Nothing is running, so the pair is the two ways of starting a run. This
    /// is the state the bar spends most of its life in.
    #[gpui::test]
    async fn with_nothing_running_the_pair_is_run_and_debug(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        draw_the_bar(over.bar, &mut cx);

        assert!(
            cx.debug_bounds("run-configurations-run-button").is_some(),
            "with nothing running, the first segment has to be Run"
        );
        assert!(
            cx.debug_bounds("run-configurations-debug-enabled")
                .is_some()
                || cx
                    .debug_bounds("run-configurations-debug-disabled")
                    .is_some(),
            "and the second has to be Debug, pressable or not"
        );
        assert!(
            cx.debug_bounds("run-configurations-stop-button").is_none(),
            "there is nothing to stop"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-button")
                .is_none(),
            "and nothing to restart"
        );
    }

    /// While the run the plaque points at is going on, the same two segments are
    /// Stop and Restart: the stop segment carries the error colour and the
    /// restart segment does not, and the frame keeps the width it had.
    #[gpui::test]
    async fn while_this_configuration_runs_the_pair_is_stop_and_restart(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        draw_the_bar(over.bar, &mut cx);
        let before = cx
            .debug_bounds("run-configurations-toolbar")
            .expect("the bar is painted before anything runs");

        let template = what_it_would_run(&over.toolbar, &cx);
        let run = a_run_of(&template, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);

        assert!(
            cx.debug_bounds("run-configurations-stop-button").is_some(),
            "the first segment has to become Stop while the run is going on"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-button")
                .is_some(),
            "and the second has to become Restart"
        );
        assert!(
            cx.debug_bounds("run-configurations-run-button").is_none(),
            "Run must not be offered beside Stop"
        );
        assert!(
            cx.debug_bounds("run-configurations-debug-enabled")
                .is_none()
                && cx
                    .debug_bounds("run-configurations-debug-disabled")
                    .is_none(),
            "nor Debug"
        );
        assert!(
            cx.debug_bounds("run-configurations-stop-in-error")
                .is_some(),
            "Stop has to read as the red square everyone expects"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-in-accent")
                .is_some(),
            "Restart carries the accent instead"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-in-error")
                .is_none(),
            "so the error colour says Stop and only Stop"
        );

        let after = cx
            .debug_bounds("run-configurations-toolbar")
            .expect("the bar is still painted while the run is going on");
        assert_eq!(
            before.size.width, after.size.width,
            "the frame keeps two segments, so nothing on the bar may move when a \
             run starts"
        );

        over.toolbar.update(&mut cx, |toolbar, cx| toolbar.stop(cx));
        assert!(
            wait_until_it_is_over(&run, &mut cx).await,
            "the run this test started has to be left dead"
        );
    }

    /// The mistake this guards against: a run started later, of some other
    /// configuration, is not this plaque's run, and pressing Stop here must
    /// never be offered for it.
    #[gpui::test]
    async fn a_different_configurations_run_does_not_turn_this_plaque_into_stop(
        cx: &mut TestAppContext,
    ) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let another = the_kept_configuration(&over.toolbar, 1, &cx);
        let run = a_run_of(&another, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);

        assert!(
            cx.debug_bounds("run-configurations-run-button").is_some(),
            "the plaque points at the first configuration, which is not running"
        );
        assert!(
            cx.debug_bounds("run-configurations-stop-button").is_none(),
            "so Stop must not be offered for someone else's run"
        );

        // Pointed at the one that is running, the very same pair does flip --
        // otherwise this test would pass on a pair that never flips at all.
        over.toolbar.update(&mut cx, |toolbar, cx| {
            toolbar.point_at(
                Pointing::Kept {
                    kind: Kind::Task,
                    at: 1,
                },
                cx,
            );
        });
        draw_the_bar(over.bar, &mut cx);
        assert!(
            cx.debug_bounds("run-configurations-stop-button").is_some(),
            "the plaque that does point at that run offers Stop for it"
        );

        over.toolbar.update(&mut cx, |toolbar, cx| toolbar.stop(cx));
        assert!(
            wait_until_it_is_over(&run, &mut cx).await,
            "the run this test started has to be left dead"
        );
    }

    /// Pressing Stop -- really pressing it, where it is painted -- ends the run
    /// the plaque points at, and leaves every other run alone.
    #[gpui::test]
    async fn pressing_stop_ends_that_run_and_no_other(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let ours = what_it_would_run(&over.toolbar, &cx);
        let another = the_kept_configuration(&over.toolbar, 1, &cx);
        let our_run = a_run_of(&ours, &over, &mut cx).await;
        let their_run = a_run_of(&another, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);

        let stop = cx
            .debug_bounds("run-configurations-stop-button")
            .expect("Stop is painted while the run is going on");
        cx.simulate_click(stop.center(), gpui::Modifiers::none());

        assert!(
            wait_until_it_is_over(&our_run, &mut cx).await,
            "pressing Stop has to end the run the plaque points at"
        );
        assert!(
            still_running(&their_run, &cx),
            "and must not end another configuration's run along with it"
        );

        their_run.update(&mut cx, |terminal, _| terminal.kill_active_task());
        assert!(
            wait_until_it_is_over(&their_run, &mut cx).await,
            "the other run this test started has to be left dead too"
        );
    }

    /// Starting a configuration stops the run of it that is going on, unless the
    /// configuration says several may run at once: then the new run starts
    /// beside the old one.
    #[gpui::test]
    async fn a_new_run_leaves_the_old_one_alone_only_when_several_may_run_at_once(
        cx: &mut TestAppContext,
    ) {
        let (over, mut cx) = a_plaque_over_runs(
            r#"[
              { "label": "api server", "command": "echo api", "allow_concurrent_runs": true },
              { "label": "unit tests", "command": "echo tests" }
            ]"#,
            cx,
        )
        .await;
        let several = the_kept_configuration(&over.toolbar, 0, &cx);
        let one_only = the_kept_configuration(&over.toolbar, 1, &cx);
        assert!(several.allow_concurrent_runs && !one_only.allow_concurrent_runs);
        let first_of_several = a_run_of(&several, &over, &mut cx).await;
        let first_of_one_only = a_run_of(&one_only, &over, &mut cx).await;

        let pointing = Pointing::Kept {
            kind: Kind::Task,
            at: 0,
        };
        over.toolbar.update_in(&mut cx, |toolbar, window, cx| {
            toolbar.run_of(&pointing, window, cx)
        });
        for _ in 0..300 {
            cx.run_until_parked();
            if the_history_holds(&several, &over, &mut cx) {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
        assert!(
            the_history_holds(&several, &over, &mut cx),
            "the new run of the configuration was started"
        );
        assert!(
            still_running(&first_of_several, &cx),
            "a configuration that runs several at once leaves the old run alone"
        );

        let pointing = Pointing::Kept {
            kind: Kind::Task,
            at: 1,
        };
        over.toolbar.update_in(&mut cx, |toolbar, window, cx| {
            toolbar.run_of(&pointing, window, cx)
        });
        assert!(
            wait_until_it_is_over(&first_of_one_only, &mut cx).await,
            "a configuration that runs one at a time stops its old run"
        );
        first_of_several.update(&mut cx, |terminal, _| terminal.kill_active_task());
        assert!(wait_until_it_is_over(&first_of_several, &mut cx).await);
    }

    const API_TASK: &str = r#"[{ "label": "Run API", "command": "echo api" }]"#;
    const API_DEBUG: &str = r#"[{
        "label": "Debug API",
        "adapter": "Delve",
        "request": "launch",
        "mode": "debug",
        "program": "./cmd/api"
    }]"#;

    /// A debug session that is still starting: alive as far as the plaque can
    /// tell, with no adapter behind it.
    fn a_session_named(
        label: &str,
        toolbar: &Entity<ConfigurationsToolbar>,
        cx: &mut VisualTestContext,
    ) -> Entity<project::debugger::session::Session> {
        let project = toolbar.read_with(cx, |toolbar, cx| {
            toolbar
                .workspace
                .upgrade()
                .expect("the workspace is open")
                .read(cx)
                .project()
                .clone()
        });
        project.update(cx, |project, cx| {
            project.dap_store().update(cx, |dap_store, cx| {
                dap_store.new_session(
                    Some(label.to_string().into()),
                    dap::adapters::DebugAdapterName("Delve".into()),
                    task::SharedTaskContext::default(),
                    None,
                    Default::default(),
                    cx,
                )
            })
        })
    }

    fn is_alive(
        session: &Entity<project::debugger::session::Session>,
        cx: &VisualTestContext,
    ) -> bool {
        !session.read_with(cx, |session, _| session.is_terminated())
    }

    fn point_the_plaque_at(
        pointing: Pointing,
        toolbar: &Entity<ConfigurationsToolbar>,
        cx: &mut VisualTestContext,
    ) {
        toolbar.update(cx, |toolbar, cx| toolbar.point_at(pointing, cx));
        cx.run_until_parked();
    }

    /// Two sessions of one debug configuration are two runs of it: the plaque
    /// offers Stop, Stop ends both, and the session's restart is left to the
    /// debugger, so the plaque's own is there but cannot be pressed.
    #[gpui::test]
    async fn stop_ends_every_session_of_a_debug_configuration(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) =
            a_bar_with_the_plaque_and_debug_file(API_TASK, API_DEBUG, cx).await;
        let debug = Pointing::Kept {
            kind: Kind::Debug,
            at: 0,
        };
        point_the_plaque_at(debug, &toolbar, &mut cx);
        draw_the_bar(bar, &mut cx);
        assert!(cx.debug_bounds("run-configurations-run-button").is_some());

        let first = a_session_named("Debug API", &toolbar, &mut cx);
        let second = a_session_named("Debug API", &toolbar, &mut cx);
        draw_the_bar(bar, &mut cx);
        assert!(
            cx.debug_bounds("run-configurations-stop-button").is_some(),
            "a configuration with a session going is running"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-disabled")
                .is_some(),
            "a session is not restarted from the plaque"
        );
        assert!(
            cx.debug_bounds("run-configurations-restart-button")
                .is_none()
        );
        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.running_count(cx)),
            2
        );

        let restart = cx
            .debug_bounds("run-configurations-restart-disabled")
            .expect("painted");
        cx.simulate_click(restart.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            is_alive(&first, &cx) && is_alive(&second, &cx),
            "pressing it does nothing"
        );

        press("run-configurations-stop-button", bar, &mut cx);
        assert!(!is_alive(&first, &cx), "the first session is ended");
        assert!(!is_alive(&second, &cx), "and so is the second");
        assert!(
            cx.debug_bounds("run-configurations-run-button").is_some(),
            "with nothing left running the plaque offers Run again"
        );
    }

    /// Debug on a task starts a session that carries the task's own name, or the
    /// name of the debug configuration the project keeps for it. The plaque
    /// over the task has to see either one, and Stop has to end it.
    #[gpui::test]
    async fn a_session_started_by_debug_on_a_task_is_seen_and_stopped(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) =
            a_bar_with_the_plaque_and_debug_file(API_TASK, API_DEBUG, cx).await;
        let task = Pointing::Kept {
            kind: Kind::Task,
            at: 0,
        };
        point_the_plaque_at(task.clone(), &toolbar, &mut cx);
        draw_the_bar(bar, &mut cx);
        assert!(cx.debug_bounds("run-configurations-run-button").is_some());

        let derived = a_session_named("Run API", &toolbar, &mut cx);
        let paired = a_session_named("Debug API", &toolbar, &mut cx);
        let stranger = a_session_named("Something else", &toolbar, &mut cx);
        draw_the_bar(bar, &mut cx);
        assert!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.is_running_of(&task, cx)),
            "a session started by Debug on this task is this task running"
        );
        assert!(cx.debug_bounds("run-configurations-stop-button").is_some());

        press("run-configurations-stop-button", bar, &mut cx);
        assert!(
            !is_alive(&derived, &cx),
            "the session worked out from the task"
        );
        assert!(
            !is_alive(&paired, &cx),
            "the session of the paired configuration"
        );
        assert!(is_alive(&stranger, &cx), "and nobody else's");
    }

    fn open_the_list(bar: gpui::WindowHandle<BarWithThePlaque>, cx: &mut VisualTestContext) {
        let plaque = cx
            .debug_bounds("run-configurations-plaque")
            .expect("the plaque is painted");
        cx.simulate_click(plaque.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, cx);
        assert!(
            cx.debug_bounds("run-configurations-list").is_some(),
            "clicking the plaque opens the list"
        );
    }

    fn press(
        selector: &'static str,
        bar: gpui::WindowHandle<BarWithThePlaque>,
        cx: &mut VisualTestContext,
    ) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        draw_the_bar(bar, cx);
    }

    /// Two configurations run side by side: each row of the list offers its own
    /// Stop and Restart, the one that is not running offers Run, and the plaque
    /// says how many are going on.
    #[gpui::test]
    async fn the_list_offers_each_row_its_own_controls_while_several_run(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let first = the_kept_configuration(&over.toolbar, 0, &cx);
        let second = the_kept_configuration(&over.toolbar, 1, &cx);
        let first_run = a_run_of(&first, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);
        assert!(
            cx.debug_bounds("run-configurations-running-count")
                .is_none(),
            "one run is what the plaque's own Stop already says"
        );
        let second_run = a_run_of(&second, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);
        assert!(
            cx.debug_bounds("run-configurations-running-count")
                .is_some(),
            "with two going on the plaque says how many"
        );

        open_the_list(over.bar, &mut cx);
        for (row, controls, run) in [
            (
                "CONFIGURATION-0",
                ["ROW-STOP-0", "ROW-RESTART-0"],
                "ROW-RUN-0",
            ),
            (
                "CONFIGURATION-1",
                ["ROW-STOP-1", "ROW-RESTART-1"],
                "ROW-RUN-1",
            ),
        ] {
            let row = cx.debug_bounds(row).expect("the row is listed");
            for control in controls {
                let bounds = cx
                    .debug_bounds(control)
                    .unwrap_or_else(|| panic!("a running row offers {control}"));
                assert!(
                    bounds.origin.x >= row.origin.x && bounds.right() <= row.right() + px(1.),
                    "{control} is inside its row: {bounds:?} against {row:?}"
                );
            }
            assert!(
                cx.debug_bounds(run).is_none(),
                "a running row does not offer Run"
            );
        }
        assert!(
            cx.debug_bounds("ROW-RUN-2").is_some(),
            "the row that is not running offers Run"
        );
        assert!(cx.debug_bounds("ROW-STOP-2").is_none(), "and no Stop");
        assert!(cx.debug_bounds("STOP-ALL").is_some());
        assert!(cx.debug_bounds("RESTART-ALL").is_some());

        press("ROW-STOP-1", over.bar, &mut cx);
        assert!(
            wait_until_it_is_over(&second_run, &mut cx).await,
            "the row's own Stop ends that row's run"
        );
        assert!(
            still_running(&first_run, &cx),
            "and leaves the run of the plaque's configuration alone"
        );
        assert!(
            cx.debug_bounds("run-configurations-list").is_some(),
            "the list stays open, so the next one can be stopped from it too"
        );

        over.toolbar.update(&mut cx, |toolbar, cx| toolbar.stop(cx));
        assert!(
            wait_until_it_is_over(&first_run, &mut cx).await,
            "the run this test started has to be left dead"
        );
    }

    /// Stop all ends every run at once, whichever configuration it belongs to.
    #[gpui::test]
    async fn stop_all_ends_every_run_at_once(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let first = the_kept_configuration(&over.toolbar, 0, &cx);
        let third = the_kept_configuration(&over.toolbar, 2, &cx);
        let first_run = a_run_of(&first, &over, &mut cx).await;
        let third_run = a_run_of(&third, &over, &mut cx).await;
        open_the_list(over.bar, &mut cx);

        press("STOP-ALL", over.bar, &mut cx);
        assert!(
            wait_until_it_is_over(&first_run, &mut cx).await,
            "Stop all ends the plaque's run"
        );
        assert!(
            wait_until_it_is_over(&third_run, &mut cx).await,
            "and the run of a configuration the plaque does not point at"
        );
        draw_the_bar(over.bar, &mut cx);
        assert!(
            cx.debug_bounds("STOP-ALL").is_none(),
            "with nothing running there is nothing to stop all of"
        );
    }

    /// A run started some other way -- from the tasks modal, the gutter -- has no
    /// row in the list, and it is a run all the same: counted, and ended by
    /// Stop all.
    #[gpui::test]
    async fn stop_all_reaches_a_run_the_list_does_not_know(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let known = the_kept_configuration(&over.toolbar, 0, &cx);
        let stranger = TaskTemplate {
            label: "started from the tasks modal".to_string(),
            command: "sleep".to_string(),
            args: vec!["60".to_string()],
            ..Default::default()
        };
        let known_run = a_run_of(&known, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);
        let with_one = cx
            .debug_bounds("run-configurations-toolbar")
            .expect("the toolbar is painted with one run")
            .size
            .width;
        let stranger_run = a_run_of(&stranger, &over, &mut cx).await;
        draw_the_bar(over.bar, &mut cx);
        assert_eq!(
            over.toolbar
                .read_with(&cx, |toolbar, cx| toolbar.running_count(cx)),
            2,
            "both runs are counted"
        );
        let badge = cx
            .debug_bounds("run-configurations-running-count")
            .expect("and the plaque says so");
        let toolbar = cx
            .debug_bounds("run-configurations-toolbar")
            .expect("the toolbar is painted with two runs");
        assert_eq!(
            toolbar.size.width, with_one,
            "the count takes no room of its own: the middle of the title bar is only \
             so wide, and whatever the plaque grows by is cut off"
        );
        assert!(
            badge.right() <= toolbar.right() + px(6.),
            "the count is inside the toolbar's own bounds: {badge:?} against {toolbar:?}"
        );

        open_the_list(over.bar, &mut cx);
        press("STOP-ALL", over.bar, &mut cx);
        assert!(
            wait_until_it_is_over(&known_run, &mut cx).await,
            "Stop all ends the run the list knows"
        );
        assert!(
            wait_until_it_is_over(&stranger_run, &mut cx).await,
            "and the one it does not"
        );
    }

    /// Stopping several runs at once looks at the machine once, not once for
    /// each run, and every run is gone afterwards.
    #[gpui::test]
    async fn stop_all_looks_at_the_machine_once_for_all_the_runs(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let mut runs = Vec::new();
        for index in 0..3 {
            let template = the_kept_configuration(&over.toolbar, index, &cx);
            runs.push(a_run_of(&template, &over, &mut cx).await);
        }
        let before = crate::process_metrics::MACHINE_READS.get();

        let stopping =
            cx.update(|_window, cx| crate::run_instances::stop_all_for_good(runs.clone(), cx));
        assert!(stopping.await, "nothing the runs started is left");

        assert_eq!(
            crate::process_metrics::MACHINE_READS.get() - before,
            1,
            "three runs, one look at the machine"
        );
        for run in &runs {
            assert!(wait_until_it_is_over(run, &mut cx).await);
        }
    }

    /// Several runs that cannot start each say why. One shared notification id
    /// would leave only the last reason on screen.
    #[gpui::test]
    async fn every_run_that_cannot_start_says_why_on_its_own(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) = a_bar_with_the_plaque(
            r#"[
              { "label": "first", "command": "$ZED_CUSTOM_UNKNOWN_VARIABLE" },
              { "label": "second", "command": "$ZED_CUSTOM_UNKNOWN_VARIABLE" }
            ]"#,
            cx,
        )
        .await;
        let workspace = toolbar
            .read_with(&cx, |toolbar, _| toolbar.workspace.clone())
            .upgrade()
            .expect("the workspace is still open");
        open_the_list(bar, &mut cx);

        press("ROW-RUN-0", bar, &mut cx);
        press("ROW-RUN-1", bar, &mut cx);

        assert_eq!(
            workspace
                .read_with(&cx, |workspace, _| workspace.notification_ids())
                .len(),
            2,
            "each of the two runs that could not start is told, not only the last"
        );
    }

    /// A row's own Run starts that row, not the one the plaque points at, and
    /// neither closes the list nor moves the plaque.
    #[gpui::test]
    async fn a_rows_run_starts_that_row_and_keeps_the_plaque(cx: &mut TestAppContext) {
        let (toolbar, bar, mut cx) = a_bar_with_the_plaque(
            r#"[
              { "label": "api server", "command": "echo api" },
              { "label": "broken", "command": "$ZED_CUSTOM_UNKNOWN_VARIABLE" }
            ]"#,
            cx,
        )
        .await;
        let workspace = toolbar
            .read_with(&cx, |toolbar, _| toolbar.workspace.clone())
            .upgrade()
            .expect("the workspace is still open");
        let pointed_before = toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx));
        open_the_list(bar, &mut cx);

        press("ROW-RUN-1", bar, &mut cx);
        assert!(
            !workspace
                .read_with(&cx, |workspace, _| workspace.notification_ids())
                .is_empty(),
            "the second row was the one started: only its command cannot be \
             resolved, and saying so is how the press shows it landed there"
        );
        assert_eq!(
            toolbar.read_with(&cx, |toolbar, cx| toolbar.what_it_points_at(cx)),
            pointed_before,
            "a row's Run leaves the plaque where it was"
        );
        assert!(
            cx.debug_bounds("run-configurations-list").is_some(),
            "and the list open"
        );
    }

    /// Restart stops the run and only then starts it again. The order is the
    /// whole point: this project's runs bind ports, and a second process started
    /// while the first still holds one fails to bind.
    #[gpui::test]
    async fn restart_does_not_start_the_new_run_before_the_old_one_is_gone(
        cx: &mut TestAppContext,
    ) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let template = what_it_would_run(&over.toolbar, &cx);
        let run = a_run_of(&template, &over, &mut cx).await;
        let focus_handle = over
            .bar
            .update(&mut cx, |bar, _window, _cx| bar.focus_handle.clone())
            .expect("the bar is still open");
        draw_the_bar(over.bar, &mut cx);
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        draw_the_bar(over.bar, &mut cx);

        assert!(
            !the_history_holds(&template, &over, &mut cx),
            "nothing has scheduled the configuration before Restart is pressed"
        );
        let restart = cx
            .debug_bounds("run-configurations-restart-button")
            .expect("Restart is painted while the run is going on");
        cx.simulate_click(restart.center(), gpui::Modifiers::none());

        assert!(
            wait_until_it_is_over(&run, &mut cx).await,
            "Restart has to end the run it points at"
        );
        assert!(
            restart_was_scheduled(&template, &over, &mut cx).await,
            "the configuration is started again, from the configuration itself: \
             the task history held nothing to ask for"
        );
        assert!(
            !still_running(&run, &cx),
            "the new run must not be started while the process it is replacing is still going"
        );
    }

    fn the_history_holds(
        template: &TaskTemplate,
        over: &APlaqueOverRuns,
        cx: &mut VisualTestContext,
    ) -> bool {
        over.workspace.read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .and_then(|inventory| inventory.read(cx).last_scheduled_task(None))
                .is_some_and(|(_, task)| task.resolved.label == template.label)
        })
    }

    /// Whether `template` has been scheduled to run again, once it is. The
    /// workspace of these tests has no terminal provider, so nothing is spawned;
    /// what a start leaves behind is the task history, where the configuration
    /// is recorded the moment it is scheduled. Nothing else in these tests puts
    /// anything there, so a `template` in it was started by the restart -- and
    /// from the configuration itself, since the history it came from was empty.
    async fn restart_was_scheduled(
        template: &TaskTemplate,
        over: &APlaqueOverRuns,
        cx: &mut VisualTestContext,
    ) -> bool {
        for _ in 0..300 {
            cx.run_until_parked();
            if the_history_holds(template, over, cx) {
                return true;
            }
            cx.background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
        false
    }

    #[cfg(target_os = "linux")]
    /// The processes a run started besides its shell, once they are running.
    async fn what_the_run_started(
        run: &Entity<Terminal>,
        cx: &mut VisualTestContext,
    ) -> Vec<crate::process_metrics::Caught> {
        let shell = run
            .read_with(cx, |terminal, _| {
                terminal
                    .pid_getter()
                    .map(|getter| getter.fallback_pid().as_u32())
            })
            .expect("a run on a PTY knows its shell");
        for _ in 0..300 {
            let started: Vec<_> = crate::process_metrics::processes_under(shell)
                .into_iter()
                .filter(|process| process.pid != shell)
                .collect();
            if !started.is_empty() {
                return started;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Vec::new()
    }

    #[cfg(target_os = "linux")]
    /// Waits in real time for the caught processes to end, then ends whatever
    /// did not, so a failing test leaves nothing running; returns those.
    fn what_outlived(
        caught: &[crate::process_metrics::Caught],
    ) -> Vec<crate::process_metrics::Caught> {
        let mut left = crate::process_metrics::still_running(caught);
        for _ in 0..300 {
            if left.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            left = crate::process_metrics::still_running(&left);
        }
        crate::process_metrics::signal(&left, libc::SIGKILL);
        left
    }

    /// A program the run put in a session of its own is out of reach of the
    /// terminal, which ends only its foreground group and its shell. Restart
    /// must end it anyway, or the new run starts beside it.
    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn restart_ends_what_the_run_started_in_a_session_of_its_own(cx: &mut TestAppContext) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let template = what_it_would_run(&over.toolbar, &cx);
        let run = a_run_of_command(
            &template,
            "sh",
            &["-c", "setsid sleep 300 & wait"],
            &over,
            &mut cx,
        )
        .await;
        let started = what_the_run_started(&run, &mut cx).await;
        assert!(!started.is_empty(), "the run's program is running");

        let focus_handle = over
            .bar
            .update(&mut cx, |bar, _window, _cx| bar.focus_handle.clone())
            .expect("the bar is still open");
        draw_the_bar(over.bar, &mut cx);
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        draw_the_bar(over.bar, &mut cx);
        assert!(
            !the_history_holds(&template, &over, &mut cx),
            "nothing has scheduled the configuration before Restart is pressed"
        );
        let restart = cx
            .debug_bounds("run-configurations-restart-button")
            .expect("Restart is painted while the run is going on");
        cx.simulate_click(restart.center(), gpui::Modifiers::none());

        assert!(
            wait_until_it_is_over(&run, &mut cx).await,
            "Restart has to end the run it points at"
        );
        assert!(
            restart_was_scheduled(&template, &over, &mut cx).await,
            "the run is started again"
        );
        let outlived = what_outlived(&started);
        assert!(
            outlived.is_empty(),
            "nothing of the old run may be left running when the new one \
             starts: {outlived:?}"
        );
    }

    /// A configuration edited while it runs hashes differently from the one
    /// that was started. The run is still that configuration's, or pressing Run
    /// again would start a second instance beside it.
    #[gpui::test]
    async fn a_run_stays_its_configurations_after_the_configuration_is_edited(
        cx: &mut TestAppContext,
    ) {
        let (over, mut cx) = a_plaque_over_runs(THREE_TASKS, cx).await;
        let template = what_it_would_run(&over.toolbar, &cx);
        let run = a_run_of(&template, &over, &mut cx).await;

        let mut edited = template.clone();
        edited.command = format!("{} -race", template.command);
        let mut another = template.clone();
        another.label = "a configuration of its own".to_string();
        another.command = "go run ./cmd/worker".to_string();
        over.workspace.read_with(&cx, |workspace, cx| {
            let found = crate::run_instances::runs_of(workspace, &edited, cx);
            assert_eq!(
                found.iter().map(|run| run.entity_id()).collect::<Vec<_>>(),
                vec![run.entity_id()],
                "the edited configuration still owns the run"
            );
            assert!(
                crate::run_instances::runs_of(workspace, &another, cx).is_empty(),
                "and a different configuration does not"
            );
        });

        run.update(&mut cx, |terminal, _| terminal.kill_active_task());
        assert!(wait_until_it_is_over(&run, &mut cx).await);
    }
}
