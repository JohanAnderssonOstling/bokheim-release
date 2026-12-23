//! EPUB document surface, direct annotation creation, and table/image context menu.

use crate::epub::EpubDocument;
use crate::shell::chrome;
use crate::shell::context_sheet::{ContextAction, ContextActions, ContextCommand};
use crate::shell::reader::ReaderView;
use crate::shell::reader::articles::{ArticleReader, wikipedia};
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, DispatchPhase, Entity, IntoElement, LongPressEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window, px};
use gpui_component::menu::{ContextMenuExt, OpenContextMenu};
use html::export::TableExportFormat;
use ui_components as components;
use ui_text::text;

impl EpubDocument {
    pub(crate) fn render_document(&self, entity: Entity<ReaderView>, horizontal_margin: f32, vertical_margin: f32, mobile: bool, cx: &mut Context<ReaderView>) -> AnyElement {
        let renderer = &self.renderer;

        let context_target = entity.clone();
        let movement_target = entity.downgrade();
        let keyboard_target = entity.clone();
        renderer.update(cx, |view, cx| {
            view.set_touch_selection_only(mobile);
            view.set_reading_ruler_margins(horizontal_margin, vertical_margin, cx);
        });
        let document = components::reader_content()
            .relative()
            .id("epub-reader-document")
            .px(px(horizontal_margin))
            .py(px(vertical_margin))
            .child(renderer.clone())
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        // The renderer consumes selection drags during bubbling.
                        // Observe movement in capture, including outside the document.
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                let _ = movement_target.update(cx, |reader, _| reader.document.epub_mut().word_click.moved(event.position));
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .on_click(cx.listener(|reader, event, window, cx| {
                if chrome::is_page_tap(event) {
                    reader.handle_document_tap(event.position(), None, window, cx);
                }
            }))
            // Resolve the clicked word before the context-menu wrapper. A click
            // within the selection keeps it; another word retargets the menu.
            .capture_any_mouse_down(cx.listener(|reader, event: &MouseDownEvent, window, cx| {
                if components::uses_mobile_reader_controls(window) && event.button == MouseButton::Left {
                    reader.dismiss_selection(cx);
                    return;
                }
                reader.document.epub_mut().word_click.begin(event);
                if event.button == MouseButton::Left {
                    // Keep capture running so the context menu can dismiss itself.
                    reader.dismiss_selection(cx);
                    return;
                }
                if event.button != MouseButton::Right {
                    return;
                }
                if reader.document.epub().renderer.read(cx).content_at(event.position).equation {
                    return;
                }
                let renderer = &reader.document.epub().renderer;
                if !renderer.read(cx).selection_contains(event.position) {
                    renderer.update(cx, |view, cx| view.select_word_at(event.position, cx));
                }
                if reader.open_passage_context(event.position, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_any_mouse_up(cx.listener(|reader, event, window, cx| reader.document.epub_mut().finish_word_click(event, window, cx)))
            .capture_long_press(cx.listener(|reader, event: &LongPressEvent, window, cx| {
                if reader.document.epub_mut().begin_touch_selection(event, cx) {
                    reader.dismiss_context_actions(cx);
                    reader.close_annotation_editor(cx);
                    reader.controls.set_chrome_visible(false, cx);
                    reader.focus_document(window, cx);
                    window.prevent_default();
                    cx.notify();
                    cx.stop_propagation();
                } else if reader.open_passage_context(event.position, window, cx) {
                    cx.stop_propagation();
                }
            }));
        if mobile {
            document.on_action(cx.listener(|reader, _: &OpenContextMenu, window, cx| reader.open_keyboard_context_sheet(window.mouse_position(), cx))).into_any_element()
        } else {
            document
                .context_menu(move |menu, window, cx| {
                    let position = window.mouse_position();
                    context_target.read(cx).context_actions_at(position, cx).popup(menu, &context_target, window)
                })
                .keyboard_menu(move |menu, window, cx| keyboard_target.read(cx).keyboard_context_actions(window.mouse_position(), cx).popup(menu, &keyboard_target, window))
                .into_any_element()
        }
    }

    fn finish_word_click(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut App) {
        if !self.word_click.finish(event) || components::uses_mobile_reader_controls(window) {
            return;
        }
        let position = event.position;
        let renderer = self.renderer.clone();
        // Complete the pointer sequence before selecting; preserve double-clicks.
        window.defer(cx, move |_, cx| {
            renderer.update(cx, |view, cx| view.select_element_at(position, cx));
        });
    }
}

impl ReaderView {
    pub(crate) fn open_passage_context(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if components::uses_mobile_reader_controls(window) {
            let actions = self.context_actions_at(position, cx);
            self.show_context_sheet(actions, cx);
            true
        } else if self.document.epub().renderer.read(cx).has_text_selection() {
            let hit = self.document.epub().renderer.read(cx).content_at(position);
            if hit.table || hit.image || hit.equation || self.document.epub().renderer.read(cx).link_href_at(position).is_some() {
                return false;
            }
            self.document.epub_mut().touch_selection.active = true;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(crate) fn open_link_in_new_window(&mut self, href: String, window: &mut Window, cx: &mut Context<Self>) {
        let result = if let Some((article, fragment)) = wikipedia::article_link(&href) {
            ArticleReader::open_window(article, fragment, self.library.clone(), self.locator.clone(), window, cx)
        } else if url::Url::parse(&href).is_ok_and(|url| matches!(url.scheme(), "https" | "http" | "mailto" | "tel")) {
            cx.open_url(&href);
            return;
        } else if self.document.is_durable() {
            crate::windows::open_book_window(self.locator.clone(), self.title.clone(), href.into(), self.library.clone(), window, cx)
        } else {
            return;
        };
        if let Err(error) = result {
            log::error!("could not open link in new window: {error}");
        }
    }

    pub(crate) fn keyboard_context_actions(&self, pointer: Point<Pixels>, cx: &App) -> ContextActions {
        let position = self.document.epub().renderer.read(cx).selection_bounds().map(|bounds| bounds.center()).unwrap_or(pointer);
        self.context_actions_at(position, cx)
    }

    pub(crate) fn context_actions_at(&self, position: Point<Pixels>, cx: &App) -> ContextActions {
        let mut actions = self.selection_context_actions(false, cx);
        let renderer = &self.document.epub().renderer;
        if crate::windows::native_windows_available()
            && let Some(href) = renderer.read(cx).link_href_at(position)
        {
            actions.add_section(vec![ContextAction { label: text!(browse::open_in_new_window), icon: "icons/arrow-square-out.svg", command: ContextCommand::OpenLinkInNewWindow(href) }]);
        }
        let hit = renderer.read(cx).content_at(position);
        if hit.table {
            actions.add_section(vec![
                ContextAction { label: text!(common::copy_table_as_markdown), icon: "icons/markdown-logo.svg", command: ContextCommand::CopyTable { position, format: TableExportFormat::Markdown } },
                ContextAction { label: text!(common::copy_table_as_unstyled_html), icon: "icons/file-html.svg", command: ContextCommand::CopyTable { position, format: TableExportFormat::Html } },
                ContextAction { label: text!(common::copy_table_as_styled_html), icon: "icons/file-html.svg", command: ContextCommand::CopyTable { position, format: TableExportFormat::AuthoredHtml } },
            ]);
        }
        if hit.image {
            let mut image_actions = vec![ContextAction { label: text!(common::open_image), icon: "icons/image.svg", command: ContextCommand::OpenImage(position) }];
            if components::image_copying_available() {
                image_actions.push(ContextAction { label: text!(common::copy_image), icon: "icons/copy.svg", command: ContextCommand::CopyImage(position) });
            }
            if components::image_saving_available() {
                image_actions.push(ContextAction { label: text!(common::save_image), icon: "icons/arrow-down.svg", command: ContextCommand::SaveImage(position) });
            }
            actions.add_section(image_actions);
        }
        if hit.equation {
            actions.add_section(vec![ContextAction { label: text!(reader::copy_as_latex), icon: "icons/function.svg", command: ContextCommand::CopyEquationLatex(position) }]);
        }
        actions
    }

    pub(crate) fn open_keyboard_context_sheet(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let actions = self.keyboard_context_actions(pointer, cx);
        self.show_context_sheet(actions, cx);
    }
}
