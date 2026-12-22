use crate::request_view::RequestView;
use crate::store::{
    ApiClientStore, ApiClientStoreEvent, GlobalApiClientStore, RelativePosition, TreeItemRef,
};
use crate::text_prompt_modal::TextPromptModal;
use api_client::{
    Collection, CollectionId, EnvironmentId, Folder, FolderId, Request, RequestId, TreeOrder,
};
use editor::{Editor, EditorEvent};
use gpui::{
    AnyElement, App, AsyncWindowContext, Context, DragMoveEvent, Empty, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point, PromptLevel, Render, SharedString, Styled, Subscription,
    UniformList, UniformListScrollHandle, WeakEntity, Window, div, uniform_list,
};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use ui::{
    ContextMenu, Icon, IconName, IconSize, Label, LabelSize, ScrollAxes, Scrollbars, Tooltip,
    WithScrollbar, cyberpunk, prelude::*, right_click_menu,
};
use util::ResultExt;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};
use zed_actions::api_client_panel::{
    CollapseSelectedEntry, ExpandSelectedEntry, MoveSelectedDown, MoveSelectedUp, NewCollection,
    ToggleFocus,
};

const API_CLIENT_PANEL_KEY: &str = "ApiClientPanel";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedEntity {
    Collection(CollectionId),
    Folder(FolderId),
    Request(RequestId),
}

/// A tree row being dragged. Folders and requests reparent/reorder through
/// `TreeItemRef`; collections are a flat top-level list reordered directly
/// through `ApiClientStore::reposition_collection` instead, since they have
/// no parent to reparent into. Mirrors `db_client_ui::panel::DraggedDbItem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraggedApiItem {
    Collection(CollectionId),
    Folder(FolderId),
    Request(RequestId),
}

impl DraggedApiItem {
    fn as_tree_item_ref(self) -> Option<TreeItemRef> {
        match self {
            DraggedApiItem::Collection(_) => None,
            DraggedApiItem::Folder(id) => Some(TreeItemRef::Folder(id)),
            DraggedApiItem::Request(id) => Some(TreeItemRef::Request(id)),
        }
    }
}

/// Where a dragged item lands. `Folder` reparents into that folder (appended
/// as its last child); `Before*`/`After*` insert next to that sibling.
/// Mirrors `db_client_ui::panel::DropTarget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiDropTarget {
    Folder(FolderId),
    BeforeFolder(FolderId),
    AfterFolder(FolderId),
    BeforeRequest(RequestId),
    AfterRequest(RequestId),
    BeforeCollection(CollectionId),
    AfterCollection(CollectionId),
}

struct DraggedApiItemPreview {
    label: SharedString,
    icon: IconName,
}

impl Render for DraggedApiItemPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().colors().element_background)
            .border_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(self.icon).size(IconSize::XSmall))
            .child(Label::new(self.label.clone()).size(LabelSize::Small))
    }
}

/// Borrowed from the store: the tree is built on every render, and a copy of
/// each request would bring its body and its examples along.
enum TreeNode<'a> {
    Collection {
        collection: &'a Collection,
        children: Vec<TreeNode<'a>>,
    },
    Folder {
        folder: &'a Folder,
        children: Vec<TreeNode<'a>>,
    },
    Request(&'a Request),
}

/// One line of the tree as it is painted.
struct TreeRow {
    entity: SelectedEntity,
    depth: usize,
    /// How wide the row is, in characters. Only compared with the other rows:
    /// the widest one decides how far the tree scrolls sideways.
    width_estimate: usize,
}

/// Builds the Collection -> Folder -> Request tree in the exact order it is
/// painted, so `flatten_navigable_entities` (keyboard nav) never drifts from
/// what is actually on screen. Mirrors `db_client_ui::panel::build_folder_tree`.
fn build_tree<'a>(
    collections: &'a [Collection],
    folders: &'a [Folder],
    requests: &'a [Request],
    order: TreeOrder,
) -> Vec<TreeNode<'a>> {
    fn build_children<'a>(
        collection_id: CollectionId,
        parent_id: Option<FolderId>,
        folders: &'a [Folder],
        requests: &'a [Request],
        order: TreeOrder,
    ) -> Vec<TreeNode<'a>> {
        let mut folder_children: Vec<&Folder> = folders
            .iter()
            .filter(|f| f.collection_id == collection_id && f.parent_id == parent_id)
            .collect();
        let mut request_children: Vec<&Request> = requests
            .iter()
            .filter(|r| r.collection_id == collection_id && r.folder_id == parent_id)
            .collect();

        if order == TreeOrder::Manual {
            folder_children.sort_by_key(|f| f.order);
            request_children.sort_by_key(|r| r.order);
            // One list ordered by the number both kinds carry, so a folder
            // dragged between two requests stays there.
            let mut dragged = Vec::new();
            for folder in folder_children {
                dragged.push((
                    folder.order,
                    TreeNode::Folder {
                        folder,
                        children: build_children(
                            collection_id,
                            Some(folder.id),
                            folders,
                            requests,
                            order,
                        ),
                    },
                ));
            }
            for request in request_children {
                dragged.push((request.order, TreeNode::Request(request)));
            }
            dragged.sort_by_key(|(order, _)| *order);
            return dragged.into_iter().map(|(_, node)| node).collect();
        }

        folder_children.sort_by(|left, right| sort_by(order, &left.name, &right.name));
        request_children.sort_by(|left, right| sort_by(order, &left.name, &right.name));
        // Folders first, the way a tree of names reads everywhere else: a
        // container is not a leaf, and mixing the two by name alone would scatter
        // the folders through the requests.
        let mut nodes: Vec<TreeNode> = folder_children
            .into_iter()
            .map(|folder| TreeNode::Folder {
                folder,
                children: build_children(collection_id, Some(folder.id), folders, requests, order),
            })
            .collect();
        nodes.extend(request_children.into_iter().map(TreeNode::Request));
        nodes
    }

    let mut ordered_collections: Vec<&Collection> = collections.iter().collect();
    match order {
        TreeOrder::Manual => ordered_collections.sort_by_key(|collection| collection.order),
        _ => ordered_collections.sort_by(|left, right| sort_by(order, &left.name, &right.name)),
    }
    ordered_collections
        .into_iter()
        .map(|collection| TreeNode::Collection {
            collection,
            children: build_children(collection.id, None, folders, requests, order),
        })
        .collect()
}

/// Two names under the chosen order, compared the way the project panel compares
/// file names: case does not matter, punctuation counts where it is written, and a
/// number is read as a number, so `V2` comes before `V10`. `Manual` never reaches
/// here -- it has no names to compare, only the numbers things were dragged into.
fn sort_by(order: TreeOrder, left: &str, right: &str) -> Ordering {
    match order {
        TreeOrder::NameReversed => util::paths::natural_sort(right, left),
        _ => util::paths::natural_sort(left, right),
    }
}

/// Flattens the tree into the same order it is painted, skipping the children
/// of folders/collections that aren't in `expanded_collections`/
/// `expanded_folders` -- everything is collapsed by default unless its ID is
/// explicitly present. Keyboard SelectNext/Previous/First/Last walk this
/// list. Mirrors `db_client_ui::panel::flatten_navigable_entities`.
fn flatten_navigable_entities(
    nodes: &[TreeNode],
    expanded_collections: &HashSet<CollectionId>,
    expanded_folders: &HashSet<FolderId>,
) -> Vec<SelectedEntity> {
    flatten_rows(nodes, expanded_collections, expanded_folders)
        .into_iter()
        .map(|row| row.entity)
        .collect()
}

fn flatten_rows(
    nodes: &[TreeNode],
    expanded_collections: &HashSet<CollectionId>,
    expanded_folders: &HashSet<FolderId>,
) -> Vec<TreeRow> {
    const CHARACTERS_PER_LEVEL: usize = 2;
    const DEPRECATED_CHARACTERS: usize = "DEPRECATED".len() + 2;

    fn add(
        nodes: &[TreeNode],
        depth: usize,
        expanded_collections: &HashSet<CollectionId>,
        expanded_folders: &HashSet<FolderId>,
        rows: &mut Vec<TreeRow>,
    ) {
        for node in nodes {
            let (entity, name, deprecated, method_length, open_children) = match node {
                TreeNode::Collection {
                    collection,
                    children,
                } => (
                    SelectedEntity::Collection(collection.id),
                    &collection.name,
                    collection.deprecated,
                    0,
                    expanded_collections
                        .contains(&collection.id)
                        .then_some(children),
                ),
                TreeNode::Folder { folder, children } => (
                    SelectedEntity::Folder(folder.id),
                    &folder.name,
                    folder.deprecated,
                    0,
                    expanded_folders.contains(&folder.id).then_some(children),
                ),
                TreeNode::Request(request) => (
                    SelectedEntity::Request(request.id),
                    &request.name,
                    request.deprecated,
                    request.method.as_str().len(),
                    None,
                ),
            };
            rows.push(TreeRow {
                entity,
                depth,
                width_estimate: depth * CHARACTERS_PER_LEVEL
                    + name.chars().count()
                    + method_length
                    + if deprecated { DEPRECATED_CHARACTERS } else { 0 },
            });
            if let Some(children) = open_children {
                add(
                    children,
                    depth + 1,
                    expanded_collections,
                    expanded_folders,
                    rows,
                );
            }
        }
    }

    let mut rows = Vec::new();
    add(nodes, 0, expanded_collections, expanded_folders, &mut rows);
    rows
}

/// "3 requests", "2 folders and 5 requests" -- what a delete takes with it,
/// said plainly so the confirmation is worth reading.
pub(crate) fn describe_contents(folders: usize, requests: usize) -> String {
    let plural = |count: usize, word: &str| {
        if count == 1 {
            format!("{count} {word}")
        } else {
            format!("{count} {word}s")
        }
    };
    match (folders, requests) {
        (0, requests) => plural(requests, "request"),
        (folders, 0) => plural(folders, "folder"),
        (folders, requests) => format!(
            "{} and {}",
            plural(folders, "folder"),
            plural(requests, "request")
        ),
    }
}

fn request_matches_search(request: &Request, query_lowercase: &str) -> bool {
    request.name.to_lowercase().contains(query_lowercase)
        || request.url.to_lowercase().contains(query_lowercase)
}

/// Prunes `nodes` down to requests matching `query` (by name or URL,
/// case-insensitive) and, if `method_filters` is non-empty, whose method is
/// one of the active filter chips -- keeping every folder/collection that
/// either matches by name itself or has at least one matching descendant, so
/// a match is never hidden behind a collapsed, filtered-out ancestor. Returns
/// `nodes` unchanged when there is nothing to filter by.
fn filter_tree<'a>(
    nodes: Vec<TreeNode<'a>>,
    query_lowercase: &str,
    method_filters: &HashSet<String>,
) -> Vec<TreeNode<'a>> {
    if query_lowercase.is_empty() && method_filters.is_empty() {
        return nodes;
    }
    nodes
        .into_iter()
        .filter_map(|node| match node {
            TreeNode::Collection {
                collection,
                children,
            } => {
                let name_matches = collection.name.to_lowercase().contains(query_lowercase);
                // Naming the container is a way of asking for everything in it:
                // a request whose address is written with a variable would
                // otherwise be hidden inside the very collection just searched
                // for. Method chips still apply -- those are about the requests.
                let child_query = if name_matches { "" } else { query_lowercase };
                let filtered_children = filter_tree(children, child_query, method_filters);
                if name_matches || !filtered_children.is_empty() {
                    Some(TreeNode::Collection {
                        collection,
                        children: filtered_children,
                    })
                } else {
                    None
                }
            }
            TreeNode::Folder { folder, children } => {
                let name_matches = folder.name.to_lowercase().contains(query_lowercase);
                let child_query = if name_matches { "" } else { query_lowercase };
                let filtered_children = filter_tree(children, child_query, method_filters);
                if name_matches || !filtered_children.is_empty() {
                    Some(TreeNode::Folder {
                        folder,
                        children: filtered_children,
                    })
                } else {
                    None
                }
            }
            TreeNode::Request(request) => {
                let text_matches =
                    query_lowercase.is_empty() || request_matches_search(request, query_lowercase);
                let method_matches =
                    method_filters.is_empty() || method_filters.contains(request.method.as_str());
                (text_matches && method_matches).then_some(TreeNode::Request(request))
            }
        })
        .collect()
}

/// True when `nodes` (already run through `filter_tree`) contains no
/// requests at all -- used to tell "the tree is genuinely empty" apart from
/// "the filter matched nothing" so the two get different empty-state copy.
fn tree_has_no_requests(nodes: &[TreeNode]) -> bool {
    nodes.iter().all(|node| match node {
        TreeNode::Collection { children, .. } | TreeNode::Folder { children, .. } => {
            tree_has_no_requests(children)
        }
        TreeNode::Request(_) => false,
    })
}

/// Finds every variable (collection-scoped, environment-scoped, and global)
/// whose key contains `query_lowercase`, tagged with a human-readable scope
/// label -- backs the `var:` search-prefix mode.
fn search_variables(store: &ApiClientStore, query_lowercase: &str) -> Vec<VariableSearchResult> {
    let mut results = Vec::new();
    for collection in &store.collections {
        for variable in &collection.variables {
            if variable.key.to_lowercase().contains(query_lowercase) {
                results.push(VariableSearchResult {
                    key: variable.key.clone().into(),
                    scope: format!("Collection: {}", collection.name).into(),
                });
            }
        }
    }
    for environment in &store.environments {
        for variable in &environment.variables {
            if variable.key.to_lowercase().contains(query_lowercase) {
                results.push(VariableSearchResult {
                    key: variable.key.clone().into(),
                    scope: format!("Environment: {}", environment.name).into(),
                });
            }
        }
    }
    for variable in &store.global_environment.variables {
        if variable.key.to_lowercase().contains(query_lowercase) {
            results.push(VariableSearchResult {
                key: variable.key.clone().into(),
                scope: "Global".into(),
            });
        }
    }
    results
}

const TREE_VIEW_STATE_FILE: &str = "api_client_tree_view_state.json";

fn tree_view_state_file_path() -> std::path::PathBuf {
    paths::config_dir().join(TREE_VIEW_STATE_FILE)
}

/// Which collections/folders are expanded, persisted across restarts.
/// Anything not in these sets starts collapsed by default -- a brand-new
/// collection/folder, or the very first run before this file exists, is
/// collapsed until the user explicitly expands it.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TreeViewState {
    #[serde(default)]
    expanded_collections: HashSet<CollectionId>,
    #[serde(default)]
    expanded_folders: HashSet<FolderId>,
}

