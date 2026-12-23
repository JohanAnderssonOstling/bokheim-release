//! Book information, detail loading, and dismissal before commands.
use super::{
    SelectionAction,
    mobile_context_menu::{ContextMenu, OverlayContent},
};
use crate::library::operations::BookCommands;
use crate::ui::notify_error;
use book_model::AuthorId;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, IntoElement, Pixels, Point, SharedString, Subscription, Window};
use gpui_component::popover::PopoverState;
use gpui_component::{Disableable, IconName};
use library_model::BookDetail;
use library_model::{BookCardRow, BookSource};
use std::collections::HashSet;
use ui_components::{self as components, Button, user_facing_error};
use ui_text::text;

struct BookOverlay {
    book: BookCardRow,
    commands: BookCommands,
    _file_updates: Subscription,
    _download_updates: Option<Subscription>,
    detail: BookDetail,
    state: Entity<PopoverState>,
}

impl BookOverlay {
    fn build(book: BookCardRow, commands: BookCommands, detail: BookDetail, window: &mut Window, cx: &mut Context<ContextMenu>) -> OverlayContent {
        let state = cx.new(|cx| PopoverState::new(false, cx));
        state.update(cx, |state, cx| state.show(window, cx));
        let file_updates = cx.subscribe(&commands.ui.updates(), |_, _, _: &crate::library::services::LibraryFileActionsChanged, cx| cx.notify());
        let download_updates = book.library_file().map(|id| commands.ui.subscribe_download(id, cx, |_, _, cx| cx.notify()));
        let overlay = Self { book, commands, detail, state, _file_updates: file_updates, _download_updates: download_updates };
        (overlay.state.clone(), Box::new(move |window, cx| overlay.render(window, cx)))
    }

    fn overlay_command_button(&self, action: &SelectionAction, overlay: &Entity<ContextMenu>, stacked: bool, theme: components::BrowserTheme) -> Button {
        let book = &self.book;
        let id = SharedString::from(format!("book-overlay-{}-{}", action.id, book.key()));
        let button = action.command_button(id, matches!(action.id, "open" | "add"), stacked, theme);
        let button = if action.id == "remove" { button.tooltip(if book.source_directory.is_some() { text!(browse::remove_from_this_folder_and_to_trash_if_it_is_in_no) } else { text!(browse::move_to_trash) }) } else { button };
        let overlay = overlay.clone();
        let action = action.clone();
        button.on_click(move |_, window, cx| {
            overlay.update(cx, |overlay, cx| overlay.dismiss_in(window, cx));
            action.run(window, cx);
        })
    }

    /// Title, byline, and the facts worth a glance: an audiobook's length, or
    /// whether a catalog book is held or can be had at all.
    fn overlay_headline(&self, overlay: &Entity<ContextMenu>, theme: components::BrowserTheme) -> Div {
        let book = &self.book;
        let headline = components::book_overlay_headline().child(components::book_overlay_title(book.title.clone(), book.subtitle.as_deref(), theme));
        let mut byline = components::book_overlay_byline(theme);
        let detail = &self.detail;
        if !detail.authors.is_empty() {
            byline = self.overlay_name_links(byline.child(components::book_overlay_byline_text(text!(browse::by))), detail.authors.iter().map(|author| (author.id, author.name.clone())), "author", overlay, theme);
            if !detail.credits.is_empty() {
                byline = self.overlay_name_links(byline.child(components::book_overlay_byline_text(text!(browse::read_by))), detail.credits.iter().map(|credit| (credit.id, credit.name.clone())), "narrator", overlay, theme);
            }
        } else if !book.author.trim().is_empty() {
            byline = byline.child(components::book_overlay_byline_text(text!(browse::by))).child(components::book_overlay_byline_text(book.author.clone()));
        }
        headline.child(byline)
    }
    /// Names that open their author's page, a comma after each but the last.
    fn overlay_name_links(&self, mut byline: Div, names: impl ExactSizeIterator<Item = (AuthorId, String)>, role: &str, overlay: &Entity<ContextMenu>, theme: components::BrowserTheme) -> Div {
        let key = self.book.key();
        let last = names.len().saturating_sub(1);
        for (index, (author, name)) in names.enumerate() {
            let open = crate::OpenAuthor { author, name: name.clone() };
            let overlay = overlay.clone();
            let link = components::book_overlay_name_link(
                format!("book-overlay-{role}-{key}-{author}"),
                name,
                index < last,
                move |_, window, cx| {
                    overlay.update(cx, |overlay, cx| overlay.dismiss_in(window, cx));
                    window.dispatch_action(Box::new(open.clone()), cx);
                },
                theme,
            );
            byline = byline.child(link);
        }
        byline
    }
    /// Subjects, facts, and the full description.
    fn overlay_body(&self, overlay: &Entity<ContextMenu>, theme: components::BrowserTheme, cx: &mut App) -> Vec<AnyElement> {
        let book = &self.book;
        let key = self.book.key();
        let mut body = Vec::new();
        let detail = &self.detail;
        if !detail.subjects.is_empty() {
            let mut subjects = components::book_overlay_subjects();
            for (index, path) in detail.subjects.iter().enumerate() {
                let labels = path.iter().map(|segment| SharedString::from(segment.name.clone())).collect::<Vec<_>>();
                let (path, overlay) = (path.clone(), overlay.clone());
                subjects = subjects.child(components::book_overlay_subject(format!("book-overlay-subject-{key}-{index}"), &labels, theme, move |crumb, element| {
                    let (open, overlay) = (crate::OpenSubject { path: path[..=crumb].to_vec() }, overlay.clone());
                    element.on_click(move |_, window, cx| {
                        overlay.update(cx, |overlay, cx| overlay.dismiss_in(window, cx));
                        window.dispatch_action(Box::new(open.clone()), cx);
                    })
                }));
            }
            body.push(subjects.into_any_element());
        }
        let mut facts = Vec::new();
        if let Some(duration) = book.audiobook_duration_ms {
            facts.push(SharedString::from(crate::ui::spoken_duration(duration)));
        }
        if book.library_file().is_none() {
            if self.commands.ui.backend().catalog_book_held(book.source) {
                facts.push(text!(browse::in_your_library).into());
            } else if matches!(book.source, BookSource::ExternalCatalog { downloadable: false, .. }) {
                facts.push(text!(browse::not_offered_for_download).into());
            }
        }
        if !facts.is_empty() {
            body.push(components::book_overlay_facts(facts, theme).into_any_element());
        }
        body.extend(ui_html_components::BookDescription::new(detail.description.clone()).map(|description| description.render(theme, cx).into_any_element()));
        body
    }

