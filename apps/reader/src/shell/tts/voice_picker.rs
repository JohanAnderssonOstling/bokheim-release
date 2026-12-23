//! The same installed/offline voice choices in a desktop popup and a mobile sheet.

use crate::shell::reader::ReaderView;
use ui_components::normal_button;
use ui_text::text;

use super::{Narration, NarrationVoice, VoiceCatalog};
use crate::settings::ReaderSettings;
use gpui::prelude::*;
use gpui::{Anchor, AnyElement, App, Context, Entity, FocusHandle, Focusable, Render, WeakEntity, Window, div, px};
use gpui_component::{
    Disableable, IconName, WindowExt,
    popover::{Popover, PopoverState},
};

#[cfg(not(target_arch = "wasm32"))]
use reader_speech::supports_languages;
use ui_components as components;

struct Item {
    choice: NarrationVoice,
    name: String,
    language: String,
    detail: Option<String>,
}
impl Item {
    fn is_selected(&self, state: &Narration, current: Option<&NarrationVoice>, cx: &App) -> bool {
        ReaderSettings::preferences(cx).narration.voices.get(&state.selection_language(&self.language)).map_or_else(|| Some(&self.choice) == current, |choice| *choice == self.choice)
    }

    fn sort_key(&self) -> (String, String, String, String) {
        (reader_speech::language_base(&self.language), self.name.to_lowercase(), self.name.clone(), format!("{:?}", self.choice))
    }
}

