//! Group-aware paginator with declared child sizes.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod drag_preview;
mod element;
mod geometry;
mod identity;
mod layout_cache;
mod policy;
mod slots;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use gpui::prelude::*;
use gpui::profiler::Stage;
use gpui::{
    AnyElement, App, Bounds, Context, ElementId, EventEmitter, Font, Hsla, PAGE_SCROLL_DURATION, PAGE_WHEEL_REPEAT_INTERVAL as SCROLL_REPEAT_INTERVAL, Pixels, Point, Rems, Render, ScrollDelta, ScrollWheelEvent, SharedString, Size,
    SwipePreview, TouchPhase, TouchpadNavigation, WeakEntity, Window, div, ease_in_out, page_wheel_ready, point, touch_page_settle_duration, touch_page_settle_easing,
};
use web_time::Instant;

pub use drag_preview::PaginatorDragPreview;
use element::{PaginatorElement, PaginatorPage};
use identity::ItemPosition;
pub use slots::Slots as PaginatorSlots;
use slots::Slots;
pub type PaginatorChildren = Slots<PaginatorChild>;
pub use geometry::{GroupGeometry, group_geometry};
pub use identity::PaginatorPosition;
pub use policy::{PaginatorGroupPolicy, PaginatorSizing, PaginatorWidthPolicy};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaginatorAxis {
    Horizontal,
    Vertical,
}

/// One step of the keyboard cursor over the paginator's children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorMove {
    Left,
    Right,
    Up,
    Down,
}

/// Resolved at draw time so theme changes also update retained drag previews.
#[derive(Clone, Default)]
pub struct PaginatorStyle {
    pub marquee_fill: Hsla,
    pub marquee_border: Hsla,
}

type ResolveStyle = dyn Fn(&App) -> PaginatorStyle;
type RenderContent = dyn Fn(usize, &PaginatorState, &mut Window, &mut App) -> AnyElement;
type MeasureItem = dyn Fn(usize, &mut Window, &mut App) -> Pixels;
type MeasureHeight = dyn Fn(usize, Pixels, &PaginatorState, &mut Window, &mut App) -> Poll<Option<Pixels>>;
type ActivateItem = dyn Fn(usize, &mut Window, &mut App);
type ActivateChild = dyn Fn(&mut Window, &mut App);
type RetainContent = dyn Fn(Range<usize>, Option<&Window>, &mut App);

/// One renderer and resource owner for an installed result snapshot.
#[derive(Clone)]
pub struct PaginatorContent {
    render: Rc<RenderContent>,
    measure: Option<Rc<MeasureItem>>,
    measure_height: Option<Rc<MeasureHeight>>,
    activate: Option<Rc<ActivateItem>>,
    retain: Option<Rc<RetainContent>>,
}

impl Default for PaginatorContent {
    fn default() -> Self {
        Self::new(|_, _, _, _| div().into_any_element())
    }
}

impl PaginatorContent {
    pub fn new(render: impl Fn(usize, &PaginatorState, &mut Window, &mut App) -> AnyElement + 'static) -> Self {
        Self { render: Rc::new(render), measure: None, measure_height: None, activate: None, retain: None }
    }

    pub fn with_measure(mut self, measure: impl Fn(usize, &mut Window, &mut App) -> Pixels + 'static) -> Self {
        self.measure = Some(Rc::new(measure));
        self
    }

    /// Resolve natural heights before displaying a page. Pending content wakes
    /// the owner when its cover is ready; None retains the declared sizing.
    pub fn with_measure_height(mut self, measure: impl Fn(usize, Pixels, &PaginatorState, &mut Window, &mut App) -> Poll<Option<Pixels>> + 'static) -> Self {
        self.measure_height = Some(Rc::new(measure));
        self
    }

    pub fn on_activate(mut self, activate: impl Fn(usize, &mut Window, &mut App) + 'static) -> Self {
        self.activate = Some(Rc::new(activate));
        self
    }

    /// Keeps the measured page and its neighbors. An empty range with no
    /// window clears resources before this collection is replaced.
    pub fn on_retain(mut self, retain: impl Fn(Range<usize>, Option<&Window>, &mut App) + 'static) -> Self {
        self.retain = Some(Rc::new(retain));
        self
    }

    fn retain(&self, range: Range<usize>, window: Option<&Window>, cx: &mut App) {
        if let Some(retain) = &self.retain {
            retain(range, window, cx);
        }
    }
}

type ContextMenuHandler = dyn Fn(Option<SharedString>, Point<Pixels>, &mut Window, &mut App);

/// How far a press has to travel before it is a rubber band rather than a
/// click. Without it, every click on empty space would flicker a band.
const MARQUEE_THRESHOLD: f32 = 4.0;
const SWIPE_AXIS_LOCK_DISTANCE: f32 = 12.0;
const SWIPE_AXIS_DOMINANCE: f32 = 1.25;

#[derive(Default)]
struct PaginatorSwipe {
    x: f32,
    y: f32,
    axis: Option<PaginatorAxis>,
}

impl PaginatorSwipe {
    fn add(&mut self, x: f32, y: f32) {
        self.x += x;
        self.y += y;
        if self.axis.is_some() {
            return;
        }

        let x = self.x.abs();
        let y = self.y.abs();
        if x.max(y) < SWIPE_AXIS_LOCK_DISTANCE {
            return;
        }
        if x >= y * SWIPE_AXIS_DOMINANCE {
            self.axis = Some(PaginatorAxis::Horizontal);
        } else if y >= x * SWIPE_AXIS_DOMINANCE {
            self.axis = Some(PaginatorAxis::Vertical);
        }
    }
}

/// What the paginator knows about its children this frame, handed to each child
/// as it is drawn. The paginator owns the cursor, the selection and the drag
/// state; a child only has to look.
#[derive(Clone, Default)]
pub struct PaginatorState {
    pub cursor: Option<usize>,
    pub selection: BTreeSet<usize>,
    /// Whether a rubber band is sweeping; children suppress hover during it.
    pub marquee: bool,
    pub preview: bool,
    pub owner: Option<WeakEntity<Paginator>>,
    bounds: Rc<Vec<(usize, Bounds<Pixels>)>>,
    data: Rc<PaginatorData>,
    style: Option<Rc<ResolveStyle>>,
}

impl PaginatorState {
    fn style(&self, cx: &App) -> PaginatorStyle {
        self.style.as_ref().map_or_else(PaginatorStyle::default, |resolve| resolve(cx))
    }

    pub fn is_selected(&self, id: &SharedString) -> bool {
        self.data.indices.get(id).is_some_and(|index| self.selection.contains(index))
    }
    pub fn is_focused(&self, id: &SharedString) -> bool {
        self.cursor.and_then(|index| self.data.children.get(index)).and_then(|child| child.id.as_ref()) == Some(id)
    }
    pub fn hit_bounds(&self, id: &SharedString) -> Option<Rc<Cell<Bounds<Pixels>>>> {
        self.data.children.get(*self.data.indices.get(id)?)?.hit_bounds.clone()
    }
    pub fn target_ids(&self, id: &SharedString) -> Vec<SharedString> {
        self.data.target_ids(id, &self.selection)
    }
}

/// One immutable measurement snapshot, owned and replaced by the paginator.
struct MeasuredWidths {
    children_revision: usize,
    rem_size: Pixels,
    font: Font,
    widths: Rc<Slots<Pixels>>,
}

/// The children on screen before a refresh. They keep painting until the
/// replacement can lay out, so a scan batch does not blank the page.
#[derive(Clone)]
struct PreviousFrame {
    data: Rc<PaginatorData>,
    widths: Rc<Slots<Pixels>>,
    child_offset: usize,
    direction: AssignmentDirection,
}

fn measure_widths(data: &PaginatorData, window: &mut Window, cx: &mut App) -> Rc<Slots<Pixels>> {
    Rc::new(data.children.map_indexed(|index, child| match child.estimated_width {
        Some(width) => width.to_pixels(window.rem_size()),
        None => data.content.measure.as_ref().map_or(Pixels::ZERO, |measure| measure(index, window, cx)),
    }))
}

#[derive(Clone)]
pub struct PaginatorChild {
    id: Option<SharedString>,
    pub(crate) owns_cell: bool,
    estimated_width: Option<Rems>,
    sizing: Option<PaginatorSizing>,
    pub(crate) selection_start: bool,
    pub(crate) hit_bounds: Option<Rc<Cell<Bounds<Pixels>>>>,
}

