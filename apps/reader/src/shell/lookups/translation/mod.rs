//! Translation content inside the shared selection popup.
use ui_text::text;

use std::collections::HashMap;

use content_address::BookId;
use gpui::prelude::*;
use gpui::{AnyElement, Context, EventEmitter, IntoElement, Render, Task, Window, div, px, rems};
use gpui_component::{IconName, Theme, popover::Popover, text::TextView};
use language_tags::LanguageTag;
use reader_lookups::{
    Client as LookupClient, parse_language_tag,
    translation::{MAX_SELECTION_BYTES, SELECTION_TOO_LONG, TranslationError},
};
use ui_components as components;

use super::dictionary::lookup_popover;
use crate::settings::ReaderSettings;

mod languages;

enum TranslationState {
    Invalid(&'static str),
    Loading,
    Ready(String),
    Failed(TranslationError),
}

pub(super) struct TranslationPopup {
    lookups: LookupClient,
    book_id: BookId,
    text: String,
    source: Option<LanguageTag>,
    target: LanguageTag,
    state: TranslationState,
    language_picker_open: bool,
    cache: HashMap<(LanguageTag, LanguageTag), String>,
    _request: Task<()>,
}

pub(super) struct LanguagesChanged {
    pub source: Option<LanguageTag>,
    pub target: LanguageTag,
}

impl EventEmitter<LanguagesChanged> for TranslationPopup {}

impl TranslationPopup {
    pub(super) fn new(book_id: BookId, text: String, languages: &[String], cx: &mut Context<Self>) -> Self {
        let lookups = super::client(cx);
        let preferences = ReaderSettings::preferences(cx);
        let target = preferences.translation_language.clone().unwrap_or_else(|| languages::system_languages(cx).remove(0));
        let source = preferences.translation_sources.get(&book_id).cloned().or_else(|| languages.iter().find_map(|tag| parse_language_tag(tag)));
        if preferences.translation_language.is_none() {
            ReaderSettings::update(cx, |preferences| preferences.translation_language = Some(target.clone()));
        }
        let mut popup = Self { lookups, book_id, text, source, target, state: TranslationState::Loading, language_picker_open: false, cache: HashMap::new(), _request: Task::ready(()) };
        popup.translate(cx);
        popup
    }

    fn translate(&mut self, cx: &mut Context<Self>) {
        self._request = Task::ready(());
        self.state = if self.text.len() > MAX_SELECTION_BYTES {
            TranslationState::Invalid(SELECTION_TOO_LONG)
        } else if self.text.trim().is_empty() {
            TranslationState::Invalid(text!(reader::select_some_text_to_translate))
        } else if self.source.is_none() {
            TranslationState::Invalid(text!(reader::choose_the_source_language_to_translate_this_selection))
        } else {
            TranslationState::Loading
        };
        if matches!(self.state, TranslationState::Invalid(_)) {
            cx.notify();
            return;
        }
        let Some(source) = self.source.clone() else { return };
        let target = self.target.clone();
        if let Some(text) = if source == target { Some(self.text.clone()) } else { self.cache.get(&(source.clone(), target.clone())).cloned() } {
            self.state = TranslationState::Ready(text);
        } else {
            let lookups = self.lookups.clone();
            let text = self.text.clone();
            self._request = cx.spawn(async move |this, cx| {
                let result = lookups.translate_selection(text, source.clone(), target.clone()).await;
                let _ = this.update(cx, |this, cx| {
                    if let Ok(text) = &result {
                        if this.cache.len() >= 8
                            && let Some(key) = this.cache.keys().next().cloned()
                        {
                            this.cache.remove(&key);
                        }
                        this.cache.insert((source, target), text.clone());
                    }
                    this.state = result.map_or_else(TranslationState::Failed, TranslationState::Ready);
                    cx.notify();
                });
            });
        }
        cx.notify();
    }

