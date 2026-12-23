//! Kobo device chrome sits above the browser, independently of browser routes.
use gpui::div;
use ui_components::{content_button, normal_button, notify_error as notify_action_error, toolbar_button};
use ui_text::text;

mod battery;
mod brightness;
mod wifi;
use brightness::BrightnessControls;
use gpui::prelude::*;
use gpui::{Context, Div, Entity, Render, Stateful, Window, px, rems};
use gpui_component::{Disableable, Icon, Sizable, Size, switch::Switch};
use kobo_device::bluetooth::{Request as BluetoothRequest, Status as BluetoothStatus};
use std::time::Duration;
use ui_components as components;
use ui_components::{Button, kobo::DevicePopover as Popover};
use wifi::WifiPanel;

const DEVICE_BAR_SIZE_REM: f32 = components::TOPBAR_ACTION_SIZE_REM;
const DEVICE_ICON_SIZE_REM: f32 = components::KOBO_TOPBAR_ICON_SIZE_REM;
const CABLE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Power menu actions that confirm before Bokheim exits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PowerAction {
    PowerOff,
    Reboot,
    ConnectToComputer,
}

impl PowerAction {
    /// The launcher's exit-action name.
    fn exit_action(self) -> &'static str {
        match self {
            Self::PowerOff => "poweroff",
            Self::Reboot => "reboot",
            Self::ConnectToComputer => "usb-storage",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::PowerOff => text!(device::power_off),
            Self::Reboot => text!(common::restart),
            Self::ConnectToComputer => text!(device::connect_to_computer),
        }
    }
}

fn device_button(id: &'static str, label: impl Into<gpui::SharedString>, icon: impl Into<Icon>) -> Button {
    toolbar_button(id).with_size(Size::Large).icon(icon).aria_label(label).size(rems(DEVICE_BAR_SIZE_REM)).p_0().items_center().justify_center()
}

