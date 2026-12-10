//! Ctrl-C. By default it ends the process with exit 130 (`main.rs`). A
//! command that must stop cleanly instead, like `logs --follow` printing that
//! the Jenkins build was not cancelled, holds a `CancelSignal` while it runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// True while a `CancelSignal` exists, so `main` leaves Ctrl-C to it.
static COMMAND_HANDLES_CTRL_C: AtomicBool = AtomicBool::new(false);

/// Resolves on a Ctrl-C that no `CancelSignal` is handling.
pub async fn unhandled_ctrl_c() {
    loop {
        if tokio::signal::ctrl_c().await.is_err() {
            // No signal handler could be installed: never resolve, so the
            // command still runs to completion.
            std::future::pending::<()>().await;
        }
        if !COMMAND_HANDLES_CTRL_C.load(Ordering::SeqCst) {
            return;
        }
    }
}

/// Records Ctrl-C instead of exiting, as the TS `process.on("SIGINT")`
/// handler did. The listener runs as its own task so a Ctrl-C that arrives
/// mid-request is still seen once the request returns.
pub struct CancelSignal {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
    listener: JoinHandle<()>,
}

impl CancelSignal {
    pub fn listen() -> CancelSignal {
        let cancelled = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        COMMAND_HANDLES_CTRL_C.store(true, Ordering::SeqCst);
        let listener = tokio::spawn({
            let cancelled = cancelled.clone();
            let notify = notify.clone();
            async move {
                loop {
                    if tokio::signal::ctrl_c().await.is_err() {
                        return;
                    }
                    cancelled.store(true, Ordering::SeqCst);
                    notify.notify_waiters();
                }
            }
        });
        CancelSignal {
            cancelled,
            notify,
            listener,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Sleeps for `ms`, returning early on Ctrl-C.
    pub async fn sleep(&self, ms: u64) {
        // Created before the check: `notify_waiters` reaches a `Notified`
        // from the moment it exists, so a Ctrl-C between the two is not lost.
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(ms)) => {}
            () = notified => {}
        }
    }
}

impl Drop for CancelSignal {
    fn drop(&mut self) {
        self.listener.abort();
        COMMAND_HANDLES_CTRL_C.store(false, Ordering::SeqCst);
    }
}
