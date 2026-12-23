//! Reader narration interface.
use super::{Document, ReaderView};
use crate::shell::tts;
use audiobook_player::{Playback, PlaybackHost};
use gpui::{App, Context};
use reader_speech::{MAX_CHUNK_CHARS, SpeechEvent};
use std::time::Duration;

mod source;
pub(crate) use source::ReadingSource;
use ui_components::user_facing_error;
use ui_text::text;

impl ReaderView {
    pub(crate) fn chapter_key(&self, cx: &App) -> usize {
        match &self.document {
            Document::Epub(document) => {
                let view = document.renderer.read(cx);
                let cfi = self.tts.current_item().and_then(|index| self.tts.source.text.as_ref()?.location(&self.document, index, cx)).or_else(|| view.current_cfi());
                let cfi = cfi.or_else(|| document.reading_position.as_ref().and_then(|position| document.book.cfi.source_position_cfi(&position.source)));
                let cfi = cfi.as_deref();
                cfi.and_then(|cfi| self.toc.chapter_for_cfi(cfi)).or_else(|| cfi.and_then(|cfi| document.book.cfi.document_index(cfi))).unwrap_or(self.tts.source.text.as_ref().map_or(0, |source| source.section()))
            }
            Document::Pdf(document) => self.toc.chapter_at(document.read(cx).current_page()),
            Document::Comic(_) => 0,
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn chapter_label(&self, key: usize, cx: &App) -> String {
        match &self.document {
            Document::Comic(_) => String::new(),
            Document::Epub(_) => {
                let number = self.toc.chapter_ordinals().iter().position(|chapter| *chapter == key).unwrap_or(self.tts.source.text.as_ref().map_or(0, |source| source.section())) + 1;
                self.toc.title_for_ordinal(key).filter(|title| !title.trim().is_empty()).map_or_else(|| format!(text!(reader::chapter), number = number), |title| format!(text!(reader::chapter_with_title), number = number, title = title))
            }
            Document::Pdf(document) => self.toc.narration_chapter_label(self.tts.source.text.as_ref().map_or_else(|| document.read(cx).current_page(), |source| source.section())),
        }
    }

    pub(crate) fn report_tts_progress(&mut self, cx: &mut Context<Self>) {
        let chapter = self.chapter_key(cx);
        self.tts.progress(chapter, None, cx);
        #[cfg(target_os = "android")]
        if let Some(service) = self.tts.backend.as_ref() {
            let label = self.chapter_label(chapter, cx);
            let media = self.tts.source.media.get_or_insert_with(Default::default);
            if media.title.is_empty() {
                media.title = self.title.clone();
            }
            media.chapter = label;
            media.chapter_key = chapter;
            service.set_media_metadata(media);
        }
    }

    #[cfg(target_os = "android")]
    fn load_tts_media(&mut self, cx: &mut Context<Self>) {
        if self.tts.source.media.is_some() || !self.document.is_durable() {
            return;
        }
        self.tts.source.media = Some(Default::default());
        let library = self.library.clone();
        let locator = self.locator.clone();
        cx.spawn(async move |reader, cx| {
            let detail = library.book_detail(locator.book_id()).await.ok();
            let cover = library.thumbnail(locator.book_id()).await.ok().flatten().unwrap_or_default();
            let _ = reader.update(cx, |reader, cx| {
                if reader.locator == locator
                    && let Some(media) = &mut reader.tts.source.media
                {
                    if let Some(detail) = detail {
                        media.title = detail.book.title;
                        media.author = detail.authors.iter().map(|author| author.name.as_str()).collect::<Vec<_>>().join(", ");
                    }
                    media.cover = cover.into();
                    if reader.tts.is_active() {
                        reader.report_tts_progress(cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn update_tts_chapter_limit(&mut self, cx: &mut Context<Self>) {
        let chapter = self.tts.chapter_limit();
        if let Some(source) = &mut self.tts.source.text
            && source.set_chapter_limit(&self.document, &self.toc, chapter, cx)
            && let Some(speech) = &self.tts.backend
        {
            speech.set_end_fragment(source.end_fragment);
        }
    }

    pub(crate) fn skip_tts_element(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.tts_navigation_changed(cx);
        if !self.tts.is_active() {
            return;
        }
        let Some(source) = &mut self.tts.source.text else { return };
        let Some(index) = tts::adjacent_item(source.current, source.len(), forward) else { return };
        if source.end_fragment.is_some_and(|end| index >= end) {
            Playback::finish_chapter(self, cx);
            return;
        }
        if let Some(speech) = &self.tts.backend {
            let generation = speech.skip_to(index);
            source.select(index);
            self.follow_tts_item(index, generation, cx);
        }
    }

    pub(crate) fn start_tts(&mut self, cx: &mut Context<Self>) {
        if self.tts.source.text.is_none() && self.tts.source.navigation_task.is_none() {
            self.start_tts_from(self.document.reading_section(cx), cx);
        }
    }

    fn start_tts_from(&mut self, start: usize, cx: &mut Context<Self>) {
        if self.lost_narration() {
            self.stop_tts(cx);
            return;
        }
        if let Some(reason) = self.tts.unavailable_reason(cx).map(str::to_owned) {
            self.stop_tts_with_status(reason, cx);
            return;
        }
        let current = self.document.reading_section(cx);
        let Some((section, chapter)) = self.document.reading_candidate(start, &self.toc, cx) else {
            self.stop_tts_with_status(text!(reader::finished), cx);
            return;
        };
        if section != current {
            if self.tts.chapter_limit().is_some_and(|end| chapter > end) {
                Playback::finish_chapter(self, cx);
                return;
            }
            self.document.clear_reading(cx);
            self.document.move_reading(section, cx);
        }
        self.tts.source.revision = self.document.reading_revision(cx);
        self.narration_navigated();
        self.prepare_reading(cx);
        cx.notify();
    }

    pub(crate) fn close_tts_dock(&mut self, cx: &mut Context<Self>) {
        self.controls.narration_dock_open = false;
        self.stop_tts(cx);
    }

    pub(crate) fn stop_tts(&mut self, cx: &mut Context<Self>) {
        self.tts.stop();
        self.document.clear_reading(cx);
        cx.notify();
    }

    pub(crate) fn speech_event(&mut self, event: SpeechEvent, cx: &mut Context<Self>) -> bool {
        self.tts_navigation_changed(cx);
        let Some(speech) = self.tts.backend.as_ref().filter(|speech| self.tts.is_active() && speech.accepts(&event)) else { return !self.tts.is_active() };
        match event {
            SpeechEvent::Requested { generation, index, cursor, max_chars } => {
                let language = self.tts.chunk_language(cx);
                let chunk = self.tts.source.text.as_mut().and_then(|source| source.chunk(&self.document, generation, index, cursor, max_chars, &language, cx));
                speech.provide_chunk(generation, index, cursor, chunk);
                return false;
            }
            SpeechEvent::Started { generation, index, marker } => {
                if let Some(source) = &mut self.tts.source.text
                    && source.started_item(generation, index, marker)
                    && let Some(mut position) = source.follow(&self.document, marker, cx)
                {
                    if matches!(self.document, Document::Epub(_)) {
                        position.entry = self.toc.active_link();
                    }
                    self.save_reading_position(position);
                }
            }
            SpeechEvent::Selected { generation, index } => {
                if let Some(source) = &mut self.tts.source.text {
                    source.select(index);
                }
                self.follow_tts_item(index, generation, cx);
            }
            SpeechEvent::TransportChanged { .. } | SpeechEvent::Stopped { .. } => {}
            SpeechEvent::Finished { .. } => self.finish_tts_source(cx),
            SpeechEvent::Failed { failure, message, .. } => self.stop_tts_with_status(tts::speech_error_message(failure, &message), cx),
        }
        true
    }

    fn resume_tts_source(&mut self, cx: &mut Context<Self>) {
        if self.tts.source.text.as_ref().is_some_and(|source| source.finished) {
            self.finish_tts_source(cx);
        } else {
            self.start_tts(cx);
        }
    }
}

impl ReaderView {
    pub(crate) fn tts_navigation_changed(&mut self, cx: &mut Context<Self>) {
        let revision = self.document.reading_revision(cx);
        if revision == self.tts.source.revision {
            return;
        }
        self.tts.source.revision = revision;
        if !self.tts.is_active() {
            return;
        }
        self.narration_navigated();
        self.document.clear_reading(cx);
        if !self.tts.is_paused() {
            self.schedule_tts(cx);
        }
        cx.notify();
    }

    fn schedule_tts(&mut self, cx: &mut Context<Self>) {
        if self.tts.source.navigation_task.is_some() {
            return;
        }
        let timer = cx.background_executor().timer(if self.tts.source.text.is_some() { Duration::ZERO } else { Duration::from_millis(100) });
        self.tts.source.navigation_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |reader, cx| {
                reader.tts.source.navigation_task = None;
                if reader.tts.is_running() {
                    reader.resume_tts_source(cx);
                }
            });
        }));
    }

    pub(crate) fn tts_source_ready(&mut self, cx: &mut Context<Self>) {
        self.tts_navigation_changed(cx);
        if self.tts.is_running() && self.tts.source.text.is_none() {
            self.schedule_tts(cx);
        }
    }

    pub(crate) fn tts_document_failed(&mut self, message: &(impl operation_failure::Classified + ?Sized), cx: &mut Context<Self>) {
        if self.tts.is_active() && self.tts.source.text.as_ref().is_none_or(|source| source.finished) {
            self.stop_tts_with_status(user_facing_error(message, text!(reader::couldn_t_read_the_next_passage_restart_read_aloud)), cx);
        }
    }

    fn prepared_tts(&mut self, prepared: Result<Option<ReadingSource>, String>, cx: &mut Context<Self>) {
        self.tts.source.navigation_task = None;
        match prepared {
            Ok(Some(mut source)) => {
                let (start, cursor) = source.start();
                let count = source.len();
                source.finished = count == 0;
                self.tts.source.text = Some(source);
                if count == 0 {
                    self.update_tts_chapter_limit(cx);
                    self.schedule_tts(cx);
                    return;
                }
                #[cfg(target_os = "android")]
                self.load_tts_media(cx);
                let speech = match self.start_tts_items(count, start, cursor, cx) {
                    Ok(speech) => speech,
                    Err(error) => {
                        self.stop_tts_with_status(&error, cx);
                        return;
                    }
                };
                let events = speech.events();
                self.tts.connect(speech, events, cx, Self::speech_event);
                self.report_tts_progress(cx);
                self.update_tts_chapter_limit(cx);
            }
            Ok(None) => self.narration_navigated(),
            Err(message) => self.stop_tts_with_status(message, cx),
        }
        cx.notify();
    }

    fn finish_tts_source(&mut self, cx: &mut Context<Self>) {
        if self.lost_narration() {
            self.stop_tts(cx);
            return;
        }
        let limited = self.tts.chapter_limit().is_some();
        let Some(source) = &mut self.tts.source.text else { return };
        source.finished = !limited || source.end_fragment.is_none_or(|end| end >= source.len());
        let next = source.section() + 1;
        if limited && source.end_fragment.is_some() {
            Playback::finish_chapter(self, cx);
        } else if self.tts.is_running() {
            self.start_tts_from(next, cx);
        }
    }

    fn follow_tts_item(&mut self, index: usize, generation: u64, cx: &mut Context<Self>) {
        let language = self.tts.chunk_language(cx);
        let Some(source) = &mut self.tts.source.text else { return };
        if let Some(chunk) = source.chunk(&self.document, generation, index, 0, MAX_CHUNK_CHARS, &language, cx) {
            source.follow(&self.document, chunk.marker, cx);
        }
    }
}

impl PlaybackHost for ReaderView {
    type Source = tts::Narration;
    fn playback(&mut self) -> &mut Playback<tts::Narration> {
        &mut self.tts
    }
    fn prepare_playback(&mut self, cx: &mut Context<Self>) {
        if self.lost_narration() {
            self.tts.backend = None;
            self.narration_navigated();
        }
        self.resume_tts_source(cx);
    }

    fn sync_playback(&mut self, cx: &mut Context<Self>) {
        if self.tts.is_active() {
            self.report_tts_progress(cx);
            self.update_tts_chapter_limit(cx);
        } else {
            self.document.clear_reading(cx);
        }
    }
}
