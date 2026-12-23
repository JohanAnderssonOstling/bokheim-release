//! Account identity, quota, and authentication presentation.

use gpui::div;
use ui_components::ContentLayout;
use ui_text::text;

use super::*;
use crate::ui::format_storage_bytes;
use gpui::{AnyElement, ScrollHandle, WeakEntity};
use gpui_component::Disableable;
use gpui_component::menu::PopupMenu;
use library_management::account::{CloudStorage, CloudStorageState};

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use ui_components::Button;

const LEGEND_LIBRARY_LIMIT: usize = 4;

/// The single character the identity avatar carries. Uppercased from the
/// address because that is the only name the account has.
fn account_initial(email: &str) -> String {
    email.chars().next().map(|first| first.to_uppercase().to_string()).unwrap_or_else(|| "?".to_owned())
}

/// Start account flows after the menu has restored focus to its trigger.
fn account_menu(page: WeakEntity<AccountSettings>, menu: PopupMenu) -> PopupMenu {
    #[cfg(not(target_arch = "wasm32"))]
    let menu = {
        let password = page.clone();
        menu.item(components::menu_item(text!(account::change_password), move |_, window, cx| {
            let password = password.clone();
            crate::ui::after_menu_dismiss(window, cx, move |_, cx| {
                let _ = password.update(cx, |page, cx| {
                    #[cfg(target_os = "android")]
                    page.open_android_password_change(cx);
                    #[cfg(not(target_os = "android"))]
                    page.open_password_change(cx);
                });
            });
        }))
    };
    let logout = page.clone();
    menu.item(components::menu_item(text!(account::log_out), move |_, window, cx| {
        let logout = logout.clone();
        crate::ui::after_menu_dismiss(window, cx, move |_, cx| {
            let _ = logout.update(cx, |page, cx| page.start_logout(cx));
        });
    }))
    .item(components::menu_item(text!(account::delete_account), move |_, window, cx| {
        let page = page.clone();
        crate::ui::after_menu_dismiss(window, cx, move |window, cx| {
            let _ = page.update(cx, |page, cx| page.open_account_deletion(window, cx));
        });
    }))
}

impl AccountSettings {
    fn account_header(&self, cx: &Context<Self>) -> Div {
        let theme = components::browser_theme(cx);
        let email = self.state.read(cx).overview().snapshot.account.email().unwrap_or_default().to_owned();
        let page = cx.weak_entity();
        let menu = components::account_avatar_button(account_initial(&email), move |menu| account_menu(page.clone(), menu));
        components::account_header(email, menu, theme)
    }
}

impl AccountSettings {
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    fn access_action(&self, cx: &Context<Self>, id: &'static str, label: &'static str, icon: IconName, action: components::AccountAction) -> Button {
        components::primary_button(id).label(label).icon(icon).disabled(self.is_busy(cx)).on_click(cx.listener(move |page, _, _, cx| page.start_authentication(action, cx)))
    }

    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    fn access_link(&self, cx: &Context<Self>, id: &'static str, label: &'static str, flow: AccountFlow) -> Button {
        components::link_button(id, label, self.is_busy(cx)).on_click(cx.listener(move |page, _, _, cx| page.set_flow(flow, cx)))
    }

