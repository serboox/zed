use std::cmp::Reverse;
use std::sync::Arc;

use anyhow::Result;
use editor::Editor;
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    Action as _, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Render, SharedString, Task, WeakEntity, Window,
};
use language::Buffer;
use picker::{Picker, PickerDelegate};
use semantic_index::implementing::GoChoice;
use ui::{Button, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, cyberpunk, prelude::*};
use util::ResultExt as _;
use workspace::notifications::DetachAndPromptErr as _;
use workspace::{ModalView, Workspace};

use crate::implement_interface::{Asked, implement_the_choice, say};

/// The interfaces that a type of Go could implement, to choose one from.
pub(crate) struct InterfacePicker {
    picker: Entity<Picker<InterfacePickerDelegate>>,
    /// Held for the looking to end where the list is closed before.
    _reading: Task<()>,
}

impl InterfacePicker {
    /// Opens the list for the type the question is about, and for none says so.
    pub(crate) fn open(
        asked: Asked,
        editor: Entity<Editor>,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let asked = Arc::new(asked);
        let looking = cx.background_spawn({
            let asked = asked.clone();
            async move { asked.answered(|implementing, at| Ok(implementing.go_type_at(at))) }
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let named = looking.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let Some(named) = named else {
                    return say(
                        workspace,
                        "Put the cursor on a type with methods that this file declares to choose \
                         an interface for it.",
                        cx,
                    );
                };
                let workspace_handle = workspace.weak_handle();
                workspace.toggle_modal(window, cx, |window, cx| {
                    let delegate = InterfacePickerDelegate {
                        named: named.into(),
                        editor: editor.downgrade(),
                        buffer,
                        workspace: workspace_handle,
                        modal: cx.weak_entity(),
                        choices: Vec::new(),
                        candidates: Arc::default(),
                        is_reading: true,
                        query: String::new(),
                        matches: Vec::new(),
                        selected: 0,
                        focus_handle: cx.focus_handle(),
                    };
                    Self::new(asked, delegate, window, cx)
                });
            })
        })
        .detach_and_prompt_err("Failed to look for interfaces", window, cx, |_, _, _| None);
    }

    fn new(
        asked: Arc<Asked>,
        delegate: InterfacePickerDelegate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let named = delegate.named.clone();
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx).show_scrollbar(true));
        let focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, _| picker.delegate.focus_handle = focus_handle);
        Self {
            picker,
            _reading: cx.spawn_in(window, async move |this, cx| {
                for is_the_last in [false, true] {
                    let asked = asked.clone();
                    let named = named.clone();
                    let looking: Task<Result<Vec<GoChoice>>> = cx.background_spawn(async move {
                        asked.answered(|implementing, _| match is_the_last {
                            false => implementing.go_interfaces_of_the_project(&named),
                            true => implementing.go_interfaces_from_outside(&named),
                        })
                    });
                    let found = looking.await.log_err().unwrap_or_default();
                    let is_shown = this.update_in(cx, |this, window, cx| {
                        this.picker.update(cx, |picker, cx| {
                            picker.delegate.add(found);
                            picker.delegate.is_reading = !is_the_last;
                            picker.refresh(window, cx);
                        });
                    });
                    if is_shown.is_err() {
                        return;
                    }
                }
            }),
        }
    }
}

#[cfg(test)]
impl InterfacePicker {
    pub(crate) fn rows(&self, cx: &App) -> Vec<(String, String)> {
        let delegate = &self.picker.read(cx).delegate;
        (0..delegate.matches.len())
            .filter_map(|at| delegate.choice(at))
            .map(|choice| (written(choice), what_is_missing(choice)))
            .collect()
    }
}

impl ModalView for InterfacePicker {}
impl EventEmitter<DismissEvent> for InterfacePicker {}

impl Focusable for InterfacePicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for InterfacePicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("ImplementInterface")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

pub(crate) struct InterfacePickerDelegate {
    /// The type.
    named: SharedString,
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    workspace: WeakEntity<Workspace>,
    modal: WeakEntity<InterfacePicker>,
    choices: Vec<Arc<GoChoice>>,
    /// The name of each choice as the file of the type would write it.
    candidates: Arc<Vec<StringMatchCandidate>>,
    is_reading: bool,
    query: String,
    matches: Vec<StringMatch>,
    selected: usize,
    focus_handle: FocusHandle,
}

impl InterfacePickerDelegate {
    fn add(&mut self, found: Vec<GoChoice>) {
        self.choices.extend(found.into_iter().map(Arc::new));
        self.candidates = Arc::new(
            self.choices
                .iter()
                .enumerate()
                .map(|(at, choice)| StringMatchCandidate::new(at, &written(choice)))
                .collect(),
        );
    }

