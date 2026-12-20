INSERT INTO business_trade_collection
SELECT x.record_id,j.value->>'path',j.value->>'parent_path',j.value->>'ordinal',j.value->>'map_key',j.value->>'state',j.value->>'member_count',j.value->>'malformed_value',j.value->>'audit_evidence'
FROM execution_extension x,json_each(x.legacy_trades,'$.collections') j;

CREATE TEMP TABLE old_trade_layout AS
SELECT x.record_id,e.account_id,j.value->>'trade_key' AS trade_key,j.value AS m
FROM execution_extension x JOIN executerecord e ON e.id=x.record_id,json_each(x.legacy_trades,'$.items') j;
CREATE UNIQUE INDEX old_trade_key ON old_trade_layout(account_id,trade_key);
INSERT INTO account_trade(rowid,TRADE_COLUMNS,account_id,execution_id,trade_key,supplement)
SELECT t.rowid,l.record_id,m->>'path',m->>'collection_path',m->>'ordinal',coalesce(m->>'state','object'),m->>'malformed_value',
   CASE WHEN m->>'implicit_symbol' THEN NULL ELSE t.symbol END,t.trade_time_us,t.trade_id,t.order_id,
   t.trade_volume,t.trade_price,t.trade_value,t.extra,coalesce(m->>'trade_id_state','value'),coalesce(m->>'order_id_state','value'),
   coalesce(m->>'conversion_recorded',t.rate IS NOT NULL),t.fee,coalesce(m->>'fee_state',CASE WHEN t.fee IS NULL THEN 'absent' ELSE 'value' END),
   t.fee_currency,coalesce(m->>'audit_evidence','{}'),t.account_id,t.execution_id,t.trade_key,t.supplement
FROM current_trades t LEFT JOIN old_trade_layout l USING(account_id,trade_key);
INSERT INTO business_trade_conversion
SELECT l.record_id,m->>'path',m->>'conversion_state',m->>'conversion_invalid',t.price_currency,t.value_currency,t.rate,t.reference,m->>'conversion_evidence'
FROM current_trades t JOIN old_trade_layout l USING(account_id,trade_key) WHERE m->>'conversion_state' IS NOT NULL;
INSERT INTO account_income_adjustment
SELECT a.account_id,a.external_id,a.kind,a.occurred_at_us,a.symbol,a.amount,a.currency,a.rate,
       a.value_currency,l.record_id,m->>'path',a.rate_at_us
FROM current_adjustments a LEFT JOIN old_trade_layout l USING(account_id,trade_key);
DROP TABLE old_trade_layout;
DROP TABLE current_trades;
DROP TABLE current_adjustments;
ALTER TABLE execution_extension DROP COLUMN legacy_trades;
