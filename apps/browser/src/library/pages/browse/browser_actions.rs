//! Opens the embedded browser from the catalog.
use crate::library::services::LibraryContext;
use crate::ui::notify_error;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Window};
use gpui_component::IconName;
use library_backend::LibraryClient;
use ui_components::{self as components, user_facing_error};
use ui_text::text;

pub(super) struct BrowserActions {
    library: LibraryClient,
    browser_available: bool,
}

impl BrowserActions {
    pub(super) fn new(ui: LibraryContext, cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |actions, cx| {
            let available = crate::library::services::browser::available().await;
            let _ = actions.update(cx, |actions, cx| {
                actions.browser_available = available;
                cx.notify();
            });
        })
        .detach();
        Self { library: ui.backend().clone(), browser_available: false }
    }

    fn open_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let library = self.library.clone();
        let preferences = crate::preferences::current_browsing_preferences(cx);
        cx.spawn_in(window, async move |actions, cx| {
            if let Err(error) = crate::library::services::browser::open(library, preferences).await {
                let fallback = "";
                #[cfg(not(target_arch = "wasm32"))]
                let fallback = if std::iter::successors(Some(error.as_ref() as &(dyn std::error::Error + 'static)), |error| error.source()).any(|cause| cause.is::<embedded_browser::WebViewMissing>()) {
                    text!(common::the_system_browser_component_is_missing_install_webkitgtk_4_1_then_reopen)
                } else {
                    fallback
                };
                let _ = actions.update_in(cx, |_, window, cx| notify_error("browser-open-error", format!(text!(browse::could_not_open_the_browser), user_facing_error(&error, fallback)), window, cx));
            }
        })
        .detach();
    }

    /// Opens the browser directly where a browser window is available.
    pub(crate) fn render_browser_trigger(actions: &Entity<Self>, window: &Window, cx: &App) -> Option<AnyElement> {
        actions
            .read(cx)
            .browser_available
            .then(|| components::icon_button("catalog-open-browser", text!(browse::open_browser), IconName::Globe).on_click(window.listener_for(actions, |actions, _, window, cx| actions.open_browser(window, cx))).into_any_element())
    }
}
