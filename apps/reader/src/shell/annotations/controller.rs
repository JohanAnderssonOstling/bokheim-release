//! Annotation session coordination and transient editing state.

use crate::shell::reader::ReaderView;
use annotation_editor::{AnnotationEditor, Completion, EditorEvent};
use book_model::{AnnotationAnchor, PdfAnnotationAnchor};
use gpui::{App, AppContext, Context, Entity, Window};
use library_backend::Annotation;
use pdf_view_gpui::PdfSelectionSnapshot;
use skrift_column_paginator::{FrameGeometryCacheKey, RendererAnnotation};

use super::recurring::{Occurrence, annotation_specificity};
use super::scopes::RecurringEditorContext;
use super::session::AnnotationSession;
use std::collections::HashSet;

/// A passage has a document anchor; its geometry is resolved by the renderer.
#[derive(Clone)]
pub(crate) struct Passage {
    pub(crate) anchor: AnnotationAnchor,
    pub(crate) text: String,
}

impl From<PdfSelectionSnapshot> for Passage {
    fn from(selection: PdfSelectionSnapshot) -> Self {
        let rects = selection.rects;
        Self { anchor: AnnotationAnchor::Pdf(PdfAnnotationAnchor::new(selection.page_index as u32, rects)), text: selection.text }
    }
}

#[derive(Default)]
pub(crate) struct PageMatches {
    pub(crate) page: Option<(usize, FrameGeometryCacheKey)>,
    pub(crate) revision: u64,
}

pub(crate) struct EditorSelection {
    pub(crate) overlay: String,
    pub(crate) passage: Option<Passage>,
}

/// One owner for the annotation session and the editor state around it.
pub(crate) struct AnnotationController {
    pub(crate) session: AnnotationSession,
    pub(crate) occurrences: Vec<Occurrence>,
    pub(crate) recurring_page: PageMatches,
    pub(crate) editor: Option<EditorSelection>,
    /// The selected annotation's ID. It may be ahead of the session snapshot
    /// until the reload after its creation arrives.
    pub(crate) selected: Option<String>,
    pub(crate) editing: Option<Entity<AnnotationEditor>>,
    /// The passage of a library text hit the book was opened at.
    pub(crate) text_hit: Option<RendererAnnotation>,
}

impl AnnotationController {
    pub(crate) fn new(session: AnnotationSession) -> Self {
        Self { session, occurrences: Vec::new(), recurring_page: PageMatches::default(), editor: None, selected: None, editing: None, text_hit: None }
    }

    /// Writes the open editor's note and closes it.
    pub(crate) fn save(&mut self, cx: &mut App) {
        if let Some(editor) = &self.editing {
            editor.update(cx, |editor, cx| editor.finish(Completion::Dismiss, cx));
        }
    }

    pub(crate) fn select(&mut self, annotation: Annotation, window: &mut Window, cx: &mut Context<ReaderView>) {
        self.save(cx);
        self.selected = Some(annotation.id.clone());
        self.editing = (!annotation.is_external_pdf_annotation()).then(|| {
            let editor = cx.new(|cx| AnnotationEditor::new(self.session.library(), annotation, false, window, cx));
            cx.observe(&editor, |_, _, cx| cx.notify()).detach();
            cx.subscribe_in(&editor, window, |reader, editor, event: &EditorEvent, window, cx| reader.annotation_editor_event(editor, event, window, cx)).detach();
            editor
        });
    }

    pub(crate) fn close(&mut self, cx: &mut App) -> bool {
        self.save(cx);
        let changed = self.selected.take().is_some() || self.editing.is_some();
        self.editing = None;
        self.editor = None;
        changed
    }

    fn annotation_id<'a>(&'a self, overlay: &'a str) -> &'a str {
        self.occurrences.iter().find(|occurrence| occurrence.id == overlay).map_or(overlay, |occurrence| occurrence.annotation_id.as_str())
    }

    /// Keep the clicked passage when switching between overlapping notes.
    pub(crate) fn resolve_selection(&mut self, id: String, local_passage: Option<Passage>) -> String {
        let occurrence = self.occurrences.iter().find(|occurrence| occurrence.id == id);
        let selected = occurrence.map_or_else(|| id.clone(), |occurrence| occurrence.annotation_id.clone());
        self.editor = Some(EditorSelection { overlay: id, passage: occurrence.map(|occurrence| occurrence.passage.clone()).or(local_passage) });
        selected
    }

    pub(crate) fn preferred_overlay(&self, anchor: &str, exclude: Option<&str>, overlapping: Vec<String>) -> Option<String> {
        let style = self.session.annotation(exclude.unwrap_or(self.annotation_id(anchor))).map(|annotation| &annotation.style);
        overlapping
            .into_iter()
            .chain(std::iter::once(anchor.to_owned()))
            .filter_map(|overlay| {
                let id = self.annotation_id(&overlay);
                let annotation = self.session.annotation(id)?;
                if Some(id) == exclude || annotation.is_bookmark() || annotation.is_external_pdf_annotation() {
                    return None;
                }
                Some(((Some(&annotation.style) != style, annotation_specificity(annotation)), overlay))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, overlay)| overlay)
    }

    pub(crate) fn active_overlay(&self, overlapping: &[String]) -> Option<String> {
        let id = self.selected.as_ref()?;
        Some(self.occurrences.iter().find(|occurrence| occurrence.annotation_id == *id && overlapping.contains(&occurrence.id)).map_or_else(|| id.clone(), |occurrence| occurrence.id.clone()))
    }

    /// Shared candidate policy; document renderers decide whether a saved location or
    /// chapter scope applies to the passage being edited.
    pub(crate) fn editor_context(&self, annotation: &Annotation, overlapping: Vec<String>, chapter_available: bool, include: impl Fn(&Passage, &Annotation, bool) -> bool) -> RecurringEditorContext {
        let passage = self.editor.as_ref().and_then(|editor| editor.passage.as_ref());
        let text = passage.map_or(annotation.exact_text.as_str(), |passage| passage.text.as_str());
        let matching = self.session.recurring().matching_ids(text).collect::<HashSet<_>>();
        let mut local_ids = overlapping.iter().map(|id| self.annotation_id(id)).collect::<HashSet<_>>();
        for candidate in self.session.annotations() {
            if candidate.id == annotation.id || (!local_ids.contains(candidate.id.as_str()) && passage.is_some_and(|passage| include(passage, candidate, matching.contains(candidate.id.as_str())))) {
                local_ids.insert(candidate.id.as_str());
            }
        }
        self.session.editor_context(&matching, &local_ids, chapter_available, annotation)
    }
}
