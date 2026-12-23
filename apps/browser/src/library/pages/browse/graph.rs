//! The graph view of a browse page: independently expanded branches around
//! the location being browsed, on an infinite canvas.
//!
//! The location being browsed is the graph's selection. Tapping or navigating
//! to a node browses it; arrow navigation also centres that node in the camera.

use ui_text::text;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{Context, div};
use gpui_component::{Disableable, IconName, Theme};

use crate::NavigationKey;
use crate::library::widgets::CursorMove;
use gpui::{AnyElement, App, Bounds, Entity, FocusHandle, MouseUpEvent, Pixels, SharedString, Size, Subscription, Task, Window, point, px, size};
use library_model::{BrowseHierarchy, BrowseLocation, BrowsePathSegment, LibraryBrowseQuery};
use ui_components::{self as components, GraphLabel, InfiniteCanvas, user_facing_error};
use ui_graph_layout::{GraphLayout, GraphTree, LayoutParams, PlacedNode, anchored_camera, framing_camera, graph_layout};

use super::listing::BrowseKind;
use super::navigator::{BrowseNavigator, Loaded};

const MIN_ZOOM: f32 = 0.3;
const MAX_ZOOM: f32 = 2.5;

/// What a tap on the graph asks the page to do.
#[derive(Clone)]
pub(super) enum GraphTap {
    /// Browse this trail's location.
    Select(Vec<BrowsePathSegment>),
    /// Enter opens the selection in the cards view.
    Open,
}

/// A visible node keeps its stable database identity and packed parent link.
struct GraphEntry {
    label: GraphLabel,
    name: SharedString,
    location: BrowseLocation,
    parent: Option<usize>,
    depth: usize,
    branch: usize,
}

/// Matches and their ancestor paths, independent of the saved expansion state.
struct GraphFilter {
    visible: Vec<bool>,
    has_matches: bool,
}

impl GraphFilter {
    fn new(hierarchy: &BrowseHierarchy, query: &str) -> Self {
        let mut visible: Vec<_> = hierarchy.nodes.iter().map(|node| node.row.name.to_lowercase().contains(query)).collect();
        let has_matches = visible.iter().any(|matched| *matched);
        for index in (0..visible.len()).rev() {
            if visible[index]
                && let Some(parent) = hierarchy.nodes[index].parent
            {
                visible[parent] = true;
            }
        }
        if let Some(root) = visible.first_mut() {
            *root = true;
        }
        Self { visible, has_matches }
    }
}

/// Structural and typographic inputs to layout.
#[derive(Clone, PartialEq)]
struct GraphKey {
    revision: u64,
    root: BrowseLocation,
    root_label: String,
    path: Vec<BrowsePathSegment>,
    compact: bool,
    rem_size: Pixels,
    font_family: SharedString,
}

/// The settled layout for a key, which the drawn one animates towards.
struct CachedGraph {
    key: GraphKey,
    layout: Arc<GraphLayout>,
    entries: Arc<Vec<GraphEntry>>,
}

pub(super) struct BrowseGraph {
    canvas: Entity<InfiniteCanvas>,
    focus: FocusHandle,
    navigator: Entity<BrowseNavigator>,
    /// One hierarchy snapshot for the installed browse filters. Page
    /// navigation reuses it; a changed query or refreshed listing replaces it.
    hierarchy: Option<Result<Arc<BrowseHierarchy>, SharedString>>,
    hierarchy_query: Option<LibraryBrowseQuery>,
    hierarchy_request: Option<Task<()>>,
    search: String,
    filter: Option<GraphFilter>,
    expanded: HashSet<BrowseLocation>,
    /// Preserve visibility before the first click selects and opens a node.
    node_click: Option<(BrowseLocation, bool)>,
    expand_all: bool,
    layout_revision: u64,
    layout_key: Option<GraphKey>,
    layout_request: Option<Task<()>>,
    drawn: Option<CachedGraph>,
    /// The next arrow-key selection to centre after its children have loaded.
    center_for: Option<BrowseLocation>,
    /// Whether the initial layout has been framed in the viewport.
    camera_placed: bool,
    _subscriptions: [Subscription; 2],
}

impl gpui::EventEmitter<GraphTap> for BrowseGraph {}

