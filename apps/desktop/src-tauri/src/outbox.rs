//! Runs the outbox in the background: a single worker sends what is due and
//! files the sent copies. The rules live in [`halcyon_core::outbox`].

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use halcyon_core::outbox::{self as core_outbox, Keychain, OutboxEvent};
use halcyon_core::store::Store;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

use crate::AppState;

/// How long a message waits before it really leaves ("Rückgängig").
pub const UNDO_SECONDS: i64 = 10;
/// Upper bound for sleeping, so a clock change cannot stall the queue.
const MAX_SLEEP: Duration = Duration::from_secs(60);
/// Pause after a database error.
const ERROR_PAUSE: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Outbox {
    pub wake: Notify,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Starts the single delivery worker.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let db_path = app.state::<AppState>().db_path.clone();
        // Giving up here would leave every mail unsent without a word.
        let mut store = loop {
            let opened =
                Store::open(&db_path).and_then(|s| s.requeue_interrupted_outgoing().map(|_| s));
            match opened {
                Ok(s) => break s,
                Err(e) => {
                    tracing::error!(error = %e, "outbox worker cannot open the database");
                    tokio::time::sleep(ERROR_PAUSE).await;
                }
            }
        };
        loop {
            let emitter = app.clone();
            let worked = core_outbox::step(&mut store, &Keychain, now(), move |event| {
                // The original was marked answered; the server follows.
                if matches!(event, OutboxEvent::Sent { .. }) {
                    crate::schedule_flush(&emitter);
                }
                let _ = emitter.emit("outbox", event);
            })
            .await;
            let sleep = match worked {
                Ok(true) => continue,
                Ok(false) => match store.next_outgoing_due() {
                    Ok(Some(due)) => {
                        Duration::from_secs((due - now()).max(0) as u64).min(MAX_SLEEP)
                    }
                    _ => MAX_SLEEP,
                },
                Err(e) => {
                    tracing::error!(error = %e, "outbox step failed");
                    ERROR_PAUSE
                }
            };
            let outbox = &app.state::<AppState>().outbox;
            tokio::select! {
                _ = tokio::time::sleep(sleep) => {}
                _ = outbox.wake.notified() => {}
            }
        }
    });
}

/// The network is back: whatever waits for another attempt is due now.
pub fn retry_waiting(app: &AppHandle) {
    let state = app.state::<AppState>();
    let due = state
        .store
        .lock()
        .map(|s| s.retry_waiting_outgoing(now()).unwrap_or(0))
        .unwrap_or(0);
    if due > 0 {
        state.outbox.wake.notify_one();
    }
}
