//! Structured cold-start phase timing.
//!
//! Records how long each synchronous startup phase took, from process entry
//! to the `AIONCORE_READY` marker, and emits one summary line so cold-start
//! regressions are visible in production logs without correlating timestamps.
//! Observation only: nothing here changes startup behaviour.

use std::time::{Duration, Instant};

/// Phase names, in startup order.
pub(crate) mod startup_phase {
    /// Process entry through clap parsing, managed-runtime init, login-shell PATH probe and Tokio runtime build.
    pub(crate) const PROCESS_SETUP: &str = "process_setup";
    /// Logging setup, work-dir and identity/config resolution.
    pub(crate) const ENVIRONMENT: &str = "environment";
    /// Data-dir instance guard acquisition.
    pub(crate) const INSTANCE_GUARD: &str = "instance_guard";
    /// HTTP listener bind (socket bound, not yet serving).
    pub(crate) const BIND: &str = "bind";
    /// Builtin-skill materialization check, legacy DB copy and SQLite open/migrate/reopen/seed.
    pub(crate) const DATA_LAYER: &str = "data_layer";
    /// Application services construction (secrets, registries, skill catalog sync, task recovery).
    pub(crate) const SERVICES: &str = "services";
    /// Preflight and router/module state assembly, up to the ready marker.
    pub(crate) const ROUTER: &str = "router";
}

#[derive(Debug, Clone)]
pub(crate) struct StartupTimeline {
    process_started: Instant,
    last_mark: Instant,
    phases: Vec<(&'static str, Duration)>,
}

impl StartupTimeline {
    /// Start the timeline at process entry (before clap, runtime and PATH setup).
    pub(crate) fn started_at(process_started: Instant) -> Self {
        Self {
            process_started,
            last_mark: process_started,
            phases: Vec::with_capacity(8),
        }
    }

    /// Close the phase that began at the previous mark (or process entry).
    pub(crate) fn mark(&mut self, phase: &'static str) {
        self.mark_at(phase, Instant::now());
    }

    fn mark_at(&mut self, phase: &'static str, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_mark);
        self.phases.push((phase, elapsed));
        self.last_mark = now;
    }

    /// `(phase, ms)` pairs in the order they were marked.
    pub(crate) fn phases_ms(&self) -> Vec<(&'static str, u128)> {
        self.phases
            .iter()
            .map(|(phase, elapsed)| (*phase, elapsed.as_millis()))
            .collect()
    }

    /// Total time from process entry to `now`, including the final phase that
    /// began at the last mark.
    pub(crate) fn total_since_process_start(&self) -> Duration {
        self.process_started.elapsed()
    }

    /// Compact `phase=ms` breakdown for the summary log line.
    pub(crate) fn breakdown(&self) -> String {
        self.phases_ms()
            .iter()
            .map(|(phase, ms)| format!("{phase}={ms}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Emit the summary once the server is ready to serve.
    pub(crate) fn log_ready_summary(&self) {
        tracing::info!(
            total_ms = self.total_since_process_start().as_millis(),
            phases = self.phases_ms().len(),
            breakdown = %self.breakdown(),
            "startup: cold start phase breakdown (ms per phase, process entry to ready)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_are_recorded_in_order_with_their_own_durations() {
        let start = Instant::now();
        let mut timeline = StartupTimeline::started_at(start);
        timeline.mark_at(startup_phase::PROCESS_SETUP, start + Duration::from_millis(10));
        timeline.mark_at(startup_phase::ENVIRONMENT, start + Duration::from_millis(25));
        timeline.mark_at(startup_phase::BIND, start + Duration::from_millis(26));

        assert_eq!(
            timeline.phases_ms(),
            vec![
                (startup_phase::PROCESS_SETUP, 10),
                (startup_phase::ENVIRONMENT, 15),
                (startup_phase::BIND, 1)
            ]
        );
        assert_eq!(timeline.breakdown(), "process_setup=10 environment=15 bind=1");
    }

    #[test]
    fn empty_timeline_has_empty_breakdown() {
        let timeline = StartupTimeline::started_at(Instant::now());
        assert!(timeline.phases_ms().is_empty());
        assert_eq!(timeline.breakdown(), "");
    }

    #[test]
    fn backwards_mark_saturates_to_zero() {
        let start = Instant::now() + Duration::from_secs(1);
        let mut timeline = StartupTimeline::started_at(start);
        timeline.mark_at(startup_phase::PROCESS_SETUP, start - Duration::from_millis(5));
        assert_eq!(timeline.phases_ms(), vec![(startup_phase::PROCESS_SETUP, 0)]);
    }
}