    fn select_language(&mut self, source: bool, code: LanguageTag, cx: &mut Context<Self>) {
        if source {
            if self.source.as_ref() == Some(&code) {
                return;
            }
            self.source = Some(code.clone());
            ReaderSettings::update(cx, |preferences| {
                preferences.translation_sources.insert(self.book_id, code);
            });
        } else {
            if self.target == code {
                return;
            }
            self.target = code;
            ReaderSettings::update(cx, |preferences| preferences.translation_language = Some(self.target.clone()));
        }
        self.translate(cx);
        cx.emit(self.languages());
    }

    pub(super) fn languages(&self) -> LanguagesChanged {
        LanguagesChanged { source: self.source.clone(), target: self.target.clone() }
    }
}

impl TranslationPopup {
    pub(super) fn target_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        languages::picker(false, Some(&self.target), window, cx)
    }

    pub(super) fn header_actions(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let info = Popover::new("translation-info")
            .overlay_closable(!self.language_picker_open)
            .anchor(gpui::Anchor::TopRight)
            .appearance(false)
            .trigger(components::icon_button("translation-info-button", text!(reader::translation_source_and_privacy), IconName::Info))
            .child(lookup_popover(
                components::modal_form_surface(theme)
                    .font_family(Theme::global(cx).font_family.clone())
                    .text_size(Theme::global(cx).font_size)
                    .id("translation-info-content")
                    .w(rems(17.5))
                    .max_w((window.viewport_size().width - px(48.0)).max(px(1.0)))
                    .max_h((window.viewport_size().height - px(48.0)).max(px(1.0)))
                    .overflow_y_scroll()
                    .gap(px(8.0))
                    .child(components::section_title(text!(reader::mymemory)))
                    .child(text!(reader::selected_text_and_the_language_pair_are_sent_directly_to_mymemory_it))
                    .when(self.source.is_some(), |panel| panel.child(components::row(8.0).child(text!(reader::translate_from)).child(languages::picker(true, self.source.as_ref(), window, cx))))
                    .child(components::link_button("translation-privacy", text!(reader::mymemory_privacy_policy), false).on_click(|_, _, cx| cx.open_url("https://mymemory.translated.net/terms-and-conditions"))),
            ));
        div().flex_none().flex().items_center().child(info).into_any_element()
    }
}

impl Render for TranslationPopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .when(self.source.is_none() && self.text.len() <= MAX_SELECTION_BYTES, |panel| panel.child(components::row(8.0).flex_none().child(text!(reader::translate_from)).child(languages::picker(true, self.source.as_ref(), window, cx))))
            .child({
                let results = div().id("translation-results").flex().flex_col().gap(px(8.0));
                match &self.state {
                    TranslationState::Invalid(message) => results.child(*message),
                    state => {
                        let result = match state {
                            TranslationState::Ready(text) => text.clone(),
                            TranslationState::Failed(error) => translation_error_message(error).to_owned(),
                            _ => text!(reader::translating).to_owned(),
                        };
                        results.child(
                            components::row(8.0)
                                .min_w_0()
                                .flex_none()
                                .items_start()
                                .child(div().flex_1().min_w_0().child(TextView::plain(format!("translation-text-{}", self.target), result).selectable(matches!(state, TranslationState::Ready(_)))))
                                .when(matches!(state, TranslationState::Failed(_)), |panel| {
                                    panel.child(components::action_button(format!("translation-retry-{}", self.target), text!(common::retry)).on_click(cx.listener(|this, _, _, cx| this.translate(cx))))
                                }),
                        )
                    }
                }
            })
    }
}

fn translation_error_message(error: &TranslationError) -> &'static str {
    let fallback = match error {
        TranslationError::TooLong => SELECTION_TOO_LONG,
        TranslationError::Empty => text!(reader::select_some_text_to_translate),
        TranslationError::Request(_) => text!(reader::translation_failed),
        TranslationError::RateLimited => return text!(reader::translation_limit_reached),
        TranslationError::DailyLimit => return text!(reader::translation_daily_limit_reached),
        TranslationError::UnsupportedLanguages => text!(reader::translation_languages_unsupported),
        TranslationError::EmptyResponse => text!(reader::translation_empty),
    };
    components::user_facing_error(error, fallback)
}
