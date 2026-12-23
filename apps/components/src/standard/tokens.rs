use gpui::div;
use gpui::{FontFeatures, FontWeight, Styled, Window};
use std::sync::OnceLock;
use thumbnail_contract::COVER_TARGET_HEIGHT_RATIO;

use crate::theme::BrowserTheme;

/// Selected buttons and composite segments use the same palette and Kobo outline.
pub(crate) fn selected_surface<T: Styled>(surface: T, theme: BrowserTheme) -> T {
    if cfg!(feature = "kobo") { surface.bg(theme.page_bg).text_color(theme.text).border_2().border_color(theme.accent) } else { surface.bg(theme.accent).text_color(theme.accent_text) }
}

/// Text that reports a failure. A page says the text is an error; the palette
/// decides what an error looks like.
pub fn error_text(theme: BrowserTheme) -> gpui::Div {
    div().text_size(gpui::rems(TEXT_XS)).text_color(theme.danger)
}

/// A determinate bar: `rule` for the track it has yet to cover, `accent` for
/// the part it has. Both the reader's download bar and the cover's reading
/// progress spelled this pairing out for themselves.
pub const PROGRESS_TRACK_HEIGHT: f32 = 6.0;

pub fn progress_track(theme: BrowserTheme) -> gpui::Div {
    div().w_full().h(gpui::px(PROGRESS_TRACK_HEIGHT)).overflow_hidden().bg(theme.rule)
}

pub fn progress_fill(fraction: f32, theme: BrowserTheme) -> gpui::Div {
    div().h_full().w(gpui::relative(fraction.clamp(0.0, 1.0))).bg(theme.accent)
}

/// The one elevation in the interface: something floating above the page —
/// a dialog, a popover, an editor. Everything else is defined by its border
/// and its surface, not by a shadow.
///
/// Book covers use a separate, tighter shadow that follows the artwork itself;
/// this larger shadow is reserved for floating interface surfaces.
pub fn overlay_shadow(theme: BrowserTheme) -> Vec<gpui::BoxShadow> {
    vec![gpui_component::box_shadow(gpui::px(0.0), gpui::px(14.0), gpui::px(34.0), gpui::px(0.0), theme.shadow)]
}

/// Spacing scale. Every gap, padding and margin picks from these; anything
/// that is a *component dimension* (a control height, a panel width) is a
/// named constant further down instead.
///
/// No two steps are closer than a third: at the small end a couple of pixels
/// is a visible difference, at the large end it is not, so the steps widen as
/// they climb. A value that lands between two of them is a value chosen by
/// eye — pick the neighbour rather than adding a step.
///
/// The scale runs to 96 because space is this system's only separator. One
/// surface and one shadow means a border is the alternative to a gap, and a
/// scale that stopped at 16 left every larger separation to a border.
///
/// Shared by every GPUI target, including the WebAssembly frontend.
pub const SPACE_XXS: f32 = 2.0;
pub const SPACE_XS: f32 = 4.0;
pub const SPACE_SM: f32 = 8.0;
pub const SPACE_MD: f32 = 16.0;
pub const SPACE_LG: f32 = 24.0;
pub const SPACE_XL: f32 = 32.0;
pub const SPACE_2XL: f32 = 48.0;
pub const SPACE_3XL: f32 = 64.0;
pub const SPACE_4XL: f32 = 96.0;

/// Control density follows the primary input, independently of window width.
/// The live media query also follows changes to the browser's primary pointer.
/// Native mobile builds include touchscreen Kobo readers.
pub fn touch_ui() -> bool {
    #[cfg(target_family = "wasm")]
    {
        use std::cell::OnceCell;
        thread_local! {
            static COARSE_POINTER: OnceCell<Option<web_sys::MediaQueryList>> = const { OnceCell::new() };
        }
        COARSE_POINTER.with(|query| query.get_or_init(|| web_sys::window()?.match_media("(pointer: coarse)").ok().flatten()).as_ref().is_some_and(web_sys::MediaQueryList::matches))
    }
    #[cfg(not(target_family = "wasm"))]
    {
        cfg!(feature = "mobile")
    }
}
pub const TOUCH_TARGET_REM: f32 = 3.0;

/// Native surfaces and controls use square corners. Semantic pills and
/// progress indicators may still opt into a fully rounded shape explicitly.
pub const RADIUS_SM: f32 = 0.0;