impl PaginatorChild {
    pub fn new() -> Self {
        Self { id: None, owns_cell: false, estimated_width: None, sizing: None, selection_start: true, hit_bounds: None }
    }

    /// Declare this child's height without rendering it. Its row reserves the
    /// tallest child's height, while each child keeps its own size.
    pub fn with_sizing(mut self, sizing: PaginatorSizing) -> Self {
        self.sizing = Some(sizing);
        self
    }

    /// The rendered root fills its definite cell and clips its own contents,
    /// so it may paint outside them, such as a shadow into the gaps.
    pub fn with_own_cell(mut self) -> Self {
        self.owns_cell = true;
        self
    }

    /// Hit-test and select the painted entry, leaving its cell padding empty.
    pub fn with_hit_bounds(mut self, bounds: Rc<Cell<Bounds<Pixels>>>) -> Self {
        self.hit_bounds = Some(bounds);
        self
    }

    /// The item can be selected by a band started elsewhere, but cannot start one.
    pub fn prevent_selection_start(mut self) -> Self {
        self.selection_start = false;
        self
    }

    /// Stable identity used to retain selection and focus when results reorder.
    pub fn with_id(mut self, id: impl Into<SharedString>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// A cheap content-size estimate; no text shaping or extra layout pass.
    pub fn with_estimated_width(mut self, width: Rems) -> Self {
        self.estimated_width = Some(width);
        self
    }
}

pub struct PaginatorGroup {
    policy: PaginatorGroupPolicy,
    children: PaginatorChildren,
}

impl PaginatorGroup {
    pub fn new(policy: PaginatorGroupPolicy, children: impl IntoIterator<Item = PaginatorChild>) -> Self {
        Self::from_slots(policy, children.into_iter().collect())
    }

    pub fn from_slots(policy: PaginatorGroupPolicy, children: PaginatorChildren) -> Self {
        Self { policy, children }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct GroupSpan {
    pub(crate) policy: PaginatorGroupPolicy,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Default)]
pub(crate) struct PaginatorData {
    indices: HashMap<SharedString, usize>,
    pub(crate) groups: Vec<GroupSpan>,
    pub(crate) children: PaginatorChildren,
    content: PaginatorContent,
    measured_heights: RefCell<HashMap<usize, MeasuredHeight>>,
}

#[derive(Clone, Copy, PartialEq)]
struct MeasuredHeight {
    size: Size<Pixels>,
    rem_size: Pixels,
}

impl PaginatorData {
    fn target_ids(&self, id: &SharedString, selection: &BTreeSet<usize>) -> Vec<SharedString> {
        if self.indices.get(id).is_some_and(|index| selection.contains(index)) { selection.iter().filter_map(|&index| self.children.get(index)?.id.clone()).collect() } else { vec![id.clone()] }
    }

    fn position(&self, index: usize) -> Option<ItemPosition> {
        Some(ItemPosition { id: self.children.get(index)?.id.clone(), index })
    }
    fn resolve(&self, position: &ItemPosition) -> Option<usize> {
        match &position.id {
            Some(id) => self.indices.get(id).copied(),
            None => (!self.children.is_empty()).then_some(position.index.min(self.children.len().saturating_sub(1))),
        }
    }

    fn new(groups: impl IntoIterator<Item = PaginatorGroup>, content: PaginatorContent) -> Self {
        let mut spans = Vec::new();
        let mut children = Slots::default();
        for group in groups {
            if group.children.is_empty() {
                continue;
            }
            let start = children.len();
            children.append(group.children);
            spans.push(GroupSpan { policy: group.policy, start, end: children.len() });
        }
        let indices = children.stored().filter_map(|(index, child)| child.id.clone().map(|id| (id, index))).collect();
        Self { indices, groups: spans, children, content, ..Default::default() }
    }

    pub(crate) fn group_index_for_child(&self, child_index: usize) -> Option<usize> {
        let index = self.groups.partition_point(|group| group.end <= child_index);
        self.groups.get(index).is_some_and(|group| group.start <= child_index).then_some(index)
    }
}

/// A rubber band in flight. Both points are in window coordinates, which is
/// what the element reports its child bounds in.
#[derive(Clone, Copy)]
struct Marquee {
    anchor: Point<Pixels>,
    current: Point<Pixels>,
    /// A press only becomes a band once it has travelled far enough that it
    /// cannot be an ordinary click.
    active: bool,
}

impl Marquee {
    /// Corners are ordered here rather than by the caller: a band drawn up or
    /// to the left would otherwise have a negative size and intersect nothing.
    fn bounds(&self) -> Bounds<Pixels> {
        let top_left = point(self.anchor.x.min(self.current.x), self.anchor.y.min(self.current.y));
        let bottom_right = point(self.anchor.x.max(self.current.x), self.anchor.y.max(self.current.y));
        Bounds::from_corners(top_left, bottom_right)
    }
}

pub struct Paginator {
    id: SharedString,
    measurements: Option<MeasuredWidths>,
    previous_frame: Option<PreviousFrame>,
    layout_cache: Rc<RefCell<layout_cache::LayoutCache>>,
    warmed_page: Option<WarmedPage>,
    warm_request: Option<PageWarmup>,
    data: Rc<PaginatorData>,
    child_offset: usize,
    /// Index of the child holding the keyboard cursor, in flat child order.
    /// An index rather than a row and column, so it survives the window being
    /// resized under it — which changes the column count but not the order.
    cursor: Option<usize>,
    /// Height of the rows the visible page actually draws. Pages routinely come
    /// up short of the container — whole rows only — and the transition has to
    /// pan by this, not by the container, or the two pages separate.
    content_height: Option<Pixels>,
    direction: AssignmentDirection,
    visible_page: Option<VisiblePage>,
    /// Keep controls stable while refreshed children await layout.
    last_page_availability: (bool, bool),
    has_more: bool,
    /// A page turn waiting for items, with the revision before the request.
    pending_next: Option<(PaginatorAxis, usize)>,
    children_revision: usize,
    prefetched: Option<PrefetchKey>,
    animate_page_transitions: bool,
    flow_axis: PaginatorAxis,
    allow_vertical_navigation: bool,
    show_next_page_preview: bool,
    reserve_preview_space: bool,
    transition_sequence: usize,
    transition: Option<PageTransition>,
    swipe_preview: SwipePreview,
    /// Opt-in: pages that have nothing to do with a selection should not grow
    /// mouse handlers for one.
    selectable: bool,
    /// Start a selection band on unselected children as well as empty space.
    select_on_drag: bool,
    /// Answers a secondary click on the selection, or on the space between
    /// children. The paginator knows where its children are; what they mean,
    /// and what a menu should offer, is the page's.
    on_context_menu: Option<Rc<ContextMenuHandler>>,
    marquee: Option<Marquee>,
    /// Children the band has picked up, in flat child order. Indices are valid
    /// only for the current children; every path that replaces them clears it.
    selection: BTreeSet<usize>,
    /// Where the last painted frame put each visible child, in window
    /// coordinates. The element is the only place this is known, so it reports
    /// it back for hit-testing between frames and for anchoring a menu on the
    /// keyboard cursor.
    child_bounds: Rc<Vec<(usize, Bounds<Pixels>)>>,
    swipe: Option<PaginatorSwipe>,
    touchpad: TouchpadNavigation,
    last_wheel_turn: Option<Instant>,
    /// Times a page turn until its frame is drawn, when browse profiling is on.
    profile_turn: Option<Stage>,
    profile_target: Option<&'static str>,
    style: Option<Rc<ResolveStyle>>,
    secondary_click_on_release: Rc<dyn Fn(&Window) -> bool>,
}

#[derive(Clone)]
struct PageTransition {
    sequence: usize,
    direction: AssignmentDirection,
    axis: PaginatorAxis,
    outgoing_page: VisiblePage,
    outgoing_content_height: Option<Pixels>,
    started_at: Option<Instant>,
    drag_offset: Point<Pixels>,
    touch_duration: Option<Duration>,
}

struct PageWarmup {
    source: PrefetchKey,
    direction: AssignmentDirection,
    ready: Rc<Cell<bool>>,
}

struct WarmedPage {
    source: PrefetchKey,
    widths: Rc<Slots<Pixels>>,
    direction: AssignmentDirection,
    page: VisiblePage,
    content_height: Pixels,
}

/// Changes that matter to owners, independent of paginator-only redraws.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaginatorEvent {
    SelectionChanged,
    /// The displayed page or its readiness for loading more data changed.
    PageChanged,
    /// More items can fit, or a requested page needs more items.
    MoreItemsNeeded,
}

impl EventEmitter<PaginatorEvent> for Paginator {}

impl Paginator {
    fn invalidate_layout(&mut self) {
        self.layout_cache.borrow_mut().clear();
        self.prefetched = None;
        self.warmed_page = None;
        self.warm_request = None;
    }

