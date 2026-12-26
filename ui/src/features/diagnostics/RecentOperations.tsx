import { useId, useState } from 'react'
import { ChevronDown, RotateCw } from 'lucide-react'
import { apiGet } from '@/lib/api/client'
import { useRead } from '@/lib/hooks/useRead'
import { formatObservedAt } from '@/lib/scheduleTime'
import { DiagnosticButton } from './Diagnostics'

interface Item {
  run_id: string
  kind: string
  collected: number
  seq: number
  incomplete: boolean
}

const labels: Record<string, string> = {
  validation: '连接验证', recovery: '恢复连接', connect: '连接账户', disconnect: '断开连接', maintenance: '维护会话',
  admission: '提交执行请求', execution: '执行调仓', termination: '停止执行', cancel: '撤单',
  market: '行情查询', assets: '核对资产', ledger: '更新账本', history: '核对历史数据',
  settlement: '查询结算', portfolio: '计算组合', trial: '函数试跑', script: '用户函数',
  schedule: '计划任务', background: '后台任务', notification: '发送或测试通知',
  timecheck: '检查时间', config: '更新配置', transfer: '迁移数据', analysis: '分析账户',
  replay: '回放', worker: '账户进程', account: '账户操作', service: '服务操作',
}
const control = 'inline-flex min-h-8 cursor-pointer items-center gap-1 rounded px-1 text-ink-2 hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-50'
const pageSize = 10

function OperationList({ accountId }: { accountId: number }) {
  const [cursors, setCursors] = useState<Item[]>([])
  const cursor = cursors.at(-1)
  const query = new URLSearchParams({ account_id: String(accountId), limit: String(pageSize + 1) })
  if (cursor) {
    query.set('before', String(cursor.seq))
    query.set('after_run', cursor.run_id)
  }
  const path = '/diagnostics?' + query
  const { data, error, loading, refreshing, refresh } = useRead(
    signal => apiGet<Item[]>(path, signal), { queryKey: path })
  const busy = loading || refreshing
  const last = data?.[pageSize - 1]
  return <div className="pb-2 text-xs text-ink-2" aria-busy={busy}>
    <div className="flex items-center justify-between gap-2">
      <span>按采集时间排列，编号用于区分操作</span>
      <button type="button" className={control} disabled={busy} onClick={() => void refresh()}>
        <RotateCw size={13} aria-hidden />刷新
      </button>
    </div>
    {error ? <p role="status" className="py-2 text-warn">暂时无法读取操作记录，请稍后重试。</p>
      : loading ? <p role="status" className="py-2">正在读取…</p>
        : !data?.length && <p className="py-2">暂未采集到操作记录</p>}
    <ol className="divide-y divide-line">
      {data?.slice(0, pageSize).map(row => {
        const at = new Date(row.collected * 1000).toISOString()
        return <li key={row.run_id} className="flex items-center justify-between gap-3 py-1.5">
          <div className="min-w-0">
            <p className="text-[13px] text-ink-1">{labels[row.kind] ?? '操作记录'}
              {row.incomplete && <span className="ml-2 text-xs text-warn">记录不完整</span>}
            </p>
            <time dateTime={at} className="tabular-nums">{formatObservedAt(at, Date.now(), 'second')}</time>
            <span title={row.run_id} className="ml-2 font-mono text-ink-3">{row.run_id.slice(0, 8)}</span>
          </div>
          <DiagnosticButton target={{ accountId, runId: row.run_id }} label="查看" />
        </li>
      })}
    </ol>
    {(cursor || (data && data.length > pageSize)) && <div className="flex items-center justify-end gap-2 border-t border-line">
      <button type="button" className={control} disabled={!cursor || busy} onClick={() => setCursors(all => all.slice(0, -1))}>上一页</button>
      <button type="button" className={control} disabled={busy || !data || data.length <= pageSize} onClick={() => last && setCursors(all => [...all, last])}>下一页</button>
    </div>}
  </div>
}

/** The index has no payloads. Decode just the selected immutable operation. */
export function RecentOperations({ accountId }: { accountId: number }) {
  const [open, setOpen] = useState(false)
  const id = useId()
  return <section className="min-w-0 border-t border-line">
    <button type="button" aria-controls={id} aria-expanded={open} onClick={() => setOpen(value => !value)}
      className={control + ' min-h-9 w-full text-[13px]'}>
      <ChevronDown aria-hidden size={14} className={open ? '' : '-rotate-90'} />
      {accountId ? '近期账户操作' : '近期服务操作'}
    </button>
    <div id={id}>{open && <OperationList key={accountId} accountId={accountId} />}</div>
  </section>
}
