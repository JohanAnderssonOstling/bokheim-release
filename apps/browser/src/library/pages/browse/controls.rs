use gpui_component::Selectable;
use ui_text::text;

use gpui::{Anchor, AnyElement, Context, Entity, IntoElement};
use gpui_component::menu::{DropdownMenu as _, PopupMenu};
use gpui_component::{Icon, IconName};
use ui_components as components;

use super::navigator::BrowseNavigator;

use library_model::{BrowseBookSort, BrowseChipSort, BrowseLocation, LibraryBrowseQuery, LibraryFileTypeFilter, LibraryFormatCount, LibraryLanguageCount};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowseOptions {
    pub(crate) search: String,
    pub(super) formats: Vec<LibraryFileTypeFilter>,
    pub(super) chip_sort: BrowseChipSort,
    pub(super) book_sort: BrowseBookSort,
    pub(super) languages: Vec<String>,
    pub(super) hide_finished: bool,
    pub(super) downloaded_only: bool,
    /// The catalog grouped by author rather than by subject.
    pub(super) by_author: bool,
}

impl BrowseOptions {
    pub(crate) fn for_controls(controls: &BrowseControls) -> Self {
        Self {
            search: String::new(),
            formats: Vec::new(),
            chip_sort: controls.collection_sorts.first().copied().unwrap_or_default(),
            book_sort: controls.book_sorts.first().copied().unwrap_or_default(),
            languages: Vec::new(),
            hide_finished: false,
            downloaded_only: false,
            by_author: false,
        }
    }

    pub(crate) fn backend_query(&self, location: BrowseLocation, include_search: bool) -> LibraryBrowseQuery {
        LibraryBrowseQuery {
            location,
            search: if include_search { self.search.clone() } else { String::new() },
            file_types: self.formats.clone(),
            chip_sort: self.chip_sort,
            book_sort: self.book_sort,
            languages: super::languages::query_codes(&self.languages),
            hide_finished: self.hide_finished,
            downloaded_only: self.downloaded_only,
        }
    }

    /// Applies a choice from the sort and filter controls, reporting whether
    /// it changed anything. A choice the controls do not offer is ignored.
    pub(crate) fn apply(&mut self, event: BrowseOptionsEvent, controls: &BrowseControls) -> bool {
        match event {
            BrowseOptionsEvent::SelectChipSort(sort) => controls.collection_menu_sorts().any(|offered| offered == sort) && std::mem::replace(&mut self.chip_sort, sort) != sort,
            BrowseOptionsEvent::SelectBookSort(sort) => controls.book_menu_sorts().any(|offered| offered == sort) && std::mem::replace(&mut self.book_sort, sort) != sort,
            BrowseOptionsEvent::SelectTableSort(sort) => {
                if !controls.book_sorts.contains(&sort) {
                    return false;
                }
                let mut changed = std::mem::replace(&mut self.book_sort, sort) != sort;
                if let Some(chip_sort) = BrowseChipSort::for_book_sort(sort).filter(|sort| controls.collection_sorts.contains(sort)) {
                    changed |= std::mem::replace(&mut self.chip_sort, chip_sort) != chip_sort;
                }
                changed
            }
            BrowseOptionsEvent::ToggleFormat(format) => toggle(&mut self.formats, format, &controls.formats),
            BrowseOptionsEvent::ToggleLanguage(language) => toggle(&mut self.languages, language, &controls.languages),
            BrowseOptionsEvent::ToggleHideFinished => {
                if !controls.hide_finished {
                    return false;
                }
                self.hide_finished = !self.hide_finished;
                true
            }
            BrowseOptionsEvent::ToggleDownloaded => {
                if !controls.downloaded {
                    return false;
                }
                self.downloaded_only = !self.downloaded_only;
                true
            }
            BrowseOptionsEvent::ShowByAuthor(by_author) => controls.groupings && std::mem::replace(&mut self.by_author, by_author) != by_author,
            // Grouping also changes the root: the navigator opens that page.
        }
    }

    /// Whether a filter is narrowing the books. The search is not one: it has
    /// its own button. Nor is the grouping, which chooses what the page is, or
    /// a sort, which orders the books without hiding any.
    fn is_filtered(&self) -> bool {
        !self.formats.is_empty() || self.hide_finished || self.downloaded_only
    }
}

/// Toggles `choice` in `selected`, or clears `selected` for `None`, the "any"
/// row. Reports whether anything changed.
fn toggle<T: PartialEq>(selected: &mut Vec<T>, choice: Option<T>, offered: &[Facet<T>]) -> bool {
    let Some(choice) = choice else {
        let changed = !selected.is_empty();
        selected.clear();
        return changed;
    };
    if !offered.iter().any(|facet| facet.value == choice) {
        return false;
    }
    match selected.iter().position(|item| *item == choice) {
        Some(index) => {
            selected.remove(index);
        }
        None => selected.push(choice),
    }
    true
}

