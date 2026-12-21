-- Older CTP scripts timed out on a stale quote before recording any inputs.
-- Only bridge a single post-23:00 night interval bounded by two closed NOOPs.
WITH adjacent AS (
    SELECT s.*, lead(id) OVER (PARTITION BY account_id ORDER BY created_at_us,id) AS next_id
    FROM account_asset_snapshot s
), bounds AS (
    SELECT l.account_id,l.id snapshot_id,l.created_at_us lo,h.created_at_us hi,
           x.id first_record,y.id last_record
    FROM adjacent l
    JOIN account_asset_snapshot h ON h.id=l.next_id
    JOIN executerecord x ON x.execution_id=l.execution_id AND x.account_id=l.account_id
    JOIN executerecord y ON y.execution_id=h.execution_id AND y.account_id=h.account_id
    JOIN business_asset_snapshot a ON a.asset_id=l.asset_fact_id
    JOIN business_asset_snapshot b ON b.asset_id=h.asset_fact_id
    WHERE x.channel_type='ctp' AND y.channel_type='ctp'
      AND x.status='NOOP' AND y.status='NOOP'
      AND x.reason_code='COMMON.SESSION.CLOSED' AND y.reason_code=x.reason_code
      AND time(l.created_at_us/1000000,'unixepoch','+8 hours') >= '23:00:00'
      AND h.created_at_us-l.created_at_us BETWEEN 1 AND 12600000000
      AND a.observation_valid AND b.observation_valid AND a.total_asset=b.total_asset
      AND NOT EXISTS (
          SELECT 1 FROM account_cash_flow f WHERE f.account_id=l.account_id AND f.status='active'
          AND f.occurred_at_us BETWEEN l.created_at_us AND h.created_at_us)
      AND NOT EXISTS (
          SELECT 1 FROM business_asset_position p
          WHERE p.asset_id IN (a.asset_id,b.asset_id)
          GROUP BY p.symbol,p.direction,p.volume
          HAVING count(DISTINCT p.asset_id)<>2 OR NOT EXISTS (
              SELECT 1 FROM execution_symbol_result r WHERE r.record_id=x.id
              AND r.map_key=p.symbol AND r.reason_code='COMMON.SESSION.CLOSED'))
), gaps AS (
    SELECT e.id, snapshot_id,
           min(coalesce(e.status='FAILED' AND e.input_id IS NULL AND e.result_input_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM business_asset_binding WHERE record_id=e.id)
               AND NOT EXISTS (SELECT 1 FROM execution_order WHERE record_id=e.id)
               AND NOT EXISTS (SELECT 1 FROM business_trade WHERE record_id=e.id)
               AND EXISTS (
                   SELECT 1 FROM execution_symbol_result r
                   JOIN execution_symbol_result t ON t.record_id=last_record AND t.map_key=r.map_key
                   WHERE r.record_id=first_record AND r.reason_code='COMMON.SESSION.CLOSED'
                   AND t.reason_code=r.reason_code
                   AND instr(e.technical_detail,'行情等待超时: [' || quote(r.map_key) || ']; {' ||
                       quote(r.map_key) || ': {''reason'': ''stale_exchange_time''')=1),0))
               OVER (PARTITION BY snapshot_id) AS confirmed
    FROM bounds JOIN executerecord e ON e.account_id=bounds.account_id
    AND e.created_at_us>lo AND e.created_at_us<hi
)
INSERT INTO execution_asset_reference(record_id,snapshot_id)
SELECT id,snapshot_id FROM gaps WHERE confirmed;

UPDATE account_analysis SET source_version=source_version+1,dirty_record=0,requested=1,
    failures=0,retry_at_us=0,error=NULL
WHERE account_id IN (SELECT account_id FROM executerecord JOIN execution_asset_reference ON record_id=id);