impl BrowseGraph {
    pub(super) fn new(navigator: Entity<BrowseNavigator>, cx: &mut Context<Self>) -> Self {
        let subscriptions = [
            cx.subscribe(&navigator, |graph, _, loaded: &Loaded, cx| graph.listing_loaded(loaded.refresh, cx)),
            cx.observe(&navigator, |graph, _, cx| {
                graph.search_changed(cx);
            }),
        ];
        Self {
            navigator,
            hierarchy: None,
            hierarchy_query: None,
            hierarchy_request: None,
            focus: cx.focus_handle(),
            canvas: cx.new(|_| InfiniteCanvas::new(MIN_ZOOM, MAX_ZOOM)),
            search: String::new(),
            filter: None,
            expanded: HashSet::new(),
            node_click: None,
            expand_all: false,
            layout_revision: 0,
            layout_key: None,
            layout_request: None,
            drawn: None,
            center_for: None,
            camera_placed: false,
            _subscriptions: subscriptions,
        }
    }

    /// A new listing replaces the hierarchy when its query changed or it was
    /// refreshed; a new root also resets the expanded branches.
    fn listing_loaded(&mut self, refresh: bool, cx: &mut Context<Self>) {
        if self.navigator.read(cx).is_remote() {
            return;
        }
        let navigator = self.navigator.read(cx);
        let query = navigator.child_query(navigator.root());
        let opened: Vec<_> = std::iter::once(navigator.root()).chain(navigator.destination.path.iter().map(|crumb| crumb.id)).collect();
        let query_changed = self.hierarchy_query.as_ref() != Some(&query);
        if query_changed {
            if self.hierarchy_query.as_ref().is_some_and(|previous| previous.location != query.location) {
                self.expanded.clear();
                self.expand_all = false;
            }
            self.expanded.extend(opened);
        }
        if query_changed || refresh {
            self.hierarchy_query = Some(query);
            self.hierarchy = None;
            self.hierarchy_request = None;
            self.search = self.navigator.read(cx).graph_search().trim().to_lowercase();
            self.filter_hierarchy(cx);
        } else if !self.search_changed(cx) {
            self.select_visible(cx);
        }
    }

    /// Graph search filters the hierarchy here, without a browse request.
    fn search_changed(&mut self, cx: &mut Context<Self>) -> bool {
        let search = self.navigator.read(cx).graph_search().trim().to_lowercase();
        if self.search == search {
            return false;
        }
        self.search = search;
        self.filter_hierarchy(cx);
        true
    }

    /// Fetch lazily when the graph is shown. Expansion reuses this snapshot;
    /// explicit retry clears a cached failure without discarding successful data.
    fn load_hierarchy(&mut self, retry: bool, cx: &mut Context<Self>) {
        if retry && self.hierarchy.as_ref().is_some_and(Result::is_err) {
            self.hierarchy = None;
        }
        if self.hierarchy.is_some() || self.hierarchy_request.is_some() {
            return;
        }
        let Some(query) = self.hierarchy_query.clone() else { return };
        let library = self.navigator.read(cx).library().backend().clone();
        self.hierarchy_request = Some(cx.spawn(async move |graph, cx| {
            let result = library.browse_hierarchy(query.clone()).await;
            let _ = graph.update(cx, |graph, cx| {
                if graph.hierarchy_query.as_ref() != Some(&query) {
                    return;
                }
                graph.hierarchy_request = None;
                graph.hierarchy = Some(result.map(Arc::new).map_err(|error| {
                    log::warn!("Could not load graph hierarchy: {error}");
                    user_facing_error(&error, text!(browse::could_not_load_this_page_please_try_again)).into()
                }));
                graph.filter_hierarchy(cx);
            });
        }));
    }

    fn filter_hierarchy(&mut self, cx: &mut Context<Self>) {
        self.filter = self.hierarchy.as_ref().and_then(|result| result.as_ref().ok()).filter(|_| !self.search.is_empty()).map(|hierarchy| GraphFilter::new(hierarchy, &self.search));
        self.node_click = None;
        self.center_for = None;
        self.invalidate_layout();
        self.select_visible(cx);
        cx.notify();
    }

    /// A filtered-out selection falls back along its own ancestor path.
    fn selection_fallback(&self, path: &[BrowsePathSegment]) -> Option<Vec<BrowsePathSegment>> {
        let (Some(Ok(hierarchy)), Some(filter)) = (&self.hierarchy, &self.filter) else { return None };
        let location = path.last()?.id;
        let mut index = hierarchy.nodes.iter().position(|node| node.row.id == location)?;
        if filter.visible[index] {
            return None;
        }
        while !filter.visible[index] {
            index = hierarchy.nodes[index].parent?;
        }
        Some(hierarchy.path(index))
    }