    /// Recompute a child's height after asynchronous content changes.
    pub fn invalidate_child_height(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.data.measured_heights.borrow_mut().remove(&index).is_some() {
            self.invalidate_layout();
            cx.notify();
        }
    }

    pub fn drag_state(&self) -> PaginatorState {
        PaginatorState { cursor: self.cursor, selection: self.selection.clone(), marquee: self.marquee_active(), bounds: self.child_bounds.clone(), data: self.data.clone(), style: self.style.clone(), ..Default::default() }
    }

    pub fn new(id: impl Into<SharedString>) -> Self {
        let data = Rc::default();
        Self {
            id: id.into(),
            measurements: None,
            previous_frame: None,
            layout_cache: Rc::default(),
            warmed_page: None,
            warm_request: None,
            data,
            child_offset: 0,
            cursor: None,
            content_height: None,
            direction: AssignmentDirection::Forward,
            visible_page: None,
            last_page_availability: (false, false),
            has_more: false,
            pending_next: None,
            children_revision: 0,
            prefetched: None,
            animate_page_transitions: !cfg!(feature = "kobo"),
            flow_axis: PaginatorAxis::Vertical,
            allow_vertical_navigation: true,
            show_next_page_preview: true,
            reserve_preview_space: true,
            transition_sequence: 0,
            transition: None,
            swipe_preview: SwipePreview::default(),
            selectable: false,
            select_on_drag: false,
            on_context_menu: None,
            marquee: None,
            selection: BTreeSet::new(),
            child_bounds: Rc::new(Vec::new()),
            swipe: None,
            touchpad: TouchpadNavigation::repeating(SCROLL_REPEAT_INTERVAL),
            last_wheel_turn: None,
            profile_turn: None,
            profile_target: None,
            style: None,
            secondary_click_on_release: Rc::new(|_| false),
        }
    }

    pub fn with_style(mut self, resolve: impl Fn(&App) -> PaginatorStyle + 'static) -> Self {
        self.style = Some(Rc::new(resolve));
        self
    }

    /// Mobile menus wait for release so an item's long press can answer first.
    pub fn secondary_click_on_release(mut self, policy: impl Fn(&Window) -> bool + 'static) -> Self {
        self.secondary_click_on_release = Rc::new(policy);
        self
    }

    pub fn profile(mut self, target: &'static str) -> Self {
        self.profile_target = Some(target);
        self
    }

    /// Called at layout time, where inherited font and rem size are available.
    /// Elements and keyboard geometry only receive immutable width snapshots.
    pub(crate) fn measure_widths(&mut self, children_revision: usize, data: &PaginatorData, window: &mut Window, cx: &mut App) -> Rc<Slots<Pixels>> {
        let rem_size = window.rem_size();
        let font = window.text_style().font();
        if let Some(measured) = &self.measurements
            && measured.children_revision == children_revision
            && measured.rem_size == rem_size
            && measured.font == font
        {
            return measured.widths.clone();
        }
        let widths = measure_widths(data, window, cx);
        if children_revision == self.children_revision {
            self.measurements = Some(MeasuredWidths { children_revision, rem_size, font, widths: widths.clone() });
        }
        widths
    }

    /// Enables rubber-band and keyboard selection over the children.
    pub fn selectable(mut self) -> Self {
        self.selectable = true;
        self
    }

    pub fn select_on_drag(mut self) -> Self {
        self.selectable = true;
        self.select_on_drag = true;
        self
    }

    /// Handles a secondary click on the selection, with the child clicked, or
    /// on the space between children, with `None`.
    pub fn on_context_menu(mut self, handler: impl Fn(Option<SharedString>, Point<Pixels>, &mut Window, &mut App) + 'static) -> Self {
        self.on_context_menu = Some(Rc::new(handler));
        self
    }

    pub fn flow_axis(mut self, axis: PaginatorAxis) -> Self {
        self.flow_axis = axis;
        self
    }

    pub fn horizontal_only(mut self) -> Self {
        self.allow_vertical_navigation = false;
        self
    }

    pub fn next_page_preview(mut self, show: bool) -> Self {
        self.show_next_page_preview = show;
        self
    }

    /// Draw the next item only in leftover space, preserving the page's width.
    pub fn next_page_preview_in_remaining_space(mut self) -> Self {
        self.show_next_page_preview = true;
        self.reserve_preview_space = false;
        self
    }

    pub fn target_ids(&self, id: &SharedString) -> Vec<SharedString> {
        self.data.target_ids(id, &self.selection)
    }

    pub fn child_id(&self, index: usize) -> Option<&SharedString> {
        self.data.children.get(index)?.id.as_ref()
    }

    pub fn position(&self) -> PaginatorPosition {
        PaginatorPosition { cursor: self.cursor.and_then(|index| self.data.position(index)), anchor: self.data.position(self.child_anchor()), selection: self.selection.iter().filter_map(|&index| self.child_id(index).cloned()).collect() }
    }

    pub fn restore_position(&mut self, position: &PaginatorPosition, cx: &mut Context<Self>) {
        self.cursor = position.cursor.as_ref().and_then(|cursor| self.data.resolve(cursor));
        self.child_offset = position.anchor.as_ref().and_then(|anchor| self.data.resolve(anchor)).unwrap_or_else(|| position.anchor.as_ref().map_or(0, |anchor| anchor.index.min(self.data.children.len().saturating_sub(1))));
        let selection = position.selection.iter().filter_map(|id| self.data.indices.get(id).copied()).collect();
        self.set_selection(selection, cx);
        cx.notify();
    }

    /// Installs a listing update, then applies any saved navigation position.
    pub fn install_groups(&mut self, groups: impl IntoIterator<Item = PaginatorGroup>, content: PaginatorContent, refresh: bool, position: Option<&PaginatorPosition>, cx: &mut Context<Self>) {
        if refresh {
            self.refresh_groups(groups, content, cx);
        } else {
            self.set_groups(groups, content, false, cx);
        }
        if let Some(position) = position {
            self.restore_position(position, cx);
        }
    }

    /// Replaces the children while staying where the reader was.
    ///
    /// A background refresh — a finished download, a scanner batch — is not a
    /// navigation, so it must not send the reader back to the first page.
    /// Identified children retain their cursor and selection across reordering.
    /// Other children retain the positional offset and cursor.
    pub fn refresh_groups(&mut self, groups: impl IntoIterator<Item = PaginatorGroup>, content: PaginatorContent, cx: &mut Context<Self>) {
        let mut position = self.position();
        // At the beginning, show newly prepended folders or books instead of
        // following the old first item past them. Later pages keep their anchor.
        if self.child_anchor() == 0 && self.direction == AssignmentDirection::Forward {
            position.anchor = None;
        }
        let direction = self.direction;
        // A page turn already in flight survives too, for the same reason. The
        // keystroke that walks the cursor onto the next page is followed by a
        // refresh — rebuilding the rows is what carries the move into their
        // headings — and cancelling here would leave that turn the only one
        // that never animates. The outgoing page's height rides along with it,
        // so a backward turn still pans by a measured page rather than a guess.
        let page_availability = (self.has_previous(), self.has_next());
        let transition = self.transition.take();
        let content_height = self.content_height;
        let pending_next = self.pending_next;
        // Compare the restored selection with the original, not the temporary
        // empty selection used while replacing the groups.
        let selection = std::mem::take(&mut self.selection);
        self.set_groups(groups, content, true, cx);
        self.selection = selection;
        self.restore_position(&position, cx);
        self.direction = direction;
        self.transition = transition;
        self.content_height = content_height;
        self.pending_next = pending_next;
        if !self.data.children.is_empty() {
            self.last_page_availability = page_availability;
        }
    }

