//! Shared in-app definition popup for EPUB and PDF selections.
use ui_text::text;

use crate::shell::source::{self, Placement as SourcePlacement};

use std::{collections::HashMap, rc::Rc};

use content_address::BookId;
use dictionary::{Client as DictionaryClient, Definition as DictionaryDefinition, DictionaryLookup, OperationResult as DictionaryResult};
use dictionary_settings::{Closed as DictionarySettingsClosed, DictionarySettings};
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, Render, ScrollDelta, ScrollHandle, ScrollWheelEvent, Task, Window, div, point, px,
    size,
};
use gpui_component::popover::PopoverState;
use gpui_component::text::TextView;
use gpui_component::{Disableable, IconName};
use reader_lookups::{Client as LookupClient, WikipediaArticle, WikipediaLookup, can_lookup_wikipedia, parse_language_tag};
use skrift_column_paginator::WORD_SELECTION_DRAG_DISTANCE;
use ui_components as components;

mod wikipedia;
use wikipedia::{Lookup, LookupState};

const LOOKUP_POPUP_PRIORITY: usize = 10;
const LOOKUP_POPUP_WIDTH_CH: f32 = 80.0;
const LOOKUP_POPUP_MAX_HEIGHT: f32 = 420.0;

/// Nested menus paint above the lookup surface that owns them.
pub(in crate::shell) fn lookup_popover(content: impl IntoElement) -> gpui::Deferred {
    gpui::deferred(content).with_priority(LOOKUP_POPUP_PRIORITY + 1)
}

pub(super) fn lookup_picker_options(window: &Window) -> components::PickerPopoverOptions {
    components::PickerPopoverOptions { bounds: None, fallback_size: size(components::width_in_ch(LOOKUP_POPUP_WIDTH_CH, window), px(320.0)), priority: LOOKUP_POPUP_PRIORITY + 1 }
}

pub(crate) struct Closed;

#[derive(Default)]
pub(crate) struct WordClick {
    start: Option<(Point<Pixels>, usize)>,
}

impl WordClick {
    pub(crate) fn begin(&mut self, event: &MouseDownEvent) {
        self.start = (event.button == MouseButton::Left && matches!(event.click_count, 2 | 4) && event.modifiers == Default::default()).then_some((event.position, event.click_count));
    }

    pub(crate) fn finish(&mut self, event: &MouseUpEvent) -> bool {
        self.finish_at(event.position, event.click_count, event.button == MouseButton::Left && event.modifiers == Default::default())
    }

    fn finish_at(&mut self, position: Point<Pixels>, count: usize, valid: bool) -> bool {
        self.start.take().is_some_and(|(start, pressed_count)| valid && count == pressed_count && within_click_distance(start, position))
    }

    pub(crate) fn moved(&mut self, position: Point<Pixels>) {
        if self.start.is_some_and(|(start, _)| !within_click_distance(start, position)) {
            self.start = None;
        }
    }
}

fn within_click_distance(start: Point<Pixels>, end: Point<Pixels>) -> bool {
    let dx = f32::from(end.x - start.x);
    let dy = f32::from(end.y - start.y);
    dx * dx + dy * dy < WORD_SELECTION_DRAG_DISTANCE * WORD_SELECTION_DRAG_DISTANCE
}

fn numbered_meaning(line: &str) -> Option<usize> {
    let mut line = line.trim_start();
    let label_end = line.find(|character: char| !character.is_ascii_alphabetic() && character != '.').unwrap_or(line.len());
    let label = line[..label_end].trim_end_matches('.');
    if [
        "n",
        "v",
        "a",
        "ad",
        "adj",
        "adv",
        "vb",
        "vt",
        "vi",
        "v.t",
        "v.i",
        "v.tr",
        "v.intr",
        "pron",
        "prep",
        "conj",
        "interj",
        "int",
        "num",
        "art",
        "det",
        "aux",
        "noun",
        "verb",
        "adjective",
        "adverb",
        "pronoun",
        "preposition",
        "conjunction",
        "interjection",
        "numeral",
        "article",
        "determiner",
    ]
    .iter()
    .any(|prefix| label.eq_ignore_ascii_case(prefix))
    {
        line = line[label_end..].trim_start_matches(|character: char| character.is_whitespace() || character == ':');
    }
    let parenthesized = line.starts_with('(');
    let number = line.strip_prefix('(').unwrap_or(line);
    let end = number.find(|character: char| !character.is_ascii_digit())?;
    let rest = &number[end..];
    let rest = if parenthesized { rest.strip_prefix(')')? } else { rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))? };
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    number[..end].parse().ok()
}

