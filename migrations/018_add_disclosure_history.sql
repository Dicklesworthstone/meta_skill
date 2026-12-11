-- Legacy receipts cannot prove which effective instructions the agent saw.
ALTER TABLE skill_usage_receipts ADD COLUMN disclosure_key TEXT;
CREATE INDEX idx_receipts_disclosure
    ON skill_usage_receipts(skill_id, disclosure_key, usage_id);
