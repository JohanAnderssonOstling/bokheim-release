//! GPUI element implementation for the paginator.
//!
//! Cached page plans own geometry; this module prepares children, translates
//! their planned bounds for animation, and paints them.

use super::slots::Slots;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::task::Poll;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, BorderStyle, Bounds, ContentMask, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Style, WeakEntity, Window, div, point, px, quad, relative, size,
};

use super::geometry::{self, AssignedRow};
use super::layout_cache::{LayoutCache, LayoutKey, PageLayout};
use super::{AssignmentDirection, MeasuredHeight, Paginator, PaginatorAxis, PaginatorData, PaginatorState, PrefetchKey, PreviousFrame, VisiblePage};

const NEXT_PAGE_PEEK_PX: f32 = 8.0;

pub(super) struct PaginatorPage {
    pub reported_visible_page: Option<VisiblePage>,
    pub child_offset: usize,
    pub direction: AssignmentDirection,
    pub prefetched: Option<PrefetchKey>,
    pub forced_page: Option<VisiblePage>,
}

pub(super) struct PaginatorElement {
    id: ElementId,
    paginator: WeakEntity<Paginator>,
    reported_visible_page: Option<VisiblePage>,
    children_revision: usize,
    data: Rc<PaginatorData>,
    widths: Rc<Slots<Pixels>>,
    previous_frame: Option<PreviousFrame>,
    layout_cache: Rc<RefCell<LayoutCache>>,
    warm_direction: Option<AssignmentDirection>,
    child_offset: usize,
    direction: AssignmentDirection,
    prefetched: Option<PrefetchKey>,
    /// Set only for the outgoing page of a transition, which must keep the
    /// range it had rather than resolve a fresh one.
    forced_page: Option<VisiblePage>,
    rem_size: Pixels,
    flow_axis: PaginatorAxis,
    show_next_page_preview: bool,
    reserve_preview_space: bool,
    state: Rc<PaginatorState>,
    active: bool,
    horizontal_offset: f32,
    vertical_offset: f32,
    /// Transition offset in pixels. Pages are panned by the height of the page
    /// between them, which is a measurement, not a fraction of the container —
    /// using the container's height is what left a gap between pages whenever a
    /// page did not fill it.
    vertical_pixels: Pixels,
    drag_offset: Point<Pixels>,
    reported_content_height: Option<Pixels>,
    /// Rubber-band selection, drawn and driven only where the page asked for it.
    selectable: bool,
    /// The band as of this frame, in window coordinates.
    marquee: Option<Bounds<Pixels>>,
    secondary_click_on_release: Rc<dyn Fn(&Window) -> bool>,
}

impl PaginatorElement {
    pub(super) fn new(id: ElementId, paginator: WeakEntity<Paginator>, source: &Paginator, page: PaginatorPage, rem_size: Pixels, state: Rc<PaginatorState>) -> Self {
        let PaginatorPage { reported_visible_page, child_offset, direction, prefetched, forced_page } = page;
        Self {
            id,
            paginator,
            reported_visible_page,
            children_revision: source.children_revision,
            data: source.data.clone(),
            widths: Rc::default(),
            previous_frame: source.previous_frame.clone(),
            layout_cache: Rc::default(),
            warm_direction: None,
            child_offset,
            direction,
            prefetched,
            forced_page,
            rem_size,
            flow_axis: source.flow_axis,
            show_next_page_preview: source.show_next_page_preview,
            reserve_preview_space: source.reserve_preview_space,
            state,
            active: true,
            horizontal_offset: 0.0,
            vertical_offset: 0.0,
            vertical_pixels: Pixels::ZERO,
            drag_offset: Point::default(),
            reported_content_height: None,
            selectable: false,
            marquee: None,
            secondary_click_on_release: source.secondary_click_on_release.clone(),
        }
    }

    pub(super) fn with_warm_direction(mut self, direction: Option<AssignmentDirection>) -> Self {
        self.warm_direction = direction;
        self
    }

    pub(super) fn passive(mut self) -> Self {
        self.active = false;
        self.previous_frame = None;
        self
    }

