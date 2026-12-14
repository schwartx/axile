import { formatBeijingTimestamp, formatObservedAt } from '@/lib/scheduleTime'

export function AssetObservationTime({ observedAt, seconds = false }: { observedAt?: string | null; seconds?: boolean }) {
  if (!observedAt) return '尚未查询账户资产'

  return (
    <time dateTime={observedAt} title={formatBeijingTimestamp(observedAt)}>
      资产查询于 {formatObservedAt(observedAt, Date.now(), seconds ? 'second' : 'minute')}
    </time>
  )
}
