use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use editor::{Editor, EditorEvent};
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::{
    AnyWindowHandle, App, Context, DismissEvent, Entity, EntityId, Global, HighlightStyle,
    StyledText, Task, WeakEntity, Window, actions,
};
use language::{
    Anchor, Bias, Buffer, BufferSnapshot, HighlightId, LanguageAwareStyling, Point,
    TextBufferSnapshot, ToPoint as _,
};
use picker::{HighlightedTextBuilder, MatchLocation, Picker, PickerDelegate, PreviewUpdate};
use project::{Project, ProjectItem as _, ProjectPath};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::notifications::DetachAndPromptErr as _;
use workspace::{OpenOptions, OpenVisible, Workspace};

actions!(
    recent_places,
    [
        /// Lists the places in files where the cursor was last and where something was edited
        /// last. Used again while the list is open, it leaves only the edited places.
        Show
    ]
);

/// How many places are remembered and listed, of each of the two sorts.
const MOST_PLACES: usize = 50;

/// Paging through a long file leaves a place on every page, which must not push out all others.
const MOST_VISITED_IN_ONE_FILE: usize = 10;

/// Rows that are nearer to each other are one place. The editor does not take a shorter move of
/// the cursor for a jump either.
const ROWS_OF_ONE_PLACE: u32 = 10;

/// A line of a generated file can be the whole file.
const MOST_OF_A_LINE: usize = 240;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(show);
    })
    .detach();
    cx.observe_new(|editor: &mut Editor, _, cx| {
        if !editor.mode().is_full() {
            return;
        }
        let Some(project) = editor.project().cloned() else {
            return;
        };
        if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
            places_of(&project, cx).update(cx, |places, cx| places.file_opened(&buffer, cx));
        }
        cx.subscribe(&cx.entity(), |editor, _, event: &EditorEvent, cx| {
            remember_where_the_cursor_is(editor, event, cx);
        })
        .detach();
    })
    .detach();
}

fn remember_where_the_cursor_is(
    editor: &mut Editor,
    event: &EditorEvent,
    cx: &mut Context<Editor>,
) {
    let (anchor, edited) = match event {
        EditorEvent::PushedToNavHistory { anchor, .. } => (*anchor, false),
        // A move to another pane is not in the history: its tab stays the active one.
        EditorEvent::Blurred => (editor.selections.newest_anchor().head(), false),
        EditorEvent::Edited { .. } => (editor.selections.newest_anchor().head(), true),
        _ => return,
    };
    // An editor inside of some other view is not a place to go to.
    if editor.workspace().is_none() {
        return;
    }
    let Some(project) = editor.project().cloned() else {
        return;
    };
    let Some((buffer, anchor)) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(anchor, cx)
    else {
        return;
    };
    places_of(&project, cx).update(cx, |places, cx| {
        places.remember(&buffer, anchor, edited, cx)
    });
}

#[derive(Default)]
struct PlacesOfProjects(HashMap<EntityId, Entity<RecentPlaces>>);

impl Global for PlacesOfProjects {}

fn places_of(project: &Entity<Project>, cx: &mut App) -> Entity<RecentPlaces> {
    let id = project.entity_id();
    if let Some(places) = cx
        .try_global::<PlacesOfProjects>()
        .and_then(|projects| projects.0.get(&id))
    {
        return places.clone();
    }
    let places = cx.new(|_| RecentPlaces::default());
    cx.default_global::<PlacesOfProjects>()
        .0
        .insert(id, places.clone());
    cx.observe_release(project, move |_, cx| {
        cx.default_global::<PlacesOfProjects>().0.remove(&id);
    })
    .detach();
    places
}

/// The places of one project, for as long as it is open. Both lists begin with the newest.
#[derive(Default)]
struct RecentPlaces {
    visited: Vec<Place>,
    edited: Vec<Place>,
    last_moment: usize,
    /// The open files with a place, each of which tells when it is closed.
    watched: HashSet<EntityId>,
}

struct Place {
    path: ProjectPath,
    /// To open it by when the project has let go of its folder.
    absolute: Option<PathBuf>,
    at: At,
    /// Greater than that of every earlier place, in whichever of the lists.
    moment: usize,
}

enum At {
    /// In an open file, where it moves along with the text around it.
    Open {
        buffer: WeakEntity<Buffer>,
        anchor: Anchor,
    },
    Closed {
        point: Point,
        line: Line,
    },
}

impl Place {
    /// Where it is in the open file `id`, or `None` when it is in some other file.
    fn point_in(&self, id: EntityId, snapshot: &TextBufferSnapshot) -> Option<Point> {
        match &self.at {
            At::Open { buffer, anchor } if buffer.entity_id() == id => {
                Some(anchor.to_point(snapshot))
            }
            _ => None,
        }
    }
}

