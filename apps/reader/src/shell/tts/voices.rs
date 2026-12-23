//! One installed-voice catalogue and discovery lifecycle for the application.
use gpui::{App, Global, Task};
use reader_speech::{DeviceVoice, SpeechError};
use ui_components::user_facing_error;
use ui_text::text;

#[derive(Default)]
pub(super) struct VoiceCatalog {
    result: Option<Result<Vec<DeviceVoice>, &'static str>>,
    task: Option<Task<()>>,
    pub download: Option<VoiceDownload>,
    pub download_error: Option<String>,
    download_task: Option<Task<()>>,
}
impl Global for VoiceCatalog {}

impl VoiceCatalog {
    pub fn get(cx: &App) -> &Self {
        cx.global::<Self>()
    }
    pub fn voices(&self) -> &[DeviceVoice] {
        self.result.as_ref().and_then(|result| result.as_ref().ok()).map_or(&[], Vec::as_slice)
    }
    pub fn status(&self) -> Option<&'static str> {
        if self.loading() { Some(text!(reader::finding_installed_local_voices)) } else { self.result.as_ref()?.as_ref().err().copied() }
    }
    pub fn loading(&self) -> bool {
        self.task.is_some()
    }

    pub fn ensure(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        cx.set_global(Self::default());
        Self::reload(cx);
    }

    pub fn reload(cx: &mut App) {
        if Self::get(cx).loading() {
            return;
        }
        let task = cx.spawn(async move |cx| {
            let result = {
                let discovery = cx.background_executor().spawn(async { reader_speech::device_voices() });
                let timer = cx.background_executor().timer(std::time::Duration::from_secs(20));
                futures_lite::future::or(discovery, async {
                    timer.await;
                    Err(text!(reader::local_voice_discovery_took_too_long_try_again).into())
                })
                .await
            };
            cx.update(|cx| cx.global_mut::<Self>().loaded(result));
        });
        cx.global_mut::<Self>().task = Some(task);
    }

    pub fn loaded(&mut self, result: Result<Vec<DeviceVoice>, SpeechError>) {
        self.task = None;
        self.result = Some(result.map_err(|error| user_facing_error(&error, text!(reader::couldn_t_load_the_selected_voice_try_another_voice_if_it_persists))));
    }
}

#[derive(Clone)]
pub(super) struct VoiceDownload {
    pub id: String,
    pub percent: u8,
}

enum DownloadUpdate {
    Progress(u8),
    Finished(Result<(), SpeechError>),
}

impl VoiceCatalog {
    pub fn download(id: &str, cx: &mut App) {
        if Self::get(cx).download_task.is_some() {
            return;
        }
        let Some(model) = reader_speech::find_model(id) else {
            return;
        };
        if reader_speech::is_model_installed(model) {
            return;
        }
        let (sender, receiver) = async_channel::bounded(8);
        let worker = cx.background_executor().spawn(async move {
            let mut last = None;
            let result = reader_speech::download_model(model, |done, total| {
                let percent = (done.saturating_mul(100) / total.max(1)).min(100) as u8;
                if last != Some(percent) && sender.try_send(DownloadUpdate::Progress(percent)).is_ok() {
                    last = Some(percent);
                }
            });
            let _ = sender.send(DownloadUpdate::Finished(result)).await;
        });
        let task = cx.spawn(async move |cx| {
            while let Ok(update) = receiver.recv().await {
                match update {
                    DownloadUpdate::Progress(percent) => cx.update(|cx| {
                        if let Some(download) = &mut cx.global_mut::<Self>().download {
                            download.percent = percent;
                        }
                    }),
                    DownloadUpdate::Finished(result) => {
                        worker.await;
                        cx.update(|cx| {
                            let catalogue = cx.global_mut::<Self>();
                            catalogue.download = None;
                            catalogue.download_task = None;
                            catalogue.download_error = result.err().map(|error| {
                                log::warn!("Voice download failed: {error}");
                                text!(reader::could_not_download_voice).to_owned()
                            });
                        });
                        break;
                    }
                }
            }
        });
        let catalogue = cx.global_mut::<Self>();
        catalogue.download = Some(VoiceDownload { id: id.into(), percent: 0 });
        catalogue.download_error = None;
        catalogue.download_task = Some(task);
    }
}