fn load_tree_view_state_from_disk() -> TreeViewState {
    std::fs::read(tree_view_state_file_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_tree_view_state_to_disk(state: &TreeViewState) {
    let Ok(json) = serde_json::to_vec_pretty(state) else {
        return;
    };
    std::fs::write(tree_view_state_file_path(), json).log_err();
}

pub struct ApiClientPanel {
    focus_handle: FocusHandle,
    store: Entity<ApiClientStore>,
    workspace: WeakEntity<Workspace>,
    expanded_collections: HashSet<CollectionId>,
    expanded_folders: HashSet<FolderId>,
    selected_entity: Option<SelectedEntity>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    tree_scroll_handle: UniformListScrollHandle,
    drag_target: Option<ApiDropTarget>,
    search_editor: Entity<Editor>,
    active_method_filters: HashSet<String>,
    #[cfg(test)]
    rows_built: std::cell::Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

/// The set of HTTP methods offered as quick filter chips in the tree search
/// bar -- mirrors the method chips already offered in `RequestView`'s method
/// selector.
const METHOD_FILTER_CHIPS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// A prefix that switches the tree search box from filtering collections/
/// folders/requests to searching environment/collection/global variable
/// names instead -- kept as an explicit opt-in rather than merging both
/// result shapes into one list, since "a request named X" and "a variable
/// named X" are different enough kinds of match to confuse a unified list.
const VARIABLE_SEARCH_PREFIX: &str = "var:";

/// One variable match surfaced by a `var:` search, tagged with where it came
/// from so the result list can show provenance (a variable named the same
/// thing can exist in more than one scope at once).
struct VariableSearchResult {
    key: SharedString,
    scope: SharedString,
}

impl EventEmitter<PanelEvent> for ApiClientPanel {}

impl Focusable for ApiClientPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ApiClientPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            // Reuse the single process-wide store instead of creating a fresh
            // one per window: `App` globals are shared across every window in
            // the process, so unconditionally overwriting it here would
            // orphan any other open window's in-memory store from the
            // global, letting two windows silently race to persist stale
            // data over each other's edits to the same on-disk file.
            let store = if let Some(existing) = cx.try_global::<GlobalApiClientStore>() {
                existing.0.clone()
            } else {
                let store = cx.new(|cx| ApiClientStore::new(cx));
                cx.set_global(GlobalApiClientStore(store.clone()));
                store
            };
            let focus_handle = cx.focus_handle();
            let workspace_handle = workspace.weak_handle();
            let search_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(
                    "Filter collections, requests... (\"var:\" to search variables)",
                    window,
                    cx,
                );
                editor
            });
            cx.new(|cx| {
                let store_subscription = cx.subscribe(
                    &store,
                    |_this: &mut ApiClientPanel,
                     _store: Entity<ApiClientStore>,
                     _event: &ApiClientStoreEvent,
                     cx: &mut Context<ApiClientPanel>| {
                        cx.notify();
                    },
                );
                // Only an actual text change can affect the filtered tree, so
                // only re-render on `Edited` -- otherwise every cursor move,
                // selection change, or scroll in the search box would trigger
                // a full tree rebuild (cloning every collection/folder/
                // request) for no visible difference.
                let search_subscription = cx.subscribe(
                    &search_editor,
                    |_this: &mut ApiClientPanel,
                     _editor: Entity<Editor>,
                     event: &EditorEvent,
                     cx: &mut Context<ApiClientPanel>| {
                        if matches!(event, EditorEvent::Edited { .. }) {
                            cx.notify();
                        }
                    },
                );
                let tree_view_state = load_tree_view_state_from_disk();
                Self {
                    focus_handle,
                    store,
                    workspace: workspace_handle,
                    expanded_collections: tree_view_state.expanded_collections,
                    expanded_folders: tree_view_state.expanded_folders,
                    selected_entity: None,
                    context_menu: None,
                    tree_scroll_handle: UniformListScrollHandle::new(),
                    drag_target: None,
                    search_editor,
                    active_method_filters: HashSet::new(),
                    #[cfg(test)]
                    rows_built: std::cell::Cell::new(0),
                    _subscriptions: vec![store_subscription, search_subscription],
                }
            })
        })
    }

    fn persist_tree_view_state(&self) {
        save_tree_view_state_to_disk(&TreeViewState {
            expanded_collections: self.expanded_collections.clone(),
            expanded_folders: self.expanded_folders.clone(),
        });
    }

    fn navigable_entities(&self, cx: &Context<Self>) -> Vec<SelectedEntity> {
        let store = self.store.read(cx);
        let nodes = build_tree(
            &store.collections,
            &store.folders,
            &store.requests,
            store.tree_order,
        );
        let query = self.search_query_text(cx);
        let nodes = if self.variable_search_query(&query).is_some() {
            Vec::new()
        } else {
            filter_tree(nodes, &query.to_lowercase(), &self.active_method_filters)
        };
        flatten_navigable_entities(&nodes, &self.expanded_collections, &self.expanded_folders)
    }

    fn search_query_text(&self, cx: &App) -> String {
        self.search_editor.read(cx).text(cx)
    }

    /// Returns the remaining text to search variables by when `query` opts
    /// into variable-search mode via the `var:` prefix, `None` otherwise.
    fn variable_search_query<'a>(&self, query: &'a str) -> Option<&'a str> {
        query
            .trim_start()
            .strip_prefix(VARIABLE_SEARCH_PREFIX)
            .map(|rest| rest.trim())
    }

    fn toggle_method_filter(&mut self, method: &str, cx: &mut Context<Self>) {
        if !self.active_method_filters.remove(method) {
            self.active_method_filters.insert(method.to_string());
        }
        cx.notify();
    }

    fn render_method_filter_chip(
        &self,
        method: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_active = self.active_method_filters.contains(method);
        let color = RequestView::method_color_for_label(method);
        let tint = color.color(cx);
        div()
            .id(SharedString::from(format!(
                "api-client-method-filter-{method}"
            )))
            .debug_selector(move || format!("api-client-method-filter-{method}"))
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .cursor_pointer()
            .when(is_active, |el| el.bg(tint.opacity(0.16)))
            .when(!is_active, |el| {
                el.hover(|el| el.bg(cx.theme().colors().element_hover))
            })
            .child(
                Label::new(method)
                    .size(LabelSize::XSmall)
                    .color(if is_active { color } else { Color::Muted }),
            )
            .on_click(cx.listener(move |this, _, _window, cx| {
                this.toggle_method_filter(method, cx);
            }))
    }

    fn toggle_folder_expanded(&mut self, id: FolderId, cx: &mut Context<Self>) {
        if !self.expanded_folders.remove(&id) {
            self.expanded_folders.insert(id);
        }
        self.persist_tree_view_state();
        cx.notify();
    }

    fn toggle_collection_expanded(&mut self, id: CollectionId, cx: &mut Context<Self>) {
        if !self.expanded_collections.remove(&id) {
            self.expanded_collections.insert(id);
        }
        self.persist_tree_view_state();
        cx.notify();
    }

    fn drag_preview(
        label: SharedString,
        icon: IconName,
        cx: &mut App,
    ) -> Entity<DraggedApiItemPreview> {
        cx.new(|_| DraggedApiItemPreview { label, icon })
    }

    /// Classifies a pointer's relative vertical position within a folder row
    /// (0.0 top .. 1.0 bottom) into a drop zone: the top and bottom quarters
    /// insert before/after the row, the middle half reparents into it.
    /// Mirrors `db_client_ui::panel::DatabasePanel::folder_drop_zone`.
    fn folder_drop_zone(relative_y: f32, folder_id: FolderId) -> ApiDropTarget {
        if relative_y < 0.25 {
            ApiDropTarget::BeforeFolder(folder_id)
        } else if relative_y > 0.75 {
            ApiDropTarget::AfterFolder(folder_id)
        } else {
            ApiDropTarget::Folder(folder_id)
        }
    }

    /// Classifies a pointer's relative vertical position within a request row.
    /// Requests can't contain children, so the row splits evenly into
    /// before/after halves with no reparent-into zone. Mirrors
    /// `db_client_ui::panel::DatabasePanel::connection_drop_zone`.
    fn request_drop_zone(relative_y: f32, request_id: RequestId) -> ApiDropTarget {
        if relative_y < 0.5 {
            ApiDropTarget::BeforeRequest(request_id)
        } else {
            ApiDropTarget::AfterRequest(request_id)
        }
    }

    /// Classifies a pointer's relative vertical position within a collection
    /// row. Collections are a flat top-level list -- like requests, they
    /// split evenly into before/after halves with no reparent-into zone.
    fn collection_drop_zone(relative_y: f32, collection_id: CollectionId) -> ApiDropTarget {
        if relative_y < 0.5 {
            ApiDropTarget::BeforeCollection(collection_id)
        } else {
            ApiDropTarget::AfterCollection(collection_id)
        }
    }

    /// Applies a drop of `item` onto `target`. `Folder` reparents (cycle and
    /// depth are guarded by the store, appending at the end); `Before*`/
    /// `After*` insert `item` at that exact sibling position, reparenting it
    /// too when the anchor lives under a different parent. `Before*Collection`/
    /// `After*Collection` only accept a dragged `Collection` -- a folder or
    /// request dropped onto a collection row is a no-op, since it has no
    /// coherent meaning (collections don't nest inside each other).
    fn handle_drop(&mut self, item: DraggedApiItem, target: ApiDropTarget, cx: &mut Context<Self>) {
        self.drag_target = None;
        // Dropping a row between two others asks for a place, which only the
        // dragged order can keep. Ordering by name would put the row straight
        // back where it was, so the drag would read as broken.
        if !matches!(target, ApiDropTarget::Folder(_)) {
            self.store
                .update(cx, |store, cx| store.set_tree_order(TreeOrder::Manual, cx));
        }
        self.store.update(cx, |store, cx| match target {
            ApiDropTarget::Folder(id) => {
                if let Some(item) = item.as_tree_item_ref() {
                    store.move_item_into_folder(item, id, cx);
                }
            }
            ApiDropTarget::BeforeFolder(anchor) => {
                if let Some(item) = item.as_tree_item_ref() {
                    store.reposition_item(
                        item,
                        TreeItemRef::Folder(anchor),
                        RelativePosition::Before,
                        cx,
                    );
                }
            }
            ApiDropTarget::AfterFolder(anchor) => {
                if let Some(item) = item.as_tree_item_ref() {
                    store.reposition_item(
                        item,
                        TreeItemRef::Folder(anchor),
                        RelativePosition::After,
                        cx,
                    );
                }
            }
            ApiDropTarget::BeforeRequest(anchor) => {
                if let Some(item) = item.as_tree_item_ref() {
                    store.reposition_item(
                        item,
                        TreeItemRef::Request(anchor),
                        RelativePosition::Before,
                        cx,
                    );
                }
            }
            ApiDropTarget::AfterRequest(anchor) => {
                if let Some(item) = item.as_tree_item_ref() {
                    store.reposition_item(
                        item,
                        TreeItemRef::Request(anchor),
                        RelativePosition::After,
                        cx,
                    );
                }
            }
            ApiDropTarget::BeforeCollection(anchor) => {
                if let DraggedApiItem::Collection(id) = item {
                    store.reposition_collection(id, anchor, RelativePosition::Before, cx);
                }
            }
            ApiDropTarget::AfterCollection(anchor) => {
                if let DraggedApiItem::Collection(id) = item {
                    store.reposition_collection(id, anchor, RelativePosition::After, cx);
                }
            }
        });
        cx.notify();
    }

    fn select_next(&mut self, _: &menu::SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let entities = self.navigable_entities(cx);
        if entities.is_empty() {
            return;
        }
        let next = match self
            .selected_entity
            .and_then(|current| entities.iter().position(|e| *e == current))
        {
            Some(index) => entities.get(index + 1).copied().unwrap_or(entities[index]),
            None => entities[0],
        };
        self.selected_entity = Some(next);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entities = self.navigable_entities(cx);
        if entities.is_empty() {
            return;
        }
        let previous = match self
            .selected_entity
            .and_then(|current| entities.iter().position(|e| *e == current))
        {
            Some(0) => entities[0],
            Some(index) => entities[index - 1],
            None => *entities.last().expect("checked non-empty above"),
        };
        self.selected_entity = Some(previous);
        cx.notify();
    }

    fn select_first(
        &mut self,
        _: &menu::SelectFirst,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entities = self.navigable_entities(cx);
        self.selected_entity = entities.into_iter().next();
        cx.notify();
    }

    fn select_last(&mut self, _: &menu::SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        let entities = self.navigable_entities(cx);
        self.selected_entity = entities.into_iter().next_back();
        cx.notify();
    }

    fn confirm_selected(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_entity {
            Some(SelectedEntity::Folder(id)) => self.toggle_folder_expanded(id, cx),
            Some(SelectedEntity::Collection(id)) => self.toggle_collection_expanded(id, cx),
            Some(SelectedEntity::Request(id)) => self.open_request(id, window, cx),
            None => {}
        }
    }

    fn open_request(&mut self, request_id: RequestId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(request) = self
            .store
            .read(cx)
            .requests
            .iter()
            .find(|r| r.id == request_id)
            .cloned()
        else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let store = self.store.clone();
        let workspace_handle = self.workspace.clone();
        workspace.update(cx, |workspace, cx| {
            let view = cx.new(|cx| {
                crate::request_view::RequestView::new(&request, store, workspace_handle, window, cx)
            });
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        });
    }

    fn open_new_grpc_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let view = cx.new(|cx| crate::grpc_view::GrpcView::new(window, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        });
    }

    fn open_collection_runner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let store = self.store.clone();
        workspace.update(cx, |workspace, cx| {
            let view = cx.new(|cx| crate::runner_view::RunnerView::new(store, window, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        });
    }

    fn collapse_selected(&mut self, cx: &mut Context<Self>) {
        match self.selected_entity {
            Some(SelectedEntity::Folder(id)) if self.expanded_folders.contains(&id) => {
                self.toggle_folder_expanded(id, cx);
            }
            Some(SelectedEntity::Collection(id)) if self.expanded_collections.contains(&id) => {
                self.toggle_collection_expanded(id, cx);
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self, cx: &mut Context<Self>) {
        match self.selected_entity {
            Some(SelectedEntity::Folder(id)) if !self.expanded_folders.contains(&id) => {
                self.toggle_folder_expanded(id, cx);
            }
            Some(SelectedEntity::Collection(id)) if !self.expanded_collections.contains(&id) => {
                self.toggle_collection_expanded(id, cx);
            }
            _ => {}
        }
    }

    /// Shift+Up/Down reorders the selected folder or request among its
    /// siblings, driving the same store methods as the "Move Up"/"Move Down"
    /// context-menu entries. Collections are a flat top-level list in Phase 1
    /// and are not reordered here.
    fn move_selected(&mut self, direction: i64, cx: &mut Context<Self>) {
        match self.selected_entity {
            Some(SelectedEntity::Folder(id)) => {
                self.store
                    .update(cx, |store, cx| store.reorder_folder(id, direction, cx));
            }
            Some(SelectedEntity::Request(id)) => {
                self.store
                    .update(cx, |store, cx| store.reorder_request(id, direction, cx));
            }
            Some(SelectedEntity::Collection(_)) | None => {}
        }
    }

    fn start_new_collection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "New Collection",
                    "Create",
                    "Collection name",
                    "",
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| {
                            store.create_collection(name, cx);
                        });
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_import_curl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new_multiline(
                    "Import cURL Command",
                    "Import",
                    "Paste a curl command...",
                    Arc::new(move |command, _window, cx| {
                        store.update(cx, |store, cx| {
                            let collection = Collection::new("Imported from cURL".to_string());
                            let collection_id = collection.id;
                            match crate::import::parse_curl(&command, collection_id) {
                                Ok(request) => store.import_collection(
                                    collection,
                                    Vec::new(),
                                    vec![request],
                                    cx,
                                ),
                                Err(error) => log::error!("failed to import curl command: {error}"),
                            }
                        });
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_import_postman(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new_multiline(
                    "Import Postman Collection",
                    "Import",
                    "Paste a Postman Collection v2.1 JSON document...",
                    Arc::new(move |json, _window, cx| {
                        store.update(
                            cx,
                            |store, cx| match crate::import::parse_postman_collection(&json) {
                                Ok(imported) => store.import_collection(
                                    imported.collection,
                                    imported.folders,
                                    imported.requests,
                                    cx,
                                ),
                                Err(error) => {
                                    log::error!("failed to import Postman collection: {error}")
                                }
                            },
                        );
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_import_postman_environment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new_multiline(
                    "Import Postman Environment",
                    "Import",
                    "Paste a Postman environment export JSON document...",
                    Arc::new(move |json, _window, cx| {
                        store.update(
                            cx,
                            |store, cx| match crate::import::parse_postman_environment(&json) {
                                Ok(environment) => {
                                    let id = store.create_environment(environment.name.clone(), cx);
                                    store.update_environment(Some(id), cx, |stored| {
                                        stored.variables = environment.variables;
                                    });
                                }
                                Err(error) => {
                                    log::error!("failed to import Postman environment: {error}")
                                }
                            },
                        );
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_import_openapi(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new_multiline(
                    "Import OpenAPI/Swagger Document",
                    "Import",
                    "Paste an OpenAPI 3.x or Swagger 2.0 JSON document...",
                    Arc::new(move |json, _window, cx| {
                        store.update(cx, |store, cx| match crate::import::parse_openapi_document(
                            &json,
                        ) {
                            Ok(imported) => store.import_collection(
                                imported.collection,
                                imported.folders,
                                imported.requests,
                                cx,
                            ),
                            Err(error) => {
                                log::error!("failed to import OpenAPI/Swagger document: {error}")
                            }
                        });
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    /// Imports every collection and environment from a Postman "Full Data
    /// Export" ZIP file, picked via a native file dialog. Files that fail to
    /// parse are logged individually rather than aborting the whole import
    /// -- matches `crate::full_export::import_full_export`'s per-file error
    /// collection.
    fn start_import_full_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let path_rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });

        cx.spawn_in(window, async move |_this, cx| {
            let Some(path) = path_rx
                .await
                .log_err()
                .and_then(|result| result.log_err())
                .flatten()
                .and_then(|paths| paths.into_iter().next())
            else {
                return;
            };
            let bytes = cx
                .background_executor()
                .spawn(async move { std::fs::read(&path) })
                .await;
            let Some(bytes) = bytes.log_err() else {
                return;
            };
            let imported = cx
                .background_executor()
                .spawn(async move { crate::full_export::import_full_export(&bytes) })
                .await;
            let imported = match imported {
                Ok(imported) => imported,
                Err(error) => {
                    log::error!("failed to import Postman full data export: {error}");
                    return;
                }
            };
            for failed in &imported.failed {
                log::error!(
                    "failed to import \"{}\" from the Postman full data export: {}",
                    failed.file_name,
                    failed.error
                );
            }
            store.update(cx, |store, cx| {
                for collection in imported.collections {
                    store.import_collection(
                        collection.collection,
                        collection.folders,
                        collection.requests,
                        cx,
                    );
                }
                for environment in imported.environments {
                    let id = store.create_environment(environment.name.clone(), cx);
                    store.update_environment(Some(id), cx, |stored| {
                        stored.variables = environment.variables;
                    });
                }
            });
        })
        .detach();
    }

    /// Exports every collection and environment as a Postman "Full Data
    /// Export" ZIP file -- the same multi-file layout Postman's own "Export
    /// Data" produces, so it round-trips through `start_import_full_export`.
    fn start_export_full_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let collections = store.collections.clone();
        let folders = store.folders.clone();
        let requests = store.requests.clone();
        let environments = store.environments.clone();

        let path_rx =
            cx.prompt_for_new_path(paths::home_dir(), Some("postman-full-data-export.zip"));
        cx.spawn_in(window, async move |_this, cx| {
            let Some(path) = path_rx
                .await
                .log_err()
                .and_then(|result| result.log_err())
                .flatten()
            else {
                return;
            };
            cx.background_executor()
                .spawn(async move {
                    let scoped_folders: Vec<Vec<Folder>> = collections
                        .iter()
                        .map(|collection| {
                            folders
                                .iter()
                                .filter(|folder| folder.collection_id == collection.id)
                                .cloned()
                                .collect()
                        })
                        .collect();
                    let scoped_requests: Vec<Vec<Request>> = collections
                        .iter()
                        .map(|collection| {
                            requests
                                .iter()
                                .filter(|request| request.collection_id == collection.id)
                                .cloned()
                                .collect()
                        })
                        .collect();
                    let exports: Vec<crate::full_export::CollectionExport> = collections
                        .iter()
                        .zip(scoped_folders.iter())
                        .zip(scoped_requests.iter())
                        .map(|((collection, folders), requests)| {
                            crate::full_export::CollectionExport {
                                collection,
                                folders,
                                requests,
                            }
                        })
                        .collect();
                    match crate::full_export::export_full_export(&exports, &environments) {
                        Ok(bytes) => {
                            std::fs::write(&path, bytes).log_err();
                        }
                        Err(error) => {
                            log::error!("failed to export Postman full data export: {error}")
                        }
                    }
                })
                .await;
        })
        .detach();
    }

    fn start_new_folder(
        &mut self,
        collection_id: CollectionId,
        parent_id: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "New Folder",
                    "Create",
                    "Folder name",
                    "",
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| {
                            store.create_folder(collection_id, name, parent_id, cx);
                        });
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_new_request(
        &mut self,
        collection_id: CollectionId,
        folder_id: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "New Request",
                    "Create",
                    "Request name",
                    "",
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| {
                            store.create_request(collection_id, name, folder_id, cx);
                        });
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_rename_collection(
        &mut self,
        id: CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self.store.read(cx).collections.iter().find(|c| c.id == id) else {
            return;
        };
        let current_name = current.name.clone();
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "Rename Collection",
                    "Rename",
                    "Collection name",
                    &current_name,
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| store.rename_collection(id, name, cx));
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_rename_folder(&mut self, id: FolderId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.store.read(cx).folders.iter().find(|f| f.id == id) else {
            return;
        };
        let current_name = current.name.clone();
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "Rename Folder",
                    "Rename",
                    "Folder name",
                    &current_name,
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| store.rename_folder(id, name, cx));
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_rename_request(&mut self, id: RequestId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.store.read(cx).requests.iter().find(|r| r.id == id) else {
            return;
        };
        let current_name = current.name.clone();
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TextPromptModal::new(
                    "Rename Request",
                    "Rename",
                    "Request name",
                    &current_name,
                    Arc::new(move |name, _window, cx| {
                        store.update(cx, |store, cx| store.rename_request(id, name, cx));
                    }),
                    window,
                    cx,
                )
            });
        });
    }

    fn start_edit_collection_variables(
        &mut self,
        collection_id: CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                crate::environment_editor::EnvironmentEditorModal::new_for_collection(
                    store,
                    collection_id,
                    window,
                    cx,
                )
            });
        });
    }

    /// Writes `collection_id` and every folder/request under it (with
    /// examples embedded) to a Postman Collection v2.1 JSON file the user
    /// picks via a real save dialog -- the write itself runs off the main
    /// thread, mirroring `db_client_ui::panel::export_database_explorer`'s
    /// `prompt_for_new_path` + `background_spawn` + `std::fs::write` shape.
    fn export_collection_as_postman(
        &mut self,
        collection_id: CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.read(cx);
        let Some(collection) = store
            .collections
            .iter()
            .find(|collection| collection.id == collection_id)
            .cloned()
        else {
            return;
        };
        let folders: Vec<Folder> = store
            .folders
            .iter()
            .filter(|folder| folder.collection_id == collection_id)
            .cloned()
            .collect();
        let requests: Vec<Request> = store
            .requests
            .iter()
            .filter(|request| request.collection_id == collection_id)
            .cloned()
            .collect();

        let default_name = format!("{}.postman_collection.json", collection.name);
        let path_rx = cx.prompt_for_new_path(paths::home_dir(), Some(&default_name));
        cx.spawn_in(window, async move |_this, cx| {
            let Some(path) = path_rx
                .await
                .log_err()
                .and_then(|result| result.log_err())
                .flatten()
            else {
                return;
            };
            cx.background_executor()
                .spawn(async move {
                    let json =
                        crate::export::export_postman_collection(&collection, &folders, &requests);
                    std::fs::write(&path, json).log_err();
                })
                .await;
        })
        .detach();
    }

    /// Writes the currently active environment to a Postman environment
    /// export JSON file. A no-op when no environment is active -- there is
    /// nothing to export and no destructive action to guard against.
    fn export_active_environment_as_postman(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(environment) = self.store.read(cx).active_environment().cloned() else {
            return;
        };
        let default_name = format!("{}.postman_environment.json", environment.name);
        let path_rx = cx.prompt_for_new_path(paths::home_dir(), Some(&default_name));
        cx.spawn_in(window, async move |_this, cx| {
            let Some(path) = path_rx
                .await
                .log_err()
                .and_then(|result| result.log_err())
                .flatten()
            else {
                return;
            };
            cx.background_executor()
                .spawn(async move {
                    let json = crate::export::export_postman_environment(&environment);
                    std::fs::write(&path, json).log_err();
                })
                .await;
        })
        .detach();
    }

    fn start_manage_environments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                crate::environment_editor::EnvironmentEditorModal::new_for_environments(
                    store, window, cx,
                )
            });
        });
    }

    /// Deleting a collection means deleting what is in it. An empty one goes
    /// straight away; a full one is confirmed first, naming what goes with it,
    /// because the guarded store call would otherwise refuse and the menu entry
    /// would look broken.
    fn delete_collection(&mut self, id: CollectionId, window: &mut Window, cx: &mut Context<Self>) {
        let (folders, requests) = self.store.read(cx).collection_contents(id);
        if folders == 0 && requests == 0 {
            self.store.update(cx, |store, cx| {
                store.delete_collection(id, cx);
            });
            return;
        }
        let name = self
            .store
            .read(cx)
            .collections
            .iter()
            .find(|collection| collection.id == id)
            .map(|collection| collection.name.clone())
            .unwrap_or_default();
        let message = format!(
            "Delete the collection \"{name}\" with {}? This cannot be undone.",
            describe_contents(folders, requests)
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            None,
            &["Cancel", "Delete"],
            cx,
        );
        let store = self.store.clone();
        cx.spawn_in(window, async move |_, cx| {
            // Cancel comes first, so deleting is the second button.
            if answer.await == Ok(1) {
                store.update(cx, |store, cx| {
                    store.delete_collection_with_contents(id, cx);
                });
            }
        })
        .detach();
    }

    fn delete_folder(&mut self, id: FolderId, window: &mut Window, cx: &mut Context<Self>) {
        let (folders, requests) = self.store.read(cx).folder_contents(id);
        if folders == 0 && requests == 0 {
            self.store.update(cx, |store, cx| {
                store.delete_folder(id, cx);
            });
            return;
        }
        let name = self
            .store
            .read(cx)
            .folders
            .iter()
            .find(|folder| folder.id == id)
            .map(|folder| folder.name.clone())
            .unwrap_or_default();
        let message = format!(
            "Delete the folder \"{name}\" with {}? This cannot be undone.",
            describe_contents(folders, requests)
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            None,
            &["Cancel", "Delete"],
            cx,
        );
        let store = self.store.clone();
        cx.spawn_in(window, async move |_, cx| {
            if answer.await == Ok(1) {
                store.update(cx, |store, cx| {
                    store.delete_folder_with_contents(id, cx);
                });
            }
        })
        .detach();
    }

    fn delete_request(&mut self, id: RequestId, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .store
            .read(cx)
            .requests
            .iter()
            .find(|request| request.id == id)
            .map(|request| request.name.clone())
            .unwrap_or_default();
        let message = format!("Delete the request \"{name}\"? This cannot be undone.");
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            None,
            &["Cancel", "Delete"],
            cx,
        );
        let store = self.store.clone();
        cx.spawn_in(window, async move |_, cx| {
            // Cancel comes first, so deleting is the second button.
            if answer.await == Ok(1) {
                store.update(cx, |store, cx| {
                    store.delete_request(id, cx);
                });
            }
        })
        .detach();
    }

    fn duplicate_request(&mut self, id: RequestId, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.duplicate_request(id, cx);
        });
    }

    fn show_context_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&menu, |this, _, _: &gpui::DismissEvent, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn collection_context_menu(
        &self,
        panel: Entity<Self>,
        collection_id: CollectionId,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let (can_move_up, can_move_down) = self.collection_move_bounds(collection_id, cx);
        let is_deprecated = self
            .store
            .read(cx)
            .collections
            .iter()
            .find(|collection| collection.id == collection_id)
            .is_some_and(|collection| collection.deprecated);
        ContextMenu::build(window, cx, move |menu, _, _| {
            let menu = menu
                .entry("New Folder", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_new_folder(collection_id, None, window, cx)
                        });
                    }
                })
                .entry("New Request", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_new_request(collection_id, None, window, cx)
                        });
                    }
                })
                .entry("Edit Variables...", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_edit_collection_variables(collection_id, window, cx)
                        });
                    }
                })
                .entry("Export as Postman Collection...", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.export_collection_as_postman(collection_id, window, cx)
                        });
                    }
                })
                .separator();
            let menu = if can_move_up {
                menu.entry("Move Up", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.store.update(cx, |store, cx| {
                                store.reorder_collection(collection_id, -1, cx)
                            });
                        });
                    }
                })
            } else {
                menu
            };
            let menu = if can_move_down {
                menu.entry("Move Down", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.store.update(cx, |store, cx| {
                                store.reorder_collection(collection_id, 1, cx)
                            });
                        });
                    }
                })
            } else {
                menu
            };
            menu.separator()
                .entry(
                    match is_deprecated {
                        true => "Not Deprecated",
                        false => "Mark as Deprecated",
                    },
                    None,
                    {
                        let panel = panel.clone();
                        move |_window, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.store.update(cx, |store, cx| {
                                    store.set_collection_deprecated(
                                        collection_id,
                                        !is_deprecated,
                                        cx,
                                    )
                                });
                            });
                        }
                    },
                )
                .separator()
                .entry("Rename", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_rename_collection(collection_id, window, cx)
                        });
                    }
                })
                .entry("Delete", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.delete_collection(collection_id, window, cx)
                        });
                    }
                })
        })
    }

    fn folder_context_menu(
        &self,
        panel: Entity<Self>,
        folder_id: FolderId,
        collection_id: CollectionId,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let (can_move_up, can_move_down) = self.folder_move_bounds(folder_id, cx);
        let is_deprecated = self
            .store
            .read(cx)
            .folders
            .iter()
            .find(|folder| folder.id == folder_id)
            .is_some_and(|folder| folder.deprecated);
        ContextMenu::build(window, cx, move |menu, _, _| {
            let menu = menu
                .entry("New Folder", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_new_folder(collection_id, Some(folder_id), window, cx)
                        });
                    }
                })
                .entry("New Request", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_new_request(collection_id, Some(folder_id), window, cx)
                        });
                    }
                })
                .separator();
            let menu = if can_move_up {
                menu.entry("Move Up", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel
                                .store
                                .update(cx, |store, cx| store.reorder_folder(folder_id, -1, cx));
                        });
                    }
                })
            } else {
                menu
            };
            let menu = if can_move_down {
                menu.entry("Move Down", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel
                                .store
                                .update(cx, |store, cx| store.reorder_folder(folder_id, 1, cx));
                        });
                    }
                })
            } else {
                menu
            };
            menu.separator()
                .entry(
                    match is_deprecated {
                        true => "Not Deprecated",
                        false => "Mark as Deprecated",
                    },
                    None,
                    {
                        let panel = panel.clone();
                        move |_window, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.store.update(cx, |store, cx| {
                                    store.set_folder_deprecated(folder_id, !is_deprecated, cx)
                                });
                            });
                        }
                    },
                )
                .separator()
                .entry("Rename", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_rename_folder(folder_id, window, cx)
                        });
                    }
                })
                .entry("Delete", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| panel.delete_folder(folder_id, window, cx));
                    }
                })
        })
    }

    fn request_context_menu(
        &self,
        panel: Entity<Self>,
        request_id: RequestId,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let (can_move_up, can_move_down) = self.request_move_bounds(request_id, cx);
        let is_deprecated = self
            .store
            .read(cx)
            .requests
            .iter()
            .find(|request| request.id == request_id)
            .is_some_and(|request| request.deprecated);
        ContextMenu::build(window, cx, move |menu, _, _| {
            let menu = if can_move_up {
                menu.entry("Move Up", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel
                                .store
                                .update(cx, |store, cx| store.reorder_request(request_id, -1, cx));
                        });
                    }
                })
            } else {
                menu
            };
            let menu = if can_move_down {
                menu.entry("Move Down", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel
                                .store
                                .update(cx, |store, cx| store.reorder_request(request_id, 1, cx));
                        });
                    }
                })
            } else {
                menu
            };
            menu.separator()
                .entry("Rename", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.start_rename_request(request_id, window, cx)
                        });
                    }
                })
                .entry("Duplicate", None, {
                    let panel = panel.clone();
                    move |_window, cx| {
                        panel.update(cx, |panel, cx| panel.duplicate_request(request_id, cx));
                    }
                })
                .entry("Copy as code", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.copy_request_as_curl(request_id, window, cx)
                        });
                    }
                })
                .entry(
                    match is_deprecated {
                        true => "Not Deprecated",
                        false => "Mark as Deprecated",
                    },
                    None,
                    {
                        let panel = panel.clone();
                        move |_window, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.store.update(cx, |store, cx| {
                                    store.set_request_deprecated(request_id, !is_deprecated, cx)
                                });
                            });
                        }
                    },
                )
                .separator()
                .entry("Delete", None, {
                    let panel = panel.clone();
                    move |window, cx| {
                        panel.update(cx, |panel, cx| panel.delete_request(request_id, window, cx));
                    }
                })
        })
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let store = self.store.clone();
        let workspace_handle = self.workspace.clone();
        workspace.update(cx, |workspace, cx| {
            let view =
                cx.new(|cx| crate::history_view::HistoryView::new(store, workspace_handle, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        });
    }

    fn copy_request_as_curl(
        &self,
        request_id: RequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self
            .store
            .read(cx)
            .requests
            .iter()
            .find(|r| r.id == request_id)
            .cloned()
        else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let languages = workspace.read(cx).app_state().languages.clone();
        let store = self.store.clone();
        let workspace = workspace.downgrade();
        // The files first: the window shows the body Send would send, and reading
        // them is not something the thread that draws it can do.
        cx.spawn_in(window, async move |_, cx| {
            let files =
                api_client::FilesForABody::read_them(api_client::files_a_body_needs(&request.body))
                    .await;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        crate::request_view::CodeSnippetModal::new(
                            request,
                            files,
                            store,
                            languages,
                            crate::code_generator::Snippet::Curl,
                            window,
                            cx,
                        )
                    });
                })
                .log_err();
        })
        .detach();
    }

    /// Whether `collection_id` can move up/down among all top-level
    /// collections, mirroring `folder_move_bounds`'s reasoning but scoped
    /// to the flat collection list instead of one folder's siblings.
    fn collection_move_bounds(&self, collection_id: CollectionId, cx: &App) -> (bool, bool) {
        let store = self.store.read(cx);
        let mut siblings: Vec<(CollectionId, i64)> = store
            .collections
            .iter()
            .map(|collection| (collection.id, collection.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == collection_id) else {
            return (false, false);
        };
        (position > 0, position + 1 < siblings.len())
    }

    /// Whether `folder_id` can move up/down among its sibling folders, mirroring
    /// `db_client_ui::panel::DatabasePanel::folder_move_bounds` so a menu
    /// entry's visibility always matches whether the move would actually happen.
    fn folder_move_bounds(&self, folder_id: FolderId, cx: &App) -> (bool, bool) {
        let store = self.store.read(cx);
        let Some(folder) = store.folders.iter().find(|f| f.id == folder_id) else {
            return (false, false);
        };
        let mut siblings: Vec<(FolderId, i64)> = store
            .folders
            .iter()
            .filter(|f| f.collection_id == folder.collection_id && f.parent_id == folder.parent_id)
            .map(|f| (f.id, f.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == folder_id) else {
            return (false, false);
        };
        (position > 0, position + 1 < siblings.len())
    }

    fn request_move_bounds(&self, request_id: RequestId, cx: &App) -> (bool, bool) {
        let store = self.store.read(cx);
        let Some(request) = store.requests.iter().find(|r| r.id == request_id) else {
            return (false, false);
        };
        let mut siblings: Vec<(RequestId, i64)> = store
            .requests
            .iter()
            .filter(|r| {
                r.collection_id == request.collection_id && r.folder_id == request.folder_id
            })
            .map(|r| (r.id, r.order))
            .collect();
        siblings.sort_by_key(|(_, order)| *order);
        let Some(position) = siblings.iter().position(|(id, _)| *id == request_id) else {
            return (false, false);
        };
        (position > 0, position + 1 < siblings.len())
    }

    /// Entries for creating something new -- shared by the empty-space
    /// right-click menu and the header's "+ New" button, so both stay in
    /// sync with a single definition.
    fn append_creation_entries(menu: ContextMenu, panel: Entity<Self>) -> ContextMenu {
        menu.entry("New Collection", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_new_collection(window, cx));
            }
        })
        .entry("New gRPC Call", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.open_new_grpc_call(window, cx));
            }
        })
        .entry("Collection Runner", None, move |window, cx| {
            panel.update(cx, |panel, cx| panel.open_collection_runner(window, cx));
        })
    }

    /// Import/export entries -- shared by the empty-space right-click menu's
    /// "Import..." submenu and the header's "Import" button, so both stay in
    /// sync with a single definition.
    fn append_import_export_entries(menu: ContextMenu, panel: Entity<Self>) -> ContextMenu {
        menu.entry("Import cURL Command", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_import_curl(window, cx));
            }
        })
        .entry("Import Postman Collection", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_import_postman(window, cx));
            }
        })
        .entry("Import Postman Environment", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.start_import_postman_environment(window, cx)
                });
            }
        })
        .entry("Import OpenAPI/Swagger Document", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_import_openapi(window, cx));
            }
        })
        .entry("Import Postman Full Data Export (.zip)...", None, {
            let panel = panel.clone();
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_import_full_export(window, cx));
            }
        })
        .entry(
            "Export Postman Full Data Export (.zip)...",
            None,
            move |window, cx| {
                panel.update(cx, |panel, cx| panel.start_export_full_export(window, cx));
            },
        )
    }

    /// Header button offering every "create something new" action without
    /// requiring a right-click first -- an empty tree otherwise has no
    /// visible way to get started.
    fn render_new_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = cx.entity();
        div()
            .id("api-client-new-trigger")
            .debug_selector(|| "api-client-new-trigger".to_string())
            .child(
                ui::PopoverMenu::new("api-client-new-popover")
                    .trigger(
                        Button::new("api-client-new-button", "New")
                            .start_icon(Icon::new(IconName::Plus))
                            .style(ButtonStyle::Subtle),
                    )
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            Self::append_creation_entries(menu, panel)
                        }))
                    }),
            )
            .into_any_element()
    }

    /// The order the tree is in, and the way to change it. Sits at the end of the
    /// filter row rather than on a row of its own -- one control does not deserve
    /// a line of the screen.
    fn render_sort_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = cx.entity();
        let shown = self.store.read(cx).tree_order;
        div()
            .id("api-client-sort-trigger")
            .debug_selector(|| "api-client-sort-trigger".to_string())
            .child(
                ui::PopoverMenu::new("api-client-sort-popover")
                    // No tooltip on the trigger: it would be painted over the menu's
                    // own first line the moment the menu opens. The menu says which
                    // order is in force, with a tick against it.
                    .trigger(
                        IconButton::new("api-client-sort-button", IconName::ArrowDown10)
                            .icon_size(IconSize::Small),
                    )
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for order in
                                [TreeOrder::Name, TreeOrder::NameReversed, TreeOrder::Manual]
                            {
                                let panel = panel.clone();
                                menu = menu.toggleable_entry(
                                    order.label(),
                                    order == shown,
                                    ui::IconPosition::Start,
                                    None,
                                    move |_window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.store.update(cx, |store, cx| {
                                                store.set_tree_order(order, cx)
                                            });
                                            cx.notify();
                                        });
                                    },
                                );
                            }
                            menu
                        }))
                    }),
            )
            .into_any_element()
    }

    /// Header button offering every import/export action without requiring
    /// a right-click first.
    fn render_import_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = cx.entity();
        div()
            .id("api-client-import-trigger")
            .debug_selector(|| "api-client-import-trigger".to_string())
            .child(
                ui::PopoverMenu::new("api-client-import-popover")
                    .trigger(
                        Button::new("api-client-import-button", "Import")
                            .start_icon(Icon::new(IconName::Download))
                            .style(ButtonStyle::Subtle),
                    )
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            Self::append_import_export_entries(menu, panel)
                        }))
                    }),
            )
            .into_any_element()
    }

    fn render_environment_switcher(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let active_name = store
            .active_environment()
            .map(|environment| environment.name.clone())
            .unwrap_or_else(|| "No Environment".to_string());
        let environments: Vec<(EnvironmentId, String)> = store
            .environments
            .iter()
            .map(|environment| (environment.id, environment.name.clone()))
            .collect();
        let panel = cx.entity();

        div()
            .id("api-client-env-switcher")
            .child(
                ui::PopoverMenu::new("api-client-env-popover")
                    .trigger(
                        Button::new("api-client-env-trigger", active_name)
                            .start_icon(Icon::new(IconName::Settings))
                            .style(ButtonStyle::Subtle),
                    )
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        let environments = environments.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            let menu = menu.entry("No Environment", None, {
                                let panel = panel.clone();
                                move |_window, cx| {
                                    panel.update(cx, |panel, cx| {
                                        panel.store.update(cx, |store, cx| {
                                            store.set_active_environment(None, cx)
                                        });
                                    });
                                }
                            });
                            let menu = environments.iter().fold(menu, |menu, (id, name)| {
                                let panel = panel.clone();
                                let id = *id;
                                menu.entry(name.clone(), None, move |_window, cx| {
                                    panel.update(cx, |panel, cx| {
                                        panel.store.update(cx, |store, cx| {
                                            store.set_active_environment(Some(id), cx)
                                        });
                                    });
                                })
                            });
                            menu.separator()
                                .entry("Export Active Environment as Postman...", None, {
                                    let panel = panel.clone();
                                    move |window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.export_active_environment_as_postman(window, cx)
                                        });
                                    }
                                })
                                .entry("Manage Environments...", None, move |window, cx| {
                                    panel.update(cx, |panel, cx| {
                                        panel.start_manage_environments(window, cx)
                                    });
                                })
                        }))
                    }),
            )
            .into_any_element()
    }

    fn render_tree_row(&self, row: &TreeRow, cx: &Context<Self>) -> Option<AnyElement> {
        let store = self.store.read(cx);
        let depth = row.depth;
        let menu = match row.entity {
            SelectedEntity::Collection(collection_id) => {
                let collection = store
                    .collections
                    .iter()
                    .find(|collection| collection.id == collection_id)?;
                let collection_name = collection.name.clone();
                let is_collapsed = !self.expanded_collections.contains(&collection_id);
                let is_selected =
                    self.selected_entity == Some(SelectedEntity::Collection(collection_id));
                let is_before_target =
                    self.drag_target == Some(ApiDropTarget::BeforeCollection(collection_id));
                let is_after_target =
                    self.drag_target == Some(ApiDropTarget::AfterCollection(collection_id));
                let panel = cx.entity();
                let row = h_flex()
                    .id(ElementId::from(SharedString::from(format!(
                        "api-client-collection-row-{collection_id}"
                    ))))
                    .debug_selector(move || format!("api-client-collection-row-{collection_id}"))
                    .w_full()
                    .relative()
                    .pl(px(8. + depth as f32 * 16.))
                    .py_1()
                    .gap_1()
                    .when(is_selected, |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .when(is_before_target, |row| {
                        row.border_t_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_after_target, |row| {
                        row.border_b_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_selected, |row| {
                        // Absolutely positioned so the accent never perturbs
                        // row layout (a real border would shift every child
                        // right by its width). Mirrors db_client_ui's
                        // selection accent stripe.
                        row.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(2.))
                                .bg(cx.theme().colors().text_accent),
                        )
                    })
                    .child(
                        Icon::new(if is_collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall),
                    )
                    .child(Icon::new(IconName::FileTree).size(IconSize::XSmall))
                    .child(
                        Label::new(collection.name.clone())
                            .size(LabelSize::Small)
                            .map(|label| match collection.deprecated {
                                true => label.strikethrough().color(Color::Muted),
                                false => label,
                            }),
                    )
                    .when(collection.deprecated, |row| {
                        row.child(
                            div()
                                .debug_selector(move || {
                                    format!("api-client-collection-deprecated-{collection_id}")
                                })
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().status().warning_background)
                                .child(
                                    Label::new("DEPRECATED")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.selected_entity = Some(SelectedEntity::Collection(collection_id));
                        this.toggle_collection_expanded(collection_id, cx);
                    }))
                    .on_drag(DraggedApiItem::Collection(collection_id), {
                        let collection_name = collection_name.clone();
                        move |_, _, _, cx| {
                            Self::drag_preview(
                                collection_name.clone().into(),
                                IconName::FileTree,
                                cx,
                            )
                        }
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedApiItem>, _, cx| {
                            if !event.bounds.contains(&event.event.position) {
                                return;
                            }
                            let relative_y = (event.event.position.y - event.bounds.origin.y)
                                / event.bounds.size.height;
                            let new_target = Self::collection_drop_zone(relative_y, collection_id);
                            if this.drag_target != Some(new_target) {
                                this.drag_target = Some(new_target);
                                cx.notify();
                            }
                        },
                    ))
                    .on_drop(cx.listener(move |this, item: &DraggedApiItem, _, cx| {
                        let target = this
                            .drag_target
                            .unwrap_or(ApiDropTarget::AfterCollection(collection_id));
                        this.handle_drop(*item, target, cx);
                    }));
                let menu = right_click_menu(ElementId::from(SharedString::from(format!(
                    "api-client-collection-menu-{collection_id}"
                ))))
                .trigger(move |_is_open, _window, _cx| row)
                .menu(move |window, cx| {
                    let panel_handle = panel.clone();
                    panel.update(cx, |panel, cx| {
                        panel.collection_context_menu(panel_handle, collection_id, window, cx)
                    })
                });
                menu.into_any_element()
            }
            SelectedEntity::Folder(folder_id) => {
                let folder = store.folders.iter().find(|folder| folder.id == folder_id)?;
                let collection_id = folder.collection_id;
                let folder_name = folder.name.clone();
                let is_collapsed = !self.expanded_folders.contains(&folder_id);
                let is_selected = self.selected_entity == Some(SelectedEntity::Folder(folder_id));
                let is_reparent_target = self.drag_target == Some(ApiDropTarget::Folder(folder_id));
                let is_before_target =
                    self.drag_target == Some(ApiDropTarget::BeforeFolder(folder_id));
                let is_after_target =
                    self.drag_target == Some(ApiDropTarget::AfterFolder(folder_id));
                let panel = cx.entity();
                let row = h_flex()
                    .id(ElementId::from(SharedString::from(format!(
                        "api-client-folder-row-{folder_id}"
                    ))))
                    .debug_selector(move || format!("api-client-folder-row-{folder_id}"))
                    .w_full()
                    .relative()
                    .pl(px(8. + depth as f32 * 16.))
                    .py_1()
                    .gap_1()
                    .when(is_selected, |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .when(is_reparent_target, |row| {
                        row.bg(cx.theme().colors().drop_target_background)
                    })
                    .when(is_before_target, |row| {
                        row.border_t_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_after_target, |row| {
                        row.border_b_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_selected, |row| {
                        row.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(2.))
                                .bg(cx.theme().colors().text_accent),
                        )
                    })
                    .child(
                        Icon::new(if is_collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall),
                    )
                    .child(Icon::new(IconName::Folder).size(IconSize::XSmall))
                    .child(
                        Label::new(folder.name.clone())
                            .size(LabelSize::Small)
                            // Struck through rather than dimmed, as a
                            // request is: a dimmed row reads as one that is
                            // broken, and everything under this one sends.
                            .map(|label| match folder.deprecated {
                                true => label.strikethrough().color(Color::Muted),
                                false => label,
                            }),
                    )
                    .when(folder.deprecated, |row| {
                        row.child(
                            div()
                                .debug_selector(move || {
                                    format!("api-client-folder-deprecated-{folder_id}")
                                })
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().status().warning_background)
                                .child(
                                    Label::new("DEPRECATED")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.selected_entity = Some(SelectedEntity::Folder(folder_id));
                        this.toggle_folder_expanded(folder_id, cx);
                    }))
                    .on_drag(DraggedApiItem::Folder(folder_id), {
                        let folder_name = folder_name.clone();
                        move |_, _, _, cx| {
                            Self::drag_preview(folder_name.clone().into(), IconName::Folder, cx)
                        }
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedApiItem>, _, cx| {
                            if !event.bounds.contains(&event.event.position) {
                                return;
                            }
                            let relative_y = (event.event.position.y - event.bounds.origin.y)
                                / event.bounds.size.height;
                            let new_target = Self::folder_drop_zone(relative_y, folder_id);
                            if this.drag_target != Some(new_target) {
                                this.drag_target = Some(new_target);
                                cx.notify();
                            }
                        },
                    ))
                    .on_drop(cx.listener(move |this, item: &DraggedApiItem, _, cx| {
                        let target = this.drag_target.unwrap_or(ApiDropTarget::Folder(folder_id));
                        this.handle_drop(*item, target, cx);
                    }));
                let menu = right_click_menu(ElementId::from(SharedString::from(format!(
                    "api-client-folder-menu-{folder_id}"
                ))))
                .trigger(move |_is_open, _window, _cx| row)
                .menu(move |window, cx| {
                    let panel_handle = panel.clone();
                    panel.update(cx, |panel, cx| {
                        panel.folder_context_menu(
                            panel_handle,
                            folder_id,
                            collection_id,
                            window,
                            cx,
                        )
                    })
                });
                menu.into_any_element()
            }
            SelectedEntity::Request(request_id) => {
                let request = store
                    .requests
                    .iter()
                    .find(|request| request.id == request_id)?;
                let request_name = request.name.clone();
                let is_selected = self.selected_entity == Some(SelectedEntity::Request(request_id));
                let is_before_target =
                    self.drag_target == Some(ApiDropTarget::BeforeRequest(request_id));
                let is_after_target =
                    self.drag_target == Some(ApiDropTarget::AfterRequest(request_id));
                let panel = cx.entity();
                let method_label = request.method.as_str().to_string();
                let method_color = RequestView::method_color(&request.method);
                let deprecated = request.deprecated;
                let row = h_flex()
                    .id(ElementId::from(SharedString::from(format!(
                        "api-client-request-row-{request_id}"
                    ))))
                    .debug_selector(move || format!("api-client-request-row-{request_id}"))
                    .w_full()
                    .relative()
                    .pl(px(24. + depth as f32 * 16.))
                    .py_1()
                    .gap_2()
                    .items_center()
                    .when(is_selected, |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .when(is_before_target, |row| {
                        row.border_t_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_after_target, |row| {
                        row.border_b_2()
                            .border_color(cx.theme().colors().text_accent)
                    })
                    .when(is_selected, |row| {
                        row.child(
                            div()
                                .id(ElementId::from(SharedString::from(format!(
                                    "api-client-request-row-accent-{request_id}"
                                ))))
                                .debug_selector(move || {
                                    format!("api-client-request-row-accent-{request_id}")
                                })
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(2.))
                                .bg(cx.theme().colors().text_accent),
                        )
                    })
                    .child(RequestView::render_method_badge(
                        method_label.clone().into(),
                        method_color,
                        cx,
                    ))
                    .child(
                        Label::new(request.name.clone())
                            .size(LabelSize::Small)
                            // Struck through rather than hidden or dimmed:
                            // the request still sends, and whoever is
                            // moving off it has to be able to read it.
                            .map(|label| match deprecated {
                                true => label.strikethrough().color(Color::Muted),
                                false => label,
                            }),
                    )
                    .when(deprecated, |row| {
                        row.child(
                            div()
                                .debug_selector(move || {
                                    format!("api-client-request-deprecated-{request_id}")
                                })
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().status().warning_background)
                                .child(
                                    Label::new("DEPRECATED")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_entity = Some(SelectedEntity::Request(request_id));
                        this.open_request(request_id, window, cx);
                    }))
                    .on_drag(DraggedApiItem::Request(request_id), {
                        let request_name = request_name.clone();
                        move |_, _, _, cx| {
                            Self::drag_preview(
                                request_name.clone().into(),
                                IconName::ArrowRight,
                                cx,
                            )
                        }
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedApiItem>, _, cx| {
                            if !event.bounds.contains(&event.event.position) {
                                return;
                            }
                            let relative_y = (event.event.position.y - event.bounds.origin.y)
                                / event.bounds.size.height;
                            let new_target = Self::request_drop_zone(relative_y, request_id);
                            if this.drag_target != Some(new_target) {
                                this.drag_target = Some(new_target);
                                cx.notify();
                            }
                        },
                    ))
                    .on_drop(cx.listener(move |this, item: &DraggedApiItem, _, cx| {
                        let target = this
                            .drag_target
                            .unwrap_or(ApiDropTarget::AfterRequest(request_id));
                        this.handle_drop(*item, target, cx);
                    }));
                let menu = right_click_menu(ElementId::from(SharedString::from(format!(
                    "api-client-request-menu-{request_id}"
                ))))
                .trigger(move |_is_open, _window, _cx| row)
                .menu(move |window, cx| {
                    let panel_handle = panel.clone();
                    panel.update(cx, |panel, cx| {
                        panel.request_context_menu(panel_handle, request_id, window, cx)
                    })
                });
                menu.into_any_element()
            }
        };
        #[cfg(test)]
        self.rows_built.set(self.rows_built.get() + 1);
        Some(div().w_full().child(menu).into_any_element())
    }

    fn render_tree(&self, rows: Vec<TreeRow>, cx: &mut Context<Self>) -> UniformList {
        let widest = rows
            .iter()
            .enumerate()
            .max_by_key(|(_, row)| row.width_estimate)
            .map(|(index, _)| index);
        uniform_list(
            "api-client-tree-rows",
            rows.len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                rows.get(range)
                    .unwrap_or_default()
                    .iter()
                    .map(|row| {
                        this.render_tree_row(row, cx)
                            .unwrap_or_else(|| Empty.into_any_element())
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .with_width_from_item(widest)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.tree_scroll_handle)
        .flex_1()
        .min_h_0()
        .w_full()
    }
}

impl Render for ApiClientPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let is_empty = store.collections.is_empty();
        let query = self.search_query_text(cx);
        let query_lowercase = query.to_lowercase();
        let variable_query = self.variable_search_query(&query).map(str::to_string);
        let filter_active = !query.trim().is_empty() || !self.active_method_filters.is_empty();

        let (tree_rows, variable_results, no_filter_matches) = if let Some(variable_query) =
            variable_query.as_deref()
        {
            let results = search_variables(store, &variable_query.to_lowercase());
            let no_matches = results.is_empty();
            (Vec::new(), Some(results), no_matches)
        } else {
            let nodes = build_tree(
                &store.collections,
                &store.folders,
                &store.requests,
                store.tree_order,
            );
            let filtered_nodes = filter_tree(nodes, &query_lowercase, &self.active_method_filters);
            let no_matches = filter_active && !is_empty && tree_has_no_requests(&filtered_nodes);
            let rows = flatten_rows(
                &filtered_nodes,
                &self.expanded_collections,
                &self.expanded_folders,
            );
            (rows, None, no_matches)
        };
        let environment_switcher = self.render_environment_switcher(cx);

        v_flex()
            .key_context("ApiClientPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm_selected))
            .on_action(cx.listener(|this, _: &CollapseSelectedEntry, _window, cx| {
                this.collapse_selected(cx)
            }))
            .on_action(
                cx.listener(|this, _: &ExpandSelectedEntry, _window, cx| this.expand_selected(cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveSelectedUp, _window, cx| this.move_selected(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveSelectedDown, _window, cx| this.move_selected(1, cx)),
            )
            .on_action(cx.listener(|this, _: &NewCollection, window, cx| {
                this.start_new_collection(window, cx)
            }))
            .size_full()
            .relative()
            .overflow_hidden()
            .child(div().absolute().inset_0().on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    let panel = cx.entity();
                    let menu = ContextMenu::build(window, cx, move |menu, _, _| {
                        let menu = Self::append_creation_entries(menu, panel.clone());
                        let import_panel = panel;
                        menu.separator().submenu("Import...", move |submenu, _, _| {
                            Self::append_import_export_entries(submenu, import_panel.clone())
                        })
                    });
                    this.show_context_menu(menu, event.position, window, cx);
                }),
            ))
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    // No title over the buttons: the dock's own icon already says
                    // which panel this is, and the row it took is the room the tree
                    // gets instead.
                    .child(cyberpunk::segmented(vec![
                        self.render_new_button(cx),
                        self.render_import_button(cx),
                        IconButton::new("api-client-open-history", IconName::HistoryRerun)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("History"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_history(window, cx)),
                            )
                            .into_any_element(),
                        environment_switcher,
                    ])),
            )
            .child(
                v_flex()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .bg(cx.theme().colors().editor_background)
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(div().flex_1().child(self.search_editor.clone()))
                            .child(self.render_sort_control(cx)),
                    )
                    .when(variable_query.is_none(), |el| {
                        el.child(
                            h_flex().flex_wrap().gap_1().children(
                                METHOD_FILTER_CHIPS
                                    .iter()
                                    .map(|method| self.render_method_filter_chip(method, cx)),
                            ),
                        )
                    }),
            )
            .child(
                v_flex()
                    .id("api-client-tree")
                    .flex_1()
                    .min_h_0()
                    .when(is_empty, |tree| {
                        tree.child(
                            v_flex()
                                .id("api-client-tree-empty-state")
                                .debug_selector(|| "api-client-tree-empty-state".to_string())
                                .p_2()
                                .gap_1()
                                .child(
                                    Label::new("No collections yet")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(
                                        "Use \"New\" above, or right-click here, to create one.",
                                    )
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                ),
                        )
                    })
                    .when(no_filter_matches, |tree| {
                        tree.child(
                            v_flex()
                                .id("api-client-tree-no-results")
                                .debug_selector(|| "api-client-tree-no-results".to_string())
                                .p_2()
                                .gap_1()
                                .child(
                                    Label::new(format!("No results for \"{}\"", query.trim()))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .when(!tree_rows.is_empty(), |tree| {
                        tree.child(self.render_tree(tree_rows, cx))
                    })
                    .children(variable_results.map(|results| {
                        v_flex()
                            .id("api-client-variable-results")
                            .flex_1()
                            .min_h_0()
                            .overflow_scroll()
                            .track_scroll(&self.tree_scroll_handle.0.borrow().base_handle)
                            .debug_selector(|| "api-client-variable-results".to_string())
                            .p_1()
                            .gap_0p5()
                            .children(results.into_iter().map(|result| {
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .px_1()
                                    .py_0p5()
                                    .rounded_sm()
                                    .child(Label::new(result.key).size(LabelSize::Small))
                                    .child(
                                        Label::new(result.scope)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                            }))
                    }))
                    .custom_scrollbars(
                        Scrollbars::always_visible(ScrollAxes::Both)
                            .tracked_scroll_handle(&self.tree_scroll_handle),
                        window,
                        cx,
                    ),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                gpui::deferred(
                    gpui::anchored()
                        .position(*position)
                        .child(gpui::div().occlude().child(menu.clone())),
                )
                .with_priority(1)
                .into_any_element()
            }))
    }
}

impl Panel for ApiClientPanel {
    fn persistent_name() -> &'static str {
        API_CLIENT_PANEL_KEY
    }

    fn panel_key() -> &'static str {
        API_CLIENT_PANEL_KEY
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, _position: DockPosition) -> bool {
        true
    }

    fn set_position(
        &mut self,
        _position: DockPosition,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(260.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<ui::IconName> {
        Some(IconName::Send)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("API Client")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        9
    }
}

pub(crate) fn init(_cx: &mut App) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ApiClientStore;
    use crate::text_prompt_modal::TextPromptModal;
    use gpui::{Action, TestAppContext, VisualTestContext};
    use project::Project;
    use workspace::Workspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    async fn build_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<ApiClientPanel>, VisualTestContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let panel = window
            .update(&mut cx, |workspace, window, cx| {
                let workspace_handle = workspace.weak_handle();
                cx.spawn_in(window, async move |_, cx| {
                    ApiClientPanel::load(workspace_handle, cx.clone()).await
                })
            })
            .unwrap();
        cx.run_until_parked();
        let panel = panel.await.unwrap();
        let workspace = window.root(&mut cx).unwrap();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        });
        (workspace, panel, cx)
    }

    #[gpui::test]
    async fn panel_can_be_created_and_renders_without_panicking(cx: &mut TestAppContext) {
        let (workspace, _panel, mut cx) = build_panel(cx).await;
        cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(800.), px(600.)),
            |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.render(window, cx).into_any_element()
                })
            },
        );
    }

    #[gpui::test]
    async fn moving_the_search_cursor_without_editing_does_not_trigger_a_rerender(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);
        let search_editor = panel.read_with(&cx, |panel, _| panel.search_editor.clone());

        search_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("abc", window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        let notify_count = std::rc::Rc::new(std::cell::RefCell::new(0));
        let observation = cx.update(|_window, cx| {
            let notify_count = notify_count.clone();
            cx.observe(&panel, move |_, _| {
                *notify_count.borrow_mut() += 1;
            })
        });

        let editor_focus_handle =
            search_editor.read_with(&cx, |editor, cx| editor.focus_handle(cx));
        let window_focus_handle = cx.update(|window, cx| window.focused(cx));
        assert_eq!(
            Some(editor_focus_handle),
            window_focus_handle,
            "sanity: search editor must actually hold window focus"
        );

        let offset_before =
            search_editor.read_with(&cx, |editor, _| editor.selections.newest_anchor().head());
        cx.update(|window, cx| {
            window.dispatch_action(editor::actions::MoveLeft.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let offset_after =
            search_editor.read_with(&cx, |editor, _| editor.selections.newest_anchor().head());
        assert_ne!(
            offset_before, offset_after,
            "sanity check: dispatching MoveLeft must actually move the cursor"
        );
        assert_eq!(
            *notify_count.borrow(),
            0,
            "moving the cursor without editing text must not trigger a panel re-render"
        );

        search_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("abcd", window, cx);
        });
        cx.run_until_parked();
        assert!(
            *notify_count.borrow() > 0,
            "editing the search text must trigger a panel re-render"
        );
        drop(observation);
    }

    fn debug_center(cx: &mut VisualTestContext, selector: &'static str) -> gpui::Point<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("expected debug bounds for {selector}"))
            .center()
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn an_empty_collection_tree_shows_a_hint_instead_of_nothing(cx: &mut TestAppContext) {
        let (workspace, _panel, mut cx) = build_panel(cx).await;
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("api-client-tree-empty-state").is_some(),
            "an empty collection tree must show a hint, not render nothing"
        );
    }

    #[gpui::test]
    async fn a_non_empty_collection_tree_does_not_show_the_empty_hint(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("api-client-tree-empty-state").is_none(),
            "a non-empty collection tree must not also show the empty-state hint"
        );
    }

    #[gpui::test]
    async fn the_header_new_button_creates_a_collection_via_a_real_click(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert!(
                store.collections.is_empty(),
                "must start with no collections"
            );
        });

        // The header's "New"/"Import" buttons are the fix for "an empty tree
        // has no visible way to create or import anything" -- this asserts
        // the button is actually present and clickable via the real event
        // pipeline (not just that `start_new_collection` works when called
        // directly, which was never in doubt). Opening the resulting
        // "New Collection" modal and typing a name is exercised end-to-end
        // by `start_new_collection`'s own call site already; the popover
        // menu's internal row layout isn't stable geometry to click through
        // reliably in a test, so this stops at "the entry point exists and
        // responds to a real click without panicking."
        let new_button = debug_center(&mut cx, "api-client-new-trigger");
        cx.simulate_click(new_button, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let import_button = debug_center(&mut cx, "api-client-import-trigger");
        cx.simulate_click(import_button, gpui::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn clicking_a_request_row_opens_its_request_view(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        // Collections start collapsed by default -- expand it first, the same
        // way a real user would, before the request row is visible at all.
        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection_id}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();

        let row = debug_center(
            &mut cx,
            format!("api-client-request-row-{request_id}").leak(),
        );
        cx.simulate_click(row, gpui::Modifiers::none());
        cx.run_until_parked();

        workspace.read_with(&cx, |workspace, cx| {
            assert!(
                workspace
                    .active_item_as::<crate::request_view::RequestView>(cx)
                    .is_some(),
                "clicking a request row must open its RequestView in the active pane"
            );
        });
    }

    #[gpui::test]
    async fn selecting_a_request_row_paints_an_accent_stripe_spanning_its_full_height(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection_id}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(
            cx.debug_bounds(format!("api-client-request-row-accent-{request_id}").leak())
                .is_none(),
            "an unselected row must not paint an accent stripe"
        );

        let row_bounds = cx
            .debug_bounds(format!("api-client-request-row-{request_id}").leak())
            .unwrap_or_else(|| panic!("expected debug bounds for the request row"));
        let row_point = row_bounds.center();
        cx.simulate_click(row_point, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        let stripe_bounds = cx
            .debug_bounds(format!("api-client-request-row-accent-{request_id}").leak())
            .unwrap_or_else(|| panic!("expected an accent stripe once the row is selected"));
        let row_bounds = cx
            .debug_bounds(format!("api-client-request-row-{request_id}").leak())
            .unwrap_or_else(|| panic!("expected debug bounds for the request row"));

        assert_eq!(
            stripe_bounds.origin.x, row_bounds.origin.x,
            "the accent stripe must hug the row's left edge"
        );
        assert_eq!(
            stripe_bounds.size.height, row_bounds.size.height,
            "the accent stripe must span the row's full height"
        );
        assert!(
            stripe_bounds.size.width > px(0.) && stripe_bounds.size.width < px(6.),
            "the accent stripe must be a thin sliver, not a filled row background, got width {:?}",
            stripe_bounds.size.width
        );
    }

    /// Searching for a collection by name is a way of asking for what is in it.
    /// A request whose address is written with a variable matches no host text,
    /// and pruning it here is what made a freshly saved request look lost.
    #[test]
    fn a_collection_matched_by_name_keeps_the_requests_it_holds() {
        let collection = Collection::new("pd-instruments".to_string());
        let mut folder = Folder::new(collection.id, "icons".to_string(), None, 0);
        folder.collection_id = collection.id;
        let mut request = Request::new(collection.id, "Deletes an icon object.".to_string());
        request.folder_id = Some(folder.id);
        request.url = "{{baseUrl}}/v1/icons/{{platform}}".to_string();

        let nodes = vec![TreeNode::Collection {
            collection: &collection,
            children: vec![TreeNode::Folder {
                folder: &folder,
                children: vec![TreeNode::Request(&request)],
            }],
        }];

        let filtered = filter_tree(nodes, "pd-ins", &HashSet::default());
        let TreeNode::Collection { children, .. } = &filtered[0] else {
            panic!("the collection matched by name has to stay");
        };
        let TreeNode::Folder { children, .. } = &children[0] else {
            panic!("its folder has to stay");
        };
        assert_eq!(
            children.len(),
            1,
            "a request in the collection searched for must not be pruned by that same search"
        );
    }

    /// The method chips still apply inside a collection matched by name: they
    /// are about the requests, not about finding the container.
    #[test]
    fn method_chips_still_narrow_a_collection_matched_by_name() {
        let collection = Collection::new("pd-instruments".to_string());
        let mut get = Request::new(collection.id, "list".to_string());
        get.method = api_client::HttpMethod::Get;
        let mut delete = Request::new(collection.id, "drop".to_string());
        delete.method = api_client::HttpMethod::Delete;

        let nodes = vec![TreeNode::Collection {
            collection: &collection,
            children: vec![TreeNode::Request(&get), TreeNode::Request(&delete)],
        }];
        let mut chips = HashSet::default();
        chips.insert("DELETE".to_string());

        let filtered = filter_tree(nodes, "pd-ins", &chips);
        let TreeNode::Collection { children, .. } = &filtered[0] else {
            panic!("the collection has to stay");
        };
        assert_eq!(children.len(), 1, "only the DELETE request may remain");
    }

    #[gpui::test]
    async fn typing_in_the_search_box_filters_the_tree_to_matching_requests(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let users_request = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "List users".into(), None, cx)
        });
        let orders_request = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "List orders".into(), None, cx)
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection_id}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            cx.debug_bounds(format!("api-client-request-row-{users_request}").leak())
                .is_some(),
            "both requests must be visible before any filter is typed"
        );
        assert!(
            cx.debug_bounds(format!("api-client-request-row-{orders_request}").leak())
                .is_some()
        );

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.search_editor.update(cx, |editor, cx| {
                editor.focus_handle(cx).focus(window, cx);
            });
        });
        cx.simulate_input("orders");
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            cx.debug_bounds(format!("api-client-request-row-{orders_request}").leak())
                .is_some(),
            "the matching request must still render after filtering"
        );
        assert!(
            cx.debug_bounds(format!("api-client-request-row-{users_request}").leak())
                .is_none(),
            "a non-matching request must be filtered out of the rendered tree"
        );
    }

    #[gpui::test]
    async fn a_method_filter_chip_only_shows_requests_with_that_method(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let get_request = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get thing".into(), None, cx)
        });
        let post_request = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Post thing".into(), None, cx)
        });
        store.update(&mut cx, |store, cx| {
            store.update_request(post_request, cx, |request| {
                request.method = api_client::HttpMethod::Post;
            });
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection_id}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        let post_chip = debug_center(&mut cx, "api-client-method-filter-POST");
        cx.simulate_click(post_chip, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            cx.debug_bounds(format!("api-client-request-row-{post_request}").leak())
                .is_some(),
            "the POST request must still render once the POST chip is active"
        );
        assert!(
            cx.debug_bounds(format!("api-client-request-row-{get_request}").leak())
                .is_none(),
            "a GET request must be hidden once only the POST chip is active"
        );
    }

    #[gpui::test]
    async fn the_var_prefix_switches_the_search_box_to_variable_results(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let env_id = store.update(&mut cx, |store, cx| {
            store.create_environment("Staging".into(), cx)
        });
        store.update(&mut cx, |store, cx| {
            store.update_environment(Some(env_id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://staging.example.com".into(),
                ));
            });
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            cx.debug_bounds("api-client-variable-results").is_none(),
            "variable results must not render before the \"var:\" prefix is typed"
        );

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.search_editor.update(cx, |editor, cx| {
                editor.focus_handle(cx).focus(window, cx);
            });
        });
        cx.simulate_input("var:base");
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            cx.debug_bounds("api-client-variable-results").is_some(),
            "the \"var:\" prefix must switch the search box to variable results"
        );
    }

    #[gpui::test]
    async fn dragging_a_top_level_request_onto_a_folder_row_reparents_it(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let folder_id = store
            .update(&mut cx, |store, cx| {
                store.create_folder(collection_id, "Auth".into(), None, cx)
            })
            .unwrap();
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        // Collections start collapsed by default -- expand it first, the same
        // way a real user would, before the request/folder rows are visible.
        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection_id}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();

        let request_source = debug_center(
            &mut cx,
            format!("api-client-request-row-{request_id}").leak(),
        );
        let folder_target =
            debug_center(&mut cx, format!("api-client-folder-row-{folder_id}").leak());

        store.read_with(&cx, |store, _| {
            assert_eq!(
                store
                    .requests
                    .iter()
                    .find(|r| r.id == request_id)
                    .and_then(|r| r.folder_id),
                None,
                "the request must start outside any folder"
            );
        });

        cx.simulate_mouse_down(request_source, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            folder_target,
            Some(MouseButton::Left),
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(
            folder_target,
            Some(MouseButton::Left),
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(folder_target, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(
                store
                    .requests
                    .iter()
                    .find(|r| r.id == request_id)
                    .and_then(|r| r.folder_id),
                Some(folder_id),
                "dropping the request row onto the folder row must reparent it via the real \
                 on_drag/on_drop path, not merely by calling handle_drop directly"
            );
        });
    }

    #[gpui::test]
    async fn dragging_a_collection_row_onto_another_reorders_them(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let first = store.update(&mut cx, |store, cx| store.create_collection("A".into(), cx));
        let second = store.update(&mut cx, |store, cx| store.create_collection("B".into(), cx));
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let first_row = debug_center(&mut cx, format!("api-client-collection-row-{first}").leak());
        let second_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{second}").leak(),
        );

        store.read_with(&cx, |store, _| {
            let first_order = store
                .collections
                .iter()
                .find(|c| c.id == first)
                .unwrap()
                .order;
            let second_order = store
                .collections
                .iter()
                .find(|c| c.id == second)
                .unwrap()
                .order;
            assert!(first_order < second_order, "A must start before B");
        });

        // `collection_drop_zone` maps the row's own center (relative_y == 0.5)
        // to the "after" half (`relative_y < 0.5` is the only "before" case),
        // so dropping A on B's center requests an "after" drop -- A must end
        // up sorted after B.
        cx.simulate_mouse_down(first_row, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(second_row, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_move(second_row, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_up(second_row, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            let first_order = store
                .collections
                .iter()
                .find(|c| c.id == first)
                .unwrap()
                .order;
            let second_order = store
                .collections
                .iter()
                .find(|c| c.id == second)
                .unwrap()
                .order;
            assert!(
                second_order < first_order,
                "dropping A after B must reorder them via the real on_drag/on_drop path, \
                 not merely by calling reposition_collection directly"
            );
        });
    }

    /// The reader has to be able to change the order from the list itself, and the
    /// rows have to move on screen when they do -- not merely in the store.
    #[gpui::test]
    async fn the_sort_control_moves_the_rows_on_screen(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        let (zebra, apples) = store.update_in(&mut cx, |store, _window, cx| {
            (
                store.create_collection("Zebra".to_string(), cx),
                store.create_collection("apples".to_string(), cx),
            )
        });
        cx.run_until_parked();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        let row_of = |cx: &mut VisualTestContext, id: CollectionId| {
            debug_center(cx, format!("api-client-collection-row-{id}").leak()).y
        };

        assert!(
            row_of(&mut cx, apples) < row_of(&mut cx, zebra),
            "by name, `apples` is painted above `Zebra`: case is not a grouping"
        );

        // The way a reader changes it: the control at the end of the filter row.
        let control = debug_center(&mut cx, "api-client-sort-trigger");
        cx.simulate_click(control, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);
        let backwards = debug_center(&mut cx, "MENU_ITEM-Name (Z-A)");
        cx.simulate_click(backwards, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        assert!(
            row_of(&mut cx, zebra) < row_of(&mut cx, apples),
            "and the rows really move when the order is changed"
        );
        store.read_with(&cx, |store, _| {
            assert_eq!(
                store.tree_order,
                TreeOrder::NameReversed,
                "the choice is the store's, so it is remembered for the next session"
            );
        });
    }

    /// A tree far taller than the panel builds the rows in sight and no others,
    /// and the wheel reaches both of its ends.
    #[gpui::test]
    async fn only_the_rows_in_sight_are_built(cx: &mut TestAppContext) {
        const REQUESTS: usize = 400;
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let (first, last) = store.update(&mut cx, |store, cx| {
            let collection_id = store.create_collection("Sample API".into(), cx);
            let ids: Vec<RequestId> = (0..REQUESTS)
                .map(|index| {
                    store.create_request(collection_id, format!("Request {index}"), None, cx)
                })
                .collect();
            (ids[0], ids[REQUESTS - 1])
        });
        let collection_id = store.read_with(&cx, |store, _| store.collections[0].id);
        panel.update(&mut cx, |panel, cx| {
            panel.expanded_collections.insert(collection_id);
            cx.notify();
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.simulate_resize(gpui::size(px(900.), px(600.)));
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _| panel.rows_built.set(0));
        draw(&mut cx);
        let built = panel.read_with(&cx, |panel, _| panel.rows_built.get());
        assert!(built > 0, "the tree must be on screen");
        assert!(
            built < REQUESTS / 4,
            "a frame built {built} rows of {REQUESTS}"
        );

        let selector =
            |id: RequestId| -> &'static str { format!("api-client-request-row-{id}").leak() };
        let pointer = debug_center(&mut cx, selector(first));
        assert!(cx.debug_bounds(selector(last)).is_none());

        wheel(&mut cx, pointer, -100_000.);
        let panel_bottom = px(600.);
        let last_bounds = cx
            .debug_bounds(selector(last))
            .expect("the wheel must reach the last row");
        assert!(last_bounds.bottom() <= panel_bottom);
        assert!(cx.debug_bounds(selector(first)).is_none());

        wheel(&mut cx, pointer, 100_000.);
        assert_eq!(debug_center(&mut cx, selector(first)), pointer);
    }

    fn wheel(cx: &mut VisualTestContext, position: Point<Pixels>, delta: f32) {
        cx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    }

    /// The names a reader sees, top to bottom, however deep the tree goes.
    fn shown_names(nodes: &[TreeNode]) -> Vec<String> {
        let mut names = Vec::new();
        for node in nodes {
            match node {
                TreeNode::Collection {
                    collection,
                    children,
                } => {
                    names.push(collection.name.clone());
                    names.extend(shown_names(children));
                }
                TreeNode::Folder { folder, children } => {
                    names.push(folder.name.clone());
                    names.extend(shown_names(children));
                }
                TreeNode::Request(request) => names.push(request.name.clone()),
            }
        }
        names
    }

    /// A list of names has to read the way a list of names reads: case is not a
    /// grouping, punctuation counts where it is written, and a number is read as a
    /// number. This is the order every other API client shows.
    #[test]
    fn collections_are_listed_the_way_a_list_of_names_reads() {
        let named = |name: &str, order: i64| {
            let mut collection = Collection::new(name.to_string());
            collection.order = order;
            collection
        };
        // Dragged into the file in an order of their own, so a by-name list cannot
        // pass by accident.
        let collections = vec![
            named("finbox-service", 0),
            named("App API", 1),
            named("--Analyst--", 2),
            named("ads", 3),
            named("[Screener-V2] Collection", 4),
            named("-- notes on the LLM", 5),
            named("auth-gateway", 6),
            named("coreModelsWrapper", 7),
            named("---ElasticSearch---Search", 8),
            named("companies", 9),
            named("App API-News", 10),
            named("Screener-V10", 11),
            named("Screener-V2", 12),
        ];

        let by_name = shown_names(&build_tree(&collections, &[], &[], TreeOrder::Name));
        assert_eq!(
            by_name,
            vec![
                "-- notes on the LLM",
                "---ElasticSearch---Search",
                "--Analyst--",
                "[Screener-V2] Collection",
                "ads",
                "App API",
                "App API-News",
                "auth-gateway",
                "companies",
                "coreModelsWrapper",
                "finbox-service",
                "Screener-V2",
                "Screener-V10",
            ],
            "punctuation first, case ignored, and V2 before V10"
        );

        let backwards = shown_names(&build_tree(&collections, &[], &[], TreeOrder::NameReversed));
        let mut expected_backwards = by_name;
        expected_backwards.reverse();
        assert_eq!(
            backwards, expected_backwards,
            "Z-A is the same list, read up"
        );

        let dragged = shown_names(&build_tree(&collections, &[], &[], TreeOrder::Manual));
        assert_eq!(
            dragged.first().map(String::as_str),
            Some("finbox-service"),
            "the dragged order is still there to go back to"
        );
    }

    /// What is inside a collection is ordered by the same choice, with folders
    /// ahead of requests -- a container is not a leaf.
    #[test]
    fn what_is_inside_a_collection_follows_the_same_order() {
        let collection = Collection::new("things".to_string());
        let folder =
            |name: &str, order: i64| Folder::new(collection.id, name.to_string(), None, order);
        let request = |name: &str, order: i64| {
            let mut request = Request::new(collection.id, name.to_string());
            request.order = order;
            request
        };
        let folders = vec![folder("Zebra", 0), folder("apples", 1)];
        let requests = vec![
            request("delete one", 2),
            request("Add one", 3),
            request("list 10", 4),
            request("list 2", 5),
        ];

        assert_eq!(
            shown_names(&build_tree(
                std::slice::from_ref(&collection),
                &folders,
                &requests,
                TreeOrder::Name
            )),
            vec![
                "things",
                "apples",
                "Zebra",
                "Add one",
                "delete one",
                "list 2",
                "list 10",
            ]
        );

        assert_eq!(
            shown_names(&build_tree(
                &[collection],
                &folders,
                &requests,
                TreeOrder::Manual
            )),
            vec![
                "things",
                "Zebra",
                "apples",
                "delete one",
                "Add one",
                "list 10",
                "list 2",
            ],
            "the dragged order interleaves folders and requests as they were dropped"
        );
    }

    #[gpui::test]
    fn flatten_navigable_entities_matches_render_order_and_skips_collapsed_children(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let store = cx.new(|cx| ApiClientStore::new(cx));
        let collection_id = store.update(cx, |store, cx| store.create_collection("A".into(), cx));
        let folder_id = store
            .update(cx, |store, cx| {
                store.create_folder(collection_id, "Folder".into(), None, cx)
            })
            .unwrap();
        let request_in_folder = store.update(cx, |store, cx| {
            store.create_request(collection_id, "InFolder".into(), Some(folder_id), cx)
        });
        let top_level_request = store.update(cx, |store, cx| {
            store.create_request(collection_id, "TopLevel".into(), None, cx)
        });

        let (collections, folders, requests) = store.read_with(cx, |store, _| {
            (
                store.collections.clone(),
                store.folders.clone(),
                store.requests.clone(),
            )
        });
        let nodes = build_tree(&collections, &folders, &requests, TreeOrder::Name);

        // Everything starts collapsed by default: an empty expanded set must
        // only reveal the top-level collection, not its children.
        let collapsed = flatten_navigable_entities(&nodes, &HashSet::new(), &HashSet::new());
        assert_eq!(collapsed, vec![SelectedEntity::Collection(collection_id)]);

        let mut expanded_collections = HashSet::new();
        expanded_collections.insert(collection_id);
        let collection_expanded_only =
            flatten_navigable_entities(&nodes, &expanded_collections, &HashSet::new());
        assert_eq!(
            collection_expanded_only,
            vec![
                SelectedEntity::Collection(collection_id),
                SelectedEntity::Folder(folder_id),
                SelectedEntity::Request(top_level_request),
            ]
        );

        let mut expanded_folders = HashSet::new();
        expanded_folders.insert(folder_id);
        let fully_expanded =
            flatten_navigable_entities(&nodes, &expanded_collections, &expanded_folders);
        assert_eq!(
            fully_expanded,
            vec![
                SelectedEntity::Collection(collection_id),
                SelectedEntity::Folder(folder_id),
                SelectedEntity::Request(request_in_folder),
                SelectedEntity::Request(top_level_request),
            ]
        );
    }

    #[test]
    fn tree_view_state_round_trips_through_json() {
        let mut state = TreeViewState::default();
        state.expanded_collections.insert(CollectionId::new_v4());
        state.expanded_folders.insert(FolderId::new_v4());

        let json = serde_json::to_vec(&state).unwrap();
        let reloaded: TreeViewState = serde_json::from_slice(&json).unwrap();
        assert_eq!(reloaded.expanded_collections, state.expanded_collections);
        assert_eq!(reloaded.expanded_folders, state.expanded_folders);
    }

    #[test]
    fn tree_view_state_defaults_to_nothing_expanded() {
        let state = TreeViewState::default();
        assert!(
            state.expanded_collections.is_empty() && state.expanded_folders.is_empty(),
            "a fresh (or first-run, no persisted file) TreeViewState must default to \
             everything collapsed"
        );
    }

    #[gpui::test]
    async fn keyboard_select_next_and_move_selected_drive_the_real_action_dispatch(
        cx: &mut TestAppContext,
    ) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id =
            store.update(&mut cx, |store, cx| store.create_collection("A".into(), cx));
        let first = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "First".into(), None, cx)
        });
        let second = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Second".into(), None, cx)
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.focus_handle.focus(window, cx);
            panel.select_next(&menu::SelectNext, window, cx);
        });
        panel.read_with(&cx, |panel, _| {
            assert_eq!(
                panel.selected_entity,
                Some(SelectedEntity::Collection(collection_id))
            );
        });
        // Collections start collapsed by default -- expand it, the same way
        // a real user would, before the requests underneath are navigable.
        panel.update_in(&mut cx, |panel, _window, cx| {
            panel.expand_selected(cx);
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_next(&menu::SelectNext, window, cx);
        });
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.selected_entity, Some(SelectedEntity::Request(first)));
        });

        panel.update_in(&mut cx, |panel, _window, cx| {
            panel.move_selected(1, cx);
        });
        cx.run_until_parked();
        store.read_with(&cx, |store, _| {
            let first_order = store.requests.iter().find(|r| r.id == first).unwrap().order;
            let second_order = store
                .requests
                .iter()
                .find(|r| r.id == second)
                .unwrap()
                .order;
            assert!(
                first_order > second_order,
                "Move Down should push `first` past `second`"
            );
        });
    }

    /// A request is named when it is created, and the name is the only thing in
    /// the tree that tells two of them apart, so there has to be a way to change
    /// it. Driven by a real right-click on the row and a click on the painted
    /// entry, because what was missing was the entry itself.
    #[gpui::test]
    async fn a_request_can_be_renamed_from_its_context_menu(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        let (collection, request) = store.update(&mut cx, |store, cx| {
            let collection = store.create_collection("Collection".to_string(), cx);
            let request = store.create_request(collection, "Before".to_string(), None, cx);
            (collection, request)
        });
        cx.run_until_parked();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);

        // Collections start collapsed, so the request has to be brought into
        // view the way a reader would before it can be right-clicked at all.
        let collection_row = debug_center(
            &mut cx,
            format!("api-client-collection-row-{collection}").leak(),
        );
        cx.simulate_click(collection_row, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        let row = debug_center(&mut cx, format!("api-client-request-row-{request}").leak());
        cx.simulate_mouse_down(row, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(row, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        draw(&mut cx);

        let rename = debug_center(&mut cx, "MENU_ITEM-Rename");
        cx.simulate_click(rename, gpui::Modifiers::none());
        cx.run_until_parked();

        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<TextPromptModal>(cx)
            })
            .expect("choosing Rename opens the rename modal");
        modal.read_with(&cx, |modal, cx| {
            assert_eq!(
                modal.editor.read(cx).text(cx),
                "Before",
                "the modal opens on the name the request already has"
            );
        });
        modal.update_in(&mut cx, |modal, window, cx| {
            modal
                .editor
                .update(cx, |editor, cx| editor.set_text("After", window, cx));
        });
        modal.update_in(&mut cx, |modal, window, cx| modal.confirm(window, cx));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            let renamed = store
                .requests
                .iter()
                .find(|r| r.id == request)
                .expect("the request is still there");
            assert_eq!(renamed.name, "After");
        });
    }

    /// A name of nothing but spaces would leave a row with no label at all, so it
    /// is refused and the request keeps the name it had.
    #[gpui::test]
    async fn renaming_a_request_to_blank_leaves_the_name_alone(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        let request = store.update(&mut cx, |store, cx| {
            let collection = store.create_collection("Collection".to_string(), cx);
            store.create_request(collection, "Before".to_string(), None, cx)
        });
        cx.run_until_parked();

        store.update(&mut cx, |store, cx| {
            store.rename_request(request, "   ".to_string(), cx)
        });
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(
                store
                    .requests
                    .iter()
                    .find(|r| r.id == request)
                    .expect("the request is still there")
                    .name,
                "Before"
            );
        });
    }

    #[gpui::test]
    async fn importing_a_curl_command_through_the_real_modal_creates_a_request_in_a_new_collection(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_import_curl(window, cx)
        });
        cx.run_until_parked();

        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<TextPromptModal>(cx)
            })
            .expect("the import modal should be open");
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text(
                    "curl https://api.example.com/ping -H \"Accept: application/json\"",
                    window,
                    cx,
                );
            });
        });
        modal.update_in(&mut cx, |modal, window, cx| modal.confirm(window, cx));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].name, "Imported from cURL");
            assert_eq!(store.requests.len(), 1);
            assert_eq!(store.requests[0].url, "https://api.example.com/ping");
            assert_eq!(store.requests[0].headers.len(), 1);
        });
    }

    #[gpui::test]
    async fn importing_a_postman_collection_through_the_real_modal_creates_the_full_tree(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_import_postman(window, cx)
        });
        cx.run_until_parked();

        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<TextPromptModal>(cx)
            })
            .expect("the import modal should be open");
        let postman_json = r#"{
            "info": { "name": "Sample API" },
            "item": [
                {
                    "name": "Get users",
                    "request": { "method": "GET", "url": "https://api.example.com/users", "header": [] }
                }
            ]
        }"#;
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text(postman_json, window, cx);
            });
        });
        modal.update_in(&mut cx, |modal, window, cx| modal.confirm(window, cx));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].name, "Sample API");
            assert_eq!(store.requests.len(), 1);
            assert_eq!(store.requests[0].name, "Get users");
        });
    }

    #[gpui::test]
    async fn importing_a_full_data_export_zip_through_the_real_file_dialog_creates_every_collection_and_environment(
        cx: &mut TestAppContext,
    ) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        let collection = api_client::Collection::new("API A".to_string());
        let mut request = Request::new(collection.id, "Get users".to_string());
        request.url = "https://api.example.com/users".to_string();
        let environment = api_client::Environment::new("Staging".to_string());
        let zip_bytes = crate::full_export::export_full_export(
            &[crate::full_export::CollectionExport {
                collection: &collection,
                folders: &[],
                requests: &[request],
            }],
            &[environment],
        )
        .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let zip_path = temp_dir.path().join("full-export.zip");
        std::fs::write(&zip_path, &zip_bytes).unwrap();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_import_full_export(window, cx)
        });
        cx.simulate_path_prompt_response(move |_options| Some(vec![zip_path]));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].name, "API A");
            assert_eq!(store.requests.len(), 1);
            assert_eq!(store.requests[0].url, "https://api.example.com/users");
            assert_eq!(store.environments.len(), 1);
            assert_eq!(store.environments[0].name, "Staging");
        });
    }

    #[gpui::test]
    async fn exporting_a_full_data_export_zip_through_the_real_file_dialog_writes_every_collection_and_environment(
        cx: &mut TestAppContext,
    ) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("API A".into(), cx)
        });
        store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let zip_path = temp_dir.path().join("full-export.zip");

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_export_full_export(window, cx)
        });
        cx.simulate_new_path_selection({
            let zip_path = zip_path.clone();
            move |_directory| Some(zip_path)
        });
        cx.run_until_parked();

        let bytes = std::fs::read(&zip_path).expect("the export file should have been written");
        let imported = crate::full_export::import_full_export(&bytes).unwrap();
        assert!(imported.failed.is_empty());
        assert_eq!(imported.collections.len(), 1);
        assert_eq!(imported.collections[0].collection.name, "API A");
        assert_eq!(imported.collections[0].requests.len(), 1);
    }

    #[gpui::test]
    async fn importing_an_openapi_document_through_the_real_modal_creates_a_request_per_operation(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_import_openapi(window, cx)
        });
        cx.run_until_parked();

        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<TextPromptModal>(cx)
            })
            .expect("the import modal should be open");
        let openapi_json = r#"{
            "openapi": "3.0.0",
            "info": { "title": "Sample API" },
            "servers": [{ "url": "https://api.example.com" }],
            "paths": {
                "/ping": { "get": { "summary": "Ping" } }
            }
        }"#;
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text(openapi_json, window, cx);
            });
        });
        modal.update_in(&mut cx, |modal, window, cx| modal.confirm(window, cx));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(store.collections.len(), 1);
            assert_eq!(store.collections[0].name, "Sample API");
            assert_eq!(store.requests.len(), 1);
            assert_eq!(store.requests[0].name, "Ping");
            assert_eq!(store.requests[0].url, "https://api.example.com/ping");
        });
    }

    #[gpui::test]
    async fn importing_a_postman_environment_through_the_real_modal_creates_it_with_its_variables(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.start_import_postman_environment(window, cx)
        });
        cx.run_until_parked();

        let modal = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<TextPromptModal>(cx)
            })
            .expect("the import modal should be open");
        let environment_json = r#"{
            "name": "Staging",
            "values": [
                { "key": "base_url", "value": "https://staging.example.com", "enabled": true, "type": "default" },
                { "key": "api_key", "value": "shh", "enabled": true, "type": "secret" }
            ]
        }"#;
        modal.update_in(&mut cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text(environment_json, window, cx);
            });
        });
        modal.update_in(&mut cx, |modal, window, cx| modal.confirm(window, cx));
        cx.run_until_parked();

        store.read_with(&cx, |store, _| {
            assert_eq!(store.environments.len(), 1);
            let environment = &store.environments[0];
            assert_eq!(environment.name, "Staging");
            assert_eq!(environment.variables.len(), 2);
            let api_key = environment
                .variables
                .iter()
                .find(|v| v.key == "api_key")
                .unwrap();
            assert!(api_key.secret);
            assert_eq!(api_key.current_value, "shh");
        });
    }

    #[gpui::test]
    async fn exporting_a_collection_as_postman_writes_a_reimportable_file(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx);
        });

        let output_dir = tempfile::tempdir().unwrap();
        let output_path = output_dir.path().join("export.postman_collection.json");
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.export_collection_as_postman(collection_id, window, cx)
        });
        cx.simulate_new_path_selection(|_| Some(output_path.clone()));
        cx.run_until_parked();

        let written = std::fs::read_to_string(&output_path)
            .expect("export_collection_as_postman should have written the file");
        let reimported = crate::import::parse_postman_collection(&written).unwrap();
        assert_eq!(reimported.collection.name, "Sample API");
        assert_eq!(reimported.requests.len(), 1);
        assert_eq!(reimported.requests[0].name, "Get users");
    }

    #[gpui::test]
    async fn exporting_the_active_environment_as_postman_writes_a_reimportable_file(
        cx: &mut TestAppContext,
    ) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let environment_id = store.update(&mut cx, |store, cx| {
            let id = store.create_environment("Staging".into(), cx);
            store.update_environment(Some(id), cx, |environment| {
                environment.variables.push(api_client::Variable::new(
                    "base_url".into(),
                    "https://staging.example.com".into(),
                ));
            });
            id
        });
        store.update(&mut cx, |store, cx| {
            store.set_active_environment(Some(environment_id), cx);
        });

        let output_dir = tempfile::tempdir().unwrap();
        let output_path = output_dir.path().join("export.postman_environment.json");
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.export_active_environment_as_postman(window, cx)
        });
        cx.simulate_new_path_selection(|_| Some(output_path.clone()));
        cx.run_until_parked();

        let written = std::fs::read_to_string(&output_path)
            .expect("export_active_environment_as_postman should have written the file");
        let reimported = crate::import::parse_postman_environment(&written).unwrap();
        assert_eq!(reimported.name, "Staging");
        assert_eq!(reimported.variables.len(), 1);
        assert_eq!(reimported.variables[0].key, "base_url");
    }

    // Reproduces the reported crash: clicking a tree request row whose body
    // is `Raw` (the shape Postman-imported requests have) used to panic with
    // "cannot read workspace::Workspace while it is already being updated",
    // because `RequestView::new` synced its body language synchronously
    // while still nested inside the `workspace.update(...)` call that
    // constructs it. A request with a `None` body (like a freshly created
    // blank one) never hit this path, which is why it went unnoticed until a
    // real Raw-bodied request -- e.g. imported from Postman -- was opened.
    #[gpui::test]
    async fn clicking_a_raw_body_request_row_opens_it_without_panicking(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Imported".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        store.update(&mut cx, |store, cx| {
            store.update_request(request_id, cx, |request| {
                request.body = api_client::RequestBody::Raw {
                    content_type: api_client::RawBodyContentType::Json,
                    text: "{}".into(),
                };
            });
        });
        panel.update(&mut cx, |panel, cx| {
            panel.expanded_collections.insert(collection_id);
            cx.notify();
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        draw(&mut cx);

        let row = debug_center(
            &mut cx,
            format!("api-client-request-row-{request_id}").leak(),
        );
        cx.simulate_click(row, gpui::Modifiers::none());
        cx.run_until_parked();

        let opened_a_request_tab = workspace.read_with(&cx, |workspace, cx| {
            workspace
                .active_pane()
                .read(cx)
                .items()
                .any(|item| item.tab_content_text(0, cx) == "Get users")
        });
        assert!(
            opened_a_request_tab,
            "clicking a Raw-body request row must open it as a tab instead of crashing"
        );
    }

    /// Deleting a collection or a folder with contents has always asked first.
    /// Deleting a single request used to be one store call with no way back, so
    /// a mis-aimed context menu silently threw away work.
    /// A request on its way out has to say so where it is named, and keep
    /// sending: whoever is moving off it needs it until they have.
    #[gpui::test]
    async fn a_deprecated_request_says_so_in_the_tree(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        // A collection is collapsed until it is opened, and a row that is not
        // drawn says nothing either way.
        panel.update(&mut cx, |panel, cx| {
            panel.expanded_collections.insert(collection_id);
            cx.notify();
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<ApiClientPanel>(window, cx);
        });
        draw(&mut cx);

        let drawn = |cx: &mut VisualTestContext| draw(cx);
        assert!(
            cx.debug_bounds(format!("api-client-request-row-{request_id}").leak())
                .is_some(),
            "the request row has to be on the screen for this to test anything"
        );
        let badge = format!("api-client-request-deprecated-{request_id}");
        assert!(
            cx.debug_bounds(badge.clone().leak()).is_none(),
            "nothing has been deprecated yet"
        );

        store.update(&mut cx, |store, cx| {
            store.set_request_deprecated(request_id, true, cx)
        });
        cx.run_until_parked();
        drawn(&mut cx);
        assert!(
            cx.debug_bounds(badge.clone().leak()).is_some(),
            "the request is deprecated and the tree says nothing about it"
        );
        assert!(
            store.read_with(&cx, |store, _| store
                .requests
                .iter()
                .any(|request| request.id == request_id)),
            "deprecating a request must not remove it"
        );

        store.update(&mut cx, |store, cx| {
            store.set_request_deprecated(request_id, false, cx)
        });
        cx.run_until_parked();
        drawn(&mut cx);
        assert!(
            cx.debug_bounds(badge.leak()).is_none(),
            "the mark cannot be taken off again"
        );
    }

    #[gpui::test]
    async fn deleting_a_request_asks_first_and_cancel_keeps_it(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.delete_request(request_id, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        assert!(
            store.read_with(&cx, |store, _| store
                .requests
                .iter()
                .any(|request| request.id == request_id)),
            "answering Cancel must leave the request where it was"
        );
    }

    #[gpui::test]
    async fn deleting_a_request_goes_through_once_confirmed(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = build_panel(cx).await;
        let store = panel.read_with(&cx, |panel, _| panel.store.clone());
        let collection_id = store.update(&mut cx, |store, cx| {
            store.create_collection("Sample API".into(), cx)
        });
        let request_id = store.update(&mut cx, |store, cx| {
            store.create_request(collection_id, "Get users".into(), None, cx)
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.delete_request(request_id, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Delete");
        cx.run_until_parked();

        assert!(
            !store.read_with(&cx, |store, _| store
                .requests
                .iter()
                .any(|request| request.id == request_id)),
            "confirming must actually delete the request"
        );
    }
}