    pub(super) fn with_selection(mut self, selectable: bool, marquee: Option<Bounds<Pixels>>) -> Self {
        self.selectable = selectable;
        self.marquee = marquee;
        self
    }

    pub(super) fn with_page_pixels(mut self, vertical: Pixels, reported_content_height: Option<Pixels>) -> Self {
        self.vertical_pixels = vertical;
        self.reported_content_height = reported_content_height;
        self
    }

    pub(super) fn with_drag_offset(mut self, offset: Point<Pixels>) -> Self {
        self.drag_offset = offset;
        self
    }

    pub(super) fn with_page_offset(mut self, horizontal: f32, vertical: f32) -> Self {
        self.horizontal_offset = horizontal;
        self.vertical_offset = vertical;
        self
    }

    /// Handles a secondary click left unanswered by a child. Registered before
    /// child paint, since GPUI bubbles mouse listeners in reverse order.
    fn paint_secondary_input(&self, rects: Rc<Vec<(usize, Bounds<Pixels>)>>, hitbox: Hitbox, window: &mut Window) {
        let paginator = self.paginator.clone();
        let secondary_input = move |position: Point<Pixels>, window: &mut Window, cx: &mut App| {
            let pressed_child = rects.iter().find(|(_, bounds)| bounds.contains(&position)).map(|(index, _)| *index);
            let Some(paginator) = paginator.upgrade() else { return };
            let state = paginator.read(cx);
            let answers = pressed_child.is_none_or(|index| state.selection().contains(&index));
            if let Some(handler) = state.on_context_menu.clone().filter(|_| answers) {
                let id = pressed_child.and_then(|index| state.child_id(index).cloned());
                handler(id, position, window, cx);
            }
        };
        if (self.secondary_click_on_release)(window) {
            // A long press gets the first chance to open the item's menu.
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Right && hitbox.is_hovered(window) {
                    secondary_input(event.position, window, cx);
                }
            });
        } else {
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Right && hitbox.is_hovered(window) {
                    secondary_input(event.position, window, cx);
                }
            });
        }
    }

    /// Installs the rubber band's mouse handling.
    ///
    /// Down is gated on the paginator's own hitbox; move and up deliberately
    /// are not, so a band survives the pointer leaving it mid-drag.
    fn paint_selection_press(&self, container: Hitbox, child_rects: Rc<Vec<(usize, Bounds<Pixels>)>>, window: &mut Window) {
        let paginator = self.paginator.clone();
        let rects = child_rects.clone();
        let hitbox = container.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left || !hitbox.is_hovered(window) {
                return;
            }
            let pressed_child = rects.iter().find(|(_, bounds)| bounds.contains(&event.position)).map(|(index, _)| *index);
            let _ = paginator.update(cx, |paginator, cx| match pressed_child {
                // Pressing something already selected begins a drag of the
                // whole selection, so the selection has to survive the press.
                Some(index) if paginator.selection().contains(&index) => {
                    // Nested book groups own their selected items. Let the
                    // item's drag handler carry them without an enclosing
                    // paginator starting a new selection on the same press.
                    cx.stop_propagation();
                }
                Some(index) if paginator.select_on_drag && paginator.data.children[index].selection_start => {
                    paginator.begin_marquee(event.position, cx);
                }
                Some(_) => {
                    paginator.clear_selection(cx);
                }
                None => {
                    paginator.begin_marquee(event.position, cx);
                }
            });
        });
    }

    fn paint_selection_input(&self, window: &mut Window) {
        let paginator = self.paginator.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || !event.dragging() {
                return;
            }
            // A press that carried an item is a drag, which the drop targets
            // answer for themselves; a press that carried nothing is a rubber
            // band. The two cannot be in flight at once.
            if cx.has_active_drag() {
                return;
            }
            let _ = paginator.update(cx, |paginator, cx| paginator.drag_marquee(event.position, cx));
        });

        let paginator = self.paginator.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let _ = paginator.update(cx, |paginator, cx| paginator.end_marquee(cx));
        });
    }

    fn page_layout(&self, bounds: Bounds<Pixels>, child_offset: usize, direction: AssignmentDirection, forced_page: Option<VisiblePage>) -> Rc<PageLayout> {
        self.layout_cache.borrow_mut().resolve(LayoutKey {
            data: self.data.clone(),
            widths: self.widths.clone(),
            width: self.current_page_width(bounds.size.width),
            height: self.current_page_height(bounds.size.height),
            rem_size: self.rem_size,
            child_offset,
            direction,
            forced_page,
        })
    }

    fn adjacent_layout(&self, page: VisiblePage, direction: AssignmentDirection, bounds: Bounds<Pixels>) -> Option<Rc<PageLayout>> {
        let child_offset = page.adjacent_offset(direction, self.data.children.len())?;
        Some(self.page_layout(bounds, child_offset, direction, None))
    }

    fn prepare_layout(&mut self, bounds: Bounds<Pixels>, child_offset: usize, direction: AssignmentDirection, forced_page: Option<VisiblePage>, window: &mut Window, cx: &mut App) -> Option<Rc<PageLayout>> {
        let Some(measure) = self.data.content.measure_height.clone() else {
            return Some(self.page_layout(bounds, child_offset, direction, forced_page));
        };
        loop {
            let layout = self.page_layout(bounds, child_offset, direction, forced_page);
            let mut changed = false;
            let mut ready = true;
            for item in layout.items() {
                let width = item.bounds.size.width;
                if self.data.measured_heights.borrow().get(&item.child_index).is_some_and(|measured| measured.size.width == width && measured.rem_size == self.rem_size) {
                    continue;
                }
                match measure(item.child_index, width, &self.state, window, cx) {
                    Poll::Pending => ready = false,
                    Poll::Ready(None) => {}
                    Poll::Ready(Some(height)) => {
                        self.data.measured_heights.borrow_mut().insert(item.child_index, MeasuredHeight { size: size(width, height), rem_size: self.rem_size });
                        changed = true;
                    }
                }
            }
            if !changed {
                return ready.then_some(layout);
            }
            // Smaller cards may admit another row. Resolve it in this frame,
            // before prepainting any card or publishing a visible page.
            self.prefetched = None;
            if self.paginator.update(cx, |paginator, _| paginator.invalidate_layout()).is_err() {
                self.layout_cache.borrow_mut().clear();
            }
        }
    }

    fn retained_range(&self, page: VisiblePage, bounds: Bounds<Pixels>) -> Range<usize> {
        let mut range = page.first_child..page.last_child + 1;
        for direction in [AssignmentDirection::Backward, AssignmentDirection::Forward] {
            let mut adjacent = page;
            // Fetch two pages ahead, while keeping only one behind.
            for _ in 0..if direction == AssignmentDirection::Forward { 2 } else { 1 } {
                let Some(layout) = self.adjacent_layout(adjacent, direction, bounds) else { break };
                if let Some(page) = layout.page {
                    range.start = range.start.min(page.first_child);
                    range.end = range.end.max(page.last_child + 1);
                    adjacent = page;
                } else {
                    break;
                }
            }
        }
        range
    }

    fn warm_adjacent_page(&mut self, page: VisiblePage, bounds: Bounds<Pixels>, source: &PrefetchKey, window: &mut Window, cx: &mut App) {
        let Some(direction) = self.warm_direction else { return };
        let needed = self.paginator.update(cx, |paginator, _| paginator.warmed_page.as_ref().is_none_or(|warmed| warmed.direction != direction || warmed.source != *source || !Rc::ptr_eq(&warmed.widths, &self.widths))).unwrap_or(false);
        if !needed {
            return;
        }
        let request = self
            .paginator
            .update(cx, |paginator, _| {
                if let Some(request) = &paginator.warm_request
                    && request.source == *source
                    && request.direction == direction
                {
                    return (request.ready.clone(), false);
                }
                let ready = Rc::new(std::cell::Cell::new(false));
                paginator.warm_request = Some(super::PageWarmup { source: source.clone(), direction, ready: ready.clone() });
                (ready, true)
            })
            .ok();
        let Some((ready, schedule)) = request else { return };
        if !ready.get() {
            if schedule {
                // Present the first drag frame before doing speculative work.
                let paginator = self.paginator.clone();
                window.on_next_frame(move |_, cx| {
                    let _ = paginator.update(cx, |paginator, cx| {
                        if paginator.swipe.is_some() && paginator.warm_request.as_ref().is_some_and(|request| Rc::ptr_eq(&request.ready, &ready)) {
                            ready.set(true);
                            cx.notify();
                        }
                    });
                });
            }
            return;
        }
        let Some(offset) = page.adjacent_offset(direction, self.data.children.len()) else { return };
        let Some(layout) = self.prepare_layout(bounds, offset, direction, None, window, cx) else { return };
        let Some(page) = layout.page else { return };
        // Warm only the requested page's layout. No prepaint or paint means
        // no offscreen hitboxes, selection handlers or recursive prefetch.
        self.render_rows(&layout.rows, window, cx);
        let content_height = layout.content_size.height;
        let source = source.clone();
        let widths = self.widths.clone();
        let _ = self.paginator.update(cx, |paginator, _| {
            paginator.warmed_page = Some(super::WarmedPage { source, widths, direction, page, content_height });
        });
    }

    /// Materialize children at the cached bounds; layout decisions belong to
    /// the page plan, so this step only lays out GPUI elements at those sizes.
    fn render_rows(&self, rows: &[AssignedRow], window: &mut Window, cx: &mut App) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        for row in rows {
            for item in &row.items {
                let child = &self.data.children[item.child_index];
                let content = (self.data.content.render)(item.child_index, &self.state, window, cx);
                let mut element = if child.owns_cell { content } else { div().w(item.bounds.size.width).h(item.bounds.size.height).overflow_hidden().child(content).into_any_element() };
                element.layout_as_root(size(AvailableSpace::Definite(item.bounds.size.width), AvailableSpace::Definite(item.bounds.size.height)), window, cx);
                elements.push(element);
            }
        }
        elements
    }

    fn minimum_next_page_peek(&self, available_extent: Pixels) -> Pixels {
        if !self.show_next_page_preview || !self.reserve_preview_space || self.reported_visible_page.is_none_or(|page| page.last_child.saturating_add(1) >= self.data.children.len()) {
            return Pixels::ZERO;
        }
        px(NEXT_PAGE_PEEK_PX.min(f32::from(available_extent)))
    }

    fn current_page_width(&self, available_width: Pixels) -> Pixels {
        if self.flow_axis == PaginatorAxis::Horizontal { (available_width - self.minimum_next_page_peek(available_width)).max(px(1.0)) } else { available_width }
    }

    fn current_page_height(&self, available_height: Pixels) -> Pixels {
        if self.flow_axis == PaginatorAxis::Vertical { (available_height - self.minimum_next_page_peek(available_height)).max(px(1.0)) } else { available_height }
    }
}