    fn render(&self, window: &mut Window, cx: &mut Context<ContextMenu>) -> AnyElement {
        let overlay = cx.entity();
        let book = &self.book;
        let theme = components::browser_theme(cx);
        let commands = self.commands.actions(vec![book.clone()], true, cx);

        let headline = self.overlay_headline(&overlay, theme);
        let body = self.overlay_body(&overlay, theme, cx);
        let (primary, others): (Vec<_>, Vec<_>) = commands.iter().partition(|action| matches!(action.id, "open" | "add"));
        let mut primary = primary.first().map(|action| self.overlay_command_button(action, &overlay, false, theme));
        let mut actions: Vec<Button> = others.into_iter().map(|action| self.overlay_command_button(action, &overlay, true, theme)).collect();
        if matches!(book.source, BookSource::ExternalCatalog { downloadable: false, .. }) {
            let url = self.detail.external_url.clone();
            let label = if url.as_deref().is_some_and(|url| url.starts_with("https://litteraturbanken.se/")) { text!(browse::open_on_litteraturbanken) } else { text!(browse::open_at_source) };
            let overlay = overlay.clone();
            let open_source = components::primary_button("book-overlay-open-source").label(label).icon(IconName::ExternalLink).disabled(url.is_none()).on_click(move |_, window, cx| {
                if let Some(url) = &url {
                    overlay.update(cx, |overlay, cx| overlay.dismiss_in(window, cx));
                    cx.open_url(url);
                }
            });
            // A book that cannot be downloaded is opened at its source; any
            // other main command still belongs with the remaining actions.
            if let Some(previous) = primary.replace(open_source) {
                actions.insert(0, previous);
            }
        }
        let state = self.state.clone();
        let on_dismiss = window.handler_for(&overlay, move |overlay, window, cx| overlay.dismiss_content(&state, window, cx));
        components::book_overlay(format!("book-overlay-{}", book.key()), &self.state, headline, body, primary, actions, on_dismiss, window, cx)
    }
}

impl BookCommands {
    pub(crate) fn show_menu(&self, mut books: Vec<BookCardRow>, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
        let Some(host) = self.ui.context_menu().upgrade() else { return };
        let mut seen = HashSet::new();
        books.retain(|book| seen.insert(book.key()));
        let commands = self.clone();
        self.ui.cancel_menu_request(cx);
        window.defer(cx, move |window, cx| {
            if books.len() == 1 {
                host.update(cx, |host, cx| host.dismiss_in(window, cx));
                let book = books.remove(0);
                let _ = commands.ui.session().update(cx, |session, cx| {
                    let request = commands.ui.backend().book_source_detail(book.source);
                    session.book_detail_request = Some(cx.spawn_in(window, async move |session, window| {
                        let detail = request.await;
                        let _ = session.update_in(window, |session, window, cx| {
                            session.book_detail_request = None;
                            match detail {
                                Ok(detail) => host.update(cx, |host, cx| host.show_content(move |window, cx| BookOverlay::build(book, commands, detail, window, cx), window, cx)),
                                Err(error) => notify_error("book-overlay-details-error", user_facing_error(&error, text!(browse::could_not_load_book_details_please_try_again)), window, cx),
                            }
                        });
                    }));
                });
            } else {
                let actions = commands.selection_actions(books, cx);
                host.update(cx, |host, cx| host.show(position, window, cx, move |menu| actions.iter().fold(menu, |menu, action| action.menu_item(menu))));
            }
        });
    }
}
