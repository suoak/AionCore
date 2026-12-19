//! Proactive context compaction for the team leader slot.
//!
//! Today a leader session is only compacted after the provider rejects a turn
//! with a hard context overflow. This module decides, from the context usage
//! Core already persists per conversation
//! (`acp_session.session_config.runtime.context_usage`, shape `{used, size}`),
//! whether the leader should be compacted BEFORE its next wake turn, while the
//! session is still healthy.
//!
//! Conservative rules:
//! - Only a backend-reported window (`size > 0`) yields a percentage. When the
//!   backend reports no window (codex deliberately does not forward
//!   `modelContextWindow`; aionrs reports `size: 0`), nothing is triggered and
//!   no limit is invented.
//! - At most one proactive compact per threshold crossing: after an attempt the
//!   slot is disarmed until a later reading falls back below the threshold.
//!   A compact that fails or does nothing therefore cannot loop.
//! - A minimum interval between attempts guards against readings that flap
//!   around the threshold.

use std::time::{Duration, Instant};

/// Occupancy percentage (of the reported window) at or above which the leader
/// is compacted before its next wake.
pub(crate) const PROACTIVE_COMPACT_THRESHOLD_PERCENT: u64 = 80;

/// Minimum time between two proactive compact attempts on the same slot.
pub(crate) const PROACTIVE_COMPACT_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// The bare command sent as the compact turn. Claude runs it as a manual
/// compaction, codex routes it to `thread/compact/start`.
pub(crate) const PROACTIVE_COMPACT_COMMAND: &str = "/compact";

/// Latest context occupancy Core persisted for a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextOccupancy {
    /// Tokens occupying the context after the latest reported turn.
    pub used: u64,
    /// Model context window, when the backend reported one.
    pub size: Option<u64>,
}

impl ContextOccupancy {
    /// Parse the persisted `{used, size, ...}` usage snapshot. `None` when the
    /// snapshot has no numeric `used`.
    pub fn from_usage_json(value: &serde_json::Value) -> Option<Self> {
        let used = value.get("used").and_then(serde_json::Value::as_u64)?;
        let size = value
            .get("size")
            .and_then(serde_json::Value::as_u64)
            .filter(|size| *size > 0);
        Some(Self { used, size })
    }

    /// Occupancy as a percentage of the reported window. `None` when the
    /// backend reported no window.
    pub fn percent(&self) -> Option<u64> {
        let size = self.size?;
        Some(((self.used as u128) * 100 / (size as u128)) as u64)
    }
}

/// Per-leader-slot memory that bounds proactive compaction.
#[derive(Debug, Clone)]
pub(crate) struct ProactiveCompactGate {
    armed: bool,
    last_attempt: Option<Instant>,
}

impl Default for ProactiveCompactGate {
    fn default() -> Self {
        Self {
            armed: true,
            last_attempt: None,
        }
    }
}

