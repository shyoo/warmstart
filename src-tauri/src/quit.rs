//! Close-window quit confirmation handshake matching `src/main/quitconfirmation.ts`.
//!
//! Only the window that was asked may answer; closing or losing the renderer resolves the
//! prompt as `0` (Cancel) rather than authorizing a shutdown.

use std::collections::HashSet;
use std::sync::Mutex;

use tokio::sync::oneshot;

use crate::{ConfirmationAction, ConfirmationOptions, QuitConfirmationRequest};

type DeferredSend = Box<dyn FnOnce(QuitConfirmationRequest) + Send>;

struct PendingQuit {
    owner: String,
    request: QuitConfirmationRequest,
    deferred_send: Option<DeferredSend>,
    tx: oneshot::Sender<u8>,
}

#[derive(Default)]
struct QuitInner {
    ready_owners: HashSet<String>,
    sequence: u64,
    pending: Option<PendingQuit>,
}

#[derive(Default)]
pub struct QuitConfirmation {
    inner: Mutex<QuitInner>,
}

impl std::fmt::Debug for QuitConfirmation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.inner.lock().expect("quit confirmation mutex poisoned");
        f.debug_struct("QuitConfirmation")
            .field("ready_owners", &s.ready_owners)
            .field("sequence", &s.sequence)
            .field("has_pending", &s.pending.is_some())
            .finish()
    }
}