    fn set_groups(&mut self, groups: impl IntoIterator<Item = PaginatorGroup>, content: PaginatorContent, keep_painted: bool, cx: &mut Context<Self>) {
        let kept = if keep_painted {
            self.previous_frame.take().or_else(|| self.measurements.as_ref().map(|measured| PreviousFrame { data: self.data.clone(), widths: measured.widths.clone(), child_offset: self.child_offset, direction: self.direction }))
        } else {
            self.drop_previous_frame(cx);
            None
        };
        if !kept.as_ref().is_some_and(|frame| Rc::ptr_eq(&frame.data, &self.data)) {
            self.data.content.retain(0..0, None, cx);
        }
        self.previous_frame = kept;
        self.data = Rc::new(PaginatorData::new(groups, content));
        self.measurements = None;
        self.child_offset = 0;
        self.pending_next = None;
        // The children are different books now, so a retained index would point
        // the cursor at something the reader never put it on.
        self.cursor = None;
        self.set_selection(BTreeSet::new(), cx);
        self.marquee = None;
        self.child_bounds = Rc::new(Vec::new());
        self.content_height = None;
        self.direction = AssignmentDirection::Forward;
        self.visible_page = None;
        self.last_page_availability = (false, false);
        self.children_revision = self.children_revision.wrapping_add(1);
        self.invalidate_layout();
        self.cancel_page_transition();
        self.swipe = None;
        cx.notify();
    }

    fn drop_previous_frame(&mut self, cx: &mut Context<Self>) {
        if let Some(previous) = self.previous_frame.take() {
            previous.data.content.retain(0..0, None, cx);
        }
    }

    pub fn previous_with_axis(&mut self, axis: PaginatorAxis, cx: &mut Context<Self>) -> bool {
        self.turn_page(AssignmentDirection::Backward, axis, cx)
    }

    pub fn show_last_page(&mut self, cx: &mut Context<Self>) {
        self.pending_next = None;
        self.child_offset = self.data.children.len().saturating_sub(1);
        self.direction = AssignmentDirection::Backward;
        self.visible_page = None;
        self.prefetched = None;
        self.cancel_page_transition();
        cx.notify();
    }

    pub fn show_first_page(&mut self, cx: &mut Context<Self>) {
        self.pending_next = None;
        self.child_offset = 0;
        self.direction = AssignmentDirection::Forward;
        self.visible_page = None;
        self.prefetched = None;
        self.cancel_page_transition();
        cx.notify();
    }

    pub fn next_with_axis(&mut self, axis: PaginatorAxis, cx: &mut Context<Self>) -> bool {
        self.turn_page(AssignmentDirection::Forward, axis, cx)
    }

    /// The owner can append more items to the current list.
    pub fn set_has_more(&mut self, has_more: bool, cx: &mut Context<Self>) {
        if self.has_more != has_more {
            self.has_more = has_more;
            cx.emit(PaginatorEvent::PageChanged);
            cx.notify();
        }
        if let Some((axis, revision)) = self.pending_next
            && self.page_turn_ready()
        {
            if self.visible_page.is_some_and(|page| page.last_child + 1 < self.data.children.len()) {
                self.pending_next = None;
                self.next_with_axis(axis, cx);
            } else if !has_more && self.children_revision != revision {
                self.pending_next = None;
            }
        }
        if has_more && ((self.pending_next.is_some() && self.page_turn_ready()) || self.needs_more_content()) {
            self.request_more(cx);
        }
    }