impl IntoElement for PaginatorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PaginatorElement {
    type RequestLayoutState = ();
    type PrepaintState = PaginatorPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, Self::RequestLayoutState) {
        (self.widths, self.layout_cache) = self
            .paginator
            .update(cx, |paginator, cx| (paginator.measure_widths(self.children_revision, &self.data, window, cx), paginator.layout_cache.clone()))
            .unwrap_or_else(|_| (super::measure_widths(&self.data, window, cx), Rc::default()));
        let mut style = Style::default();
        style.size.width = relative(1.0).into();

        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _layout: &mut Self::RequestLayoutState, window: &mut Window, cx: &mut App) -> Self::PrepaintState {
        let layout = match self.prepare_layout(bounds, self.child_offset, self.direction, self.forced_page, window, cx) {
            Some(layout) => {
                if self.previous_frame.take().is_some() {
                    let paginator = self.paginator.clone();
                    let children_revision = self.children_revision;
                    window.defer(cx, move |_, cx| {
                        let _ = paginator.update(cx, |paginator, cx| {
                            if paginator.children_revision == children_revision {
                                paginator.drop_previous_frame(cx);
                            }
                        });
                    });
                }
                layout
            }
            None => {
                // Refreshed children still measuring: keep the last frame up,
                // without input or reports against its stale indices.
                let Some(previous) = self.previous_frame.take() else { return PaginatorPrepaint::default() };
                (self.data, self.widths, self.child_offset, self.direction, self.active) = (previous.data, previous.widths, previous.child_offset, previous.direction, false);
                let Some(layout) = self.prepare_layout(bounds, self.child_offset, self.direction, None, window, cx) else { return PaginatorPrepaint::default() };
                layout
            }
        };
        let rendered = self.render_rows(&layout.rows, window, cx);
        let visible_page = layout.page;

        if self.active {
            if let Some(visible_page) = visible_page {
                let prefetch_key =
                    PrefetchKey { children_revision: self.children_revision, page: visible_page, width: self.current_page_width(bounds.size.width), height: self.current_page_height(bounds.size.height), rem_size: self.rem_size };
                self.warm_adjacent_page(visible_page, bounds, &prefetch_key, window, cx);
                if self.prefetched.as_ref() != Some(&prefetch_key) {
                    let range = self.retained_range(visible_page, bounds);
                    let content = self.data.content.clone();
                    let paginator = self.paginator.clone();
                    window.defer(cx, move |window, cx| {
                        let current = paginator.update(cx, |paginator, cx| paginator.update_prefetched(prefetch_key, cx)).unwrap_or(false);
                        if current {
                            content.retain(range, Some(window), cx);
                        }
                    });
                }
            }

            let content_height = layout.content_size.height;
            if self.reported_content_height != Some(content_height) {
                let paginator = self.paginator.clone();
                let children_revision = self.children_revision;
                window.defer(cx, move |_window, cx| {
                    let _ = paginator.update(cx, |paginator, cx| paginator.set_content_height(children_revision, content_height, cx));
                });
            }

            if self.reported_visible_page != visible_page {
                let paginator = self.paginator.clone();
                let children_revision = self.children_revision;
                window.defer(cx, move |_, cx| {
                    let _ = paginator.update(cx, |paginator, cx| {
                        paginator.set_visible_page(children_revision, visible_page, cx);
                    });
                });
            }
        }

        let row_left = bounds.left() + bounds.size.width * self.horizontal_offset + self.drag_offset.x;
        let row_top = bounds.top() + bounds.size.height * self.vertical_offset + self.drag_offset.y + self.vertical_pixels;
        let mut elements = Vec::new();
        // Only the page the reader is on: the peek row below it belongs to the
        // next page, and a band drawn over this one must not reach it.
        let mut child_rects = Vec::new();
        for (item, mut element) in layout.items().zip(rendered) {
            let origin = point(row_left + item.bounds.origin.x, row_top + item.bounds.origin.y);
            element.prepaint_at(origin, window, cx);
            let item_bounds = Bounds::new(origin, item.bounds.size);
            let hit_bounds = self.data.children[item.child_index].hit_bounds.as_ref().map_or(item_bounds, |bounds| bounds.get());
            if self.selectable && self.active && hit_bounds.intersects(&bounds) {
                child_rects.push((item.child_index, hit_bounds));
            }
            elements.push(element);
        }

        if self.show_next_page_preview
            && let Some(visible_page) = visible_page
            && let Some(next) = self.adjacent_layout(visible_page, AssignmentDirection::Forward, bounds)
            && let Some(preview) = next.rows.first()
        {
            let preview_origin = match self.flow_axis {
                PaginatorAxis::Horizontal => {
                    let natural_left = row_left + layout.content_size.width + preview.column_gap;
                    let reserved_left = row_left + self.current_page_width(bounds.size.width);
                    point(natural_left.min(reserved_left), row_top)
                }
                PaginatorAxis::Vertical => {
                    let gap = layout.rows.last().map_or(Pixels::ZERO, |row| geometry::gap_between(&self.data, row.group_index, preview.group_index));
                    let natural_top = row_top + layout.content_size.height + gap;
                    let reserved_top = row_top + self.current_page_height(bounds.size.height);
                    point(row_left, natural_top.min(reserved_top))
                }
            };
            for (item, mut element) in preview.items.iter().zip(self.render_rows(std::slice::from_ref(preview), window, cx)) {
                let origin = point(preview_origin.x + item.bounds.origin.x, preview_origin.y + item.bounds.origin.y);
                element.prepaint_at(origin, window, cx);
                elements.push(element);
            }
        }
        let child_rects = Rc::new(child_rects);
        let container = (self.selectable && self.active).then(|| {
            let paginator = self.paginator.clone();
            let reported = child_rects.clone();
            // Reported from the frame that drew them, so a mouse event arriving
            // before the next frame hit-tests against what is on screen.
            window.defer(cx, move |_window, cx| {
                let _ = paginator.update(cx, |paginator, _| paginator.set_child_bounds(reported));
            });
            window.insert_hitbox(bounds, HitboxBehavior::Normal)
        });
        PaginatorPrepaint { elements, container, child_rects }
    }

    fn paint(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _layout: &mut Self::RequestLayoutState, prepaint: &mut Self::PrepaintState, window: &mut Window, cx: &mut App) {
        if let Some(container) = prepaint.container.clone() {
            self.paint_secondary_input(prepaint.child_rects.clone(), container.clone(), window);
            // Bubble dispatch runs in reverse registration order. Books must
            // receive the press and arm their drag before this paginator stops
            // it from reaching an enclosing group.
            self.paint_selection_press(container, prepaint.child_rects.clone(), window);
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for element in &mut prepaint.elements {
                element.paint(window, cx);
            }
            // The band is a wash over the items it is picking up, not a panel:
            // it draws after them so the selection reads through it.
            if let Some(marquee) = self.marquee {
                let style = self.state.style(cx);
                window.paint_quad(quad(marquee, px(0.0), style.marquee_fill, px(1.0), style.marquee_border, BorderStyle::Solid));
            }
        });

        if prepaint.container.is_some() {
            self.paint_selection_input(window);
        }
    }
}