    /// The sign-in, registration, verification and password-reset forms.
    ///
    /// Only reachable while signed out, so it is kept apart from the page the
    /// account renders once there is an account to report on.
    ///
    /// Every flow has the same shape: what this screen is, the inputs it needs,
    /// one action that goes forward, and — quieter — the way to another flow.
    /// The inputs carry their own placeholders and are never labelled as well.
    ///
    /// The heading is the whole of the explanation. Text under it survives only
    /// where it says something the screen cannot show — a minimum length, or
    /// that the reset token is not the PIN.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    fn account_access_form(&self, cx: &Context<Self>, feedback: Option<AnyElement>, theme: components::BrowserTheme) -> Div {
        let form = div().w_full().min_w_0().column(components::SPACE_SM);
        match self.flow {
            AccountFlow::SignIn => {
                let mut actions = components::account_sign_in_actions().child(self.access_action(cx, "account-sign-in", text!(common::sign_in), IconName::Globe, components::AccountAction::Login));
                actions = actions
                    .child(components::action_button("account-register", text!(account::create_account)).icon(IconName::User).disabled(self.is_busy(cx)).on_click(cx.listener(|page, _, _, cx| page.set_flow(AccountFlow::Register, cx))));
                #[cfg(not(feature = "kobo"))]
                {
                    actions = actions.child(
                        components::action_button("account-request-reset", text!(account::password_reset))
                            .icon(IconName::Redo2)
                            .disabled(self.is_busy(cx))
                            .on_click(cx.listener(|page, _, _, cx| page.set_flow(AccountFlow::RequestPasswordReset, cx))),
                    );
                }
                form.child(components::section_header(text!(common::sign_in), "", theme))
                    .children(feedback)
                    .child(Input::new(&self.authentication.login_email))
                    .child(Input::new(&self.authentication.password).mask_toggle())
                    .child(actions)
                    .when(cfg!(feature = "kobo"), |form| form.child(self.access_link(cx, "account-request-reset", text!(account::forgot_your_password), AccountFlow::RequestPasswordReset)))
            }
            AccountFlow::Register => form
                .child(components::section_header(text!(account::create_account), "", theme))
                .children(feedback)
                .child(Input::new(&self.authentication.email))
                .child(Input::new(&self.authentication.registration_password).mask_toggle())
                .child(components::supporting_text(format!(text!(account::at_least_characters), account_contract::PASSWORD_MIN_CHARACTERS), theme))
                .child(components::action_row().child(self.access_action(cx, "account-register", text!(account::create_account), IconName::User, components::AccountAction::Register)))
                .child(self.access_link(cx, "account-sign-in", text!(account::already_have_an_account_sign_in), AccountFlow::SignIn)),
            AccountFlow::VerifyEmail => {
                let mut actions = components::action_row().child(self.access_action(cx, "account-verify", text!(account::verify_email), IconName::ArrowRight, components::AccountAction::Verify));
                let seconds = self.authentication.resend_seconds_remaining;
                let resend_label = if seconds > 0 { format!(text!(account::resend_pin_s), seconds = seconds) } else { text!(account::resend_pin).to_owned() };
                actions = actions.child(
                    components::action_button("account-resend", resend_label)
                        .icon(IconName::Redo2)
                        .disabled(self.is_busy(cx) || seconds > 0)
                        .on_click(cx.listener(|page, _, _, cx| page.start_authentication(components::AccountAction::Resend, cx))),
                );
                // The existing signup inputs supply the email and password.
                form.child(components::section_header(text!(account::check_your_email), "", theme)).children(feedback).child(OtpInput::new(&self.authentication.verification_pin)).child(actions).child(self.access_link(
                    cx,
                    "account-restart-registration",
                    text!(account::wrong_address_start_over),
                    AccountFlow::Register,
                ))
            }
            AccountFlow::RequestPasswordReset => form
                .child(components::section_header(text!(account::reset_your_password), "", theme))
                .children(feedback)
                .child(Input::new(&self.authentication.email))
                .child(components::action_row().child(self.access_action(cx, "account-request-reset", text!(account::email_me_a_reset_code), IconName::Redo2, components::AccountAction::RequestReset)))
                .child(self.access_link(cx, "account-sign-in", text!(account::back_to_sign_in), AccountFlow::SignIn)),
            AccountFlow::ResetPassword => {
                // The token is a pasted string, not the six-digit PIN, so it is
                // a plain input rather than the OTP boxes — drawing them alike
                // invites people to type six of its characters and give up.
                form.child(components::section_header(text!(account::set_a_new_password), text!(account::paste_the_full_reset_code_from_your_email_this_is_different_from), theme))
                    .children(feedback)
                    .child(Input::new(&self.authentication.reset_token))
                    .child(Input::new(&self.authentication.new_password).mask_toggle())
                    .child(components::supporting_text(format!(text!(account::at_least_characters), account_contract::PASSWORD_MIN_CHARACTERS), theme))
                    .child(components::action_row().child(self.access_action(cx, "account-reset-password", text!(account::set_new_password), IconName::Redo2, components::AccountAction::Reset)))
                    .child(self.access_link(cx, "account-sign-in", text!(account::back_to_sign_in), AccountFlow::SignIn))
            }
        }
    }

    #[cfg(any(target_arch = "wasm32", target_os = "android"))]
    fn account_access_form(&self, cx: &Context<Self>, feedback: Option<AnyElement>, theme: components::BrowserTheme) -> Div {
        div().w_full().min_w_0().column(components::SPACE_SM).child(components::section_header(text!(account::account), text!(account::sign_in_to_sync_your_library_across_devices), theme)).children(feedback).child(
            components::action_row().child(components::primary_button("account-sign-in").label(text!(account::sign_in_or_create_account)).icon(IconName::Globe).disabled(self.is_busy(cx)).on_click(cx.listener(|page, _, _, cx| {
                #[cfg(target_arch = "wasm32")]
                page.open_web_authentication(cx);
                #[cfg(target_os = "android")]
                page.open_android_authentication(cx);
            }))),
        )
    }

    /// Show the account's largest library shares, group smaller libraries, and
    /// include space reserved by uploads. Sizes come from the cloud account.
    fn storage_segments(&self, cloud: &CloudStorage, theme: components::BrowserTheme) -> Vec<(SharedString, u64, gpui::Hsla)> {
        let mut segments: Vec<(SharedString, u64, gpui::Hsla)> = Vec::new();
        let mut other_bytes = 0_u64;
        for (index, (name, bytes)) in cloud.libraries.iter().filter(|library| library.used_bytes > 0).map(|library| (library.library_name.clone(), library.used_bytes)).enumerate() {
            if index < LEGEND_LIBRARY_LIMIT {
                segments.push((name.into(), bytes, components::usage_segment_color(index, theme)));
            } else {
                other_bytes += bytes;
            }
        }
        if other_bytes > 0 {
            segments.push((text!(account::other_libraries).into(), other_bytes, components::usage_segment_color(LEGEND_LIBRARY_LIMIT, theme)));
        }
        if cloud.usage.reserved_bytes > 0 {
            segments.push((text!(account::reserved_by_uploads).into(), cloud.usage.reserved_bytes, theme.warning));
        }
        segments
    }
}