fn file_of(buffer: &Buffer, cx: &App) -> Option<(ProjectPath, Option<PathBuf>)> {
    let absolute = buffer
        .file()
        .and_then(|file| Some(file.as_local()?.abs_path(cx)));
    Some((buffer.project_path(cx)?, absolute))
}

impl RecentPlaces {
    fn remember(
        &mut self,
        buffer: &Entity<Buffer>,
        anchor: Anchor,
        edited: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((path, absolute)) = file_of(buffer.read(cx), cx) else {
            return;
        };
        self.watch(buffer, cx);
        self.last_moment += 1;
        let id = buffer.entity_id();
        let snapshot = buffer.read(cx).text_snapshot();
        let row = anchor.to_point(&snapshot).row;
        let place = Place {
            path,
            absolute,
            at: At::Open {
                buffer: buffer.downgrade(),
                anchor,
            },
            moment: self.last_moment,
        };
        let places = match edited {
            true => &mut self.edited,
            false => &mut self.visited,
        };
        places.retain(|known| {
            known
                .point_in(id, &snapshot)
                .is_none_or(|point| point.row.abs_diff(row) >= ROWS_OF_ONE_PLACE)
        });
        places.insert(0, place);
        if !edited {
            let mut visited_here = 0;
            places.retain(|known| {
                let is_here = known.point_in(id, &snapshot).is_some();
                visited_here += usize::from(is_here);
                !is_here || visited_here <= MOST_VISITED_IN_ONE_FILE
            });
        }
        places.truncate(MOST_PLACES);
    }

    fn all_mut(&mut self) -> impl Iterator<Item = &mut Place> {
        self.visited.iter_mut().chain(&mut self.edited)
    }

    fn watch(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let id = buffer.entity_id();
        if self.watched.insert(id) {
            cx.observe_release(buffer, move |places, buffer, cx| {
                places.file_closed(id, buffer, cx)
            })
            .detach();
        }
    }

