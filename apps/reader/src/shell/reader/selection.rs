//! Reader actions use passages and selected text supplied by either renderer.

use super::{Document, ReaderView};
use crate::shell::annotations::{controller::Passage, copy::copy_link};
use crate::shell::context_sheet::{ContextAction, ContextActions, ContextCommand};
use crate::shell::lookups::popup::SelectedText;
use dictionary::can_lookup;
use gpui::{App, Context, Window};
use ui_text::text;

impl ReaderView {
    pub(crate) fn open_selection_context_sheet(&mut self, cx: &mut Context<Self>) {
        let actions = self.selection_context_actions(true, cx);
        self.show_context_sheet(actions, cx);
    }

    pub(crate) fn show_context_sheet(&mut self, actions: ContextActions, cx: &mut Context<Self>) {
        if let Document::Epub(document) = &mut self.document
            && document.renderer.read(cx).has_text_selection()
        {
            document.reset_selection_interaction();
            document.touch_selection.active = true;
            self.dismiss_context_actions(cx);
        } else if !actions.is_empty() {
            self.context_sheet = Some(actions);
        } else {
            return;
        }
        self.controls.set_chrome_visible(false, cx);
        cx.notify();
    }

    pub(crate) fn selection_context_actions(&self, mobile: bool, cx: &App) -> ContextActions {
        let Some(SelectedText { text, .. }) = self.selected_text(cx) else { return ContextActions::default() };
        let durable = self.document.is_durable();
        let epub = matches!(self.document, Document::Epub(_));
        let mut selection = Vec::new();
        if durable {
            selection.push(ContextAction { label: text!(reader::annotate), icon: "icons/replace.svg", command: ContextCommand::AnnotateSelection });
        }
        if can_lookup(&text) {
            selection.push(ContextAction { label: text!(reader::lookup), icon: "icons/search.svg", command: ContextCommand::LookupSelection });
        }
        selection.push(ContextAction { label: text!(reader::translate), icon: "icons/translate.svg", command: ContextCommand::TranslateSelection });
        selection.push(ContextAction {
            label: if epub && !mobile { text!(reader::copy_markdown) } else { text!(common::copy) },
            icon: "icons/copy.svg",
            command: if epub && mobile { ContextCommand::CopySelectionPlainText } else { ContextCommand::CopySelection },
        });
        if durable && !mobile {
            selection.push(ContextAction { label: text!(reader::copy_link), icon: "icons/link-simple.svg", command: ContextCommand::CopySelectionWithSource });
        }
        let mut actions = ContextActions::default();
        actions.add_section(selection);
        actions
    }

    fn selected_passages(&self, cx: &App) -> Option<Vec<Passage>> {
        let passages = match &self.document {
            Document::Comic(_) => return None,
            Document::Epub(document) => {
                let (cfi, text) = document.renderer.read(cx).selected_passage()?;
                vec![Passage { anchor: document.book.annotation_anchor(cfi), text }]
            }
            Document::Pdf(document) => document.read(cx).selected_passages().map(Into::into).collect::<Vec<_>>(),
        };
        (!passages.is_empty()).then_some(passages)
    }

    pub(crate) fn selected_text(&self, cx: &App) -> Option<SelectedText> {
        match &self.document {
            Document::Comic(_) => None,
            Document::Epub(document) => {
                let renderer = document.renderer.read(cx);
                Some(SelectedText { text: renderer.selected_passage()?.1 })
            }
            Document::Pdf(document) => {
                let pdf = document.read(cx);
                pdf.has_text_selection().then(|| SelectedText { text: pdf.selection_text() })
            }
        }
    }

    pub(crate) fn annotate_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(passages) = self.selected_passages(cx) else { return };
        self.create_annotations(passages, window, cx);
    }

    pub(crate) fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let copied = match &self.document {
            Document::Epub(document) => document.renderer.update(cx, |view, cx| view.copy_selection_as_markdown(cx)),
            Document::Pdf(document) => document.update(cx, |pdf, cx| pdf.copy_selection(cx)),
            Document::Comic(_) => false,
        };
        if copied {
            self.dismiss_selection(cx);
        }
    }

    pub(crate) fn dismiss_selection(&mut self, cx: &mut Context<Self>) -> bool {
        self.dismiss_context_actions(cx);
        match &mut self.document {
            Document::Comic(_) => return false,
            Document::Epub(document) => {
                if !document.touch_selection.active && !document.renderer.read(cx).has_text_selection() {
                    return false;
                }
                // A mouse press starts its word-click sequence before clearing
                // the previous range, so preserve that sequence here.
                document.touch_selection = Default::default();
                document.renderer.update(cx, |view, cx| view.clear_text_selection(cx));
            }
            Document::Pdf(document) => {
                if !document.read(cx).has_text_selection() {
                    return false;
                }
                document.update(cx, |pdf, cx| pdf.clear_text_selection(cx));
            }
        }
        true
    }

    pub(crate) fn copy_selection_with_source(&mut self, cx: &mut Context<Self>) {
        if !self.document.is_durable() {
            return;
        }
        let Some(passage) = self.selected_passages(cx).and_then(|passages| passages.into_iter().next()) else { return };
        copy_link(&self.locator, passage.anchor, cx);
        if matches!(self.document, Document::Epub(_)) {
            self.dismiss_selection(cx);
        }
    }
}
