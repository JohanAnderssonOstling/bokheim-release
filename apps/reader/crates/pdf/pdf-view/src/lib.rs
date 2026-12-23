use ui_text::text;

mod annotation_paint;
mod ruler;
mod search;
mod selection;
mod session;
mod touch;
pub use ruler::ReadingRulerStyle;
pub use session::PdfPreparation;

use book_model::{AnnotationStyle, PdfStoredAnnotation};
use fixed_page::{DISPLAY_CACHE_BUDGET, LINE_SCROLL_HEIGHT, PageCache, PageEvent, PageImage, PageScroll, PageViewport, PageZoom, effective_page_gap, flow_scroll_delta};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Axis, Bounds, ClipboardItem, ContentMask, Context, Corners, DispatchPhase, Element, ElementId, EventEmitter, FocusHandle, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, LongPressEvent, MouseButton,
    MouseMoveEvent, PinchEvent, Pixels, Point, Render, ScrollHandle, ScrollWheelEvent, Style, Task, TouchEvent, TouchId, TouchPhase, Window, canvas, container_query, div, fill, point, px, rgba, size,
};
use gpui_component::ElementExt;
use gpui_image_eviction::track_image;
use image::RgbaImage;
use pdf_reader_core::{
    DISPLAY_TILE_HEIGHT, FitWidthAnchor, FitWidthAnchorPager, FitWidthColumn, FitWidthPage, FitWidthPlan, FitWidthViewport, NormalizedRect, PageRenderKey, PageTextGeometry, PdfDocumentInfo, PdfPageGeometry, PdfResult, PdfSearchHit,
    PdfTextSelection, PixelCrop, ReaderInteractionStyle, SelectionGranularity, SelectionOptions,
};
use smallvec::SmallVec;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use ui_components::{self as components, PageTurn};
use web_time::Instant;

// PDF raster cost grows with area. A 64px bucket keeps resize cache reuse
// without routinely producing far more pixels than the viewport can display.
const RENDER_WIDTH_BUCKET: f32 = 64.0;
const TEXT_HIT_TOLERANCE_PX: f32 = 8.0;
const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 10.0;
/// US Letter, used only until the real page size is known.
const DEFAULT_PAGE_WIDTH_POINTS: f32 = 612.0;
const DEFAULT_PAGE_HEIGHT_POINTS: f32 = 792.0;
const WHEEL_SCROLL_END_DELAY: Duration = Duration::from_millis(150);
const SMOOTH_SCROLL_DURATION: Duration = Duration::from_millis(120);
const DEFAULT_AVAILABLE_WIDTH: f32 = 948.0;
const DEFAULT_AVAILABLE_HEIGHT: f32 = 800.0;
pub const MIN_VISIBLE_PAGE_COUNT: usize = 1;
pub const MAX_VISIBLE_PAGE_COUNT: usize = 6;

/// How large a page is drawn.
///
/// All three modes settle the same quantity — `zoom`, in pixels per PDF point —
/// and differ only in which end is held fixed. Because margin trimming and
/// mixed page sizes change a page's effective width, the page count these
/// derive is a property of the page being read, not of the document.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PdfZoomMode {
    /// You choose how many pages sit side by side; the zoom follows.
    FitWidth { columns: usize },
    /// You choose the zoom; the number of pages that fit follows.
    Fixed { zoom: f32 },
    /// A whole page's height fills the viewport; the zoom, and then the number
    /// of pages that fit, follow.
    FitHeight,
}

impl Default for PdfZoomMode {
    fn default() -> Self {
        Self::FitWidth { columns: 1 }
    }
}

/// A [`PdfZoomMode`] resolved against the viewport and the page being read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedLayout {
    columns: usize,
    column_width: f32,
    zoom: f32,
}

