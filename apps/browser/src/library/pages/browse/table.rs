//! The shared browse listing presented through gpui-component's virtual table.
use std::{collections::HashMap, ops::Range};

use content_address::BookId;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FocusHandle, IntoElement, MouseButton, Pixels, Point, Render, Size as GpuiSize, Subscription, Window, div, point, px};
use gpui_component::Size;
use gpui_component::table::{Column, ColumnSort, TableDelegate, TableState};
use library_model::{BrowseBookSort, BrowseChipSort, BrowseLocation, FINISHED_PROGRESS_THRESHOLD};
use ui_components as components;
use ui_text::text;

use super::{
    controls::BrowseOptionsEvent,
    events::{BrowseEvent, BrowseEvents},
    input::BrowseInput,
    listing::{BrowseItem, BrowseKind},
    navigator::{BrowseNavigator, Loaded},
    selection::BrowseSelection,
};
use crate::NavigationKey;
use crate::library::services::{LibraryContext, LibraryFileActionsChanged};
use crate::ui::format_storage_bytes;

const TABLE_SCROLLBAR_GUTTER: f32 = 16.0;

use components::BrowseTableColumn as Field;

trait FieldPresentation {
    fn label(self) -> &'static str;
    fn text(self, item: &BrowseItem) -> String;
    fn sorts(self) -> Option<(BrowseBookSort, BrowseBookSort)>;
}

impl FieldPresentation for Field {
    fn label(self) -> &'static str {
        match self {
            Self::Select => "",
            Self::Title => text!(browse::book_title),
            Self::Author => text!(browse::author),
            Self::Format => text!(browse::format),
            Self::Size => text!(browse::file_size),
            Self::Progress => text!(browse::read),
            Self::Downloaded => text!(browse::downloaded),
        }
    }
    fn text(self, item: &BrowseItem) -> String {
        match (self, item) {
            (Self::Author, BrowseItem::Book(book)) => book.author.clone(),
            (Self::Format, BrowseItem::Book(book)) => book.format.map(|format| format.canonical_extension().to_uppercase()).unwrap_or_else(|| components::library_file_type_label(book.format_category).into()),
            (Self::Size, BrowseItem::Book(book)) => book.size_bytes.map(format_storage_bytes).unwrap_or_else(|| "—".into()),
            (Self::Size, BrowseItem::Child { row, .. }) if row.id.folder().is_some() => row.size_bytes.map(format_storage_bytes).unwrap_or_else(|| "—".into()),
            (Self::Progress, BrowseItem::Book(book)) if book.progress >= FINISHED_PROGRESS_THRESHOLD => "100%".into(),
            (Self::Progress, BrowseItem::Book(book)) => format!("{}%", book.progress.round() as u32),
            _ => String::new(),
        }
    }

    fn sorts(self) -> Option<(BrowseBookSort, BrowseBookSort)> {
        use BrowseBookSort::*;
        Some(match self {
            Self::Select | Self::Format | Self::Downloaded => return None,
            Self::Title => (Alphabetical, TitleDescending),
            Self::Author => (Author, AuthorDescending),
            Self::Size => (Size, SizeDescending),
            Self::Progress => (Progress, ProgressDescending),
        })
    }
}

pub(super) struct BookTableView {
    table: Entity<TableState<BookTable>>,
    ui: LibraryContext,
    focus: FocusHandle,
    download_subscriptions: HashMap<BookId, Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl BookTableView {
    pub(super) fn new(navigator: Entity<BrowseNavigator>, selection: Entity<BrowseSelection>, events: BrowseEvents, ui: LibraryContext, focus: FocusHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| {
            let delegate = BookTable { navigator: navigator.clone(), selection: selection.clone(), events, columns: Vec::new(), books_only: false };
            TableState::new(delegate, window, cx).with_focus_handle(focus.clone()).loop_selection(false).col_resizable(false).col_movable(false)
        });
        let updates = ui.updates();
        let subscriptions = vec![
            cx.observe(&table, |_, _, cx| cx.notify()),
            cx.subscribe(&updates, |view, _, _: &LibraryFileActionsChanged, cx| view.table.update(cx, |_, cx| cx.notify())),
            cx.observe(&navigator, |view, _, cx| view.table.update(cx, |_, cx| cx.notify())),
            cx.observe(&selection, |view, _, cx| view.table.update(cx, |_, cx| cx.notify())),
            cx.subscribe(&navigator, |view, _, loaded: &Loaded, cx| {
                view.table.update(cx, |table, cx| {
                    if loaded.left.is_some() || !loaded.refresh {
                        table.clear_selection(cx);
                        table.scroll_to_row(0, cx);
                    }
                    table.refresh(cx);
                    cx.notify();
                });
            }),
        ];
        Self { table, ui, focus, download_subscriptions: HashMap::new(), _subscriptions: subscriptions }
    }

