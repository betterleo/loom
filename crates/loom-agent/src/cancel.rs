//! Cancellation tree (FR-36).
//!
//! `tokio_util::CancellationToken::child_token` already propagates to the whole
//! subtree. This wrapper keeps explicit handles so the orchestrator can wait
//! for every child to observe the cancellation — the acceptance test measures
//! that at 500 ms, which is only meaningful if someone actually waits.

use std::sync::Mutex;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
pub struct CancelTree {
    root: CancellationToken,
    children: std::sync::Arc<Mutex<Vec<CancellationToken>>>,
}

impl CancelTree {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn root(&self) -> CancellationToken {
        self.root.clone()
    }

    pub fn child(&self) -> CancellationToken {
        let c = self.root.child_token();
        if let Ok(mut v) = self.children.lock() {
            v.push(c.clone());
        }
        c
    }

    pub fn is_cancelled(&self) -> bool {
        self.root.is_cancelled()
    }

    /// Cancel everything and wait (bounded) until every tracked child reports
    /// cancelled. Returns false if the deadline passed, which is an observable
    /// failure rather than a silent one.
    pub async fn cancel_all(&self, deadline: Duration) -> bool {
        self.root.cancel();
        let children: Vec<CancellationToken> =
            self.children.lock().map(|v| v.clone()).unwrap_or_default();
        let wait = async {
            for c in children {
                c.cancelled().await;
            }
        };
        tokio::time::timeout(deadline, wait).await.is_ok()
    }

    /// Drop handles for children that have already observed cancellation, so a
    /// long session does not accumulate tokens.
    pub fn prune(&self) {
        if let Ok(mut v) = self.children.lock() {
            v.retain(|c| !c.is_cancelled());
        }
    }

    pub fn child_count(&self) -> usize {
        self.children.lock().map(|v| v.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn child_is_cancelled_within_the_deadline() {
        let tree = CancelTree::new();
        let child = tree.child();
        let grandchild = child.child_token();
        let t = tree.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            t.root.cancel();
        });
        assert!(tree.cancel_all(Duration::from_millis(500)).await);
        assert!(child.is_cancelled());
        assert!(grandchild.is_cancelled());
    }

    #[tokio::test]
    async fn cancel_all_reports_success_when_idle() {
        let tree = CancelTree::new();
        assert!(tree.cancel_all(Duration::from_millis(50)).await);
        assert!(tree.is_cancelled());
    }

    #[test]
    fn prune_drops_cancelled_children() {
        let tree = CancelTree::new();
        let a = tree.child();
        let _b = tree.child();
        a.cancel();
        assert_eq!(tree.child_count(), 2);
        tree.prune();
        assert_eq!(tree.child_count(), 1);
    }
}