impl QuitConfirmation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_ready(&self, owner: &str) -> bool {
        self.inner
            .lock()
            .expect("quit confirmation mutex poisoned")
            .ready_owners
            .contains(owner)
    }

    /// Mark `owner` ready to receive quit confirmation events and flush any deferred prompt.
    pub fn ready(&self, owner: &str) {
        let to_send = {
            let mut s = self.inner.lock().expect("quit confirmation mutex poisoned");
            if !s.ready_owners.insert(owner.to_string()) {
                return;
            }
            if let Some(pending) = &mut s.pending {
                if pending.owner == owner {
                    pending
                        .deferred_send
                        .take()
                        .map(|send| (send, pending.request.clone()))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((send, req)) = to_send {
            send(req);
        }
    }

    /// Ask `owner` what to do about `working` live agent sessions.
    ///
    /// Resolves `0` (Cancel), `1` (Leave them running), or `2` (Stop them and quit).
    /// A concurrent second `ask` resolves `0` immediately.
    pub fn ask<F>(&self, owner: &str, working: usize, send: F) -> oneshot::Receiver<u8>
    where
        F: FnOnce(QuitConfirmationRequest) + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let immediate = {
            let mut s = self.inner.lock().expect("quit confirmation mutex poisoned");
            if s.pending.is_some() {
                let _ = tx.send(0);
                return rx;
            }
            s.sequence += 1;
            let request = build_quit_request(s.sequence, working);
            let owner_ready = s.ready_owners.contains(owner);
            if owner_ready {
                let req_copy = request.clone();
                s.pending = Some(PendingQuit {
                    owner: owner.to_string(),
                    request,
                    deferred_send: None,
                    tx,
                });
                Some((send, req_copy))
            } else {
                s.pending = Some(PendingQuit {
                    owner: owner.to_string(),
                    request,
                    deferred_send: Some(Box::new(send)),
                    tx,
                });
                None
            }
        };
        if let Some((send, req)) = immediate {
            send(req);
        }
        rx
    }

    /// Record an answer if it matches the pending `(owner, id)` and `choice in 0..=2`.
    pub fn answer(&self, owner: &str, id: u64, choice: u8) -> bool {
        if choice > 2 {
            return false;
        }
        let tx = {
            let mut s = self.inner.lock().expect("quit confirmation mutex poisoned");
            let matches = s
                .pending
                .as_ref()
                .is_some_and(|p| p.owner == owner && p.request.id == id);
            if !matches {
                return false;
            }
            s.pending.take().map(|p| p.tx)
        };
        if let Some(tx) = tx {
            let _ = tx.send(choice);
            return true;
        }
        false
    }

    /// Clear readiness for `owner` and cancel any pending prompt it owned (resolves `0`).
    pub fn forget(&self, owner: &str) {
        let tx = {
            let mut s = self.inner.lock().expect("quit confirmation mutex poisoned");
            s.ready_owners.remove(owner);
            let matches = s.pending.as_ref().is_some_and(|p| p.owner == owner);
            if matches {
                s.pending.take().map(|p| p.tx)
            } else {
                None
            }
        };
        if let Some(tx) = tx {
            let _ = tx.send(0);
        }
    }
}

fn build_quit_request(id: u64, working: usize) -> QuitConfirmationRequest {
    let verb = if working == 1 {
        "session is"
    } else {
        "sessions are"
    };
    QuitConfirmationRequest {
        id,
        options: ConfirmationOptions {
            title: format!("{working} agent {verb} still running."),
            message: "Quitting stops orchestratord, which ends them. Their work so far is saved, but the context each one is holding is not — a stopped session starts cold next time.\n\nLeave them running to quit the window only. Turn the tray on if you want that to be the normal behaviour.".to_string(),
            actions: vec![
                ConfirmationAction {
                    label: "Cancel".to_string(),
                    danger: None,
                },
                ConfirmationAction {
                    label: "Leave them running".to_string(),
                    danger: None,
                },
                ConfirmationAction {
                    label: "Stop them and quit".to_string(),
                    danger: Some(true),
                },
            ],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn waits_for_ready_and_accepts_only_matching_closed_set_answer() {
        let bridge = QuitConfirmation::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);

        let rx = bridge.ask("main", 2, move |req| {
            sent_c.lock().unwrap().push(req);
        });
        assert!(sent.lock().unwrap().is_empty());

        bridge.ready("main");
        bridge.ready("main");
        assert_eq!(sent.lock().unwrap().len(), 1);
        let req = sent.lock().unwrap()[0].clone();
        assert_eq!(req.options.title, "2 agent sessions are still running.");
        assert_eq!(req.options.actions[0].label, "Cancel");
        assert_eq!(req.options.actions[2].danger, Some(true));

        assert!(!bridge.answer("other", req.id, 2));
        assert!(!bridge.answer("main", req.id + 1, 2));
        assert!(!bridge.answer("main", req.id, 3));
        assert!(bridge.answer("main", req.id, 2));
        assert_eq!(rx.await.unwrap(), 2);
        // Duplicate answer rejected.
        assert!(!bridge.answer("main", req.id, 2));
    }

    #[tokio::test]
    async fn concurrent_ask_cancels_and_forget_resets_readiness() {
        let bridge = QuitConfirmation::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        bridge.ready("main");

        let s1 = Arc::clone(&sent);
        let pending = bridge.ask("main", 1, move |req| {
            s1.lock().unwrap().push(req);
        });
        assert_eq!(sent.lock().unwrap()[0].options.title, "1 agent session is still running.");

        let s2 = Arc::clone(&sent);
        let second = bridge.ask("main", 1, move |req| {
            s2.lock().unwrap().push(req);
        });
        assert_eq!(second.await.unwrap(), 0);

        bridge.forget("main");
        assert_eq!(pending.await.unwrap(), 0);
        assert!(!bridge.is_ready("main"));

        let s3 = Arc::clone(&sent);
        let next = bridge.ask("main", 1, move |req| {
            s3.lock().unwrap().push(req);
        });
        assert_eq!(sent.lock().unwrap().len(), 1);

        bridge.ready("main");
        assert_eq!(sent.lock().unwrap().len(), 2);
        let id = sent.lock().unwrap()[1].id;
        assert!(bridge.answer("main", id, 1));
        assert_eq!(next.await.unwrap(), 1);
    }
}