/// A filter choice. `None` is the "any" row, which clears the filter.
#[derive(Clone)]
pub(crate) enum BrowseOptionsEvent {
    SelectChipSort(BrowseChipSort),
    SelectBookSort(BrowseBookSort),
    SelectTableSort(BrowseBookSort),
    ToggleFormat(Option<LibraryFileTypeFilter>),
    ToggleLanguage(Option<String>),
    ToggleHideFinished,
    ToggleDownloaded,
    /// The catalog by author (`true`) or by subject.
    ShowByAuthor(bool),
}

/// One value a filter offers, and how many books in the listing have it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Facet<T> {
    value: T,
    label: String,
    count: u32,
}

/// A filter is worth offering only where it would narrow the listing: it has
/// more than one value, or a value no book here has.
fn offered<T>(facets: Vec<Facet<T>>) -> Vec<Facet<T>> {
    if facets.len() > 1 || facets.iter().any(|facet| facet.count == 0) { facets } else { Vec::new() }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BrowseControls {
    /// Offers to hide finished books; catalog books have no reading history.
    pub(crate) hide_finished: bool,
    pub(crate) downloaded: bool,
    /// The catalog offers to group its books by subject or by author.
    pub(crate) groupings: bool,
    /// Supported ordering, including the additional table-column directions.
    pub(crate) collection_sorts: Vec<BrowseChipSort>,
    pub(crate) book_sorts: Vec<BrowseBookSort>,
    formats: Vec<Facet<LibraryFileTypeFilter>>,
    languages: Vec<Facet<String>>,
}

impl BrowseControls {
    /// Menu choices stay independent of the ordering supported by table columns.
    fn book_menu_sorts(&self) -> impl Iterator<Item = BrowseBookSort> + '_ {
        self.book_sorts.iter().copied().filter(|sort| matches!(sort, BrowseBookSort::Alphabetical | BrowseBookSort::RecentlyRead))
    }

    fn collection_menu_sorts(&self) -> impl Iterator<Item = BrowseChipSort> + '_ {
        self.collection_sorts.iter().copied().filter(|sort| matches!(sort, BrowseChipSort::Alphabetical | BrowseChipSort::BookCount))
    }

    pub(crate) fn library() -> Self {
        Self { hide_finished: true, downloaded: true, groupings: false, collection_sorts: BrowseChipSort::ALL.to_vec(), book_sorts: BrowseBookSort::ALL.to_vec(), formats: Vec::new(), languages: Vec::new() }
    }

    pub(crate) fn library_with_facets(language_counts: &[LibraryLanguageCount], format_counts: &[LibraryFormatCount]) -> Self {
        let languages = super::languages::choices(language_counts).into_iter().map(|(value, label, count)| Facet { value, label, count }).collect();
        let formats = format_counts.iter().map(|count| Facet { value: count.format, label: components::library_file_type_label(count.format).into(), count: count.book_count }).collect();
        Self { formats: offered(formats), languages, ..Self::library() }
    }

    /// Home offers the format filter and nothing else.
    pub(super) fn formats_only(self) -> Self {
        Self { formats: self.formats, ..Self::default() }
    }
}

/// Sort and filter choices share the toolkit popup on every platform.
/// `menu_anchor` is the menu's corner at the trigger.
pub(super) fn browse_options_control(navigator: Entity<BrowseNavigator>, options: &BrowseOptions, sorting_in_headers: bool, compact: bool, menu_anchor: Anchor) -> AnyElement {
    // A filter narrowing the books is state the page holds, so the trigger
    // takes the solid accent while one is on — the same mark as an open search.
    let filtered = options.is_filtered();
    let title = options_title(sorting_in_headers);
    let trigger = components::icon_button("browse-options", title, IconName::Settings2).selected(filtered);

    trigger.dropdown_menu_with_anchor(menu_anchor, move |menu, _, cx| options_menu(menu.touch_friendly(compact || components::touch_ui()), navigator.clone(), sorting_in_headers, false, cx)).into_any_element()
}

pub(super) fn browse_language_control(navigator: Entity<BrowseNavigator>, controls: &BrowseControls, options: &BrowseOptions, compact: bool, anchor: Anchor) -> Option<AnyElement> {
    if controls.languages.is_empty() && options.languages.is_empty() {
        return None;
    }
    let trigger = components::icon_button("browse-languages", text!(browse::languages), Icon::empty().path("icons/translate.svg")).selected(!options.languages.is_empty());
    Some(trigger.dropdown_menu_with_anchor(anchor, move |menu, _, cx| options_menu(menu.touch_friendly(compact || components::touch_ui()), navigator.clone(), false, true, cx)).into_any_element())
}

