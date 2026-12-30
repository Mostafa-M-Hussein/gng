//! Cross-module alert channel for sending unsolicited MCP notifications
//! (e.g. signature-change alerts) from the watcher into the MCP stdout
//! stream.
//!
//! Self-contained: the channel is created lazily on first use. Senders
//! (watcher.rs) call `try_send` whenever they want to push an alert; the
//! MCP run loop calls `take_receiver` ONCE during startup to attach a
//! dispatcher task. Any alerts emitted *before* `take_receiver` runs are
//! buffered in the channel and delivered as soon as the dispatcher attaches.
//!
//! Per-symbol debounce lives here too so callers don't all need their own
//! state.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, serde::Serialize)]
pub struct AlertPayload {
    pub event: &'static str,
    pub symbol: String,
    pub file: String,
    pub callers: usize,
    pub suggest: String,
}

struct Channel {
    tx: crossbeam_channel::Sender<AlertPayload>,
    rx: Mutex<Option<crossbeam_channel::Receiver<AlertPayload>>>,
}

static CHANNEL: OnceLock<Channel> = OnceLock::new();
static DEBOUNCE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

/// Default minimum gap between alerts for the same symbol.
const DEBOUNCE_WINDOW: Duration = Duration::from_secs(30);

fn channel() -> &'static Channel {
    CHANNEL.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded();
        Channel {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    })
}

/// Attach to the receiver end. Called once by the MCP run loop. Returns
/// None on subsequent calls (the channel is single-consumer).
pub fn take_receiver() -> Option<crossbeam_channel::Receiver<AlertPayload>> {
    channel().rx.lock().take()
}

/// Try to push an alert. Buffered in the channel even if no dispatcher is
/// attached yet (alerts during indexing fire before run() takes the
/// receiver). Debounces per-symbol over the last 30s.
pub fn try_send(payload: AlertPayload) {
    let map = DEBOUNCE.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();
    {
        let mut m = map.lock();
        if let Some(prev) = m.get(&payload.symbol)
            && now.duration_since(*prev) < DEBOUNCE_WINDOW
        {
            return;
        }
        m.insert(payload.symbol.clone(), now);
    }
    let _ = channel().tx.try_send(payload);
}
