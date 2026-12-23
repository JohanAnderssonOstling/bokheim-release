//! Annotation workflows shared by document readers.
use super::{Document, ReaderView};
use crate::epub::render::annotation_projection as epub_annotations;
use crate::pdf::render::annotation_projection as pdf_annotations;
use crate::settings::ListTab;
use crate::shell::annotations::controller::{EditorSelection, Passage};
use crate::shell::annotations::projection;
use crate::shell::annotations::session::{new_annotation, new_bookmark, now_millis};
use crate::shell::sidebar::model::ChapterGroups;
use annotation_editor::{AnnotationEditor, Completion, EditorEvent};
use book_model::{AnnotationAnchor, NormalizedRect, PdfAnnotationAnchor, RecurringScope, layout_fraction_progress, page_progress};
use gpui::{AnyElement, App, AppContext, Context, Entity, ParentElement, Window};
use gpui_component::WindowExt;
use gpui_component::dialog::DialogButtonProps;
use gpui_component::input::{Input, InputState};
use library_backend::Annotation;
use skrift_column_paginator::{AnnotationStyle, RendererAnnotation, RendererCommand};
use std::collections::HashMap;
use ui_components as components;
use ui_text::text;

impl ReaderView {
    pub(crate) fn load_reader_state(&mut self, cx: &mut Context<Self>) {
        if !self.document.is_durable() {
            return;
        }
        self.annotations.session.reload(matches!(self.document, Document::Pdf(_)), cx);
    }

    /// Mark the whole passage of a library text hit, as a highlight no annotation owns.
    pub(crate) fn show_text_hit(&mut self, cfi_range: String, exact_text: String, cx: &mut Context<Self>) {
        let color = [255, 213, 79, ui_components::READER_ANNOTATION_HIGHLIGHT_ALPHA];
        self.annotations.text_hit = Some(RendererAnnotation { id: "library-text-hit".to_owned(), cfi_range, exact_text, prefix: None, suffix: None, style: AnnotationStyle::Highlight, color });
        self.project_annotations(true, cx);
    }