impl AccountSettings {
    /// The account group: who is signed in, and what that account holds.
    ///
    /// The header shows the email beside the avatar that opens account actions;
    /// storage remains visible beneath it.
    /// Signed-out desktop accounts show the access form directly. Platforms
    /// with a separate account screen keep their entry actions in the header.
    pub(crate) fn settings_section(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        #[cfg(feature = "kobo")]
        self.update_account_overlay(window, cx);
        let theme = components::browser_theme(cx);
        // Whichever of the two the last attempt produced. They are never both
        // set, and one slot means a form cannot grow two lines of chrome.
        let overview = self.state.read(cx).overview();
        let refresh_error = overview.error.as_ref().map(|error| SharedString::from(user_facing_error(error, text!(account::could_not_refresh_your_account_and_libraries_please_try_again))));
        let feedback = match (&self.feedback, refresh_error) {
            (Some(super::Feedback::Error(error)), _) => Some(components::compact_alert(Alert::error("account-error", error.clone())).into_any_element()),
            (_, Some(error)) => Some(components::compact_alert(Alert::error("account-error", error)).into_any_element()),
            (Some(super::Feedback::Message(message)), None) => Some(components::compact_alert(Alert::new("account-message", message.clone())).into_any_element()),
            (None, None) => None,
        };

        let signed_in = overview.snapshot.account.signed_in();
        if signed_in && let Some(form) = self.deletion.as_ref() {
            return components::settings_section(theme).child(components::settings_block().child(self.account_deletion_form(form, feedback, theme, cx)));
        }
        #[cfg(not(any(target_arch = "wasm32", target_os = "android", feature = "kobo")))]
        if !signed_in {
            return components::settings_section(theme).child(components::settings_block().child(self.account_access_form(cx, feedback, theme)));
        }
        let account = if signed_in {
            components::settings_section(theme).child(self.account_header(cx)).children(self.storage_body(theme, window, cx).map(|storage| components::settings_block().child(storage)))
        } else {
            components::settings_fieldset(text!(account::account), theme).child(components::action_row().child(self.account_access_actions(cx)))
        };

        // Kobo opens an overlay; signed-in desktop accounts can open password
        // changes. Both can close the form to return to the account.
        #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
        if self.access_open {
            // Every form here can be abandoned: the header opened it, and until
            // it is finished with there is no other way back to the account the
            // group is about.
            let form = self.account_access_form(cx, feedback, theme).map(|form| {
                let button =
                    if cfg!(feature = "kobo") { components::link_button("account-close", text!(common::close), self.is_busy(cx)) } else { components::action_button("account-close", text!(common::close)).disabled(self.is_busy(cx)) };
                let button = button.on_click(cx.listener(|page, _, _, cx| page.close_account_access(cx)));
                form.child(components::account_form_actions().child(button))
            });
            #[cfg(feature = "kobo")]
            return account.child(self.account_overlay(form, window, cx));
            #[cfg(not(feature = "kobo"))]
            return account.child(components::settings_block().child(form));
        }

        account.children(feedback.map(|feedback| components::settings_block().child(feedback)))
    }

