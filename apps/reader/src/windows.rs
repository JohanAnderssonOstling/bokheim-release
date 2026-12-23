//! Additional native reader windows.

use std::rc::Rc;

use gpui::{AnyView, App, AppContext, Entity, Render, Window, div, prelude::*};
use gpui_component::{Root, WindowExt, notification::Notification};
use book_model::{BookLocation, ReaderDestination};
use library_model::BookLocator;
use ui_text::text;

use crate::{PreparedBook, ReaderPreparation};

pub(crate) fn native_windows_available() -> bool {
    !cfg!(any(target_arch = "wasm32", target_os = "android", target_os = "ios", feature = "mobile", feature = "kobo"))
}

/// Renders the dialog layer, which in the main window the shell renders.
struct ReaderWindow(AnyView);

impl Render for ReaderWindow {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone()).children(Root::render_dialog_layer(window, cx)).children(Root::render_notification_layer(window, cx))
    }
}

pub(crate) fn open_reader_window<V: Render + 'static>(title: String, parent: &Window, cx: &mut App, build: impl FnOnce(&mut Window, &mut App) -> Result<Entity<V>, String>) -> Result<(), String> {
    let bounds = gpui::Bounds::centered(None, parent.viewport_size(), cx);
    let mut build_error = None;
    cx.open_window(
        gpui::WindowOptions {
            window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions { title: Some(title.into()), ..Default::default() }),
            app_id: Some("se.bokheim.Bokheim".into()),
            focus: true,
            ..Default::default()
        },
        |window, cx| {
            let reader = match build(window, cx) {
                Ok(reader) => reader.into(),
                Err(error) => {
                    build_error = Some(error);
                    window.remove_window();
                    gpui::AnyView::from(cx.new(|_| gpui::Empty))
                }
            };
            let content = cx.new(|_| ReaderWindow(reader));
            cx.new(|cx| Root::new(content, window, cx))
        },
    )
    .map(|_| ())
    .map_err(|error| error.to_string())?;
    build_error.map_or(Ok(()), Err)
}

pub(crate) fn open_book_window(locator: BookLocator, title: String, target: BookLocation, library: library_backend::LibraryClient, parent: &Window, cx: &mut App) -> Result<(), String> {
    let preparation = ReaderPreparation::new(parent, cx);
    let source = parent.window_handle();
    cx.spawn(async move |cx| {
        let result = preparation.load(locator, title.clone(), &library, Some(ReaderDestination::Target(target)), cx).await;
        let _ = source.update(cx, move |_, parent, cx| {
            let result = match result {
                Ok((locator, PreparedBook::Document(prepared))) => open_reader_window(title.clone(), parent, cx, move |window, cx| {
                    prepared
                        .create(
                            locator,
                            title,
                            library,
                            Rc::new(|window, _| window.remove_window()),
                            #[cfg(feature = "kobo")]
                            None,
                            window,
                            cx,
                        )
                        .map_err(|error| error.user_message(text!(reader::could_not_open_this_book_try_opening_it_again_or_download_another)).to_owned())
                }),
                Ok((_, PreparedBook::Audiobook(_))) => Err("expected a document for a reader window".to_owned()),
                Err(error) => Err(error.user_message(text!(reader::could_not_open_this_book_try_opening_it_again_or_download_another)).to_owned()),
            };
            if let Err(error) = result {
                parent.push_notification(Notification::error(error), cx);
            }
        });
    })
    .detach();
    Ok(())
}
