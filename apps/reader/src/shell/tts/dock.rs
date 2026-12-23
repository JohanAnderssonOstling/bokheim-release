//! Responsive read-aloud dock and its playback options.

use crate::shell::reader::ReaderView;

use app_preferences::ReaderPreferencePatch;
use audiobook_player::{Playback, PlaybackMenu, PlaybackStatus, format_playback_rate, sleep_button, sleep_menu, speed_button, speed_menu};
use gpui::prelude::*;
use gpui::{Anchor, AnyElement, App, Context, SharedString, rems};
use gpui_component::{Disableable, IconName};
use ui_components::{self as components, PlaybackTransportAction, playback_secondary_button};
use ui_text::text;

use super::Narration;
use super::voice_picker;
use crate::settings::ReaderSettings;

/// Scales of the voice's pauses inside a paragraph, in percent, on the same
/// steps as the reading speed; a larger scale lengthens the pauses.
const SENTENCE_PAUSES_PERCENT: [u32; 6] = [75, 100, 125, 150, 175, 200];
/// Silence after each paragraph, in milliseconds.
const PARAGRAPH_PAUSES_MS: [u32; 6] = [0, 250, 500, 750, 1000, 1500];

/// The timing menu sets one of these from each of its rows.
#[derive(Clone, Copy)]
enum Timing {
    Speed(f64),
    SentencePause(u32),
    ParagraphPause(u32),
}

/// Narration supplies its actions to the shared responsive playback dock.
/// Compact options open window-owned sheets; desktop options use popups.
pub(crate) fn render(state: &Playback<Narration>, compact: bool, theme: components::BrowserTheme, cx: &mut Context<ReaderView>) -> AnyElement {
    let playing = state.is_running();
    let choice = state.choice(cx);
    let unavailable = state.resolved_voice(choice.clone(), cx).err();
    let eligible = unavailable.is_none();
    let status = unavailable.unwrap_or_else(|| status(state)).to_owned();
    let skippable = state.is_active() && state.can_skip();
    let transport = components::playback_transport_buttons("tts", playing, components::TransportLayout::Dock, None, components::PlaybackSkipKind::Elements, theme)
        .into_iter()
        .map(|(action, button)| {
            let button = button.when(compact && action != PlaybackTransportAction::PlayPause, |button| button.size(rems(2.0))).debug_selector(move || {
                match action {
                    PlaybackTransportAction::PlayPause => "tts-play",
                    PlaybackTransportAction::Back | PlaybackTransportAction::Previous => "tts-back",
                    PlaybackTransportAction::Forward | PlaybackTransportAction::Next => "tts-next",
                }
                .into()
            });
            match action {
                PlaybackTransportAction::PlayPause => button.disabled(!eligible).tooltip(status.clone()).on_click(cx.listener(|reader, _, _, cx| reader.play_pause_tts(cx))),
                PlaybackTransportAction::Back | PlaybackTransportAction::Previous => button.disabled(!skippable).on_click(cx.listener(|reader, _, _, cx| reader.skip_tts_element(false, cx))),
                PlaybackTransportAction::Forward | PlaybackTransportAction::Next => button.disabled(!skippable).on_click(cx.listener(|reader, _, _, cx| reader.skip_tts_element(true, cx))),
            }
        })
        .collect::<Vec<_>>();

    let preferences = ReaderSettings::preferences(cx);
    let rate = preferences.synchronized.audiobook_speed();
    let sentence_pause = preferences.narration.sentence_pause_percent;
    let paragraph_pause = preferences.narration.paragraph_pause_ms;
    let set_timing = move |timing: Timing, cx: &mut App| match timing {
        Timing::Speed(rate) => {
            ReaderSettings::apply(cx, ReaderPreferencePatch::AudiobookSpeed(rate));
        }
        Timing::SentencePause(percent) => {
            ReaderSettings::update(cx, |preferences| preferences.narration.sentence_pause_percent = percent);
        }
        Timing::ParagraphPause(ms) => {
            ReaderSettings::update(cx, |preferences| preferences.narration.paragraph_pause_ms = ms);
        }
    };
    let speed = speed_button("tts-speed", rate, theme).when(compact, |button| button.size(rems(2.0)).min_w_0().p_0().text_size(rems(0.75))).debug_selector(|| "tts-speed".into()).without_tooltip().aria_label(text!(reader::reading_speed));
    let sentence_pauses = SENTENCE_PAUSES_PERCENT.map(|percent| (Timing::SentencePause(percent), SharedString::from(format_playback_rate(percent as f64 / 100.0)), percent == sentence_pause));
    let paragraph_pauses = PARAGRAPH_PAUSES_MS.map(|ms| (Timing::ParagraphPause(ms), SharedString::from(format!("{}s", ms as f32 / 1000.0)), ms == paragraph_pause));
    let timing = speed_menu(rate)
        .title(text!(reader::reading_speed))
        .map(Timing::Speed)
        .heading(text!(reader::read_aloud))
        .with_row(PlaybackMenu::new("tts-sentence-pause", text!(reader::sentence_pauses), sentence_pauses))
        .with_row(PlaybackMenu::new("tts-paragraph-pause", text!(reader::paragraph_pause), paragraph_pauses));
    let speed = timing.button(speed, compact, Anchor::BottomRight, set_timing);

    let audio_control = voice_picker::button(choice.as_ref(), compact, cx);

    let sleep_plan = state.sleep_plan();
    let sleep = sleep_button("tts-sleep", sleep_plan, compact, theme).when(compact, |button| button.size(rems(2.0)).min_w_0().p_0().text_size(rems(0.75))).debug_selector(|| "tts-sleep".into());
    let entity = cx.entity().downgrade();
    let set_sleep = move |choice, cx: &mut App| {
        let _ = entity.update(cx, |reader, cx| {
            if let Err(error) = reader.tts.choose_sleep(choice, Some(reader.chapter_key(cx)), cx) {
                reader.tts.error = Some(components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned());
            }
            cx.notify();
        });
    };
    let sleep = sleep_menu(sleep_plan.is_some()).button(sleep, compact, Anchor::BottomLeft, set_sleep);
    let close = playback_secondary_button(components::icon_button("tts-close", text!(common::close_player), IconName::Close))
        .when(compact, |button| button.size(rems(2.0)))
        .debug_selector(|| "tts-close".into())
        .on_click(cx.listener(|reader, _, _, cx| reader.close_tts_dock(cx)));
    let dock = if compact {
        let controls = [audio_control, speed].into_iter().chain(transport.into_iter().map(IntoElement::into_any_element)).chain([sleep, close.into_any_element()]);
        components::player_dock_evenly(controls, theme)
    } else {
        let transport = components::player_dock_transport(None, transport, theme);
        let tools = components::player_dock_tools().child(sleep).child(speed).child(close);
        components::player_dock(audio_control, transport, tools, false, theme)
    };
    dock.id("tts-dock").on_scroll_wheel(|_, _, cx| cx.stop_propagation()).into_any_element()
}

fn status(state: &Playback<Narration>) -> &str {
    state.error.as_deref().unwrap_or_else(|| match state.state() {
        PlaybackStatus::Stopped => text!(reader::stopped),
        PlaybackStatus::Paused => text!(reader::paused),
        _ if state.text.as_ref().is_none_or(|source| !source.finished && !source.last_started.is_some_and(|(generation, _, _)| state.backend.as_ref().is_some_and(|speech| generation == speech.generation()))) => {
            text!(reader::preparing_text_to_speech)
        }
        _ => text!(reader::reading),
    })
}