    /// An anchor means nothing without its buffer, so what it meant is written down.
    fn file_closed(&mut self, id: EntityId, buffer: &mut Buffer, cx: &mut Context<Self>) {
        self.watched.remove(&id);
        let snapshot = buffer.snapshot();
        let Some((path, absolute)) = file_of(buffer, cx) else {
            return;
        };
        let mut points = Vec::new();
        for place in self.all_mut() {
            let Some(point) = place.point_in(id, &snapshot) else {
                continue;
            };
            place.path = path.clone();
            place.absolute = absolute.clone();
            place.at = At::Closed {
                point,
                line: Line::default(),
            };
            points.push(point);
        }
        if points.is_empty() {
            return;
        }
        let lines = cx.background_spawn(async move {
            points
                .into_iter()
                .map(|point| (point, Line::read(&snapshot, point.row)))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |places, cx| {
            let lines = lines.await;
            places
                .update(cx, |places, _| {
                    for place in places.all_mut().filter(|place| place.path == path) {
                        if let At::Closed { point, line } = &mut place.at
                            && let Some((_, read)) = lines.iter().find(|(known, _)| known == point)
                        {
                            *line = read.clone();
                        }
                    }
                })
                .ok();
        })
        .detach();
    }

    fn file_opened(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let Some((path, _)) = file_of(buffer.read(cx), cx) else {
            return;
        };
        let snapshot = buffer.read(cx).text_snapshot();
        let mut has_places = false;
        for place in self.all_mut().filter(|place| place.path == path) {
            if let At::Closed { point, .. } = &place.at {
                let point = snapshot.clip_point(*point, Bias::Left);
                place.at = At::Open {
                    buffer: buffer.downgrade(),
                    anchor: snapshot.anchor_before(point),
                };
                has_places = true;
            }
        }
        if has_places {
            self.watch(buffer, cx);
        }
    }

    fn listed(&self, cx: &App) -> Task<Arc<Lists>> {
        let mut snapshots = HashMap::new();
        let mut list = |places: &[Place], edited: bool| -> Vec<Listed> {
            places
                .iter()
                .filter_map(|place| Listed::of(place, edited, &mut snapshots, cx))
                .collect()
        };
        let edited = one_for_neighbours(list(&self.edited, true));
        let mut all = list(&self.visited, false);
        all.extend(edited.iter().cloned());
        all.sort_by_key(|listed| Reverse(listed.moment));
        let all = one_for_neighbours(all);
        cx.background_spawn(async move {
            let with_lines = |mut places: Vec<Listed>| {
                for listed in &mut places {
                    listed.read_the_line(&snapshots);
                }
                places
            };
            Arc::new(Lists {
                all: with_lines(all),
                edited: with_lines(edited),
            })
        })
    }
}

/// What a row of a file says.
#[derive(Clone, Default)]
struct Line {
    text: SharedString,
    colors: Vec<(Range<usize>, HighlightId)>,
    /// The innermost symbol around it.
    symbol: SharedString,
}

impl Line {
    fn read(snapshot: &BufferSnapshot, row: u32) -> Self {
        let row = row.min(snapshot.max_point().row);
        let indentation = snapshot.line_indent_for_row(row).raw_len();
        let start = snapshot.point_to_offset(Point::new(row, indentation));
        let end = snapshot.point_to_offset(Point::new(row, snapshot.line_len(row)));
        let end = snapshot.clip_offset(end.min(start + MOST_OF_A_LINE), Bias::Left);
        let mut text = String::new();
        let mut colors = Vec::new();
        for chunk in snapshot.chunks(
            start..end,
            LanguageAwareStyling {
                tree_sitter: true,
                diagnostics: false,
            },
        ) {
            let from = text.len();
            text.push_str(chunk.text);
            if let Some(color) = chunk.syntax_highlight_id {
                colors.push((from..text.len(), color));
            }
        }
        let symbol = snapshot
            .symbols_containing(start, None)
            .pop()
            .map(|symbol| symbol.text)
            .unwrap_or_default();
        Self {
            text: text.into(),
            colors,
            symbol,
        }
    }
}

struct Lists {
    all: Vec<Listed>,
    edited: Vec<Listed>,
}

/// A place as the list shows it.
#[derive(Clone)]
struct Listed {
    path: ProjectPath,
    absolute: Option<PathBuf>,
    name: SharedString,
    directory: SharedString,
    point: Point,
    line: Line,
    edited: bool,
    moment: usize,
    /// Where it is in the file as it is open now.
    open: Option<(WeakEntity<Buffer>, Anchor)>,
}

impl Listed {
    fn of(
        place: &Place,
        edited: bool,
        snapshots: &mut HashMap<EntityId, BufferSnapshot>,
        cx: &App,
    ) -> Option<Self> {
        let (path, absolute, point, line, open) = match &place.at {
            At::Open { buffer, anchor } => {
                let read = buffer.upgrade()?;
                let read = read.read(cx);
                let (path, absolute) = file_of(read, cx)?;
                let snapshot = snapshots
                    .entry(buffer.entity_id())
                    .or_insert_with(|| read.snapshot());
                let point = anchor.to_point(snapshot);
                let open = Some((buffer.clone(), *anchor));
                (path, absolute, point, Line::default(), open)
            }
            At::Closed { point, line } => (
                place.path.clone(),
                place.absolute.clone(),
                *point,
                line.clone(),
                None,
            ),
        };
        let relative = path.path.as_std_path();
        // A file opened on its own is the root of its folder and has no path in it.
        let named = match relative.file_name() {
            Some(_) => relative.to_path_buf(),
            None => absolute.clone()?,
        };
        Some(Self {
            name: named.file_name()?.to_string_lossy().into_owned().into(),
            directory: relative
                .parent()
                .map(|parent| parent.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
                .into(),
            path,
            absolute,
            point,
            line,
            edited,
            moment: place.moment,
            open,
        })
    }

    fn read_the_line(&mut self, snapshots: &HashMap<EntityId, BufferSnapshot>) {
        if let Some((buffer, _)) = &self.open
            && let Some(snapshot) = snapshots.get(&buffer.entity_id())
        {
            self.line = Line::read(snapshot, self.point.row);
        }
    }

    fn is_near(&self, path: &ProjectPath, row: u32) -> bool {
        self.point.row.abs_diff(row) < ROWS_OF_ONE_PLACE && self.path == *path
    }

    /// Where the words are in what the row says, or `None` when one of them is nowhere.
    fn marks(&self, words: &[String]) -> Option<Marks> {
        let mut marks = Marks::default();
        for word in words {
            let mut found = false;
            for (text, marks) in [
                (&self.name, &mut marks.name),
                (&self.directory, &mut marks.directory),
                (&self.line.symbol, &mut marks.symbol),
                (&self.line.text, &mut marks.text),
            ] {
                if let Some(range) = position_of(text, word) {
                    marks.push(range);
                    found = true;
                }
            }
            if !found {
                return None;
            }
        }
        Some(marks)
    }

    fn point_in(&self, buffer: &Entity<Buffer>, cx: &App) -> Point {
        let snapshot = buffer.read(cx).text_snapshot();
        match &self.open {
            Some((known, anchor)) if known.entity_id() == buffer.entity_id() => {
                anchor.to_point(&snapshot)
            }
            _ => snapshot.clip_point(self.point, Bias::Left),
        }
    }
}

/// The newest of the places that are next to each other, which knows whether any was edited.
fn one_for_neighbours(places: Vec<Listed>) -> Vec<Listed> {
    let mut kept: Vec<Listed> = Vec::new();
    for place in places {
        match kept
            .iter_mut()
            .find(|known| known.is_near(&place.path, place.point.row))
        {
            Some(known) => known.edited |= place.edited,
            None => kept.push(place),
        }
    }
    kept.truncate(MOST_PLACES);
    kept
}

#[derive(Default)]
struct Marks {
    name: Vec<Range<usize>>,
    directory: Vec<Range<usize>>,
    symbol: Vec<Range<usize>>,
    text: Vec<Range<usize>>,
}

/// Where `word`, which is in lower case, is in `text`, whatever the case of the text.
fn position_of(text: &str, word: &str) -> Option<Range<usize>> {
    text.char_indices().find_map(|(start, _)| {
        let mut letters = word.chars();
        let mut wanted = letters.next()?;
        for (at, character) in text.get(start..)?.char_indices() {
            for letter in character.to_lowercase() {
                if letter != wanted {
                    return None;
                }
                match letters.next() {
                    Some(next) => wanted = next,
                    None => return Some(start..start + at + character.len_utf8()),
                }
            }
        }
        None
    })
}

fn show(workspace: &mut Workspace, _: &Show, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(picker) = workspace.active_modal::<Picker<RecentPlacesDelegate>>(cx) {
        picker.update(cx, |picker, cx| {
            switch_to_the_other_list(picker, window, cx)
        });
        return;
    }
    let project = workspace.project().clone();
    let here = place_of_the_cursor(workspace, cx);
    let reading = places_of(&project, cx).read(cx).listed(cx).shared();
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = RecentPlacesDelegate {
            workspace: workspace_handle,
            project: project.clone(),
            picker: cx.weak_entity(),
            window: window.window_handle(),
            reading,
            lists: None,
            only_edited: false,
            here,
            asked: None,
            matches: Vec::new(),
            selected: 0,
            opened_for_the_preview: HashMap::new(),
            opening: RefCell::new(Task::ready(())),
        };
        let preview = picker_preview::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx)
            .show_scrollbar(true)
            .reopenable(false, cx)
            .initial_width(picker::RelativeWidth::viewport(0.5))
            .max_height(picker::RelativeHeight::viewport(0.6))
    });
}

