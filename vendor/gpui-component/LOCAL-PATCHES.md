# Local widget patches

Source: https://github.com/longbridge/gpui-component
Revision: 88f102d13654fe25aa2fede076274b6b751a3704
License: Apache-2.0 (LICENSE-APACHE included).

Only the UI, assets, and macros crates are included; workspace members are narrowed accordingly. The nested workspace uses the same pinned GPUI fork revision as the main workspace so Cargo resolves one GPUI crate. The unused standalone psm Git override is removed.

- Input and OTP carets remain visible and stop scheduling blink/pause timers when GPUI reports reduced motion.
- Switches skip the animation and its completion timer under reduced motion.
- Scrollbars bypass timer-driven fading under reduced motion, including per-widget auto-hide overrides.
- `Button`'s `Ghost` variant reads the themed `button_hover`/`button_active` tokens for its hover and pressed fills, the same tokens `Default` already reads, instead of deriving an untheme-able tint from `secondary`. Every other variant already honored a theme's hover colors; `Ghost` silently didn't.
- Disabled button colors and the default cursor apply after caller styling, so custom foregrounds, fills, and pointer cursors cannot make unavailable controls look enabled. Disabled selected controls retain their selection at half opacity. Caller geometry and enabled styling remain intact.
- Context menus share an `OpenContextMenu` action bound to Ctrl+Enter, Shift+F10, and the Menu key. Generic menus and input clipboard menus reuse their right-click implementations and restore focus after dismissal; keyboard input menus keep the text selection.
- Popup menus can keep multi-select filter choices open after selection; Escape and outside clicks still dismiss them. Ordinary action menus retain their default dismissal behavior.
- Popup menus and application bottom sheets share `menu::choice_row` and its selection indicator: a solid accent fill with contrasting text and a trailing checkmark. Hover and keyboard focus use a soft highlight; disabled rows are dimmed, and checked rows retain their solid fill when hovered. Popup checks default to the right so leading action icons remain visible; explicit check-side overrides remain available.
- Dialog backdrops retain their window dimensions when rendered from a narrow pane. Centered surfaces participate in flex layout; explicit top offsets use absolute positioning. Each stacked dialog has its own deferred layer, with room for nested menus above it. Popovers and popup menus capture their layer on opening, so the library switcher's More/Add/Import menus paint above the switcher, and newer confirmations still cover older menus.
- Root text and compact widget labels use the local GPUI fork's `line_height_auto()` to measure font metrics and glyph ink, including descenders and fallback fonts. Checkbox labels keep intrinsic height instead of filling their wrapper. Text buttons retain their normal minimum height and use spare vertical space before growing; explicit paragraph line heights still override intrinsic sizing.

Kobo forces reduced motion through its GPUI platform capability. Other platforms retain the existing policy.

## Bokheim component subset

- Tables with native row selection disabled leave selection fills to their caller, including when the caller uses the native cursor for keyboard scrolling.

- Checkboxes support an indeterminate state with a dash and mixed accessibility state. Clicking a mixed checkbox requests the checked state, allowing folder downloads to reuse the book download control.

- Carousels can hide their region focus ring with `focus_ring(false)` when the caller highlights the selected item itself.

This vendored copy is intentionally tailored to Bokheim; these removals do not change the upstream repository or the shared GPUI fork.

- Removed unused chart/plot, docking, calendar/date-picker, color-picker, combobox/select, searchable-list, settings, accordion, avatar, badge, collapsible, description-list, form, group-box, hover-card, pagination, radio, rating, sidebar, status-bar, stepper, tab, and tag modules and their initialization hooks.
- Kept the dropdown button caret as a private button helper and the circular-progress arc as a private progress helper, so retained widgets do not depend on the removed select/plot subsystems. Removed the now-unused `IntoPlot` derive macro.
- Removed LSP providers, completion/code-action/hover/diagnostic overlays, semantic tokens, document colors, and the component inspector. Input uses a local UTF-16 `Position` type instead of `lsp-types`; ordinary editing, selection, and clipboard menus remain. Syntax parsing and highlighting were subsequently removed as described below.
- Removed theme-directory watching and reloading, its `notify` dependency, and the unused `decimal` feature/dependency. Bundled JSON themes and palettes are translated into typed Rust during the build, including the schema's fallback order. The `json-themes` feature retains loading additional themes from JSON; Bokheim leaves it disabled.
- Retained shared input, menu, focus, scrolling, and theme infrastructure. Rich-text rendering was subsequently replaced by selectable literal text as described below.
- Removed unused private list focus/reset helpers. Table-specific scroll helpers are restored below.

