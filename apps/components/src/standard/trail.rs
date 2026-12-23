//! Folding a trail of crumbs — a folder path, a subject path — to one line.
//!
//! Middle crumbs are folded whole into a single "…". Only when that is not
//! enough is the last crumb shortened with a trailing "…"; the first is never
//! folded or shortened.

use std::ops::Range;

use gpui::{AnyElement, App, AvailableSpace, Bounds, ContentMask, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Refineable, Style, StyleRefinement, Styled, Window, point, size};

/// A trail on one line, folded to the width its parent gives it in the same
/// frame it is drawn: every crumb is laid out, and once the trail's own width
/// is known, [`fold_trail`] decides which of them are shown.
///
/// Crumbs must not shrink (`flex_none`): their laid-out widths are what the
/// fold is measured with. Separators are drawn between shown crumbs; the
/// fold, made for the run it stands for, takes the place of that run.
pub struct FoldedTrail {
    id: ElementId,
    style: StyleRefinement,
    crumbs: Vec<AnyElement>,
    separators: Vec<AnyElement>,
    fold: Box<dyn Fn(Range<usize>) -> AnyElement>,
    keep_end: bool,
}

/// A trail of `crumbs`, with `separator` between them and `fold` for a run
/// folded away. Lays out as a flex row: give it a width, as with `w_full`.
pub fn folded_trail(id: impl Into<ElementId>, crumbs: Vec<AnyElement>, separator: impl Fn() -> AnyElement, fold: impl Fn(Range<usize>) -> AnyElement + 'static) -> FoldedTrail {
    let separators = (1..crumbs.len()).map(|_| separator()).collect();
    FoldedTrail { id: id.into(), style: StyleRefinement::default(), crumbs, separators, fold: Box::new(fold), keep_end: false }.flex().flex_row().items_center().min_w_0().overflow_hidden()
}

impl FoldedTrail {
    /// When even a fully shortened trail does not fit, clip the start rather
    /// than the end, so the last crumb stays in view.
    pub fn keep_end(mut self) -> Self {
        self.keep_end = true;
        self
    }

    fn crumbs_in_row(&self) -> usize {
        let count = self.crumbs.len();
        if count > 1 { count - 1 } else { count }
    }
}