fn place_of_the_cursor(workspace: &Workspace, cx: &App) -> Option<(ProjectPath, u32)> {
    let editor = workspace.active_item(cx)?.act_as::<Editor>(cx)?;
    let editor = editor.read(cx);
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)?;
    let buffer = buffer.read(cx);
    let row = anchor.to_point(&buffer.text_snapshot()).row;
    Some((buffer.project_path(cx)?, row))
}

fn switch_to_the_other_list(
    picker: &mut Picker<RecentPlacesDelegate>,
    window: &mut Window,
    cx: &mut Context<Picker<RecentPlacesDelegate>>,
) {
    picker.delegate.only_edited = !picker.delegate.only_edited;
    picker.refresh(window, cx);
}

struct Match {
    /// Its place in the list that is shown.
    at: usize,
    marks: Marks,
}

struct RecentPlacesDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    picker: WeakEntity<Picker<Self>>,
    window: AnyWindowHandle,
    reading: Shared<Task<Arc<Lists>>>,
    /// `None` until they are read.
    lists: Option<Arc<Lists>>,
    only_edited: bool,
    /// Where the cursor is. It may be in the list, but nobody opens the list to stay there.
    here: Option<(ProjectPath, u32)>,
    /// The query and the list the matches are from.
    asked: Option<(String, bool)>,
    matches: Vec<Match>,
    selected: usize,
    /// Files that are closed, opened again to show a place of theirs; `None` for one that cannot
    /// be opened.
    opened_for_the_preview: HashMap<ProjectPath, Option<Entity<Buffer>>>,
    opening: RefCell<Task<()>>,
}

impl RecentPlacesDelegate {
    fn places(&self) -> &[Listed] {
        match &self.lists {
            Some(lists) if self.only_edited => &lists.edited,
            Some(lists) => &lists.all,
            None => &[],
        }
    }

    fn chosen(&self) -> Option<&Listed> {
        self.places().get(self.matches.get(self.selected)?.at)
    }

    fn find(&mut self, query: String) {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let matches: Vec<Match> = self
            .places()
            .iter()
            .enumerate()
            .filter_map(|(at, place)| {
                Some(Match {
                    at,
                    marks: place.marks(&words)?,
                })
            })
            .collect();
        let asked = Some((query, self.only_edited));
        if self.asked != asked {
            self.asked = asked;
            self.selected = matches
                .iter()
                .position(|found| {
                    let place = self.places().get(found.at);
                    let here = self.here.as_ref();
                    !place
                        .zip(here)
                        .is_some_and(|(place, (path, row))| place.is_near(path, *row))
                })
                .unwrap_or(0);
        }
        self.matches = matches;
    }