/// Outcome of evaluating one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProactiveCompactDecision {
    /// Run the compact turn before the leader's next wake.
    Compact { percent: u64 },
    /// Do nothing.
    Skip(ProactiveCompactSkip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProactiveCompactSkip {
    /// No usage recorded for the conversation yet.
    NoUsage,
    /// Usage recorded, but the backend reported no context window.
    UnknownWindow,
    /// Occupancy below the threshold.
    BelowThreshold,
    /// Already compacted for this threshold crossing.
    Disarmed,
    /// Last attempt was too recent.
    CoolingDown,
}

impl ProactiveCompactGate {
    /// Evaluate the latest reading and update the gate. A `Compact` decision
    /// disarms the gate and records the attempt time; the caller must then run
    /// the compact turn exactly once, whatever its result.
    pub(crate) fn evaluate(&mut self, occupancy: Option<ContextOccupancy>, now: Instant) -> ProactiveCompactDecision {
        let Some(occupancy) = occupancy else {
            return ProactiveCompactDecision::Skip(ProactiveCompactSkip::NoUsage);
        };
        let Some(percent) = occupancy.percent() else {
            return ProactiveCompactDecision::Skip(ProactiveCompactSkip::UnknownWindow);
        };
        if percent < PROACTIVE_COMPACT_THRESHOLD_PERCENT {
            // Back below the threshold: the next crossing may compact again.
            self.armed = true;
            return ProactiveCompactDecision::Skip(ProactiveCompactSkip::BelowThreshold);
        }
        if !self.armed {
            return ProactiveCompactDecision::Skip(ProactiveCompactSkip::Disarmed);
        }
        if self
            .last_attempt
            .is_some_and(|last| now.saturating_duration_since(last) < PROACTIVE_COMPACT_MIN_INTERVAL)
        {
            return ProactiveCompactDecision::Skip(ProactiveCompactSkip::CoolingDown);
        }
        self.armed = false;
        self.last_attempt = Some(now);
        ProactiveCompactDecision::Compact { percent }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(used: u64, size: Option<u64>) -> Option<ContextOccupancy> {
        Some(ContextOccupancy { used, size })
    }

    #[test]
    fn parses_persisted_usage_snapshot() {
        let value = serde_json::json!({"used": 170_000, "size": 200_000, "cost": {"amount": 1.0}});
        assert_eq!(
            ContextOccupancy::from_usage_json(&value),
            Some(ContextOccupancy {
                used: 170_000,
                size: Some(200_000)
            })
        );
        // aionrs reports `size: 0`: unknown window, never a percentage.
        let aionrs = serde_json::json!({"used": 5_000, "size": 0});
        assert_eq!(
            ContextOccupancy::from_usage_json(&aionrs),
            Some(ContextOccupancy {
                used: 5_000,
                size: None
            })
        );
        // codex: no `size` key at all.
        let codex = serde_json::json!({"used": 11_030});
        assert_eq!(ContextOccupancy::from_usage_json(&codex).unwrap().percent(), None);
        assert_eq!(ContextOccupancy::from_usage_json(&serde_json::json!({})), None);
    }

    #[test]
    fn threshold_crossing_compacts_once_per_crossing() {
        let mut gate = ProactiveCompactGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.evaluate(reading(100_000, Some(200_000)), t0),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::BelowThreshold)
        );
        assert_eq!(
            gate.evaluate(reading(160_000, Some(200_000)), t0),
            ProactiveCompactDecision::Compact { percent: 80 }
        );
        // Still high on the next wake (compact failed or stale reading): no loop.
        let later = t0 + Duration::from_secs(600);
        assert_eq!(
            gate.evaluate(reading(190_000, Some(200_000)), later),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::Disarmed)
        );
        // Dropped below threshold → re-armed; next crossing compacts again.
        assert_eq!(
            gate.evaluate(reading(60_000, Some(200_000)), later),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::BelowThreshold)
        );
        assert_eq!(
            gate.evaluate(reading(170_000, Some(200_000)), later),
            ProactiveCompactDecision::Compact { percent: 85 }
        );
    }

    #[test]
    fn flapping_around_threshold_is_rate_limited() {
        let mut gate = ProactiveCompactGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.evaluate(reading(165_000, Some(200_000)), t0),
            ProactiveCompactDecision::Compact { percent: 82 }
        );
        let soon = t0 + Duration::from_secs(10);
        gate.evaluate(reading(150_000, Some(200_000)), soon);
        assert_eq!(
            gate.evaluate(reading(165_000, Some(200_000)), soon),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::CoolingDown)
        );
    }

    #[test]
    fn unknown_window_or_missing_usage_never_compacts() {
        let mut gate = ProactiveCompactGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.evaluate(None, t0),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::NoUsage)
        );
        assert_eq!(
            gate.evaluate(reading(10_000_000, None), t0),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::UnknownWindow)
        );
    }
}