    fn select_visible(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.selection_fallback(&self.navigator.read(cx).destination.path) {
            self.center_for = None;
            cx.emit(GraphTap::Select(path));
        }
    }

    fn expand_all(&mut self, cx: &mut Context<Self>) {
        self.expand_all = true;
        self.load_hierarchy(true, cx);
        self.invalidate_layout();
        cx.notify();
    }

    fn collapse_others(&mut self, cx: &mut Context<Self>) {
        self.expand_all = false;
        let navigator = self.navigator.read(cx);
        self.expanded = std::iter::once(navigator.root()).chain(navigator.destination.path.iter().map(|crumb| crumb.id)).collect();
        self.invalidate_layout();
        self.load_hierarchy(true, cx);
        cx.notify();
    }

    fn toggle_subtree(&mut self, location: BrowseLocation, collapse: bool, cx: &mut Context<Self>) {
        if !self.search.is_empty() {
            return;
        }
        let Some(Ok(hierarchy)) = self.hierarchy.clone() else { return };
        let Some(root) = hierarchy.nodes.iter().position(|node| node.row.id == location) else { return };
        if hierarchy.children(root).is_empty() {
            return;
        }
        // Keep other branches open when collapsing within an expanded graph.
        if self.expand_all {
            self.expanded.extend(hierarchy.nodes.iter().enumerate().filter(|(index, _)| !hierarchy.children(*index).is_empty()).map(|(_, node)| node.row.id));
            self.expand_all = false;
        }
        let mut pending = vec![root];
        while let Some(index) = pending.pop() {
            let node = &hierarchy.nodes[index];
            let children = hierarchy.children(index);
            if collapse {
                self.expanded.remove(&node.row.id);
            } else if !children.is_empty() {
                self.expanded.insert(node.row.id);
            }
            pending.extend(children);
        }
        self.center_for = None;
        self.invalidate_layout();
        cx.notify();
    }

    fn click_node(&mut self, location: BrowseLocation, click_count: usize, cx: &mut Context<Self>) {
        if click_count == 2 {
            if let Some((location, children_visible)) = self.node_click.take() {
                self.toggle_subtree(location, children_visible, cx);
            }
            return;
        }
        if click_count != 1 {
            return;
        }
        let Some(drawn) = &self.drawn else { return };
        let Some(index) = drawn.entries.iter().position(|entry| entry.location == location) else { return };
        // The root keeps its first level visible, so it toggles deeper levels.
        let children_visible = drawn.layout.nodes().iter().any(|node| if index == 0 { drawn.entries[node.node].depth > 1 } else { node.parent == Some(index) });
        self.node_click = Some((location, children_visible));
        if let Some(tap) = self.activate(index) {
            cx.emit(tap);
        }
    }

    pub(super) fn expansion_controls(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        components::row(components::topbar_action_gap(window))
            .child(
                components::icon_button("expand-graph-trees", text!(browse::expand_all_trees), IconName::Maximize)
                    .disabled(!self.search.is_empty() || self.expand_all && !self.hierarchy.as_ref().is_some_and(Result::is_err))
                    .loading(self.hierarchy_request.is_some())
                    .on_click(cx.listener(|graph, _, _, cx| graph.expand_all(cx))),
            )
            .child(components::icon_button("collapse-other-graph-trees", text!(browse::collapse_other_trees), IconName::Minimize).disabled(!self.search.is_empty()).on_click(cx.listener(|graph, _, _, cx| graph.collapse_others(cx))))
            .into_any_element()
    }

