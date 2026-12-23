//! Speech endpoint, voice selection, and narration progress.

use crate::shell::reader::{ReaderView, ReadingSource};
use ui_text::text;

use crate::narration::{NarrationLanguage, NarrationVoice};
use crate::settings::ReaderSettings;
pub(crate) mod dock;
mod licenses;
mod voice_picker;
mod voices;
use audiobook_player::{Playback, PlaybackSource};
use gpui::{App, Context, Task};
#[cfg(target_os = "android")]
use reader_speech::MediaMetadata;
#[cfg(not(target_arch = "wasm32"))]
use reader_speech::supports_languages;
use reader_speech::{DesktopSpeech, DeviceVoice, SpeechError, SpeechFailure, SpeechSettings};
use ui_components as components;
use voices::VoiceCatalog;

pub(crate) fn speech_error_message(failure: SpeechFailure, diagnostic: &SpeechError) -> &'static str {
    log::warn!("Read aloud failed ({failure:?}): {diagnostic}");
    let fallback = match failure {
        SpeechFailure::Interrupted => text!(reader::read_aloud_stopped_unexpectedly_start_it_again_if_it_persists_restart_the),
        SpeechFailure::VoiceUnavailable => text!(reader::couldn_t_load_the_selected_voice_try_another_voice_if_it_persists),
        SpeechFailure::AudioOutput => text!(reader::couldn_t_play_read_aloud_audio_check_your_speakers_headphones_or_bluetooth),
        SpeechFailure::Synthesis => text!(reader::couldn_t_generate_speech_for_this_passage_try_another_voice_or_passage),
        SpeechFailure::Blocked => text!(reader::the_browser_refused_read_aloud_start_it_again_from_the_read_aloud),
        SpeechFailure::ServiceUnavailable => text!(reader::couldn_t_start_the_speech_service_retry_if_it_persists_restart_the),
    };
    components::user_facing_error(diagnostic, fallback)
}

#[derive(Default)]
pub struct Narration {
    languages: Vec<String>,
    #[cfg(target_os = "android")]
    pub(super) media: Option<MediaMetadata>,
    pub(super) text: Option<ReadingSource>,
    pub(super) revision: u64,
    pub(super) navigation_task: Option<Task<()>>,
}

impl Narration {
    pub fn current_item(&self) -> Option<usize> {
        self.text.as_ref().map(|source| source.current)
    }