/// Separate numbered senses, including entries whose first sense is unnumbered, without changing the stored dictionary.
fn definition_text(text: &str) -> String {
    let text = text.trim_start();
    let numbers: Vec<_> = text.lines().filter_map(numbered_meaning).collect();
    if !numbers.contains(&2) {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len() + numbers.len());
    let mut previous_blank = true;
    for line in text.lines() {
        if !output.is_empty() {
            output.push('\n');
            if !previous_blank && numbered_meaning(line).is_some() {
                output.push('\n');
            }
        }
        output.push_str(line);
        previous_blank = line.trim().is_empty();
    }
    output
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupSelection {
    Dictionary(usize),
    Wikipedia(usize),
    Translation,
}

/// A resolved result list keeps source identities when asynchronous results arrive.
struct LookupResults {
    entries: Vec<LookupSelection>,
    index: usize,
}

impl LookupResults {
    fn selection(&self) -> Option<LookupSelection> {
        self.entries.get(self.index).copied()
    }
}

pub(crate) struct DictionaryPopup {
    translation: Option<Entity<super::translation::TranslationPopup>>,
    selection: LookupSelection,
    pending_selection: Option<LookupSelection>,
    summary_tasks: HashMap<usize, Task<()>>,
    backend: Option<Rc<dyn DictionaryClient>>,
    settings: Option<(Entity<DictionarySettings>, Entity<PopoverState>)>,
    query: String,
    result: Option<DictionaryResult<DictionaryLookup>>,
    definitions_scroll: ScrollHandle,
    touchpad: components::TouchpadNavigation,
    downloading: bool,
    focus: FocusHandle,
    popup: Entity<PopoverState>,
    wikipedia_client: Option<LookupClient>,
    wikipedia: Lookup,
    languages: Vec<String>,
    _wikipedia_task: Task<()>,
    _task: Task<()>,
}

impl EventEmitter<Closed> for DictionaryPopup {}
impl EventEmitter<WikipediaArticle> for DictionaryPopup {}

impl DictionaryPopup {
    pub(crate) fn new(query: String, languages: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let dictionary = dictionary_settings::client(cx);
        let settings_backend = dictionary.clone();
        let lookup = query.clone();
        let lookup_languages = languages.clone();
        let wikipedia_client = super::client(cx);
        let task = cx.spawn(async move |this, cx| {
            let mut changes = dictionary.changes().await.ok();
            loop {
                let result = dictionary.lookup(lookup.clone(), lookup_languages.clone()).await;
                match &result {
                    Err(error) => log::warn!("Dictionary lookup failed: {error}"),
                    Ok(result) => {
                        for error in &result.errors {
                            log::warn!("Dictionary lookup failed: {error}");
                        }
                    }
                }
                let downloading = dictionary.downloads(Vec::new()).await.is_ok_and(|state| state.active.is_some());
                if this
                    .update(cx, |this, cx| {
                        this.result = Some(result);
                        this.downloading = downloading;
                        this.refresh_wikipedia(cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                let Some(changes) = changes.as_mut() else {
                    return;
                };
                if changes.changed().await.is_err() {
                    return;
                }
            }
        });
        Self { backend: Some(settings_backend), wikipedia_client: Some(wikipedia_client), _task: task, ..Self::empty(query, languages, window, cx) }
    }

    fn empty(query: String, languages: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let popup = cx.new(|cx| PopoverState::new(false, cx));
        popup.update(cx, |popup, cx| popup.show(window, cx));
        let focus = popup.focus_handle(cx);
        Self {
            translation: None,
            selection: LookupSelection::Dictionary(0),
            pending_selection: None,
            summary_tasks: HashMap::new(),
            backend: None,
            settings: None,
            query,
            result: None,
            definitions_scroll: ScrollHandle::new(),
            touchpad: components::TouchpadNavigation::default(),
            downloading: false,
            focus,
            popup,
            wikipedia_client: None,
            wikipedia: Lookup::default(),
            languages,
            _wikipedia_task: Task::ready(()),
            _task: Task::ready(()),
        }
    }

    pub(crate) fn translate(book_id: BookId, query: String, languages: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let translation = cx.new(|cx| super::translation::TranslationPopup::new(book_id, query.clone(), &languages, cx));
        cx.observe(&translation, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&translation, |this, _, event: &super::translation::LanguagesChanged, cx| {
            this.update_translation_languages(event, cx);
        })
        .detach();
        let languages = translation.read(cx).languages();
        let lookups = super::client(cx);
        let mut popup = Self {
            translation: Some(translation),
            selection: LookupSelection::Translation,
            result: Some(Ok(DictionaryLookup { dictionaries: Vec::new(), installed_count: 0, errors: Vec::new() })),
            wikipedia_client: Some(lookups),
            ..Self::empty(query, Vec::new(), window, cx)
        };
        popup.update_translation_languages(&languages, cx);
        popup
    }

    fn update_translation_languages(&mut self, languages: &super::translation::LanguagesChanged, cx: &mut Context<Self>) {
        let source = languages.source.as_ref().map(ToString::to_string).into_iter().collect::<Vec<_>>();
        if self.languages != source || self.wikipedia.target.as_ref() != Some(&languages.target) {
            self._wikipedia_task = Task::ready(());
            self.summary_tasks.clear();
            self.pending_selection = None;
            self.wikipedia = Lookup { target: Some(languages.target.clone()), ..Lookup::default() };
            self.languages = source;
        }
        self.refresh_wikipedia(cx);
        cx.notify();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else { return };
        let settings = cx.new(|cx| DictionarySettings::new(backend, self.languages.clone(), cx).closable());
        cx.subscribe_in(&settings, window, |this, _, _: &DictionarySettingsClosed, window, cx| this.close_settings(window, cx)).detach();
        let popup = cx.new(|cx| PopoverState::new(false, cx));
        popup.update(cx, |popup, cx| popup.show(window, cx));
        self.settings = Some((settings, popup));
        cx.notify();
    }

    pub(crate) fn native_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.settings.is_none() {
            return false;
        }
        self.close_settings(window, cx);
        true
    }

    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn render_settings(&self, settings: Entity<DictionarySettings>, popup: Entity<PopoverState>, window: &Window, cx: &mut Context<Self>) -> gpui::Deferred {
        let size = size(components::width_in_ch(LOOKUP_POPUP_WIDTH_CH, window), px(640.0));
        let target = popup.clone();
        let surface = components::popup_surface(size, None, window, cx)
            .debug_selector(|| "reader-dictionary-settings".into())
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                target.update(cx, |popup, cx| popup.dismiss(window, cx));
                cx.stop_propagation();
            })
            .child(div().id("reader-dictionary-settings-scroll").min_h_0().overflow_y_scroll().child(settings));
        let owner = cx.weak_entity();
        components::popup(
            "dictionary-settings-surface",
            &popup,
            surface,
            move |window, cx| {
                let _ = owner.update(cx, |this, cx| this.close_settings(window, cx));
            },
            window,
            cx,
        )
        .with_priority(LOOKUP_POPUP_PRIORITY)
    }

    fn wikipedia_eligible(&self) -> bool {
        can_lookup_wikipedia(&self.query) && (self.translation.is_none() || !self.languages.is_empty()) && self.wikipedia_client.is_some()
    }

    fn dictionary_entries(&self) -> impl Iterator<Item = &DictionaryDefinition> {
        self.result.as_ref().and_then(|result| result.as_ref().ok()).into_iter().flat_map(|lookup| &lookup.dictionaries).flat_map(|dictionary| &dictionary.definitions)
    }

    /// One result snapshot drives content, title, actions, navigation, and the picker.
    fn results(&self) -> LookupResults {
        let leading = if self.translation.is_some() { 1 } else { self.dictionary_entries().count() };
        let wikipedia = if self.wikipedia_eligible() { self.wikipedia.entries.len().max(usize::from(self.wikipedia.error().is_some() || (self.translation.is_none() && self.wikipedia.is_loading()))) } else { 0 };
        let entries: Vec<_> = (0..leading).map(|index| if self.translation.is_some() { LookupSelection::Translation } else { LookupSelection::Dictionary(index) }).chain((0..wikipedia).map(LookupSelection::Wikipedia)).collect();
        let index = entries
            .iter()
            .position(|result| *result == self.selection)
            .or_else(|| match self.selection {
                LookupSelection::Dictionary(index) => entries.iter().position(|result| !matches!(result, LookupSelection::Dictionary(candidate) if *candidate < index)).or_else(|| entries.len().checked_sub(1)),
                LookupSelection::Wikipedia(_) => entries.len().checked_sub(1),
                LookupSelection::Translation => Some(0),
            })
            .unwrap_or(0);
        LookupResults { entries, index }
    }

    fn select_result(&mut self, selected: LookupSelection, cx: &mut Context<Self>) {
        // A picker can still show an earlier result list while a request completes.
        if !self.results().entries.contains(&selected) {
            return;
        }
        self.pending_selection = None;
        if let LookupSelection::Wikipedia(index) = selected {
            if self.wikipedia.entries.get(index).is_some_and(|entry| matches!(entry.summary, LookupState::Idle | LookupState::Loading)) {
                self.pending_selection = Some(selected);
                self.wikipedia_hit(index, cx);
                return;
            }
            self.wikipedia.selected = index;
        }
        self.selection = selected;
        self.definitions_scroll.set_offset(Point::default());
        self.prefetch_next_result(cx);
        cx.notify();
    }

    fn prefetch_next_result(&mut self, cx: &mut Context<Self>) {
        let results = self.results();
        if let Some(LookupSelection::Wikipedia(index)) = results.entries.get(results.index + 1) {
            self.wikipedia_hit(*index, cx);
        }
    }

    fn refresh_wikipedia(&mut self, cx: &mut Context<Self>) {
        if !self.wikipedia_eligible() {
            self._wikipedia_task = Task::ready(());
            self.summary_tasks.clear();
            self.pending_selection = None;
            self.wikipedia.cancel();
        } else if matches!(self.wikipedia.state, LookupState::Idle) {
            self.start_wikipedia(cx);
        } else if self.wikipedia.current().is_some_and(|entry| matches!(entry.summary, LookupState::Idle)) {
            self.wikipedia_hit(self.wikipedia.selected, cx);
        }
    }

    fn wikipedia_hit(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.wikipedia_eligible() || index >= self.wikipedia.entries.len() {
            return;
        }
        let entry = &mut self.wikipedia.entries[index];
        if matches!(entry.summary, LookupState::Idle) {
            let Some(client) = self.wikipedia_client.clone() else { return };
            entry.summary = LookupState::Loading;
            let title = entry.article.title.clone();
            let language = entry.article.language.clone();
            let task = cx.spawn(async move |this, cx| {
                let result = client.lookup_wikipedia(title, vec![language]).await;
                let _ = this.update(cx, |this, cx| {
                    let entry = &mut this.wikipedia.entries[index];
                    entry.summary = match result {
                        Ok(Some(WikipediaLookup::Article(article))) => {
                            entry.article = article;
                            LookupState::Ready
                        }
                        Err(error) => LookupState::Failed(error),
                        _ => LookupState::Ready,
                    };
                    if this.pending_selection == Some(LookupSelection::Wikipedia(index)) {
                        this.select_result(LookupSelection::Wikipedia(index), cx);
                    }
                    cx.notify();
                });
            });
            self.summary_tasks.insert(index, task);
        }
        cx.notify();
    }

    fn navigate_result(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let results = self.results();
        if results.entries.len() < 2 {
            return;
        }
        let current = self.pending_selection.and_then(|selected| results.entries.iter().position(|entry| *entry == selected)).unwrap_or(results.index);
        let index = (current as isize + delta).rem_euclid(results.entries.len() as isize) as usize;
        self.select_result(results.entries[index], cx);
        // Keep focus in the popup while the selected article is being fetched.
        if self.wikipedia.is_loading() {
            self.focus.focus(window, cx);
        }
    }

    fn handle_result_wheel(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.results().entries.len() < 2 {
            return;
        }
        if let ScrollDelta::Pages(delta) = event.delta {
            // Touchscreen direction and release thresholds are handled by GPUI.
            if delta.x.is_finite() && delta.x.abs() > delta.y.abs() {
                self.navigate_result(if delta.x < 0.0 { 1 } else { -1 }, window, cx);
            }
        } else if (matches!(event.delta, ScrollDelta::Pixels(_)) || self.touchpad.is_active() || matches!(event.delta, ScrollDelta::Lines(delta) if delta.x.abs() > delta.y.abs()))
            && let Some(travel) = self.touchpad.update(event)
            && travel.x != 0.0
        {
            self.navigate_result(if travel.x < 0.0 { 1 } else { -1 }, window, cx);
        }
    }

    fn handle_definition_wheel(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => point(f32::from(delta.x), f32::from(delta.y)),
            ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => delta,
        };
        if delta.x.is_finite() && delta.y.is_finite() && delta.y != 0.0 && delta.y.abs() >= delta.x.abs() {
            // Let the definition scroll; shared gesture state suppresses its tail.
            self.touchpad.consume();
            return;
        }
        self.handle_result_wheel(event, window, cx);
        if delta.x.abs() > delta.y.abs() {
            cx.stop_propagation();
        }
    }

    fn start_wikipedia(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.wikipedia_client.clone() else { return };
        let query = self.query.clone();
        let languages = self.languages.iter().filter_map(|tag| parse_language_tag(tag)).collect();
        let target = self.wikipedia.target.clone();
        self.wikipedia.state = LookupState::Loading;
        self._wikipedia_task = cx.spawn(async move |this, cx| {
            let result = wikipedia::lookup(client, query, languages, target).await;
            let _ = this.update(cx, |this, cx| {
                this.wikipedia.state = match result {
                    Ok(entries) => {
                        this.wikipedia.entries = entries;
                        LookupState::Ready
                    }
                    Err(error) => LookupState::Failed(error),
                };
                if matches!(this.selection, LookupSelection::Wikipedia(_)) {
                    this.select_result(LookupSelection::Wikipedia(0), cx);
                } else {
                    this.prefetch_next_result(cx);
                }
                cx.notify();
            });
        });
        cx.notify();
    }
}

