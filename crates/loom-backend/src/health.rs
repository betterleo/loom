//! Backend health and degradation (FR-08).
//!
//! Three consecutive timeouts or 5xx marks the backend unhealthy; after 60s it
//! is probed again automatically. Failover itself lives in `Backends`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use loom_core::LoomError;

const FAILURE_THRESHOLD: u32 = 3;
const RECOVERY_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct State {
    consecutive_failures: u32,
    unhealthy_since: Option<Instant>,
    last_error: Option<String>,
    total_failures: u64,
}

pub struct HealthTracker {
    state: Mutex<State>,
}

impl Default for HealthTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthTracker {
    pub fn new() -> Self {
        Self { state: Mutex::new(State::default()) }
    }

    pub fn record_success(&self) {
        if let Ok(mut s) = self.state.lock() {
            if s.unhealthy_since.is_some() {
                tracing::info!("后端恢复，自动回归");
            }
            s.consecutive_failures = 0;
            s.unhealthy_since = None;
            s.last_error = None;
        }
    }

    pub fn record_failure(&self, err: &LoomError) {
        if !is_countable(err) {
            return;
        }
        if let Ok(mut s) = self.state.lock() {
            s.consecutive_failures += 1;
            s.total_failures += 1;
            s.last_error = Some(err.to_string());
            if s.consecutive_failures >= FAILURE_THRESHOLD && s.unhealthy_since.is_none() {
                s.unhealthy_since = Some(Instant::now());
                tracing::warn!(failures = s.consecutive_failures, "后端标记为不健康");
            }
        }
    }

    /// Auto-recovers after the window so a transient outage does not require a
    /// restart.
    pub fn is_unhealthy(&self) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        match s.unhealthy_since {
            Some(t) if t.elapsed() >= RECOVERY_WINDOW => {
                s.unhealthy_since = None;
                s.consecutive_failures = 0;
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.state.lock().ok().and_then(|s| s.last_error.clone())
    }

    pub fn snapshot(&self) -> (u32, bool, u64) {
        let Ok(s) = self.state.lock() else {
            return (0, false, 0);
        };
        (s.consecutive_failures, s.unhealthy_since.is_some(), s.total_failures)
    }
}

/// Only transport-level problems count. A permission error or a bad model name
/// must not flip the backend into "unhealthy" and trigger failover.
fn is_countable(err: &LoomError) -> bool {
    match err {
        LoomError::Timeout(_) | LoomError::Network(_) => true,
        LoomError::Backend { message, .. } => {
            message.contains("5") || message.contains("timeout") || message.contains("connect")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_timeouts_mark_unhealthy() {
        let h = HealthTracker::new();
        let e = LoomError::Timeout("x".into());
        h.record_failure(&e);
        h.record_failure(&e);
        assert!(!h.is_unhealthy());
        h.record_failure(&e);
        assert!(h.is_unhealthy());
    }

    #[test]
    fn success_resets() {
        let h = HealthTracker::new();
        let e = LoomError::Timeout("x".into());
        h.record_failure(&e);
        h.record_failure(&e);
        h.record_success();
        h.record_failure(&e);
        assert!(!h.is_unhealthy());
    }

    #[test]
    fn permission_errors_do_not_count() {
        let h = HealthTracker::new();
        for _ in 0..5 {
            h.record_failure(&LoomError::PermissionDenied("no".into()));
        }
        assert!(!h.is_unhealthy());
    }
}
