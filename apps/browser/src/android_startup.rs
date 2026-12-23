//! Keep background library opening behind the first visible foreground result.

use async_channel::{Receiver, Sender};
use gpui::{App, Global, Window};

struct InitialContent(Sender<()>);

impl Global for InitialContent {}

/// Install before constructing the browser, which opens the selected library.
pub fn wait_for_initial_content(cx: &mut App) -> Receiver<()> {
    let (sender, receiver) = async_channel::bounded(1);
    cx.set_global(InitialContent(sender));
    receiver
}

/// Called during rendering once the initial listing or a fallback is ready.
pub fn initial_content_ready(window: &mut Window, cx: &mut App) {
    if !cx.has_global::<InitialContent>() {
        return;
    }
    let sender = cx.remove_global::<InitialContent>().0;
    window.on_next_frame(move |_, _| {
        let _ = sender.try_send(());
    });
}
