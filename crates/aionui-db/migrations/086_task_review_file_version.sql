-- Preserve old evidence and add the server-recorded Office file version kind.
ALTER TABLE task_evidence RENAME TO task_evidence_before_review_file;

CREATE TABLE task_evidence (
    id TEXT PRIMARY KEY NOT NULL,
    task_session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    trace_event_id TEXT,
    criterion_id TEXT,
    kind TEXT NOT NULL CHECK (
        kind IN ('tool', 'command', 'file', 'diff', 'artifact', 'test', 'policy', 'approval', 'user', 'mcp', 'knowledge', 'review_file_version')
    ),
    summary TEXT NOT NULL,
    reference TEXT,
    metadata TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    FOREIGN KEY (task_session_id) REFERENCES task_sessions(id) ON DELETE CASCADE,
    FOREIGN KEY (run_id) REFERENCES task_runs(id) ON DELETE CASCADE,
    FOREIGN KEY (trace_event_id) REFERENCES task_trace_events(id) ON DELETE SET NULL,
    FOREIGN KEY (criterion_id) REFERENCES task_acceptance_criteria(id) ON DELETE SET NULL
);

INSERT INTO task_evidence
    (id, task_session_id, run_id, trace_event_id, criterion_id, kind, summary, reference, metadata, created_at)
SELECT id, task_session_id, run_id, trace_event_id, criterion_id, kind, summary, reference, metadata, created_at
FROM task_evidence_before_review_file;

DROP TABLE task_evidence_before_review_file;

CREATE INDEX IF NOT EXISTS idx_task_evidence_run_created
    ON task_evidence(run_id, created_at, id);
CREATE INDEX IF NOT EXISTS idx_task_evidence_criterion
    ON task_evidence(criterion_id, created_at);
