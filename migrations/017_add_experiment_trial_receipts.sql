-- A metric report describes one actual disclosed trial. Historical reports
-- without receipts remain available as history, without inferred attribution.
ALTER TABLE skill_experiment_events
    ADD COLUMN usage_receipt_id TEXT REFERENCES skill_usage_receipts(id);

CREATE UNIQUE INDEX idx_experiment_events_receipt
    ON skill_experiment_events(usage_receipt_id);