fn options_menu(menu: PopupMenu, navigator: Entity<BrowseNavigator>, sorting_in_headers: bool, languages_only: bool, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let state = navigator.read(cx);
    let (controls, options) = (&state.listing.controls, &state.options);
    let sections = if languages_only { vec![OptionSection { divided: false, title: Some(text!(browse::languages).into()), options: controls.language_options(options) }] } else { controls.options(options, sorting_in_headers) };
    let mut menu = menu.scrollable(true).dismiss_on_select(false);
    for section in sections {
        if section.divided {
            menu = menu.separator();
        }
        if let Some(title) = section.title {
            menu = menu.label(title);
        }
        for option in section.options {
            menu = menu.item(components::rebuilding_menu_item(
                option.label,
                option.checked,
                navigator.clone(),
                move |navigator, cx| navigator.select_option(option.event.clone(), cx),
                move |menu, navigator, cx| options_menu(menu, navigator, sorting_in_headers, languages_only, cx),
                cx,
            ));
        }
    }
    menu
}

fn options_title(sorting_in_headers: bool) -> &'static str {
    if sorting_in_headers { text!(browse::filters) } else { text!(browse::sort_filter) }
}

/// Choices keep their labels and checked state alongside their actions.
struct OptionRow {
    label: String,
    checked: bool,
    event: BrowseOptionsEvent,
}
struct OptionSection {
    /// Every section after the first is separated from the one above it.
    divided: bool,
    title: Option<String>,
    options: Vec<OptionRow>,
}

impl BrowseControls {
    fn options(&self, options: &BrowseOptions, sorting_in_headers: bool) -> Vec<OptionSection> {
        use BrowseOptionsEvent::*;
        // The grouping comes first: it decides what the rest sorts and filters.
        [
            (Some(text!(browse::show_by)), if self.groupings { vec![ShowByAuthor(false), ShowByAuthor(true)] } else { Vec::new() }),
            (Some(text!(browse::sort_books)), if sorting_in_headers { Vec::new() } else { self.book_menu_sorts().map(SelectBookSort).collect() }),
            (Some(text!(browse::sort_collections)), if sorting_in_headers { Vec::new() } else { self.collection_menu_sorts().map(SelectChipSort).collect() }),
            (Some(text!(browse::format)), facet_events(&self.formats, &options.formats, ToggleFormat)),
            (None, self.hide_finished.then_some(ToggleHideFinished).into_iter().chain(self.downloaded.then_some(ToggleDownloaded)).collect()),
        ]
        .into_iter()
        .filter(|(_, events)| !matches!(events.as_slice(), [] | [SelectBookSort(_) | SelectChipSort(_)]))
        .enumerate()
        .map(|(index, (title, events))| OptionSection { divided: index > 0, title: title.map(str::to_owned), options: events.into_iter().map(|event| self.option(event, options)).collect() })
        .collect()
    }

    fn language_options(&self, options: &BrowseOptions) -> Vec<OptionRow> {
        facet_events(&self.languages, &options.languages, BrowseOptionsEvent::ToggleLanguage).into_iter().map(|event| self.option(event, options)).collect()
    }

    fn option(&self, event: BrowseOptionsEvent, options: &BrowseOptions) -> OptionRow {
        use BrowseOptionsEvent::*;
        let (label, checked) = match event.clone() {
            SelectBookSort(sort) | SelectTableSort(sort) => (components::browse_book_sort_label(sort).into(), sort == options.book_sort),
            SelectChipSort(sort) => (components::browse_chip_sort_label(sort).into(), sort == options.chip_sort),
            ToggleFormat(None) => (text!(browse::all).into(), options.formats.is_empty()),
            ToggleFormat(Some(format)) => (facet_label(&self.formats, format), options.formats.contains(&format)),
            ToggleLanguage(None) => (text!(browse::any).into(), options.languages.is_empty()),
            ToggleLanguage(Some(language)) => (facet_label(&self.languages, language.clone()), options.languages.contains(&language)),
            ToggleHideFinished => (text!(browse::hide_finished).into(), options.hide_finished),
            ToggleDownloaded => (text!(browse::downloaded).into(), options.downloaded_only),
            ShowByAuthor(false) => (text!(browse::subject).into(), !options.by_author),
            ShowByAuthor(true) => (text!(browse::author).into(), options.by_author),
        };
        OptionRow { label, checked, event }
    }
}

