WITH original AS (
    SELECT o.direction, o.conversion_price_currency AS quote, o.conversion_value_currency AS base,
           o.conversion_rate AS rate,
           CASE WHEN json_valid(o.conversion_reference) THEN o.conversion_reference END AS reference
    FROM executerecord r JOIN execution_order o ON o.record_id=r.id
    WHERE r.account_id=?1 AND r.execution_id=?2 AND o.symbol=?3
      AND CAST(json_extract(CASE WHEN json_valid(o.order_id) THEN o.order_id END,'$') AS TEXT)=?4
      AND NOT EXISTS (SELECT 1 FROM execution_extension x WHERE x.record_id=r.id AND x.legacy_trades IS NOT NULL)
    GROUP BY r.id HAVING count(*)=1 AND o.kind='object' AND o.order_id_state='value'
      AND o.conversion_kind='object' AND json_type(CASE WHEN json_valid(o.order_id) THEN o.order_id END) IN ('text','integer')
)
UPDATE account_trade AS t
SET price_currency=o.quote, value_currency=o.base, rate=o.rate, reference=o.reference
FROM original o
WHERE t.account_id=?1 AND t.execution_id=?2 AND t.symbol=?3 AND t.trade_key=?5
  AND CAST(json_extract(CASE WHEN json_valid(t.order_id) THEN t.order_id END,'$') AS TEXT)=?4 AND t.supplement IS NULL
  AND t.trade_volume=?6 AND t.trade_price=?7 AND json_extract(CASE WHEN json_valid(t.extra) THEN t.extra END,'$.direction')=?8 AND o.direction=?8
  AND t.price_currency IS NULL AND t.value_currency IS NULL AND t.rate IS NULL AND t.reference IS NULL
  AND trim(o.quote)<>'' AND trim(o.base)<>'' AND typeof(o.rate) IN ('integer','real')
  AND o.rate>0 AND o.rate<=1.7976931348623157e308
  AND json_type(o.reference)='object' AND (
    (o.quote=o.base AND o.rate=1) OR
    (o.quote<>o.base AND json_type(o.reference,'$.quote_index.index') IN ('integer','real')
      AND json_type(o.reference,'$.base_index.index') IN ('integer','real')
      AND json_extract(o.reference,'$.base_index.index')>0
      AND abs(json_extract(o.reference,'$.quote_index.index')*1.0 /
              json_extract(o.reference,'$.base_index.index')-o.rate)<=o.rate*1e-12))