    pub fn unavailable_reason(&self, cx: &App) -> Option<&'static str> {
        self.resolved_voice(self.choice(cx), cx).err()
    }

    fn resolved_voice<'a>(&self, choice: Option<NarrationVoice>, cx: &'a App) -> Result<(NarrationVoice, &'a str), &'static str> {
        let choice = choice.ok_or_else(|| VoiceCatalog::get(cx).status().unwrap_or(text!(reader::no_installed_voice_matches_this_books_language_install_one_in_device_settings)))?;
        let language = match &choice {
            NarrationVoice::Alba | NarrationVoice::George => "en",
            NarrationVoice::Model(id) => {
                let model = reader_speech::find_model(id).filter(|model| model.matches_languages(&self.languages)).ok_or(text!(reader::the_selected_local_voice_is_unavailable_for_this_book_choose_another_installed))?;
                if !reader_speech::is_model_installed(model) {
                    return Err(text!(reader::download_voice_before_selection));
                }
                model.language.as_str()
            }
            NarrationVoice::Device(id) => {
                let voice = VoiceCatalog::get(cx).voices().iter().find(|voice| voice.id == *id && reader_speech::voice_matches_languages(voice, &self.languages));
                voice.map(|voice| voice.language.as_str()).ok_or_else(|| VoiceCatalog::get(cx).status().unwrap_or(text!(reader::the_selected_local_voice_is_unavailable_for_this_book_choose_another_installed)))?
            }
        };
        Ok((choice, language))
    }
    pub fn can_skip(&self) -> bool {
        self.text.is_some()
    }

    pub fn new(languages: &[String]) -> Self {
        Self { languages: languages.iter().map(|language| reader_speech::language_base(language)).filter(|language| !language.is_empty()).collect(), ..Default::default() }
    }

    pub(crate) fn chunk_language(&self, cx: &App) -> String {
        self.resolved_voice(self.choice(cx), cx).map_or("und", |(_, language)| language).to_owned()
    }

    fn matching_voices(&self, cx: &App) -> Vec<DeviceVoice> {
        reader_speech::matching_device_voices(VoiceCatalog::get(cx).voices(), &self.languages)
    }

    fn selection_language(&self, language: &str) -> NarrationLanguage {
        if self.languages.is_empty() { NarrationLanguage::Unspecified } else { reader_speech::language_base(language).into() }
    }

    fn choice(&self, cx: &App) -> Option<NarrationVoice> {
        let saved = &ReaderSettings::preferences(cx).narration.voices;
        let preferred = self.languages.iter().find_map(|language| saved.get(&NarrationLanguage::Known(language.clone()))).or_else(|| {
            saved.get(&NarrationLanguage::Unspecified).filter(|choice| match choice {
                NarrationVoice::Device(id) => VoiceCatalog::get(cx).voices().iter().find(|voice| voice.id == *id).is_none_or(|voice| reader_speech::voice_matches_languages(voice, &self.languages)),
                _ => true,
            })
        });
        if let Some(choice) = preferred {
            #[cfg(not(target_arch = "wasm32"))]
            let supported = match choice {
                NarrationVoice::Device(_) => true,
                NarrationVoice::Model(id) => reader_speech::find_model(id).is_some_and(|model| model.matches_languages(&self.languages)),
                _ => supports_languages(&self.languages),
            };
            #[cfg(target_arch = "wasm32")]
            let supported = matches!(choice, NarrationVoice::Device(_));
            if supported {
                return Some(choice.clone());
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if supports_languages(&self.languages) {
            return Some(NarrationVoice::Alba);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(model) = reader_speech::model_catalogue().iter().find(|model| model.matches_languages(&self.languages) && reader_speech::is_model_installed(model)) {
            return Some(model.choice());
        }
        self.matching_voices(cx).first().map(|voice| NarrationVoice::Device(voice.id.clone()))
    }

    pub(super) fn reset_source(&mut self) {
        self.text = None;
        self.navigation_task = None;
    }

    fn speech_settings(&self, cx: &App) -> Result<SpeechSettings, &'static str> {
        let (choice, language) = self.resolved_voice(self.choice(cx), cx)?;
        let preferences = ReaderSettings::preferences(cx);
        Ok(SpeechSettings {
            rate: preferences.synchronized.audiobook_speed() as f32,
            // Device voices synthesize outside sherpa-onnx and keep their own pauses.
            sentence_pause: if matches!(choice, NarrationVoice::Device(_)) { 1.0 } else { preferences.narration.sentence_pause_percent as f32 / 100.0 },
            paragraph_pause: preferences.narration.paragraph_pause_ms as f32 / 1000.0,
            languages: vec![language.to_owned()],
            voice: choice,
        })
    }
}

impl PlaybackSource for Narration {
    type Backend = DesktopSpeech;

    fn stopped(&mut self, _backend: Option<&DesktopSpeech>) {
        self.reset_source();
    }
}

pub(crate) fn adjacent_item(current: usize, count: usize, forward: bool) -> Option<usize> {
    if current >= count {
        return None;
    }
    if forward { current.checked_add(1).filter(|index| *index < count) } else { current.checked_sub(1) }
}

impl ReaderView {
    pub(crate) fn lost_narration(&self) -> bool {
        self.tts.backend.as_ref().is_some_and(|speech| !speech.is_current())
    }

    pub(crate) fn narration_navigated(&mut self) {
        if let Some(speech) = &self.tts.backend {
            speech.cancel();
        }
        self.tts.source.reset_source();
        self.tts.error = None;
    }

    pub(super) fn start_tts_items(&mut self, count: usize, index: usize, cursor: u32, cx: &App) -> Result<DesktopSpeech, String> {
        let settings = self.tts.speech_settings(cx).map_err(str::to_owned)?;
        let service = self.tts.backend.take().map_or_else(DesktopSpeech::new, Ok).map_err(|diagnostic| speech_error_message(SpeechFailure::ServiceUnavailable, &diagnostic).to_owned())?;
        service.configure(settings).map_err(|diagnostic| speech_error_message(SpeechFailure::VoiceUnavailable, &diagnostic).to_owned())?;
        #[cfg(target_os = "android")]
        service.set_media_metadata(self.tts.source.media.get_or_insert_with(|| MediaMetadata { title: self.title.clone(), ..Default::default() }));
        service.read_items_from(count, index, cursor);
        Ok(service)
    }

    pub(crate) fn document_narration(languages: &[String], cx: &mut Context<Self>) -> Playback<Narration> {
        VoiceCatalog::ensure(cx);
        cx.observe_global::<VoiceCatalog>(|_, cx| cx.notify()).detach();
        Playback::with_source(Narration::new(languages), cx)
    }

    pub(super) fn refresh_tts_voice(&mut self, cx: &mut Context<Self>) {
        let error = match self.tts.speech_settings(cx) {
            Err(reason) => Some(reason.to_owned()),
            Ok(settings) => self.tts.backend.as_ref().and_then(|service| service.configure(settings).err()).map(|error| speech_error_message(SpeechFailure::VoiceUnavailable, &error).into()),
        };
        if let Some(message) = error {
            self.stop_tts_with_status(message, cx);
        }
    }

    pub fn toggle_narration(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.tts.is_active() {
            return false;
        }
        self.play_pause_tts(cx);
        true
    }

    pub(crate) fn stop_tts_with_status(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.stop_tts(cx);
        self.tts.fail(message);
    }
    /// The navigation button toggles the whole narration session and dock.
    pub(crate) fn press_tts(&mut self, cx: &mut Context<Self>) {
        if matches!(self.document, crate::shell::reader::Document::Comic(_)) {
            return;
        }
        if self.controls.narration_dock_open || self.tts.is_active() {
            self.close_tts_dock(cx);
        } else {
            self.play_pause_tts(cx);
        }
    }

    /// The dock transport keeps its session open when paused or resumed.
    pub(crate) fn play_pause_tts(&mut self, cx: &mut Context<Self>) {
        self.controls.narration_dock_open = true;
        self.tts.progress(self.chapter_key(cx), None, cx);
        Playback::toggle(self, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ReaderPreferences;

    #[gpui::test]
    fn voices_are_remembered_per_language_and_regional_variants_share_a_choice(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let english = DeviceVoice { id: "english".into(), name: "English".into(), language: "en-GB".into(), engine: None };
            let swedish = DeviceVoice { id: "swedish".into(), name: "Swedish".into(), language: "sv-SE".into(), engine: None };
            let mut preferences = ReaderPreferences::default();
            preferences.narration.voices.insert(NarrationLanguage::Known("en".into()), NarrationVoice::Device(english.id.clone()));
            let mut state = Narration::new(&["en".into()]);
            cx.set_global(ReaderSettings { preferences, save: std::rc::Rc::new(|_, _, _| {}) });
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![english.clone(), swedish.clone()]));
            state.current = Some(12);
            ReaderSettings::update(cx, |preferences| {
                preferences.narration.voices.insert(state.selection_language("swe"), NarrationVoice::Device(swedish.id.clone()));
            });
            assert_eq!(state.choice(cx), Some(NarrationVoice::Device("english".into())));
            assert_eq!(state.current, Some(12));
            ReaderSettings::update(cx, |preferences| {
                preferences.narration.voices.insert(state.selection_language("en-US"), NarrationVoice::Device("another-english".into()));
            });
            let preferences = ReaderSettings::preferences(cx);
            assert_eq!(preferences.narration.voices.len(), 2);
            assert_eq!(preferences.narration.voices[&NarrationLanguage::Known("en".into())], NarrationVoice::Device("another-english".into()));
            assert_eq!(preferences.narration.voices[&NarrationLanguage::Known("sv".into())], NarrationVoice::Device("swedish".into()));
            let mut restored = Narration::new(&["sv".into()]);
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![english, swedish]));
            assert_eq!(restored.choice(cx), Some(NarrationVoice::Device("swedish".into())));
            assert!(restored.unavailable_reason(cx).is_none());
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![]));
            assert_eq!(restored.choice(cx), Some(NarrationVoice::Device("swedish".into())));
            assert!(restored.unavailable_reason(cx).is_some());
        });
    }

    #[gpui::test]
    #[cfg(not(target_arch = "wasm32"))]
    fn bundled_voice_replaces_only_its_own_language_selection(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let preferences = ReaderPreferences::default();
            let mut state = Narration::new(&["sv".into()]);
            cx.set_global(ReaderSettings { preferences, save: std::rc::Rc::new(|_, _, _| {}) });
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![DeviceVoice { id: "swedish".into(), name: "Swedish".into(), language: "sv-SE".into(), engine: None }]));
            ReaderSettings::update(cx, |preferences| {
                preferences.narration.voices.insert(NarrationLanguage::Known("sv".into()), NarrationVoice::Device("swedish".into()));
                preferences.narration.voices.insert(state.selection_language("en-GB"), NarrationVoice::Alba);
            });
            assert_eq!(state.choice(cx), Some(NarrationVoice::Device("swedish".into())));
            let preferences = ReaderSettings::preferences(cx);
            assert_eq!(preferences.narration.voices[&NarrationLanguage::Known("en".into())], NarrationVoice::Alba);
            let restored = Narration::new(&["en-US".into()]);
            assert_eq!(restored.choice(cx), Some(NarrationVoice::Alba));
        });
    }

    #[gpui::test]
    fn missing_saved_local_voice_requires_explicit_replacement(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut preferences = ReaderPreferences::default();
            preferences.narration.voices.insert(NarrationLanguage::Known("sv".into()), NarrationVoice::Device("removed".into()));
            let mut state = Narration::new(&["sv".into()]);
            cx.set_global(ReaderSettings { preferences, save: std::rc::Rc::new(|_, _, _| {}) });
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![DeviceVoice { id: "installed".into(), name: "Swedish".into(), language: "sv-SE".into(), engine: None }]));
            assert_eq!(state.choice(cx), Some(NarrationVoice::Device("removed".into())));
            assert!(state.unavailable_reason(cx).is_some());
            assert!(state.service.is_none());
            ReaderSettings::update(cx, |preferences| {
                preferences.narration.voices.insert(NarrationLanguage::Known("sv".into()), NarrationVoice::Device("installed".into()));
            });
            assert!(state.unavailable_reason(cx).is_none());
            assert_eq!(state.chunk_language(cx), "sv-SE");
        });
    }

    #[gpui::test]
    fn catalogue_failure_and_language_mismatch_never_enable_a_fallback(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let preferences = ReaderPreferences::default();
            let mut state = Narration::new(&["sv".into()]);
            cx.set_global(ReaderSettings { preferences, save: std::rc::Rc::new(|_, _, _| {}) });
            cx.default_global::<VoiceCatalog>().loaded(Ok(vec![DeviceVoice { id: "english".into(), name: "English".into(), language: "en-US".into(), engine: None }]));
            assert!(state.matching_voices(cx).is_empty());
            assert!(state.choice(cx).is_none());
            assert!(state.unavailable_reason(cx).is_some());
            cx.default_global::<VoiceCatalog>().loaded(Err("Engine unavailable".into()));
            assert_eq!(state.unavailable_reason(cx), Some(text!(reader::couldn_t_load_the_selected_voice_try_another_voice_if_it_persists)));
            assert!(VoiceCatalog::get(cx).voices().is_empty());
        });
    }

    #[test]
    fn item_skips_stop_at_the_batch_boundaries() {
        assert_eq!(adjacent_item(1, 3, true), Some(2));
        assert_eq!(adjacent_item(1, 3, false), Some(0));
        assert_eq!(adjacent_item(0, 3, false), None);
        assert_eq!(adjacent_item(2, 3, true), None);
        assert_eq!(adjacent_item(0, 0, true), None);
    }

    #[gpui::test]
    fn unsupported_language_cannot_start_the_speech_worker(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let preferences = ReaderPreferences::default();
            let narration = Narration::new(&["sv".into()]);
            cx.set_global(VoiceCatalog::default());
            cx.set_global(ReaderSettings { preferences, save: std::rc::Rc::new(|_, _, _| {}) });
            assert!(narration.unavailable_reason(cx).is_some());
            assert!(Narration::new(&[]).unavailable_reason(cx).is_none());
            assert!(Narration::new(&["en-GB".into()]).unavailable_reason(cx).is_none());
        });
    }
}
