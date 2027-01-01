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
//! - A backend-reported window (`size > 0`) always yields the percentage. When
//!   the backend reported no window (codex stand-in / absent
//!   `modelContextWindow`; aionrs `size: 0` on an unknown model), the built-in
//!   model catalog is consulted for the conversation's model id. When neither
//!   source knows the window, nothing is triggered and no limit is invented.
//! - The trigger percentage depends on the window tier: small windows
//!   (<= 64K) compact earlier (70%), standard and large windows keep 80%.
//! - At most one proactive compact per threshold crossing: after an attempt the
//!   slot is disarmed until a later reading falls back below the threshold.
//!   A compact that fails or does nothing therefore cannot loop.
//! - A minimum interval between attempts guards against readings that flap
//!   around the threshold.

use std::time::{Duration, Instant};

/// Occupancy percentage (of the reported window) at or above which the leader
/// is compacted before its next wake.
pub(crate) const PROACTIVE_COMPACT_THRESHOLD_PERCENT: u64 = 80;

/// Windows at or below this size are "small" and use the earlier threshold.
pub(crate) const SMALL_CONTEXT_WINDOW_MAX: u64 = 64_000;

/// Threshold for small windows (`<= SMALL_CONTEXT_WINDOW_MAX`): a small window
/// leaves little absolute headroom, and one large tool result can overflow it.
pub(crate) const SMALL_WINDOW_THRESHOLD_PERCENT: u64 = 70;

/// Proactive-compact threshold (percent of the window) for a resolved window.
///
/// | window tier | size | threshold |
/// |---|---|---|
/// | small | `<= 64_000` | 70% |
/// | standard | `64_001..=200_000` | 80% |
/// | large | `> 200_000` | 80% |
pub(crate) fn threshold_percent_for_window(size: u64) -> u64 {
    if size <= SMALL_CONTEXT_WINDOW_MAX {
        SMALL_WINDOW_THRESHOLD_PERCENT
    } else {
        PROACTIVE_COMPACT_THRESHOLD_PERCENT
    }
}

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

    /// Fill a missing window from the model catalog. A backend-reported
    /// positive window is kept unchanged; an unknown model leaves it `None`.
    pub fn with_model_fallback(mut self, model_ids: &[Option<&str>]) -> Self {
        if self.size.is_none() {
            self.size = model_ids
                .iter()
                .flatten()
                .find_map(|model| aionui_common::catalog_context_window(model));
        }
        self
    }

    /// Tier-aware threshold for this reading's window.
    pub fn threshold_percent(&self) -> Option<u64> {
        self.size.map(threshold_percent_for_window)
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
        let threshold = occupancy
            .threshold_percent()
            .unwrap_or(PROACTIVE_COMPACT_THRESHOLD_PERCENT);
        if percent < threshold {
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
    fn tier_aware_thresholds() {
        assert_eq!(threshold_percent_for_window(32_768), 70);
        assert_eq!(threshold_percent_for_window(64_000), 70);
        assert_eq!(threshold_percent_for_window(64_001), 80);
        assert_eq!(threshold_percent_for_window(128_000), 80);
        assert_eq!(threshold_percent_for_window(200_000), 80);
        assert_eq!(threshold_percent_for_window(1_000_000), 80);
    }

    #[test]
    fn small_window_compacts_at_seventy_percent() {
        let mut gate = ProactiveCompactGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.evaluate(reading(21_000, Some(32_768)), t0),
            ProactiveCompactDecision::Skip(ProactiveCompactSkip::BelowThreshold)
        );
        assert_eq!(
            gate.evaluate(reading(23_000, Some(32_768)), t0),
            ProactiveCompactDecision::Compact { percent: 70 }
        );
    }

    #[test]
    fn model_catalog_fills_only_missing_windows() {
        let missing = ContextOccupancy { used: 1, size: None };
        assert_eq!(missing.with_model_fallback(&[Some("gpt-5.5")]).size, Some(1_050_000));
        // Persisted model unknown → slot model is tried next.
        assert_eq!(
            missing
                .with_model_fallback(&[Some("claude"), Some("deepseek-chat")])
                .size,
            Some(128_000)
        );
        // Backend-reported window wins over the catalog.
        let reported = ContextOccupancy {
            used: 1,
            size: Some(150_000),
        };
        assert_eq!(reported.with_model_fallback(&[Some("gpt-5.5")]).size, Some(150_000));
        // Unknown model stays unknown.
        assert_eq!(missing.with_model_fallback(&[Some("my-local-llama"), None]).size, None);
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
