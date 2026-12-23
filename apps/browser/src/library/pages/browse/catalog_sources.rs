//! Custom catalogs share the root paginator with the curated catalog.
use super::navigator::BrowseNavigator;
use crate::ui::{NameEntry, notify_error};
use gpui::{Context, Entity, Focusable, Window};
use gpui_component::input::Input;
use gpui_component::{Disableable, IconName, WindowExt};
use library_backend::catalog::{self, SavedCatalog};
use library_model::{BrowseLocation, BrowsePathSegment, BrowseRow};
use ui_components as components;

pub(super) struct CatalogSources {
    navigator: Entity<BrowseNavigator>,
    pub(super) feeds: Vec<SavedCatalog>,
    form: Option<NameEntry>,
    request: u64,
}

impl CatalogSources {
    pub(super) fn new(navigator: Entity<BrowseNavigator>, cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |sources, cx| {
            let result = catalog::saved().await;
            let _ = sources.update(cx, |sources, cx| {
                match result {
                    Ok(feeds) => {
                        sources.feeds = feeds;
                        sources.publish(cx);
                    }
                    Err(error) => log::warn!("Could not load saved catalogs: {error}"),
                }
                cx.notify();
            });
        })
        .detach();
        Self { navigator, feeds: Vec::new(), form: None, request: 0 }
    }

    fn select(&self, feed: &SavedCatalog, cx: &mut Context<Self>) {
        let path = vec![BrowsePathSegment { id: BrowseLocation::RemoteCatalog(feed.key), name: feed.name.clone() }];
        self.navigator.update(cx, |navigator, cx| navigator.open_catalog(path, cx));
    }

    fn publish(&self, cx: &mut Context<Self>) {
        self.navigator.update(cx, |navigator, cx| {
            navigator.custom_catalogs =
                self.feeds.iter().map(|feed| BrowseRow { id: BrowseLocation::RemoteCatalog(feed.key), page_turn: None, name: feed.name.clone(), path: None, book_count: 0, downloaded_book_count: 0, size_bytes: None }).collect();
            if navigator.destination.path.is_empty() {
                navigator.refresh(cx);
            }
        });
    }

    fn open_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = NameEntry::new("", "OPDS feed address", window, cx, Self::submit);
        let focus = form.input.focus_handle(cx);
        self.form = Some(form);
        self.request += 1;
        let sources = cx.entity();
        window.open_dialog(cx, move |dialog, window, cx| {
            let sources_ref = sources.read(cx);
            let Some(form) = &sources_ref.form else { return dialog };
            let submit = components::dialog_confirm_button("save-opds-catalog", if form.saving { "Loading…" } else { "Add catalog" }, Some("enter"))
                .disabled(!form.ready(cx))
                .on_click(window.listener_for(&sources, |sources, _, window, cx| sources.submit(window, cx)));
            let cancel = sources.clone();
            let dialog = form.dialog(dialog, "Add OPDS catalog", Input::new(&form.input).disabled(form.saving), window).on_cancel(move |_, _, cx| {
                cancel.update(cx, |sources, cx| {
                    if sources.form.as_ref().is_some_and(|form| form.saving) {
                        return false;
                    }
                    sources.form = None;
                    sources.request += 1;
                    cx.notify();
                    true
                })
            });
            form.finish_dialog(dialog, "cancel-opds-catalog", submit, components::browser_theme(cx))
        });
        focus.focus(window, cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        if form.saving {
            return;
        }
        // Feed URLs can exceed the file-name limit used by NameEntry::submit.
        let address = form.input.read(cx).value().trim().to_owned();
        if address.is_empty() {
            return;
        }
        form.error = None;
        form.saving = true;
        cx.notify();
        let request = self.request;
        cx.spawn_in(window, async move |sources, cx| {
            let result = catalog::add(address).await;
            let _ = sources.update_in(cx, |sources, window, cx| {
                match result {
                    Ok(feed) => {
                        sources.feeds.retain(|previous| previous.key != feed.key);
                        sources.feeds.push(feed.clone());
                        sources.publish(cx);
                        if sources.request == request {
                            sources.select(&feed, cx);
                            sources.form = None;
                            window.close_dialog(cx);
                        }
                    }
                    Err(error) => {
                        if sources.request == request {
                            if let Some(form) = &mut sources.form {
                                form.saving = false;
                                form.error = Some(components::user_facing_error(&error, "Could not load this OPDS catalog").into());
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn remove(&mut self, feed: SavedCatalog, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |sources, cx| {
            let result = catalog::remove(feed.key).await;
            let _ = sources.update_in(cx, |sources, window, cx| {
                match result {
                    Ok(()) => {
                        sources.feeds.retain(|item| item.key != feed.key);
                        sources.publish(cx);
                        if sources.navigator.read(cx).destination.path.iter().any(|part| part.id == BrowseLocation::RemoteCatalog(feed.key)) {
                            sources.navigator.update(cx, |navigator, cx| navigator.open_path(Vec::new(), cx));
                        }
                    }
                    Err(error) => notify_error("remove-opds-catalog", components::user_facing_error(&error, "Could not remove this catalog"), window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn add_button(sources: &Entity<Self>, window: &Window) -> components::Button {
        components::icon_button("add-catalog", "Add catalog", IconName::Plus).on_click(window.listener_for(sources, |sources, _, window, cx| sources.open_add(window, cx)))
    }
}
