//! Kobo volume controls open from the speaker icon and commit on release.

use gpui::{Anchor, AppContext, Context, Entity, Render, Window, div, prelude::*, px, rems};
use gpui_component::{
    Icon,
    popover::Popover,
    slider::{SliderEvent, SliderState},
};
use ui_components::{self as components, BrowserTheme, Button};
use ui_text::text;

use crate::AudioEngine;

pub(super) fn button(theme: BrowserTheme) -> Popover {
    let trigger = components::playback_secondary_button(components::icon_button("audiobook-volume", text!(audiobook::volume), Icon::empty().path("icons/speaker-high.svg"))).text_color(theme.text);
    Popover::new("audiobook-volume-popup").anchor(Anchor::BottomRight).p_0().trigger(trigger).content(|_, window, cx| {
        let controls = window.use_keyed_state(("audiobook-volume-controls", cx.entity_id()), cx, |_, cx| VolumeControls::new(cx));
        controls.update(cx, |panel, cx| {
            let percent = f32::from(AudioEngine::volume_percent());
            if panel.slider.read(cx).value().start() != percent {
                panel.slider.update(cx, |slider, cx| slider.set_value(percent, window, cx));
                cx.notify();
            }
        });
        controls
    })
}

struct VolumeControls {
    slider: Entity<SliderState>,
}

impl VolumeControls {
    fn new(cx: &mut Context<Self>) -> Self {
        let slider = cx.new(|_| SliderState::new().min(0.0).max(100.0).step(10.0).default_value(f32::from(AudioEngine::volume_percent())));
        cx.subscribe(&slider, |_, _, event, cx| {
            if let SliderEvent::Release(value) = event {
                AudioEngine::set_volume_percent(value.start().round().clamp(0.0, 100.0) as u8);
                cx.notify();
            }
        })
        .detach();
        Self { slider }
    }

    fn step_button(&self, increase: bool, cx: &Context<Self>) -> Button {
        let percent = self.slider.read(cx).value().start();
        components::settings_stepper_button(if increase { "audiobook-volume-up" } else { "audiobook-volume-down" }, if increase { "+" } else { "−" }, if increase { percent >= 100.0 } else { percent <= 0.0 })
            .h(rems(3.0))
            .aria_label(if increase { text!(audiobook::increase_volume) } else { text!(audiobook::decrease_volume) })
            .on_click(cx.listener(move |panel, _, window, cx| {
                let percent = (panel.slider.read(cx).value().start() + if increase { 10.0 } else { -10.0 }).clamp(0.0, 100.0);
                AudioEngine::set_volume_percent(percent as u8);
                panel.slider.update(cx, |slider, cx| slider.set_value(percent, window, cx));
                cx.notify();
            }))
    }
}

impl Render for VolumeControls {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let percent = self.slider.read(cx).value().start() as u8;
        components::kobo::panel(window, cx)
            .child(components::kobo::panel_header(format!(text!(audiobook::volume_percent), percent = percent)).child(components::kobo::panel_close()))
            .child(div().flex().items_center().gap(px(12.0)).child(self.step_button(false, cx)).child(div().flex_1().min_w_0().child(components::kobo::ReleaseSlider::new(&self.slider, false))).child(self.step_button(true, cx)))
    }
}