impl Focusable for DictionaryPopup {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.settings.as_ref().map_or_else(|| self.focus.clone(), |(_, popup)| popup.focus_handle(cx))
    }
}

impl Render for DictionaryPopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((settings, popup)) = self.settings.clone() {
            return self.render_settings(settings, popup, window, cx).into_any_element();
        }
        let theme = components::browser_theme(cx);
        let results = self.results();
        let selected = results.selection();
        if self.dictionary_entries().next().is_some()
            && let Some(selected) = selected
            && self.selection != selected
        {
            self.select_result(selected, cx);
        }
        let dictionary = self.dictionary_entries().collect::<Vec<_>>();
        let dictionary_total = dictionary.len();
        let mut title = self.query.trim_start().to_owned();
        let showing_translation = selected == Some(LookupSelection::Translation);
        let showing_wikipedia = matches!(selected, Some(LookupSelection::Wikipedia(_)));
        let wikipedia = match selected {
            Some(LookupSelection::Wikipedia(index)) => self.wikipedia.entries.get(index).map(|entry| &entry.article),
            _ => None,
        };
        let mut definitions = div().id("lookup-definition-content").min_w_0().flex_none().flex().flex_col().gap(px(12.0)).on_scroll_wheel(cx.listener(Self::handle_definition_wheel));
        if showing_translation {
            definitions = definitions.children(self.translation.clone());
        } else if !showing_wikipedia || dictionary_total == 0 {
            match &self.result {
                None => definitions = definitions.child(text!(reader::looking_up)),
                Some(Err(_)) => definitions = definitions.child(text!(reader::dictionary_lookup_failed)),
                Some(Ok(result)) => {
                    if dictionary_total == 0 && self.downloading {
                        definitions = definitions.child(text!(reader::downloading_a_dictionary_results_will_update_when_it_is_installed));
                    } else if dictionary_total == 0 && self.wikipedia_eligible() && self.wikipedia.is_empty() {
                        definitions = definitions.child(text!(reader::no_wikipedia_article_found));
                    } else if self.translation.is_none() && result.installed_count == 0 && self.wikipedia.error().is_none() && wikipedia.is_none() && !self.wikipedia.is_loading() {
                        definitions = definitions.child(text!(reader::open_dictionary_settings_to_download_or_import_a_dictionary_for_offline));
                    } else if self.translation.is_none() && dictionary_total == 0 && self.wikipedia.error().is_none() && wikipedia.is_none() && !self.wikipedia.is_loading() {
                        definitions = definitions.child(text!(reader::no_definition_found_in_the_installed_dictionaries));
                    }
                    if let Some(definition) = match selected {
                        Some(LookupSelection::Dictionary(index)) => dictionary.get(index),
                        _ => None,
                    } {
                        title = definition.word.trim_start().to_owned();
                        let entry = div().w_full().min_w_0().flex_none().debug_selector(|| "dictionary-entry".into());
                        definitions = definitions.child(entry.child(TextView::plain("lookup-definition-text", definition_text(&definition.text)).selectable(true)));
                    }
                    if let Some(error) = result.errors.first() {
                        definitions = definitions.child(div().text_color(theme.text_muted).child(components::user_facing_error(error, text!(reader::dictionary_partly_unavailable))));
                    }
                }
            }
        }
        if showing_wikipedia
            && self.wikipedia_eligible()
            && let Some(error) = self.wikipedia.error()
        {
            definitions = definitions.child(div().child(components::user_facing_error(error, text!(reader::wikipedia_unavailable))));
        }
        if let Some(article) = wikipedia {
            if let Some(equivalent) = self.wikipedia.render_equivalent(cx) {
                definitions = definitions.child(equivalent);
            }
            if self.translation.is_none() {
                definitions = definitions.child(div().min_w_0().flex_none().debug_selector(|| "wikipedia-summary".into()).child(TextView::plain("lookup-wikipedia-text", article.extract.trim_start().to_owned()).selectable(true)));
            }
        }
        if let Some(article) = wikipedia {
            title = article.title.trim_start().to_owned();
        }
        let total = results.entries.len();
        let mut heading = div().w_full().min_w_0().flex_none().flex().flex_col().gap(px(8.0));
        let mut toolbar = components::row(8.0).w_full();
        if total > 1 {
            let choices = results
                .entries
                .iter()
                .map(|result| match result {
                    LookupSelection::Dictionary(index) => dictionary[*index].word.clone(),
                    LookupSelection::Wikipedia(index) => self.wikipedia.entries.get(*index).map_or_else(|| self.query.clone(), |entry| entry.article.title.clone()),
                    LookupSelection::Translation => text!(reader::mymemory).to_owned(),
                })
                .collect::<Vec<_>>();
            let trigger = components::toolbar_button("lookup-counter").label(format!("{}/{}", results.index + 1, total)).w_full().debug_selector(|| "lookup-counter".into());
            let entries = results.entries;
            let counter = components::SearchablePicker::new(choices, text!(reader::filter_results)).selected(results.index).popover(
                "lookup-results",
                trigger,
                lookup_picker_options(window),
                window,
                cx,
                move |popup, choice, window, cx| {
                    if let Some(selected) = choice.and_then(|index| entries.get(index)).copied() {
                        popup.select_result(selected, cx);
                    }
                    popup.focus.focus(window, cx);
                },
                |_, _, _| {},
            );
            toolbar = toolbar
                .child(
                    components::icon_button("lookup-previous", text!(reader::previous_result), IconName::ChevronLeft)
                        .debug_selector(|| "lookup-previous".into())
                        .on_click(cx.listener(|this, _, window, cx| this.navigate_result(-1, window, cx))),
                )
                .child(div().flex_1().min_w_0().child(counter))
                .child(components::icon_button("lookup-next", text!(reader::next_result), IconName::ChevronRight).debug_selector(|| "lookup-next".into()).on_click(cx.listener(|this, _, window, cx| this.navigate_result(1, window, cx))));
        }
        let settings = self.backend.is_some().then(|| {
            components::icon_button("dictionary-settings", text!(reader::dictionary_settings), IconName::Settings).debug_selector(|| "dictionary-settings".into()).on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx)))
        });
        let translation_actions = self.translation.as_ref().filter(|_| showing_translation).map(|translation| translation.update(cx, |translation, cx| translation.header_actions(window, cx)));
        let mut actions = Vec::new();
        if let Some(article) = wikipedia {
            let full_article = article.clone();
            actions.push(
                components::icon_button("wikipedia-full-article", text!(reader::full_article), IconName::BookOpen)
                    .disabled(self.wikipedia.is_loading())
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(full_article.clone())))
                    .into_any_element(),
            );
            actions.extend(source::actions(Some(&article.url), SourcePlacement::Lookup, window, cx));
        }
        let title = div().flex_1().min_w_0().overflow_hidden().child(components::section_title(html_dom::collapse_whitespace(&title)).truncate().line_clamp(1));
        let target_picker = self.translation.as_ref().filter(|_| showing_translation).map(|translation| translation.update(cx, |translation, cx| translation.target_picker(window, cx)));
        let title = components::row(8.0).flex_1().min_w_0().child(title).children(target_picker);
        if total > 1 {
            heading = heading.child(toolbar.children(actions).children(translation_actions).children(settings)).child(title);
        } else {
            heading = heading.child(toolbar.child(title).children(actions).children(translation_actions).children(settings));
        }
        let definitions = div().id("dictionary-definitions").debug_selector(|| "dictionary-definitions".into()).track_scroll(&self.definitions_scroll).min_w_0().min_h_0().overflow_y_scroll().child(definitions);
        self.render_popup(heading.into_any_element(), definitions.into_any_element(), window, cx).into_any_element()
    }
}

