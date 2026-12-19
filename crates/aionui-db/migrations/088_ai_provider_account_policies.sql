-- Per-provider AI account auto-failover policy (opt-in, default false).
--
-- Security invariant: stores only boolean policy toggles keyed by (user_id, provider);
-- never stores credentials, tokens, or fabricated quota figures.

CREATE TABLE IF NOT EXISTS ai_provider_account_policies (
    user_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    auto_switch_on_quota_exhausted INTEGER NOT NULL DEFAULT 0 CHECK (auto_switch_on_quota_exhausted IN (0, 1)),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, provider)
);
