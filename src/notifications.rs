//! Global notification channel — tools push messages, MCP run() forwards them
//! to the AI client as JSON-RPC notifications/message frames.

use parking_lot::Mutex;
use std::sync::OnceLock;

pub struct NotifPayload {
    pub level: &'static str,
    pub data: String,
}

struct Channel {
    tx: crossbeam_channel::Sender<NotifPayload>,
    rx: Mutex<Option<crossbeam_channel::Receiver<NotifPayload>>>,
}

static CHANNEL: OnceLock<Channel> = OnceLock::new();

fn channel() -> &'static Channel {
    CHANNEL.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded();
        Channel {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    })
}

pub fn take_receiver() -> Option<crossbeam_channel::Receiver<NotifPayload>> {
    channel().rx.lock().take()
}

pub fn send(level: &'static str, data: impl Into<String>) {
    let _ = channel().tx.send(NotifPayload {
        level,
        data: data.into(),
    });
}

pub fn info(data: impl Into<String>) {
    send("info", data);
}
#[allow(dead_code)] // Public notification API; symmetric with info().
pub fn warning(data: impl Into<String>) {
    send("warning", data);
}
#[allow(dead_code)] // Public notification API; symmetric with info().
pub fn error(data: impl Into<String>) {
    send("error", data);
}

/// Format a progress line: "▶ [label] — step/total done"
pub fn progress(label: &str, done: usize, total: usize, detail: &str) {
    let bar = build_bar(done, total, 10);
    info(format!("▶ {label}  {bar}  {done}/{total}  {detail}"));
}

fn build_bar(done: usize, total: usize, width: usize) -> String {
    if total == 0 {
        return "░".repeat(width);
    }
    let filled = (done * width) / total;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}