    pub(super) fn configure(&mut self, books_only: bool, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            if table.delegate().books_only != books_only {
                table.delegate_mut().books_only = books_only;
                table.clear_selection(cx);
                table.scroll_to_row(0, cx);
                table.refresh(cx);
            }
        });
    }
}

impl BrowseInput for BookTableView {
    fn cursor_item(&self, cx: &App) -> Option<BrowseItem> {
        let table = self.table.read(cx);
        table.selected_row().and_then(|index| table.delegate().item(index, cx))
    }

    fn handle_key(&mut self, key: NavigationKey, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if key == NavigationKey::Activate
            && self.focus.is_focused(window)
            && let Some(item) = self.cursor_item(cx)
        {
            activate(item, self.table.read(cx).delegate().events.clone(), point(window.viewport_size().width / 2.0, window.viewport_size().height / 2.0), window, cx);
            return true;
        }
        false
    }
}

impl Render for BookTableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        components::pane(cx.entity(), Self::render_pane)
    }
}

impl BookTableView {
    fn render_pane(&mut self, size: GpuiSize<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let rem = f32::from(window.rem_size());
        let width = (size.width - px(components::CONTENT_INSET * 2.0)).max(px(0.0));
        self.table.update(cx, |table, cx| {
            if table.delegate_mut().fit(width, rem, cx) {
                table.refresh(cx);
            }
        });
        let table = self.table.read(cx);
        let visible = table.visible_range().rows().clone();
        let author_inline = !table.delegate().has_field(Field::Author);
        let size_inline = !table.delegate().has_field(Field::Size);
        let books = visible.filter_map(|index| table.delegate().item(index, cx)?.book().and_then(|book| book.library_file())).collect::<Vec<_>>();
        self.download_subscriptions.retain(|id, _| books.contains(id));
        for book in books {
            self.download_subscriptions.entry(book).or_insert_with(|| self.ui.subscribe_download(book, cx, |view, _, cx| view.table.update(cx, |_, cx| cx.notify())));
        }
        components::browse_table_viewport().child(components::browse_table(&self.table, author_inline, size_inline, window)).into_any_element()
    }
}

pub(super) struct BookTable {
    navigator: Entity<BrowseNavigator>,
    selection: Entity<BrowseSelection>,
    events: BrowseEvents,
    columns: Vec<(Field, Column)>,
    books_only: bool,
}

impl BookTable {
    fn has_field(&self, field: Field) -> bool {
        self.columns.iter().any(|(found, _)| *found == field)
    }

    fn child_count(&self, cx: &App) -> usize {
        if self.books_only { 0 } else { self.navigator.read(cx).listing.child_count() }
    }

    fn item(&self, index: usize, cx: &App) -> Option<BrowseItem> {
        let listing = &self.navigator.read(cx).listing;
        listing.items.at(index + if self.books_only { listing.book_start } else { 0 })
    }

    fn select_loaded(&self, cx: &mut Context<TableState<Self>>) {
        let ids = self.navigator.read(cx).listing.keys(self.books_only).collect();
        self.selection.update(cx, |selection, cx| selection.update_table_selection(|selected| *selected = ids, cx));
    }

