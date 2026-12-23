//! Account settings presentation. Backend services own operations
//! and refreshes; this view owns forms, focus, and user-facing feedback.

use library_management::account::Client as AccountClient;
use ui_components::user_facing_error;

mod account;
#[cfg(target_os = "android")]
mod android_authentication;
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
mod authentication;
mod authentication_request;
mod deletion;
#[cfg(feature = "kobo")]
mod kobo_authentication;
mod view;
#[cfg(target_arch = "wasm32")]
mod web_authentication;

use app::AccountStatus;
use gpui::prelude::*;
use gpui::{App, Context, Div, Entity, IntoElement, Render, SharedString, Subscription, Window};
use gpui_component::IconName;
use gpui_component::alert::Alert;
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use gpui_component::input::{Input, OtpInput};
use ui_components as components;

pub use self::authentication_request::AuthenticationRequest;

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use self::authentication::AuthenticationInputs;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountActivity {
    Idle,
    AccountRequest(Option<ui_components::AccountAction>),
    DeletingAccount,
}

enum Feedback {
    Message(SharedString),
    Error(SharedString),
}

pub(crate) struct AccountSettings {
    state: Entity<AccountClient>,
    /// Identity last reconciled with the open account form.
    form_account: AccountStatus,
    deletion: Option<deletion::DeleteAccountForm>,
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    flow: AccountFlow,
    /// Whether the account form is showing. It is opened by a header button and
    /// by nothing else: signed out, the group is the two ways in until one of
    /// them is pressed.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    access_open: bool,
    #[cfg(feature = "kobo")]
    access_overlay: kobo_authentication::AccountOverlay,
    activity: AccountActivity,
    /// Password recovery is offered only after an actual sign-in request has
    /// failed, rather than as a permanent third authentication mode.
    feedback: Option<Feedback>,
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    authentication: AuthenticationInputs,
    #[cfg(target_arch = "wasm32")]
    web_authentication: Option<web_authentication::WebAuthentication>,
    #[cfg(target_os = "android")]
    android_authentication: Option<android_authentication::AndroidAuthentication>,
    _state_subscription: Subscription,
}

impl AccountSettings {
    fn is_busy(&self, cx: &App) -> bool {
        self.activity != AccountActivity::Idle || self.state.read(cx).overview().operation.is_some()
    }

    pub(crate) fn new(state: Entity<AccountClient>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let account_status = state.read(cx).overview().snapshot.account.clone();
        #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
        let authentication = AuthenticationInputs::new(window, cx);
        let state_subscription = cx.observe(&state, |page, state, cx| {
            let account_status = state.read(cx).overview().snapshot.account.clone();
            if page.deletion.as_ref().is_some_and(|form| account_status.email() != Some(form.email.as_str())) {
                page.deletion = None;
            }
            let signed_in = account_status.signed_in();
            let account_changed = page.form_account != account_status;
            page.form_account = account_status;
            if account_changed && signed_in {
                #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
                {
                    page.access_open = false;
                }
                #[cfg(target_arch = "wasm32")]
                {
                    page.web_authentication = None;
                }
            }
            cx.notify();
        });
        Self {
            state,
            form_account: account_status,
            deletion: None,
            #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
            flow: AccountFlow::SignIn,
            #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
            access_open: false,
            #[cfg(feature = "kobo")]
            access_overlay: kobo_authentication::AccountOverlay::new(cx),
            activity: AccountActivity::Idle,
            feedback: None,
            #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
            authentication,
            #[cfg(target_arch = "wasm32")]
            web_authentication: None,
            #[cfg(target_os = "android")]
            android_authentication: None,
            _state_subscription: state_subscription,
        }
    }
}

#[cfg(any(feature = "kobo", not(any(target_arch = "wasm32", target_os = "android"))))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AccountFlow {
    #[default]
    SignIn,
    Register,
    VerifyEmail,
    RequestPasswordReset,
    ResetPassword,
}
