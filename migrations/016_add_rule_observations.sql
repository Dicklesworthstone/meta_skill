-- Only new loads carry the exact rules delivered to an agent. Historical
-- receipts cannot establish exposure from a skill ID or disclosure level.
ALTER TABLE skill_usage_receipts ADD COLUMN rule_exposures_json TEXT;

-- A judgment concerns one delivered rule in one exact load. Legacy rows keep
-- NULL identity/content and are excluded from content-bound calibration.
ALTER TABLE rule_outcomes ADD COLUMN usage_receipt_id TEXT REFERENCES skill_usage_receipts(id);
ALTER TABLE rule_outcomes ADD COLUMN content_hash TEXT;
CREATE UNIQUE INDEX idx_rule_outcomes_receipt ON rule_outcomes(usage_receipt_id, rule_id);
CREATE INDEX idx_rule_outcomes_content ON rule_outcomes(skill_id, rule_id, content_hash);

-- Learned weights are local, derived observations. They may be applied only to
-- the rule content and scope for which the observations were collected.
ALTER TABLE skill_rules ADD COLUMN content_hash TEXT;
ALTER TABLE skill_rules ADD COLUMN sample_count INTEGER NOT NULL DEFAULT 0;
