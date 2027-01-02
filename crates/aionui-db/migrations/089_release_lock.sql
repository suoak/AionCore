-- Batch 1 PR-1: Release Lock (events table + approval_requests kind='release' & subject_digest).
--
-- Records agent-initiated push, merge, publish, deploy, PR create, and outbound
-- messaging interceptions. Stores command digests and sanitized rule labels only;
-- raw command secrets are never persisted.
CREATE TABLE IF NOT EXISTS release_lock_events (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    task_session_id TEXT,
    team_id TEXT,
    backend TEXT NOT NULL,
    action_kind TEXT NOT NULL CHECK (
        action_kind IN ('push', 'merge', 'publish', 'outbound_message', 'pr_create', 'deploy')
    ),
    command_digest TEXT NOT NULL,
    matched_rule TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (
        decision IN ('blocked', 'allowed_by_user', 'allowed_by_explicit_request', 'denied')
    ),
    approval_request_id TEXT,
    user_message_id TEXT,
    created_at INTEGER NOT NULL,
    decided_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_release_lock_events_conv_created
    ON release_lock_events(user_id, conversation_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_release_lock_events_task_created
    ON release_lock_events(user_id, task_session_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_release_lock_events_approval
    ON release_lock_events(approval_request_id);

-- Preserve existing approval_requests rows while expanding kind CHECK to include 'release'
-- and adding nullable subject_digest (following migration 086 rebuild pattern).
ALTER TABLE approval_requests RENAME TO approval_requests_before_release_lock;

CREATE TABLE approval_requests (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL,
    task_session_id TEXT NOT NULL REFERENCES task_sessions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('plan', 'goal', 'adopt', 'release')),
    approval_id TEXT REFERENCES task_approvals(id) ON DELETE CASCADE,
    artifact_id TEXT,
    artifact_hash TEXT,
    fanout_group_id TEXT,
    slot TEXT,
    diff_digest TEXT,
    target_branch TEXT,
    strategy TEXT,
    digest TEXT NOT NULL,
    subject_digest TEXT,
    status TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'invalidated')),
    requested_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    decided_at INTEGER,
    decided_by TEXT,
    reason TEXT,
    result_ref TEXT,
    error TEXT
);

INSERT INTO approval_requests (
    id, user_id, task_session_id, kind, approval_id, artifact_id, artifact_hash,
    fanout_group_id, slot, diff_digest, target_branch, strategy, digest, subject_digest,
    status, requested_at, expires_at, decided_at, decided_by, reason, result_ref, error
)
SELECT
    id, user_id, task_session_id, kind, approval_id, artifact_id, artifact_hash,
    fanout_group_id, slot, diff_digest, target_branch, strategy, digest, NULL,
    status, requested_at, expires_at, decided_at, decided_by, reason, result_ref, error
FROM approval_requests_before_release_lock;

DROP TABLE approval_requests_before_release_lock;

CREATE UNIQUE INDEX IF NOT EXISTS idx_approval_requests_one_pending
    ON approval_requests(task_session_id, kind) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS idx_approval_requests_user_status
    ON approval_requests(user_id, status, expires_at);
CREATE INDEX IF NOT EXISTS idx_approval_requests_approval
    ON approval_requests(approval_id);
