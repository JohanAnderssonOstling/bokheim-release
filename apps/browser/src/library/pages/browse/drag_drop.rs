//! Shared folder drag sources, destinations and previews.

use ui_text::text;

use std::any::Any;
use std::path::PathBuf;
use std::rc::Rc;

#[cfg(target_arch = "wasm32")]
use gpui::ExternalFiles;
use gpui::prelude::*;
use gpui::{App, ApplicationDrag, ExternalDragPayload, ExternalPaths, Pixels, Point, SharedString, WeakEntity, WindowId};
use library_model::{BookCardRow, BookSource, DirId};
use ui_components as components;
use uuid::Uuid;

use super::events::{BrowseEvent, BrowseEvents};
use super::folder_actions::{FolderTargets, describe, targets_from_items};
use super::listing::{BrowseItem, BrowseItems, resolve_items};
use crate::library::services::LibraryContext;
use crate::library::widgets::{Paginator, PaginatorDragPreview, PaginatorState};

/// A drop into a folder, regardless of where the drag began.
#[derive(Clone)]
pub(super) enum FolderDrop {
    Files(Vec<PathBuf>),
    #[cfg(target_arch = "wasm32")]
    BrowserFiles(ExternalFiles),
    Items(LibraryDrag),
    Catalog(Vec<BookCardRow>),
}

/// Catalog entries import into the destination instead of moving a placement.
#[derive(Clone)]
pub(super) enum BrowseDrag {
    Library(LibraryDrag),
    Catalog(Vec<BookCardRow>),
}

/// Library identity accompanies folder IDs when a drag crosses windows.
#[derive(Clone)]
pub(super) struct LibraryDrag {
    pub library_id: Uuid,
    pub targets: FolderTargets,
}

impl LibraryDrag {
    pub(super) fn accepts(&self, library_id: Uuid, destination: DirId) -> bool {
        if self.targets.is_empty() || self.targets.folders.contains(&library_model::ROOT_DIR_ID) {
            return false;
        }
        if self.library_id == library_id {
            return self.targets.accepts(destination);
        }
        cfg!(not(target_arch = "wasm32"))
    }
}

/// Adapts GPUI's typed drag payloads to the folder's shared drop behavior.
trait FolderDrag: 'static {
    fn accepts(&self, library_id: Uuid, destination: DirId) -> bool;
    fn contents(&self) -> FolderDrop;
}

impl FolderDrag for BrowseDrag {
    fn accepts(&self, library_id: Uuid, destination: DirId) -> bool {
        match self {
            Self::Library(drag) => drag.accepts(library_id, destination),
            Self::Catalog(books) => !books.is_empty() && books.iter().all(|book| importable_source(book.source)),
        }
    }

