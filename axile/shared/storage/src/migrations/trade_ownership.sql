-- 仅旧执行保留原数组形状、异常值和审计证据。成交量价、费用、换算只在成交表中保存。
ALTER TABLE execution_extension ADD COLUMN legacy_trades TEXT;
UPDATE execution_extension AS x SET legacy_trades=json_object(
  'collections',(SELECT json_group_array(json_object('path',c.path,
      'parent_path',c.parent_path,
      'ordinal',c.ordinal,
      'map_key',c.map_key,
      'state',c.state,
      'member_count',c.member_count,
      'malformed_value',c.malformed_value,
      'audit_evidence',c.audit_evidence) ORDER BY c.path)
      FROM business_trade_collection c WHERE c.record_id=x.record_id),
  'items',(SELECT json_group_array(json_object('trade_key',t.trade_key,
      'path',t.path,
      'collection_path',t.collection_path,
      'ordinal',t.ordinal,
      'state',t.state,
      'malformed_value',t.malformed_value,
      'trade_id_state',t.trade_id_state,
      'order_id_state',t.order_id_state,
      'conversion_recorded',t.conversion_recorded,
      'fee_state',t.fee_state,
      'audit_evidence',t.audit_evidence,
      'conversion_state',v.state,
      'conversion_invalid',v.malformed_value,
      'conversion_evidence',v.audit_evidence,
      'implicit_symbol',t.symbol IS NULL) ORDER BY t.path)
      FROM account_trade t LEFT JOIN business_trade_conversion v ON v.record_id=t.record_id AND v.trade_path=t.path
      WHERE t.record_id=x.record_id))
WHERE EXISTS(SELECT 1 FROM business_trade_collection c WHERE c.record_id=x.record_id)
   OR EXISTS(SELECT 1 FROM account_trade t WHERE t.record_id=x.record_id);

CREATE TABLE account_trade_new (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    trade_key TEXT NOT NULL, execution_id TEXT,
    symbol TEXT, trade_time_us INTEGER CHECK(trade_time_us IS NULL OR typeof(trade_time_us)='integer'),
    trade_id JSON, order_id JSON, trade_volume FLOAT, trade_price FLOAT, trade_value FLOAT,
    fee FLOAT, fee_currency TEXT, price_currency TEXT, value_currency TEXT, rate REAL, reference JSON, extra JSON, supplement TEXT,
    PRIMARY KEY(account_id,trade_key)
);
INSERT INTO account_trade_new(rowid,account_id,trade_key,execution_id,symbol,trade_time_us,
    trade_id,order_id,trade_volume,trade_price,trade_value,fee,fee_currency,price_currency,value_currency,rate,reference,extra,supplement)
SELECT t.rowid,t.account_id,t.trade_key,t.execution_id,coalesce(t.symbol,c.map_key),t.trade_time_us,
    t.trade_id,t.order_id,t.trade_volume,t.trade_price,t.trade_value,t.fee,t.fee_currency,
    coalesce(v.price_currency,json_extract(t.extra,'$.conversion.price_currency')),
    coalesce(v.value_currency,json_extract(t.extra,'$.conversion.value_currency')),
    coalesce(v.rate,json_extract(t.extra,'$.conversion.rate')),
    coalesce(v.reference,t.extra->'$.conversion.reference'),t.extra,t.supplement
FROM account_trade t LEFT JOIN business_trade_collection c ON c.record_id=t.record_id AND c.path=t.collection_path
LEFT JOIN business_trade_conversion v ON v.record_id=t.record_id AND v.trade_path=t.path;

CREATE TABLE account_income_adjustment_new (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    external_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('fee','funding','rebate')),
    occurred_at_us INTEGER NOT NULL, symbol TEXT NOT NULL, amount REAL NOT NULL,
    currency TEXT NOT NULL, rate REAL NOT NULL CHECK(rate>0), value_currency TEXT NOT NULL,
    trade_key TEXT, rate_at_us INTEGER,
    PRIMARY KEY(account_id,external_id), UNIQUE(account_id,trade_key),
    CHECK((kind='fee')=(trade_key IS NOT NULL))
);
INSERT INTO account_income_adjustment_new
SELECT a.account_id,a.external_id,a.kind,a.occurred_at_us,a.symbol,a.amount,a.currency,a.rate,
    a.value_currency,t.trade_key,a.rate_at_us
FROM account_income_adjustment a LEFT JOIN account_trade t
ON t.account_id=a.account_id AND t.record_id=a.record_id AND t.path=a.trade_path;

DROP TRIGGER business_facts_0034_executerecord_cleanup_business_trade_collection;
DROP TRIGGER business_facts_0034_executerecord_cleanup_business_trade_conversion;
DROP TABLE business_trade_collection;
DROP TABLE business_trade_conversion;
DROP TABLE account_income_adjustment;
DROP TABLE account_trade;
ALTER TABLE account_trade_new RENAME TO account_trade;
ALTER TABLE account_income_adjustment_new RENAME TO account_income_adjustment;
CREATE INDEX account_trade_time ON account_trade(account_id,trade_time_us);
CREATE INDEX account_trade_execution ON account_trade(execution_id,account_id,symbol);
CREATE INDEX account_trade_identity ON account_trade(account_id,trade_id);
UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,failures=0,retry_at_us=0,error=NULL;