    fn request_more(&mut self, cx: &mut Context<Self>) -> bool {
        if self.has_more {
            self.has_more = false;
            cx.emit(PaginatorEvent::MoreItemsNeeded);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn turn_page(&mut self, direction: AssignmentDirection, axis: PaginatorAxis, cx: &mut Context<Self>) -> bool {
        if direction == AssignmentDirection::Backward {
            self.pending_next = None;
        }
        if !self.allows_axis(axis) || self.transition.is_some() {
            return false;
        }
        let Some(page) = self.visible_page else {
            return self.data.children.is_empty() && direction == AssignmentDirection::Forward && self.request_more(cx);
        };
        let Some(offset) = page.adjacent_offset(direction, self.data.children.len()) else {
            if direction == AssignmentDirection::Forward && self.has_more {
                self.pending_next = (!self.needs_more_content()).then_some((axis, self.children_revision));
                return self.request_more(cx);
            }
            return false;
        };
        self.pending_next = None;
        self.clear_selection(cx);
        self.capture_page_transition(direction, axis, page);
        let warmed = self
            .warmed_page
            .take()
            .filter(|warmed| warmed.direction == direction && self.prefetched.as_ref() == Some(&warmed.source) && self.measurements.as_ref().is_some_and(|measurements| Rc::ptr_eq(&measurements.widths, &warmed.widths)));
        self.child_offset = offset;
        self.direction = direction;
        self.visible_page = None;
        if let Some(warmed) = warmed {
            self.content_height = Some(warmed.content_height);
            self.update_visible_page(self.children_revision, Some(warmed.page));
            cx.emit(PaginatorEvent::PageChanged);
        }
        self.prefetched = None;
        self.maybe_start_page_transition(cx);
        if let Some(target) = self.profile_target
            && let Some(previous) = self.profile_turn.replace(Stage::deferred(target, "page turn to rendered frame"))
        {
            previous.cancel();
        }
        cx.notify();
        true
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn selection(&self) -> &BTreeSet<usize> {
        &self.selection
    }

    /// A keyboard menu acts on the selection before the previous cursor.
    pub fn context_menu_index(&self) -> Option<usize> {
        self.selection.iter().next().copied().or_else(|| self.cursor())
    }

    /// Where the last painted frame put a child, for anchoring a menu opened
    /// from the keyboard rather than from a pointer.
    pub fn child_bounds(&self, child_index: usize) -> Option<Bounds<Pixels>> {
        self.child_bounds.iter().find(|(index, _)| *index == child_index).map(|(_, bounds)| *bounds)
    }

    fn set_selection(&mut self, selection: BTreeSet<usize>, cx: &mut Context<Self>) {
        if !selection.is_empty() {
            self.cursor = None;
        }
        if self.selection != selection {
            self.selection = selection;
            cx.emit(PaginatorEvent::SelectionChanged);
        }
    }

    /// Drops the selection, reporting whether there was one. Every path that
    /// invalidates the indices — new children, a page turn, the keyboard cursor
    /// moving — goes through here.
    pub fn select_ids(&mut self, ids: &[SharedString], cx: &mut Context<Self>) {
        self.set_selection(ids.iter().filter_map(|id| self.data.indices.get(id).copied()).collect(), cx);
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) -> bool {
        if self.selection.is_empty() && self.marquee.is_none() {
            return false;
        }
        self.set_selection(BTreeSet::new(), cx);
        self.marquee = None;
        cx.notify();
        true
    }

    pub(crate) fn set_child_bounds(&mut self, bounds: Rc<Vec<(usize, Bounds<Pixels>)>>) {
        // Reported every frame from prepaint, so this deliberately does not
        // notify: it is a record of the frame that was just drawn, not a change
        // to anything drawn from.
        self.child_bounds = bounds;
    }

    pub(crate) fn begin_marquee(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.clear_selection(cx);
        self.marquee = Some(Marquee { anchor: position, current: position, active: false });
    }

    pub(crate) fn drag_marquee(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(marquee) = self.marquee.as_mut() else { return };
        marquee.current = position;
        if !marquee.active {
            let travelled = f32::from(position.x - marquee.anchor.x).abs().max(f32::from(position.y - marquee.anchor.y).abs());
            if travelled < MARQUEE_THRESHOLD {
                return;
            }
            marquee.active = true;
        }
        let band = marquee.bounds();
        let selection = self.child_bounds.iter().filter(|(_, bounds)| bounds.intersects(&band)).map(|(index, _)| *index).collect();
        self.set_selection(selection, cx);
        cx.notify();
    }

    /// Ends the drag, keeping whatever it picked up.
    pub(crate) fn end_marquee(&mut self, cx: &mut Context<Self>) {
        if self.marquee.take().is_some() {
            cx.notify();
        }
    }

    fn marquee_bounds(&self) -> Option<Bounds<Pixels>> {
        self.marquee.filter(|marquee| marquee.active).map(|marquee| marquee.bounds())
    }

    /// Whether a rubber-band drag is sweeping, suppressing child hover.
    pub fn marquee_active(&self) -> bool {
        self.marquee.is_some_and(|marquee| marquee.active)
    }

    fn child_anchor(&self) -> usize {
        self.visible_page.map_or(self.child_offset, |page| page.first_child)
    }

    /// Columns a group is laid out at, for the width the element last used.
    ///
    /// Geometry is a pure function of width and rem size, and the prefetch key
    /// the element already reports carries both, so cursor movement needs
    /// nothing published beyond what the element publishes today.
    fn columns_for_group(&self, group_index: usize) -> usize {
        let Some(key) = self.prefetched.as_ref() else {
            return 1;
        };
        geometry::group_geometries(&self.data, key.width, key.rem_size).get(group_index).map_or(1, |geometry| geometry.columns.max(1))
    }

    /// Moves the keyboard cursor, turning the page when it walks off the edge.
    /// Returns whether anything moved, so the caller knows to swallow the key.
    pub fn move_cursor(&mut self, movement: CursorMove, cx: &mut Context<Self>) -> bool {
        if self.data.children.is_empty() || self.transition.is_some() {
            return false;
        }
        // Arrow keys hand the page back to the cursor: one item, moved
        // deliberately, rather than whatever a band happened to sweep up.
        self.clear_selection(cx);
        let Some(current) = self.cursor else {
            // The first arrow key places the cursor rather than moving it, so
            // no keystroke is spent adopting a position the reader can see.
            return self.place_cursor(self.visible_page.map_or(0, |page| page.first_child), cx);
        };
        let Some(target) = self.cursor_target(current, movement) else {
            let direction = match movement {
                CursorMove::Left | CursorMove::Up => AssignmentDirection::Backward,
                CursorMove::Right | CursorMove::Down => AssignmentDirection::Forward,
            };
            return self.turn_page(direction, self.flow_axis, cx);
        };
        self.place_cursor(target, cx)
    }

    fn cursor_target(&self, current: usize, movement: CursorMove) -> Option<usize> {
        let last = self.data.children.len().checked_sub(1)?;
        match movement {
            // Left and right walk the flat child order, so stepping right off
            // the last folder lands on the first book: reading order, and the
            // order the groups were declared in.
            CursorMove::Left => current.checked_sub(1),
            CursorMove::Right => (current < last).then_some(current + 1),
            CursorMove::Up | CursorMove::Down => self.vertical_cursor_target(current, movement),
        }
    }

    /// Follow the rendered rows, choosing the closest horizontal position.
    fn vertical_cursor_target(&self, current: usize, movement: CursorMove) -> Option<usize> {
        let key = self.prefetched.as_ref()?;
        let widths = &self.measurements.as_ref()?.widths;
        let geometries = geometry::group_geometries(&self.data, key.width, key.rem_size);
        // Match the visible page's packing, including a restored partial row.
        let start = self.visible_page.map_or(0, |page| page.first_child);
        let mut rows = if start == 0 { Vec::new() } else { geometry::page_rows(&self.data, widths, &geometries, AssignmentDirection::Backward, start - 1, key.height, key.rem_size) };
        let mut following = geometry::forward_rows(&self.data, widths, &geometries, start, key.rem_size);
        let mut next = start;
        while next <= current {
            let row = following.next()?;
            next = row.items.last()?.child_index + 1;
            rows.push(row);
        }
        if movement == CursorMove::Down {
            rows.extend(following.next());
        }
        let row_index = rows.iter().position(|row| row.items.iter().any(|item| item.child_index == current))?;
        let current_item = rows[row_index].items.iter().find(|item| item.child_index == current)?;
        let center = current_item.bounds.center().x;
        let target_row = match movement {
            CursorMove::Up => row_index.checked_sub(1)?,
            CursorMove::Down => row_index + 1,
            _ => return None,
        };
        rows.get(target_row)?
            .items
            .iter()
            .min_by(|a, b| {
                let distance = |item: &geometry::PageItem| f32::from(item.bounds.center().x - center).abs();
                distance(a).total_cmp(&distance(b))
            })
            .map(|item| item.child_index)
    }

    /// What Enter on the cursor would do, handed out rather than run.
    ///
    /// Activating a child navigates, and navigation can complete synchronously —
    /// a location that needs no query, such as a book's own page — which comes
    /// straight back through the page to the paginator to install new groups.
    /// Running the activation while the paginator is leased is a panic, so the
    /// caller takes this, lets go, and only then calls it.
    pub fn cursor_activation(&self) -> Option<Rc<ActivateChild>> {
        let index = self.cursor?;
        let activate = self.data.content.activate.clone()?;
        Some(Rc::new(move |window, cx| activate(index, window, cx)))
    }

    fn place_cursor(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(last) = self.data.children.len().checked_sub(1) else {
            return false;
        };
        let index = index.min(last);
        if self.cursor == Some(index) {
            return false;
        }
        self.cursor = Some(index);
        // Walking off the page is what turns it: one step past the last row
        // lands on the first row of the next page, so paging is a consequence
        // of moving rather than a second gesture.
        if let Some(page) = self.visible_page {
            if index < page.first_child {
                self.previous_with_axis(self.flow_axis, cx);
            } else if index > page.last_child {
                self.next_with_axis(self.flow_axis, cx);
            }
        }
        cx.notify();
        true
    }

    pub fn is_empty(&self) -> bool {
        self.data.children.is_empty()
    }

    /// Whether a loaded page exists before this page.
    /// Unlike `can_previous`, this remains stable while a transition runs.
    pub fn has_previous(&self) -> bool {
        self.visible_page.or_else(|| self.transition.as_ref().map(|transition| transition.outgoing_page)).map_or(self.last_page_availability.0, |page| page.first_child > 0)
    }

    /// Whether a loaded page or more items exist after this page.
    /// Unlike `can_next`, this remains stable while a transition runs.
    pub fn has_next(&self) -> bool {
        self.has_more || self.visible_page.or_else(|| self.transition.as_ref().map(|transition| transition.outgoing_page)).map_or(self.last_page_availability.1, |page| page.last_child.saturating_add(1) < self.data.children.len())
    }

    /// Defer asynchronous page turns until layout and any animation settle.
    pub fn page_turn_ready(&self) -> bool {
        self.visible_page.is_some() && self.transition.is_none()
    }

    /// Whether more children can fit on the last loaded page.
    fn needs_more_content(&self) -> bool {
        if self.is_empty() {
            return true;
        }
        let (Some(key), Some(measurements), Some(height)) = (&self.prefetched, &self.measurements, self.content_height) else { return false };
        if !self.page_turn_ready() || key.page.last_child + 1 != self.data.children.len() {
            return false;
        }
        let geometries = geometry::group_geometries(&self.data, key.width, key.rem_size);
        let Some(row) = geometry::forward_rows(&self.data, &measurements.widths, &geometries, key.page.first_child, key.rem_size).last() else { return false };
        let group = self.data.groups[row.group_index];
        let geometry = geometries[row.group_index];
        let room_in_row = if group.policy.intrinsic {
            row.items.last().is_some_and(|item| item.bounds.right() + geometry.column_gap + item.bounds.size.width <= geometry.leading + geometry.child_width)
        } else {
            (group.end - group.start) % geometry.columns != 0
        };
        room_in_row || height + group.policy.row_gap + row.height <= key.height
    }

    pub fn page_child_range(&self) -> Option<Range<usize>> {
        let page = self.visible_page?;
        Some(page.first_child..page.last_child.saturating_add(1).min(self.data.children.len()))
    }

    /// Measured page plus its next-item preview, for lazy section book reads.
    pub fn visible_child_range(&self) -> Option<Range<usize>> {
        self.page_child_range().map(|range| range.start..range.end.saturating_add(1).min(self.data.children.len()))
    }

    pub fn adjacent_child_range(&self, next: bool) -> Option<Range<usize>> {
        let page = self.visible_page?;
        let columns = self.data.group_index_for_child(page.first_child).map_or(1, |group| self.columns_for_group(group));
        let count = page.last_child.saturating_sub(page.first_child).saturating_add(1).max(columns);
        if next {
            let start = page.last_child.checked_add(1)?;
            (start < self.data.children.len()).then(|| start..start.saturating_add(count).saturating_add(1).min(self.data.children.len()))
        } else {
            let end = page.first_child;
            (end > 0).then(|| end.saturating_sub(count)..end.saturating_add(1).min(self.data.children.len()))
        }
    }

    fn set_visible_page(&mut self, children_revision: usize, visible_page: Option<VisiblePage>, cx: &mut Context<Self>) {
        if !self.update_visible_page(children_revision, visible_page) {
            return;
        }
        self.maybe_start_page_transition(cx);
        cx.emit(PaginatorEvent::PageChanged);
        cx.notify();
    }

    fn allows_axis(&self, axis: PaginatorAxis) -> bool {
        matches!(axis, PaginatorAxis::Horizontal) || self.allow_vertical_navigation
    }

    fn capture_page_transition(&mut self, direction: AssignmentDirection, axis: PaginatorAxis, page: VisiblePage) {
        if !self.animate_page_transitions {
            return;
        }
        self.transition_sequence = self.transition_sequence.wrapping_add(1);
        self.transition =
            Some(PageTransition { sequence: self.transition_sequence, direction, axis, outgoing_page: page, outgoing_content_height: self.content_height, started_at: None, drag_offset: Point::default(), touch_duration: None });
    }

    fn maybe_start_page_transition(&mut self, cx: &mut Context<Self>) {
        // The element reports a visible page only once it has laid one out,
        // so this being set is the signal that the incoming page is ready.
        if self.visible_page.is_none() {
            return;
        }
        let Some(transition) = self.transition.as_mut() else {
            return;
        };
        if transition.started_at.is_some() {
            return;
        }
        if cx.reduce_motion() {
            self.cancel_page_transition();
            return;
        }

        transition.started_at = Some(Instant::now());
    }

    fn cancel_page_transition(&mut self) -> bool {
        let readiness_changed = self.transition.take().is_some() && self.visible_page.is_some();
        self.warm_request = None;
        self.swipe_preview.clear();
        readiness_changed
    }

    #[cfg(not(feature = "mobile"))]
    fn handle_mouse_wheel(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(event.delta, ScrollDelta::Pixels(_)) || self.touchpad.is_active() || matches!(event.delta, ScrollDelta::Lines(delta) if delta.x.abs() > delta.y.abs()) {
            let vertical = match event.delta {
                ScrollDelta::Pixels(delta) => delta.y.abs() >= delta.x.abs(),
                ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => delta.y.abs() >= delta.x.abs(),
            };
            if !self.allow_vertical_navigation && vertical {
                return;
            }
            if let Some(travel) = self.touchpad.update(event) {
                let (axis, delta) = if travel.x != 0.0 { (PaginatorAxis::Horizontal, travel.x) } else { (PaginatorAxis::Vertical, travel.y) };
                if self.allows_axis(axis) {
                    if delta < 0.0 {
                        self.next_with_axis(axis, cx);
                    } else {
                        self.previous_with_axis(axis, cx);
                    }
                }
            }
            cx.stop_propagation();
            return;
        }
        if self.flow_axis != PaginatorAxis::Vertical || !self.allows_axis(PaginatorAxis::Vertical) {
            return;
        }
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => f32::from(delta.y),
            ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => delta.y,
        };
        if !delta.is_finite() || delta == 0.0 {
            return;
        }

        // Only fresh input can turn a page. Nothing is queued during the
        // throttle interval or animation, so stopping input stops navigation.
        let now = Instant::now();
        if !page_wheel_ready(self.last_wheel_turn, self.transition.is_some(), now) {
            cx.stop_propagation();
            return;
        }
        let turned = match wheel_direction(delta) {
            Some(AssignmentDirection::Forward) => self.next_with_axis(PaginatorAxis::Vertical, cx),
            Some(AssignmentDirection::Backward) => self.previous_with_axis(PaginatorAxis::Vertical, cx),
            None => false,
        };
        if turned {
            self.last_wheel_turn = Some(now);
        }
        cx.stop_propagation();
    }

    fn update_visible_page(&mut self, children_revision: usize, visible_page: Option<VisiblePage>) -> bool {
        if self.children_revision != children_revision {
            return false;
        }
        let consumed_backward = if let (AssignmentDirection::Backward, Some(page)) = (self.direction, visible_page) {
            self.child_offset = page.first_child;
            self.direction = AssignmentDirection::Forward;
            true
        } else {
            false
        };
        if self.visible_page == visible_page && !consumed_backward {
            return false;
        }
        self.visible_page = visible_page;
        self.last_page_availability = visible_page.map_or((false, false), |page| (page.first_child > 0, page.last_child.saturating_add(1) < self.data.children.len()));
        // A cursor the reader can no longer see is not a selection. Turning the
        // page with the wheel leaves it behind, so it is dropped here rather
        // than dragged along invisibly; walking the cursor off the edge turns
        // the page to follow it, so that cursor lands inside the new page and
        // is kept.
        if let (Some(cursor), Some(page)) = (self.cursor, visible_page)
            && (cursor < page.first_child || cursor > page.last_child)
        {
            self.cursor = None;
        }
        true
    }

    fn set_content_height(&mut self, children_revision: usize, content_height: Pixels, cx: &mut Context<Self>) {
        if self.children_revision != children_revision || self.content_height == Some(content_height) {
            return;
        }
        self.content_height = Some(content_height);
        cx.emit(PaginatorEvent::PageChanged);
        // A settled page has already painted at this height. Only an active
        // vertical pan uses it to change what the next frame draws.
        if self.transition.is_some() {
            cx.notify();
        }
    }

    fn update_prefetched(&mut self, key: PrefetchKey, cx: &mut Context<Self>) -> bool {
        if self.children_revision != key.children_revision || self.prefetched.as_ref() == Some(&key) {
            return false;
        }
        self.prefetched = Some(key);
        cx.emit(PaginatorEvent::PageChanged);
        true
    }

    fn handle_swipe(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Kobo page buttons arrive as one completed page request, without a
        // finger-down event. They must not depend on an active swipe or focus.
        if let ScrollDelta::Pages(delta) = event.delta {
            let had_swipe = self.swipe.take().and_then(|swipe| swipe.axis).is_some_and(|axis| self.allows_axis(axis));
            let (axis, delta) = if delta.x.abs() > delta.y.abs() { (PaginatorAxis::Horizontal, delta.x) } else { (PaginatorAxis::Vertical, delta.y) };
            let turn = (self.allows_axis(axis) && delta.is_finite() && delta != 0.0).then_some(delta);
            if turn.is_some() || had_swipe {
                self.finish_swipe(axis, turn, had_swipe, window, cx);
            }
            return;
        }
        let ScrollDelta::Pixels(delta) = event.delta else {
            if matches!(event.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                self.swipe = None;
            }
            return;
        };
        let x = f32::from(delta.x);
        let y = f32::from(delta.y);

        match event.touch_phase {
            TouchPhase::Started | TouchPhase::Moved => {
                if event.touch_phase == TouchPhase::Started {
                    // A fresh drag supersedes any previous settle animation.
                    if self.cancel_page_transition() {
                        cx.emit(PaginatorEvent::PageChanged);
                    }
                    self.swipe = Some(PaginatorSwipe::default());
                }
                let Some(swipe) = self.swipe.as_mut() else {
                    return;
                };
                swipe.add(x, y);
                let axis = swipe.axis;
                let travel = match axis {
                    Some(PaginatorAxis::Horizontal) => point(swipe.x, 0.0),
                    _ => point(0.0, swipe.y),
                };
                if axis.is_some_and(|axis| self.allows_axis(axis)) {
                    if !cfg!(feature = "kobo") && self.swipe_preview.drag(travel, window) {
                        cx.notify();
                    }
                    cx.stop_propagation();
                }
            }
            TouchPhase::Ended => {
                let Some(mut swipe) = self.swipe.take() else {
                    return;
                };
                swipe.add(x, y);
                let Some(axis) = swipe.axis.filter(|axis| self.allows_axis(*axis)) else {
                    return;
                };

                let distance = match axis {
                    PaginatorAxis::Horizontal => swipe.x,
                    PaginatorAxis::Vertical => swipe.y,
                };
                self.finish_swipe(axis, (distance.is_finite() && distance != 0.0).then_some(distance), true, window, cx);
            }
            TouchPhase::Cancelled => {
                self.swipe_preview.settle();
                cx.notify();
                if self.swipe.take().and_then(|swipe| swipe.axis).is_some_and(|axis| self.allows_axis(axis)) {
                    cx.stop_propagation();
                }
            }
        }
    }

    /// A qualifying release turns a page; every other consumed release settles
    /// back in place. Hardware requests use the normal page animation unless
    /// they finish a live drag.
    fn finish_swipe(&mut self, axis: PaginatorAxis, turn_delta: Option<f32>, dragged: bool, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.swipe_preview.offset(window, cx);
        let page_width = self.prefetched.as_ref().map_or(window.viewport_size().width, |key| key.width);
        let turned = turn_delta.is_some_and(|delta| if delta < 0.0 { self.next_with_axis(axis, cx) } else { self.previous_with_axis(axis, cx) });
        if turned {
            if let Some(transition) = self.transition.as_mut() {
                transition.drag_offset = offset;
                let extent = if axis == PaginatorAxis::Horizontal {
                    page_width
                } else if transition.direction == AssignmentDirection::Backward {
                    self.content_height.unwrap_or(window.viewport_size().height)
                } else {
                    transition.outgoing_content_height.unwrap_or(window.viewport_size().height)
                };
                let distance = if axis == PaginatorAxis::Horizontal { offset.x } else { offset.y };
                transition.touch_duration = dragged.then(|| touch_page_settle_duration(extent - distance.abs(), extent));
            }
            self.swipe_preview.clear();
        } else {
            self.swipe_preview.settle();
        }
        cx.notify();
        cx.stop_propagation();
    }
}

impl Render for Paginator {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if cx.reduce_motion() && self.cancel_page_transition() {
            cx.emit(PaginatorEvent::PageChanged);
        }
        if let Some(stage) = self.profile_turn.take() {
            window.on_next_frame(move |_, _| stage.finish("rendered"));
        }
        let id = ElementId::from(self.id.clone());
        let child_count = self.data.children.len();
        let child_offset = self.child_offset.min(child_count.saturating_sub(1));
        let rendered_transition = self.transition.clone().and_then(|transition| {
            let progress = transition.started_at.map(|started_at| started_at.elapsed().as_secs_f32() / transition.touch_duration.unwrap_or(PAGE_SCROLL_DURATION).as_secs_f32());
            if progress.is_some_and(|progress| progress >= 1.0) {
                self.transition = None;
                cx.emit(PaginatorEvent::PageChanged);
                cx.notify();
                None
            } else {
                if progress.is_some() {
                    window.request_animation_frame();
                }
                let eased = progress.map(|progress| if transition.touch_duration.is_some() { touch_page_settle_easing(progress) } else { ease_in_out(progress.clamp(0.0, 1.0)) });
                Some((transition, eased))
            }
        });
        // Vertical transitions pan: both pages move by the height of the page
        // that lies between the two viewport positions, so they stay butted
        // together. Horizontal ones still slide by a fraction of the container,
        // where a page always fills the axis it moves along.
        let pan = rendered_transition.as_ref().and_then(|(transition, progress)| {
            let progress = (*progress)?;
            if transition.axis != PaginatorAxis::Vertical {
                return None;
            }
            let travel = match transition.direction {
                AssignmentDirection::Forward => transition.outgoing_content_height,
                AssignmentDirection::Backward => self.content_height,
            }?;
            let (outgoing, incoming) = page_transition_offsets(transition.direction, progress);
            Some((travel * outgoing, travel * incoming))
        });
        let incoming_offset = match pan {
            Some(_) => (0.0, 0.0),
            None => rendered_transition.as_ref().and_then(|(transition, progress)| progress.map(|progress| page_transition_vector(transition.axis, page_transition_offsets(transition.direction, progress).1))).unwrap_or((0.0, 0.0)),
        };
        let drag_offset = rendered_transition.as_ref().map_or_else(|| self.swipe_preview.offset(window, cx), |(transition, progress)| transition.drag_offset * (1.0 - progress.unwrap_or(0.0)));
        let state = Rc::new(PaginatorState { owner: Some(cx.weak_entity()), ..self.drag_state() });
        let warm_direction = self.swipe.as_ref().and_then(|swipe| {
            let axis = swipe.axis.filter(|axis| self.allows_axis(*axis))?;
            let travel = if axis == PaginatorAxis::Horizontal { swipe.x } else { swipe.y };
            (travel != 0.0).then_some(if travel < 0.0 { AssignmentDirection::Forward } else { AssignmentDirection::Backward })
        });
        let incoming = PaginatorElement::new(
            ElementId::named_usize(format!("{id}-layout"), self.children_revision),
            cx.entity().downgrade(),
            self,
            PaginatorPage { reported_visible_page: self.visible_page, child_offset, direction: self.direction, prefetched: self.prefetched.clone(), forced_page: None },
            window.rem_size(),
            state.clone(),
        )
        .with_warm_direction(warm_direction)
        .with_selection(self.selectable, self.marquee_bounds())
        .with_page_offset(incoming_offset.0, incoming_offset.1)
        .with_page_pixels(pan.map(|(_, incoming)| incoming).unwrap_or(Pixels::ZERO), self.content_height)
        .with_drag_offset(drag_offset);

        let mut content = div().relative().w_full().min_h_0().min_w_0().overflow_hidden().h_full().flex_1();
        if let Some((transition, progress)) = rendered_transition {
            let outgoing_offset = match pan {
                Some(_) => (0.0, 0.0),
                None => progress.map(|progress| page_transition_vector(transition.axis, page_transition_offsets(transition.direction, progress).0)).unwrap_or((0.0, 0.0)),
            };
            let outgoing = PaginatorElement::new(
                ElementId::named_usize(format!("{id}-outgoing-layout"), transition.sequence),
                cx.entity().downgrade(),
                self,
                PaginatorPage {
                    reported_visible_page: Some(transition.outgoing_page),
                    child_offset: transition.outgoing_page.first_child,
                    direction: AssignmentDirection::Forward,
                    prefetched: None,
                    forced_page: Some(transition.outgoing_page),
                },
                window.rem_size(),
                state,
            )
            .passive()
            .with_page_offset(outgoing_offset.0, outgoing_offset.1)
            .with_page_pixels(pan.map(|(outgoing, _)| outgoing).unwrap_or(Pixels::ZERO), transition.outgoing_content_height)
            .with_drag_offset(drag_offset);

            let incoming_page = div().relative().w_full().min_h_0().min_w_0().h_full().flex_1().child(incoming);
            let outgoing_page = div().absolute().inset_0().size_full().min_h_0().min_w_0().child(outgoing);
            if progress.is_some() {
                content = content.child(outgoing_page).child(incoming_page);
            } else {
                // Keep laying out the incoming page so it can start cover
                // preparation, but do not reveal it before the transition.
                content = content.child(outgoing_page).child(incoming_page.invisible());
            }
        } else {
            content = content.child(incoming);
        }

        let paginator = div().id(id).w_full().min_h_0().min_w_0().flex().flex_col().h_full().flex_1();
        let paginator = paginator.on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
            if cfg!(feature = "mobile") || window.is_touch_scroll() || this.swipe.is_some() || matches!(event.delta, ScrollDelta::Pages(_)) {
                this.handle_swipe(event, window, cx);
            } else {
                #[cfg(not(feature = "mobile"))]
                this.handle_mouse_wheel(event, window, cx);
            }
        }));
        paginator.child(content)
    }
}