    fn fit(&mut self, width: Pixels, rem: f32, cx: &App) -> bool {
        let width = (f32::from(width) - TABLE_SCROLLBAR_GUTTER).max(0.0);
        let catalog = self.navigator.read(cx).kind == BrowseKind::Catalog;
        // Fixed layouts use the pane width and scale with the interface font.
        let fields: &[Field] = if width >= rem * 56.0 {
            &[Field::Select, Field::Title, Field::Author, Field::Format, Field::Size, Field::Progress, Field::Downloaded]
        } else if width >= rem * 40.0 {
            &[Field::Select, Field::Title, Field::Format, Field::Size, Field::Downloaded]
        } else {
            &[Field::Select, Field::Title, Field::Downloaded]
        };
        let fields = fields.iter().copied().filter(|field| !catalog || !matches!(field, Field::Progress | Field::Downloaded));
        let title_width = (width - fields.clone().map(|field| field.width(rem)).sum::<f32>()).max(1.0);
        let selected_sort = self.navigator.read(cx).options.book_sort;
        let selected_chip_sort = self.navigator.read(cx).options.chip_sort;
        let has_headings = self.child_count(cx) > 0;
        let chip_sorts = &self.navigator.read(cx).listing.controls.collection_sorts;
        let active_sort = |sort| selected_sort == sort && (!has_headings || BrowseChipSort::for_book_sort(sort).filter(|sort| chip_sorts.contains(sort)).is_none_or(|sort| sort == selected_chip_sort));
        let offered = &self.navigator.read(cx).listing.controls.book_sorts;
        let columns = fields
            .map(|field| {
                let mut column = field.column(field.label(), title_width, rem);
                if let Some((ascending, descending)) = field.sorts().filter(|(a, _)| offered.contains(a)) {
                    column = column.sort(if active_sort(ascending) {
                        ColumnSort::Ascending
                    } else if active_sort(descending) {
                        ColumnSort::Descending
                    } else {
                        ColumnSort::Default
                    });
                }
                (field, column)
            })
            .collect::<Vec<_>>();
        let changed = self.columns.len() != columns.len() || self.columns.iter().zip(&columns).any(|((a_field, a), (b_field, b))| a_field != b_field || (a.width - b.width).abs() > px(0.5) || a.sort != b.sort);
        self.columns = columns;
        changed
    }
}

