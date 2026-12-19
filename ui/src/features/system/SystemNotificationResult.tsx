import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Link } from '@/components/ui/nav'
import { Tooltip } from '@/components/ui/Tooltip'
import { getSystemNotificationResult } from '@/lib/api/init'
import { useNotificationResult } from '@/features/notification/browserNotifications'
import { formatBeijingMonthDayTime, formatBeijingTimestamp } from '@/lib/scheduleTime'

export function SystemNotificationResult() {
  const state = useNotificationResult()
  const retry = async () => {
    try {
      const data = await getSystemNotificationResult()
      if (state === useNotificationResult.getState()) useNotificationResult.setState({ data, error: null })
    } catch (error) {
      if (state === useNotificationResult.getState()) useNotificationResult.setState({ error: error as Error })
    }
  }
  const result = state.data
  return (
    <div className="text-[13px] leading-6 text-ink-2">
      <ErrorNotice intent="read" title="告警结果读取失败" hasData={state.data != null} error={state.error} onRetry={retry} />
      {(!state.error || result != null) && (!result ? <p>读取告警结果中…</p> : !result.finished_at ? <p>尚无告警发送记录</p> : <>
        <div className="flex flex-wrap items-baseline gap-x-2 text-sm">
          <span className={`shrink-0 font-medium ${result.ok === false ? 'text-warn' : 'text-ink-1'}`}>
            {result.ok == null ? '发送结果未知' : result.ok ? '发送成功' : '发送失败'}
          </span>
          {result.error && <span className="min-w-0 whitespace-pre-wrap wrap-anywhere">{result.error}</span>}
        </div>
        <div className="mt-1 flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1 text-[13px] leading-5 text-ink-3">
          <p className="min-w-0 wrap-anywhere">
            {result.event_type === 'account_control.warning' ? '额度预警' : result.event_type === 'execution_timeout' ? '执行超时' : '执行异常'}
            {result.account_id != null && <> · <Link to={`/accounts/${result.account_id}`} className="text-ink-2 underline decoration-line underline-offset-2 hover:text-accent">账户 #{result.account_id}</Link></>}
            {' · '}{result.mode == null ? '发送方式未知' : result.mode === 'function' ? '自定义函数' : '默认飞书'}
            {result.execution_id && <> · 执行 {result.execution_id}</>}
          </p>
          <Tooltip content={formatBeijingTimestamp(result.finished_at)}>
            <time dateTime={result.finished_at} tabIndex={0} className="shrink-0 tabular-nums focus-visible:outline-2 focus-visible:outline-accent">
              {formatBeijingMonthDayTime(result.finished_at)}
            </time>
          </Tooltip>
        </div>
      </>)}
    </div>
  )
}