#[cfg(not(feature = "mobile"))]
fn wheel_direction(delta: f32) -> Option<AssignmentDirection> {
    if delta < 0.0 {
        Some(AssignmentDirection::Forward)
    } else if delta > 0.0 {
        Some(AssignmentDirection::Backward)
    } else {
        None
    }
}

fn page_transition_offsets(direction: AssignmentDirection, progress: f32) -> (f32, f32) {
    match direction {
        AssignmentDirection::Forward => (-progress, 1.0 - progress),
        AssignmentDirection::Backward => (progress, progress - 1.0),
    }
}

fn page_transition_vector(axis: PaginatorAxis, offset: f32) -> (f32, f32) {
    match axis {
        PaginatorAxis::Horizontal => (offset, 0.0),
        PaginatorAxis::Vertical => (0.0, offset),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AssignmentDirection {
    Forward,
    Backward,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VisiblePage {
    pub(crate) first_child: usize,
    pub(crate) last_child: usize,
}

impl VisiblePage {
    fn adjacent_offset(self, direction: AssignmentDirection, child_count: usize) -> Option<usize> {
        match direction {
            AssignmentDirection::Backward => self.first_child.checked_sub(1),
            AssignmentDirection::Forward => {
                let offset = self.last_child.checked_add(1)?;
                (offset < child_count).then_some(offset)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PrefetchKey {
    pub(crate) children_revision: usize,
    pub(crate) page: VisiblePage,
    pub(crate) width: Pixels,
    pub(crate) height: Pixels,
    pub(crate) rem_size: Pixels,
}

#[cfg(test)]
mod tests {
    use super::{AssignmentDirection, CursorMove, Paginator, PaginatorChild, PaginatorContent, PaginatorData, PaginatorGroup, PaginatorGroupPolicy, PaginatorSizing, PaginatorWidthPolicy, PrefetchKey, VisiblePage};
    use gpui::{SharedString, px};
    use std::collections::{BTreeSet, HashMap};
    use std::rc::Rc;

    #[gpui::test]
    fn sparse_book_slots_page_to_distant_loaded_items_without_materializing_placeholders(cx: &mut gpui::TestAppContext) {
        use gpui::prelude::*;
        use std::cell::Cell;

        cx.update(gpui_component::init);
        let renders = Rc::new(Cell::new(0));
        let rendered = renders.clone();
        let content = PaginatorContent::new(move |_, _, _, _| {
            rendered.set(rendered.get() + 1);
            div().into_any_element()
        });
        let placeholder = PaginatorChild::new();
        let children = super::PaginatorChildren::sparse(1_000_000, placeholder.clone(), [(999_999, placeholder.clone().with_id("last-book"))].into_iter().collect());
        let policy = PaginatorGroupPolicy::new(PaginatorWidthPolicy::pixels(px(100.0)), PaginatorSizing::pixels(px(40.0)), px(0.0));
        let groups = [PaginatorGroup::new(policy, [placeholder.with_id("prefix")]), PaginatorGroup::from_slots(policy, children)];
        let (paginator, visual) = cx.add_window_view(|_, _| {
            let mut paginator = Paginator::new("sparse-books").next_page_preview(false);
            paginator.data = Rc::new(PaginatorData::new(groups, content));
            paginator
        });
        visual.simulate_resize(gpui::size(px(800.0), px(80.0)));
        renders.set(0);
        visual.run_until_parked();
        paginator.read_with(visual, |paginator, _| {
            assert_eq!(paginator.data.children.len(), 1_000_001);
            assert_eq!(paginator.data.children.stored().count(), 2);
            assert_eq!(paginator.data.indices.len(), 2);
            assert_eq!(paginator.measurements.as_ref().unwrap().widths.stored().count(), 2);
            assert_eq!(paginator.child_id(1_000_000).map(SharedString::as_str), Some("last-book"));
        });
        assert!(renders.get() < 100);
        renders.set(0);
        paginator.update(visual, |paginator, cx| {
            paginator.child_offset = 999_990;
            cx.notify();
        });
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        paginator.read_with(visual, |paginator, _| assert!(paginator.visible_child_range().unwrap().contains(&1_000_000)));
        assert!(renders.get() < 100, "a distant page must not create or measure the intervening placeholders");
    }

    fn selection_grid(count: usize) -> Paginator {
        let policy = PaginatorGroupPolicy::new(PaginatorWidthPolicy::pixels(px(100.0)), PaginatorSizing::pixels(px(150.0)), px(0.0)).with_minimum_columns(4);
        let children = (0..count).map(|index| PaginatorChild::new().with_id(index.to_string()));
        let mut paginator = Paginator::new("selection-test").selectable();
        paginator.data = Rc::new(PaginatorData::new([PaginatorGroup::new(policy, children)], PaginatorContent::default()));
        let page = VisiblePage { first_child: 0, last_child: count.saturating_sub(1) };
        paginator.visible_page = Some(page);
        paginator.prefetched = Some(PrefetchKey { children_revision: 0, page, width: px(400.0), height: px(600.0), rem_size: px(16.0) });
        paginator
    }

    #[test]
    fn lazy_section_ranges_include_the_preview_and_a_full_previous_page_from_a_short_last_page() {
        let mut paginator = selection_grid(10);
        let first = VisiblePage { first_child: 0, last_child: 3 };
        paginator.visible_page = Some(first);
        paginator.prefetched = Some(PrefetchKey { children_revision: paginator.children_revision, page: first, width: px(400.0), height: px(150.0), rem_size: px(16.0) });
        assert_eq!(paginator.visible_child_range(), Some(0..5));
        assert_eq!(paginator.adjacent_child_range(false), None);
        assert_eq!(paginator.adjacent_child_range(true), Some(4..9));
        paginator.visible_page = Some(VisiblePage { first_child: 8, last_child: 9 });
        assert_eq!(paginator.adjacent_child_range(true), None);
        assert_eq!(paginator.adjacent_child_range(false), Some(4..9));
        assert_eq!(paginator.visible_child_range(), Some(8..10));
    }

    #[test]
    fn loading_placeholders_preserves_positions_and_loaded_books_follow_their_identity() {
        let placeholder = PaginatorChild::new();
        let before = PaginatorData { indices: HashMap::new(), children: vec![placeholder.clone(); 3].into(), groups: Vec::new(), ..Default::default() };
        let waiting = before.position(2).unwrap();
        let ids = ["book-a", "book-b", "book-c"].map(SharedString::from);
        let loaded =
            PaginatorData { indices: ids.iter().cloned().enumerate().map(|(index, id)| (id, index)).collect(), children: ids.iter().cloned().map(|id| placeholder.clone().with_id(id)).collect(), groups: Vec::new(), ..Default::default() };
        assert_eq!(loaded.resolve(&waiting), Some(2));
        let known = loaded.position(0).unwrap();
        let reordered = PaginatorData { indices: [(ids[0].clone(), 2), (ids[1].clone(), 1)].into_iter().collect(), children: vec![placeholder.clone(); 3].into(), groups: Vec::new(), ..Default::default() };
        assert_eq!(reordered.resolve(&known), Some(2));
        assert_eq!(reordered.resolve(&loaded.position(2).unwrap()), None);
    }

    #[gpui::test]
    fn refresh_shows_prepended_entries_at_the_start_and_preserves_later_pages(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext;

        for offset in [0, 2] {
            let paginator = cx.new(|_| selection_grid(4));
            paginator.update(cx, |paginator, cx| {
                paginator.child_offset = offset;
                paginator.visible_page = Some(VisiblePage { first_child: offset, last_child: 3 });
                paginator.cursor = Some(offset);
                paginator.selection = BTreeSet::from([offset]);
                let policy = paginator.data.groups[0].policy.clone();
                let children = std::iter::once(PaginatorChild::new().with_id("new-folder")).chain(paginator.data.children.iter().cloned()).collect::<Vec<_>>();
                paginator.refresh_groups([PaginatorGroup::new(policy, children)], PaginatorContent::default(), cx);
                assert_eq!(paginator.child_offset, if offset == 0 { 0 } else { offset + 1 });
                assert_eq!(paginator.cursor, Some(offset + 1));
                assert_eq!(paginator.selection, BTreeSet::from([offset + 1]));
            });
        }
    }

    #[test]
    fn keyboard_menu_targets_selection_instead_of_previous_cursor() {
        let mut paginator = Paginator::new("menu-test");
        let ids = ["a", "b", "c"].map(gpui::SharedString::from);
        paginator.data = Rc::new(PaginatorData {
            indices: ids.iter().cloned().enumerate().map(|(index, id)| (id, index)).collect(),
            children: ids.iter().cloned().map(|id| PaginatorChild::new().with_id(id)).collect(),
            groups: Vec::new(),
            ..Default::default()
        });
        paginator.cursor = Some(2);
        paginator.selection = BTreeSet::from([0, 1]);
        let index = paginator.context_menu_index().unwrap();
        assert_eq!(paginator.target_ids(paginator.child_id(index).unwrap()), ids[..2]);
        paginator.selection.clear();
        assert_eq!(paginator.context_menu_index(), Some(2));
        paginator.cursor = None;
        assert_eq!(paginator.context_menu_index(), None);
    }

    #[test]
    fn adjacent_pages_stop_at_first_and_last_children() {
        let first = VisiblePage { first_child: 0, last_child: 2 };
        assert_eq!(first.adjacent_offset(AssignmentDirection::Backward, 8), None);
        assert_eq!(first.adjacent_offset(AssignmentDirection::Forward, 8), Some(3));
        let last = VisiblePage { first_child: 6, last_child: 7 };
        assert_eq!(last.adjacent_offset(AssignmentDirection::Backward, 8), Some(5));
        assert_eq!(last.adjacent_offset(AssignmentDirection::Forward, 8), None);
    }

    #[test]
    fn adjacent_page_offsets_follow_measured_page_boundaries() {
        let page = VisiblePage { first_child: 3, last_child: 5 };
        assert_eq!(page.adjacent_offset(AssignmentDirection::Backward, 8), Some(2));
        assert_eq!(page.adjacent_offset(AssignmentDirection::Forward, 8), Some(6));
    }

    #[test]
    fn overflowing_page_boundary_has_no_next_page() {
        let page = VisiblePage { first_child: 0, last_child: usize::MAX };
        assert_eq!(page.adjacent_offset(AssignmentDirection::Forward, usize::MAX), None);
    }
}