    fn contents(&self) -> FolderDrop {
        match self {
            Self::Library(drag) => FolderDrop::Items(drag.clone()),
            Self::Catalog(books) => FolderDrop::Catalog(books.clone()),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl FolderDrag for ExternalFiles {
    fn accepts(&self, _: Uuid, _: DirId) -> bool {
        true
    }
    fn contents(&self) -> FolderDrop {
        FolderDrop::BrowserFiles(self.clone())
    }
}

impl FolderDrag for ExternalPaths {
    fn accepts(&self, _: Uuid, _: DirId) -> bool {
        true
    }

    fn contents(&self) -> FolderDrop {
        FolderDrop::Files(self.paths().to_vec())
    }
}

fn accepts_drop(dragged: &dyn Any, library_id: Uuid, destination: DirId) -> bool {
    #[cfg(target_arch = "wasm32")]
    if dragged.is::<ExternalFiles>() {
        return true;
    }
    if let Some(targets) = dragged.downcast_ref::<BrowseDrag>() { targets.accepts(library_id, destination) } else { dragged.downcast_ref::<ExternalPaths>().is_some_and(|paths| paths.accepts(library_id, destination)) }
}

/// Registers the same hint and event handling for either GPUI payload type.
fn bind_folder_drop<T: FolderDrag, E: InteractiveElement>(element: E, library_id: Uuid, destination: DirId, name: SharedString, events: BrowseEvents) -> E {
    let hint_name = name.clone();
    element
        // Nested targets are drawn after their parent, so the innermost
        // target has the last word about where the drag would land.
        .drag_over::<T>(move |style, dragged, window, cx| {
            cx.set_global(DropHint(Some(Hint { window: window.window_handle().window_id(), library_id, destination, name: hint_name.clone(), valid: dragged.accepts(library_id, destination) })));
            style
        })
        .on_drop::<T>(move |dragged, window, cx| events(BrowseEvent::DropOnto(destination, name.clone(), dragged.contents()), window, cx))
}

/// Query pages import cross-library items into root, and also accept external files.
pub(super) fn import_drop_target<E: InteractiveElement>(element: E, library_id: Uuid, destination: DirId, name: SharedString, events: BrowseEvents) -> E {
    #[cfg(target_arch = "wasm32")]
    let element = bind_folder_drop::<ExternalFiles, _>(element, library_id, destination, name.clone(), events.clone());
    let element = bind_folder_drop::<BrowseDrag, _>(element, library_id, destination, name.clone(), events.clone());
    bind_folder_drop::<ExternalPaths, _>(element, library_id, destination, name, events).can_drop(move |dragged, _, _| {
        #[cfg(target_arch = "wasm32")]
        if dragged.is::<ExternalFiles>() {
            return true;
        }
        dragged.is::<ExternalPaths>()
            || dragged.downcast_ref::<BrowseDrag>().is_some_and(|drag| match drag {
                BrowseDrag::Library(items) => items.library_id != library_id && items.accepts(library_id, destination),
                BrowseDrag::Catalog(_) => drag.accepts(library_id, destination),
            })
    })
}

/// Chips, breadcrumbs and open space all accept files to import or library
/// items to move/copy, with the same destination and highlight behavior.
pub(super) fn folder_drop_target<E: ParentElement + InteractiveElement + Styled>(element: E, library_id: Uuid, destination: DirId, name: SharedString, highlight: bool, events: BrowseEvents, theme: components::BrowserTheme) -> E {
    #[cfg(target_arch = "wasm32")]
    let element = bind_folder_drop::<ExternalFiles, _>(element, library_id, destination, name.clone(), events.clone());
    let element = bind_folder_drop::<BrowseDrag, _>(element, library_id, destination, name.clone(), events.clone());
    let element = bind_folder_drop::<ExternalPaths, _>(element, library_id, destination, name, events).can_drop(move |dragged, _, _| accepts_drop(dragged, library_id, destination));
    // Draw the outline last, after nested targets have reported their hint.
    if highlight { element.relative().child(components::drop_highlight::<BrowseDrag>(move |cx| lands_in(library_id, destination, cx), theme)) } else { element }
}

/// Whether the drag under way would land in `destination`, and be taken.
fn lands_in(library_id: Uuid, destination: DirId, cx: &App) -> bool {
    cx.try_global::<DropHint>().and_then(|hint| hint.0.as_ref()).is_some_and(|hint| hint.library_id == library_id && hint.destination == destination && hint.valid)
}

/// Where the drag under way would land, as the innermost folder under the
/// pointer reported it, and whether it would take the drop there. Targets set
/// it while they are drawn with the drag over them; the drag preview takes it
/// as it draws itself, so it names nothing once the pointer leaves every
/// folder.
#[derive(Default)]
struct DropHint(Option<Hint>);

struct Hint {
    window: WindowId,
    library_id: Uuid,
    destination: DirId,
    name: SharedString,
    valid: bool,
}

impl gpui::Global for DropHint {}

/// The preview that follows the pointer during a drag.
///
/// Measured appearances retain the source items' layout and dimensions.
struct DragPreview {
    snapshot: PaginatorDragPreview,
    label: SharedString,
    /// Where inside the dragged element the drag began. GPUI paints this view
    /// at `pointer - cursor_offset`; the small nudge keeps the ghost clear of
    /// the pointer while it is being carried.
    grab: Point<Pixels>,
}

impl gpui::Render for DragPreview {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let theme = components::browser_theme(cx);
        let snapshot = self.snapshot.render(window, cx).into_any_element();
        let preview = components::browse_drag_overlay(self.grab, snapshot, cx);
        let hint = cx.default_global::<DropHint>().0.take().filter(|hint| hint.window == window.window_handle().window_id());
        // Says where the drop would go, or that it would go nowhere; a drop it
        // cannot make also fades what is being carried.
        let caption = hint.as_ref().map(|hint| components::drag_preview(SharedString::from(if hint.valid { format!("{} → {}", self.label, hint.name) } else { format!(text!(browse::can_t_drop_in), hint.name) }), theme));
        preview.children(caption)
    }
}

/// Lets an element resolve its current payload and preview when picked up.
pub(super) fn folder_drag_source<E: StatefulInteractiveElement>(element: E, source: DragSource) -> E {
    element
        .on_drag_with(move |grab, _, cx| {
            let (targets, snapshot) = source.resolve(cx)?;
            let label = SharedString::from(match &targets {
                BrowseDrag::Library(drag) => describe(&drag.targets),
                BrowseDrag::Catalog(books) => {
                    if books.len() == 1 {
                        text!(browse::one_book).to_owned()
                    } else {
                        format!(text!(browse::book_count), books.len())
                    }
                }
            });
            cx.set_global(DropHint(None));
            Some((targets, cx.new(|_| DragPreview { snapshot, label, grab })))
        })
        .external_drag_payload::<BrowseDrag>(|_, _, _| Some(ExternalDragPayload::Application(ApplicationDrag::new())))
}

/// The dragged identity and result snapshot; selection is read when picked up.
#[derive(Clone)]
pub(super) struct DragSource {
    owner: WeakEntity<Paginator>,
    id: SharedString,
    items: Rc<BrowseItems>,
    ui: LibraryContext,
}

impl DragSource {
    pub(super) fn new(state: &PaginatorState, id: SharedString, items: Rc<BrowseItems>, ui: LibraryContext) -> Option<Self> {
        Some(Self { owner: state.owner.clone()?, id, items, ui })
    }

    fn resolve(&self, cx: &App) -> Option<(BrowseDrag, PaginatorDragPreview)> {
        if self.ui.files_busy() {
            return None;
        }
        let owner = self.owner.upgrade()?;
        let state = owner.read(cx).drag_state();
        let snapshot = state.drag_preview(&self.id)?;
        let targets = drag_targets(&resolve_items(&state.target_ids(&self.id), &self.items), self.items.source(), *self.ui.backend().id())?;
        Some((targets, snapshot))
    }
}

/// Existing placements can move; a complete selection of downloadable catalog
/// books imports into the destination instead.
fn drag_targets(items: &[BrowseItem], source: Option<DirId>, library_id: Uuid) -> Option<BrowseDrag> {
    let books = items.iter().filter_map(BrowseItem::book).filter(|book| importable_source(book.source)).cloned().collect::<Vec<_>>();
    if !books.is_empty() {
        return (books.len() == items.len()).then_some(BrowseDrag::Catalog(books));
    }
    if items.iter().filter_map(BrowseItem::book).any(|book| book.library_file().is_none()) {
        return None;
    }
    let items = items.iter().filter(|item| source.is_some() || matches!(item, BrowseItem::Book(_)));
    let mut targets = targets_from_items(items, source.unwrap_or(library_model::ROOT_DIR_ID))?;
    if source.is_none() {
        targets.source = None;
    }
    Some(BrowseDrag::Library(LibraryDrag { library_id, targets }))
}

fn importable_source(source: BookSource) -> bool {
    matches!(source, BookSource::Catalog { .. } | BookSource::ExternalCatalog { downloadable: true, .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_drags_accept_library_destinations_and_exclude_books_without_downloads() {
        use content_address::BookId;
        use library_model::{CardKey, LibraryFileTypeFilter, ROOT_DIR_ID};

        let book = |source| BookCardRow {
            source,
            title: "Catalog book".into(),
            subtitle: None,
            author: "Writer".into(),
            progress: 0.0,
            downloaded: false,
            no_cover: false,
            format_category: LibraryFileTypeFilter::Book,
            format: None,
            size_bytes: None,
            audiobook_duration_ms: None,
            added_at: 0,
            source_directory: None,
        };
        let library = Uuid::from_u128(1);
        let folder = Uuid::from_u128(2);
        let entry = CardKey([7; 32]);
        for source in [BookSource::Catalog { book_id: BookId::from_bytes([4; 32]) }, BookSource::ExternalCatalog { entry, downloadable: true }] {
            let drag = BrowseDrag::Catalog(vec![book(source)]);
            assert!(drag.accepts(library, ROOT_DIR_ID));
            assert!(drag.accepts(library, folder));
            let FolderDrop::Catalog(books) = drag.contents() else { panic!("catalog books must bypass placement choices") };
            assert_eq!(books[0].source, source);
        }
        assert!(!BrowseDrag::Catalog(Vec::new()).accepts(library, ROOT_DIR_ID));
        for source in [BookSource::Library { book_id: BookId::from_bytes([4; 32]) }, BookSource::ExternalCatalog { entry, downloadable: false }] {
            assert!(!BrowseDrag::Catalog(vec![book(source)]).accepts(library, ROOT_DIR_ID));
        }
    }

    #[test]
    fn book_identity_drag_accepts_folders_in_same_or_other_library() {
        let library_id = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let drag = LibraryDrag { library_id, targets: FolderTargets { books: vec![content_address::BookId::from_bytes([1; 32])], ..Default::default() } };
        assert!(drag.accepts(library_id, library_model::ROOT_DIR_ID));
        assert_eq!(drag.accepts(other, library_model::ROOT_DIR_ID), cfg!(not(target_arch = "wasm32")));
    }

    #[test]
    fn cross_library_drag_rejects_empty_selections_and_library_roots() {
        let library_id = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let mut drag = LibraryDrag { library_id, targets: FolderTargets::default() };
        assert!(!drag.accepts(other, library_model::ROOT_DIR_ID));
        drag.targets.folders.push(library_model::ROOT_DIR_ID);
        assert!(!drag.accepts(other, library_model::ROOT_DIR_ID));
    }

    #[test]
    fn cross_library_drag_accepts_identical_folder_ids_without_local_no_op_checks() {
        let library_id = Uuid::from_u128(1);
        let other_library_id = Uuid::from_u128(2);
        let source = Uuid::from_u128(3);
        let destination = Uuid::from_u128(4);
        let drag = LibraryDrag { library_id, targets: FolderTargets { source: Some(source), books: vec![content_address::BookId::from_bytes([1; 32])], ..Default::default() } };
        assert!(drag.accepts(library_id, destination));
        assert_eq!(drag.accepts(other_library_id, destination), cfg!(not(target_arch = "wasm32")));
        assert_eq!(drag.accepts(other_library_id, source), cfg!(not(target_arch = "wasm32")));
        assert!(!drag.accepts(library_id, source));
    }
}