The retained module subset excludes unused widgets. The desktop and browser normal dependency graphs each lose five external package versions.

GPUI's broad `image-formats` default is disabled in both workspace dependency declarations. Other GPUI defaults remain explicitly enabled. Bokheim's `ui-components` manifest configures the shared image decoder for PNG, JPEG, GIF, WebP, BMP, and TIFF and retains SVG raster-image support through resvg, including on the browser target. This avoids enabling AVIF encoding and EXR through GPUI without modifying the shared GPUI fork.

The component text view now displays literal text through `TextView::plain` and `TextViewState::plain`. GPUI shapes and wraps the text; the existing window selection controller retains drag selection, double/triple click, cross-view selection, modal scopes, resize invalidation, select-all, and clipboard support. Metadata no longer escapes text or passes through an HTML parser. Reader and book-description HTML still use Bokheim's separate HTML engine.

- Custom popup rows can report keyboard selection and handle Left/Right before submenu navigation, allowing split-action rows to remain keyboard accessible. Context-menu wrappers accept a separate keyboard builder for selection-based actions. Linux client title bars expose their window menu through the shared context-menu action.

- Trees use GPUI’s variable-height list so wrapped TOC titles retain the same vertical padding as single-line entries. Visible-entry rebuilds invalidate measured heights and retain the scroll position; keyboard navigation and the scrollbar use the same list state.

- Notifications can keep their close button visible for touch use. Browser toasts opt in, and their notification type can be cleared immediately when the browser closes without removing unrelated application notifications.
- Notification widths are capped to the viewport minus both horizontal margins, and their text can shrink and wrap inside that width so right-anchored toasts stay on-screen on phones.
- The component root exposes explicit state-based dismissal for active menus, popovers, dialogs, and sheets. The app calls it from its native Back handler without keyboard dispatch. Cancellation remains window-local and honors dialog vetoes; deferred modal cancellation verifies that the same overlay is still active. Android Back has no component key bindings; Escape retains normal keyboard dismissal.
- Popup menus expose `cancel` for programmatic dismissal, so callers use the menu's focus restoration instead of storing a second previous-focus handle.
- Dropdowns can reuse render-owned `PopoverState` for keyboard activation from composite controls. Popover triggers support Enter/Space, and compact layouts can request centered placement independently of pointer type. The shared dropdown retains menu lifetime and dismissal subscriptions.
- Custom modal layouts can reuse the popover lifecycle through `popover_scope`, sharing focus restoration, focus trapping, keyboard containment, and native Back dismissal without application-owned dismissal subscriptions. Popover keyboard cancellation also supports Back outside Android, where Back uses the root's overlay dismissal.
- Popover state supports a cancellation guard shared by keyboard, native Back, dismissal events, and pointer cancellation. Programmatic dismissal can still close a completed form while cancellation is blocked.
- Dialogs can leave Enter to their child controls through `keyboard_confirm(false)` while retaining shared Escape/Back cancellation and its veto callback.

- Context menus listen for GPUI's explicit long-press event as well as desktop right-click. Reader capture handlers can consume the hold before the generic menu opens.

- Text inputs preview mobile page swipes live and settle from the gesture’s original offset, so release does not add the drag distance a second time. Cancelled swipes restore that offset and stay within the input.
- Window text selection stops when pointer movement reports that the left mouse button is released, including after a consumed release or a release outside the window.
- Popup menus use touch-sized rows when GPUI reports a touch primary input, including native mobile and Kobo.
- Inputs report their full control bounds to platform text handlers, including padding, while retaining text bounds for caret and IME candidate positioning.
- `ListItem` draws no hover of its own, and trees no longer mark their items selected or secondary-selected. The tree's only caller, the reader's contents sidebar, draws hover and the keyboard cursor in its row from the `selected` flag `render_item` receives; the item's own fills laid a second hover under the row and left a washed, outlined selection behind every click.

- Popovers, dropdowns, and context menus use centered overlays on touch platforms, including Kobo; native touch menus also use larger rows. Scrollable menus keep their intrinsic height up to the safe viewport edges instead of the previous half-window/450 px limit.