pub(super) struct KoboDeviceBar {
    panel: Entity<WifiPanel>,
    bluetooth: Entity<BluetoothPanel>,
    brightness: Entity<BrightnessControls>,
    battery: Entity<battery::BatteryPanel>,
    services: browser_ui::AppServices,
    auto_rotate: bool,
    power_menu_open: bool,
    power_error: Option<String>,
    power_confirmation: Option<PowerAction>,
    cable_connected: bool,
    connecting_to_computer: bool,
}
impl KoboDeviceBar {
    pub(super) fn new(services: browser_ui::AppServices, auto_rotate: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let brightness = cx.new(|cx| BrightnessControls::new(window, cx));
        let battery = cx.new(|cx| battery::BatteryPanel::new(cx));
        cx.observe(&battery, |_, _, cx| cx.notify()).detach();
        let panel = cx.new(|cx| WifiPanel::new(window, cx));
        cx.observe(&panel, |_, _, cx| cx.notify()).detach();
        let bluetooth = cx.new(|cx| BluetoothPanel::new(window, cx));
        cx.observe(&bluetooth, |_, _, cx| cx.notify()).detach();
        let app = cx.to_async();
        let idle_app = app.clone();
        gpui_kobo::on_idle_sleep_check(move || idle_app.update(|cx| crate::playback::kobo_idle_sleep_allowed(cx)));
        gpui_kobo::on_prepare_sleep(move || {
            let _ = app.update(crate::playback::prepare_kobo_sleep);
        });
        let (power_events, pending_power_events) = async_channel::bounded(1);
        gpui_kobo::on_power_event(move || {
            let _ = power_events.try_send(());
        });
        cx.spawn_in(window, async move |bar, cx| {
            while pending_power_events.recv().await.is_ok() {
                if bar
                    .update_in(cx, |bar, window, cx| {
                        if gpui_kobo::take_power_menu_request() {
                            bar.power_menu_open = !bar.power_menu_open;
                            cx.notify();
                        }
                        if let Some(message) = gpui_kobo::take_power_message() {
                            match message {
                                gpui_kobo::KoboPowerMessage::LowBattery(percent) => {
                                    bar.power_error = Some(format!(text!(startup::battery_low_connect_a_charger), percent = percent));
                                    bar.power_menu_open = true;
                                }
                                gpui_kobo::KoboPowerMessage::Failed(error) => {
                                    let error = operation_failure::OperationError::from_error(error.as_ref());
                                    notify_action_error("kobo-power", components::user_facing_error(&error, text!(device::couldn_t_complete_the_power_action_retry_or_restart_the_app)), window, cx);
                                }
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        // A cable plugged in while Bokheim runs offers to share the books.
        // One already present at launch does not.
        let executor = cx.background_executor().clone();
        cx.spawn(async move |bar, cx| {
            let mut connected = executor.spawn(async { kobo_device::battery::external_power() }).await;
            loop {
                executor.timer(CABLE_POLL_INTERVAL).await;
                let now = executor.spawn(async { kobo_device::battery::external_power() }).await;
                if now == connected {
                    continue;
                }
                connected = now;
                if bar.update(cx, |bar, cx| bar.cable_changed(now, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { panel, bluetooth, brightness, battery, services, auto_rotate, power_menu_open: false, power_error: None, power_confirmation: None, cable_connected: kobo_device::battery::external_power(), connecting_to_computer: false }
    }

    fn cable_changed(&mut self, connected: bool, cx: &mut Context<Self>) {
        self.cable_connected = connected;
        if connected {
            self.power_menu_open = true;
            self.power_confirmation = Some(PowerAction::ConnectToComputer);
        } else if self.power_confirmation == Some(PowerAction::ConnectToComputer) && !self.connecting_to_computer {
            self.power_confirmation = None;
            self.power_menu_open = false;
        }
        cx.notify();
    }

    fn confirm_power_action(&mut self, action: PowerAction, window: &mut Window, cx: &mut Context<Self>) {
        if action != PowerAction::ConnectToComputer {
            self.exit_kobo(action.exit_action(), window, cx);
            return;
        }
        if self.connecting_to_computer {
            return;
        }
        if std::env::var_os("BOKHEIM_KOBO_EXIT_ACTION_FILE").is_none() {
            notify_action_error("kobo-power", text!(device::reinstall_using_the_latest_installer_then_retry_this_action), window, cx);
            return;
        }
        // The storage is unmounted next, so all library work must settle first.
        self.connecting_to_computer = true;
        cx.notify();
        let services = self.services.clone();
        cx.spawn_in(window, async move |bar, cx| {
            let closed = services.close_for_storage_export().await;
            let _ = bar.update_in(cx, |bar, window, cx| match closed {
                Ok(()) => bar.exit_kobo(action.exit_action(), window, cx),
                Err(error) => {
                    // Libraries may be partly closed. Starting again reopens them.
                    log::warn!("Could not prepare libraries for USB storage: {error}");
                    bar.exit_kobo("restart", window, cx);
                }
            });
        })
        .detach();
    }

    fn exit_kobo(&mut self, action: &str, window: &mut Window, cx: &mut Context<Self>) {
        // Older launchers do not offer the exit action file.
        let Some(path) = std::env::var_os("BOKHEIM_KOBO_EXIT_ACTION_FILE") else {
            notify_action_error("kobo-power", text!(device::reinstall_using_the_latest_installer_then_retry_this_action), window, cx);
            cx.notify();
            return;
        };
        match std::fs::write(path, action) {
            Ok(()) => cx.quit(),
            Err(error) => {
                log::warn!("Could not leave Bokheim: {error}");
                notify_action_error("kobo-power", text!(device::couldn_t_exit_the_app_restart_it_and_retry), window, cx);
                cx.notify();
            }
        }
    }
}
impl KoboDeviceBar {
    fn render_bar(&mut self, compact: bool, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = components::browser_theme(cx);
        let has_frontlight = components::kobo::has_frontlight(cx);
        let has_gyroscope = components::kobo::has_gyroscope(cx);
        let has_bluetooth = components::kobo::has_bluetooth(cx);
        let state = self.panel.read(cx);
        let label = state.label();
        let icon = state.icon();
        let panel = self.panel.clone();
        let rotate_services = self.services.clone();
        let rotate_icon = if self.auto_rotate { "icons/lock-open.svg" } else { "icons/lock.svg" };
        let rotate_label = if self.auto_rotate { text!(device::auto_rotate_on) } else { text!(device::auto_rotate_off) };
        let bluetooth = self.bluetooth.clone();
        let bluetooth_state = bluetooth.read(cx).status.clone();
        let bluetooth_icon = if bluetooth_state.powered { "icons/bluetooth.svg" } else { "icons/bluetooth-off.svg" };
        let bluetooth_label = if bluetooth_state.available { if bluetooth_state.powered { text!(device::bluetooth_on) } else { text!(device::bluetooth_off) } } else { text!(device::bluetooth_unavailable) };
        div()
            .id("kobo-device-topbar")
            .flex_none()
            .flex()
            .items_center()
            .h(rems(DEVICE_BAR_SIZE_REM))
            .when(!compact, |bar| bar.w_full().px(px(components::CONTENT_INSET)))
            .gap(px(12.0))
            .bg(theme.page_bg)
            .child(
                Popover::new("kobo-power-menu")
                    .anchor(gpui::Anchor::TopLeft)
                    .p_0()
                    .open(self.power_menu_open)
                    .on_open_change(cx.listener(|bar, open, _, cx| {
                        bar.power_menu_open = *open;
                        if !*open {
                            bar.power_confirmation = None;
                        }
                        cx.notify();
                    }))
                    .trigger(device_button("kobo-power-button", text!(device::power), Icon::empty().path("icons/power.svg")))
                    .child(
                        components::kobo::panel(window, cx)
                            .child(components::kobo::panel_header(text!(device::power)).child(components::kobo::panel_close()))
                            .when(self.power_confirmation.is_none(), |panel| {
                                panel
                                    .child(normal_button("kobo-sleep").label(text!(common::sleep)).w_full().justify_start().min_h(px(52.0)).on_click(cx.listener(|bar, _, _, cx| {
                                        bar.power_menu_open = false;
                                        cx.notify();
                                        gpui_kobo::request_sleep();
                                    })))
                                    .when(self.cable_connected, |panel| {
                                        panel.child(normal_button("kobo-connect-computer").label(text!(device::connect_to_computer)).w_full().justify_start().min_h(px(52.0)).on_click(cx.listener(|bar, _, _, cx| {
                                            bar.power_confirmation = Some(PowerAction::ConnectToComputer);
                                            cx.notify();
                                        })))
                                    })
                                    .child(normal_button("kobo-return").label(text!(device::return_to_kobo)).w_full().justify_start().min_h(px(52.0)).on_click(|_, _, cx| cx.quit()))
                                    .child(normal_button("kobo-poweroff").label(text!(device::power_off)).w_full().justify_start().min_h(px(52.0)).on_click(cx.listener(|bar, _, _, cx| {
                                        bar.power_confirmation = Some(PowerAction::PowerOff);
                                        cx.notify();
                                    })))
                                    .child(normal_button("kobo-restart").label(text!(common::restart)).w_full().justify_start().min_h(px(52.0)).on_click(cx.listener(|bar, _, _, cx| {
                                        bar.power_confirmation = Some(PowerAction::Reboot);
                                        cx.notify();
                                    })))
                            })
                            .when_some(self.power_confirmation, |panel, action| {
                                let connecting = self.connecting_to_computer;
                                panel
                                    .child(action.label())
                                    .when(action == PowerAction::ConnectToComputer, |panel| {
                                        panel.child(div().text_color(theme.text_muted).child(if connecting { text!(device::finishing_current_operations) } else { text!(device::connect_to_computer_message) }))
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .justify_end()
                                            .gap(px(12.0))
                                            .child(normal_button("kobo-power-cancel").label(text!(common::cancel)).disabled(connecting).on_click(cx.listener(|bar, _, _, cx| {
                                                bar.power_confirmation = None;
                                                cx.notify();
                                            })))
                                            .child(
                                                normal_button("kobo-power-confirm")
                                                    .label(if action == PowerAction::ConnectToComputer { text!(device::connect) } else { action.label() })
                                                    .disabled(connecting)
                                                    .on_click(cx.listener(move |bar, _, window, cx| bar.confirm_power_action(action, window, cx))),
                                            ),
                                    )
                            })
                            .children(self.power_error.clone()),
                    ),
            )
            .when(!compact, |bar| bar.child(div().flex_1()))
            .when(has_frontlight, |bar| bar.child(brightness::popover(self.brightness.clone()).trigger(device_button("kobo-brightness-button", text!(common::brightness), gpui_component::IconName::Sun))))
            .when(has_gyroscope, |bar| {
                bar.child(device_button("kobo-auto-rotate-button", rotate_label, Icon::empty().path(rotate_icon)).on_click(cx.listener(move |bar, _, _, cx| {
                    bar.auto_rotate = !bar.auto_rotate;
                    rotate_services.save_kobo_auto_rotate(bar.auto_rotate, cx);
                    cx.notify();
                })))
            })
            .when(has_bluetooth, |bar| {
                bar.child(
                    Popover::new("kobo-bluetooth-popup")
                        .anchor(gpui::Anchor::TopRight)
                        .p_0()
                        .trigger(device_button("kobo-bluetooth-button", bluetooth_label, Icon::empty().path(bluetooth_icon)))
                        .on_open_change({
                            let bluetooth = bluetooth.clone();
                            move |open, window, cx| {
                                if *open {
                                    bluetooth.update(cx, |panel, cx| panel.run(BluetoothRequest::Status, window, cx));
                                }
                            }
                        })
                        .child(bluetooth),
                )
            })
            .child(battery::popover(&self.battery, cx))
            .child(
                Popover::new("kobo-wifi-popup")
                    .anchor(gpui::Anchor::TopRight)
                    .p_0()
                    .shadow_none()
                    .border_color(theme.text)
                    .trigger(device_button("kobo-wifi-button", label, Icon::empty().path(icon)))
                    .on_open_change(move |open, window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.set_open(*open, window, cx);
                        });
                    })
                    .child(self.panel.clone()),
            )
    }
}

impl Render for KoboDeviceBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_bar(false, window, cx)
    }
}

/// The same controls and ordering as browse, fitted into a reader header.
pub(super) struct KoboDeviceHeader {
    bar: Entity<KoboDeviceBar>,
    _updates: gpui::Subscription,
}

impl KoboDeviceHeader {
    pub(super) fn new(bar: Entity<KoboDeviceBar>, cx: &mut Context<Self>) -> Self {
        let updates = cx.observe(&bar, |_, _, cx| cx.notify());
        Self { bar, _updates: updates }
    }
}

impl Render for KoboDeviceHeader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.bar.update(cx, |bar, cx| bar.render_bar(true, window, cx))
    }
}

#[derive(Clone, PartialEq)]
enum BluetoothOperation {
    Power,
    Scan,
    Connect(String),
}

struct BluetoothPanel {
    status: BluetoothStatus,
    operation: Option<BluetoothOperation>,
    reading: bool,
    error: Option<String>,
}

impl BluetoothPanel {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        if components::kobo::has_bluetooth(cx) {
            cx.spawn_in(window, async move |panel, cx| {
                let _ = panel.update_in(cx, |panel, window, cx| panel.run(BluetoothRequest::Status, window, cx));
            })
            .detach();
        }
        Self { status: BluetoothStatus { available: kobo_device::bluetooth::available(), ..BluetoothStatus::default() }, operation: None, reading: false, error: None }
    }

    fn run(&mut self, request: BluetoothRequest, window: &mut Window, cx: &mut Context<Self>) {
        let operation = match &request {
            BluetoothRequest::Status => None,
            BluetoothRequest::Power(_) => Some(BluetoothOperation::Power),
            BluetoothRequest::Scan => Some(BluetoothOperation::Scan),
            BluetoothRequest::Connect(address) => Some(BluetoothOperation::Connect(address.clone())),
        };
        if self.operation.is_some() || (operation.is_none() && self.reading) {
            return;
        }
        let reading = operation.is_none();
        if reading {
            self.reading = true;
        } else {
            self.operation = operation;
            self.error = None;
            cx.notify();
        }
        cx.spawn_in(window, async move |panel, cx| {
            let result = kobo_device::control::bluetooth(request).await;
            let _ = panel.update_in(cx, |panel, window, cx| {
                if reading {
                    panel.reading = false;
                    // A status read begun before an action must not undo it.
                    if panel.operation.is_some() {
                        return;
                    }
                }
                let previous = (panel.status.clone(), panel.error.clone());
                if !reading {
                    panel.operation = None;
                }
                match result {
                    Ok(status) => {
                        panel.status = status;
                        panel.error = None;
                    }
                    Err(error) => {
                        log::warn!("Bluetooth control failed: {error}");
                        if reading {
                            panel.error = Some(text!(device::couldn_t_change_bluetooth_retry_or_restart_the_app).into());
                        } else {
                            notify_action_error("kobo-bluetooth", text!(device::couldn_t_change_bluetooth_retry_or_restart_the_app), window, cx);
                        }
                    }
                }
                if !reading || previous != (panel.status.clone(), panel.error.clone()) {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for BluetoothPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = components::browser_theme(cx);
        let enabled = self.status.powered;
        let busy = self.operation.is_some();
        let scanning = self.operation == Some(BluetoothOperation::Scan);
        let mut panel = components::kobo::panel(window, cx).child(
            components::kobo::panel_header(text!(device::bluetooth))
                .child(
                    Switch::new("bluetooth-power")
                        .label(if enabled { text!(common::on) } else { text!(common::off) })
                        .checked(enabled)
                        .disabled(busy || !self.status.available)
                        .on_click(cx.listener(|panel, enabled, window, cx| panel.run(BluetoothRequest::Power(*enabled), window, cx))),
                )
                .child(
                    device_button("bluetooth-refresh", text!(device::search_for_devices), Icon::empty().path("icons/redo-2.svg"))
                        .disabled(busy || (!enabled && self.status.available))
                        .on_click(cx.listener(|panel, _, window, cx| panel.run(if panel.status.available { BluetoothRequest::Scan } else { BluetoothRequest::Status }, window, cx))),
                )
                .child(components::kobo::panel_close()),
        );
        if !self.status.available {
            panel = panel.child(div().text_color(theme.text_muted).child(text!(device::bluetooth_unavailable)));
        } else if enabled {
            if self.status.devices.is_empty() && !scanning {
                panel = panel.child(div().text_color(theme.text_muted).child(text!(device::no_devices_found_press_refresh_to_search)));
            }
            for (index, device) in self.status.devices.iter().enumerate() {
                let address = device.address.clone();
                let connected = device.connected;
                let connecting = self.operation.as_ref() == Some(&BluetoothOperation::Connect(address.clone()));
                panel = panel.child(
                    content_button(format!("bluetooth-device-{index}"))
                        .w_full()
                        .justify_start()
                        .min_h(px(52.0))
                        .when(connected, |button| button.icon(Icon::empty().path("icons/check.svg")))
                        .child(div().flex_1().min_w_0().truncate().child(device.name.clone()))
                        .children(connecting.then_some(text!(device::connecting)))
                        .disabled(busy && !connecting)
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            if !connected {
                                panel.run(BluetoothRequest::Connect(address.clone()), window, cx);
                            }
                        })),
                );
            }
        }
        panel = panel.child(div().min_h(px(24.0)).text_color(theme.text_muted).children(self.error.clone().or_else(|| scanning.then(|| text!(device::searching).to_owned()))));
        panel
    }
}