    pub(crate) fn project_annotations(&mut self, force: bool, cx: &mut Context<Self>) {
        let session = &self.annotations.session;
        match self.document {
            Document::Comic(_) => return,
            Document::Epub(_) => {
                let document = self.document.epub();
                let renderer = document.renderer.read(cx);
                let page = renderer.visible_page_key();
                if force || self.annotations.recurring_page.page != page || self.annotations.recurring_page.revision != session.revision {
                    self.annotations.recurring_page.page = page;
                    self.annotations.recurring_page.revision = session.revision;
                    self.annotations.occurrences = if session.recurring_annotations().next().is_none() {
                        Vec::new()
                    } else if let Some(patterns) = session.recurring().patterns() {
                        let document_index = renderer.reading_document().unwrap_or_default();
                        let annotations = session.recurring_annotations().map(|annotation| (annotation.id.as_str(), annotation)).collect::<HashMap<_, _>>();
                        let matches = renderer.match_visible_text(patterns);
                        epub_annotations::matched_page_occurrences(
                            matches.iter().filter_map(|found| {
                                let id = session.recurring().annotation_id(found.pattern)?;
                                Some((*annotations.get(id)?, found))
                            }),
                            self.locator.book_id(),
                            &document.book,
                            &self.toc,
                            document_index,
                        )
                    } else {
                        Vec::new()
                    };
                }
                let mut overlays = projection::project(&self.annotations, |annotation, id, passage| epub_annotations::overlay(annotation, id, passage, &document.book));
                overlays.extend(self.annotations.text_hit.clone());
                document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetAnnotations(overlays), cx));
            }
            Document::Pdf(_) => {
                let document = self.document.pdf();
                self.annotations.occurrences = if session.recurring_annotations().next().is_none() {
                    Vec::new()
                } else {
                    document
                        .read(cx)
                        .annotation_text_layers()
                        .flat_map(|(page, characters)| {
                            let characters = characters.collect::<Vec<_>>();
                            let text = characters.iter().map(|(character, _)| *character).collect::<String>();
                            pdf_annotations::matched_page_occurrences(session.recurring().matching_annotations(&text, session.recurring_annotations()), self.locator.book_id(), page, &characters, |page| self.toc.chapter_at(page))
                        })
                        .collect()
                };
                let overlays = projection::project(&self.annotations, pdf_annotations::overlay);
                document.update(cx, |pdf, cx| pdf.set_annotations(overlays, cx));
            }
        }
        self.sync_active_annotation(cx);
    }

    fn annotation_location(&self, anchor: &AnnotationAnchor, cx: &App) -> (Option<i64>, f32) {
        match &self.document {
            Document::Comic(_) => (None, 0.0),
            Document::Epub(document) => {
                (document.book.annotation_cfi(anchor).and_then(|cfi| self.toc.ordinal_for_cfi(&cfi)).or_else(|| self.toc.ordinal_of_active()).map(|ordinal| ordinal as i64), layout_fraction_progress(document.progress_fraction()))
            }
            Document::Pdf(document) => {
                let page = anchor.pdf_anchor().map_or(0, |anchor| anchor.page_index as usize);
                (self.toc.ordinal_at(page).map(|ordinal| ordinal as i64), page_progress(page, document.read(cx).page_count()))
            }
        }
    }

    pub(crate) fn create_annotations(&mut self, passages: Vec<Passage>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document.is_durable() || passages.is_empty() || matches!(self.document, Document::Comic(_)) {
            return;
        }
        let editor_passage = passages.first().cloned();
        let mut selected = None;
        for passage in passages.into_iter().rev() {
            let (ordinal, progress) = self.annotation_location(&passage.anchor, cx);
            let annotation = new_annotation(self.locator.book_id(), passage.anchor, passage.text, None, ordinal, progress);
            self.annotations.session.save(annotation.clone(), "save reader annotation");
            selected = Some(annotation);
        }
        if let Some(annotation) = selected {
            self.annotations.editor = editor_passage.map(|passage| EditorSelection { overlay: annotation.id.clone(), passage: Some(passage) });
            self.annotations.select(annotation, window, cx);
        }
        self.project_annotations(false, cx);
        cx.notify();
    }

    /// Return true when selection handles navigation.
    pub(crate) fn select_annotation(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(bookmark) = self.annotations.session.annotation(&id).filter(|annotation| annotation.is_bookmark()).cloned() {
            self.name_bookmark(bookmark, window, cx);
            return false;
        }
        let passage = self.annotations.session.annotation(&id).filter(|annotation| annotation.book_id == self.locator.book_id()).and_then(|annotation| {
            let anchor = match &self.document {
                Document::Comic(_) => return None,
                Document::Epub(document) => document.book.annotation_anchor(document.book.annotation_cfi(&annotation.anchor)?),
                Document::Pdf(_) => AnnotationAnchor::Pdf(annotation.anchor.pdf_anchor()?.clone()),
            };
            Some(Passage { anchor, text: annotation.exact_text.clone() })
        });
        let id = self.annotations.resolve_selection(id, passage);
        let Some(annotation) = self.annotations.session.annotation(&id).cloned() else { return false };
        if matches!(self.document, Document::Pdf(_)) && annotation.is_external_pdf_annotation() {
            self.close_annotation_editor(cx);
            let _ = self.navigate_annotation_anchor(&annotation.anchor, cx);
            cx.notify();
            return true;
        }
        self.annotations.select(annotation, window, cx);
        self.project_annotations(false, cx);
        cx.notify();
        false
    }

    pub(crate) fn annotation_editor_event(&mut self, editor: &Entity<AnnotationEditor>, event: &EditorEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.annotations.editing.as_ref().is_some_and(|active| active.entity_id() == editor.entity_id()) {
            return;
        }
        match event {
            EditorEvent::Deleted(id) => {
                let anchor = self.annotations.editor.as_ref().map(|editor| editor.overlay.as_str()).unwrap_or(id);
                if let Some(next) = self.preferred_annotation_overlay(anchor, Some(id), cx) {
                    self.select_annotation(next, window, cx);
                } else {
                    self.close_annotation_editor(cx);
                    self.focus_document(window, cx);
                }
            }
            EditorEvent::Closed { .. } => {
                self.close_annotation_editor(cx);
                self.focus_document(window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn close_annotation_editor(&mut self, cx: &mut Context<Self>) {
        if self.annotations.close(cx) {
            self.sync_active_annotation(cx);
            cx.notify();
        }
    }

    pub(crate) fn delete_annotation(&mut self, id: String, cx: &mut Context<Self>) {
        if self.annotations.session.annotation(&id).is_some_and(Annotation::is_external_pdf_annotation) {
            return;
        }
        // Close first: the editor's note write must not follow the deletion.
        if self.annotations.selected.as_deref() == Some(id.as_str()) {
            self.close_annotation_editor(cx);
        }
        self.annotations.session.delete(id, "delete reader annotation");
        cx.notify();
    }

    pub(crate) fn preferred_annotation_overlay(&self, anchor: &str, exclude: Option<&str>, cx: &App) -> Option<String> {
        self.annotations.preferred_overlay(anchor, exclude, self.overlapping_annotation_ids(anchor, cx))
    }

    pub(crate) fn render_annotation_popup(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editing = self.annotations.editing.as_ref()?;
        let annotation = &editing.read(cx).annotation.clone();
        let chapter_available = match &self.document {
            Document::Comic(_) => return None,
            Document::Epub(_) => self.annotations.editor.as_ref().and_then(|editor| editor.passage.as_ref()).map_or(!annotation.exact_text.trim().is_empty(), |passage| !passage.text.trim().is_empty()),
            Document::Pdf(_) => self.toc.has_entries(),
        };
        let entity = cx.entity();
        let theme = components::browser_theme(cx);
        let extra = (!annotation.is_external_pdf_annotation()).then(|| {
            let context = self.annotations.editor_context(annotation, self.editor_overlay_ids(cx), chapter_available, |passage, candidate, matching| match &self.document {
                Document::Comic(_) => false,
                Document::Epub(document) => epub_annotations::editor_applies(candidate, self.locator.book_id(), &document.book, &self.toc, passage, matching),
                Document::Pdf(_) => pdf_annotations::editor_applies(candidate, self.locator.book_id(), |page| self.toc.chapter_at(page), passage, matching),
            });
            crate::shell::annotations::scopes::controls(annotation, context, &entity, theme)
        });
        Some(annotation_editor::editor_overlay(editing, extra, window, cx))
    }

    pub(crate) fn editor_overlay_ids(&self, cx: &App) -> Vec<String> {
        let Some(anchor) = self.annotations.editor.as_ref().map(|editor| editor.overlay.as_str()).or(self.annotations.selected.as_deref()) else { return Vec::new() };
        self.overlapping_annotation_ids(anchor, cx)
    }

    fn overlapping_annotation_ids(&self, anchor: &str, cx: &App) -> Vec<String> {
        match &self.document {
            Document::Comic(_) => Vec::new(),
            Document::Epub(document) => document.renderer.read(cx).overlapping_annotation_ids(anchor),
            Document::Pdf(document) => document.read(cx).overlapping_annotation_ids(anchor),
        }
    }

    pub(crate) fn sync_active_annotation(&self, cx: &mut Context<Self>) {
        let active = self.annotations.active_overlay(&self.editor_overlay_ids(cx));
        match &self.document {
            Document::Comic(_) => {}
            Document::Epub(document) => document.renderer.update(cx, |view, cx| view.apply(RendererCommand::SetActiveAnnotation(active), cx)),
            Document::Pdf(document) => document.update(cx, |pdf, cx| pdf.set_active_annotation(active, cx)),
        }
    }

    pub(crate) fn annotation_data(&self, tab: ListTab) -> (&[Annotation], Option<&str>) {
        let session = &self.annotations.session;
        let annotations = match tab {
            ListTab::Notes => session.annotations(),
            ListTab::Bookmarks => session.bookmarks(),
            ListTab::Contents | ListTab::Search => &[],
        };
        (annotations, self.annotations.selected.as_deref())
    }
    pub(crate) fn annotation_groups(&self, annotations: &[Annotation]) -> ChapterGroups {
        match &self.document {
            Document::Comic(_) => ChapterGroups::default(),
            Document::Epub(document) => self.toc.epub_chapter_groups(annotations.iter().map(|annotation| {
                let origin = annotation.toc_ordinal.and_then(|ordinal| usize::try_from(ordinal).ok());
                if annotation.recurring_scope() == Some(RecurringScope::Chapter) { document.book.annotation_cfi(&annotation.anchor).and_then(|cfi| self.toc.chapter_for_cfi(&cfi)).or(origin) } else { origin }
            })),
            Document::Pdf(_) => self
                .toc
                .chapter_groups(annotations.iter().map(|annotation| {
                    if annotation.is_bookmark() {
                        annotation.toc_ordinal.and_then(|ordinal| usize::try_from(ordinal).ok())
                    } else {
                        let page = annotation.anchor.pdf_anchor()?.page_index as usize;
                        self.toc.ordinal_at(if annotation.recurring_scope() == Some(RecurringScope::Chapter) { self.toc.chapter_at(page) } else { page })
                    }
                }))
                .with_page_fallback(|index| annotations[index].anchor.pdf_anchor().map(|anchor| anchor.page_index as usize)),
        }
    }
    pub(crate) fn create_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document.is_durable() || !self.toc.loaded {
            return;
        }
        let (anchor, ordinal, progress) = match &self.document {
            Document::Comic(_) => return,
            Document::Epub(document) => {
                let renderer = &document.renderer;
                let Some(cfi) = renderer.read(cx).current_cfi() else { return };
                (document.book.annotation_anchor(cfi.clone()), self.toc.ordinal_for_cfi(&cfi).unwrap_or(0), layout_fraction_progress(document.progress_fraction()))
            }
            Document::Pdf(document) => {
                if document.read(cx).page_count() == 0 {
                    return;
                }
                let position = document.read(cx).source_position();
                let page = position.page_index();
                let anchor = AnnotationAnchor::Pdf(PdfAnnotationAnchor::new(page as u32, vec![NormalizedRect::new(0.0, position.page_y(), 0.0, 0.0)]));
                (anchor, self.toc.bookmark_ordinal_at(page), page_progress(page, document.read(cx).page_count()))
            }
        };
        self.close_annotation_editor(cx);
        self.name_bookmark(new_bookmark(self.locator.book_id(), anchor, ordinal, progress), window, cx);
        if components::uses_mobile_reader_controls(window) {
            self.controls.set_sidebar_open(false, cx);
        }
        cx.notify();
    }
}

impl ReaderView {
    pub(crate) fn activate_sidebar_annotation(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(annotation) = self.annotations.session.annotation(id) else { return };
        let bookmark = annotation.is_bookmark();
        let anchor = annotation.anchor.clone();
        if !bookmark && self.select_annotation(id.to_owned(), window, cx) {
            return;
        }
        let _ = self.navigate_annotation_anchor(&anchor, cx);
    }

    pub(crate) fn copy_sidebar_annotation(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(annotation) = self.annotations.session.annotation(id) else { return };
        crate::shell::annotations::copy::copy_annotation(&self.locator, annotation, cx);
    }

    pub(crate) fn select_sidebar_annotation(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotations.session.annotation(&id).is_some() {
            self.select_annotation(id, window, cx);
        }
    }
}

impl ReaderView {
    /// A bookmark is written only once it has a name; blank names are refused.
    fn name_bookmark(&mut self, bookmark: Annotation, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).default_value(bookmark.bookmark_name().unwrap_or_default().to_owned()));
        let (reader, input) = (cx.entity(), name.clone());
        window.open_alert_dialog(cx, move |dialog, window, _| {
            let (save, cancel, input, bookmark) = (reader.clone(), reader.clone(), input.clone(), bookmark.clone());
            components::confirmation_dialog(dialog, window)
                .title(text!(reader::name_bookmark))
                .child(Input::new(&input))
                .button_props(DialogButtonProps::default().ok_text(text!(reader::save)).cancel_text(text!(common::cancel)).show_cancel(true))
                .on_ok(move |_, window, cx| {
                    let name = input.read(cx).value().trim().to_owned();
                    if name.is_empty() {
                        return false;
                    }
                    save.update(cx, |reader, cx| {
                        if bookmark.bookmark_name() != Some(name.as_str()) {
                            let mut bookmark = bookmark.clone();
                            bookmark.set_bookmark_name(name);
                            bookmark.modified_at = now_millis();
                            reader.annotations.session.save(bookmark, "save reader bookmark");
                        }
                        reader.focus_document(window, cx);
                    });
                    true
                })
                .on_cancel(move |_, window, cx| {
                    cancel.update(cx, |reader, cx| reader.focus_document(window, cx));
                    true
                })
        });
        name.update(cx, |input, cx| input.focus(window, cx));
    }
}