- Password reveal controls are persistent toggles with keyboard focus and Show/Hide tooltips. The input state owns visibility; setting its mask does not require a window.
- Notification lists add the window's safe-area and keyboard insets to their margins, so toasts stay clear of Android and iOS system bars and cutouts.
- Sheets pad their outer edges by the safe-area insets, so bottom sheets clear the navigation bar and side or top sheets the status bar; their background still reaches the screen edge.
- The tooltip overlay paints at the highest deferred priority, so tooltips stay above application popups that use their own priorities (the reader's lookup popup uses 10).

- Removed the component HTML/Markdown parsers, minifier, rich-text AST/rendering, inline images, code blocks, extension callbacks, and background parsing channels. Their direct `markdown`, `html5ever`, `markup5ever_rcdom`, `chrono`, `futures`, `async-channel`, and `smol` dependencies are removed. Plain text is available synchronously for first layout and copying.
- Removed code-editor mode, syntax highlighters, language registries, grammar/query files, incremental/background syntax parsing, syntax-derived folding, syntax theme configuration, and all Tree-sitter features/dependencies. Normal single-line, multiline, auto-grow, undo/redo, IME, selection, and explicit search/decorations remain. Soft-wrapping and display-coordinate infrastructure stay shared with ordinary inputs.
- Input find/replace panels, their actions and key bindings, search-match painting, and the direct `aho-corasick` dependency require the `input-search` feature. Bokheim leaves it disabled; ordinary editing, replacement APIs, selection, and IME remain available.

- Restored the pinned upstream table module and its horizontal virtual-list scroll-handle builder for the library table view.
- Library tables can reserve a uniform body row height separately from typography and header height. Non-selectable column headers sort across their full hit area, using ascending/descending toggles; sort-icon clicks stop propagation to avoid sorting twice.
- Visible-range callbacks include a single visible row, so tall book rows continue paging on small viewports.
- Tables accept a caller-owned focus handle. Home/End follow the active selection mode, moving to the first/last row in row mode while retaining column and cell navigation. Disabled column navigation propagates so Tab can traverse controls; PageUp ignores empty tables.
- Table cells vertically center their contents. Row and cell selection fills paint behind the content; the selection border remains above it so opaque theme colors cannot cover text or controls.

- Touch scroll masks pass the view captured during painting to the scroll handle. Input dispatch has no currently rendering view, so touch invalidation must use that retained owner.

- Restored the pinned resizable-panel module for the graph book sidebar. Omitted docking-only panel mutations and handle placement; docking remains excluded.

- Reader sidebars reuse the resizable panels with an explicit fixed-size option, retaining pixel widths on window resize and applying saved width changes when idle. Flexible sibling panels share the remaining space.

- Custom modal surfaces use the toolkit focus trap. Nested traps select the innermost active container, and Tab/Shift-Tab share one traversal that falls back to the container when it has no tab stops.

- Buttons expose caller-owned focus handles, accessible labels, and unstyled rendering with flat content. The application button reuses native activation, loading icons, tooltips, and accessibility while retaining its theme and Kobo styling.
- Lists expose their search input and a search suffix for dialog controls. Arrow navigation shares one traversal with optional wrapping; the font picker uses bounded navigation and native search, selection, and scrolling.

- Virtual tables select rows only. Removed column/cell selection modes, events, highlights, and row-header gutters; headers sort on click, and Tab stays available for focus traversal. Up/Down, Home/End, and Page Up/Down retain row navigation.

- Tables leave Escape to the application's shared Back action instead of intercepting it as a separate cursor-selection cancellation.

- List arrows share one adjacent-selection handler. Popup menus share activation for standard and custom rows and direction-aware handlers for vertical selection and horizontal submenu navigation. Tree expansion keys share one selected-folder handler; existing wrapping, focus, and expansion behavior is retained.

- Backported the upstream carousel from `longbridge/gpui-kit` revision `5e6fdb4bd721185b574735f66b1cba4386707f07` (`crates/component/src/carousel`, Apache-2.0). Adapted event names, element conversion, focus styling, text selection, and button labels to the pinned GPUI/toolkit APIs. Snapping uses a clock-based eased transition with reduced-motion support instead of the newer gpui-base spring runtime. Home supplies fixed-height, variable-width book items and fetches its complete bounded shelves once per query revision.