impl DictionaryPopup {
    fn render_popup(&mut self, heading: AnyElement, body: AnyElement, window: &mut Window, cx: &mut Context<Self>) -> gpui::Deferred {
        let size = size(components::width_in_ch(LOOKUP_POPUP_WIDTH_CH, window), px(LOOKUP_POPUP_MAX_HEIGHT));
        let selector = if self.translation.is_some() { "translation-popup" } else { "dictionary-popup" };
        let surface = components::popup_surface(size, None, window, cx)
            .when(!components::touch_ui(), |surface| surface.w_auto().max_w(size.width.min((window.safe_viewport_bounds().size.width - px(2.0 * components::SPACE_MD)).max(px(0.0)))))
            .debug_selector(move || selector.into())
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                if !this.definitions_scroll.bounds().contains(&event.position) {
                    this.handle_result_wheel(event, window, cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "left" | "pageup" if !event.keystroke.modifiers.modified() => this.navigate_result(-1, window, cx),
                    "right" | "pagedown" if !event.keystroke.modifiers.modified() => this.navigate_result(1, window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(heading)
            .child(body);
        let target = cx.weak_entity();
        components::popup(
            "lookup-popup-surface",
            &self.popup,
            surface,
            move |_, cx| {
                let _ = target.update(cx, |_, cx| cx.emit(Closed));
            },
            window,
            cx,
        )
        .with_priority(LOOKUP_POPUP_PRIORITY)
    }
}

#[cfg(test)]
mod tests;
