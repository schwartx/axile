-- Evidence only. No executable parameters or queue slots. The legacy payload
-- survives upgrades solely for historical exports and lossless rollback.
CREATE TABLE execution_receipt (
 id INTEGER PRIMARY KEY,
 execution_id TEXT NOT NULL UNIQUE,
 account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 kind TEXT NOT NULL,
 trigger_source TEXT NOT NULL,
 channel TEXT,
 algorithm TEXT,
 created_at_us INTEGER NOT NULL,
 started_at_us INTEGER,
 finished_at_us INTEGER,
 cancel_requested_at_us INTEGER,
 cancel_reason TEXT,
 terminate_mode TEXT,
 outcome TEXT,
 error TEXT,
 independent_request INTEGER NOT NULL DEFAULT 0,
 merged_ids JSON,
 legacy_payload JSON
);
CREATE INDEX receipt_account ON execution_receipt(account_id, created_at_us);
CREATE INDEX receipt_open ON execution_receipt(account_id) WHERE outcome IS NULL;
CREATE INDEX receipt_merged ON execution_receipt(account_id) WHERE merged_ids IS NOT NULL;
INSERT INTO execution_receipt
 (id,execution_id,account_id,kind,trigger_source,channel,algorithm,created_at_us,
 started_at_us,finished_at_us,cancel_requested_at_us,cancel_reason,terminate_mode,
 outcome,error,independent_request,merged_ids,legacy_payload)
 SELECT id,execution_id,account_id,kind,trigger_source,channel,algorithm,created_at_us,
 started_at_us,finished_at_us,cancel_requested_at_us,cancel_reason,terminate_mode,
 CASE WHEN status='FAILED' AND error='上次执行中断，未自动续跑'
 AND NOT EXISTS (SELECT 1 FROM executerecord r WHERE r.execution_id=execution_intent.execution_id)
 THEN NULL WHEN status NOT IN ('QUEUED','RUNNING','TERMINATING') THEN status END,
 error,coalesce(json_extract(payload,'$.independent_request'),0),json_extract(payload,'$.merged_ids'),payload
 FROM execution_intent;
DROP TABLE execution_intent;
