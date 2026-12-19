-- AI Provider Accounts foundation (Core PR 1).
--
-- Stores user-managed CLI account metadata (isolated home directories under
-- WorkMate's app data dir) and optional links to API-key providers, plus
-- active account selection per backend/provider.
--
-- Security invariant: NEVER store plaintext OAuth tokens, refresh tokens,
-- or API keys in these tables. CLI OAuth credentials remain owned by each
-- CLI inside its own home directory; API keys remain encrypted in `providers`.

CREATE TABLE IF NOT EXISTS ai_provider_accounts (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('cli_system', 'cli_managed', 'api_key')),
    backend TEXT,
    label TEXT NOT NULL,
    provider_ref_id TEXT REFERENCES providers(id) ON DELETE CASCADE,
    home_dir TEXT,
    last_status TEXT,
    last_checked_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_ai_provider_accounts_user_provider
    ON ai_provider_accounts(user_id, provider);

CREATE INDEX IF NOT EXISTS idx_ai_provider_accounts_user_backend
    ON ai_provider_accounts(user_id, backend);

CREATE UNIQUE INDEX IF NOT EXISTS idx_ai_provider_accounts_user_provider_ref
    ON ai_provider_accounts(user_id, provider_ref_id)
    WHERE provider_ref_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS ai_provider_account_selection (
    user_id TEXT NOT NULL,
    backend TEXT NOT NULL,
    account_id TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, backend)
);
