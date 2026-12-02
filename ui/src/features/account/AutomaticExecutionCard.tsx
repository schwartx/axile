import type { ReactNode } from 'react'
import { Card } from '@/components/ui/Card'
import { OverflowText } from '@/components/ui/OverflowText'
import { SkeletonText } from '@/components/ui/Skeleton'
import { ScheduleTimeline, ScheduleTimelineSkeleton } from '@/features/account/ScheduleTimeline'
import type { AccountNextRun } from '@/types/api'

export function AutomaticExecutionCard({
  onAdjust, adjustDisabledReason, rhythm, lastExecutedAt, nextRun, rhythmNotice, scheduleNotice,
}: {
  onAdjust: () => void
  adjustDisabledReason?: string
  rhythm: string | null
  lastExecutedAt: string | null
  nextRun: { loading: boolean; error: Error | null; data: AccountNextRun | null }
  rhythmNotice: ReactNode
  scheduleNotice: ReactNode
}) {
  return <Card className="min-w-0 px-6 py-4">
    <div className="mb-3 flex items-center justify-between gap-2">
      <h3 className="text-[14px] font-semibold text-ink-2">自动执行</h3>
      <button type="button" disabled={!!adjustDisabledReason} title={adjustDisabledReason}
        className="cursor-pointer text-[13.5px] font-semibold text-accent hover:underline disabled:cursor-default disabled:text-ink-3 disabled:no-underline"
        onClick={onAdjust}>
        调整
      </button>
    </div>
    <button type="button" disabled={!!adjustDisabledReason} title={adjustDisabledReason}
      className="flex w-full cursor-pointer items-center justify-between gap-3 border-t border-line py-1.5 text-left text-[15px] disabled:cursor-default"
      onClick={onAdjust}>
      <span className="flex-none text-ink-2">节奏</span>
      <span className="flex min-w-0 flex-1 items-center justify-end">
        {rhythm === null ? <SkeletonText className="ml-auto w-28" />
          : <OverflowText className="min-w-0 flex-1 text-right font-medium text-ink-1" text={rhythm} />}
        <span className="ml-1.5 flex-none text-ink-3" aria-hidden>›</span>
      </span>
    </button>
    {rhythmNotice}
    {nextRun.loading ? <ScheduleTimelineSkeleton />
      : (nextRun.data || !nextRun.error) && <ScheduleTimeline lastExecutedAt={lastExecutedAt}
        nextRunTimes={nextRun.data?.next_execution_times ?? []} />}
    {scheduleNotice}
  </Card>
}
