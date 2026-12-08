-- Durable attribution for new loads. Historical usage rows stay unassigned:
-- their session and original learning context cannot be reconstructed.
CREATE TABLE IF NOT EXISTS skill_usage_receipts (
    id TEXT PRIMARY KEY,
    usage_id INTEGER NOT NULL UNIQUE REFERENCES skill_usage(id),
    skill_id TEXT NOT NULL REFERENCES skills(id),
    session_id TEXT,
    context_json TEXT,
    signal_attribution_json TEXT,
    outcome_id TEXT REFERENCES skill_usage_events(id),
    feedback_id TEXT REFERENCES skill_feedback(id)
);

CREATE INDEX IF NOT EXISTS idx_usage_receipts_session
    ON skill_usage_receipts(skill_id, session_id, usage_id);