impl TableDelegate for BookTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }
    fn rows_count(&self, cx: &App) -> usize {
        let listing = &self.navigator.read(cx).listing;
        self.child_count(cx) + listing.book_count()
    }
    fn column(&self, index: usize, _: &App) -> Column {
        self.columns[index].1.clone()
    }

    fn perform_sort(&mut self, index: usize, direction: ColumnSort, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let Some((ascending, descending)) = self.columns[index].0.sorts() else { return };
        let sort = if direction == ColumnSort::Descending { descending } else { ascending };
        let navigator = self.navigator.clone();
        // The navigator publishes the sorted result to every renderer.
        cx.defer(move |cx| {
            navigator.update(cx, |navigator, cx| navigator.select_option(BrowseOptionsEvent::SelectTableSort(sort), cx));
        });
    }

    fn visible_rows_changed(&mut self, _: Range<usize>, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        // The wrapper reads the range to observe visible books and request missing data.
        cx.notify();
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        // The browse page owns its loading, error, and empty states.
        div()
    }

    fn render_th(&mut self, index: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        if self.columns[index].0 == Field::Select {
            let navigator = self.navigator.read(cx);
            let selection = self.selection.read(cx);
            let (total, selected) = navigator.listing.keys(self.books_only).fold((0, 0), |(total, selected), key| (total + 1, selected + usize::from(selection.contains(key))));
            let checked = total > 0 && selected == total;
            components::selection_checkbox("table-select-loaded", text!(browse::select_loaded_items), checked)
                .indeterminate(!checked && selected > 0)
                .on_click(cx.listener(|table, checked, _, cx| {
                    cx.stop_propagation();
                    if *checked {
                        table.delegate_mut().select_loaded(cx);
                    } else {
                        table.delegate().selection.update(cx, |selection, cx| selection.clear(cx));
                    }
                    cx.notify();
                }))
                .into_any_element()
        } else {
            components::browse_table_heading(self.columns[index].0.label()).into_any_element()
        }
    }

    fn render_tr(&mut self, index: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> gpui::Stateful<gpui::Div> {
        let row = div().id(("book-table-row", index)).relative();
        let Some(item) = self.item(index, cx) else { return row };
        let theme = components::browser_theme(cx);
        let selected = self.selection.read(cx).contains(item.key());
        let events = self.events.clone();
        let menu_item = item.clone();
        let hold_events = events.clone();
        let hold_item = item.clone();
        let open_events = events.clone();
        components::browse_table_row(row, selected, theme)
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                events(BrowseEvent::ItemMenu(menu_item.clone(), event.position), window, cx);
                cx.stop_propagation();
            })
            .on_long_press(move |event, window, cx| {
                hold_events(BrowseEvent::ItemMenu(hold_item.clone(), event.position), window, cx);
                cx.stop_propagation();
            })
            .on_click(move |event, window, cx| {
                activate(item.clone(), open_events.clone(), event.position(), window, cx);
                cx.stop_propagation();
            })
    }

    fn render_td(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(item) = self.item(row, cx) else { return div().into_any_element() };
        let field = self.columns[column].0;
        let theme = components::browser_theme(cx).for_selection(self.selection.read(cx).contains(item.key()));
        let label: &str = match &item {
            BrowseItem::Book(book) => &book.title,
            BrowseItem::Child { row, .. } => components::browse_location_label(row.id, &row.name),
        };
        if field == Field::Select {
            let id = item.key();
            return components::selection_checkbox(("table-select", row), format!(text!(browse::select_item), name = label), self.selection.read(cx).contains(id))
                .on_click(cx.listener(move |table, checked, _, cx| {
                    cx.stop_propagation();
                    table.delegate().selection.update(cx, |selection, cx| selection.update_table_selection(|ids| if *checked { ids.insert(id) } else { ids.remove(&id) }, cx));
                    cx.notify();
                }))
                .into_any_element();
        }
        if field == Field::Downloaded {
            return match &item {
                BrowseItem::Book(card) => crate::library::operations::BookCommands::download_checkbox(&self.navigator.read(cx).listing.commands().ui, card, cx),
                BrowseItem::Child { row, .. } => self.navigator.read(cx).listing.commands().ui.browse_download_checkbox(row, self.navigator.read(cx).child_query(row.id), cx),
            };
        }
        if field == Field::Title {
            let padding = Size::Small.table_cell_padding();
            let width = (self.columns[column].1.width - padding.left - padding.right).max(px(1.0));
            let content = match &item {
                BrowseItem::Book(book) => {
                    components::ensure_text_fonts(&book.author, cx);
                    let author = (!self.has_field(Field::Author)).then(|| {
                        if self.has_field(Field::Format) {
                            book.author.clone()
                        } else {
                            let format = Field::Format.text(&item);
                            if book.author.trim().is_empty() { format } else { format!("{} · {format}", book.author) }
                        }
                    });
                    let size = (!self.has_field(Field::Size)).then(|| Field::Size.text(&item));
                    components::browse_table_title(components::book_card_intrinsic_title(book.title.clone(), book.subtitle.as_deref(), width, window, cx), author, size, theme)
                }
                BrowseItem::Child { row, .. } => {
                    let subtitle = if matches!(row.id, BrowseLocation::RemoteCatalog(_)) {
                        String::new()
                    } else if !self.has_field(Field::Size) && row.id.folder().is_some() {
                        format!(text!(browse::book_count_with_size), Field::Size.text(&item), count = row.book_count)
                    } else {
                        format!(text!(browse::book_count), row.book_count)
                    };
                    components::browse_table_folder(
                        self.navigator.read(cx).kind.child_icon(),
                        components::book_card_intrinsic_title(label.to_owned(), (!subtitle.is_empty()).then_some(subtitle.as_str()), (width - window.rem_size() - px(components::SPACE_SM)).max(px(1.0)), window, cx),
                        window,
                    )
                }
            };
            let events = self.events.clone();
            return components::browse_table_title_button(("table-title", row))
                .aria_label(label.to_owned())
                .child(content)
                .on_click(move |event, window, cx| {
                    activate(item.clone(), events.clone(), event.position(), window, cx);
                    cx.stop_propagation();
                })
                .into_any_element();
        }
        let value = field.text(&item);
        components::browse_table_cell(value, field == Field::Size, theme).into_any_element()
    }
}

fn activate(item: BrowseItem, events: BrowseEvents, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        events(
            match item {
                BrowseItem::Book(book) => BrowseEvent::OpenBook(book, position),
                BrowseItem::Child { row, .. } => BrowseEvent::OpenChild(row.id),
            },
            window,
            cx,
        )
    });
}