    fn open_for_the_preview(&self, path: ProjectPath, cx: &App) -> Task<()> {
        let project = self.project.clone();
        let picker = self.picker.clone();
        let window = self.window;
        cx.spawn(async move |cx| {
            let buffer = project
                .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
                .await
                .log_err();
            window
                .update(cx, |_, window, cx| {
                    picker.update(cx, |picker, cx| {
                        picker.delegate.opened_for_the_preview.insert(path, buffer);
                        picker.refresh(window, cx);
                    })
                })
                .and_then(|updated| updated)
                .log_err();
        })
    }
}

impl PickerDelegate for RecentPlacesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "recent places"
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

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Find a recent place by its file or by its text…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        let text = match &self.lists {
            None => "Looking up the places…",
            Some(_) if !self.places().is_empty() => "No matches",
            Some(_) if self.only_edited => "Nothing has been edited yet.",
            Some(_) => "No places yet: where you go and what you edit is listed here.",
        };
        Some(text.into())
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if self.lists.is_some() {
            self.find(query);
            return Task::ready(());
        }
        let reading = self.reading.clone();
        cx.spawn_in(window, async move |picker, cx| {
            let lists = reading.await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.lists = Some(lists);
                    picker.delegate.find(query);
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(place) = self.chosen().cloned() else {
            return;
        };
        let workspace = self.workspace.clone();
        let has_its_folder = self
            .project
            .read(cx)
            .worktree_for_id(place.path.worktree_id, cx)
            .is_some();
        cx.spawn_in(window, async move |_, cx| {
            let (left, opening) = workspace.update_in(cx, |workspace, window, cx| {
                let left = workspace.active_item(cx).map(|item| item.item_id());
                let opening = match place.absolute.clone().filter(|_| !has_its_folder) {
                    Some(absolute) => {
                        let options = OpenOptions {
                            visible: Some(OpenVisible::None),
                            ..Default::default()
                        };
                        workspace.open_abs_path(absolute, options, window, cx)
                    }
                    None => workspace.open_path(place.path.clone(), None, true, window, cx),
                };
                (left, opening)
            })?;
            let item = opening.await?;
            workspace.update_in(cx, |_, window, cx| {
                let Some(editor) = item.act_as::<Editor>(cx) else {
                    return;
                };
                let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
                    return;
                };
                let point = place.point_in(&buffer, cx);
                editor.update(cx, |editor, cx| match left == Some(item.item_id()) {
                    true => editor.go_to_singleton_buffer_point(point, window, cx),
                    // Leaving the other tab was noted, and where the cursor stood in this one
                    // is not a place anybody has just been to.
                    false => editor.go_to_singleton_buffer_point_silently(point, window, cx),
                });
            })
        })
        .detach_and_prompt_err("Failed to go to this place", window, cx, |_, _, _| None);
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn searchbar_trailer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let picker = cx.entity();
        Some(
            div()
                .debug_selector(|| "RECENT-PLACES-ONLY-EDITED".to_string())
                .child(
                    Button::new("recent-places-only-edited", "Only Edited")
                        .label_size(LabelSize::Small)
                        .toggle_state(self.only_edited)
                        .selected_style(ButtonStyle::Filled)
                        .style(ButtonStyle::Outlined)
                        .tooltip(|_, cx| {
                            Tooltip::for_action("Leave Only the Edited Places", &Show, cx)
                        })
                        .on_click(move |_, window, cx| {
                            picker.update(cx, |picker, cx| {
                                switch_to_the_other_list(picker, window, cx)
                            });
                        }),
                )
                .into_any_element(),
        )
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        let place = self.chosen()?;
        let open = place.open.as_ref().and_then(|(buffer, _)| buffer.upgrade());
        let buffer = match open {
            Some(buffer) => buffer,
            None => match self.opened_for_the_preview.get(&place.path) {
                Some(Some(buffer)) => buffer.clone(),
                Some(None) => {
                    let mut message = HighlightedTextBuilder::default();
                    message.push_plain("This file cannot be opened");
                    return Some(PreviewUpdate::message(message.build()));
                }
                None => {
                    *self.opening.borrow_mut() = self.open_for_the_preview(place.path.clone(), cx);
                    return None;
                }
            },
        };
        let row = place.point_in(&buffer, cx).row;
        let snapshot = buffer.read(cx).text_snapshot();
        let start = Point::new(row, 0);
        let end = snapshot.clip_point(Point::new(row + 1, 0), Bias::Left);
        let offset = snapshot.point_to_offset(start);
        let location = MatchLocation {
            anchor_range: snapshot.anchor_before(start)..snapshot.anchor_before(end),
            range: offset..offset,
        };
        Some(PreviewUpdate::from_buffer(buffer, location))
    }

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let Match { at: place, marks } = self.matches.get(at)?;
        let place = self.places().get(*place)?;
        let label = |text: &SharedString, marks: &[Range<usize>]| {
            let marked = text
                .char_indices()
                .map(|(index, _)| index)
                .filter(|index| marks.iter().any(|range| range.contains(index)))
                .collect();
            HighlightedLabel::new(text.clone(), marked).size(LabelSize::Small)
        };
        let mark = HighlightStyle {
            background_color: Some(cx.theme().colors().text_accent.alpha(0.3)),
            ..Default::default()
        };
        let syntax = cx.theme().syntax();
        let colors = place
            .line
            .colors
            .iter()
            .filter_map(|(range, color)| Some((range.clone(), *syntax.get(*color)?)));
        let marked = marks.text.iter().map(|range| (range.clone(), mark));
        let code = StyledText::new(place.line.text.clone()).with_default_highlights(
            &ui::utils::buffer_text_style(cx),
            gpui::combine_highlights(marked, colors),
        );
        let (icon, tooltip) = match place.edited {
            true => (IconName::Pencil, "Edited here"),
            false => (IconName::Eye, "Been here"),
        };
        Some(
            ListItem::new(("recent-place", at))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    div()
                        .id(("recent-place-kind", at))
                        .tooltip(Tooltip::text(tooltip))
                        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted)),
                )
                .child(
                    v_flex()
                        .debug_selector(move || format!("RECENT-PLACE-{at}"))
                        .w_full()
                        .min_w_0()
                        .child(div().w_full().min_w_0().truncate().text_sm().child(code))
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .max_w_full()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .child(label(&place.name, &marks.name).truncate()),
                                        )
                                        .child(
                                            Label::new(format!(":{}", place.point.row + 1))
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        ),
                                )
                                .when(!place.line.symbol.is_empty(), |row| {
                                    row.child(
                                        div().min_w_0().child(
                                            label(&place.line.symbol, &marks.symbol)
                                                .color(Color::Muted)
                                                .truncate(),
                                        ),
                                    )
                                })
                                .when(!place.directory.is_empty(), |row| {
                                    row.child(
                                        div().min_w_0().child(
                                            label(&place.directory, &marks.directory)
                                                .color(Color::Muted)
                                                .truncate(),
                                        ),
                                    )
                                }),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use picker::PreviewSource;
    use project::FakeFs;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    const KEY: &str = "ctrl-alt-7";

    struct Opened {
        workspace: Entity<Workspace>,
        project: Entity<Project>,
    }

    /// A function that takes `rows` lines and one more for the last brace.
    fn a_function(name: &str, rows: usize) -> String {
        let mut text = format!("fn {name}() {{\n");
        for row in 1..rows {
            text.push_str(&format!("    let {name}_{row} = {row};\n"));
        }
        text.push_str("}\n");
        text
    }

    /// A project of two files with one function each, which take so many lines.
    async fn a_project(
        shelf_rows: usize,
        lamp_rows: usize,
        cx: &mut TestAppContext,
    ) -> (Opened, VisualTestContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            crate::init(cx);
            let keys = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("the shipped keymap loads");
            cx.bind_keys(keys);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work"),
            serde_json::json!({
                "shelf.rs": a_function("shelf", shelf_rows),
                "lamp.rs": a_function("lamp", lamp_rows),
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/work").as_ref()], cx).await;
        project.update(cx, |project, cx| {
            project.languages().set_theme(cx.theme().clone());
            project.languages().add(language::rust_lang());
        });
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the window is open");
        let cx = VisualTestContext::from_window(window.into(), cx);
        (Opened { workspace, project }, cx)
    }

    impl Opened {
        async fn open(&self, name: &str, cx: &mut VisualTestContext) -> Entity<Editor> {
            let path = Path::new(path!("/work")).join(name);
            let item = self
                .workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(path, OpenOptions::default(), window, cx)
                })
                .await
                .expect("the file opens");
            cx.run_until_parked();
            item.downcast::<Editor>().expect("in an editor")
        }

        fn picker(&self, cx: &VisualTestContext) -> Option<Entity<Picker<RecentPlacesDelegate>>> {
            self.workspace
                .read_with(cx, |workspace, cx| workspace.active_modal(cx))
        }

        /// The files and the lines of the rows that are shown, as the reader counts the lines.
        fn rows(&self, cx: &VisualTestContext) -> Vec<(String, u32)> {
            let picker = self.picker(cx).expect("the list is open");
            picker.read_with(cx, |picker, _| {
                let places = picker.delegate.places();
                picker
                    .delegate
                    .matches
                    .iter()
                    .map(|found| {
                        let place = &places[found.at];
                        (place.name.to_string(), place.point.row + 1)
                    })
                    .collect()
            })
        }

        fn cursor(&self, cx: &mut VisualTestContext) -> (String, u32) {
            let (path, row) = self
                .workspace
                .read_with(cx, |workspace, cx| place_of_the_cursor(workspace, cx))
                .expect("the cursor is in a file");
            (path.path.as_unix_str().to_string(), row + 1)
        }
    }

    fn row(name: &str, line: u32) -> (String, u32) {
        (name.to_string(), line)
    }

    fn press(keys: &str, cx: &mut VisualTestContext) {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn enter_goes_back_to_where_the_cursor_was_last(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 5, cx).await;
        opened.open("shelf.rs", &mut cx).await;
        press("ctrl-end", &mut cx);
        opened.open("lamp.rs", &mut cx).await;
        press(KEY, &mut cx);
        assert_eq!(
            opened.rows(&cx),
            [row("shelf.rs", 62), row("shelf.rs", 1)],
            "the newest place is the first, and the one of the cursor is not a place yet"
        );
        press("down enter", &mut cx);
        assert_eq!(opened.cursor(&mut cx), row("shelf.rs", 1));
        assert!(opened.picker(&cx).is_none());

        press(KEY, &mut cx);
        press("enter", &mut cx);
        assert_eq!(
            opened.cursor(&mut cx),
            row("lamp.rs", 1),
            "the list was left with the cursor in the other file"
        );
    }

    #[gpui::test]
    async fn the_same_key_and_the_switch_leave_only_what_was_edited(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 5, cx).await;
        opened.open("shelf.rs", &mut cx).await;
        press("down down", &mut cx);
        cx.simulate_input("x");
        press("ctrl-end", &mut cx);
        opened.open("lamp.rs", &mut cx).await;

        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx), [row("shelf.rs", 62), row("shelf.rs", 3)]);
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx), [row("shelf.rs", 3)]);
        let switch = cx
            .debug_bounds("RECENT-PLACES-ONLY-EDITED")
            .expect("the switch is drawn")
            .center();
        cx.simulate_click(switch, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(opened.rows(&cx).len(), 2, "a click brings the others back");
        press(KEY, &mut cx);
        press("enter", &mut cx);
        assert_eq!(opened.cursor(&mut cx), row("shelf.rs", 3));
    }

    #[gpui::test]
    async fn neighbours_are_one_place_that_moves_with_the_text(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 5, cx).await;
        let shelf = opened.open("shelf.rs", &mut cx).await;
        press("down down", &mut cx);
        cx.simulate_input("x");
        press("down down down", &mut cx);
        cx.simulate_input("y");
        for _ in 0..20 {
            press("down", &mut cx);
        }
        cx.simulate_input("z");
        opened.open("lamp.rs", &mut cx).await;
        press(KEY, &mut cx);
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx), [row("shelf.rs", 26), row("shelf.rs", 6)]);
        press("escape", &mut cx);

        shelf.update(&mut cx, |shelf, cx| {
            let buffer = shelf.buffer().read(cx).as_singleton().expect("one file");
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// one\n// two\n")], None, cx)
            });
        });
        press(KEY, &mut cx);
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx), [row("shelf.rs", 28), row("shelf.rs", 8)]);
    }

    #[gpui::test]
    async fn a_place_is_there_after_its_tab_is_closed(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 5, cx).await;
        opened.open("lamp.rs", &mut cx).await;
        let shelf = opened.open("shelf.rs", &mut cx).await.downgrade();
        press("ctrl-end up up", &mut cx);
        press("ctrl-w", &mut cx);
        // Work that was put off for a while holds the editor until its time comes.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(600));
        cx.run_until_parked();
        assert!(shelf.upgrade().is_none(), "nothing keeps the closed file");

        press(KEY, &mut cx);
        assert_eq!(
            opened.rows(&cx),
            [row("shelf.rs", 60), row("shelf.rs", 1), row("lamp.rs", 1)]
        );
        let picker = opened.picker(&cx).expect("the list is open");
        picker.read_with(&cx, |picker, _| {
            let place = picker.delegate.chosen().expect("a place is chosen");
            assert_eq!(place.line.text.as_ref(), "let shelf_59 = 59;");
        });

        cx.dispatch_action(picker::SetPreviewRight);
        cx.run_until_parked();
        picker.read_with(&cx, |picker, cx| {
            let update = picker
                .delegate
                .try_get_preview_data_for_match(cx)
                .expect("the closed file was opened for the preview");
            assert!(matches!(update.source, PreviewSource::Buffer(_)));
            assert!(
                update
                    .match_location
                    .is_some_and(|location| location.range.start > 0),
                "the preview is of the place and not of the beginning of the file"
            );
        });
        cx.dispatch_action(picker::SetPreviewHidden);
        cx.run_until_parked();

        press("enter", &mut cx);
        assert_eq!(opened.cursor(&mut cx), row("shelf.rs", 60));

        press("ctrl-home", &mut cx);
        press("enter enter", &mut cx);
        opened.open("lamp.rs", &mut cx).await;
        press(KEY, &mut cx);
        assert!(
            opened.rows(&cx).contains(&row("shelf.rs", 62)),
            "a file that is open again moves its places: {:?}",
            opened.rows(&cx)
        );
    }

    #[gpui::test]
    async fn typing_filters_by_the_file_and_by_the_text_of_the_line(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 40, cx).await;
        opened.open("shelf.rs", &mut cx).await;
        press("ctrl-end up up", &mut cx);
        opened.open("lamp.rs", &mut cx).await;
        press("ctrl-end up up", &mut cx);
        opened.open("shelf.rs", &mut cx).await;
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx).len(), 4);

        cx.simulate_input("LAMP.rs");
        cx.run_until_parked();
        assert_eq!(opened.rows(&cx), [row("lamp.rs", 40), row("lamp.rs", 1)]);
        press("ctrl-a", &mut cx);
        cx.simulate_input("lamp 39;");
        cx.run_until_parked();
        assert_eq!(opened.rows(&cx), [row("lamp.rs", 40)]);
        press("enter", &mut cx);
        assert_eq!(opened.cursor(&mut cx), row("lamp.rs", 40));
    }

    #[gpui::test]
    async fn a_row_shows_the_code_in_its_colors_and_the_symbol_around_it(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(60, 5, cx).await;
        opened.open("shelf.rs", &mut cx).await;
        press("ctrl-end up up", &mut cx);
        opened.open("lamp.rs", &mut cx).await;
        press(KEY, &mut cx);
        let picker = opened.picker(&cx).expect("the list is open");
        picker.read_with(&cx, |picker, cx| {
            let place = picker.delegate.chosen().expect("a place is chosen");
            assert_eq!(place.line.text.as_ref(), "let shelf_59 = 59;");
            assert_eq!(place.line.symbol.as_ref(), "fn shelf");
            let keyword = place.line.colors.first().expect("the line has colors");
            assert_eq!(keyword.0, 0..3);
            assert!(cx.theme().syntax().get(keyword.1).is_some());
        });
        let list = cx.debug_bounds("RECENT-PLACE-0").expect("a row is drawn");
        let next = cx.debug_bounds("RECENT-PLACE-1").expect("and the next one");
        assert_eq!(list.size.height, next.size.height);
        assert!(list.bottom() <= next.top());
    }

    #[gpui::test]
    async fn the_lists_have_an_end(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_project(2000, 5, cx).await;
        opened.open("lamp.rs", &mut cx).await;
        press("ctrl-end", &mut cx);
        let shelf = opened.open("shelf.rs", &mut cx).await;
        for page in 1..60 {
            shelf.update_in(&mut cx, |shelf, window, cx| {
                shelf.go_to_singleton_buffer_point(Point::new(page * 30, 0), window, cx);
            });
        }
        press(KEY, &mut cx);
        let rows = opened.rows(&cx);
        assert_eq!(rows.len(), MOST_VISITED_IN_ONE_FILE + 1, "{rows:?}");
        assert_eq!(rows.last().map(|(name, _)| name.as_str()), Some("lamp.rs"));
        press("escape", &mut cx);

        for page in 1..60 {
            shelf.update_in(&mut cx, |shelf, window, cx| {
                shelf.go_to_singleton_buffer_point(Point::new(page * 30, 0), window, cx);
                shelf.handle_input("x", window, cx);
            });
        }
        cx.run_until_parked();
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx).len(), MOST_PLACES);
        press(KEY, &mut cx);
        assert_eq!(opened.rows(&cx).len(), MOST_PLACES);
        opened.project.read_with(&cx, |project, cx| {
            let places = cx.global::<PlacesOfProjects>().0.values().next();
            let places = places.expect("the project has places").read(cx);
            assert_eq!(places.edited.len(), MOST_PLACES);
            assert!(places.visited.len() <= MOST_PLACES);
            assert_eq!(project.visible_worktrees(cx).count(), 1);
        });
    }

    #[test]
    fn a_word_is_found_whatever_its_case() {
        for (text, word, range) in [
            ("take_Stock", "stock", Some(5..10)),
            ("take_stock", "stack", None),
            ("Привет", "вет", Some(6..12)),
            ("aab", "ab", Some(1..3)),
            ("", "a", None),
        ] {
            assert_eq!(position_of(text, word), range, "{word} in {text}");
        }
    }
}