struct Picker {
    owner: WeakEntity<ReaderView>,
    device: bool,
    focus: FocusHandle,
    popover: Option<WeakEntity<PopoverState>>,
}
impl Picker {
    fn choices(&self, state: &Narration, cx: &App) -> Vec<Item> {
        let mut choices =
            if self.device { state.matching_voices(cx).into_iter().map(|voice| Item { choice: NarrationVoice::Device(voice.id), name: voice.name, language: voice.language, detail: voice.engine }).collect() } else { Vec::new() };
        #[cfg(not(target_arch = "wasm32"))]
        if !self.device && supports_languages(&state.languages) {
            choices.push(Item { choice: NarrationVoice::Alba, name: text!(reader::alba).into(), language: "en".into(), detail: Some(text!(reader::scottish_female).into()) });
            #[cfg(not(target_os = "android"))]
            choices.push(Item { choice: NarrationVoice::George, name: text!(reader::george).into(), language: "en".into(), detail: Some(text!(reader::british_male).into()) });
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.device {
            choices.extend(reader_speech::model_catalogue().iter().filter(|model| model.matches_languages(&state.languages)).map(|model| Item {
                choice: model.choice(),
                name: model.name.clone(),
                language: model.language.clone(),
                detail: Some(format!("{} {}", model.accent, model.gender)),
            }));
        }
        choices.sort_by_cached_key(Item::sort_key);
        choices
    }

    fn new(owner: &Entity<ReaderView>, popover: Option<WeakEntity<PopoverState>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe_global::<VoiceCatalog>(|_, cx| cx.notify()).detach();
        let state = &owner.read(cx).tts;
        let device = matches!(state.choice(cx), Some(NarrationVoice::Device(_))) || (state.choice(cx).is_none() && !reader_speech::model_catalogue().iter().any(|model| model.matches_languages(&state.languages)));
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self { owner: owner.downgrade(), device, focus, popover }
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(popover) = &self.popover {
            let _ = popover.update(cx, |state, cx| state.dismiss(window, cx));
        } else {
            window.close_sheet(cx);
        }
    }

    fn select(&mut self, item: &Item, cx: &mut Context<Self>) {
        if let NarrationVoice::Model(id) = &item.choice
            && !reader_speech::find_model(id).is_some_and(reader_speech::is_model_installed)
        {
            return;
        }
        let Some(owner) = self.owner.upgrade() else { return };
        let language = owner.read(cx).tts.selection_language(&item.language);
        ReaderSettings::update(cx, |preferences| {
            preferences.narration.voices.insert(language, item.choice.clone());
        });
        cx.notify();
    }
}
impl Focusable for Picker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for Picker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else { return div().into_any_element() };
        let state = &owner.read(cx).tts;
        let choices = self.choices(state, cx);
        let current = state.choice(cx);
        let empty = choices.is_empty();
        let loading = VoiceCatalog::get(cx).loading();
        let theme = components::browser_theme(cx);
        let tabs = components::row(0.0)
            .child(components::tab_button("tts-device-tab", text!(reader::device), self.device, theme).debug_selector(|| "tts-device-tab".into()).on_click(cx.listener(|picker, _, _, cx| {
                picker.device = true;
                cx.notify();
            })))
            .child(components::tab_button("tts-bokheim-tab", text!(common::bokheim), !self.device, theme).debug_selector(|| "tts-bokheim-tab".into()).on_click(cx.listener(|picker, _, _, cx| {
                picker.device = false;
                cx.notify();
            })))
            .when(self.popover.is_some(), |tabs| {
                tabs.child(components::icon_button("tts-voice-picker-close", text!(reader::close_voice_choices), IconName::Close).debug_selector(|| "tts-voice-picker-close".into()).on_click(cx.listener(|picker, _, window, cx| {
                    picker.close(window, cx);
                })))
            });
        let rows = choices
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let model = if let NarrationVoice::Model(id) = &item.choice { reader_speech::find_model(id) } else { None };
                let missing = model.is_some_and(|model| !reader_speech::is_model_installed(model));
                let checked = !missing && item.is_selected(state, current.as_ref(), cx);
                let row = components::reader_voice_choice(("tts-voice-choice", index), item.name.clone(), item.detail.clone().map(Into::into), checked, theme)
                    .flex_1()
                    .min_w_0()
                    .debug_selector(move || format!("tts-voice-choice-{index}"))
                    .tooltip(item.name.clone())
                    .on_click(cx.listener(move |picker, _, _, cx| picker.select(&item, cx)));
                let mut row = components::row(0.0).w_full().child(row);
                if let Some(model) = model.filter(|_| missing) {
                    let catalogue = VoiceCatalog::get(cx);
                    if let Some(download) = catalogue.download.as_ref().filter(|download| download.id == model.id) {
                        row = row
                            .child(normal_button(("tts-download-progress", index)).label(format!("{}%", download.percent)).aria_label(format!(text!(reader::downloading_voice), name = model.name, percent = download.percent)).disabled(true));
                    } else {
                        row = row.child(
                            components::icon_button(("tts-download-voice", index), format!(text!(reader::download_voice), name = model.name, size = (model.bytes + 999_999) / 1_000_000), components::download_glyph())
                                .disabled(catalogue.download.is_some())
                                .debug_selector(move || format!("tts-download-{}", model.id))
                                .on_click(move |_, _, cx| VoiceCatalog::download(&model.id, cx)),
                        );
                    }
                }
                row
            })
            .collect::<Vec<_>>();
        let message = if self.device {
            VoiceCatalog::get(cx).status().map(str::to_owned).or_else(|| empty.then(|| text!(reader::no_matching_local_voices_are_installed_install_an_offline_voice_in_device).into()))
        } else if empty {
            Some(text!(reader::no_built_in_voice_supports_this_books_language_on_this_device).into())
        } else {
            None
        };
        let download_error = (!self.device).then(|| VoiceCatalog::get(cx).download_error.clone()).flatten();
        components::column(0.0)
            .key_context("TtsVoicePicker")
            .track_focus(&self.focus)
            .tab_group()
            .w_full()
            .max_h(px(480.0))
            .text_color(theme.text)
            .on_key_down(cx.listener(|picker, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    picker.close(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(tabs)
            .child(div().id("tts-voice-list").flex_1().min_h_0().overflow_y_scroll().children(message.map(|text| components::caption_line(text, theme).p(px(12.0)))).children(rows))
            .children(download_error.map(|message| components::supporting_text(message, theme).p(px(12.0))))
            .when(!self.device, |view| view.child(normal_button("tts-voice-licenses").label(text!(reader::voice_licenses)).on_click(|_, window, cx| super::licenses::open(window, cx))))
            .when(self.device, |view| {
                view.child(normal_button("tts-refresh-voices").label(text!(reader::refresh_local_voices)).disabled(loading).on_click(cx.listener(|_, _, _, cx| {
                    VoiceCatalog::reload(cx);
                })))
            })
            .into_any_element()
    }
}

pub(super) fn button(choice: Option<&NarrationVoice>, compact: bool, cx: &mut Context<ReaderView>) -> AnyElement {
    let theme = components::browser_theme(cx);
    let label = if let Some(NarrationVoice::Device(id)) = choice {
        VoiceCatalog::get(cx).voices().iter().find(|voice| voice.id == *id).map_or_else(
            || text!(reader::device_voice).to_owned(),
            |voice| {
                if let Some(engine) = &voice.engine
                    && VoiceCatalog::get(cx).voices().iter().any(|other| other.name == voice.name && other.engine != voice.engine)
                {
                    format!("{} · {engine}", voice.name)
                } else {
                    voice.name.clone()
                }
            },
        )
    } else if let Some(NarrationVoice::Model(id)) = choice {
        reader_speech::find_model(id).map_or_else(|| text!(common::bokheim).to_owned(), |model| model.name.clone())
    } else if choice == Some(&NarrationVoice::George) {
        text!(reader::george).to_owned()
    } else if choice == Some(&NarrationVoice::Alba) {
        text!(reader::alba).to_owned()
    } else {
        text!(reader::device_voice).to_owned()
    };
    let trigger = if compact {
        components::playback_secondary_button(components::icon_button("tts-voice", format!(text!(reader::narration_voice), label = label), IconName::User)).size(gpui::rems(2.0))
    } else {
        components::playback_tool_button("tts-voice", label.to_owned(), None, false, theme).min_w_0().max_w_full().flex_shrink_1().tooltip(format!(text!(reader::narration_voice), label = label))
    }
    .debug_selector(|| "tts-voice".into());
    let owner = cx.weak_entity();
    if compact {
        trigger
            .on_click(move |_, window, cx| {
                let owner = owner.clone();
                window.open_sheet_at(gpui_component::Placement::Bottom, cx, move |sheet, window, cx| {
                    let Some(owner) = owner.upgrade() else {
                        return sheet;
                    };
                    let picker = window.use_keyed_state(("tts-voice-sheet", owner.entity_id()), cx, |window, cx| Picker::new(&owner, None, window, cx));
                    sheet.title(text!(reader::narration_voice_label)).size(px(420.0)).resizable(false).p_0().child(picker)
                });
            })
            .into_any_element()
    } else {
        let picker = Popover::new("tts-local-voices").anchor(Anchor::BottomRight).trigger(trigger).content(move |_, window, cx| {
            let Some(owner) = owner.upgrade() else {
                return div().into_any_element();
            };
            let popover = cx.entity().downgrade();
            let picker = window.use_keyed_state(("tts-voice-popup", popover.entity_id()), cx, |window, cx| Picker::new(&owner, Some(popover), window, cx));
            div().w(px(360.0)).max_w_full().child(picker).into_any_element()
        });
        div().min_w_0().max_w_full().child(picker).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reader_speech::DeviceVoice;

    #[gpui::test]
    fn choices_match_declared_book_languages_and_show_all_when_unspecified(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let voices = vec![
                DeviceVoice { id: "uk".into(), name: "British English".into(), language: "en-GB".into(), engine: None },
                DeviceVoice { id: "us".into(), name: "American English".into(), language: "en-US".into(), engine: None },
                DeviceVoice { id: "sv".into(), name: "Swedish".into(), language: "sv-SE".into(), engine: None },
            ];
            for (languages, expected) in [
                (vec!["en"], vec!["us", "uk"]),
                (vec!["en-US"], vec!["us", "uk"]),
                (vec!["swe"], vec!["sv"]),
                (vec!["und", "sv"], vec!["sv"]),
                (vec!["sv", "en"], vec!["us", "uk", "sv"]),
                (vec!["fr"], vec![]),
                (vec![], vec!["us", "uk", "sv"]),
                (vec![""], vec!["us", "uk", "sv"]),
                (vec!["und"], vec!["us", "uk", "sv"]),
            ] {
                let state = Narration::new(&languages.iter().map(|language| (*language).into()).collect::<Vec<_>>());
                cx.default_global::<VoiceCatalog>().loaded(Ok(voices.clone()));
                let choices = Choices::new(&state, cx);
                let ids = choices
                    .device
                    .iter()
                    .map(|item| match &item.choice {
                        NarrationVoice::Device(id) => id.as_str(),
                        _ => panic!("device voice"),
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ids, expected, "book languages: {languages:?}");
                #[cfg(not(target_arch = "wasm32"))]
                assert_eq!(choices.bundled.is_empty(), !expected.contains(&"uk"), "book languages: {languages:?}");
            }
        });
    }

    #[gpui::test]
    fn voice_order_is_grouped_by_language_then_name_and_independent_of_inventory_order(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut voices = vec![
                DeviceVoice { id: "sv".into(), name: "Alice".into(), language: "sv-SE".into(), engine: None },
                DeviceVoice { id: "z".into(), name: "Zoe".into(), language: "en-GB".into(), engine: None },
                DeviceVoice { id: "b".into(), name: "bob".into(), language: "en-US".into(), engine: None },
                DeviceVoice { id: "a2".into(), name: "Alice".into(), language: "eng".into(), engine: None },
                DeviceVoice { id: "a1".into(), name: "Alice".into(), language: "en-GB".into(), engine: None },
            ];
            for _ in 0..2 {
                let state = Narration::new(&[]);
                cx.default_global::<VoiceCatalog>().loaded(Ok(voices.clone()));
                let choices = Choices::new(&state, cx);
                let ids = choices
                    .device
                    .iter()
                    .map(|item| match &item.choice {
                        NarrationVoice::Device(id) => id.as_str(),
                        _ => panic!("device voice"),
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ids, ["a1", "a2", "b", "z", "sv"]);
                voices.reverse();
            }
        });
    }
}