#[derive(Clone, Debug)]
pub enum PdfViewEvent {
    /// A pinch finished; persist its resulting fit mode and zoom.
    ZoomChanged {
        mode: PdfZoomMode,
    },
    /// Cached text layers or the visible page regions changed.
    TextLayersChanged,
    EmbeddedAnnotations(Vec<PdfStoredAnnotation>),
    /// A pointer selection ended with text selected.
    SelectionFinished,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PdfAnnotationOverlay {
    pub id: String,
    pub page_index: usize,
    /// Untrimmed, normalized PDF page coordinates.
    pub rects: Vec<NormalizedRect>,
    pub style: AnnotationStyle,
    /// Packed as `0xRRGGBBAA`.
    pub color: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PdfSelectionSnapshot {
    pub page_index: usize,
    pub text: String,
    /// Untrimmed, normalized PDF page coordinates.
    pub rects: Vec<NormalizedRect>,
}

struct SelectedPdfPage {
    page_index: usize,
    selection: Arc<PdfTextSelection>,
    crop: NormalizedRect,
}

struct SelectionTextPage {
    layout: Arc<PageTextGeometry>,
    crop: NormalizedRect,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PageGeometryKey {
    page_index: usize,
    trim_margins: bool,
}

struct NavigationOffsets {
    column_height: f32,
    maximum_offset: f32,
    offsets: Arc<[f32]>,
}

struct PdfScrollAnimation {
    distance: f32,
    applied: f32,
    started_at: Instant,
    /// Line navigation settles at its original source anchor, preserving the
    /// same text boundary even when its distance reaches a viewport edge.
    target_anchor: Option<FitWidthAnchor>,
}

impl PdfScrollAnimation {
    fn remaining(&self) -> f32 {
        self.distance - self.applied
    }

    fn step(&mut self, finish: bool) -> (f32, bool) {
        let progress = if finish { 1.0 } else { (self.started_at.elapsed().as_secs_f32() / SMOOTH_SCROLL_DURATION.as_secs_f32()).clamp(0.0, 1.0) };
        let applied = self.distance * gpui::touch_page_settle_easing(progress);
        let delta = applied - self.applied;
        self.applied = applied;
        (delta, progress >= 1.0)
    }
}

#[derive(Default)]
struct SelectionDrag {
    anchor: (usize, usize),
    // A handle press keeps the existing selection until the first movement.
    active: Option<(usize, (f32, f32))>,
    position: Option<Point<Pixels>>,
    scroll_tick: Option<Instant>,
    touch: Option<(TouchId, Point<Pixels>)>,
}

pub struct PdfView {
    session: Option<session::Session>,
    pages: Vec<(usize, Arc<DisplayPage>)>,
    annotation_regions: Vec<(usize, NormalizedRect)>,
    display_cache: DisplayPageCache,
    paper_color: [u8; 3],
    ink_color: [u8; 3],
    /// The only durable reading position: untrimmed PDF page coordinates.
    source_position: FitWidthAnchor,
    pending_jump_origin: Cell<Option<usize>>,
    page_geometry: HashMap<PageGeometryKey, PdfPageGeometry>,
    geometry_loading: bool,
    fit_width_plan: FitWidthPlan,
    /// Viewport-local fit-width pagination. The plan above is always the
    /// pager's current window, whose display index zero is `start_anchor`.
    viewport_pager: Option<FitWidthAnchorPager>,
    plan_key: Option<(f32, f32, usize, bool, bool, u64)>,
    geometry_revision: u64,
    navigation_offsets: Option<NavigationOffsets>,
    /// Filled by the page elements as they paint; see [`Self::passage_bounds`].
    passage_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    published_passage_bounds: Option<Bounds<Pixels>>,
    navigation_revision: u64,
    zoom_mode: PdfZoomMode,
    right_to_left: bool,
    /// Device pixels per logical pixel, sampled from the window each frame so
    /// pages are rastered at the resolution they are actually painted at.
    device_pixel_ratio: f32,
    viewport: PageViewport,
    page_gap: f32,
    trim_margins: bool,
    render_generation: u64,
    pending_render: Option<(u64, Vec<PageRenderKey>)>,
    rendering: bool,
    error: Option<String>,
    selection_drag: Option<SelectionDrag>,
    tap_start: Option<(Point<Pixels>, Instant)>,
    touch_selection_handles_visible: bool,
    touch_momentum: gpui::TouchScroll,
    touch_scroll_offset: Point<Pixels>,
    touch_scroll_axis: Option<Axis>,
    selection_granularity: SelectionGranularity,
    selection: Vec<SelectedPdfPage>,
    /// Retain text while dragging through new viewports, without pinning rasters.
    selection_text: HashMap<usize, SelectionTextPage>,
    annotations: Arc<[PdfAnnotationOverlay]>,
    annotation_paint: Arc<[PdfAnnotationOverlay]>,
    embedded_annotation_pages: HashSet<usize>,
    reading_highlight: Option<(usize, Arc<[NormalizedRect]>)>,
    ruler: ruler::ReadingRuler,
    active_annotation_id: Option<Arc<str>>,
    search_hits: Vec<PdfSearchHit>,
    search_page_hits: HashMap<usize, PageSearchHits>,
    active_search_hit: Option<usize>,
    pending_search_scroll: Option<(usize, NormalizedRect)>,
    interaction_style: ReaderInteractionStyle,
    /// Derived whole-page presentation offset in fit-height mode. Anchored
    /// fit-width layouts always begin at zero and retain source_position.
    flow_offset: f32,
    wheel_delta: f32,
    wheel_debounce: Option<Task<()>>,
    swipe_preview: components::SwipePreview,
    page_turn: Option<PageTurn<PdfFlowSnapshot>>,
    scroll_animation: Option<PdfScrollAnimation>,
    scroll_handle: ScrollHandle,
    focus: FocusHandle,
}

struct DisplayPage {
    raster: PageImage,
    text_layout: Arc<PageTextGeometry>,
    ruler_lines: Arc<[ruler::TextLine]>,
    raster_crop: PixelCrop,
    page_crop: NormalizedRect,
}

type DisplayPageCache = PageCache<PageRenderKey, DisplayPage>;

#[derive(Clone)]
struct PageSearchHits {
    first_index: usize,
    hits: Arc<[PdfSearchHit]>,
}

#[derive(Clone)]
struct PdfPageElement {
    page_index: usize,
    column: FitWidthColumn,
    page: Arc<DisplayPage>,
    tiles: Vec<Arc<DisplayPage>>,
    selection: Option<Arc<PdfTextSelection>>,
    annotations: Arc<[PdfAnnotationOverlay]>,
    reading_highlight: Option<Arc<[NormalizedRect]>>,
    active_annotation_id: Option<Arc<str>>,
    search_hits: Option<PageSearchHits>,
    active_search_hit: Option<usize>,
    interaction_style: ReaderInteractionStyle,
    instance_index: usize,
    /// Where the passage the reader is annotating ended up on screen, unioned
    /// across every visible page column that drew part of it. Page rects only become
    /// window rects during paint, so this is recorded there and read by the
    /// note panel, which has to be placed clear of the passage rather than over
    /// it. See [`PdfView::passage_bounds`].
    passage_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

struct PdfFlowSnapshot {
    ruler: Vec<(Bounds<Pixels>, Hsla)>,
    page_gap: f32,
    column_height: f32,
    remainder: f32,
    fit_height: bool,
    right_to_left: bool,
    slots: Vec<PdfFlowSlot>,
    pan_x: f32,
}

struct PdfFlowSlot {
    width: f32,
    streams: Vec<Vec<PdfFlowFragment>>,
}

struct PdfFlowFragment {
    column: FitWidthColumn,
    page: Option<PdfPageElement>,
}

impl PdfFlowSnapshot {
    fn is_ready(&self) -> bool {
        let mut fragments = self.slots.iter().flat_map(|slot| &slot.streams).flatten().peekable();
        fragments.peek().is_some() && fragments.all(|fragment| fragment.page.as_ref().is_some_and(PdfPageElement::raster_is_ready))
    }

    fn element(&self, offset: Point<Pixels>, paper_color: Hsla) -> gpui::Div {
        let mut columns = SmallVec::<[AnyElement; MAX_VISIBLE_PAGE_COUNT]>::new();
        columns.push(div().flex_1().h_full().into_any_element());
        for (slot_index, slot) in self.slots.iter().enumerate() {
            let streams = slot.streams.iter().enumerate().map(|(stream_index, stream)| {
                let mut fragments = SmallVec::<[AnyElement; 4]>::new();
                for fragment in stream {
                    if fragment.column.leading_page_gap() > 0.0 {
                        fragments.push(div().h(px(fragment.column.leading_page_gap())).flex_shrink_0().bg(paper_color).into_any_element());
                    }
                    fragments
                        .push(fragment.page.as_ref().map(|page| page.clone().into_any_element()).unwrap_or_else(|| div().w(px(fragment.column.display_width())).h(px(fragment.column.display_height())).flex_shrink_0().into_any_element()));
                }
                div()
                    .id(("pdf-logical-column", slot_index * 2 + stream_index))
                    .w(px(slot.width))
                    .h(px(self.column_height))
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .when(self.fit_height, |column| column.items_center().justify_center())
                    .children(fragments)
            });
            columns.push(
                div().id(("pdf-flow-slot", slot_index)).w(px(slot.width)).h(px(self.column_height)).overflow_hidden().flex_shrink_0().child(div().w_full().flex().flex_col().mt(px(-self.remainder)).children(streams)).into_any_element(),
            );
            if slot_index + 1 < self.slots.len() {
                columns.push(div().w(px(self.page_gap)).h_full().flex_shrink_0().bg(paper_color).into_any_element());
            }
        }
        columns.push(div().flex_1().h_full().into_any_element());
        div()
            .relative()
            .w_full()
            .h(px(self.column_height))
            .flex()
            .flex_row()
            .when(self.right_to_left, |row| row.flex_row_reverse())
            .items_start()
            .flex_shrink_0()
            .transform(gpui::ElementTransform::default().translate(point(offset.x + px(self.pan_x), offset.y)))
            .children(columns)
            .child(ruler::overlay(&self.ruler))
    }
}

struct PdfPagePrepaint {
    column_bounds: Bounds<Pixels>,
    image_bounds: Vec<Bounds<Pixels>>,
}

#[derive(Clone, Copy)]
struct PdfInteractionTarget {
    page_index: usize,
    page_point: (f32, f32),
    page_display_size: (f32, f32),
}

impl EventEmitter<PdfViewEvent> for PdfView {}
impl EventEmitter<PageEvent> for PdfView {}

impl PdfView {
    pub fn from_preparation(preparation: PdfPreparation, initial_page: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self::empty(initial_page, window, cx);
        let info = preparation.session.info();
        view.right_to_left = info.right_to_left();
        view.source_position = FitWidthAnchor::new(initial_page.min(info.page_count().saturating_sub(1)), 0.0);
        view.session = Some(preparation.session);
        view.rebuild_fit_width_plan();
        // The owner installs preferences and subscriptions before page work emits events.
        cx.defer_in(window, |view, _, cx| view.request_current_pages(cx));
        view
    }

    fn empty(initial_page: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            session: None,
            pages: Vec::new(),
            annotation_regions: Vec::new(),
            display_cache: DisplayPageCache::new(DISPLAY_CACHE_BUDGET),
            paper_color: [255; 3],
            ink_color: [0; 3],
            source_position: FitWidthAnchor::new(initial_page, 0.0),
            pending_jump_origin: Cell::new(None),
            page_geometry: HashMap::new(),
            geometry_loading: false,
            fit_width_plan: FitWidthPlan::default(),
            viewport_pager: None,
            plan_key: None,
            geometry_revision: 0,
            navigation_offsets: None,
            passage_bounds: Rc::new(Cell::new(None)),
            published_passage_bounds: None,
            navigation_revision: 0,
            zoom_mode: PdfZoomMode::default(),
            right_to_left: false,
            device_pixel_ratio: 1.0,
            viewport: PageViewport { width: DEFAULT_AVAILABLE_WIDTH, height: DEFAULT_AVAILABLE_HEIGHT, ..Default::default() },
            page_gap: 0.0,
            trim_margins: true,
            render_generation: 0,
            pending_render: None,
            rendering: false,
            error: None,
            selection_drag: None,
            tap_start: None,
            touch_selection_handles_visible: true,
            touch_momentum: gpui::TouchScroll::default(),
            touch_scroll_offset: Point::default(),
            touch_scroll_axis: None,
            selection_granularity: SelectionGranularity::Word,
            selection: Vec::new(),
            selection_text: HashMap::new(),
            annotations: Arc::from([]),
            annotation_paint: Arc::from([]),
            embedded_annotation_pages: Default::default(),
            reading_highlight: None,
            ruler: ruler::ReadingRuler::default(),
            active_annotation_id: None,
            search_hits: Vec::new(),
            search_page_hits: HashMap::new(),
            active_search_hit: None,
            pending_search_scroll: None,
            interaction_style: ReaderInteractionStyle::default(),
            flow_offset: 0.0,
            wheel_delta: 0.0,
            wheel_debounce: None,
            swipe_preview: components::SwipePreview::default(),
            page_turn: None,
            scroll_animation: None,
            scroll_handle: ScrollHandle::new(),
            focus,
        }
    }

    pub fn info(&self) -> Option<&PdfDocumentInfo> {
        self.session.as_ref().map(|session| session.info())
    }

    pub fn current_page(&self) -> usize {
        self.source_position.page_index()
    }
    pub fn navigation_revision(&self) -> u64 {
        self.navigation_revision
    }

    pub fn page_count(&self) -> usize {
        self.info().map(PdfDocumentInfo::page_count).unwrap_or(0)
    }

    /// How many pages currently sit side by side. Chosen directly in
    /// [`PdfZoomMode::FitWidth`] and derived from the zoom otherwise.
    pub fn visible_page_count(&self) -> usize {
        self.resolve_layout().columns
    }

    fn set_available_size(&mut self, available_width: f32, available_height: f32, cx: &mut Context<Self>) {
        if !self.viewport.resize(available_width, available_height) {
            return;
        }
        self.reflow(Some(self.current_page_position()), false, cx);
    }

    fn reflow(&mut self, position: Option<f32>, clear_selection: bool, cx: &mut Context<Self>) {
        self.scroll_animation = None;
        self.page_turn = None;
        self.swipe_preview.clear();
        self.rebuild_fit_width_plan();
        if let Some(position) = position {
            self.restore_page_position(position);
        }
        self.preserve_reading_ruler(cx);
        if clear_selection {
            self.clear_selection();
        }
        self.request_current_pages(cx);
        cx.notify();
    }

    /// Space between side-by-side display columns, in logical pixels.
    pub fn set_page_gap(&mut self, page_gap: f32, cx: &mut Context<Self>) {
        if !page_gap.is_finite() || self.page_gap == page_gap.max(0.0) {
            return;
        }
        self.page_gap = page_gap.max(0.0);
        self.plan_key = None;
        self.reflow(Some(self.current_page_position()), false, cx);
    }

    pub fn trim_margins(&self) -> bool {
        self.trim_margins
    }

    pub fn set_trim_margins(&mut self, trim_margins: bool, cx: &mut Context<Self>) {
        if self.trim_margins == trim_margins {
            return;
        }
        self.trim_margins = trim_margins;
        self.reflow(None, true, cx);
    }

    pub fn can_previous_page(&self) -> bool {
        self.viewport_pager.as_ref().map_or(self.flow_offset > 0.5, FitWidthAnchorPager::can_backward)
    }

    pub fn can_next_page(&self) -> bool {
        self.viewport_pager.as_ref().map_or(self.flow_offset + 0.5 < self.max_flow_offset(), FitWidthAnchorPager::can_forward)
    }

    pub fn visible_page_range(&self) -> Option<(usize, usize)> {
        let columns = self.visible_columns();
        Some((columns.first()?.page_index(), columns.last()?.page_index()))
    }

    /// Restore a source page and vertical position in one navigation update.
    pub fn set_source_position(&mut self, position: FitWidthAnchor, cx: &mut Context<Self>) {
        if position.page_index() >= self.page_count() || !position.page_y().is_finite() {
            return;
        }
        if position != self.source_position {
            self.remember_jump();
        }
        self.touch_momentum.cancel();
        self.pending_search_scroll = None;
        self.scroll_animation = None;
        self.page_turn = None;
        self.swipe_preview.clear();
        if let Some(pager) = &mut self.viewport_pager {
            pager.clear_history();
        }
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        self.source_position = position;
        self.restore_page_position(position.page_y());
        self.clear_selection();
        self.request_current_pages(cx);
        cx.notify();
    }

    pub fn right_to_left(&self) -> bool {
        self.right_to_left
    }

    pub fn turn_page(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.touch_momentum.cancel();
        self.pending_search_scroll = None;
        self.finish_scroll_animation(cx);
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        let before = (self.source_position, self.flow_offset);
        let outgoing = PageTurn::<PdfFlowSnapshot>::enabled(cx).then(|| self.flow_snapshot(true)).filter(PdfFlowSnapshot::is_ready);
        if self.viewport_pager.is_some() {
            self.move_viewport_anchor(forward, cx);
        } else {
            let target = self.keyboard_page_target(forward);
            if self.selection_drag.is_none() {
                self.clear_selection();
            }
            self.set_flow_offset(target, cx);
        }
        if before != (self.source_position, self.flow_offset) {
            let drag = self.swipe_preview.take_offset();
            let viewport = size(px(self.viewport.width), px(self.flow_column_height()));
            let axis = if self.zoom_mode == PdfZoomMode::FitHeight && drag.x.abs() >= drag.y.abs() { Axis::Horizontal } else { Axis::Vertical };
            let physical_forward = if axis == Axis::Horizontal && self.right_to_left { !forward } else { forward };
            self.page_turn = outgoing.and_then(|outgoing| PageTurn::new_on_axis(outgoing, physical_forward, drag, viewport, axis, cx));
        } else {
            self.swipe_preview.settle();
        }
        self.ruler_page_turned(forward, before != (self.source_position, self.flow_offset));
        cx.notify();
    }

    fn keyboard_page_target(&mut self, forward: bool) -> f32 {
        let stride = self.flow_column_height() * self.visible_page_count().max(1) as f32;
        let unsnapped = if forward { self.flow_offset + stride } else { self.flow_offset - stride };
        if self.zoom_mode == PdfZoomMode::FitHeight {
            return unsnapped;
        }
        let offsets = self.atomic_flow_offsets();
        if forward { forward_page_snap_offset(self.flow_offset, unsnapped, &offsets).unwrap_or(unsnapped) } else { backward_page_snap_offset(self.flow_offset, unsnapped, &offsets).unwrap_or(unsnapped) }
    }

    pub fn step_item(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.pending_search_scroll = None;
        if self.zoom_mode == PdfZoomMode::FitHeight {
            self.turn_page(forward, cx);
            return;
        }
        self.page_turn = None;
        self.swipe_preview.clear();
        self.finish_scroll_animation(cx);
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        if let Some(pager) = &self.viewport_pager {
            if let Some(target) = pager.adjacent_boundary(forward) {
                self.animate_anchor_scroll(target, cx);
            } else {
                self.animate_flow_scroll(if forward { -LINE_SCROLL_HEIGHT } else { LINE_SCROLL_HEIGHT }, cx);
            }
            self.clear_selection();
            return;
        }
        let offsets = self.atomic_flow_offsets();
        let target = if forward { next_snap_offset(self.flow_offset, &offsets) } else { previous_snap_offset(self.flow_offset, &offsets) };
        let Some(target) = target else {
            return;
        };
        self.clear_selection();
        self.animate_item_scroll(target, cx);
    }

    pub fn source_position(&self) -> FitWidthAnchor {
        self.source_position
    }

    /// Return to a page's start without creating a history jump.
    pub fn restore_page(&mut self, page: usize, cx: &mut Context<Self>) {
        self.pending_jump_origin.set(None);
        self.viewport.pan_x = 0.0;
        self.set_page_impl(page, false, cx);
        cx.notify();
    }

    pub fn set_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        self.set_page_impl(page_index, true, cx);
    }

    fn set_page_impl(&mut self, page_index: usize, remember: bool, cx: &mut Context<Self>) {
        self.pending_search_scroll = None;
        self.scroll_animation = None;
        self.page_turn = None;
        self.swipe_preview.clear();
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        if page_index >= self.page_count() || (page_index == self.current_page() && self.current_page_position() <= self.geometry_crop(page_index).top() + f32::EPSILON) {
            return;
        }
        if remember {
            self.remember_jump();
        }

        if self.seek_viewport_anchor(FitWidthAnchor::new(page_index, 0.0), false, cx) {
            self.clear_selection();
            return;
        }
        self.source_position = FitWidthAnchor::new(page_index, 0.0);
        self.reset_page_scroll();
        self.clear_selection();
        self.request_current_pages(cx);
    }

    /// The width this page is rastered at, in device pixels.
    ///
    /// Follow the painted width, including narrower pages in fit-height mode.
    /// Round up to a bucket so resizing and zooming can reuse cached images.
    fn render_target_width(&self, page_index: usize) -> u16 {
        let crop_width = self.geometry_crop(page_index).width();
        let display_width =
            if self.zoom_mode == PdfZoomMode::FitHeight { columns_for_page(self.fit_width_plan.columns(), page_index).first().map_or(self.page_display_width(), |column| column.display_width()) } else { self.page_display_width() };
        let device_width = display_width * self.device_pixel_ratio.max(1.0) / crop_width;
        let bucketed = (device_width / RENDER_WIDTH_BUCKET).ceil() * RENDER_WIDTH_BUCKET;
        let columns = (self.visible_page_count() + 1) as f32;
        let device_height = self.flow_column_height() * self.device_pixel_ratio.max(1.0);
        let maximum_width = DISPLAY_CACHE_BUDGET as f32 / 4.0 / columns / (device_height + 2.0 * DISPLAY_TILE_HEIGHT as f32) / crop_width;
        PageRenderKey::new(0, bucketed.min(maximum_width).clamp(0.0, u16::MAX as f32) as u16).target_width()
    }

    pub fn zoom_mode(&self) -> PdfZoomMode {
        self.zoom_mode
    }

    /// The zoom every mode resolves to, in pixels per PDF point.
    pub fn zoom(&self) -> f32 {
        self.resolve_layout().zoom
    }

    pub fn set_zoom_mode(&mut self, zoom_mode: PdfZoomMode, cx: &mut Context<Self>) {
        if self.zoom_mode == zoom_mode {
            return;
        }
        let page_position = self.current_page_position();
        self.wheel_debounce.take();
        self.wheel_delta = 0.0;
        self.viewport.gestures.cancel_gesture();
        self.zoom_mode = zoom_mode;
        self.reflow(Some(page_position), true, cx);
    }

    /// Switches to a fixed zoom, letting the page count fall out of it.
    pub fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        if !zoom.is_finite() {
            return;
        }
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.set_zoom_mode(PdfZoomMode::Fixed { zoom }, cx);
    }

    fn handle_pinch(&mut self, event: &PinchEvent, cx: &mut Context<Self>) {
        self.wheel_debounce.take();
        self.wheel_delta = 0.0;
        self.swipe_preview.settle();
        self.tap_start = None;
        if let Some(factor) = self.viewport.gestures.pinch(event) {
            let target = self.interaction_target(event.position, self.viewport.bounds);
            let previous_zoom = self.zoom();
            self.set_zoom(self.zoom() * factor, cx);
            if let Some(target) = target {
                let local = event.position - self.viewport.bounds.origin;
                let scale = self.zoom() / previous_zoom;
                let height = target.page_display_size.1 * scale;
                let anchor = FitWidthAnchor::new(target.page_index, target.page_point.1 - f32::from(local.y) / height.max(1.0));
                self.seek_viewport_anchor(anchor, false, cx);
                let width = self.page_display_width();
                let left = page_slots(self.viewport.width, &[width], self.right_to_left, self.page_gap)[0].0;
                self.viewport.pan_x = self.clamp_pan_x(f32::from(local.x) - left - target.page_point.0 * width);
                cx.notify();
            }
        }
        if matches!(event.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            cx.emit(PdfViewEvent::ZoomChanged { mode: self.zoom_mode });
        }
    }

    fn clamp_pan_x(&self, pan_x: f32) -> f32 {
        let overflow = (self.page_display_width() - self.viewport.width).max(0.0);
        if self.right_to_left { pan_x.clamp(0.0, overflow) } else { pan_x.clamp(-overflow, 0.0) }
    }

    fn pan_document(&mut self, travel: Point<f32>, phase: TouchPhase, cx: &mut Context<Self>) {
        self.viewport.gestures.cancel_gesture();
        self.tap_start = None;
        if phase == TouchPhase::Cancelled || !travel.x.is_finite() || !travel.y.is_finite() {
            return;
        }
        self.viewport.pan_x = self.clamp_pan_x(self.viewport.pan_x + travel.x);
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        self.scroll_animation = None;
        self.sync_flow_scroll_target(travel.y, cx);
        cx.notify();
    }

    fn handle_touchpad_scroll(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        self.wheel_debounce.take();
        self.wheel_delta = 0.0;
        if let Some((forward, _)) = self.viewport.gestures.trackpad_turn(event, self.right_to_left) {
            self.turn_page(forward, cx);
        }
    }

    pub fn set_interaction_style(&mut self, style: ReaderInteractionStyle, cx: &mut Context<Self>) {
        if self.interaction_style == style {
            return;
        }
        self.interaction_style = style;
        cx.notify();
    }

    /// Only text in the visible page regions. Unpainted neighbouring characters
    /// preserve word boundaries with `None` bounds and cannot become matches.
    /// Reading this never starts PDF extraction or rendering.
    pub fn annotation_text_layers(&self) -> impl Iterator<Item = (usize, impl Iterator<Item = (char, Option<NormalizedRect>)> + '_)> + '_ {
        self.pages.iter().enumerate().filter(|(position, (index, _))| self.annotation_regions.iter().any(|(visible, _)| visible == index) && !self.pages[*position + 1..].iter().any(|(later, _)| later == index)).map(|(_, (index, page))| {
            let characters = page.text_layout.characters();
            let regions = &self.annotation_regions;
            let visible = move |offset: usize| {
                characters.get(offset).is_some_and(|character| {
                    let bounds = uncrop_rect(page.page_crop, character.bounds());
                    regions.iter().any(|(visible, region)| visible == index && bounds.right() >= region.left() && bounds.left() <= region.right() && bounds.bottom() >= region.top() && bounds.top() <= region.bottom())
                })
            };
            (
                *index,
                characters.iter().enumerate().filter_map(move |(offset, character)| {
                    let painted = visible(offset);
                    let boundary = offset.checked_sub(1).is_some_and(visible) || visible(offset + 1);
                    (painted || boundary).then(|| (character.character(), painted.then(|| uncrop_rect(page.page_crop, character.bounds()))))
                }),
            )
        })
    }

    fn visible_annotation_regions(&self) -> Vec<(usize, NormalizedRect)> {
        let height = self.flow_column_height().max(1.0);
        let base = self.flow_base_index();
        let mut regions = Vec::new();
        for slot in 0..self.visible_columns_count() {
            for display in screen_column_stream(base, slot, self.display_column_count().unwrap_or(0)).take(if self.zoom_mode == PdfZoomMode::FitHeight { 1 } else { 2 }) {
                for column in columns_for_display(self.fit_width_plan.columns(), display) {
                    let top = (display - base - slot) as f32 * height + self.column_offset_within_display(*column) - self.flow_remainder();
                    let from = (-top).max(0.0);
                    let to = (height - top).min(column.display_height());
                    if from >= to {
                        continue;
                    }
                    let (_, start) = column.column_point_to_page((0.0, from / column.display_height()));
                    let (_, end) = column.column_point_to_page((1.0, to / column.display_height()));
                    let rect = column.page_rect();
                    regions.push((column.page_index(), uncrop_rect(self.geometry_crop(column.page_index()), NormalizedRect::clamped(rect.left(), start, rect.width(), end - start))));
                }
            }
        }
        regions
    }

    fn update_annotation_regions(&mut self) -> bool {
        let regions = self.visible_annotation_regions();
        if self.annotation_regions == regions {
            return false;
        }
        self.annotation_regions = regions;
        true
    }

    fn replace_display_pages(&mut self, pages: Vec<(usize, Arc<DisplayPage>)>, cx: &mut Context<Self>) {
        // Different raster tiles can share the same text layer. Refresh when
        // text layers or visible regions change, independently of raster tiles.
        let contains = |pages: &[(usize, Arc<DisplayPage>)], index, crop| pages.iter().any(|(candidate, page)| *candidate == index && page.page_crop == crop);
        let changed = self.pages.iter().any(|(index, page)| !contains(&pages, *index, page.page_crop)) || pages.iter().any(|(index, page)| !contains(&self.pages, *index, page.page_crop));
        self.pages = pages;
        if self.selection_drag.is_some() {
            self.retain_selection_text();
            self.update_selection();
        }
        let regions_changed = self.update_annotation_regions();
        if changed || regions_changed {
            cx.emit(PdfViewEvent::TextLayersChanged);
        }
    }

    pub fn clear_text_selection(&mut self, cx: &mut Context<Self>) {
        self.clear_selection();
        cx.notify();
    }

    pub fn set_annotations(&mut self, mut annotations: Vec<PdfAnnotationOverlay>, cx: &mut Context<Self>) {
        annotations.sort_by_key(|annotation| annotation.page_index);
        if self.annotations.as_ref() == annotations.as_slice() {
            return;
        }
        self.annotations = Arc::from(annotations);
        self.annotation_paint = annotation_paint::quiet_overlays(&self.annotations, self.active_annotation_id.as_deref()).into();
        cx.notify();
    }

    /// All hit targets sharing page text with the supplied annotation.
    pub fn overlapping_annotation_ids(&self, id: &str) -> Vec<String> {
        let Some(anchor) = self.annotations.iter().find(|annotation| annotation.id == id) else { return Vec::new() };
        annotations_for_page(&self.annotations, anchor.page_index)
            .iter()
            .filter(|annotation| anchor.rects.iter().any(|left| annotation.rects.iter().any(|right| annotation_paint::overlaps(*left, *right))))
            .map(|annotation| annotation.id.clone())
            .collect()
    }

    pub fn reading_request(&self, page: usize) -> Option<impl std::future::Future<Output = PdfResult<Vec<pdf_reader_core::PdfReadingFragment>>> + 'static> {
        let session = self.session.clone()?;
        Some(async move { session.reading_fragments(page).await })
    }

    pub fn set_reading_highlight(&mut self, target: Option<(usize, Vec<NormalizedRect>)>, cx: &mut Context<Self>) {
        self.reading_highlight = target.map(|(page, rects)| (page, Arc::from(rects)));
        cx.notify();
    }
    pub fn follow_reading_fragment(&mut self, page: usize, rects: Vec<NormalizedRect>, cx: &mut Context<Self>) {
        let revision = self.navigation_revision;
        if let Some(bounds) = rects.first() {
            self.reveal_passage(page, *bounds, false, cx);
        }
        self.navigation_revision = revision;
        self.set_reading_highlight(Some((page, rects)), cx);
    }
    pub fn advance_reading_page(&mut self, page: usize, cx: &mut Context<Self>) {
        let revision = self.navigation_revision;
        self.set_page_impl(page, false, cx);
        self.navigation_revision = revision;
    }

    pub fn set_active_annotation(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.active_annotation_id.as_deref() == id.as_deref() {
            return;
        }
        self.active_annotation_id = id.map(Arc::from);
        self.annotation_paint = annotation_paint::quiet_overlays(&self.annotations, self.active_annotation_id.as_deref()).into();
        cx.notify();
    }

    /// Where the passage being annotated sits in the window: the active
    /// annotation if there is one, otherwise the live selection.
    ///
    /// A page rect becomes a window rect only when a page column is painted, so
    /// this reports what the last frame drew. The panel that reads it opens on
    /// the frame after the passage was marked, by which time the value is
    /// there; `None` means nothing was on screen to place against, and the
    /// caller falls back to the pointer.
    pub fn passage_bounds(&self) -> Option<Bounds<Pixels>> {
        self.passage_bounds.get()
    }

    pub fn reveal_annotation(&mut self, page_index: usize, bounds: NormalizedRect, cx: &mut Context<Self>) {
        self.reveal_passage(page_index, bounds, true, cx);
    }

    fn reveal_passage(&mut self, page_index: usize, bounds: NormalizedRect, remember: bool, cx: &mut Context<Self>) {
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        if page_index >= self.page_count() {
            return;
        }
        if remember {
            self.remember_jump();
        }

        self.pending_search_scroll = Some((page_index, bounds));
        self.seek_viewport_anchor(FitWidthAnchor::new(page_index, 0.0), false, cx);
        self.source_position = FitWidthAnchor::new(page_index, 0.0);
        self.reset_page_scroll();
        self.clear_selection();
        self.request_current_pages(cx);
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn render_priority_window(&self) -> Vec<usize> {
        let PdfZoomMode::FitWidth { columns } = self.zoom_mode else { return Vec::new() };
        let Some(info) = self.info() else { return Vec::new() };
        let visible = self.visible_columns().iter().map(|column| column.page_index()).collect::<Vec<_>>();
        info.render_window(self.current_page(), &visible, columns.clamp(MIN_VISIBLE_PAGE_COUNT, MAX_VISIBLE_PAGE_COUNT))
    }

    fn request_current_pages(&mut self, cx: &mut Context<Self>) {
        if self.info().is_some() {
            self.rebuild_fit_width_plan();
        }
        let window = self.render_priority_window();
        self.render_generation = self.render_generation.wrapping_add(1);
        let generation = self.render_generation;
        let missing_geometry = self.render_window_columns().iter().map(|column| PageGeometryKey { page_index: column.page_index(), trim_margins: self.trim_margins }).filter(|key| !self.page_geometry.contains_key(key)).collect::<Vec<_>>();
        if !missing_geometry.is_empty() && self.session.is_some() {
            if !self.geometry_loading {
                self.start_geometry(missing_geometry, cx);
            }
            if self.update_annotation_regions() {
                cx.emit(PdfViewEvent::TextLayersChanged);
            }
            self.emit_position_changed(cx);
            cx.notify();
            return;
        }
        if self.reveal_pending_search() {
            self.request_current_pages(cx);
            return;
        }
        let mut keys = self.visible_render_keys();
        if !window.is_empty() {
            keys.sort_by_key(|key| window.iter().position(|page| *page == key.page_index()).unwrap_or(usize::MAX));
        }
        if keys.is_empty() {
            self.replace_display_pages(Vec::new(), cx);
            self.emit_position_changed(cx);
            cx.notify();
            return;
        }
        let pages = self.display_pages(&keys);
        self.replace_display_pages(pages, cx);
        let missing_keys = keys.into_iter().filter(|key| !self.display_cache.contains(*key)).collect::<Vec<_>>();
        if missing_keys.is_empty() {
            self.pending_render = None;
        } else if self.rendering {
            self.pending_render = Some((generation, missing_keys));
        } else {
            self.error = None;
            self.start_render(generation, missing_keys, cx);
        }
        self.emit_position_changed(cx);
        cx.notify();
    }

    fn start_geometry(&mut self, mut keys: Vec<PageGeometryKey>, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else { return };
        let window = self.render_priority_window();
        keys.sort_by_key(|key| (window.iter().position(|page| *page == key.page_index).unwrap_or(usize::MAX), key.page_index));
        keys.dedup();
        self.geometry_loading = true;
        let generation = self.render_generation;
        cx.spawn(async move |this, cx| {
            let mut completed = true;
            for key in keys {
                // Do not enqueue another page from a window that navigation or
                // settings have already replaced.
                if !this.update(cx, |this, _| this.render_generation == generation).unwrap_or(false) {
                    completed = false;
                    break;
                }
                let result = session.page_geometry(key.page_index, key.trim_margins).await;
                let proceed = this
                    .update(cx, |this, cx| match result {
                        Ok(geometry) => {
                            this.page_geometry.insert(key, geometry);
                            this.geometry_revision = this.geometry_revision.wrapping_add(1);
                            this.rebuild_fit_width_plan();
                            this.render_generation == generation
                        }
                        Err(error) => {
                            if this.render_generation == generation {
                                this.error = Some(components::user_facing_error(&error, text!(reader::could_not_analyze_this_pdf_page_try_reopening_the_book)).to_owned());
                                cx.notify();
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !proceed {
                    completed = false;
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.geometry_loading = false;
                if completed || this.render_generation != generation {
                    this.request_current_pages(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn visible_render_keys(&self) -> Vec<PageRenderKey> {
        let mut keys = Vec::new();
        for column in self.render_window_columns() {
            let column = self.painting_column(*column);
            let width = self.render_target_width(column.page_index());
            let Some(page) = self.info().and_then(|info| info.page(column.page_index())) else { continue };
            let crop = self.geometry_crop(column.page_index());
            let full_height = (page.height_points as f64 / page.width_points as f64 * width as f64).round().max(1.0) as f32;
            let crop_top = (crop.top() * full_height).floor();
            let crop_height = (crop.bottom() * full_height).ceil() - crop_top;
            let source_top = crop.top() + column.page_rect().top() * crop.height();
            let source_bottom = crop.top() + column.page_rect().bottom() * crop.height();
            let top = (source_top * full_height).floor() - crop_top;
            let bottom = ((source_bottom * full_height).ceil() - crop_top).min(crop_height).max(1.0);
            let first = top.max(0.0) as u32 / DISPLAY_TILE_HEIGHT;
            let last = (bottom as u32 - 1) / DISPLAY_TILE_HEIGHT;
            for tile in first..=last {
                let key = PageRenderKey::with_margin_trim(column.page_index(), width, self.trim_margins).with_paper_color(self.paper_color).with_ink_color(self.ink_color).with_tile(tile);
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    fn display_pages(&mut self, keys: &[PageRenderKey]) -> Vec<(usize, Arc<DisplayPage>)> {
        let mut pages = Vec::new();
        // Tile indices at different resolutions cover different PDF regions.
        // Keep the nearest older set in source coordinates, underneath exact
        // tiles, instead of substituting the same tile index at another size.
        for key in keys {
            if !self.display_cache.contains(*key) {
                for page in pdf_fallback_pages(&mut self.display_cache, *key) {
                    if !pages.iter().any(|(_, existing)| Arc::ptr_eq(existing, &page)) {
                        pages.push((key.page_index(), page));
                    }
                }
            }
        }
        for key in keys {
            if let Some(page) = self.display_cache.get(*key)
                && !pages.iter().any(|(_, existing)| Arc::ptr_eq(existing, &page))
            {
                pages.push((key.page_index(), page));
            }
        }
        pages
    }

    fn start_render(&mut self, generation: u64, keys: Vec<PageRenderKey>, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if keys.is_empty() {
            return;
        }
        self.rendering = true;
        cx.spawn(async move |this, cx| {
            for key in keys {
                // The previous generation may have finished this page while this
                // batch was pending. Never raster an already cached key again.
                match this.update(cx, |this, _| (this.render_generation == generation, this.display_cache.contains(key))) {
                    Ok((true, false)) => {}
                    Ok((true, true)) => continue,
                    _ => break,
                }
                let page_session = session.clone();
                let result = page_session.render_for_display(key).await;
                let keep_rendering = this.update(cx, |this, cx| this.apply_rendered_page(generation, key, result, cx)).unwrap_or(false);
                if !keep_rendering {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.rendering = false;
                let next_render = this.pending_render.take().filter(|(next_generation, _)| *next_generation == this.render_generation);
                if next_render.is_some() {
                    // Refresh both the display and missing keys: the finished
                    // render can now satisfy part or all of the pending window.
                    this.request_current_pages(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_rendered_page(&mut self, generation: u64, key: PageRenderKey, result: PdfResult<pdf_reader_core::RenderedPdfBgraPage>, cx: &mut Context<Self>) -> bool {
        if let Ok(rendered) = &result
            && self.embedded_annotation_pages.insert(key.page_index())
            && !rendered.embedded_annotations().is_empty()
        {
            cx.emit(PdfViewEvent::EmbeddedAnnotations(rendered.embedded_annotations().to_vec()));
        }
        let rendered = match result {
            Ok(rendered) => rendered,
            Err(error) => {
                if self.render_generation == generation {
                    self.error = Some(components::user_facing_error(&error, text!(reader::could_not_display_this_pdf_page_try_reopening_the_book)).to_owned());
                    cx.notify();
                }
                return false;
            }
        };
        let page = match DisplayPage::from_rendered(rendered) {
            Ok(page) => Arc::new(page),
            Err(error) => {
                if self.render_generation == generation {
                    self.error = Some(components::user_facing_error(&error, text!(reader::could_not_display_this_pdf_page_try_reopening_the_book)).to_owned());
                    cx.notify();
                }
                return false;
            }
        };
        self.display_cache.insert(key, page.clone(), page.raster.byte_len);
        if self.render_generation != generation {
            return false;
        }
        let pages = self.display_pages(&self.visible_render_keys());
        self.replace_display_pages(pages, cx);
        self.emit_position_changed(cx);
        cx.notify();
        true
    }

    fn remember_jump(&self) {
        if self.pending_jump_origin.get().is_none() {
            self.pending_jump_origin.set(Some(self.current_page()));
        }
    }

    fn emit_position_changed(&self, cx: &mut Context<Self>) {
        if self.pending_search_scroll.is_none()
            && let Some(from) = self.pending_jump_origin.take()
            && from != self.current_page()
        {
            cx.emit(PageEvent::NavigationJump { from });
        }
        cx.emit(PageEvent::PositionChanged { page: self.current_page(), total: self.page_count(), last_visible_page: self.visible_page_range().map_or(self.current_page(), |(_, last)| last) });
    }

    fn reset_page_scroll(&mut self) {
        let anchor = self.display_anchor(self.source_position);
        self.flow_offset = self.flow_offset_for_page_y(anchor.page_index(), anchor.page_y()).unwrap_or(0.0).clamp(0.0, self.max_flow_offset());
        self.scroll_handle.set_offset(point(Pixels::ZERO, Pixels::ZERO));
        self.update_source_position();
    }

    /// Rebuilds the visible columns directly from a source position. This is
    /// deliberately independent of the pager history: page jumps, search
    /// results, and future scrollbar targets may all name an anchor that has
    /// never been visible before.
    fn seek_viewport_anchor(&mut self, anchor: FitWidthAnchor, remember_previous: bool, cx: &mut Context<Self>) -> bool {
        self.touch_momentum.cancel();
        self.scroll_animation = None;
        if !self.reflow_viewport_anchor(anchor, remember_previous) {
            return false;
        }
        self.request_current_pages(cx);
        true
    }

    fn viewport_starts_at(&self, anchor: FitWidthAnchor) -> bool {
        self.flow_offset == 0.0 && self.flow_anchor_at(0.0).is_some_and(|start| start.page_index() == anchor.page_index() && (start.page_y() - anchor.page_y()).abs() <= f32::EPSILON * 4.0)
    }

    /// Position changes in an anchored viewport must repack its columns. A
    /// vertical translation would carry the unused column tails into the
    /// middle of the screen and splice in the next preplanned column.
    fn reflow_viewport_anchor(&mut self, anchor: FitWidthAnchor, remember_previous: bool) -> bool {
        // Restoring the displayed source anchor must not invalidate the page
        // turn history or start an unnecessary layout pass.
        if self.viewport_pager.is_some() && self.viewport_starts_at(anchor) {
            return true;
        }
        let source = self.source_anchor(anchor);
        let reflowed = self.viewport_pager.as_mut().and_then(|pager| pager.seek(source, remember_previous).ok().map(|_| pager.window().plan().clone()));
        let Some(plan) = reflowed else {
            return false;
        };
        self.apply_viewport_plan(plan);
        true
    }

    fn apply_viewport_plan(&mut self, plan: FitWidthPlan) {
        self.fit_width_plan = plan;
        self.flow_offset = 0.0;
        self.scroll_handle.set_offset(point(Pixels::ZERO, Pixels::ZERO));
        if let Some(pager) = &self.viewport_pager {
            let anchor = pager.window().start();
            self.source_position = anchor;
        } else {
            self.update_source_position();
        }
        self.navigation_offsets.take();
    }

    /// Switches between source-anchored viewport windows. The next window is
    /// planned from the old end anchor; backward restores the previous start
    /// anchor. No display-column index is carried across the transition.
    fn move_viewport_anchor(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        let Some(pager) = self.viewport_pager.as_mut() else {
            return false;
        };
        let moved = if forward { pager.forward() } else { pager.backward() };
        let Ok(true) = moved else {
            return false;
        };
        let plan = pager.window().plan().clone();
        self.apply_viewport_plan(plan);
        if self.selection_drag.is_none() {
            self.clear_selection();
        }
        self.request_current_pages(cx);
        true
    }

    fn animate_anchor_scroll(&mut self, anchor: FitWidthAnchor, cx: &mut Context<Self>) {
        let distance = self.viewport_pager.as_ref().and_then(|pager| pager.distance_to(anchor)).unwrap_or(0.0);
        if !PageTurn::<PdfFlowSnapshot>::enabled(cx) || distance == 0.0 {
            self.seek_viewport_anchor(self.display_anchor(FitWidthAnchor::new(anchor.page_index(), anchor.page_y())), false, cx);
            return;
        }
        self.animate_flow_scroll(-distance, cx);
        let target = FitWidthAnchor::new(anchor.page_index(), anchor.page_y());
        if let Some(animation) = &mut self.scroll_animation {
            animation.target_anchor = Some(target);
        }
    }

    fn animate_item_scroll(&mut self, target: f32, cx: &mut Context<Self>) {
        if !PageTurn::<PdfFlowSnapshot>::enabled(cx) {
            self.set_flow_offset(target, cx);
            return;
        }
        let target_anchor = self.viewport_pager.as_ref().and_then(|_| self.flow_anchor_at(target));
        self.animate_flow_scroll(self.flow_offset - target, cx);
        let target_anchor = target_anchor.map(|anchor| self.source_anchor(anchor));
        if let Some(animation) = &mut self.scroll_animation {
            animation.target_anchor = target_anchor;
        }
    }

    fn animate_flow_scroll(&mut self, delta_y: f32, cx: &mut Context<Self>) {
        if !delta_y.is_finite() || delta_y == 0.0 {
            return;
        }
        self.pending_search_scroll = None;
        self.navigation_revision = self.navigation_revision.wrapping_add(1);
        self.page_turn = None;
        self.swipe_preview.clear();
        if !PageTurn::<PdfFlowSnapshot>::enabled(cx) {
            self.finish_scroll_animation(cx);
            self.sync_flow_scroll_target(delta_y, cx);
            return;
        }
        // Retarget from the position currently on screen, retaining all of
        // the wheel burst's unapplied distance, including direction changes.
        let distance = self.scroll_animation.take().map_or(0.0, |animation| animation.remaining()) - delta_y;
        self.scroll_animation = Some(PdfScrollAnimation { distance, applied: 0.0, started_at: Instant::now(), target_anchor: None });
        cx.notify();
    }

    fn finish_scroll_animation(&mut self, cx: &mut Context<Self>) {
        if let Some(animation) = self.scroll_animation.take() {
            if let Some(anchor) = animation.target_anchor {
                self.seek_viewport_anchor(self.display_anchor(anchor), false, cx);
            } else {
                self.sync_flow_scroll_target(-animation.remaining(), cx);
            }
        }
    }

    fn advance_scroll_animation(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(mut animation) = self.scroll_animation.take() else { return false };
        let (delta, finished) = animation.step(!PageTurn::<PdfFlowSnapshot>::enabled(cx));
        if finished && let Some(anchor) = animation.target_anchor {
            self.seek_viewport_anchor(self.display_anchor(anchor), false, cx);
        } else if delta != 0.0 {
            self.sync_flow_scroll_target(-delta, cx);
        }
        if !finished {
            self.scroll_animation = Some(animation);
        }
        !finished
    }

    fn sync_flow_scroll_target(&mut self, delta_y: f32, cx: &mut Context<Self>) {
        self.page_turn = None;
        self.swipe_preview.clear();
        if let Some(pager) = &mut self.viewport_pager {
            if pager.scroll_by(-delta_y).unwrap_or(false) {
                let plan = pager.window().plan().clone();
                self.apply_viewport_plan(plan);
                self.request_current_pages(cx);
            }
            return;
        }
        self.set_flow_offset(self.flow_offset - delta_y, cx);
    }

    fn page_drag(&self, travel: Point<f32>) -> Point<f32> {
        if self.zoom_mode == PdfZoomMode::FitHeight { travel } else { point(0.0, flow_scroll_delta(travel, self.right_to_left)) }
    }

    /// Physical wheel bursts turn one complete page in fit-height mode.
    fn handle_wheel_scroll(&mut self, travel: Point<f32>, cx: &mut Context<Self>) {
        let delta = flow_scroll_delta(travel, self.right_to_left);
        if !delta.is_finite() || delta == 0.0 {
            return;
        }
        self.wheel_delta += delta;
        self.wheel_debounce.take();
        let timer = cx.background_executor().timer(WHEEL_SCROLL_END_DELAY);
        self.wheel_debounce = Some(cx.spawn(async move |view, cx| {
            timer.await;
            let _ = view.update(cx, |view, cx| view.finish_fit_height_scroll(cx));
        }));
    }

    fn finish_fit_height_scroll(&mut self, cx: &mut Context<Self>) {
        self.wheel_debounce.take();
        let delta = std::mem::take(&mut self.wheel_delta);
        if self.zoom_mode != PdfZoomMode::FitHeight {
            return;
        }
        if delta < 0.0 {
            self.turn_page(true, cx);
        } else if delta > 0.0 {
            self.turn_page(false, cx);
        }
    }

    /// Resolves one pointer position through the horizontally streamed column
    /// layout. All selection and annotation input uses this single mapping.
    fn interaction_target(&self, position: Point<Pixels>, surface: Bounds<Pixels>) -> Option<PdfInteractionTarget> {
        let column_height = self.flow_column_height().max(1.0);
        let relative_x = f32::from(position.x - surface.origin.x);
        let relative_y = f32::from(position.y - surface.origin.y);
        if relative_x < 0.0 || relative_y < 0.0 || relative_x >= f32::from(surface.size.width) || relative_y >= f32::from(surface.size.height) {
            return None;
        }
        let slots = self.screen_slots(f32::from(surface.size.width));
        let (slot_index, _) = slots.iter().enumerate().find(|(_, slot)| relative_x >= slot.0 && relative_x < slot.0 + slot.1)?;
        let streamed_y = relative_y + self.flow_remainder();
        let stream_index = (streamed_y / column_height).floor() as usize;
        if stream_index > 1 || (self.zoom_mode == PdfZoomMode::FitHeight && stream_index != 0) {
            return None;
        }
        let display_index = self.flow_base_index().checked_add(slot_index)?.checked_add(stream_index)?;
        let (_, column, bounds) = self.screen_fragments(surface).find(|(slot, column, bounds)| {
            *slot == slot_index && column.display_column_index() == display_index && bounds.left() <= position.x && position.x <= bounds.right() && bounds.top() <= position.y && position.y <= bounds.bottom()
        })?;
        let page_point = column.column_point_to_page(normalized_point(position, bounds));
        let page_display_size = (f32::from(bounds.size.width) / column.page_rect().width().max(f32::EPSILON), f32::from(bounds.size.height) / column.page_rect().height().max(f32::EPSILON));
        Some(PdfInteractionTarget { page_index: column.page_index(), page_point, page_display_size })
    }

    fn annotation_at(&self, target: PdfInteractionTarget) -> Option<String> {
        let page = self.pages.iter().find(|(page_index, _)| *page_index == target.page_index)?.1.as_ref();
        annotations_for_page(&self.annotations, target.page_index)
            .iter()
            .find(|annotation| annotation.rects.iter().filter_map(|rect| page.map_rect(*rect)).any(|rect| normalized_rect_contains(rect, target.page_point)))
            .map(|annotation| annotation.id.clone())
    }

    fn selection_anchor_source_index(&self, target: PdfInteractionTarget) -> Option<usize> {
        let page = self.pages.iter().find(|(page_index, _)| *page_index == target.page_index)?.1.as_ref();
        // The displayed geometry is ready even while PDFium is busy rendering.
        // Distances are measured in screen pixels so tall/narrow pages retain
        // the same hit tolerance in both directions.
        cached_character_index(&page.text_layout, target.page_point, target.page_display_size)
    }

    fn reveal_pending_search(&mut self) -> bool {
        let Some((page_index, hit)) = self.pending_search_scroll.take() else {
            return false;
        };
        let Some(geometry) = self.page_geometry.get(&PageGeometryKey { page_index, trim_margins: self.trim_margins }) else {
            self.pending_search_scroll = Some((page_index, hit));
            return false;
        };
        let Some(hit) = crop_rect(geometry.crop, hit) else {
            return false;
        };
        if self.viewport_pager.is_some() {
            let anchor = FitWidthAnchor::new(page_index, hit.top());
            let changed = !self.viewport_starts_at(anchor);
            if self.reflow_viewport_anchor(anchor, false) {
                return changed;
            }
        }
        let before = self.source_position;
        let target_y = (hit.top() + hit.height() * 0.5).clamp(0.0, 1.0);
        self.flow_offset = self.flow_offset_for_page_y(page_index, target_y).unwrap_or(0.0).clamp(0.0, self.max_flow_offset());
        self.update_source_position();
        self.source_position != before
    }

    /// The page the layout is measured against.
    ///
    /// Trimming changes a page's effective size, so this follows the page being
    /// read rather than the document, and the page count changes with it.
    fn reference_page_size(&self) -> (f32, f32) {
        self.info()
            .and_then(|info| info.page(self.source_position.page_index()))
            .map(|page| {
                let crop = self.geometry_crop(self.source_position.page_index());
                (page.width_points * crop.width(), page.height_points * crop.height())
            })
            .unwrap_or((DEFAULT_PAGE_WIDTH_POINTS, DEFAULT_PAGE_HEIGHT_POINTS))
    }

    fn resolve_layout(&self) -> ResolvedLayout {
        resolve_layout(self.zoom_mode, self.viewport.width, self.flow_column_height(), self.reference_page_size(), self.page_gap)
    }

    fn page_display_width(&self) -> f32 {
        self.resolve_layout().column_width
    }

    fn flow_column_height(&self) -> f32 {
        self.viewport.height.max(1.0)
    }

    fn rebuild_fit_width_plan(&mut self) {
        self.viewport.pan_x = self.clamp_pan_x(self.viewport.pan_x);
        let session = self.session.clone();
        let Some(info) = session.as_ref().map(|session| session.info()) else {
            self.fit_width_plan = FitWidthPlan::default();
            self.viewport_pager = None;
            self.navigation_offsets.take();
            return;
        };
        let Some(viewport) = FitWidthViewport::new(self.page_display_width(), self.flow_column_height()) else {
            self.fit_width_plan = FitWidthPlan::default();
            self.viewport_pager = None;
            self.navigation_offsets.take();
            return;
        };
        let key = (self.page_display_width(), self.flow_column_height(), self.visible_page_count(), self.zoom_mode == PdfZoomMode::FitHeight, self.trim_margins, self.geometry_revision);
        if self.plan_key == Some(key) {
            return;
        }
        let same_margin_mode = self.plan_key.is_some_and(|previous| previous.4 == self.trim_margins);
        self.plan_key = Some(key);
        self.navigation_offsets.take();
        let pages = info
            .pages()
            .iter()
            .enumerate()
            .filter_map(|(page_index, page)| {
                let crop = self.geometry_crop(page_index);
                let (width, height) = (page.width_points * crop.width(), page.height_points * crop.height());
                FitWidthPage::new(page_index, width, height).map(|page| page.with_source_crop(crop))
            })
            .collect::<Vec<_>>();
        self.fit_width_plan = match self.zoom_mode {
            PdfZoomMode::FitHeight => {
                self.viewport_pager = None;
                FitWidthPlan::fit_page(pages, viewport)
            }
            PdfZoomMode::FitWidth { .. } | PdfZoomMode::Fixed { .. } => {
                let desired = FitWidthAnchor::new(self.source_position.page_index(), self.source_position.page_y());
                let start = if pages.iter().any(|page| page.page_index() == desired.page_index()) {
                    desired
                } else {
                    let next = pages.iter().find(|page| page.page_index() >= desired.page_index()).or_else(|| pages.last());
                    FitWidthAnchor::new(next.map_or(0, |page| page.page_index()), 0.0)
                };
                let pager_pages = pages
                    .iter()
                    .copied()
                    .map(|page| {
                        let bands = self.page_geometry.get(&PageGeometryKey { page_index: page.page_index(), trim_margins: self.trim_margins }).map(|geometry| geometry.break_avoidance.as_ref()).unwrap_or(&[]).to_vec();
                        (page, bands)
                    })
                    .collect::<Vec<_>>();
                let columns = self.visible_page_count();
                let pager = match self.viewport_pager.take() {
                    Some(mut pager) if same_margin_mode => pager.reconfigure(pager_pages, viewport, columns, start).map(|()| pager),
                    _ => FitWidthAnchorPager::new(pager_pages, viewport, columns, start),
                };
                match pager {
                    Ok(pager) => {
                        let plan = pager.window().plan().clone();
                        self.viewport_pager = Some(pager);
                        plan
                    }
                    Err(error) => {
                        log::warn!("planning anchored PDF viewport: {error}; falling back to document plan");
                        self.viewport_pager = None;
                        self.wrapped_plan(&pages, viewport)
                    }
                }
            }
        };
        if self.viewport_pager.is_some() {
            self.flow_offset = 0.0;
        } else {
            self.flow_offset = self.flow_offset_for_page_y(self.source_position.page_index(), 0.0).unwrap_or(0.0).clamp(0.0, self.max_flow_offset());
        }
    }

    /// Wraps every page into uninterrupted fit-width columns, degrading instead
    /// of leaving the reader with nothing to show.
    ///
    /// The planner rejects a whole document over one unplannable page, and an
    /// empty plan renders no columns, so the reader would sit on "Rendering PDF
    /// page…" forever. Internal slices use their exact geometric boundary;
    /// complete source pages continue below one another in a display column.
    fn wrapped_plan(&self, pages: &[FitWidthPage], viewport: FitWidthViewport) -> FitWidthPlan {
        let continuous_pages = pages.iter().copied().map(|page| {
            let bands = self.page_geometry.get(&PageGeometryKey { page_index: page.page_index(), trim_margins: self.trim_margins }).map(|geometry| geometry.break_avoidance.as_ref()).unwrap_or(&[]);
            (page, bands)
        });
        match FitWidthPlan::new_avoiding_breaks(continuous_pages, viewport) {
            Ok(plan) => plan,
            Err(error) => {
                log::warn!("planning continuous PDF fit-width columns: {error}; retrying without break avoidance");
                FitWidthPlan::new(pages.iter().copied(), viewport).unwrap_or_else(|error| {
                    log::warn!("planning PDF fit-width columns: {error}; falling back to whole pages");
                    FitWidthPlan::fit_page(pages.iter().copied(), viewport)
                })
            }
        }
    }

    fn visible_columns(&self) -> Vec<FitWidthColumn> {
        let Some(total) = self.display_column_count() else {
            return Vec::new();
        };
        let visible = visible_flow_indices(self.flow_base_index(), total, self.visible_page_count());
        let Some(first) = visible.first().copied() else { return Vec::new() };
        let last = visible.last().copied().unwrap_or(first);
        columns_for_display_range(self.fit_width_plan.columns(), first, last).to_vec()
    }

    fn visible_columns_count(&self) -> usize {
        self.visible_page_count().min(self.display_column_count().unwrap_or(0))
    }

    fn screen_column_widths(&self) -> SmallVec<[f32; MAX_VISIBLE_PAGE_COUNT]> {
        (0..self.visible_columns_count())
            .map(|slot| {
                if self.zoom_mode == PdfZoomMode::FitHeight {
                    columns_for_display(self.fit_width_plan.columns(), self.flow_base_index() + slot).first().map_or(self.page_display_width(), |column| column.display_width())
                } else {
                    self.page_display_width()
                }
            })
            .collect()
    }

    fn screen_slots(&self, width: f32) -> SmallVec<[(f32, f32); MAX_VISIBLE_PAGE_COUNT]> {
        page_slots(width, &self.screen_column_widths(), self.right_to_left, self.page_gap).into_iter().map(|(left, width)| (left + self.viewport.pan_x, width)).collect()
    }

    /// Page fragments in screen coordinates, shared by hit testing and selection.
    fn screen_fragments(&self, surface: Bounds<Pixels>) -> impl Iterator<Item = (usize, FitWidthColumn, Bounds<Pixels>)> + '_ {
        self.screen_slots(f32::from(surface.size.width)).into_iter().enumerate().flat_map(move |(slot, (left, width))| {
            screen_column_stream(self.flow_base_index(), slot, self.display_column_count().unwrap_or(0)).take(if self.zoom_mode == PdfZoomMode::FitHeight { 1 } else { 2 }).flat_map(move |display| {
                columns_for_display(self.fit_width_plan.columns(), display).iter().map(move |column| {
                    let column = self.painting_column(*column);
                    let inset = if self.zoom_mode == PdfZoomMode::FitHeight { ((width - column.display_width()) * 0.5).max(0.0) } else { 0.0 };
                    let top = (display - self.flow_base_index() - slot) as f32 * self.flow_column_height() + self.column_offset_within_display(column) - self.flow_remainder();
                    let bounds = Bounds { origin: surface.origin + point(px(left + inset), px(top)), size: size(px(column.display_width()), px(column.display_height())) };
                    (slot, column, bounds)
                })
            })
        })
    }

    fn render_window_columns(&self) -> &[FitWidthColumn] {
        let Some(total) = self.display_column_count() else { return &[] };
        let first_visible = self.flow_base_index().min(total.saturating_sub(1));
        let first = first_visible.saturating_sub(1);
        let last = (first_visible + self.visible_page_count().max(1)).min(total.saturating_sub(1));
        columns_for_display_range(self.fit_width_plan.columns(), first, last)
    }

    fn display_column_count(&self) -> Option<usize> {
        self.fit_width_plan.columns().last().map(|column| column.display_column_index() + 1)
    }

    fn flow_base_index(&self) -> usize {
        self.split_flow_offset(self.flow_offset).0
    }

    fn flow_remainder(&self) -> f32 {
        self.split_flow_offset(self.flow_offset).1
    }

    fn split_flow_offset(&self, offset: f32) -> (usize, f32) {
        let column_height = self.flow_column_height().max(1.0);
        let offset = offset.max(0.0);
        if self.zoom_mode == PdfZoomMode::FitHeight {
            // Multiplying a fractional viewport height by a page index can
            // round below the page boundary. Flooring or taking the remainder
            // then selects the previous page or shifts this one out of view.
            return ((offset / column_height).round() as usize, 0.0);
        }
        ((offset / column_height).floor() as usize, offset.rem_euclid(column_height))
    }

    fn max_flow_offset(&self) -> f32 {
        let total = self.display_column_count().unwrap_or(0);
        total.saturating_sub(self.visible_page_count().max(1)) as f32 * self.flow_column_height()
    }

    fn column_offset_within_display(&self, target: FitWidthColumn) -> f32 {
        if self.zoom_mode == PdfZoomMode::FitHeight {
            return ((self.flow_column_height() - target.display_height()) * 0.5).max(0.0);
        }
        columns_for_display(self.fit_width_plan.columns(), target.display_column_index()).iter().take_while(|column| column.flow_index() != target.flow_index()).map(|column| column.leading_page_gap() + column.display_height()).sum::<f32>()
            + target.leading_page_gap()
    }

    fn painting_column(&self, column: FitWidthColumn) -> FitWidthColumn {
        if self.zoom_mode == PdfZoomMode::FitHeight || column.page_rect().bottom() >= 1.0 {
            return column;
        }
        // Show the partial line through the viewport edge while the original
        // safe boundary keeps that whole line at the next column's start.
        column.extended_to_display_height(self.flow_column_height() - self.column_offset_within_display(column))
    }

    fn flow_offset_for_column(&self, column: FitWidthColumn, column_y: f32) -> f32 {
        if self.zoom_mode == PdfZoomMode::FitHeight {
            return column.display_column_index() as f32 * self.flow_column_height();
        }
        column.display_column_index() as f32 * self.flow_column_height() + self.column_offset_within_display(column) + column_y.clamp(0.0, 1.0) * column.display_height()
    }

    fn flow_offset_for_page_y(&self, page_index: usize, display_y: f32) -> Option<f32> {
        let column = columns_for_page(self.fit_width_plan.columns(), page_index).iter().copied().find(|column| column.page_point_to_column((0.5, display_y)).is_some())?;
        let column_y = column.page_point_to_column((0.5, display_y))?.1;
        Some(self.flow_offset_for_column(column, column_y))
    }

    fn flow_anchor_at(&self, offset: f32) -> Option<FitWidthAnchor> {
        let (display_index, remainder) = self.split_flow_offset(offset);
        let columns = columns_for_display(self.fit_width_plan.columns(), display_index);
        let first = *columns.first()?;
        if self.zoom_mode == PdfZoomMode::FitHeight {
            return Some(FitWidthAnchor::new(first.page_index(), 0.0));
        }
        let mut start = 0.0;
        for column in columns {
            start += column.leading_page_gap();
            let end = start + column.display_height();
            if remainder <= end {
                let column_y = ((remainder - start) / column.display_height().max(1.0)).clamp(0.0, 1.0);
                return Some(FitWidthAnchor::new(column.page_index(), column.column_point_to_page((0.5, column_y)).1));
            }
            start = end;
        }
        let column = *columns.last().unwrap_or(&first);
        Some(FitWidthAnchor::new(column.page_index(), column.page_rect().bottom()))
    }

    fn set_flow_offset(&mut self, offset: f32, cx: &mut Context<Self>) {
        if self.viewport_pager.is_some()
            && let Some(anchor) = self.flow_anchor_at(offset.clamp(0.0, self.max_flow_offset()))
            && self.seek_viewport_anchor(anchor, false, cx)
        {
            return;
        }
        let previous_base = self.flow_base_index();
        self.flow_offset = if self.zoom_mode == PdfZoomMode::FitHeight { whole_page_offset(offset, self.flow_column_height()) } else { offset }.clamp(0.0, self.max_flow_offset());
        self.scroll_handle.set_offset(point(Pixels::ZERO, Pixels::ZERO));
        self.update_source_position();
        if self.flow_base_index() != previous_base {
            self.request_current_pages(cx);
        } else {
            self.emit_position_changed(cx);
            cx.notify();
        }
    }

    fn atomic_flow_offsets(&mut self) -> Arc<[f32]> {
        let extent = (self.flow_column_height(), self.max_flow_offset());
        if let Some(cached) = self.navigation_offsets.as_ref()
            && (cached.column_height, cached.maximum_offset) == extent
        {
            return cached.offsets.clone();
        }
        let mut offsets = vec![0.0, self.max_flow_offset()];
        offsets.extend(self.fit_width_plan.columns().iter().copied().map(|column| self.flow_offset_for_column(column, 0.0)));
        for (key, geometry) in &self.page_geometry {
            if key.trim_margins != self.trim_margins {
                continue;
            }
            offsets.extend(geometry.break_avoidance.iter().filter_map(|(top, _)| self.flow_offset_for_page_y(key.page_index, *top)));
        }
        offsets.retain(|offset| offset.is_finite() && *offset >= 0.0 && *offset <= self.max_flow_offset());
        offsets.sort_by(f32::total_cmp);
        offsets.dedup_by(|left, right| (*left - *right).abs() < 0.5);
        let offsets: Arc<[f32]> = offsets.into();
        self.navigation_offsets = Some(NavigationOffsets { column_height: extent.0, maximum_offset: extent.1, offsets: offsets.clone() });
        offsets
    }

    fn geometry_crop(&self, page_index: usize) -> NormalizedRect {
        self.page_geometry.get(&PageGeometryKey { page_index, trim_margins: self.trim_margins }).map_or(NormalizedRect::clamped(0.0, 0.0, 1.0, 1.0), |geometry| geometry.crop)
    }

    fn display_anchor(&self, source: FitWidthAnchor) -> FitWidthAnchor {
        let crop = self.geometry_crop(source.page_index());
        FitWidthAnchor::new(source.page_index(), (source.page_y() - crop.top()) / crop.height())
    }

    fn source_anchor(&self, display: FitWidthAnchor) -> FitWidthAnchor {
        let crop = self.geometry_crop(display.page_index());
        FitWidthAnchor::new(display.page_index(), crop.top() + display.page_y() * crop.height())
    }

    fn update_source_position(&mut self) {
        if let Some(anchor) = self.flow_anchor_at(self.flow_offset) {
            self.source_position = self.source_anchor(anchor);
        }
    }

    fn current_page_position(&self) -> f32 {
        self.source_position.page_y()
    }

    fn restore_page_position(&mut self, full_page_position: f32) {
        if !full_page_position.is_finite() {
            return;
        }
        self.source_position = FitWidthAnchor::new(self.current_page(), full_page_position);
        let anchor = self.display_anchor(self.source_position);
        if self.viewport_pager.is_some() && self.viewport_starts_at(anchor) {
            return;
        }
        let source = self.source_position;
        if let Some(plan) = self.viewport_pager.as_mut().and_then(|pager| pager.restore_start(source).ok().map(|()| pager.window().plan().clone())) {
            self.apply_viewport_plan(plan);
            // Keep positions inside trimmed margins stable across mode changes.
            self.source_position = FitWidthAnchor::new(self.current_page(), full_page_position);
        } else {
            self.flow_offset = self.flow_offset_for_page_y(self.current_page(), anchor.page_y()).unwrap_or(0.0).clamp(0.0, self.max_flow_offset());
        }
    }
}

/// The zoom at which `columns` pages fill the viewport width.
fn width_fit_zoom(columns: usize, available_width: f32, page_width: f32, page_gap: f32) -> f32 {
    let gap = effective_page_gap(columns, available_width, page_gap);
    let columns = columns.max(1) as f32;
    let usable_width = (available_width - gap * (columns - 1.0)).max(1.0);
    PageZoom::FitWidth.scale((page_width, 1.0), (usable_width / columns, 1.0)).max(f32::MIN_POSITIVE)
}

/// How many columns of `column_width` fit across the viewport.
fn columns_that_fit(column_width: f32, available_width: f32, page_gap: f32) -> usize {
    let columns = ((available_width.max(1.0) + page_gap) / (column_width + page_gap).max(f32::MIN_POSITIVE)).floor();
    (columns.max(1.0) as usize).clamp(MIN_VISIBLE_PAGE_COUNT, MAX_VISIBLE_PAGE_COUNT)
}

/// Settles a [`PdfZoomMode`] into the zoom, column width and column count the
/// layout runs on.
///
/// Fixed zoom can exceed the viewport width; the document then pans on both axes.
fn resolve_layout(zoom_mode: PdfZoomMode, available_width: f32, available_height: f32, page_size: (f32, f32), page_gap: f32) -> ResolvedLayout {
    let (page_width, _) = page_size;
    let widest_zoom = width_fit_zoom(MIN_VISIBLE_PAGE_COUNT, available_width, page_width, page_gap);
    let (columns, zoom) = match zoom_mode {
        PdfZoomMode::FitWidth { columns } => {
            let columns = columns.clamp(MIN_VISIBLE_PAGE_COUNT, MAX_VISIBLE_PAGE_COUNT);
            (columns, width_fit_zoom(columns, available_width, page_width, page_gap))
        }
        PdfZoomMode::Fixed { zoom } => {
            let zoom = if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { widest_zoom };
            (columns_that_fit(page_width * zoom, available_width, page_gap), zoom)
        }
        PdfZoomMode::FitHeight => {
            let zoom = PageZoom::FitPage.scale(page_size, (available_width, available_height)).clamp(MIN_ZOOM, widest_zoom);
            (columns_that_fit(page_width * zoom, available_width, page_gap), zoom)
        }
    };
    ResolvedLayout { columns, column_width: (page_width * zoom).max(1.0), zoom }
}

fn visible_flow_indices(current: usize, total: usize, page_count: usize) -> Vec<usize> {
    if total == 0 {
        return Vec::new();
    }
    let page_count = page_count.max(1);
    let first = flow_window_start(current, total, page_count);
    (first..(first + page_count).min(total)).collect()
}

fn columns_for_display(columns: &[FitWidthColumn], display_index: usize) -> &[FitWidthColumn] {
    columns_for_display_range(columns, display_index, display_index)
}

fn columns_for_display_range(columns: &[FitWidthColumn], first: usize, last: usize) -> &[FitWidthColumn] {
    if first > last {
        return &[];
    }
    let start = columns.partition_point(|column| column.display_column_index() < first);
    let end = columns.partition_point(|column| column.display_column_index() <= last);
    &columns[start..end]
}

fn columns_for_page(columns: &[FitWidthColumn], page_index: usize) -> &[FitWidthColumn] {
    let start = columns.partition_point(|column| column.page_index() < page_index);
    let end = columns.partition_point(|column| column.page_index() <= page_index);
    &columns[start..end]
}

fn annotations_for_page(annotations: &[PdfAnnotationOverlay], page_index: usize) -> &[PdfAnnotationOverlay] {
    let start = annotations.partition_point(|annotation| annotation.page_index < page_index);
    let end = annotations.partition_point(|annotation| annotation.page_index <= page_index);
    &annotations[start..end]
}

fn screen_column_stream(base_index: usize, slot_index: usize, total: usize) -> impl Iterator<Item = usize> {
    let current = base_index.saturating_add(slot_index);
    [current, current.saturating_add(1)].into_iter().filter(move |index| *index < total)
}

fn flow_window_start(current: usize, total: usize, page_count: usize) -> usize {
    current.min(total.saturating_sub(page_count.max(1)))
}

fn whole_page_offset(offset: f32, viewport_height: f32) -> f32 {
    let height = viewport_height.max(1.0);
    (offset.max(0.0) / height).round() * height
}

fn page_slots(surface_width: f32, widths: &[f32], right_to_left: bool, page_gap: f32) -> SmallVec<[(f32, f32); MAX_VISIBLE_PAGE_COUNT]> {
    let gap = effective_page_gap(widths.len(), surface_width, page_gap);
    let mut left = ((surface_width - widths.iter().sum::<f32>() - gap * widths.len().saturating_sub(1) as f32) * 0.5).max(0.0);
    widths
        .iter()
        .map(|&width| {
            let slot = (if right_to_left { surface_width - left - width } else { left }, width);
            left += width + gap;
            slot
        })
        .collect()
}

fn next_snap_offset(current: f32, offsets: &[f32]) -> Option<f32> {
    offsets.get(offsets.partition_point(|offset| *offset <= current + 0.5)).copied()
}

fn previous_snap_offset(current: f32, offsets: &[f32]) -> Option<f32> {
    offsets.partition_point(|offset| *offset < current - 0.5).checked_sub(1).map(|index| offsets[index])
}

fn forward_page_snap_offset(current: f32, target: f32, offsets: &[f32]) -> Option<f32> {
    offsets.partition_point(|offset| *offset <= target + 0.5).checked_sub(1).map(|index| offsets[index]).filter(|offset| *offset > current + 0.5).or_else(|| next_snap_offset(current, offsets))
}

fn backward_page_snap_offset(current: f32, target: f32, offsets: &[f32]) -> Option<f32> {
    offsets.get(offsets.partition_point(|offset| *offset < target - 0.5)).copied().filter(|offset| *offset < current - 0.5).or_else(|| previous_snap_offset(current, offsets))
}

fn cached_character_index(layout: &PageTextGeometry, point: (f32, f32), display_size: (f32, f32)) -> Option<usize> {
    if !point.0.is_finite() || !point.1.is_finite() || !display_size.0.is_finite() || !display_size.1.is_finite() || display_size.0 <= 0.0 || display_size.1 <= 0.0 {
        return None;
    }
    layout
        .characters()
        .iter()
        .filter(|character| !character.character().is_control() && !character.character().is_whitespace())
        .map(|character| {
            let bounds = character.bounds();
            let dx = (point.0 - point.0.clamp(bounds.left(), bounds.right())) * display_size.0;
            let dy = (point.1 - point.1.clamp(bounds.top(), bounds.bottom())) * display_size.1;
            (character.source_index(), dx * dx + dy * dy)
        })
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .filter(|(_, distance)| *distance <= TEXT_HIT_TOLERANCE_PX * TEXT_HIT_TOLERANCE_PX)
        .map(|(index, _)| index)
}

impl DisplayPage {
    fn from_rendered(page: pdf_reader_core::RenderedPdfBgraPage) -> Result<Self, String> {
        let page = page.into_parts();
        let image = RgbaImage::from_raw(page.pixel_width, page.pixel_height, page.pixels).ok_or_else(|| "PDF renderer returned an invalid RGBA buffer".to_owned())?;
        Ok(Self { ruler_lines: ruler::text_lines(&page.text_layout), raster: PageImage::from_bgra(image), text_layout: page.text_layout, raster_crop: page.raster_crop, page_crop: page.page_crop })
    }

    fn map_rect(&self, rect: NormalizedRect) -> Option<NormalizedRect> {
        crop_rect(self.page_crop, rect)
    }
}

fn crop_rect(crop: NormalizedRect, rect: NormalizedRect) -> Option<NormalizedRect> {
    let left = rect.left().max(crop.left());
    let top = rect.top().max(crop.top());
    let right = rect.right().min(crop.right());
    let bottom = rect.bottom().min(crop.bottom());
    (left < right && top < bottom).then(|| NormalizedRect::clamped((left - crop.left()) / crop.width(), (top - crop.top()) / crop.height(), (right - left) / crop.width(), (bottom - top) / crop.height()))
}

fn uncrop_rect(crop: NormalizedRect, rect: NormalizedRect) -> NormalizedRect {
    NormalizedRect::clamped(crop.left() + rect.left() * crop.width(), crop.top() + rect.top() * crop.height(), rect.width() * crop.width(), rect.height() * crop.height())
}

fn pdf_fallback_pages(cache: &mut DisplayPageCache, key: PageRenderKey) -> Vec<Arc<DisplayPage>> {
    let matches = |candidate: &&PageRenderKey| {
        candidate.page_index() == key.page_index()
            && candidate.trim_margins() == key.trim_margins()
            && candidate.paper_color() == key.paper_color()
            && candidate.ink_color() == key.ink_color()
            && (candidate.target_width() != key.target_width() || candidate.tile().is_none())
    };
    let Some(width) = cache.keys().filter(matches).map(PageRenderKey::target_width).min_by_key(|width| width.abs_diff(key.target_width())) else { return Vec::new() };
    let mut keys = cache.keys().filter(matches).filter(|candidate| candidate.target_width() == width).copied().collect::<Vec<_>>();
    keys.sort_unstable_by_key(PageRenderKey::tile);
    keys.into_iter().filter_map(|key| cache.get(key)).collect()
}

impl IntoElement for PdfPageElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl PdfPageElement {
    fn raster_is_ready(&self) -> bool {
        let mut ranges = self
            .tiles
            .iter()
            .map(|tile| {
                let crop = tile.raster_crop;
                let top = (crop.top() as f32 / crop.full_height() as f32 - tile.page_crop.top()) / tile.page_crop.height();
                let bottom = ((crop.top() + crop.height()) as f32 / crop.full_height() as f32 - tile.page_crop.top()) / tile.page_crop.height();
                (top, bottom, 1.0 / crop.full_height() as f32 / tile.page_crop.height())
            })
            .collect::<Vec<_>>();
        ranges.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut covered = self.column.page_rect().top();
        for (top, bottom, tolerance) in ranges {
            if top > covered + tolerance {
                break;
            }
            covered = covered.max(bottom);
            if covered + tolerance >= self.column.page_rect().bottom() {
                return true;
            }
        }
        false
    }

    fn record_passage(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        // Continuation streams also paint clipped copies below earlier slots.
        // Use the effective mask to retain only visible, transformed geometry.
        let bounds = window.with_content_mask(Some(ContentMask { bounds }), |window| window.content_mask().bounds);
        if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
            return;
        }
        let union = match self.passage_bounds.get() {
            Some(existing) => existing.union(&bounds),
            None => bounds,
        };
        self.passage_bounds.set(Some(union));
    }
}

impl Element for PdfPageElement {
    type RequestLayoutState = ();
    type PrepaintState = PdfPagePrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(format!("gpui-pdf-column-{}-{}-{}", self.page_index, self.column.page_column_index(), self.instance_index).into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(self.column.display_width()).into();
        style.size.height = px(self.column.display_height()).into();
        style.flex_shrink = 0.0;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut Self::RequestLayoutState, _: &mut Window, _: &mut App) -> Self::PrepaintState {
        let page_height = self.column.display_height() / self.column.page_rect().height().max(f32::EPSILON);
        let image_bounds = self
            .tiles
            .iter()
            .map(|tile| {
                let crop = tile.raster_crop;
                let left = (crop.left() as f32 / crop.full_width() as f32 - tile.page_crop.left()) / tile.page_crop.width();
                let top = (crop.top() as f32 / crop.full_height() as f32 - tile.page_crop.top()) / tile.page_crop.height();
                Bounds {
                    origin: point(bounds.origin.x + bounds.size.width * left, bounds.origin.y + px((top - self.column.page_rect().top()) * page_height)),
                    size: size(bounds.size.width * (crop.width() as f32 / crop.full_width() as f32 / tile.page_crop.width()), px(page_height * crop.height() as f32 / crop.full_height() as f32 / tile.page_crop.height())),
                }
            })
            .collect();
        PdfPagePrepaint { column_bounds: bounds, image_bounds }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut Self::RequestLayoutState, prepaint: &mut Self::PrepaintState, window: &mut Window, cx: &mut App) {
        for tile in &self.tiles {
            track_image(&tile.raster.image, cx);
        }
        window.with_content_mask(Some(ContentMask { bounds: prepaint.column_bounds }), |window| {
            for (tile, bounds) in self.tiles.iter().zip(&prepaint.image_bounds) {
                let _ = window.paint_image(*bounds, *bounds, Corners::default(), tile.raster.image.clone(), 0, false);
            }
            for (index, hit) in self.search_hits.iter().flat_map(|page| page.hits.iter().enumerate().map(move |(index, hit)| (page.first_index + index, hit))) {
                let Some(rect) = self.page.map_rect(hit.bounds()).and_then(|rect| self.column.page_rect_to_column(rect)) else { continue };
                let color = if self.active_search_hit == Some(index) { self.interaction_style.active_search_match } else { self.interaction_style.search_match };
                window.paint_quad(fill(normalized_bounds(rect, prepaint.column_bounds), rgba(color.packed_rgba())));
            }
            for annotation in annotations_for_page(&self.annotations, self.page_index) {
                let active = self.active_annotation_id.as_deref() == Some(annotation.id.as_str());
                for source_rect in &annotation.rects {
                    let Some(rect) = self.page.map_rect(*source_rect).and_then(|rect| self.column.page_rect_to_column(rect)) else { continue };
                    if active {
                        self.record_passage(normalized_bounds(rect, prepaint.column_bounds), window);
                        window.paint_quad(gpui::outline(normalized_bounds(rect, prepaint.column_bounds), rgba(self.interaction_style.active_annotation.packed_rgba()), gpui::BorderStyle::Solid));
                    }
                    for rect in annotation_paint_rects(rect, annotation.style.clone()) {
                        window.paint_quad(fill(normalized_bounds(rect, prepaint.column_bounds), rgba(annotation.color)));
                    }
                }
            }
            if let Some(rects) = &self.reading_highlight {
                // Narration rectangles use full-page coordinates, just like
                // annotations. Apply the margin crop before the column slice.
                for rect in rects.iter().filter_map(|rect| self.page.map_rect(*rect).and_then(|rect| self.column.page_rect_to_column(rect))) {
                    window.paint_quad(fill(normalized_bounds(rect, prepaint.column_bounds), rgba(self.interaction_style.reading.packed_rgba())));
                }
            }
            if let Some(selection) = &self.selection {
                for rect in selection.rects().iter().filter_map(|rect| self.column.page_rect_to_column(*rect)) {
                    let bounds = normalized_bounds(rect, prepaint.column_bounds);
                    // Only when no annotation is active: a selection left over
                    // from marking the passage must not enlarge the box of the
                    // annotation that replaced it.
                    if self.active_annotation_id.is_none() {
                        self.record_passage(bounds, window);
                    }
                    window.paint_quad(fill(bounds, rgba(self.interaction_style.selection.packed_rgba())));
                }
            }
        });
    }
}

impl PdfView {
    fn flow_snapshot(&self, passive: bool) -> PdfFlowSnapshot {
        // Outgoing highlights must not overwrite the live annotation position.
        let passage_bounds = if passive { Rc::new(Cell::new(None)) } else { self.passage_bounds.clone() };
        let base_index = self.flow_base_index();
        let total = self.display_column_count().unwrap_or(0);
        let fit_height = self.zoom_mode == PdfZoomMode::FitHeight;
        let slots = self
            .screen_column_widths()
            .iter()
            .copied()
            .enumerate()
            .map(|(slot_index, width)| {
                let streams = screen_column_stream(base_index, slot_index, total)
                    .take(if fit_height { 1 } else { 2 })
                    .enumerate()
                    .map(|(stream_index, current_index)| {
                        columns_for_display(self.fit_width_plan.columns(), current_index)
                            .iter()
                            .copied()
                            .map(|column| {
                                let page_index = column.page_index();
                                let page = self.pages.iter().find(|(candidate, _)| *candidate == page_index).map(|(_, page)| PdfPageElement {
                                    page_index,
                                    column: self.painting_column(column),
                                    page: page.clone(),
                                    tiles: self.pages.iter().filter(|(candidate, _)| *candidate == page_index).map(|(_, page)| page.clone()).collect(),
                                    selection: self.selection_for_page(page_index).cloned(),
                                    annotations: self.annotation_paint.clone(),
                                    reading_highlight: self.reading_highlight.as_ref().filter(|(page, _)| *page == page_index).map(|(_, rects)| rects.clone()),
                                    active_annotation_id: self.active_annotation_id.clone(),
                                    search_hits: self.search_page_hits.get(&page_index).cloned(),
                                    active_search_hit: self.active_search_hit,
                                    interaction_style: self.interaction_style,
                                    instance_index: slot_index * 2 + stream_index,
                                    passage_bounds: passage_bounds.clone(),
                                });
                                PdfFlowFragment { column, page }
                            })
                            .collect()
                    })
                    .collect();
                PdfFlowSlot { width, streams }
            })
            .collect();
        PdfFlowSnapshot {
            ruler: self
                .prepare_reading_ruler()
                .into_iter()
                .map(|(mut bounds, color)| {
                    bounds.origin.x -= px(self.viewport.pan_x);
                    (bounds, color)
                })
                .collect(),
            page_gap: effective_page_gap(self.visible_columns_count(), self.viewport.width, self.page_gap),
            column_height: self.flow_column_height(),
            remainder: self.flow_remainder(),
            fit_height,
            right_to_left: self.right_to_left,
            slots,
            pan_x: self.viewport.pan_x,
        }
    }
}

fn pdf_document_colors(theme: components::BrowserTheme) -> ([u8; 3], [u8; 3]) {
    let rgb = |color: Hsla| {
        let color = color.to_rgb();
        [color.r, color.g, color.b].map(|channel| (channel * 255.0).round() as u8)
    };
    // Light themes retain the original dark ink; dark themes need light ink.
    let ink = if theme.page_bg.l < 0.5 { rgb(theme.text) } else { [0; 3] };
    (rgb(theme.page_bg), ink)
}

impl Render for PdfView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        // Resolve both dimensions before constructing the page columns. Updating
        // them in the surface's prepaint would paint the old layout for one frame.
        container_query(move |viewport, window, cx| {
            view.update(cx, |view, cx| {
                view.set_available_size(f32::from(viewport.width), f32::from(viewport.height), cx);
                view.render_surface(window, cx)
            })
        })
        .min_w_0()
        .min_h_0()
    }
}

impl PdfView {
    fn render_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let (paper_color, ink_color) = pdf_document_colors(theme);
        let device_pixel_ratio = window.scale_factor();
        if self.paper_color != paper_color || self.ink_color != ink_color || self.device_pixel_ratio != device_pixel_ratio {
            self.paper_color = paper_color;
            self.ink_color = ink_color;
            self.device_pixel_ratio = device_pixel_ratio;
            self.page_turn = None;
            self.scroll_animation = None;
            self.swipe_preview.clear();
            self.request_current_pages(cx);
        }
        // Cleared before the page elements are built, so what they record in
        // paint describes this frame and not the last one.
        self.passage_bounds.set(None);
        if self.error.is_some() {
            self.page_turn = None;
            self.scroll_animation = None;
        }
        if let Some(delta) = self.touch_momentum.advance_surface(self.touch_scroll_offset, window, cx) {
            self.scroll_touch_content(delta.y, cx);
            self.touch_momentum.constrain(self.touch_scroll_offset);
        }
        if self.touch_momentum.is_animating() {
            window.request_animation_frame();
        }
        if self.advance_scroll_animation(cx) {
            window.request_animation_frame();
        }
        self.advance_selection_scroll(window, cx);
        if self.pages.is_empty() && self.page_turn.is_none() {
            let message = match self.error.clone() {
                Some(message) => message,
                None => text!(reader::rendering_pdf_page).to_string(),
            };
            return components::reader_document_message(message, theme)
                .on_pinch(cx.listener(|view, event, _, cx| {
                    view.handle_pinch(event, cx);
                    cx.stop_propagation();
                }))
                .into_any_element();
        }
        let view = cx.entity();
        let column_height = self.flow_column_height();
        let incoming = self.flow_snapshot(false);
        let viewport = size(px(self.viewport.width), px(column_height));
        let turn_frame = self.page_turn.as_mut().and_then(|turn| turn.frame(viewport, incoming.is_ready(), window, cx));
        if turn_frame.is_none() {
            self.page_turn = None;
        }
        let offset = turn_frame.as_ref().map_or_else(|| self.swipe_preview.offset(window, cx), |frame| frame.incoming);
        let mut document = div().relative().w_full().h(px(column_height)).flex_shrink_0();
        if let Some(frame) = &turn_frame
            && let Some(turn) = &self.page_turn
        {
            document = document.child(div().id("pdf-turn-outgoing").absolute().inset_0().child(turn.outgoing.element(frame.outgoing, theme.page_bg).bg(theme.page_bg)));
        }
        document = document.child(div().id("pdf-flow").size_full().when(turn_frame.as_ref().is_some_and(|frame| !frame.ready), |page| page.invisible()).child(incoming.element(offset, theme.page_bg).bg(theme.page_bg)));
        let passage_bounds = self.passage_bounds.clone();
        let passage_target = cx.entity().downgrade();
        // Page elements accumulate window-space bounds during paint. Publish
        // the completed union of visible passage fragments afterward.
        document = document.child(
            canvas(
                |_, _, _| (),
                move |_, _, _, cx| {
                    let bounds = passage_bounds.get();
                    cx.defer(move |cx| {
                        let _ = passage_target.update(cx, |view, cx| {
                            if view.published_passage_bounds != bounds {
                                view.published_passage_bounds = bounds;
                                cx.emit(PageEvent::PassageBoundsChanged { bounds });
                            }
                        });
                    });
                },
            )
            .absolute()
            .inset_0(),
        );
        if self.touch_selection_handles_visible && components::uses_mobile_reader_controls(window) {
            for (index, endpoint) in self.selection_endpoints().into_iter().enumerate() {
                if let Some(endpoint) = endpoint {
                    document = document.child(components::reader_selection_handle(format!("pdf-selection-{index}-handle"), endpoint, window, theme));
                }
            }
        }
        let surface_bounds = Rc::new(Cell::new(Bounds::default()));
        let measured_bounds = surface_bounds.clone();
        let measure_target = view.clone();
        let mouse_down_bounds = surface_bounds.clone();
        let mouse_down_target = view.clone();
        let right_click_bounds = surface_bounds.clone();
        let right_click_target = view.clone();
        let mouse_up_bounds = surface_bounds.clone();
        let mouse_up_target = view.clone();
        let mouse_up_out_bounds = surface_bounds.clone();
        let mouse_up_out_target = view.clone();
        let key_target = view.clone();
        let pinch_target = view.clone();
        let wheel_target = view;
        components::reader_pdf_scroll_surface(&self.scroll_handle, theme)
            .debug_selector(|| "pdf-reader-document".into())
            .track_focus(&self.focus)
            .key_context("PdfReaderDocument")
            .cursor_text()
            .on_prepaint(move |bounds, window, cx| {
                let press_target = measure_target.downgrade();
                // Movement outside the surface still cancels a click, even
                // if the pointer later returns before its release.
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = press_target.update(cx, |view, cx| {
                            if view.tap_start.is_some_and(|(start, _)| f32::from(event.position.x - start.x).abs() > 8.0 || f32::from(event.position.y - start.y).abs() > 8.0) {
                                view.tap_start = None;
                            }
                            if event.dragging() && !components::uses_mobile_reader_controls(window) && view.drag_selection_to(event.position, cx) {
                                cx.stop_propagation();
                            }
                        });
                    }
                });
                measured_bounds.set(bounds);
                measure_target.update(cx, |view, _| view.viewport.bounds = bounds);
            })
            // Resolve direct lookup before the enclosing context-menu wrapper
            // handles the press during bubbling. A click within the selection keeps it.
            .capture_any_mouse_down(move |event, window, cx| {
                if event.button != MouseButton::Right {
                    return;
                }
                right_click_target.update(cx, |view, cx| {
                    let Some(target) = view.interaction_target(event.position, right_click_bounds.get()) else { return };
                    let had_selection = !view.selection.is_empty();
                    if view.selection_for_page(target.page_index).is_some_and(|selection| selection.rects().iter().any(|rect| normalized_rect_contains(*rect, target.page_point))) {
                        return;
                    }
                    let Some(source_index) = view.selection_anchor_source_index(target) else { return };
                    view.begin_selection(target.page_index, target.page_point, source_index, SelectionGranularity::Word, cx);
                    view.selection_drag = None;
                    view.tap_start = None;
                    window.prevent_default();
                    // Retarget an existing selection before the menu is built.
                    if had_selection {
                        return;
                    }
                    if !view.has_text_selection() {
                        return;
                    }
                    cx.emit(PageEvent::WordSelected);
                    cx.stop_propagation();
                });
            })
            .on_long_press(cx.listener(|view, event: &LongPressEvent, window, cx| {
                if !components::uses_mobile_reader_controls(window) {
                    return;
                }
                let Some(target) = view.interaction_target(event.position, view.viewport.bounds) else { return };
                let Some(source_index) = view.selection_anchor_source_index(target) else { return };
                view.begin_selection(target.page_index, target.page_point, source_index, SelectionGranularity::Word, cx);
                view.tap_start = None;
                view.selection_drag.as_mut().unwrap().touch = Some((event.id, Point::default()));
                view.touch_momentum.cancel();
                window.prevent_default();
                cx.stop_propagation();
            }))
            .capture_any_touch(cx.listener(|view, event: &TouchEvent, window, cx| {
                if view.touch_selection_handles_visible && event.phase == TouchPhase::Started && components::uses_mobile_reader_controls(window) {
                    view.begin_selection_handle(event, window, cx);
                }
                let Some((id, offset)) = view.selection_drag.as_ref().and_then(|drag| drag.touch) else { return };
                if id != event.id {
                    return;
                }
                let target = view.interaction_target(event.position - offset, view.viewport.bounds);
                match event.phase {
                    TouchPhase::Moved => {
                        view.drag_selection_to(event.position - offset, cx);
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        view.finish_selection_at(target, cx);
                        if event.phase == TouchPhase::Ended && view.has_text_selection() {
                            cx.emit(PageEvent::WordSelected);
                        }
                    }
                    TouchPhase::Started => {}
                }
                window.prevent_default();
                cx.stop_propagation();
            }))
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                mouse_down_target.update(cx, |view, cx| {
                    view.scroll_animation = None;
                    view.clear_text_selection(cx);
                    view.tap_start = None;
                    if components::uses_mobile_reader_controls(window) {
                        view.tap_start = Some((event.position, Instant::now()));
                        cx.stop_propagation();
                        return;
                    }
                    let Some(target) = view.interaction_target(event.position, mouse_down_bounds.get()) else { return };
                    view.focus.focus(window, cx);
                    window.prevent_default();
                    if let Some(id) = view.annotation_at(target) {
                        cx.emit(PageEvent::AnnotationActivated { id });
                        cx.stop_propagation();
                        return;
                    }
                    let granularity = match event.click_count {
                        1 | 2 => SelectionGranularity::Word,
                        _ => SelectionGranularity::Paragraph,
                    };
                    let Some(anchor_source_index) = view.selection_anchor_source_index(target) else { return };
                    view.begin_selection(target.page_index, target.page_point, anchor_source_index, granularity, cx);
                    // A single press starts a drag; double-clicking selects a word.
                    if event.click_count == 1 {
                        view.selection.clear();
                    }
                    view.tap_start = Some((event.position, Instant::now()));
                    cx.stop_propagation();
                });
            })
            .on_mouse_up(MouseButton::Left, move |event, window, cx| {
                mouse_up_target.update(cx, |view, cx| {
                    if components::uses_mobile_reader_controls(window) {
                        if let Some((_, started_at)) = view.tap_start.take()
                            && started_at.elapsed() < Duration::from_millis(600)
                        {
                            cx.emit(PageEvent::PageTapped { position: event.position });
                        }
                        cx.stop_propagation();
                        return;
                    }
                    let target = view.interaction_target(event.position, mouse_up_bounds.get());
                    if view.finish_selection_at(target, cx) {
                        if let Some((start, started_at)) = view.tap_start.take() {
                            let moved = f32::from(event.position.x - start.x).abs() > 8.0 || f32::from(event.position.y - start.y).abs() > 8.0;
                            if !moved && event.click_count == 1 {
                                view.clear_text_selection(cx);
                                if started_at.elapsed() < Duration::from_millis(600) {
                                    cx.emit(PageEvent::PageTapped { position: event.position });
                                }
                            }
                        }
                        if view.has_text_selection() {
                            cx.emit(PdfViewEvent::SelectionFinished);
                        }
                        cx.stop_propagation();
                    }
                });
            })
            .on_mouse_up_out(MouseButton::Left, move |event, _, cx| {
                mouse_up_out_target.update(cx, |view, cx| {
                    let target = view.interaction_target(event.position, mouse_up_out_bounds.get());
                    if view.finish_selection_at(target, cx) && view.has_text_selection() {
                        cx.emit(PdfViewEvent::SelectionFinished);
                    }
                    view.tap_start = None;
                });
            })
            .on_key_down(move |event, _, cx| {
                let modifiers = event.keystroke.modifiers;
                if (modifiers.control || modifiers.platform) && event.keystroke.key.as_str() == "c" {
                    key_target.update(cx, |view, cx| {
                        if view.copy_selection(cx) {
                            cx.stop_propagation();
                        }
                    });
                }
            })
            .on_scroll_wheel(move |event, window, cx| {
                wheel_target.update(cx, |view, cx| {
                    let input = view.viewport.gestures.scroll(event, window, view.right_to_left);
                    match input {
                        PageScroll::Touch(delta) => {
                            let from_edge = components::in_bottom_gesture_edge(event.position, window);
                            view.handle_touch_scroll(delta, event.touch_phase, from_edge, window, cx);
                        }
                        PageScroll::Turn(forward) => {
                            view.viewport.gestures.cancel_gesture();
                            if let Some((forward, _)) = forward {
                                view.turn_page(forward, cx);
                            } else {
                                view.swipe_preview.settle();
                                cx.notify();
                            }
                        }
                        PageScroll::Trackpad(delta) | PageScroll::Wheel(delta) if matches!(view.zoom_mode, PdfZoomMode::Fixed { .. }) => {
                            view.pan_document(delta, event.touch_phase, cx);
                        }
                        PageScroll::Trackpad(_) if view.zoom_mode == PdfZoomMode::FitHeight => view.handle_touchpad_scroll(event, cx),
                        PageScroll::Wheel(delta) if view.zoom_mode == PdfZoomMode::FitHeight => view.handle_wheel_scroll(delta, cx),
                        PageScroll::Trackpad(delta) | PageScroll::Wheel(delta) => {
                            let delta = flow_scroll_delta(delta, view.right_to_left);
                            if delta != 0.0 {
                                view.navigation_revision = view.navigation_revision.wrapping_add(1);
                                view.animate_flow_scroll(delta, cx);
                            }
                        }
                    }
                });
                cx.stop_propagation();
            })
            .on_pinch(move |event, _, cx| {
                pinch_target.update(cx, |view, cx| view.handle_pinch(event, cx));
                cx.stop_propagation();
            })
            .child(document)
            .into_any_element()
    }
}

fn normalized_bounds(rect: NormalizedRect, page: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds { origin: point(page.origin.x + page.size.width * rect.left(), page.origin.y + page.size.height * rect.top()), size: size(page.size.width * rect.width(), page.size.height * rect.height()) }
}

fn annotation_paint_rects(rect: NormalizedRect, style: AnnotationStyle) -> SmallVec<[NormalizedRect; 16]> {
    let mut painted = SmallVec::new();
    match style {
        AnnotationStyle::Highlight => painted.push(rect),
        AnnotationStyle::Underline => {
            let height = (rect.height() * 0.12).max(0.0025).min(rect.height());
            painted.push(NormalizedRect::clamped(rect.left(), rect.bottom() - height, rect.width(), height));
        }
        AnnotationStyle::Squiggly => {
            let height = (rect.height() * 0.12).max(0.0025).min(rect.height());
            let segment_count = ((rect.width() / (rect.height() * 0.35).max(0.008)).round() as usize).clamp(4, 24);
            let segment_width = rect.width() / segment_count as f32;
            for index in 0..segment_count {
                let offset = if index % 2 == 0 { height } else { 0.0 };
                painted.push(NormalizedRect::clamped(rect.left() + segment_width * index as f32, rect.bottom() - height - offset, segment_width, height));
            }
        }
        AnnotationStyle::Strikethrough => {
            let height = (rect.height() * 0.1).max(0.0025).min(rect.height());
            painted.push(NormalizedRect::clamped(rect.left(), rect.top() + (rect.height() - height) * 0.52, rect.width(), height));
        }
    }
    painted
}

fn normalized_point(position: Point<Pixels>, page: Bounds<Pixels>) -> (f32, f32) {
    ((f32::from(position.x - page.origin.x) / f32::from(page.size.width).max(1.0)).clamp(0.0, 1.0), (f32::from(position.y - page.origin.y) / f32::from(page.size.height).max(1.0)).clamp(0.0, 1.0))
}

fn normalized_rect_contains(rect: NormalizedRect, point: (f32, f32)) -> bool {
    rect.left() <= point.0 && point.0 <= rect.right() && rect.top() <= point.1 && point.1 <= rect.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Entity, MouseDownEvent, MouseMoveEvent, MouseUpEvent, TestAppContext, VisualTestContext};
    use pdf_reader_core::PdfDocumentSession;
    use std::io::Cursor;

    pub(super) fn setup(cx: &mut TestAppContext) -> (Entity<PdfView>, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        cx.add_window_view(|window, cx| {
            let mut view = PdfView::empty(0, window, cx);
            view.zoom_mode = PdfZoomMode::FitHeight;
            view.viewport.width = 1500.0;
            view.viewport.height = 800.0;
            let viewport = FitWidthViewport::new(view.page_display_width(), view.flow_column_height()).unwrap();
            view.fit_width_plan = FitWidthPlan::fit_page((0..5).map(|index| FitWidthPage::new(index, 600.0, if index == 1 { 1600.0 } else { 400.0 }).unwrap()), viewport);
            view
        })
    }

    #[test]
    fn page_spacing_participates_in_all_zoom_modes_and_fits_small_viewports() {
        let fit = resolve_layout(PdfZoomMode::FitWidth { columns: 2 }, 1200.0, 800.0, (600.0, 800.0), 32.0);
        assert_eq!(fit.columns, 2);
        assert!((fit.column_width * 2.0 + 32.0 - 1200.0).abs() < 0.001);
        for mode in [PdfZoomMode::Fixed { zoom: 1.0 }, PdfZoomMode::FitHeight] {
            assert_eq!(resolve_layout(mode, 1200.0, 800.0, (600.0, 800.0), 0.0).columns, 2);
            assert_eq!(resolve_layout(mode, 1200.0, 800.0, (600.0, 800.0), 32.0).columns, 1);
        }
        let small = resolve_layout(PdfZoomMode::FitWidth { columns: 6 }, 120.0, 200.0, (600.0, 800.0), 200.0);
        let gap = effective_page_gap(6, 120.0, 200.0);
        assert!(small.column_width >= 1.0);
        assert!((small.column_width * 6.0 + gap * 5.0 - 120.0).abs() < 0.001);
        assert_eq!(effective_page_gap(1, 120.0, 200.0), 0.0);
    }

    #[test]
    fn document_colors_follow_light_and_dark_themes() {
        let mut theme = components::BrowserTheme::default();
        theme.page_bg = rgba(0xf0e6d2ff).into();
        assert_eq!(pdf_document_colors(theme), ([240, 230, 210], [0; 3]));
        theme.page_bg = rgba(0x202020ff).into();
        theme.text = rgba(0xe6ebf0ff).into();
        assert_eq!(pdf_document_colors(theme), ([32; 3], [230, 235, 240]));
    }

    #[gpui::test]
    fn cached_resolution_fallback_never_uses_another_paper_color(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, _| {
            install_test_pages(view);
            let white = PageRenderKey::new(0, 640);
            view.display_cache.insert(white, view.pages[0].1.clone(), view.pages[0].1.raster.byte_len);
            assert!(!pdf_fallback_pages(&mut view.display_cache, PageRenderKey::new(0, 800)).is_empty());
            assert!(pdf_fallback_pages(&mut view.display_cache, white.with_paper_color([240, 230, 210])).is_empty());
            let dark = white.with_paper_color([32; 3]).with_ink_color([230, 235, 240]);
            view.display_cache.insert(dark, view.pages[0].1.clone(), view.pages[0].1.raster.byte_len);
            assert!(!pdf_fallback_pages(&mut view.display_cache, dark).is_empty());
            assert!(pdf_fallback_pages(&mut view.display_cache, dark.with_ink_color([255; 3])).is_empty());
            let tile = PageRenderKey::new(1, 640).with_tile(0);
            view.display_cache.insert(tile, view.pages[0].1.clone(), view.pages[0].1.raster.byte_len);
            view.display_cache.insert(tile.with_tile(1), view.pages[0].1.clone(), view.pages[0].1.raster.byte_len);
            assert_eq!(pdf_fallback_pages(&mut view.display_cache, PageRenderKey::new(1, 800).with_tile(0)).len(), 2, "a new tile index cannot stand in for its old-resolution counterpart");
            assert!(pdf_fallback_pages(&mut view.display_cache, PageRenderKey::new(1, 800).with_tile(0).with_paper_color([240, 230, 210])).is_empty());
        });
    }

    pub(super) fn install_test_pages(view: &mut PdfView) {
        let page = Arc::new(DisplayPage {
            raster: PageImage::from_bgra(RgbaImage::new(1, 1)),
            text_layout: Arc::new(PageTextGeometry::default()),
            ruler_lines: Arc::from([]),
            raster_crop: PixelCrop::full(1, 1),
            page_crop: NormalizedRect::clamped(0.0, 0.0, 1.0, 1.0),
        });
        view.pages = (0..5).map(|index| (index, page.clone())).collect();
    }

    fn setup_recurring(cx: &mut TestAppContext) -> (Entity<PdfView>, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut view = PdfView::empty(0, window, cx);
                view.zoom_mode = PdfZoomMode::FitWidth { columns: 2 };
                view.viewport.width = 1200.0;
                view.viewport.height = 800.0;
                let viewport = FitWidthViewport::new(view.page_display_width(), view.flow_column_height()).unwrap();
                let page = FitWidthPage::new(0, 600.0, 2400.0).unwrap();
                let pager = FitWidthAnchorPager::new([(page, vec![])], viewport, 2, FitWidthAnchor::new(0, 0.0)).unwrap();
                view.fit_width_plan = pager.window().plan().clone();
                view.viewport_pager = Some(pager);
                view
            })
        });
        (view, cx)
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn selection_release_uses_its_final_point_without_a_mouse_move(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let session = PdfDocumentSession::from_bytes("selection-release", include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/rtl-viewer-preferences.pdf").to_vec()).unwrap();
        let page = Arc::new(DisplayPage::from_rendered(session.render_for_display(PageRenderKey::with_margin_trim(0, 640, false)).await.unwrap()).unwrap());
        let characters = page.text_layout.characters();
        let first = characters.iter().find(|character| character.character().is_alphanumeric()).unwrap();
        let last = characters.iter().rev().find(|character| character.character().is_alphanumeric()).unwrap();
        let center = |bounds: NormalizedRect| (bounds.left() + bounds.width() / 2.0, bounds.top() + bounds.height() / 2.0);
        let start = center(first.bounds());
        let end = center(last.bounds());
        let source_index = first.source_index();
        let expected = page.text_layout.select_from_source_index_with_options(source_index, end, SelectionOptions::default()).unwrap();
        let (view, cx) = setup_recurring(cx);
        view.update(cx, |view, cx| {
            view.pages = vec![(0, page)];
            view.begin_selection(0, start, source_index, SelectionGranularity::Word, cx);
            assert!(view.selection.first().unwrap().selection.last_source_index() < expected.last_source_index());
            let target = PdfInteractionTarget { page_index: 0, page_point: end, page_display_size: (600.0, 2400.0) };
            assert!(view.finish_selection_at(Some(target), cx));
            assert_eq!(view.selection.first().map(|page| page.selection.as_ref()), Some(&expected));
            assert!(view.selection_drag.is_none());
            assert!(!view.finish_selection_at(Some(target), cx));
        });
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn recurring_text_layers_exclude_offscreen_characters_and_duplicate_tiles(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let session = PdfDocumentSession::from_bytes("recurring-visible", include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/rtl-viewer-preferences.pdf").to_vec()).unwrap();
        let page = Arc::new(DisplayPage::from_rendered(session.render_for_display(PageRenderKey::new(0, 640)).await.unwrap()).unwrap());
        let characters = page.text_layout.characters();
        let count = characters.len();
        let region = characters.iter().find(|character| !character.character().is_whitespace()).unwrap().bounds();
        let (view, cx) = setup_recurring(cx);
        view.update(cx, |view, _| {
            view.pages = vec![(0, page.clone()), (0, page.clone()), (1, page)];
            view.annotation_regions = vec![(0, region)];
            let mut layers = view.annotation_text_layers();
            let (index, text) = layers.next().unwrap();
            assert_eq!(index, 0);
            let visible = text.filter(|(_, bounds)| bounds.is_some()).count();
            assert!(visible > 0 && visible < count, "only the visible region is searchable");
            assert!(layers.next().is_none(), "other pages and duplicate tiles are excluded");
        });
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn selection_expansion_updates_bounds_and_lookup_ignores_drags(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let session = PdfDocumentSession::from_bytes("selection-bounds", include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/rtl-viewer-preferences.pdf").to_vec()).unwrap();
        let key = PageRenderKey::with_margin_trim(0, 640, false);
        let page = Arc::new(DisplayPage::from_rendered(session.render_for_display(key).await.unwrap()).unwrap());
        let (source_index, position) = page
            .text_layout
            .characters()
            .iter()
            .find_map(|character| {
                if character.character().is_whitespace() {
                    return None;
                }
                let bounds = character.bounds();
                let position = (bounds.left() + bounds.width() / 2.0, bounds.top() + bounds.height() / 2.0);
                let word = page.text_layout.select_from_source_index_with_options(character.source_index(), position, SelectionOptions::default().with_granularity(SelectionGranularity::Word))?;
                let paragraph = page.text_layout.select_from_source_index_with_options(character.source_index(), position, SelectionOptions::default().with_granularity(SelectionGranularity::Paragraph))?;
                (paragraph.text().len() > word.text().len()).then_some((character.source_index(), position))
            })
            .expect("the fixture must contain a paragraph longer than one word");
        let session = Arc::new(session);
        let (view, cx) = setup(cx);
        cx.run_until_parked();
        let events = cx.new(|cx| {
            cx.subscribe(&view, |events: &mut Vec<Option<Bounds<Pixels>>>, _, event, _| {
                if let PageEvent::PassageBoundsChanged { bounds } = event {
                    events.push(*bounds);
                }
            })
            .detach();
            Vec::new()
        });
        view.update(cx, |view, cx| {
            view.session = Some(session);
            view.trim_margins = false;
            view.pages = vec![(0, page.clone())];
            let key = key.with_paper_color(view.paper_color).with_ink_color(view.ink_color);
            view.display_cache.insert(key, page.clone(), page.raster.byte_len);
            view.rebuild_fit_width_plan();
            view.begin_selection(0, position, source_index, SelectionGranularity::Word, cx);
        });
        cx.run_until_parked();
        // Prepaint measures the actual test window; paint once more with the
        // resulting layout before deriving pointer coordinates from its ink.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let word_bounds = view.read_with(cx, |view, _| view.passage_bounds().expect("word is painted"));
        events.read_with(cx, |events, _| assert_eq!(events.last(), Some(&Some(word_bounds))));
        view.update(cx, |view, cx| {
            assert!(
                view.select_containing_paragraph(cx),
                "selection page {:?}, source {:?}, loaded {:?}",
                view.selection.first().map(|page| page.page_index),
                view.selection.first().map(|page| page.selection.first_source_index()),
                view.pages.iter().map(|(page, display)| (*page, display.text_layout.characters().len())).collect::<Vec<_>>()
            );
            assert_eq!(view.passage_bounds(), Some(word_bounds), "geometry is stale until the next paint");
        });
        cx.run_until_parked();
        let paragraph_bounds = view.read_with(cx, |view, _| view.passage_bounds().unwrap());
        assert_ne!(paragraph_bounds, word_bounds);
        events.read_with(cx, |events, _| assert_eq!(events.last(), Some(&Some(paragraph_bounds))));
        let count = events.read_with(cx, |events, _| events.len());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        events.read_with(cx, |events, _| assert_eq!(events.len(), count, "unchanged paints must not publish or trigger redraw loops"));
        view.update(cx, |view, cx| view.clear_text_selection(cx));
        cx.run_until_parked();
        events.read_with(cx, |events, _| assert_eq!(events.last(), Some(&None)));
        let clicks = cx.new(|cx| {
            cx.subscribe(&view, |clicks: &mut Vec<bool>, _, event, _| match event {
                PageEvent::WordSelected => clicks.push(true),
                PageEvent::PageTapped { .. } => clicks.push(false),
                _ => {}
            })
            .detach();
            Vec::new()
        });
        for (count, excursion) in [(1, point(px(100.0), px(0.0))), (2, point(px(100.0), px(0.0))), (1, point(px(-2000.0), px(0.0))), (2, point(px(-2000.0), px(0.0)))] {
            let position = word_bounds.center();
            let surface = cx.debug_bounds("pdf-reader-document").unwrap();
            view.read_with(cx, |view, _| {
                let target = view.interaction_target(position, surface).expect("word belongs to a displayed column");
                assert!(view.selection_anchor_source_index(target).is_some(), "a point derived from painted text must hit a character");
            });
            cx.simulate_event(MouseMoveEvent { position, ..Default::default() });
            cx.simulate_event(MouseDownEvent { position, button: MouseButton::Left, click_count: count, ..Default::default() });
            view.read_with(cx, |view, _| assert!(view.selection_drag.is_some(), "the press must start a selection at {position:?}, pages {}", view.pages.len()));
            for position in [position + excursion, position] {
                cx.simulate_event(MouseMoveEvent { position, pressed_button: Some(MouseButton::Left), ..Default::default() });
            }
            cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count: count, ..Default::default() });
            clicks.read_with(cx, |clicks, _| assert!(clicks.is_empty(), "a drag returning to its start must neither toggle controls nor open lookup"));
            view.read_with(cx, |view, _| assert!(view.has_text_selection(), "dragging must retain normal text selection"));
        }
        let position = word_bounds.center();
        cx.simulate_event(MouseDownEvent { position, button: MouseButton::Left, click_count: 2, ..Default::default() });
        cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count: 2, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert!(clicks.is_empty(), "double-click must select text without opening lookup"));
        view.read_with(cx, |view, _| assert!(view.has_text_selection(), "double-click still selects the word"));
        cx.simulate_event(MouseDownEvent { position, button: MouseButton::Right, click_count: 1, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert!(clicks.is_empty(), "right-click after double-click must keep the selection menu available"));
        let selected_word = view.read_with(cx, |view, _| view.selection_text());
        cx.simulate_event(MouseDownEvent { position, button: MouseButton::Left, click_count: 4, ..Default::default() });
        cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count: 4, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert!(clicks.is_empty(), "fourth click expands selection without opening lookup"));
        view.read_with(cx, |view, _| assert!(view.selection_text().len() > selected_word.len()));
        view.update(cx, |view, cx| view.clear_text_selection(cx));
        cx.simulate_event(MouseDownEvent { position, button: MouseButton::Right, click_count: 1, ..Default::default() });
        cx.simulate_event(MouseUpEvent { position, button: MouseButton::Right, click_count: 1, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert_eq!(clicks, &[true], "right-clicking unselected text must open lookup directly"));
        let word = view.read_with(cx, |view, _| {
            assert!(view.selection_drag.is_none(), "right-click lookup must not start a selection drag");
            view.selection_text()
        });
        let paragraph = view.update(cx, |view, cx| {
            assert!(view.select_containing_paragraph(cx));
            view.selection_text()
        });
        assert!(paragraph.len() > word.len());
        cx.simulate_event(MouseDownEvent { position, button: MouseButton::Right, click_count: 1, ..Default::default() });
        cx.simulate_event(MouseUpEvent { position, button: MouseButton::Right, click_count: 1, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert_eq!(clicks, &[true], "right-clicking selected text must leave the selection menu available"));
        view.read_with(cx, |view, _| assert_eq!(view.selection_text(), paragraph, "right-clicking must retain an existing selection"));
        cx.simulate_event(MouseDownEvent { position: point(px(-10.0), px(-10.0)), button: MouseButton::Right, click_count: 1, ..Default::default() });
        clicks.read_with(cx, |clicks, _| assert_eq!(clicks.len(), 1, "right-clicking outside text must not look up an old selection"));
    }

    #[gpui::test]
    fn pinch_zooms_from_fit_height_and_rejects_invalid_deltas(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, cx| {
            let initial = view.zoom();
            let source = view.source_position;
            let pinch = |delta, phase| PinchEvent { delta, phase, ..Default::default() };
            view.handle_pinch(&pinch(0.0, TouchPhase::Started), cx);
            assert_eq!(view.zoom_mode, PdfZoomMode::FitHeight, "finger down alone must not change the fit mode");
            view.handle_pinch(&pinch(-0.25, TouchPhase::Moved), cx);
            assert!((view.zoom() - initial * 0.75).abs() < 0.001);
            assert!(matches!(view.zoom_mode, PdfZoomMode::Fixed { .. }));
            let zoom = view.zoom();
            for (delta, phase) in [(f32::NAN, TouchPhase::Moved), (f32::INFINITY, TouchPhase::Moved), (-1.0, TouchPhase::Moved), (0.5, TouchPhase::Cancelled)] {
                view.handle_pinch(&pinch(delta, phase), cx);
                assert_eq!(view.zoom(), zoom);
            }
            view.handle_pinch(&pinch(0.25, TouchPhase::Moved), cx);
            assert!((view.zoom() - zoom * 1.25).abs() < 0.001);
            view.handle_pinch(&pinch(1000.0, TouchPhase::Moved), cx);
            assert_eq!(view.zoom(), MAX_ZOOM);
            view.handle_pinch(&pinch(-0.9999, TouchPhase::Moved), cx);
            assert_eq!(view.zoom(), MIN_ZOOM);
            assert_eq!(view.source_position, source, "zoom preserves the document position");
        });
    }

    #[gpui::test]
    fn touchpad_turns_once_per_burst_and_respects_reading_direction(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, cx| {
            let scroll = |x, y, touch_phase| ScrollWheelEvent { delta: gpui::ScrollDelta::Pixels(point(px(x), px(y))), touch_phase, ..Default::default() };
            install_test_pages(view);
            view.handle_touchpad_scroll(&scroll(20.0, 0.0, TouchPhase::Started), cx);
            assert_eq!(view.flow_offset, 0.0);
            view.handle_touchpad_scroll(&scroll(60.0, 0.0, TouchPhase::Moved), cx);
            assert_eq!(view.flow_offset, 0.0, "phased gestures wait for release");
            view.handle_touchpad_scroll(&scroll(0.0, 0.0, TouchPhase::Ended), cx);
            assert_eq!(view.flow_offset, 800.0);
            view.handle_touchpad_scroll(&scroll(160.0, 0.0, TouchPhase::Moved), cx);
            assert_eq!(view.flow_offset, 800.0, "momentum cannot skip another page");
            install_test_pages(view);
            view.handle_touchpad_scroll(&scroll(-60.0, 0.0, TouchPhase::Started), cx);
            view.handle_touchpad_scroll(&scroll(0.0, 0.0, TouchPhase::Ended), cx);
            assert_eq!(view.flow_offset, 0.0);
            view.right_to_left = true;
            assert_eq!(flow_scroll_delta(point(60.0, -2.0), view.right_to_left), -60.0, "minor vertical drift must not reverse a horizontal RTL gesture");
            install_test_pages(view);
            view.handle_touchpad_scroll(&scroll(-60.0, 0.0, TouchPhase::Started), cx);
            view.handle_touchpad_scroll(&scroll(0.0, 0.0, TouchPhase::Ended), cx);
            assert_eq!(view.flow_offset, 800.0, "horizontal navigation follows RTL");
            install_test_pages(view);
            view.handle_touchpad_scroll(&scroll(0.0, -60.0, TouchPhase::Started), cx);
            view.handle_touchpad_scroll(&scroll(0.0, 0.0, TouchPhase::Ended), cx);
            assert_eq!(view.flow_offset, 1600.0, "vertical navigation keeps document order");
            view.handle_touchpad_scroll(&scroll(10.0, 0.0, TouchPhase::Started), cx);
            view.handle_touchpad_scroll(&scroll(60.0, 0.0, TouchPhase::Cancelled), cx);
            view.handle_touchpad_scroll(&scroll(60.0, 0.0, TouchPhase::Ended), cx);
            assert_eq!(view.flow_offset, 1600.0);
        });
    }

    #[gpui::test]
    fn swipes_turn_once_and_leave_system_edge_gestures_and_cancellation_alone(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                install_test_pages(view);
                view.viewport.gestures.swipe.begin(false);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Started, false, cx);
                view.handle_page_swipe(point(0.0, -160.0), TouchPhase::Moved, false, cx);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Ended, false, cx);
                assert_eq!(view.flow_offset, 800.0);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Ended, false, cx);
                assert_eq!(view.flow_offset, 800.0, "release cannot turn twice");

                view.viewport.gestures.swipe.begin(false);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Started, true, cx);
                view.handle_page_swipe(point(0.0, -160.0), TouchPhase::Moved, false, cx);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Ended, false, cx);
                assert_eq!(view.flow_offset, 800.0);

                view.viewport.gestures.swipe.begin(false);
                view.handle_page_swipe(point(0.0, -160.0), TouchPhase::Started, false, cx);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Cancelled, false, cx);
                view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Ended, false, cx);
                assert_eq!(view.flow_offset, 800.0);
            });
        });
    }

    #[gpui::test]
    fn page_turn_retains_images_and_waits_for_the_destination(cx: &mut TestAppContext) {
        let (view, visual) = setup(cx);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                install_test_pages(view);
                let image = view.pages[0].1.raster.image.clone();
                view.swipe_preview.drag(point(0.0, -120.0), window);
                view.turn_page(true, cx);
                assert_eq!(view.flow_offset, 800.0);
                if !PageTurn::<PdfFlowSnapshot>::enabled(cx) {
                    assert!(view.page_turn.is_none());
                    return;
                }
                let incoming = view.flow_snapshot(false);
                assert!(!incoming.is_ready());
                let turn = view.page_turn.as_mut().expect("keyboard, tap and swipe navigation share a transition");
                let outgoing = turn.outgoing.slots[0].streams[0][0].page.as_ref().unwrap();
                assert!(Arc::ptr_eq(&outgoing.page.raster.image, &image), "keep the existing raster rather than copying it");
                assert!(!Rc::ptr_eq(&outgoing.passage_bounds, &view.passage_bounds), "outgoing paint is passive");
                let viewport = size(px(view.viewport.width), px(800.0));
                let frame = turn.frame(viewport, false, window, cx).unwrap();
                assert!(!frame.ready);
                assert_eq!(frame.outgoing, point(px(0.0), px(-120.0)));
                install_test_pages(view);
                assert!(view.flow_snapshot(false).is_ready());
            });
        });
    }

    #[gpui::test]
    fn boundary_turns_do_not_animate_and_repeated_turns_keep_navigation_order(cx: &mut TestAppContext) {
        let (view, visual) = setup(cx);
        view.update(visual, |view, cx| {
            install_test_pages(view);
            view.turn_page(false, cx);
            assert!(view.page_turn.is_none());
            assert_eq!(view.flow_offset, 0.0);
            for expected in [800.0, 1600.0, 2400.0] {
                install_test_pages(view);
                view.turn_page(true, cx);
                assert_eq!(view.flow_offset, expected);
            }
            install_test_pages(view);
            view.turn_page(false, cx);
            assert_eq!(view.flow_offset, 1600.0);
        });
    }

    #[gpui::test]
    fn fit_height_navigation_keeps_whole_pages_even_when_pages_are_short(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, cx| {
            assert_eq!(view.flow_column_height(), 800.0);
            let column = view.fit_width_plan.columns()[0];
            assert_eq!(view.flow_offset_for_column(column, 0.7), 0.0);
            view.step_item(true, cx);
            assert_eq!(view.flow_offset, 800.0);
            assert_eq!(view.flow_remainder(), 0.0);
            assert_eq!(view.visible_page_range(), Some((1, 2)));
            view.step_item(false, cx);
            assert_eq!(view.flow_offset, 0.0);
            view.turn_page(false, cx);
            assert_eq!(view.flow_offset, 0.0);
            for _ in 0..8 {
                view.turn_page(true, cx);
            }
            assert_eq!(view.visible_page_range(), Some((3, 4)));
            assert_eq!(view.flow_remainder(), 0.0);
        });
    }

    #[gpui::test]
    fn page_gaps_and_hit_testing_follow_actual_page_widths(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, _| {
            view.page_gap = 32.0;
            let slots = page_slots(view.viewport.width, &view.screen_column_widths(), false, view.page_gap);
            let gap = slots[0].0;
            assert!(gap > 0.0);
            assert!((slots[1].0 - (slots[0].0 + slots[0].1) - view.page_gap).abs() < 0.001);
            assert!((view.viewport.width - (slots[1].0 + slots[1].1) - gap).abs() < 0.001);
            let surface = Bounds { origin: point(px(30.0), px(40.0)), size: size(px(view.viewport.width), px(view.viewport.height)) };
            for (index, &(left, width)) in slots.iter().enumerate() {
                let position = point(surface.origin.x + px(left + width * 0.5), surface.origin.y + px(400.0));
                let target = view.interaction_target(position, surface).unwrap();
                assert_eq!(target.page_index, index);
                assert!((target.page_point.0 - 0.5).abs() < 0.001);
                assert!((target.page_point.1 - 0.5).abs() < 0.001);
            }
            assert!(view.interaction_target(point(surface.origin.x + px(gap * 0.5), surface.origin.y + px(400.0)), surface).is_none());
            let between = slots[0].0 + slots[0].1 + view.page_gap * 0.5;
            assert!(view.interaction_target(point(surface.origin.x + px(between), surface.origin.y + px(400.0)), surface).is_none());
            let single_page = page_slots(1500.0, &[600.0], false, 32.0);
            assert_eq!(single_page.as_slice(), &[(450.0, 600.0)]);
        });
    }

    #[gpui::test]
    fn rtl_spreads_mirror_hit_targets_and_keep_source_positions_and_page_numbers(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, _| {
            let source = view.source_position;
            let position = view.current_page_position();
            let range = view.visible_page_range();
            let widths = view.screen_column_widths();
            assert!(widths.len() >= 2);
            assert_ne!(widths[0], widths[1], "include mixed page widths");
            let ltr = page_slots(view.viewport.width, &widths, false, view.page_gap);
            view.right_to_left = true;
            let rtl = page_slots(view.viewport.width, &widths, view.right_to_left(), view.page_gap);
            assert!(rtl[0].0 > rtl[1].0);
            assert!(view.flow_snapshot(false).right_to_left);
            let surface = Bounds { origin: point(px(30.0), px(40.0)), size: size(px(view.viewport.width), px(view.viewport.height)) };
            for (index, &(left, width)) in rtl.iter().enumerate() {
                assert!((left - (view.viewport.width - ltr[index].0 - width)).abs() < 0.001);
                let target = view.interaction_target(point(surface.origin.x + px(left + width * 0.5), surface.origin.y + px(400.0)), surface).unwrap();
                assert_eq!(target.page_index, index);
                assert!((target.page_point.0 - 0.5).abs() < 0.001);
                assert!((target.page_point.1 - 0.5).abs() < 0.001);
            }
            assert_eq!(view.source_position, source);
            assert_eq!(view.current_page_position(), position);
            assert_eq!(view.visible_page_range(), range);
            view.right_to_left = false;
            assert_eq!(view.source_position, source);
        });
    }

    #[gpui::test]
    fn rtl_swipes_reverse_while_vertical_navigation_advances(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.right_to_left = true;
                view.turn_page(true, cx);
                assert_eq!(view.flow_offset, 800.0, "semantic next remains forward");
                view.turn_page(false, cx);
                for (travel, expected) in [(point(180.0, 0.0), 800.0), (point(-180.0, 0.0), 0.0), (point(0.0, -180.0), 800.0), (point(0.0, 180.0), 0.0)] {
                    install_test_pages(view);
                    view.viewport.gestures.swipe.begin(false);
                    view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Started, false, cx);
                    view.handle_page_swipe(travel, TouchPhase::Moved, false, cx);
                    view.handle_page_swipe(point(0.0, 0.0), TouchPhase::Ended, false, cx);
                    assert_eq!(view.flow_offset, expected);
                    let viewport = size(px(view.viewport.width), px(view.flow_column_height()));
                    let frame = view.page_turn.as_mut().unwrap().frame(viewport, false, window, cx).unwrap();
                    assert_eq!(frame.outgoing, point(px(travel.x), px(travel.y)), "animation follows the finger in either direction");
                }
                view.handle_wheel_scroll(point(180.0, 0.0), cx);
                view.finish_fit_height_scroll(cx);
                assert_eq!(view.flow_offset, 800.0, "horizontal wheel follows RTL too");
                view.handle_wheel_scroll(point(0.0, -180.0), cx);
                view.finish_fit_height_scroll(cx);
                assert_eq!(view.flow_offset, 1600.0, "vertical wheel remains forward");
            })
        });
    }

    #[gpui::test]
    fn a_wheel_burst_turns_one_page(cx: &mut TestAppContext) {
        let (view, cx) = setup(cx);
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                for _ in 0..5 {
                    view.handle_wheel_scroll(gpui::point(0.0, -40.0), cx);
                }
                assert_eq!(view.flow_offset, 0.0);
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(WHEEL_SCROLL_END_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.flow_offset, 800.0);
                assert_eq!(view.flow_remainder(), 0.0);
                view.handle_wheel_scroll(gpui::point(0.0, 40.0), cx);
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(WHEEL_SCROLL_END_DELAY);
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.flow_offset, 0.0));
    }

    fn setup_fit_width(cx: &mut TestAppContext) -> (Entity<PdfView>, &mut VisualTestContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |view, _| {
            view.zoom_mode = PdfZoomMode::FitWidth { columns: 2 };
            view.viewport.width = 1200.0;
            let viewport = FitWidthViewport::new(600.0, 800.0).unwrap();
            let page = FitWidthPage::new(0, 600.0, 2400.0).unwrap();
            let bands = vec![(0.32, 0.35), (0.42, 0.45), (0.65, 0.68), (0.75, 0.78)];
            let pager = FitWidthAnchorPager::new([(page, bands)], viewport, 2, FitWidthAnchor::new(0, 0.0)).unwrap();
            view.fit_width_plan = pager.window().plan().clone();
            view.viewport_pager = Some(pager);
        });
        (view, cx)
    }

    #[gpui::test]
    fn recurring_text_regions_follow_visible_pages_and_same_page_turns(cx: &mut TestAppContext) {
        let (view, cx) = setup_recurring(cx);
        view.update(cx, |view, cx| {
            install_test_pages(view);
            assert!(view.update_annotation_regions());
            let before = view.annotation_regions.clone();
            assert!(!before.is_empty());
            assert!(before.iter().all(|(page, region)| *page == 0 && region.bottom() < 0.9));
            assert_eq!(view.annotation_text_layers().count(), 1, "cached neighbouring pages are excluded");
            assert!(!view.update_annotation_regions(), "unchanged paint must reuse matching results");
            view.turn_page(true, cx);
            assert_ne!(view.annotation_regions, before, "turning within a PDF page changes visible text");
            assert!(view.annotation_regions.iter().all(|(page, _)| *page == 0));
        });
    }

    #[gpui::test]
    fn restored_fit_width_position_repacks_columns_without_a_scroll(cx: &mut TestAppContext) {
        let (view, cx) = setup_fit_width(cx);
        view.update(cx, |view, cx| {
            view.set_source_position(FitWidthAnchor::new(view.current_page(), 0.1), cx);
            assert_eq!(view.flow_offset, 0.0);
            assert_eq!(view.flow_remainder(), 0.0);
            assert_eq!(view.fit_width_plan.columns()[0].page_rect().top(), 0.1);
            assert!((view.fit_width_plan.columns()[0].display_height() - 768.0).abs() < 0.001);
            let pager = view.viewport_pager.as_ref().unwrap();
            assert_eq!(view.fit_width_plan, pager.window().plan().clone());

            view.sync_flow_scroll_target(-16.0, cx);
            let position = view.current_page_position();
            let plan = view.fit_width_plan.clone();
            // Cropping coordinates can round slightly on their round trip.
            view.set_source_position(FitWidthAnchor::new(view.current_page(), position + f32::EPSILON * 0.25), cx);
            assert_eq!(view.fit_width_plan, plan);
            assert!((view.current_page_position() - position).abs() < 0.00001);
            assert_eq!(view.flow_offset, 0.0);
        });
    }

    #[gpui::test]
    fn fit_width_line_navigation_repacks_from_its_target(cx: &mut TestAppContext) {
        let (view, cx) = setup_fit_width(cx);
        view.update(cx, |view, cx| {
            let offsets = view.atomic_flow_offsets();
            let target = next_snap_offset(view.flow_offset, &offsets).unwrap();
            let anchor = view.flow_anchor_at(target).unwrap();
            view.step_item(true, cx);
            if let Some(animation) = &mut view.scroll_animation {
                animation.started_at = Instant::now() - SMOOTH_SCROLL_DURATION / 2;
                assert!(view.advance_scroll_animation(cx));
                let intermediate = view.flow_anchor_at(0.0).unwrap();
                assert!(intermediate.page_y() > 0.0 && intermediate.page_y() < anchor.page_y());
            }
            view.finish_scroll_animation(cx);
            assert_eq!(view.flow_offset, 0.0);
            assert!(view.fit_width_plan.columns()[0].page_rect().top() > 0.0);
            assert_eq!(view.fit_width_plan, view.viewport_pager.as_ref().unwrap().window().plan().clone());
            assert_eq!(view.flow_anchor_at(0.0), Some(anchor));
        });
    }

    #[gpui::test]
    fn fit_width_page_turns_within_one_pdf_page_animate_vertically(cx: &mut TestAppContext) {
        let (view, visual) = setup_fit_width(cx);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                install_test_pages(view);
                let viewport = size(px(view.viewport.width), px(view.flow_column_height()));
                for forward in [true, false] {
                    view.turn_page(forward, cx);
                    if !PageTurn::<PdfFlowSnapshot>::enabled(cx) {
                        assert!(view.page_turn.is_none());
                        continue;
                    }
                    assert_eq!(view.current_page(), 0, "both viewports belong to the same source page");
                    let turn = view.page_turn.as_mut().expect("source position changes must animate even within one PDF page");
                    let frame = turn.frame(viewport, false, window, cx).unwrap();
                    assert_eq!(frame.outgoing.x, Pixels::ZERO);
                    assert_eq!(frame.incoming.x, Pixels::ZERO);
                    assert_eq!(frame.outgoing.y - frame.incoming.y, viewport.height * if forward { -1.0 } else { 1.0 });
                    install_test_pages(view);
                }
                assert_eq!(view.page_drag(point(-100.0, 2.0)), point(0.0, -100.0));
            });
        });
    }

    #[gpui::test]
    fn smooth_fit_width_scrolls_accumulate_reverse_and_finish_at_the_requested_position(cx: &mut TestAppContext) {
        let (view, visual) = setup_fit_width(cx);
        visual.update(|_, cx| {
            view.update(cx, |view, cx| {
                if !PageTurn::<PdfFlowSnapshot>::enabled(cx) {
                    return;
                }
                view.animate_flow_scroll(-80.0, cx);
                assert_eq!(view.current_page_position(), 0.0, "scrolling begins on the next animation frame");
                view.scroll_animation.as_mut().unwrap().started_at = Instant::now() - SMOOTH_SCROLL_DURATION / 2;
                assert!(view.advance_scroll_animation(cx));
                assert!(view.current_page_position() > 0.0 && view.current_page_position() * 2400.0 < 80.0);
                view.animate_flow_scroll(-40.0, cx);
                view.animate_flow_scroll(20.0, cx);
                view.scroll_animation.as_mut().unwrap().started_at = Instant::now() - SMOOTH_SCROLL_DURATION;
                assert!(!view.advance_scroll_animation(cx));
                assert!(view.scroll_animation.is_none());
                assert!((view.current_page_position() * 2400.0 - 100.0).abs() < 0.01, "retargeting preserves the complete signed wheel distance");
                assert_eq!(view.flow_offset, 0.0);
                assert_eq!(view.fit_width_plan, view.viewport_pager.as_ref().unwrap().window().plan().clone());

                view.animate_flow_scroll(-30.0, cx);
                cx.set_reduce_motion(true);
                assert!(!view.advance_scroll_animation(cx));
                assert!(view.scroll_animation.is_none());
                assert!((view.current_page_position() * 2400.0 - 130.0).abs() < 0.01);
                view.animate_flow_scroll(10.0, cx);
                assert!(view.scroll_animation.is_none());
                assert!((view.current_page_position() * 2400.0 - 120.0).abs() < 0.01);
            });
        });
    }

    #[gpui::test]
    fn scrolling_line_keys_and_page_keys_share_one_position(cx: &mut TestAppContext) {
        let (view, cx) = setup_fit_width(cx);
        view.update(cx, |view, cx| {
            view.step_item(true, cx);
            view.finish_scroll_animation(cx);
            let next = view.source_position;
            assert!(next.page_y() > 0.0);
            view.step_item(false, cx);
            view.finish_scroll_animation(cx);
            assert_eq!(view.source_position, FitWidthAnchor::new(0, 0.0));
            view.sync_flow_scroll_target(-127.0, cx);
            let scrolled = view.source_position;
            assert!((scrolled.page_y() * 2400.0 - 127.0).abs() < 0.01);
            view.turn_page(true, cx);
            view.turn_page(false, cx);
            assert_eq!(view.source_position, scrolled);
        });
    }

    #[gpui::test]
    fn position_events_include_scrolls_inside_the_same_pdf_page(cx: &mut TestAppContext) {
        let (view, cx) = setup_fit_width(cx);
        let events = cx.new(|cx| {
            cx.subscribe(&view, |positions: &mut Vec<usize>, _, event, _| {
                if let PageEvent::PositionChanged { page, .. } = event {
                    positions.push(*page);
                }
            })
            .detach();
            Vec::new()
        });
        view.update(cx, |view, cx| {
            view.sync_flow_scroll_target(-16.0, cx);
            view.sync_flow_scroll_target(-16.0, cx);
        });
        events.read_with(cx, |positions, _| {
            assert_eq!(positions.len(), 2);
            assert_eq!(positions[0], positions[1]);
        });
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn resize_geometry_and_raster_completion_preserve_the_original_pdf_position(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let session = PdfDocumentSession::from_bytes("position-transitions", include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/cover-annotations.pdf").to_vec()).unwrap();
        let info = session.info().clone();
        let width = info.page(0).unwrap().width_points;
        let key = PageRenderKey::new(0, 640).with_tile(0);
        let raster = session.render_for_display(key).await.unwrap();
        let session = Arc::new(session);
        let (view, cx) = setup(cx);
        view.update(cx, |view, cx| {
            view.session = Some(session);
            view.trim_margins = false;
            view.zoom_mode = PdfZoomMode::Fixed { zoom: 1.0 };
            view.viewport.width = width * 2.0;
            view.viewport.height = 200.0;
            view.source_position = FitWidthAnchor::new(0, 0.2);
            view.rebuild_fit_width_plan();
            assert_eq!(view.visible_page_count(), 2);
            let original = view.source_position;
            view.set_available_size(width * 3.0, 200.0, cx);
            assert_eq!(view.visible_page_count(), 3);
            assert_eq!(view.viewport_pager.as_ref().unwrap().window().start().page_y(), 0.2);
            assert_eq!(view.source_position, original);

            // Analysis may complete after a resize. Its crop changes the local
            // layout, while the source anchor remains in original PDF space.
            view.page_geometry.insert(PageGeometryKey { page_index: 0, trim_margins: false }, PdfPageGeometry { crop: NormalizedRect::clamped(0.1, 0.1, 0.8, 0.8), break_avoidance: Arc::from([]) });
            view.geometry_revision += 1;
            view.rebuild_fit_width_plan();
            assert_eq!(view.source_position, original);
            assert!((view.fit_width_plan.columns()[0].page_rect().top() - 0.125).abs() < 0.00001);
            let layout = view.fit_width_plan.clone();
            let generation = view.render_generation;
            assert!(view.apply_rendered_page(generation, key, Ok(raster), cx));
            assert_eq!(view.source_position, original);
            assert_eq!(view.fit_width_plan, layout, "raster completion cannot repaginate");

            view.set_page(0, cx);
            assert_eq!(view.fit_width_plan.columns()[0].page_rect().top(), 0.0, "a TOC jump to the current source page returns to its top");
            assert!((view.source_position.page_y() - 0.1).abs() < 0.00001);
        });
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn loading_follows_each_pdf_direction_and_preserves_the_reading_position(cx: &mut TestAppContext) {
        struct DirectionLoadTest(Entity<PdfView>);
        impl Render for DirectionLoadTest {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let fixture = String::from_utf8(include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/rtl-viewer-preferences.pdf").to_vec()).unwrap();
        for (name, expected) in [("/R2L", true), ("/L2R", false), ("/Foo", false)] {
            let bytes = fixture.replace("/R2L", name).into_bytes();
            let preparation = PdfPreparation::from_reader("document-direction".into(), Cursor::new(bytes), None).await.unwrap();
            let (holder, visual) = cx.add_window_view(|window, cx| {
                // Metadata loading is independent of painting a full viewport.
                DirectionLoadTest(cx.new(|cx| {
                    let mut view = PdfView::from_preparation(preparation, 0, window, cx);
                    view.set_available_size(64.0, 64.0, cx);
                    view.set_trim_margins(false, cx);
                    assert_eq!(view.right_to_left(), expected);
                    view.set_source_position(FitWidthAnchor::new(view.current_page(), 0.3), cx);
                    view
                }))
            });
            let view = holder.read_with(visual, |holder, _| holder.0.clone());
            visual
                .condition(&view, |view, _| {
                    assert!(view.error.is_none(), "{:?}", view.error);
                    view.session.is_some()
                })
                .await;
            view.read_with(visual, |view, _| {
                assert_eq!(view.right_to_left(), expected, "{name}");
                assert_eq!(view.source_position.page_y(), 0.3);
            });
            visual.update(|window, _| window.remove_window());
        }
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn loading_geometry_tiles_and_restoring_a_position_use_the_same_pdf_anchor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let bytes = include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/cover-annotations.pdf").to_vec();
        let preparation = PdfPreparation::from_reader("async-position".into(), Cursor::new(bytes.clone()), None).await.unwrap();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut view = PdfView::from_preparation(preparation, 0, window, cx);
            view.set_available_size(900.0, 500.0, cx);
            view.set_source_position(FitWidthAnchor::new(view.current_page(), 0.3), cx);
            view
        });
        cx.condition(&view, |view, _| {
            assert!(view.error.is_none(), "{:?}", view.error);
            view.session.is_some() && !view.geometry_loading && !view.rendering && view.flow_snapshot(false).is_ready()
        })
        .await;
        view.update(cx, |view, cx| {
            assert_eq!(view.source_position.page_y(), 0.3);
            assert!(view.visible_render_keys().iter().all(|key| key.tile().is_some()));
            assert!(view.display_cache.byte_len() <= DISPLAY_CACHE_BUDGET);
            view.sync_flow_scroll_target(-16.0, cx);
        });
        cx.condition(&view, |view, _| {
            assert!(view.error.is_none(), "{:?}", view.error);
            !view.geometry_loading && !view.rendering && view.flow_snapshot(false).is_ready()
        })
        .await;
        let saved = view.read_with(cx, |view, _| view.source_position);
        let preparation = PdfPreparation::from_reader("restored-position".into(), Cursor::new(bytes), None).await.unwrap();
        let restored = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut view = PdfView::from_preparation(preparation, saved.page_index(), window, cx);
                view.set_available_size(1200.0, 600.0, cx);
                view.set_zoom_mode(PdfZoomMode::FitWidth { columns: 2 }, cx);
                view.set_source_position(FitWidthAnchor::new(view.current_page(), saved.page_y()), cx);
                view
            })
        });
        cx.condition(&restored, |view, _| {
            assert!(view.error.is_none(), "{:?}", view.error);
            view.session.is_some() && !view.geometry_loading && !view.rendering && view.flow_snapshot(false).is_ready()
        })
        .await;
        restored.read_with(cx, |view, _| assert_eq!(view.source_position, saved));
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn switching_to_fit_width_and_following_speech_keep_padding_at_column_ends(cx: &mut TestAppContext) {
        // PDFium runs on its own OS thread, outside GPUI's test scheduler.
        cx.executor().allow_parking();
        let session = PdfDocumentSession::from_bytes("fit-width-regression", include_bytes!("../../../../../../client/pdf-reader-core/tests/fixtures/cover-annotations.pdf").to_vec()).unwrap();
        let key = PageRenderKey::with_margin_trim(0, 640, false);
        let page = DisplayPage::from_rendered(session.render_for_display(key).await.unwrap()).unwrap();
        let page = Arc::new(page);
        let session = Arc::new(session);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut view = PdfView::empty(0, window, cx);
            view.session = Some(session);
            view.zoom_mode = PdfZoomMode::FitHeight;
            view.viewport.width = 1200.0;
            view.viewport.height = 400.0;
            view.trim_margins = false;
            view.page_geometry.insert(PageGeometryKey { page_index: 0, trim_margins: false }, PdfPageGeometry { crop: page.page_crop, break_avoidance: Arc::from([(0.42, 0.46), (0.62, 0.66), (0.72, 0.76)]) });
            view.pages = vec![(0, page.clone())];
            view.display_cache.insert(key, page.clone(), page.raster.byte_len);
            view.rebuild_fit_width_plan();
            view
        });
        view.update(cx, |view, cx| {
            view.device_pixel_ratio = 1.0;
            view.set_available_size(1200.0, 400.0, cx);
            view.set_zoom_mode(PdfZoomMode::FitWidth { columns: 2 }, cx);
            assert_eq!(view.flow_offset, 0.0);
            view.set_source_position(FitWidthAnchor::new(view.current_page(), 0.2), cx);
            assert_eq!(view.flow_offset, 0.0);
            assert!((view.fit_width_plan.columns()[0].page_rect().top() - 0.2).abs() < 0.001);
            assert!(
                view.fit_width_plan.columns()[0].display_height() < view.flow_column_height(),
                "column {:?}, viewport {:?}, bands {:?}, keys {:?}",
                view.fit_width_plan.columns()[0],
                (view.viewport.width, view.viewport.height),
                view.page_geometry.values().collect::<Vec<_>>(),
                view.visible_render_keys()
            );

            let revision = view.navigation_revision;
            view.follow_reading_fragment(0, vec![NormalizedRect::clamped(0.1, 0.3, 0.4, 0.02)], cx);
            assert_eq!(view.navigation_revision, revision);
            assert_eq!(view.flow_offset, 0.0);
            assert!((view.fit_width_plan.columns()[0].page_rect().top() - 0.3).abs() < 0.001);
            assert!(view.fit_width_plan.columns()[0].display_height() < view.flow_column_height());
            assert_eq!(view.fit_width_plan, view.viewport_pager.as_ref().unwrap().window().plan().clone());
        });
    }
}