impl Styled for FoldedTrail {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Element for FoldedTrail {
    type RequestLayoutState = Vec<LayoutId>;
    type PrepaintState = (Vec<Option<usize>>, Option<AnyElement>);

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, Self::RequestLayoutState) {
        // A last crumb that is not also the first is laid out on its own in
        // prepaint, where it can be shortened to the width that is left.
        let in_row = self.crumbs_in_row();
        let children = self.crumbs[..in_row].iter_mut().chain(self.separators.iter_mut()).map(|child| child.request_layout(window, cx)).collect::<Vec<_>>();
        let mut style = Style::default();
        style.refine(&self.style);
        (window.request_layout(style, children.iter().copied(), cx), children)
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, children: &mut Self::RequestLayoutState, window: &mut Window, cx: &mut App) -> Self::PrepaintState {
        let count = self.crumbs.len();
        let in_row = self.crumbs_in_row();
        let crumbs = children[..in_row].iter().map(|id| window.layout_bounds(*id)).collect::<Vec<_>>();
        let separators = children[in_row..].iter().map(|id| window.layout_bounds(*id)).collect::<Vec<_>>();
        let separator_width = separators.first().map_or(Pixels::ZERO, |separator| separator.size.width);
        let max_content = size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
        // The fold's width does not depend on the run it stands for. Measured
        // in a namespace of its own, so its ids are not the drawn fold's.
        let mut measured = (self.fold)(0..0);
        let fold_width = window.with_element_namespace("measure", |window| measured.layout_as_root(max_content, window, cx)).width;
        let mut last = (in_row < count).then(|| self.crumbs[in_row].layout_as_root(max_content, window, cx));
        let mut widths = crumbs.iter().map(|crumb| crumb.size.width).chain(last.map(|last| last.width)).collect::<Vec<_>>();
        let width = |widths: &[Pixels], folded: &Range<usize>| {
            let items = folded_trail_items(count, folded);
            let shown = items.clone().map(|item| item.map_or(fold_width, |index| widths[index])).sum::<Pixels>();
            shown + separator_width * items.count().saturating_sub(1) as f32
        };
        let folded = fold_trail(count, |folded| width(&widths, folded) <= bounds.size.width).unwrap_or(0..0);
        // What folding leaves over comes off the end of the last crumb.
        let overflow = width(&widths, &folded) - bounds.size.width;
        if let Some(natural) = last.filter(|_| overflow > Pixels::ZERO) {
            let shortened = self.crumbs[in_row].layout_as_root(size(AvailableSpace::Definite((natural.width - overflow).max(Pixels::ZERO)), AvailableSpace::MaxContent), window, cx);
            widths[in_row] = shortened.width;
            last = Some(shortened);
        }
        let shown_width = width(&widths, &folded);
        let mut x = if self.keep_end && shown_width > bounds.size.width { bounds.right() - shown_width } else { bounds.left() };
        let items = folded_trail_items(count, &folded).collect::<Vec<_>>();
        let mut fold = None;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (position, item) in items.iter().copied().enumerate() {
                if position > 0 {
                    let index = position - 1;
                    window.with_element_offset(point(x - separators[index].origin.x, Pixels::ZERO), |window| self.separators[index].prepaint(window, cx));
                    x += separator_width;
                }
                match item {
                    Some(index) if index == in_row => {
                        let height = last.map_or(Pixels::ZERO, |last| last.height);
                        self.crumbs[index].prepaint_at(point(x, bounds.top() + (bounds.size.height - height) / 2.0), window, cx);
                        x += widths[index];
                    }
                    Some(index) => {
                        window.with_element_offset(point(x - crumbs[index].origin.x, Pixels::ZERO), |window| self.crumbs[index].prepaint(window, cx));
                        x += widths[index];
                    }
                    None => {
                        let mut element = (self.fold)(folded.clone());
                        let laid_out = element.layout_as_root(size(AvailableSpace::MaxContent, AvailableSpace::MaxContent), window, cx);
                        element.prepaint_at(point(x, bounds.top() + (bounds.size.height - laid_out.height) / 2.0), window, cx);
                        fold = Some(element);
                        x += laid_out.width;
                    }
                }
            }
        });
        (items, fold)
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut Self::RequestLayoutState, (parts, fold): &mut Self::PrepaintState, window: &mut Window, cx: &mut App) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (position, item) in parts.iter().enumerate() {
                if position > 0 {
                    self.separators[position - 1].paint(window, cx);
                }
                match item {
                    Some(index) => self.crumbs[*index].paint(window, cx),
                    None => {
                        if let Some(fold) = fold {
                            fold.paint(window, cx);
                        }
                    }
                }
            }
        });
    }
}

impl IntoElement for FoldedTrail {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// The crumbs to fold so the trail fits, by `fits`: `None` when it fits whole.
///
/// Folding starts with the crumb nearest the middle and widens outwards,
/// alternating, so what is folded stays one run. The first and last crumbs
/// are never folded: one is where the trail starts, the other where it leads.
/// When even that does not fit, the widest fold is returned and the trail
/// shortens its last crumb.
pub fn fold_trail(count: usize, mut fits: impl FnMut(&Range<usize>) -> bool) -> Option<Range<usize>> {
    if count < 3 || fits(&(0..0)) {
        return None;
    }
    let middle = count - 2;
    let mut folded = 0..0;
    for taken in 1..=middle {
        let start = 1 + (middle - taken) / 2;
        folded = start..start + taken;
        if fits(&folded) {
            break;
        }
    }
    Some(folded)
}

/// What a folded trail shows, in order: each crumb by its index, and the
/// folded run, wherever it is, as one `None`.
pub fn folded_trail_items(count: usize, folded: &Range<usize>) -> impl Iterator<Item = Option<usize>> + Clone + '_ {
    (0..count).filter_map(move |index| if folded.contains(&index) { (index == folded.start).then_some(None) } else { Some(Some(index)) })
}