/// Type scale, in rem. Applied directly as `rems(TEXT_*)` so it tracks the
/// user's UI font size rather than being absolute. Regular text is 1rem.
///
/// Hierarchy is carried by size, colour and space — not by weight. That is the
/// book convention, and it is also forced: only Regular and Bold are bundled,
/// so the `FontWeight(600)` this scale used to lean on never existed and was
/// resolving to 700 or being synthesised.
///
/// The steps are therefore close to a 1.2 ratio, with regular text anchored at
/// 1rem. Captions remain readable at 0.875rem, while titles have enough room
/// above body text to establish hierarchy without relying on a different font.
///
/// Both interface faces share this scale; changing the family preserves the
/// user's chosen rem size.
pub const TEXT_XS: f32 = 0.875;
pub const TEXT_SM: f32 = 1.0;
pub const TEXT_MD: f32 = 1.125;
pub const TEXT_LG: f32 = 1.375;
pub const TITLE_MD: f32 = 1.6875;
pub const TITLE_LG: f32 = 2.125;

/// Display face for prominent headings in the serif UI. The sans-serif UI
/// uses its selected interface face for headings too.
pub const DISPLAY_FONT_FAMILY: &str = "Bodoni Moda";

/// Request small-cap glyphs from the selected interface face.
///
/// `smcp` maps lowercase onto the small-cap glyphs; `c2sc` does the same for
/// capitals, so no call site has to lowercase its strings. NV Garamond covers
/// a-z plus å, ä and ö; Raleway's small-cap coverage omits the Swedish letters.
///
/// Small caps stand at 0.483em against the face's 0.429em x-height, so text
/// set this way runs slightly larger than its nominal size suggests.
pub fn small_caps() -> FontFeatures {
    static FEATURES: OnceLock<FontFeatures> = OnceLock::new();
    FEATURES.get_or_init(|| FontFeatures::new(vec![("smcp".to_owned(), 1), ("c2sc".to_owned(), 1)])).clone()
}

/// Placeholder proportions. Loaded covers use their actual proportions.
/// GPUI uses width divided by height.
pub const BOOK_COVER_ASPECT_RATIO: f32 = (1.0 / COVER_TARGET_HEIGHT_RATIO) as f32;
/// Preferred cover width in logical pixels, independent of the UI font size.
pub const BOOK_CARD_CONTENT_WIDTH: f32 = 150.0;
pub const BOOK_CARD_WIDTH: f32 = BOOK_CARD_CONTENT_WIDTH + BOOK_CARD_PADDING * 2.0;
/// Grid and graph covers grow to 300px before spare row width expands gaps.
pub const BOOK_CARD_MAXIMUM_WIDTH: f32 = 300.0 + BOOK_CARD_PADDING * 2.0;
/// Air between one card's plate and the next, on both axes.
///
/// This was `SPACE_MD` and unused: the grid ran at a zero gap, because a
/// selected card drew a solid accent and a plate that stops short of its cell
/// reads as a gap in the fill rather than as a card. A selected card now draws
/// `accent_wash`, which is a tint rather than an inversion and so has no need
/// to reach the cell edge — the gap is real again, and the plate is a tile
/// sitting in it.
pub const BOOK_GRID_BOOK_GAP: f32 = SPACE_SM;
/// The plate's inset: how far the cover and its words sit inside the tinted
/// tile a selected or focused card draws.
///
/// With `BOOK_GRID_BOOK_GAP` between plates, two neighbouring covers are this
/// twice plus that gap apart.
///
/// It is also the clearance `COVER_FOCUS_GROWTH` grows into, and must stay
/// larger than it.
pub const BOOK_CARD_PADDING: f32 = CONTENT_INSET;
/// How far the first thing on a page sits from the content edge.
///
/// Shared by the breadcrumb, the folder chips and the book cards, because they
/// stack vertically down the left of the same column and any difference between
/// them reads as a misalignment. Each carries it as its own padding rather than
/// a container supplying it, so a selected card can still fill its whole cell.
pub const CONTENT_INSET: f32 = SPACE_SM;
/// Book-card text shares three lines between title and subtitle, reserving
/// one for each when both exist and giving the title first claim. Keep
/// those blocks in rems: the interface font can have different glyph widths,
/// and the user's UI font size must enlarge the card instead of being
/// clipped by the 16px-reference geometry in the application contract.
/// On the scale rather than beside it: this was 16.0, a value that appeared
/// nowhere else and sat between two steps.
pub const BOOK_CARD_TITLE_SIZE: f32 = TEXT_SM;
/// Main titles carry more weight than subtitles.
pub const BOOK_CARD_TITLE_WEIGHT: FontWeight = FontWeight::BOLD;
pub const BOOK_CARD_TITLE_LINE_HEIGHT_EM: f32 = 1.25;
pub const BOOK_CARD_TEXT_LINES: usize = 3;
pub const BOOK_CARD_SUBTITLE_SIZE: f32 = TEXT_XS;
/// Compact card spacing for the GPUI browser surface.
pub const BOOK_CARD_COVER_CONTENT_GAP: f32 = SPACE_SM;
// Three main-title lines are the tallest allocation of the shared budget.
pub const BOOK_CARD_TITLE_HEIGHT_REM: f32 = BOOK_CARD_TITLE_SIZE * BOOK_CARD_TITLE_LINE_HEIGHT_EM * BOOK_CARD_TEXT_LINES as f32;
/// The reader's place in the book, drawn on the cover's own bottom edge.
pub const BOOK_COVER_PROGRESS_HEIGHT: f32 = 3.0;
/// How tall a stripe of the cover the progress mark's scrim darkens, so the
/// bar reads against art of any colour underneath it.
pub const BOOK_COVER_PROGRESS_SCRIM_HEIGHT: f32 = 28.0;
/// Outer corner radius of a generated cover.
pub const BOOK_COVER_RADIUS: f32 = 4.0;
/// A download action's size — the badge drawn on a cover, the slot at the end
/// of a folder or subject chip — and the glyph inside it. Rems, so the glyph keeps
/// its size against the text beside a chip and the target keeps up with it.
pub const DOWNLOAD_ACTION_SIZE_REM: f32 = 1.75;
pub const DOWNLOAD_ICON_SIZE_REM: f32 = 0.875;
/// How far a cover badge sits in from the cover's corner.
pub const BOOK_COVER_BADGE_INSET: f32 = SPACE_XS + 2.0;
/// A card under the "cover text: cover only" setting: nothing below the
/// cover at all, not even the gap — there is no second child to hold one
/// open against.
pub const BOOK_CARD_NO_TEXT_HEIGHT_REM: f32 = 0.0;
pub const BOOK_CARD_NO_TEXT_FIXED_HEIGHT: f32 = 0.0;