    /// The quota as a line and a shape, and what each library holds of it.
    /// Nothing when the account failed to load: its error explains why.
    fn storage_body(&self, theme: components::BrowserTheme, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let overview = self.state.read(cx).overview();
        let cloud = match overview.cloud_storage() {
            CloudStorageState::Loading => return Some(components::storage_block().child(text!(account::loading_cloud_storage))),
            CloudStorageState::Failed => return None,
            CloudStorageState::Loaded(cloud) => cloud,
        };
        let usage = cloud.usage;
        let mut storage = components::storage_block().child(components::storage_summary(format_storage_bytes(usage.used_bytes), format!(text!(account::of_used), format_storage_bytes(usage.quota_bytes)), theme));
        if let Some(pending) = overview.snapshot.pending_cloud_bytes.filter(|bytes| *bytes > 0) {
            storage = storage.child(components::supporting_text(format!(text!(account::waiting_to_upload), format_storage_bytes(pending)), theme));
        }
        if usage.quota_bytes > 0 {
            let segments = self.storage_segments(cloud, theme);
            let share = |bytes: u64| bytes as f32 / usage.quota_bytes as f32;
            // Five greys and the warning cannot tell libraries apart on e-ink;
            // there the breakdown's figures stand alone.
            if !cfg!(feature = "kobo") {
                storage = storage.child(components::storage_meter(segments.iter().map(|(_, bytes, color)| (share(*bytes), *color)), theme));
            }
        }
        let mut breakdown = components::storage_breakdown(std::iter::empty());
        let mut has_rows = false;
        for (index, library) in cloud.libraries.iter().filter(|library| library.used_bytes > 0).enumerate() {
            has_rows = true;
            let share = if usage.quota_bytes == 0 { 0.0 } else { library.used_bytes as f64 * 100.0 / usage.quota_bytes as f64 };
            breakdown = breakdown.child(components::storage_breakdown_row(
                components::usage_segment_color(index.min(LEGEND_LIBRARY_LIMIT), theme),
                library.library_name.clone(),
                format!(text!(account::share_percent), share = share),
                format_storage_bytes(library.used_bytes),
                theme,
            ));
        }
        if !has_rows {
            breakdown = breakdown.child(components::supporting_text(text!(account::no_libraries_use_cloud_storage_yet), theme));
        }
        let (list_id, scrollbar_id) = ("account-storage-libraries", "account-storage-libraries-scrollbar");
        let scroll = window.use_keyed_state(list_id, cx, |_, _| ScrollHandle::default()).read(cx).clone();
        let list = components::account_storage_list(breakdown, &scroll, list_id, scrollbar_id);
        Some(storage.child(list))
    }

    /// The account group's header control while signed out: the two ways in.
    ///
    /// Signing in leads with `Log in` rather than with `Create account`: a
    /// person who opens Settings and finds themselves signed out is far more
    /// often someone whose session lapsed than someone who has never had one.
    fn account_access_actions(&self, cx: &Context<Self>) -> Div {
        components::row(components::SPACE_SM)
            .child(components::action_button("account-open-register", text!(account::create_account)).on_click(cx.listener(|page, _, _, cx| page.open_account_access(true, cx))))
            .child(components::primary_button("account-open-sign-in").label(text!(account::log_in)).on_click(cx.listener(|page, _, _, cx| page.open_account_access(false, cx))))
    }

    /// Opens the account form, floating above Settings on Kobo.
    ///
    /// On the platforms that authenticate through a browser or the system
    /// account picker there is no form to reveal, so the same press opens that
    /// instead — the header reads the same everywhere, and what it opens is the
    /// platform's business.
    pub(super) fn open_account_access(&mut self, register: bool, cx: &mut Context<Self>) {
        let _ = register;
        #[cfg(target_arch = "wasm32")]
        self.open_web_authentication(cx);
        #[cfg(target_os = "android")]
        self.open_android_authentication(cx);
        #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
        {
            self.set_flow(if register { AccountFlow::Register } else { AccountFlow::SignIn }, cx);
        }
        cx.notify();
    }

    /// Opens the password-reset flow for someone who is already signed in.
    ///
    /// There is no separate "change password while signed in" exchange — the
    /// reset is the only one the server offers — so this is that flow, reached
    /// from the account menu instead of from a failed sign-in.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    pub(super) fn open_password_change(&mut self, cx: &mut Context<Self>) {
        self.set_flow(AccountFlow::RequestPasswordReset, cx);
        cx.notify();
    }

    /// Closes the form and returns the group to reporting the account.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    pub(super) fn close_account_access(&mut self, cx: &mut Context<Self>) {
        self.access_open = false;
        self.feedback = None;
        cx.notify();
    }
}

impl Render for AccountSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.settings_section(window, cx)
    }
}
