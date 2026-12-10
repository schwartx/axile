import { useAccountSettingsLink } from '@/features/account/useAccountSettingsLink'
import type { ReactNode } from 'react'
import { Card } from '@/components/ui/Card'
import { Link } from '@/components/ui/nav'
import { OverflowText } from '@/components/ui/OverflowText'
import { SkeletonText } from '@/components/ui/Skeleton'
import { ScheduleTimeline, ScheduleTimelineSkeleton } from '@/features/account/ScheduleTimeline'
import type { AccountNextRun } from '@/types/api'

export function AutomaticExecutionCard({
  accountId, rhythm, lastExecutedAt, nextRun, rhythmNotice, scheduleNotice,
}: {
  accountId: number
  rhythm: string | null
  lastExecutedAt: string | null
  nextRun: { loading: boolean; error: Error | null; data: AccountNextRun | null }
  rhythmNotice: ReactNode
  scheduleNotice: ReactNode
}) {
  const settingsLink = useAccountSettingsLink()
  const timerLink = settingsLink(accountId, 'timer')
  return <Card className="min-w-0 px-6 py-4">
    <div className="mb-3 flex items-center justify-between gap-2">
      <h3 className="text-[14px] font-semibold text-ink-2">自动执行</h3>
      <Link {...timerLink} className="text-[13.5px] font-semibold text-accent hover:underline">
        调整
      </Link>
    </div>
    <Link {...timerLink} className="flex w-full items-center justify-between gap-3 border-t border-line py-1.5 text-left text-[15px]">
      <span className="flex-none text-ink-2">节奏</span>
      <span className="flex min-w-0 flex-1 items-center justify-end">
        {rhythm === null ? <SkeletonText className="ml-auto w-28" />
          : <OverflowText className="min-w-0 flex-1 text-right font-medium text-ink-1" text={rhythm} />}
        <span className="ml-1.5 flex-none text-ink-3" aria-hidden>›</span>
      </span>
    </Link>
    {rhythmNotice}
    {nextRun.loading ? <ScheduleTimelineSkeleton />
      : (nextRun.data || !nextRun.error) && <ScheduleTimeline lastExecutedAt={lastExecutedAt}
        nextRunTimes={nextRun.data?.next_execution_times ?? []} />}
    {scheduleNotice}
  </Card>
}