pub const BOOK_DETAIL_DESCRIPTION_SIZE: f32 = TEXT_SM;
pub const BOOK_DETAIL_DESCRIPTION_LINE_HEIGHT_EM: f32 = 1.5;

/// The declared width of a shelf row, which is never the drawn one.
///
/// The paginator fits children across a row at their declared width, and a shelf
/// row is meant to have the row to itself. Any value wider than the window does
/// that: a declared width is clamped to the space available before the column
/// count is taken, so one column fits and it is exactly as wide as the content
/// area — for one row as well as for two hundred.
pub const SHELF_ROW_WIDTH_REM: f32 = 1000.0;

/// The navigation rail and library switcher scale with the UI rem.
///
/// The rail reserves 4rem on Kobo and 5rem elsewhere for icons and labels.
/// Its width and square destination height use the same value.
///
/// Measure both interface faces before adding a longer destination label.
pub const NAV_RAIL_SIZE_REM: f32 = 4.0;
/// Rail destinations are square: their height is the rail's width. Changing
/// the rail's width deliberately changes their height with it.
///
/// The square leaves room around a 1.5rem icon, a `SPACE_XXS` gap and one
/// `NAV_RAIL_LABEL_SIZE` line, keeping each destination visually distinct.
///
/// Rail labels sit below their icon in a fixed-width column, so they run
/// smaller than ordinary caption text: the icon is the primary cue and the word
/// confirms it. Smaller here also buys margin against longer names before the
/// label has to ellipsize.
/// Destination labels in their original case, sized to fit the rail.
pub const NAV_RAIL_LABEL_SIZE: f32 = 0.75;
pub const NAV_RAIL_ICON_SIZE_REM: f32 = 1.5;
pub const BOTTOM_NAV_HEIGHT_REM: f32 = 4.0;
pub const TOPBAR_ACTION_SIZE_REM: f32 = 2.25;
pub const KOBO_TOPBAR_ICON_SIZE_REM: f32 = 1.5;

/// Kobo and mobile bars fit their buttons; desktop bars keep their height.
pub fn topbar_height_rem() -> f32 {
    if cfg!(feature = "kobo") || touch_ui() { topbar_action_height_rem() } else { TOUCH_TARGET_REM }
}
/// Compact control size outside the top bar.
pub const COMPACT_ICON_SIZE_REM: f32 = 2.0;
pub const COMFORTABLE_ICON_SIZE_REM: f32 = 2.5;
/// Minimum width for controls that display configurable keyboard shortcuts.
pub const SHORTCUT_CONTROL_WIDTH_REM: f32 = 11.0;

