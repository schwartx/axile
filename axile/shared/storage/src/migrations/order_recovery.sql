CREATE TABLE order_recovery (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    execution_id TEXT NOT NULL,
    algorithm TEXT NOT NULL,
    symbol TEXT NOT NULL,
    order_id TEXT,
    kind TEXT NOT NULL CHECK(kind IN ('checkpoint','reconciled','terminal')),
    details JSON NOT NULL CHECK(json_type(details)='object'),
    occurred_at_us INTEGER NOT NULL
);
CREATE INDEX ix_order_recovery_account ON order_recovery(account_id,kind,execution_id,symbol);
CREATE INDEX ix_order_recovery_execution ON order_recovery(execution_id);

-- 旧记录保留原游标，免复制历史数据，也兼容后续导入的旧执行。
CREATE VIEW order_recovery_history AS
SELECT id,account_id,execution_id,algorithm,symbol,order_id,kind,details,occurred_at_us FROM order_recovery
UNION ALL
SELECT id,account_id,execution_id,algorithm,symbol,order_id,
       CASE event_type WHEN 'POSITION_CHECKPOINT' THEN 'checkpoint'
                       WHEN 'ORDER_POSITION_RECONCILED' THEN 'reconciled'
                       WHEN 'ORDER_TERMINAL' THEN 'terminal'
                       WHEN 'ORDER_TERMINAL_PENDING' THEN 'pending' END,
       details,ts_persisted_us
FROM execution_event
WHERE event_type IN ('POSITION_CHECKPOINT','ORDER_POSITION_RECONCILED','ORDER_TERMINAL_PENDING')
   OR (event_type='ORDER_TERMINAL' AND reason_family='EXCHANGE' AND status='SUCCESS');