    pub(super) fn render_navigation(&mut self, controls: AnyElement, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let navigator = self.navigator.read(cx);
        let (kind, path) = (navigator.kind, navigator.destination.path.clone());
        let graph = self.render(kind, &path, window, cx);
        let focus = self.focus.clone();
        let graph = div().size_full().track_focus(&self.focus).on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| focus.focus(window, cx)).key_context("NavigationKeys").on_action(cx.listener(Self::on_navigation_key)).child(graph);
        let graph = crate::library::pages::with_retry_banner(
            graph.into_any_element(),
            self.hierarchy.as_ref().and_then(|result| result.as_ref().err()).cloned(),
            "retry-graph-expansion",
            cx.listener(|graph, _, _, cx| {
                graph.invalidate_layout();
                graph.load_hierarchy(true, cx);
                cx.notify();
            }),
        );
        components::browser_graph_viewport(graph, controls, self.filter.as_ref().is_some_and(|filter| !filter.has_matches), components::browser_theme(cx)).into_any_element()
    }

    fn invalidate_layout(&mut self) {
        self.layout_revision = self.layout_revision.wrapping_add(1);
        self.layout_key = None;
    }

    fn on_navigation_key(&mut self, key: &NavigationKey, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.key(*key) else { return cx.propagate() };
        if let (NavigationKey::Move(_), GraphTap::Select(path)) = (key, &action) {
            self.center_for = Some(path.last().map_or_else(|| self.navigator.read(cx).root(), |crumb| crumb.id));
        }
        cx.emit(action);
    }

    /// Arrows walk the hierarchy; Up/Down cross expanded branches at the same
    /// depth and on the same side. Page Up/Down move to the parent/first child.
    /// Enter opens the selected location in cards.
    fn key(&mut self, key: NavigationKey) -> Option<GraphTap> {
        let drawn = self.drawn.as_ref()?;
        let layout = &drawn.layout;
        let selection = *layout.path().last()?;
        let selected_node = layout.node(selection)?;
        let parent = selected_node.parent;
        if key == NavigationKey::PreviousPage {
            return self.activate(parent?);
        }
        if key == NavigationKey::NextPage {
            let child = layout.nodes().iter().find(|placed| placed.parent == Some(selection))?.node;
            return self.activate(child);
        }
        if let NavigationKey::Move(direction @ (CursorMove::Up | CursorMove::Down)) = key {
            parent?;
            let root_x = layout.node(0)?.center.x;
            // Every descendant belongs to its top-level branch's side, even
            // when its own label crosses the root's vertical axis.
            let branch_sides: HashMap<_, _> = layout.nodes().iter().filter(|placed| placed.parent == Some(0)).map(|placed| (placed.node, placed.center.x < root_x)).collect();
            let side_of = |node: usize| branch_sides.get(&drawn.entries[node].branch).copied();
            let side = side_of(selection)?;
            let depth = drawn.entries[selection].depth;
            let mut peers: Vec<_> = layout.nodes().iter().filter(|placed| drawn.entries[placed.node].depth == depth && side_of(placed.node) == Some(side)).collect();
            peers.sort_by(|a, b| a.center.y.total_cmp(&b.center.y).then_with(|| a.center.x.total_cmp(&b.center.x)).then_with(|| drawn.entries[a.node].location.cmp(&drawn.entries[b.node].location)));
            let index = peers.iter().position(|placed| placed.node == selection)?;
            let next = if direction == CursorMove::Down { (index + 1) % peers.len() } else { (index + peers.len() - 1) % peers.len() };
            return self.activate(peers[next].node);
        }
        let side = selected_node.side;
        let first_child = |direction: f32| layout.nodes().iter().find(|placed| placed.parent == Some(selection) && placed.side == direction).map(|placed| placed.node);
        let node = match key {
            NavigationKey::Move(CursorMove::Left) if selection == 0 => first_child(-1.0)?,
            NavigationKey::Move(CursorMove::Right) if selection == 0 => first_child(1.0)?,
            NavigationKey::Move(CursorMove::Left) if side < 0.0 => first_child(side)?,
            NavigationKey::Move(CursorMove::Right) if side < 0.0 => parent?,
            NavigationKey::Move(CursorMove::Left) => parent?,
            NavigationKey::Move(CursorMove::Right) => first_child(side)?,
            NavigationKey::Activate => return Some(GraphTap::Open),
            _ => return None,
        };
        self.activate(node)
    }

    fn activate(&mut self, node: usize) -> Option<GraphTap> {
        let drawn = self.drawn.as_ref()?;
        drawn.layout.node(node)?;
        // A pending or rejected layout can leave the previous selection on
        // screen. Clicking it must still allow returning to that location.
        let trail = entry_trail(&drawn.entries, node);
        if self.layout_key.as_ref().map_or(Some(&node) == drawn.layout.path().last(), |key| key.path == trail) {
            return None;
        }
        let location = drawn.entries[node].location;
        if self.search.is_empty() {
            self.expanded.insert(location);
        }
        self.center_for = None;
        Some(GraphTap::Select(trail))
    }

    /// The graph for `path` below `root`. Until every column along the path is
    /// known, the last graph drawn stays up.
    pub(super) fn render(&mut self, kind: BrowseKind, path: &[BrowsePathSegment], window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.load_hierarchy(false, cx);
        let hierarchy = self.hierarchy.as_ref().and_then(|result| result.as_ref().ok()).cloned();
        let path = self.selection_fallback(path).unwrap_or_else(|| path.to_vec());
        let (root, root_label) = (kind.root_location(), kind.root_label());
        let compact = components::WindowWidthClass::for_window(window).is_compact();
        let params = if compact { LayoutParams::compact() } else { LayoutParams::desktop() };
        let font_family = Theme::global(cx).font_family.clone();
        let key = GraphKey { revision: self.layout_revision, root, root_label: root_label.to_string(), path: path.clone(), compact, rem_size: window.rem_size(), font_family };
        self.layout_key = Some(key.clone());
        let needs_layout = self.drawn.as_ref().is_none_or(|drawn| drawn.key != key);
        // Keep a single layout in flight. New inputs replace the desired key;
        // a stale result is discarded before the newest graph is scheduled.
        if needs_layout
            && self.layout_request.is_none()
            && let Some((tree, entries, selection, root_sides)) = graph_tree(root, &root_label, &path, hierarchy.as_deref(), &self.expanded, self.expand_all, self.filter.as_ref())
        {
            // Font measurement belongs to the UI thread. Only topology and
            // measured boxes enter the background layout worker.
            let sizes: Vec<Size<f32>> = entries
                .iter()
                .map(|entry| {
                    let measured = entry.label.measure(window, cx);
                    size(f32::from(measured.width), f32::from(measured.height))
                })
                .collect();
            let layout = cx.background_executor().spawn(async move { graph_layout(&tree, selection, &root_sides, &sizes, &params) });
            self.layout_request = Some(cx.spawn(async move |graph, cx| {
                let layout = layout.await;
                let _ = graph.update(cx, |graph, cx| {
                    graph.layout_request = None;
                    if graph.layout_key.as_ref() == Some(&key) {
                        graph.drawn = Some(CachedGraph { key, layout: Arc::new(layout), entries: Arc::new(entries) });
                    }
                    cx.notify();
                });
            }));
        }
        if let Some(drawn) = &self.drawn
            && self.layout_key.as_ref() == Some(&drawn.key)
        {
            let location = path.last().map_or(root, |crumb| crumb.id);
            if !self.camera_placed || self.center_for == Some(location) {
                let layout = Arc::clone(&drawn.layout);
                self.place_camera(&layout, location, window, cx);
            }
        }
        let Some(drawn) = &self.drawn else {
            return components::infinite_canvas(&self.canvas).background(components::browser_theme(cx).page_bg).into_any_element();
        };
        let graph = cx.weak_entity();
        // A tap browses; a double-click toggles the subtree. A pan does not activate a node.
        let entries = Arc::clone(&drawn.entries);
        let canvas = self.canvas.clone();
        let node = move |placed: &PlacedNode| {
            let Some(entry) = entries.get(placed.node) else { return div().into_any_element() };
            let label = div().id(SharedString::from(format!("graph-node-{}", entry.location))).size_full().child(entry.label.view(placed.role));
            let (graph, canvas, location) = (graph.clone(), canvas.clone(), entry.location);
            label
                .on_click(move |event, _, cx| {
                    if canvas.read(cx).panned() {
                        return;
                    }
                    let _ = graph.update(cx, |graph, cx| {
                        graph.click_node(location, event.click_count(), cx);
                    });
                })
                .into_any_element()
        };
        div()
            .size_full()
            // Layout changes can move the first-clicked label before the second release.
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|graph, event: &MouseUpEvent, _, cx| {
                    if event.click_count == 2
                        && !graph.canvas.read(cx).panned()
                        && let Some((location, _)) = graph.node_click
                    {
                        graph.click_node(location, 2, cx);
                    }
                }),
            )
            .child(components::graph_canvas(&self.canvas, Arc::clone(&drawn.layout), node, cx))
            .into_any_element()
    }

    /// Centres an arrow-key selection, or frames the initial selection.
    /// Camera placement waits for the canvas's first layout.
    fn place_camera(&mut self, layout: &GraphLayout, location: BrowseLocation, window: &Window, cx: &mut App) {
        let Some(&selection) = layout.path().last() else { return };
        let Some(bounds) = self.canvas.read(cx).bounds else {
            window.request_animation_frame();
            return;
        };
        let camera = if self.center_for == Some(location) {
            let anchor = point(bounds.size.width / 2.0, bounds.size.height / 2.0);
            let Some(camera) = anchored_camera(layout, selection, anchor, self.canvas.read(cx).camera.zoom) else { return };
            camera
        } else {
            framing_camera(layout, Bounds::new(point(px(0.0), px(0.0)), bounds.size), components::WindowWidthClass::for_window(window).is_compact(), 1.0)
        };
        self.canvas.update(cx, |canvas, _| canvas.camera = camera);
        self.center_for = None;
        self.camera_placed = true;
    }
}

