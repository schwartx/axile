-- 原审计路径保留在同一笔成交上。没有执行记录的柜台回报也有独立身份。
CREATE TABLE account_trade (
    record_id INTEGER REFERENCES executerecord(id) ON DELETE SET NULL,
    path TEXT, collection_path TEXT, ordinal INTEGER,
    state TEXT NOT NULL DEFAULT 'object', malformed_value JSON,
    symbol TEXT, trade_time_us INTEGER CHECK(trade_time_us IS NULL OR typeof(trade_time_us)='integer'),
    trade_id JSON, order_id JSON, trade_volume FLOAT, trade_price FLOAT, trade_value FLOAT, extra JSON,
    trade_id_state TEXT NOT NULL DEFAULT 'value', order_id_state TEXT NOT NULL DEFAULT 'value',
    conversion_recorded BOOLEAN NOT NULL DEFAULT 0, fee FLOAT, fee_state TEXT NOT NULL DEFAULT 'absent',
    fee_currency TEXT, audit_evidence JSON NOT NULL DEFAULT '{}',
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    execution_id TEXT, trade_key TEXT NOT NULL, supplement TEXT,
    PRIMARY KEY(account_id,trade_key), UNIQUE(record_id,path)
);
CREATE INDEX account_trade_time ON account_trade(account_id,trade_time_us);
CREATE INDEX account_trade_execution ON account_trade(execution_id);
CREATE INDEX account_trade_identity ON account_trade(trade_id,record_id);

-- 不推断残缺身份，不覆盖同一身份的历史审计行。
WITH source AS (
    SELECT t.rowid AS rid,r.account_id,r.execution_id,
           account_trade_key(t.symbol,CAST(t.trade_id AS TEXT),CAST(t.extra AS TEXT)) AS k
    FROM business_trade t JOIN executerecord r ON r.id=t.record_id
), ranked AS (
    SELECT *,row_number() OVER (PARTITION BY account_id,k ORDER BY rid) AS n FROM source
)
INSERT INTO account_trade(rowid,TRADE_COLUMNS,account_id,execution_id,trade_key)
SELECT t.rowid,t.*,s.account_id,s.execution_id,
       CASE WHEN s.k IS NULL THEN 'unidentified:'||t.record_id||':'||t.path WHEN s.n>1 THEN 'audit:' || t.record_id || ':' || t.path ELSE s.k END
FROM business_trade t LEFT JOIN ranked s ON s.rid=t.rowid;

INSERT INTO account_trade(account_id,trade_key,trade_time_us,supplement,execution_id)
SELECT a.account_id,'supplement:' || a.trade_key,a.traded_at_us,a.payload,r.execution_id
FROM account_external_trade a LEFT JOIN executerecord r
  ON r.account_id=a.account_id AND r.id=json_extract(a.payload,'$.history.record_id');

-- 历史恢复记录只保留审计用途。原主键编码进事件 UID，避免和已有事件的 ID 冲突。
INSERT INTO execution_event(execution_id,account_id,channel,algorithm,schema_version,event_uid,
    event_type,status,reason_family,reason_code,symbol,order_id,ts_local_created_us,ts_persisted_us,seq,details)
SELECT o.execution_id,o.account_id,a.trade_channel,o.algorithm,1,'legacy-recovery:'||o.id,
       CASE o.kind WHEN 'checkpoint' THEN 'POSITION_CHECKPOINT'
                   WHEN 'reconciled' THEN 'ORDER_POSITION_RECONCILED' ELSE 'ORDER_TERMINAL' END,
       'SUCCESS','EXCHANGE',o.kind,o.symbol,o.order_id,o.occurred_at_us,o.occurred_at_us,o.id,o.details
FROM order_recovery o LEFT JOIN account a ON a.id=o.account_id ORDER BY o.id;
-- 清理旧表
DROP TRIGGER IF EXISTS business_facts_0034_executerecord_cleanup_business_trade;
DROP TABLE business_trade;
DROP TABLE account_external_trade;

DROP VIEW order_recovery_history;
DROP TABLE order_recovery;
UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL;
