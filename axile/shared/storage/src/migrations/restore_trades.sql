CREATE TABLE business_trade (
    record_id INTEGER NOT NULL, path TEXT NOT NULL, collection_path TEXT NOT NULL, ordinal INTEGER NOT NULL,
    state TEXT NOT NULL, malformed_value JSON, symbol TEXT,
    "trade_time_us" INTEGER CHECK ("trade_time_us" IS NULL OR typeof("trade_time_us")='integer'),
    trade_id JSON, order_id JSON, trade_volume FLOAT, trade_price FLOAT, trade_value FLOAT, extra JSON,
    trade_id_state TEXT NOT NULL, order_id_state TEXT NOT NULL, conversion_recorded BOOLEAN NOT NULL,
    fee FLOAT, fee_state TEXT NOT NULL, fee_currency TEXT, audit_evidence JSON NOT NULL,
    PRIMARY KEY(record_id,path), FOREIGN KEY(record_id) REFERENCES executerecord(id) ON DELETE CASCADE
);
CREATE INDEX ix_business_trade_identity ON business_trade(trade_id,record_id);
INSERT INTO business_trade SELECT TRADE_COLUMNS FROM account_trade WHERE record_id IS NOT NULL;
CREATE TRIGGER business_facts_0034_executerecord_cleanup_business_trade AFTER DELETE ON executerecord
BEGIN DELETE FROM business_trade WHERE record_id IS OLD.id; END;
INSERT INTO account_external_trade
SELECT account_id,substr(trade_key,12),trade_time_us,supplement FROM account_trade WHERE supplement IS NOT NULL;
INSERT INTO order_recovery
SELECT seq,account_id,execution_id,algorithm,symbol,order_id,reason_code,details,ts_persisted_us
FROM execution_event WHERE event_uid='legacy-recovery:'||seq;
-- 清理旧表
DROP TABLE account_trade;
DELETE FROM execution_event WHERE event_uid='legacy-recovery:'||seq;