/// Kobo reader bars use the same height as the bottom navigation.
pub fn ruled_topbar_height_rem() -> f32 {
    if cfg!(feature = "kobo") { BOTTOM_NAV_HEIGHT_REM } else { topbar_action_height_rem() }
}

pub fn topbar_action_height_rem() -> f32 {
    if cfg!(feature = "kobo") || touch_ui() { TOPBAR_ACTION_SIZE_REM } else { COMPACT_ICON_SIZE_REM }
}
/// Compact and touch toolbars keep button targets adjacent, leaving room
/// for the title without reducing the targets themselves.
pub fn topbar_action_gap(window: &Window) -> f32 {
    if touch_ui() || crate::WindowWidthClass::for_window(window).is_compact() { 0.0 } else { SPACE_SM }
}

/// The list stops growing here and scrolls instead.
pub const NAVIGATION_MODAL_MAX_HEIGHT_REM: f32 = 32.0;
/// Wide enough for a library name without being wider than a modal wants to be,
/// in rems because a library name is what it is wide for. The panel still
/// shrinks with the window through `max_w_full`.

/// Container cards show one column of child entries beneath the title.
/// Their preferred width and up to five entry rows scale with the UI font.
pub const SECTION_CARD_WIDTH_REM: f32 = 16.0;
pub const SECTION_CARD_VISIBLE_ROWS: usize = 5;
pub const SECTION_CARD_CONTENT_PADDING_REM: f32 = 0.5;
pub const SECTION_CARD_SIDE_PADDING_REM: f32 = 0.5;
pub const SECTION_CARD_SUBJECT_COLUMNS: usize = 1;
pub const SECTION_CARD_HEADING_HEIGHT_REM: f32 = 1.5;
pub const BOOK_SHELF_HEADING_HEIGHT_REM: f32 = 2.5;
pub const SECTION_CARD_HEADING_PADDING_REM: f32 = 0.5;
pub const SECTION_CARD_SUBJECT_ROW_HEIGHT_REM: f32 = 1.5;
pub const SECTION_CARD_COLUMN_GAP: f32 = SPACE_MD;
/// The cover art in a section card's strip. The cell adds the book card's
/// padding around it.
pub const SECTION_CARD_COVER_WIDTH: f32 = BOOK_CARD_CONTENT_WIDTH;
/// Two cover cells plus the enclosing section's horizontal inset.
pub const BOOK_SHELF_CARD_WIDTH: f32 = (SECTION_CARD_COVER_WIDTH + BOOK_CARD_PADDING * 2.0) * 2.0 + (SPACE_MD - BOOK_CARD_PADDING) * 2.0;

/// The contents list, shared by the reader sidebar and audiobook chapters.
///
/// The disclosure is small: it is a state marker beside a word, not a control
/// in its own right, and at the reader's old 22px a column of them competed
/// with the chapter titles. This is the glyph; the button around it is a
/// square as tall as a one-line row, [`CONTENTS_ROW_MIN_HEIGHT_REM`], because
/// in the audiobook sheet the row opens a chapter.
pub const CONTENTS_DISCLOSURE_SIZE_REM: f32 = 0.625;
/// A one-line contents row, and so the side of its disclosure button.
pub const CONTENTS_ROW_MIN_HEIGHT_REM: f32 = 2.25;
/// One step of nesting. `SPACE_MD`, so a child is plainly indented from its
/// parent without a deep entry running out of column.
pub const CONTENTS_ROW_INDENT: f32 = SPACE_MD;
/// Between the parts of a row. Tighter than the page's ordinary gap: the
/// disclosure belongs to the title it opens, and `SPACE_MD` between them read
/// as two separate things.
pub const CONTENTS_ROW_GAP: f32 = SPACE_XS;
/// The right-hand column an entry states its amount in — a chapter's duration,
/// or a reading estimate where one is computed. Was `CHAPTER_COLUMN_WIDTH` in
/// the audiobook player, in pixels; in rems it keeps its proportion when the
/// interface font grows.
pub const CONTENTS_AMOUNT_WIDTH_REM: f32 = 5.125;

/// Settings controls and navigation-modal rows share pointer and touch heights.
pub fn settings_control_size_rem() -> f32 {
    if cfg!(feature = "kobo") { TOPBAR_ACTION_SIZE_REM } else if touch_ui() { TOUCH_TARGET_REM } else { COMPACT_ICON_SIZE_REM }
}
pub const SETTINGS_CONTROL_GAP: f32 = 1.0;