#[derive(Default)]
pub(super) struct PaginatorPrepaint {
    elements: Vec<AnyElement>,
    /// Present only while the paginator is selectable, and the only thing that
    /// distinguishes a press on empty space from one on a child.
    container: Option<Hitbox>,
    child_rects: Rc<Vec<(usize, Bounds<Pixels>)>>,
}

#[cfg(test)]
mod tests {
    use super::super::{PaginatorChild, PaginatorContent, PaginatorGroup, PaginatorGroupPolicy, PaginatorSizing, PaginatorWidthPolicy};
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn retained_range_includes_the_page_and_neighbors_without_rendering(cx: &mut TestAppContext) {
        let prepared = Rc::new(RefCell::new(Vec::new()));
        let policy = PaginatorGroupPolicy::new(PaginatorWidthPolicy::pixels(px(100.0)), PaginatorSizing::pixels(px(100.0)), px(0.0)).with_gap(px(0.0)).flush_edges();
        let content = PaginatorContent::new(|_, _, _, _| panic!("retaining a range must not render offscreen children")).on_retain({
            let prepared = prepared.clone();
            move |range, _, _| prepared.borrow_mut().extend(range)
        });
        let children = (0..12).map(|_| PaginatorChild::new());
        let paginator = cx.new(|_| {
            let mut paginator = Paginator::new("prefetch-test");
            paginator.data = Rc::new(PaginatorData::new([PaginatorGroup::new(policy, children)], content));
            paginator
        });
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let page = PaginatorPage { reported_visible_page: None, child_offset: 4, direction: AssignmentDirection::Forward, prefetched: None, forced_page: None };
            let mut element = PaginatorElement::new("prefetch-test".into(), paginator.downgrade(), paginator.read(cx), page, px(16.0), Rc::default());
            element.widths = Rc::new(vec![Pixels::ZERO; element.data.children.len()].into());
            let range = element.retained_range(VisiblePage { first_child: 4, last_child: 7 }, Bounds::new(point(px(0.0), px(0.0)), size(px(200.0), px(200.0))));
            element.data.content.retain(range, Some(window), cx);
        });
        assert_eq!(*prepared.borrow(), (0..12).collect::<Vec<_>>());
    }
}
