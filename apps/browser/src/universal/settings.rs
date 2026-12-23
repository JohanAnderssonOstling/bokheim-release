//! Account, appearance and library presentation settings.
//!
//! Preference edits use the shared [`Preferences`] store.
//!
//! Appearance leads, with Account beside it when space allows. Libraries and
//! Dictionaries share the next row on wide screens and stack on narrow ones.
//! Account and library sections observe state supplied by backend services.

use library_management::account::Client as AccountClient;
use ui_components::SettingsControlWidth;
use ui_text::text;

mod font_picker;
#[cfg(feature = "kobo")]
mod kobo_updates;

use ui_components::user_facing_error;

use crate::services::UpdateControls;

use app_preferences::{BrowsingPreferencePatch, CoverText, UI_FONT_SIZE_MAX, UI_FONT_SIZE_MIN, UiFontFamily};
use gpui::prelude::*;
use gpui::{Context, Div, Entity, IntoElement, Render, Task, Window, div, px};
#[cfg(feature = "kobo")]
use gpui_component::WindowExt;
use ui_components as components;
use ui_components::Button;

use crate::navigation::Libraries;
use crate::preferences::Preferences;
use crate::services::AppServices;
use crate::universal::account_settings::AccountSettings;
use crate::universal::library_settings::LibrarySettings;

#[cfg(feature = "kobo")]
fn kobo_setting_recovery(error: &std::io::Error) -> &'static str {
    log::warn!("Could not save Kobo power setting: {error}");
    match app::Failure::from_io(error.kind()) {
        Some(app::Failure::StorageFull) => text!(settings::not_enough_storage_to_save_settings_free_up_device_space_and_retry),
        Some(app::Failure::ReadOnlyStorage) => text!(settings::device_storage_is_read_only_it_must_be_writable_to_save_settings),
        Some(app::Failure::PermissionDenied) => text!(settings::access_to_the_settings_file_or_folder_was_denied_check_their_permissions),
        _ => "",
    }
}

pub(crate) struct SettingsPage {
    dictionaries: Entity<dictionary_settings::DictionarySettings>,
    shortcuts: Entity<components::KeyboardShortcutEditor>,
    font_picker: Option<Entity<components::FontPicker>>,
    updates: Option<Entity<UpdateControls>>,
    _update_changes: Option<gpui::Subscription>,
    _preference_changes: gpui::Subscription,
    preferences: Entity<Preferences>,
    account: Entity<AccountSettings>,
    account_client: Entity<AccountClient>,
    account_details: Option<Task<()>>,
    libraries: Entity<LibrarySettings>,
}

