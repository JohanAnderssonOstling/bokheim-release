//! Account-scoped wakeups. Reconnect reconciles missed events; no remote polling.

use crate::management::LibraryService;
use account_contract::NotificationMessage;
use library_services::account::LibraryAccount;
use library_services::interest::{InterestState, NotificationInterest};
use std::sync::Weak;
use std::time::Duration;
use tokio::sync::watch;
use web_time::Instant;

pub(super) async fn run(account: LibraryAccount, account_wake: watch::Sender<()>, interest: NotificationInterest, libraries: Weak<LibraryService>) {
    let mut activity = interest.subscribe();
    let mut generation = activity.borrow_and_update().resume_generation();
    let mut refreshed = Instant::now();
    // Credential changes reconnect the socket; account commands own their
    // reconciliation directly.
    let mut changed = account.subscribe();
    changed.borrow_and_update();
    let mut retry = 1;
    loop {
        let policy = *activity.borrow_and_update();
        if observe_activity(policy, &mut generation, &mut refreshed, Instant::now()) && account.session().await.ok().flatten().is_some() {
            account_wake.send_replace(());
        }
        let attempt = async {
            if !policy.foreground() {
                return std::future::pending().await;
            }
            let session = account.refresh_if_needed().await.map_err(|e| e.to_string())?;
            let Some(session) = session else { return std::future::pending().await };
            let mut url = session.server_url().join("api/notifications").map_err(|error| error.to_string())?;
            let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
            url.set_scheme(scheme).map_err(|_| "Invalid notification URL")?;
            socket::listen(url.as_str(), session.token(), |bytes| notify(bytes, &account_wake, &libraries)).await
        };
        tokio::select! {
            biased;
            result = activity.changed() => { if result.is_err() { return; } retry = 1; continue; },
            result = changed.changed() => { if result.is_err() { return; } retry = 1; continue; },
            _ = attempt => {},
        }
        tokio::select! {
            result = activity.changed() => { if result.is_err() { return; } retry = 1; continue; },
            result = changed.changed() => { if result.is_err() { return; } retry = 1; },
            result = crate::executor::sleep(Duration::from_secs(retry)) => {
                if let Err(error) = result {
                    log::warn!("Notification reconnects stopped: {error}");
                    return;
                }
                retry = (retry * 2).min(30);
            },
        }
    }
}

/// Coalesced foreground resumes still reconcile, at most once per 30 seconds.
fn observe_activity(activity: InterestState, generation: &mut u64, refreshed: &mut Instant, now: Instant) -> bool {
    let resumed = activity.foreground() && activity.resume_generation() != *generation;
    *generation = activity.resume_generation();
    if !resumed || now.duration_since(*refreshed) < Duration::from_secs(30) {
        return false;
    }
    *refreshed = now;
    true
}

fn notify(bytes: &[u8], account_wake: &watch::Sender<()>, libraries: &Weak<LibraryService>) -> Result<(), String> {
    let message = account_contract::http::decode::<NotificationMessage>(bytes, 4096).map_err(|e| e.to_string())?;
    if let NotificationMessage::LibraryChanged { library_id } = &message {
        if let Some(library) = libraries.upgrade().and_then(|service| service.try_handle(library_id)) {
            library.request_remote_refresh();
        }
    }
    if matches!(message, NotificationMessage::LibrariesChanged | NotificationMessage::Reconcile | NotificationMessage::Hello { .. }) {
        account_wake.send_replace(());
    }
    Ok(())
}

fn receive(bytes: &[u8], timeout: &mut Duration, received: &mut impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
    if let Ok(NotificationMessage::Hello { timeout_seconds, .. }) = account_contract::http::decode(bytes, 4096) {
        *timeout = Duration::from_secs(timeout_seconds.max(1));
    }
    received(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "notifications/native.rs"]
mod socket;
#[cfg(target_arch = "wasm32")]
#[path = "notifications/web.rs"]
mod socket;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "notifications/tests.rs"]
mod tests;