    fn choice(&self, at: usize) -> Option<&Arc<GoChoice>> {
        self.choices.get(self.matches.get(at)?.candidate_id)
    }

    /// The one that is called just so first, then those of the project, and the rest as
    /// they match.
    fn in_order(&self, query: &str, mut found: Vec<StringMatch>) -> Vec<StringMatch> {
        if query.is_empty() {
            return found;
        }
        let place = |one: &StringMatch| {
            let choice = self.choices.get(one.candidate_id);
            let is_called_so = choice.is_some_and(|choice| {
                choice.name.eq_ignore_ascii_case(query) || one.string.eq_ignore_ascii_case(query)
            });
            let is_of_the_project = choice.is_some_and(|choice| choice.is_of_the_project);
            (Reverse(is_called_so), Reverse(is_of_the_project))
        };
        found.sort_by(|one, other| {
            place(one)
                .cmp(&place(other))
                .then_with(|| other.score.total_cmp(&one.score))
                .then_with(|| one.candidate_id.cmp(&other.candidate_id))
        });
        found
    }
}

/// `stock.Shelf`, or `Shelf` in its own package.
fn written(choice: &GoChoice) -> String {
    match &choice.package {
        Some(package) => format!("{package}.{}", choice.name),
        None => choice.name.clone(),
    }
}

fn what_is_missing(choice: &GoChoice) -> String {
    let missing = match choice.missing.len() {
        0 if choice.taken.is_empty() => "nothing missing".to_string(),
        0 => String::new(),
        1 => "1 method missing".to_string(),
        count => format!("{count} methods missing"),
    };
    match choice.taken.as_slice() {
        [] => missing,
        [only] if missing.is_empty() => format!("{only} differs"),
        [only] => format!("{missing}, {only} differs"),
        taken if missing.is_empty() => format!("{} methods differ", taken.len()),
        taken => format!("{missing}, {} differ", taken.len()),
    }
}

impl PickerDelegate for InterfacePickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "implement interface"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        format!("Interface for {} to implement…", self.named).into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(match self.is_reading {
            true => "Looking for interfaces…".into(),
            false if self.choices.is_empty() => {
                "No interfaces in the project or in what it uses.".into()
            }
            false => "No matches".into(),
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, at: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = at;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_string();
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let found = match_strings(
                candidates.clone(),
                &query,
                false,
                true,
                candidates.len(),
                Arc::default(),
                executor,
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    let delegate = &mut picker.delegate;
                    // More of them came while the reader was choosing.
                    let chosen = delegate
                        .matches
                        .get(delegate.selected)
                        .map(|one| one.candidate_id)
                        .filter(|_| delegate.query == query);
                    delegate.matches = delegate.in_order(&query, found);
                    delegate.selected = chosen
                        .and_then(|chosen| {
                            delegate
                                .matches
                                .iter()
                                .position(|one| one.candidate_id == chosen)
                        })
                        .unwrap_or(0);
                    delegate.query = query;
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(choice) = self.choice(self.selected).cloned() else {
            return;
        };
        let named = self.named.to_string();
        let written_in = (self.editor.clone(), self.buffer.clone());
        let workspace = self.workspace.clone();
        self.dismissed(window, cx);
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    implement_the_choice(named, choice, written_in, workspace, window, cx);
                })
                .log_err();
        });
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let choice = self.choice(at)?;
        let matched = self.matches.get(at)?;
        let is_there = choice.missing.is_empty() && choice.taken.is_empty();
        Some(
            ListItem::new(("implement-interface", at))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .debug_selector(move || format!("IMPLEMENT-INTERFACE-{at}"))
                        .child(HighlightedLabel::new(
                            matched.string.clone(),
                            matched.positions.clone(),
                        ))
                        .when(choice.package.is_some(), |row| {
                            row.child(
                                Label::new(choice.import_path.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        }),
                )
                .end_slot(
                    Label::new(what_is_missing(choice))
                        .size(LabelSize::Small)
                        .color(if is_there {
                            Color::Disabled
                        } else {
                            Color::Muted
                        }),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }
        Some(
            cyberpunk::dialog_footer()
                .child(
                    Button::new("implement-interface-confirm", "Implement")
                        .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                        .style(cyberpunk::Rank::Accent.style())
                        .key_binding(
                            KeyBinding::for_action_in(&menu::Confirm, &self.focus_handle, cx)
                                .size(rems_from_px(12_f32)),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    }
}