impl SettingsPage {
    pub(crate) fn open_root(&mut self, cx: &mut Context<Self>) {
        self.shortcuts.update(cx, |editor, cx| editor.cancel_capture(cx));
        cx.notify();
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if open && self.account_details.is_none() {
            let mut updates = self.account_client.read(cx).subscribe_overview();
            self.account_client.update(cx, |_, cx| cx.notify());
            let account = self.account_client.downgrade();
            self.account_details = Some(cx.spawn(async move |_, cx| {
                while updates.changed().await.is_ok() {
                    cx.wait_for_update_slot().await;
                    if account.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        } else if !open {
            self.account_details = None;
        }
    }

    pub(crate) fn new(services: AppServices, account_client: Entity<AccountClient>, active_library: Entity<Libraries>, preferences: Entity<Preferences>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(not(feature = "kobo"))]
        let updates = services.updates.clone();
        #[cfg(feature = "kobo")]
        let updates = Some(kobo_updates::bind(cx));
        let account = cx.new(|cx| AccountSettings::new(account_client.clone(), window, cx));
        let libraries = cx.new(|cx| LibrarySettings::new(&services, account_client.clone(), active_library, cx));
        let update_changes = updates.as_ref().map(|updates| cx.observe(updates, |_, _, cx| cx.notify()));
        let preference_changes = cx.observe(&preferences, |_, _, cx| cx.notify());
        #[cfg(target_os = "android")]
        cx.observe_global::<crate::AndroidStoragePolicy>(|_: &mut Self, cx| cx.notify()).detach();
        let dictionaries = cx.new(|cx| dictionary_settings::DictionarySettings::new(dictionary_settings::client(cx), Vec::new(), cx));
        let shortcuts = cx.new(|cx| components::KeyboardShortcutEditor::new(components::ShortcutPage::Browse, cx));
        Self { dictionaries, shortcuts, font_picker: None, updates, _update_changes: update_changes, _preference_changes: preference_changes, preferences, account, account_client, account_details: None, libraries }
    }

    #[cfg(feature = "kobo")]
    fn confirm_uninstall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, window, cx| {
            let theme = components::browser_theme(cx);
            let page = page.clone();
            let cancel = components::dialog_cancel_button("cancel-uninstall-bokheim", text!(common::cancel)).on_click(|_, window, cx| window.close_dialog(cx));
            let uninstall = components::normal_button("confirm-uninstall-bokheim").label(text!(settings::uninstall)).on_click(move |_, window, cx| {
                window.close_dialog(cx);
                let _ = page.update(cx, |_, cx| {
                    let result = kobo_update::request_uninstall().map_err(|error| match error {
                        kobo_update::UninstallError::LauncherUpgradeRequired => text!(settings::reinstall_with_the_latest_installer_before_uninstalling_from_settings).to_owned(),
                        kobo_update::UninstallError::LauncherUnavailable => text!(settings::the_kobo_launcher_is_unavailable_2).to_owned(),
                        kobo_update::UninstallError::Failed(error) => user_facing_error(&library_management::ManagementError::from(error), text!(settings::couldn_t_start_uninstalling_restart_the_app_and_retry)).to_owned(),
                    });
                    match result {
                        Ok(()) => cx.quit(),
                        Err(error) => {
                            crate::ui::notify_error("kobo-uninstall", error, window, cx);
                        }
                    }
                });
            });
            components::confirmation_dialog_row(components::confirmation_dialog(dialog, window), text!(settings::uninstall_bokheim_and_return_to_kobo_your_books_and_settings_will_be), cancel, uninstall, theme)
        });
    }

    /// One conditional update section. The backend decides which
    /// state needs attention; recoverable errors are never dialogs.
    fn update_row(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let theme = components::browser_theme(cx);
        let controls = self.updates.as_ref()?;
        #[cfg(feature = "kobo")]
        {
            use crate::services::updates::UpdateView;
            if matches!(controls.read(cx).view, UpdateView::Hidden | UpdateView::Current { .. } | UpdateView::Checking) {
                return None;
            }
        }
        crate::services::updates::render_row(controls, "apply-update", theme, cx)
    }

    /// Applies a preference, and on failure says which setting did not take and
    /// what is still on screen.
    ///
    /// "Could not save setting" is true of every control on the page, which
    /// makes it useless on the one that was just pressed — and the interface
    /// goes on showing the old value, which without being told reads as the
    /// press having done nothing at all.
    fn update_browsing(&mut self, patch: BrowsingPreferencePatch, window: &mut Window, cx: &mut Context<Self>) {
        let showing = self.preferences.read(cx).browsing();
        let (setting, current) = match &patch {
            BrowsingPreferencePatch::Animations(_) => (text!(settings::animations), if showing.animations() { text!(common::on) } else { text!(common::off) }.to_owned()),
            BrowsingPreferencePatch::Theme(_) => (text!(settings::application_theme), showing.theme().label().to_owned()),
            BrowsingPreferencePatch::Palette(_, _) => {
                let appearance = showing.appearance_override().unwrap_or_else(|| components::theme::resolved_appearance(cx));
                (text!(settings::application_theme), components::theme_choice_label(showing.theme(), appearance))
            }
            BrowsingPreferencePatch::UiFontSizePx(_) => (text!(settings::ui_font_size), format!("{}px", showing.ui_font_size_px())),
            BrowsingPreferencePatch::UiFontFamily(_) | BrowsingPreferencePatch::CustomUiFontFamily(_) => (text!(settings::ui_typeface), showing.ui_font_name().to_owned()),
            BrowsingPreferencePatch::CoverText(_) => (text!(settings::cover_text), showing.cover_text().label().to_owned()),
            BrowsingPreferencePatch::BookListView(_) => (text!(browse::view), showing.book_list_view().label().to_owned()),
            BrowsingPreferencePatch::GraphView(_) => (text!(browse::view), if showing.graph_view() { text!(browse::show_as_graph) } else { showing.book_list_view().label() }.to_owned()),
            BrowsingPreferencePatch::GraphSidebarWidthPx(_) => (text!(browse::books), format!("{}px", showing.graph_sidebar_width_px())),
            BrowsingPreferencePatch::GeneratedCoversOnly(_) => (text!(settings::covers), if showing.generated_covers_only() { text!(settings::generated) } else { text!(settings::book_art) }.to_owned()),
            BrowsingPreferencePatch::CatalogGrouping(_) => (text!(settings::catalog_grouping), showing.catalog_grouping().label().to_owned()),
            BrowsingPreferencePatch::CatalogLanguages(_) => {
                (text!(settings::catalog_languages), showing.catalog_languages().map_or_else(|| text!(settings::default).into(), |languages| if languages.is_empty() { text!(browse::any).into() } else { languages.join(", ") }))
            }
            BrowsingPreferencePatch::KeyboardShortcuts(_) => (text!(settings::keyboard_shortcuts), text!(settings::previous_shortcuts).to_owned()),
            BrowsingPreferencePatch::KeyboardLayouts(_) => (text!(settings::keyboard_layouts), showing.keyboard_layouts().join(", ")),
        };
        let result = self.preferences.update(cx, |preferences, cx| preferences.update_browsing(patch, cx));
        if let Err(error) = result {
            crate::ui::notify_error("settings-save", format!(text!(settings::was_not_saved_still_showing), user_facing_error(&error, ""), current = current, setting = setting), window, cx);
        }
        cx.notify();
    }

    fn preference_button(button: Button, patch: BrowsingPreferencePatch, cx: &Context<Self>) -> Button {
        button.on_click(cx.listener(move |page, _, window, cx| page.update_browsing(patch.clone(), window, cx)))
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = components::browser_theme(cx);
        let preferences = self.preferences.read(cx).browsing();
        let desktop = !components::uses_mobile_navigation(window) && !cfg!(feature = "kobo");
        let current_font_size = preferences.ui_font_size_px();

        #[cfg(not(feature = "kobo"))]
        let application_themes = {
            let selected = cx.try_global::<components::theme::SelectedPalette>().map(|selection| (selection.0, selection.1));
            let target = cx.entity().downgrade();
            components::theme_picker("application-theme", selected, move |theme, appearance, window, cx| {
                let _ = target.update(cx, |page, cx| page.update_browsing(BrowsingPreferencePatch::Palette(theme, appearance), window, cx));
            })
        };

        let [decrease, increase] = [
            ("decrease-ui-font-size", "−", components::configured_shortcut_tooltip(text!(common::decrease_interface_font_size), "browse.font_decrease", cx), current_font_size.saturating_sub(1).max(UI_FONT_SIZE_MIN), UI_FONT_SIZE_MIN),
            ("increase-ui-font-size", "+", components::configured_shortcut_tooltip(text!(common::increase_interface_font_size), "browse.font_increase", cx), current_font_size.saturating_add(1).min(UI_FONT_SIZE_MAX), UI_FONT_SIZE_MAX),
        ]
        .map(|(id, label, tooltip, value, limit)| Self::preference_button(components::settings_stepper_button(id, label, current_font_size == limit).tooltip(tooltip), BrowsingPreferencePatch::UiFontSizePx(value), cx));
        let font_size = components::settings_stepper(decrease, format!("{current_font_size}px"), increase, theme);

        let font_family_width;
        let font_families = {
            let labels =
                if cfg!(target_arch = "wasm32") { vec![text!(common::serif), text!(common::sans_serif)] } else { vec![text!(common::serif), text!(common::sans_serif), preferences.custom_ui_font_family().unwrap_or(text!(common::custom))] };
            let sample_width = components::interface_label_width(text!(common::aa), 1.25, window, cx);
            font_family_width = (components::equal_choice_group_width(&labels, components::TEXT_SM, f32::from(sample_width) + 2.0 * components::SPACE_SM + components::SPACE_XS, components::SETTINGS_CONTROL_GAP, window, cx) + px(2.0))
                .max(components::interface_label_width(text!(settings::ui_typeface), components::TEXT_XS, window, cx));
            let mut choices = Vec::new();
            for (index, value) in [UiFontFamily::Serif, UiFontFamily::SansSerif].into_iter().enumerate() {
                choices.push(
                    components::settings_choice_button(
                        format!("ui-font-family-{index}"),
                        value.label(),
                        Some(components::reader_typeface_sample(Some(value.family_name().into())).into_any_element()),
                        !preferences.custom_ui_font_active() && value == preferences.ui_font_family(),
                        theme,
                    )
                    .on_click(cx.listener(move |page, _, window, cx| page.update_browsing(BrowsingPreferencePatch::UiFontFamily(value), window, cx))),
                );
            }
            if !cfg!(target_arch = "wasm32") {
                choices.push(self.custom_font_choice(window, cx));
            }
            components::settings_choices("ui-font-families", choices, theme)
        };

        let cover_text = components::measured_settings_choices(
            text!(settings::cover_text),
            [(CoverText::Always, "cover-text-0", text!(settings::always)), (CoverText::CoverOnly, "cover-text-1", text!(settings::cover_only))],
            preferences.cover_text(),
            |button, value| Self::preference_button(button, BrowsingPreferencePatch::CoverText(value), cx),
            window,
            cx,
        );

        let mut appearance_controls = components::settings_block();
        #[cfg(not(feature = "kobo"))]
        {
            appearance_controls = appearance_controls.child(components::settings_field(text!(settings::application_theme), SettingsControlWidth::Full, theme).child(application_themes));
        }
        let mut cover_row = components::settings_fields().child(cover_text);
        // Book art or every book's generated cover; generated skips reading
        // and decoding cover images, the costliest part of a library page here.
        #[cfg(feature = "kobo")]
        {
            let choices = components::measured_settings_choices(
                text!(settings::covers),
                [(false, "covers-book-art", text!(settings::book_art)), (true, "covers-generated", text!(settings::generated))],
                preferences.generated_covers_only(),
                |button, value| Self::preference_button(button, BrowsingPreferencePatch::GeneratedCoversOnly(value), cx),
                window,
                cx,
            );
            cover_row = cover_row.child(choices);
        }
        #[cfg(not(feature = "kobo"))]
        {
            let choices = components::measured_settings_choices(
                text!(settings::animations),
                [(false, "animations-off", text!(common::off)), (true, "animations-on", text!(common::on))],
                preferences.animations(),
                |button, value| Self::preference_button(button, BrowsingPreferencePatch::Animations(value), cx),
                window,
                cx,
            );
            cover_row = cover_row.child(choices);
        }
        appearance_controls = appearance_controls.child(cover_row).child(
            components::settings_fields()
                .child(components::settings_field(text!(settings::ui_typeface), SettingsControlWidth::Flexible(font_family_width), theme).child(font_families))
                .child(components::settings_field(text!(settings::ui_font_size), SettingsControlWidth::Content, theme).child(font_size)),
        );
        let appearance_settings = components::settings_fieldset(text!(settings::appearance), theme).child(appearance_controls);

        let account = div().w_full().min_w_0().child(self.account.clone());
        #[cfg(not(feature = "kobo"))]
        let device = None::<Div>;

        #[cfg(feature = "kobo")]
        let device = {
            let selected = kobo_device::settings::idle_timeout().map_or(0, |timeout| timeout.as_secs() / 60);
            let mut auto_sleep = components::settings_choice_button_grid(3, theme);
            for (index, minutes) in kobo_device::settings::AUTO_SLEEP_MINUTES.into_iter().enumerate() {
                let label = if minutes == 0 { text!(settings::never).to_owned() } else { format!(text!(settings::min), minutes = minutes) };
                auto_sleep = auto_sleep.child(components::settings_choice_button(format!("kobo-auto-sleep-{index}"), label, None, selected == u64::from(minutes), theme).on_click(cx.listener(move |_, _, window, cx| {
                    if let Err(error) = kobo_device::settings::set_auto_sleep_minutes(minutes) {
                        crate::ui::notify_error("kobo-auto-sleep", format!(text!(settings::automatic_sleep_wasn_t_saved), kobo_setting_recovery(&error)), window, cx);
                    }
                    cx.notify();
                })));
            }
            let selected_power_off = kobo_device::settings::power_off_timeout().map_or(0, |timeout| timeout.as_secs() / 60);
            let mut auto_power_off = components::settings_choice_button_grid(3, theme);
            for (index, minutes) in kobo_device::settings::AUTO_POWER_OFF_MINUTES.into_iter().enumerate() {
                let label = if minutes == 0 { text!(settings::never).to_owned() } else { format!(text!(settings::min), minutes = minutes) };
                auto_power_off =
                    auto_power_off.child(components::settings_choice_button(format!("kobo-auto-power-off-{index}"), label, None, selected_power_off == u64::from(minutes), theme).on_click(cx.listener(move |_, _, window, cx| {
                        if let Err(error) = kobo_device::settings::set_auto_power_off_minutes(minutes) {
                            crate::ui::notify_error("kobo-auto-power-off", format!(text!(settings::automatic_power_off_wasn_t_saved), kobo_setting_recovery(&error)), window, cx);
                        }
                        cx.notify();
                    })));
            }
            let uninstall = components::normal_button("uninstall-bokheim").label(text!(settings::uninstall_bokheim)).on_click(cx.listener(|page, _, window, cx| page.confirm_uninstall(window, cx)));
            // Three equal columns need the widest preset, including Never.
            let labels: Vec<_> = kobo_device::settings::AUTO_SLEEP_MINUTES
                .iter()
                .chain(kobo_device::settings::AUTO_POWER_OFF_MINUTES.iter())
                .map(|minutes| if *minutes == 0 { text!(settings::never).to_owned() } else { format!(text!(settings::min), minutes = minutes) })
                .collect();
            let preset_width = labels.iter().map(|label| components::interface_label_width(label, components::TEXT_SM, window, cx)).max().unwrap_or(px(0.0));
            let minimum_width = (window.rem_size() * 15.0).max((preset_width + px(2.0 * components::SPACE_SM)) * 3.0 + px(4.0));
            Some(
                components::settings_section(theme)
                    .child(components::settings_fields().child(components::measured_settings_field(text!(settings::automatic_sleep), auto_sleep, minimum_width, window, cx)).child(components::measured_settings_field(
                        text!(settings::automatic_power_off),
                        auto_power_off,
                        minimum_width,
                        window,
                        cx,
                    )))
                    .child(uninstall),
            )
        };

        let account_column = components::settings_stack().child(account);
        #[cfg(target_os = "android")]
        let account_column = if cx.try_global::<crate::AndroidStoragePolicy>().is_some_and(|policy| policy.all_files_access_available && !policy.all_files_access_granted) {
            let access = components::browser_settings_path_button("android-file-access", text!(settings::manage_file_access)).on_click(|_, _, _| gpui_android::request_all_files_access());
            account_column.child(components::settings_section(theme).child(components::settings_field(text!(settings::android_permissions), SettingsControlWidth::Full, theme).child(access)))
        } else {
            account_column
        };

        let minimum_column = (window.rem_size() * 36.0).max(font_family_width);
        let pair = |left: Div, right: Div| components::browser_settings_pair(left, right, minimum_column);
        let sections =
            components::settings_stack().child(pair(appearance_settings, account_column)).children(device).child(pair(div().w_full().min_w_0().child(self.libraries.clone()), div().w_full().min_w_0().child(self.dictionaries.clone())));
        let content = components::browser_settings_content(components::SettingsContentWidth::Wide).children(self.update_row(cx)).child(sections).when(desktop, |content| {
            content.child(self.shortcuts.clone())
        });
        let general = components::browser_settings_page().with_id("general-settings-scroll").child(content);
        components::full_size_column().tab_group().child(div().flex_1().min_h_0().child(general)).into_any_element()
    }
}
