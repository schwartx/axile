-- 只读两种互斥的委托证据。失败清仓可能先收到终态，随后才记录提交，不能按事件顺序关联。
WITH records AS (
    SELECT id,account_id,execution_id,input_id,broker_type,created_at_us,execution_kind,status
    FROM executerecord WHERE account_id=?1 AND result_staged=0 AND broker_type=?2
      AND created_at_us>?3 AND created_at_us<=?4
), audited AS (
    SELECT r.id AS record_id,t.symbol,t.order_id,
           json_extract(s.details,'$.order.direction') AS direction,
           json_extract(t.details,'$.order.filled_volume') AS volume,
           json_extract(t.details,'$.order.avg_price') AS price,
           json_extract(t.details,'$.order.position_side') AS position_side,
           q.key AS price_currency,a.currency AS value_currency,
           1.0*json_extract(q.value,'$.index')/json_extract(b.value,'$.index') AS rate,
           r.created_at_us,r.execution_kind,t.id AS ordinal,
           min(s.ts_local_created_us,t.ts_local_created_us) AS started,
           max(s.ts_local_created_us,t.ts_local_created_us) AS ended
    FROM records r
    JOIN execution_event t INDEXED BY ix_execution_event_execution_seq ON t.account_id=r.account_id AND t.execution_id=r.execution_id AND t.broker_type=r.broker_type
    JOIN execution_event s INDEXED BY ix_execution_event_execution_seq ON s.account_id=t.account_id AND s.execution_id=t.execution_id AND s.broker_type=t.broker_type
         AND s.symbol=t.symbol AND s.order_id=t.order_id AND s.intent_id=t.intent_id
    JOIN business_asset_snapshot a ON a.input_id=r.input_id AND a.scope='before' AND a.observation_valid=1
    JOIN business_asset_position p ON p.asset_id=a.asset_id AND p.symbol=t.symbol
    JOIN json_each(a.extra,'$.asset_indices') q ON q.key=json_extract(p.extra,'$.quote_asset')
    JOIN json_each(a.extra,'$.asset_indices') b ON b.key=a.currency
    WHERE r.execution_kind='clear_positions' AND r.status='FAILED'
      AND t.event_type='ORDER_TERMINAL' AND t.reason_family='EXCHANGE' AND t.status='SUCCESS'
      AND s.event_type='ORDER_SUBMITTED' AND substr(t.intent_id,1,length(r.execution_id)+1)=r.execution_id||':' AND length(t.intent_id)>length(r.execution_id)+1 AND t.order_id<>''
      AND json_type(t.details,'$.order.avg_price') IN ('real','integer')
      AND json_type(t.details,'$.order.filled_volume') IN ('real','integer')
      AND json_extract(t.details,'$.order.terminal_status')='已成交'
      AND json_extract(t.details,'$.order.direction')='OrderDirection.'||json_extract(s.details,'$.order.direction')
      AND json_extract(t.details,'$.order.volume')=json_extract(s.details,'$.order.volume')
      AND json_extract(t.details,'$.order.filled_volume')=json_extract(s.details,'$.order.volume')
      AND json_extract(s.details,'$.order.volume')<=p.volume
      AND json_extract(t.details,'$.order.position_side')=json_extract(p.extra,'$.position_attributes.position_side')
      AND json_extract(t.details,'$.order.position_side')=CASE p.direction WHEN '多头' THEN 'LONG' WHEN '空头' THEN 'SHORT' END
      AND json_extract(s.details,'$.order.direction')=CASE p.direction WHEN '多头' THEN 'SELL' WHEN '空头' THEN 'BUY' END
      AND json_type(q.value,'$.index') IN ('real','integer') AND json_extract(q.value,'$.index')>0
      AND json_type(b.value,'$.index') IN ('real','integer') AND json_extract(b.value,'$.index')>0
      AND NOT EXISTS (SELECT 1 FROM execution_order o WHERE o.record_id=r.id AND o.symbol=t.symbol
                      AND CAST(json_extract(o.order_id,'$') AS TEXT)=t.order_id)
    GROUP BY r.id,t.symbol,t.order_id HAVING count(*)=1
), orders AS (
    SELECT o.record_id,o.symbol,CAST(json_extract(o.order_id,'$') AS TEXT) AS order_id,
           o.direction,o.filled_volume AS volume,o.avg_price AS price,NULL AS position_side,
           o.conversion_price_currency AS price_currency,o.conversion_value_currency AS value_currency,
           o.conversion_rate AS rate,r.created_at_us,r.execution_kind,o.ordinal,
           coalesce(nullif(o.create_time_us,0),
               (SELECT min(e.ts_local_created_us) FROM execution_event e INDEXED BY ix_execution_event_execution_seq
                WHERE e.account_id=r.account_id AND e.execution_id=r.execution_id AND e.broker_type=r.broker_type)) AS started,
           nullif(o.update_time_us,0) AS ended
    FROM records r JOIN execution_order o ON o.record_id=r.id
    WHERE o.order_id_state='value' AND json_type(o.order_id) IN ('text','integer')
    UNION ALL SELECT * FROM audited
), owned AS (
    -- 归属冲突按整个区间判定。筛选只影响随后展开的成交明细。
    SELECT *,count(*) OVER (PARTITION BY symbol,order_id) AS owners
    FROM orders WHERE volume>0 AND price>0 AND symbol IS NOT NULL AND direction IN ('BUY','SELL')
)
SELECT record_id,symbol,order_id,direction,volume,price,position_side,price_currency,value_currency,
       rate,created_at_us,execution_kind,started/1000 AS start_ms,ended/1000 AS end_ms,
       owners,
       (SELECT json_group_array(json_object(
           'id',CAST(json_extract(t.trade_id,'$') AS TEXT),'volume',t.trade_volume,'price',t.trade_price))
        FROM account_trade t WHERE t.account_id=?1
          AND t.execution_id=(SELECT execution_id FROM records WHERE id=o.record_id)
          AND t.symbol=o.symbol AND CAST(json_extract(t.order_id,'$') AS TEXT)=o.order_id
          AND t.supplement IS NULL) AS native
FROM owned o
WHERE (?5 IS NULL OR record_id IN (SELECT value FROM json_each(?5)))
  AND (?6 IS NULL OR symbol=?6)
  AND (?7 IS NULL OR (record_id,symbol,order_id) IN (
      SELECT value->>0,value->>1,value->>2 FROM json_each(?7)
  ))
ORDER BY created_at_us,ordinal
