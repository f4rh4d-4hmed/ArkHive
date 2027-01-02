//! The cancellation token the download queue hands to every in-flight extract.
//!
//! Deliberately built on `tokio::sync::watch` so no new dependency (and no
//! `Cargo.lock` change) is needed: the token is one boolean with a wakeup.

use tokio::sync::watch;

#[derive(Clone)]
pub struct CancellationToken {
    sender: watch::Sender<bool>,
    receiver: watch::Receiver<bool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        let (sender, receiver) = watch::channel(false);
        Self { sender, receiver }
    }

    /// Cancels every clone; wakes all `cancelled()` waits.
    pub fn cancel(&self) {
        let _ = self.sender.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Resolves once the token is cancelled. A token that is never cancelled
    /// never resolves, which is what the `select!` arms in the extract paths rely on.
    pub async fn cancelled(&self) {
        let mut receiver = self.receiver.clone();
        while !*receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                return; // every sender is gone; there is nothing left to wait for
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CancellationToken").field("cancelled", &self.is_cancelled()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_only_after_cancel_and_never_without() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let parked = token.clone();
        let pending = tokio::time::timeout(std::time::Duration::from_millis(20), parked.cancelled());
        assert!(matches!(pending.await, Err(_)), "an uncancelled token must park");
        token.cancel();
        assert!(token.is_cancelled());
        token.cancelled().await; // resolves immediately now
        token.cancel(); // cancelling twice stays cancelled
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn clones_share_one_decision() {
        let (first, second) = (CancellationToken::new(), CancellationToken::new());
        let clone = first.clone();
        clone.cancel();
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled(), "independent tokens stay independent");
    }
}
