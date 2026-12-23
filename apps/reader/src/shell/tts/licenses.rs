//! Minimum voice credits, source links, licenses and modification notices.
use gpui::prelude::*;
use gpui::{App, Window, div, px};
use gpui_component::WindowExt;
use ui_components as components;
use ui_text::text;

pub(super) fn open(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |dialog, window, cx| {
        let theme = components::browser_theme(cx);
        let mut notices = vec![(
            "Alba".to_owned(),
            "University of Edinburgh Alba corpus; Piper project; Sherpa-ONNX conversion. Modified by Bokheim to reduce RAM use and converted to ORT. Trained weights unchanged.".to_owned(),
            "https://datashare.ed.ac.uk/handle/10283/3270".to_owned(),
            "CC BY 4.0".to_owned(),
            "https://creativecommons.org/licenses/by/4.0/".to_owned(),
        )];
        #[cfg(not(target_os = "android"))]
        notices.push((
            "George".to_owned(),
            "Kokoro by hexgrad; voice bm_george. Converted to ORT by Bokheim.".to_owned(),
            "https://huggingface.co/hexgrad/Kokoro-82M".to_owned(),
            "Apache-2.0".to_owned(),
            "https://www.apache.org/licenses/LICENSE-2.0".to_owned(),
        ));
        notices.extend(reader_speech::model_catalogue().iter().map(|model| (model.name.clone(), format!("{} {}", model.attribution, model.changes), model.source_url.clone(), model.license.clone(), model.license_url.clone())));
        let rows = notices.into_iter().enumerate().map(|(index, (name, credit, source, license, url))| {
            components::column(4.0).child(name).child(components::supporting_text(credit, theme)).child(
                components::row(8.0)
                    .child(components::link_button(("voice-source", index), text!(reader::voice_source), false).on_click(move |_, _, cx| cx.open_url(&source)))
                    .child(components::link_button(("voice-license", index), license, false).on_click(move |_, _, cx| cx.open_url(&url))),
            )
        });
        components::confirmation_dialog(dialog, window).title(text!(reader::voice_licenses)).child(div().id("voice-license-list").max_h(px(420.0)).overflow_y_scroll().child(components::column(12.0).children(rows)))
    });
}