impl ReaderView {
    pub(crate) fn select_annotation_scope(&mut self, scope: Option<RecurringScope>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(passage) = self.annotations.editor.as_ref().and_then(|editor| editor.passage.clone()).filter(|passage| !passage.text.trim().is_empty()) else { return };
        let Some(selected) = self.annotations.editing.as_ref().map(|editor| editor.read(cx).annotation.clone()).filter(|annotation| !annotation.is_external_pdf_annotation()) else { return };
        let (ordinal, progress) = self.annotation_location(&passage.anchor, cx);
        let mut annotation = new_annotation(self.locator.book_id(), passage.anchor, passage.text, scope, ordinal, progress);
        annotation.style = selected.style;
        annotation.color = selected.color;
        self.annotations.session.save(annotation.clone(), "create reader annotation for scope");
        if matches!(self.document, Document::Pdf(_))
            && let Some(editor) = &mut self.annotations.editor
        {
            editor.overlay = annotation.id.clone();
        }
        self.annotations.select(annotation, window, cx);
        self.project_annotations(false, cx);
        cx.notify();
    }

    pub(crate) fn select_editor_annotation(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(annotation) = self.annotations.session.annotation(&id).cloned() else { return };
        self.annotations.select(annotation, window, cx);
        self.project_annotations(false, cx);
        cx.notify();
    }

    pub(crate) fn dismiss_annotation_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &self.annotations.editing {
            editor.update(cx, |editor, cx| editor.finish(Completion::Dismiss, cx));
        } else {
            self.close_annotation_editor(cx);
            self.focus_document(window, cx);
        }
    }
}