/// A filter's rows: "any" and then each value offered. A filter no longer
/// offered keeps its "any" row while something is still selected in it, so
/// the options can be cleared.
fn facet_events<T: Clone>(facets: &[Facet<T>], selected: &[T], event: fn(Option<T>) -> BrowseOptionsEvent) -> Vec<BrowseOptionsEvent> {
    if facets.is_empty() && selected.is_empty() {
        return Vec::new();
    }
    std::iter::once(event(None)).chain(facets.iter().map(|facet| event(Some(facet.value.clone())))).collect()
}

fn facet_label<T: PartialEq>(facets: &[Facet<T>], value: T) -> String {
    facets.iter().find(|facet| facet.value == value).map_or_else(String::new, |facet| format!("{} ({})", facet.label, facet.count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_choices_follow_offered_defaults_and_ignore_unoffered_actions() {
        let mut controls = BrowseControls::library();
        controls.collection_sorts = vec![BrowseChipSort::Size, BrowseChipSort::BookCount];
        controls.book_sorts = vec![BrowseBookSort::Size, BrowseBookSort::Alphabetical];
        let mut options = BrowseOptions::for_controls(&controls);
        let query = options.backend_query(BrowseLocation::Books, true);
        assert_eq!(query.chip_sort, BrowseChipSort::Size);
        assert_eq!(query.book_sort, BrowseBookSort::Size);
        assert!(!options.apply(BrowseOptionsEvent::SelectBookSort(BrowseBookSort::Size), &controls));
        assert!(!options.apply(BrowseOptionsEvent::SelectChipSort(BrowseChipSort::Size), &controls));
        assert!(options.apply(BrowseOptionsEvent::SelectBookSort(BrowseBookSort::Alphabetical), &controls));
        assert!(options.apply(BrowseOptionsEvent::SelectChipSort(BrowseChipSort::BookCount), &controls));
        let checked = controls.options(&options, false).into_iter().flat_map(|section| section.options).filter(|row| row.checked).map(|row| row.label).collect::<Vec<_>>();
        assert_eq!(checked, ["Alphabetical", "Book count"]);
        let snapshot = options.clone();
        assert_eq!(options, snapshot);
    }

    #[test]
    fn catalog_languages_allow_deselecting_english_and_any() {
        let controls = BrowseControls::library_with_facets(
            &[LibraryLanguageCount { language: "en".into(), book_count: 100 }, LibraryLanguageCount { language: "sv".into(), book_count: 1522 }, LibraryLanguageCount { language: "he".into(), book_count: 2 }],
            &[],
        );
        let mut options = BrowseOptions::for_controls(&controls);
        options.languages = vec!["en".into(), "sv".into()];
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(Some("en".into())), &controls));
        assert_eq!(options.languages, ["sv"]);
        for location in [BrowseLocation::Catalog(0), BrowseLocation::CatalogAuthor(None)] {
            assert_eq!(options.backend_query(location, true).languages, ["sv", "swe"]);
        }
        assert!(controls.options(&options, false).iter().all(|section| section.title.as_deref() != Some("Language")));
        let rows = controls.language_options(&options);
        assert!(rows.iter().any(|row| matches!(&row.event, BrowseOptionsEvent::ToggleLanguage(Some(language)) if language == "en") && row.label == "English (100)" && !row.checked));
        assert!(rows.iter().any(|row| row.label.starts_with("Hebrew")));
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(Some("en".into())), &controls));
        assert_eq!(options.backend_query(BrowseLocation::Catalog(0), true).languages, ["en", "eng", "sv", "swe"]);
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(Some("sv".into())), &controls));
        assert_eq!(options.languages, ["en"]);
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(None), &controls));
        assert!(options.backend_query(BrowseLocation::Catalog(0), true).languages.is_empty());
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(Some("sv".into())), &controls));
        assert_eq!(options.backend_query(BrowseLocation::Catalog(0), true).languages, ["sv", "swe"]);
        let rows = controls.language_options(&options);
        assert!(rows.iter().any(|row| row.label.starts_with("Hebrew")));
        assert!(rows.iter().any(|row| matches!(&row.event, BrowseOptionsEvent::ToggleLanguage(Some(language)) if language == "en") && !row.checked));
        assert!(rows.iter().all(|row| row.label != "Automatic"));
    }

    #[test]
    fn library_languages_reuse_aliases_without_requiring_english() {
        let controls = BrowseControls::library_with_facets(&[LibraryLanguageCount { language: "eng".into(), book_count: 10 }, LibraryLanguageCount { language: "swe".into(), book_count: 5 }], &[]);
        let mut options = BrowseOptions::for_controls(&controls);
        assert!(options.apply(BrowseOptionsEvent::ToggleLanguage(Some("sv".into())), &controls));
        assert_eq!(options.backend_query(BrowseLocation::Books, true).languages, ["sv", "swe"]);
    }
}