fn entry_trail(entries: &[GraphEntry], mut node: usize) -> Vec<BrowsePathSegment> {
    let mut trail = Vec::new();
    while let Some(parent) = entries[node].parent {
        let entry = &entries[node];
        trail.push(BrowsePathSegment { id: entry.location, name: entry.name.to_string() });
        node = parent;
    }
    trail.reverse();
    trail
}

/// Project expanded branches from one completed hierarchy into breadth-first order.
fn graph_tree(
    root: BrowseLocation, root_label: &str, path: &[BrowsePathSegment], hierarchy: Option<&BrowseHierarchy>, expanded: &HashSet<BrowseLocation>, expand_all: bool, filter: Option<&GraphFilter>,
) -> Option<(GraphTree, Vec<GraphEntry>, usize, Vec<bool>)> {
    let hierarchy = hierarchy.filter(|hierarchy| hierarchy.nodes.first().is_some_and(|node| node.row.id == root))?;
    // Sort complete root trees by book count, then alternate sides before
    // filtering visibility so expansion and search keep their assignments.
    let mut branches: Vec<_> = hierarchy.children(0).collect();
    branches.sort_unstable_by(|a, b| hierarchy.nodes[*b].row.book_count.cmp(&hierarchy.nodes[*a].row.book_count).then_with(|| a.cmp(b)));
    let mut root_sides = Vec::new();
    let selected_path: HashSet<_> = std::iter::once(root).chain(path.iter().map(|crumb| crumb.id)).collect();
    let selected = path.last().map_or(root, |crumb| crumb.id);
    let children_visible = |location| filter.is_some() || location == root || expand_all || expanded.contains(&location) || location != selected && selected_path.contains(&location);
    let label = |index: usize, name: SharedString| {
        let node = &hierarchy.nodes[index];
        let count = if children_visible(node.row.id) {
            let below: usize = hierarchy.children(index).filter(|child| filter.is_none_or(|filter| filter.visible[*child])).map(|child| hierarchy.nodes[child].row.book_count).sum();
            node.row.book_count.saturating_sub(below)
        } else {
            node.row.book_count
        };
        GraphLabel::new(name, Some(count))
    };
    let mut parents = vec![None];
    let name: SharedString = root_label.to_owned().into();
    let mut entries = vec![GraphEntry { label: label(0, name.clone()), name, location: root, parent: None, depth: 0, branch: 0 }];
    let mut sources = vec![0];
    let mut parent = 0;
    while parent < entries.len() {
        let location = entries[parent].location;
        if children_visible(location) {
            let children = hierarchy.children(sources[parent]);
            for position in 0..children.len() {
                let child = if parent == 0 { branches[position] } else { children.start + position };
                if filter.is_some_and(|filter| !filter.visible[child]) {
                    continue;
                }
                let row = &hierarchy.nodes[child].row;
                if filter.is_none() && row.book_count == 0 && !matches!(root, BrowseLocation::Folder(_)) && !selected_path.contains(&row.id) {
                    continue;
                }
                if parent == 0 {
                    root_sides.push(position % 2 == 0);
                }
                let index = entries.len();
                sources.push(child);
                parents.push(Some(parent));
                let name: SharedString = row.name.clone().into();
                entries.push(GraphEntry { label: label(child, name.clone()), name, location: row.id, parent: Some(parent), depth: entries[parent].depth + 1, branch: if parent == 0 { index } else { entries[parent].branch } });
            }
        }
        parent += 1;
    }
    let selection = entries.iter().position(|entry| entry.location == selected)?;
    let mut ancestor = selection;
    for crumb in path.iter().rev() {
        if entries[ancestor].location != crumb.id {
            return None;
        }
        ancestor = entries[ancestor].parent?;
    }
    if ancestor != 0 {
        return None;
    }
    Some((GraphTree::new(parents), entries, selection, root_sides))
}
