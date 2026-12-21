CREATE TABLE execution_intent (
 id INTEGER PRIMARY KEY, execution_id TEXT NOT NULL, account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
 kind TEXT NOT NULL, trigger_source TEXT NOT NULL, status TEXT NOT NULL, channel TEXT, algorithm TEXT,
 payload JSON NOT NULL, created_at_us INTEGER NOT NULL, started_at_us INTEGER, finished_at_us INTEGER,
 error TEXT, cancel_requested_at_us INTEGER, cancel_reason TEXT, terminate_mode TEXT
);
INSERT INTO execution_intent
 SELECT id,execution_id,account_id,kind,trigger_source,outcome,channel,algorithm,
 coalesce(legacy_payload,json_object('independent_request',independent_request,'merged_ids',json(merged_ids))),
 created_at_us,started_at_us,finished_at_us,error,cancel_requested_at_us,cancel_reason,terminate_mode
 FROM execution_receipt;
CREATE INDEX ix_execution_intent_account_id_created_at ON execution_intent(account_id,created_at_us);
CREATE UNIQUE INDEX ix_execution_intent_execution_id ON execution_intent(execution_id);
CREATE UNIQUE INDEX uq_intent_account_queued ON execution_intent(account_id) WHERE status='QUEUED';
CREATE UNIQUE INDEX uq_intent_account_running ON execution_intent(account_id) WHERE status IN ('RUNNING','TERMINATING');
DROP TABLE execution_receipt;
