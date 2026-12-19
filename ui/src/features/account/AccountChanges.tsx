import { useCallback, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { shanghaiLabel } from '@/features/history/costs'
import { getAccountChanges, type AccountChange, type ChangeValue } from '@/lib/api/accounts'
import { usePolling } from '@/lib/hooks/usePolling'
import { TEXT } from '@/features/account/editUi'

const labels: Record<string, string> = {
  portfolio_id: '绑定组合', long_leverage: '多头杠杆', short_leverage: '空头杠杆',
  is_started: '自动调仓', cron_expr: '调仓时间', trade_channel: '交易渠道', account_config: '柜台配置',
  algorithm: '调仓算法', empty_positions_algorithm: '清仓算法', algorithm_schedule: '分时算法',
  name: '账户名称', remark: '备注', weight_precision: '权重精度', forbidden_symbols: '禁用品种',
  'supplement.count': '补发次数', 'supplement.interval_minutes': '补发间隔（分钟）',
  archived_at: '归档时间', backtest_fee_rate: '回测费率', feishu_key: '飞书密钥',
  replay_recording_enabled: '回放录制', execution_timeout: '执行超时',
}
const limit = 10
const action = 'rounded-md px-2 py-1 text-sm text-ink-2 hover:bg-fill focus-visible:outline-accent disabled:opacity-40'

function display(side: ChangeValue, field: string): string {
  if ('missing' in side) return '不存在'
  if ('hidden' in side) return '已隐藏'
  const v = side.value
  if (v === null) return field === 'portfolio_id' ? '未绑定' : '空值'
  if (typeof v === 'boolean') return v ? '开启' : '关闭'
  if (field === 'portfolio_id') return `#${v}`
  if (Array.isArray(v)) return `${v.length} 项`
  if (typeof v === 'object') return 'method' in v ? String(v.method) : '配置对象'
  return v === '' ? '空字符串' : String(v)
}

function ChangeRow({ item, filter }: { item: AccountChange; filter: (field: string) => void }) {
  const { field, old, new: next, context } = item
  const complex = [old, next].some(side => 'value' in side && side.value !== null && typeof side.value === 'object')
  const prefix = 'missing' in old ? '新增' : 'missing' in next ? '删除' : 'value' in next && next.value === null ? '置空' : ''
  const param = field.startsWith('algorithm.params.') ? field.slice('algorithm.params.'.length) : field
  const label = labels[field] ?? ({ duration: '执行时长', interval: '执行间隔' } as Record<string, string>)[param] ?? param
  return <div className="grid gap-x-4 gap-y-1 py-1 text-sm [overflow-wrap:anywhere] sm:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]">
    <button className="text-left text-ink-2 hover:text-accent hover:underline" title={field} onClick={() => filter(field)}>
      {context && <span className="mr-1.5 text-ink-1">{context}</span>}{label}
    </button>
    <div className="tabular-nums text-ink-1">
      {prefix && <span className="mr-2 text-xs text-ink-2">{prefix}</span>}
      {display(old, field)} → {display(next, field)}
      {complex && <details>
        <summary className="cursor-pointer text-xs leading-6 text-ink-2">查看修改前后</summary>
        {[old, next].map((side, i) => <pre key={i} className="my-1 whitespace-pre-wrap rounded-md bg-fill p-2 text-xs">
          {i ? '修改后' : '修改前'}{'\n'}{'value' in side ? JSON.stringify(side.value, null, 2) : display(side, field)}
        </pre>)}
      </details>}
    </div>
  </div>
}

export function AccountChanges({ accountId, open, onClose }: { accountId: number; open: boolean; onClose: () => void }) {
  const [draft, setDraft] = useState('')
  const [field, setField] = useState('')
  const [skip, setSkip] = useState(0)
  const filter = (path: string) => { setDraft(path); setField(path); setSkip(0) }
  const { data, error, loading } = usePolling(useCallback((signal: AbortSignal) =>
    getAccountChanges(accountId, { field, skip, limit }, signal), [accountId, field, skip]), {
    enabled: open, intervalMs: 0, queryKey: JSON.stringify(['changes', accountId, field, skip]),
  })
  return <CenteredModal open={open} title="账户变更历史" onClose={onClose} widthClassName="w-[720px]" footer={
    <div className="flex w-full items-center gap-2">
      <span className="mr-auto text-sm tabular-nums text-ink-2">{data && `共 ${data.count} 次 · 第 ${skip / limit + 1} 页`}</span>
      <button className={action} disabled={!skip} onClick={() => setSkip(skip - limit)}>上一页</button>
      <button className={action} disabled={!data || skip + limit >= data.count} onClick={() => setSkip(skip + limit)}>下一页</button>
    </div>
  }>
    <form className="flex items-center gap-2" onSubmit={e => { e.preventDefault(); filter(draft.trim()) }}>
      <input className={`${TEXT} min-w-0 flex-1`} aria-label="修改项" placeholder="参数路径，如 algorithm.params.duration" value={draft} onChange={e => setDraft(e.target.value)} />
      <button className={action}>筛选</button>
    </form>
    <div className="my-2 flex flex-wrap gap-1">
      {Object.entries({ '': '全部', portfolio_id: '绑定组合', 'algorithm.*': '调仓算法', 'empty_positions_algorithm.*': '清仓算法', 'product_algorithms.*': '品种算法', 'account_config.*': '柜台配置' }).map(([key, title]) =>
        <button key={key} className={`${action} aria-pressed:bg-fill aria-pressed:text-accent`} aria-pressed={field === key} onClick={() => filter(key)}>{title}</button>)}
    </div>
    <ErrorNotice intent="read" error={error} title="账户变更历史读取失败" />
    {loading && <p role="status">读取中…</p>}
    {data?.count === 0 && <p className="py-6 text-center text-sm text-ink-2">没有匹配的变更记录</p>}
    {data?.data.map(group => <section key={group.change_id} className="border-t border-line py-3">
      <h3 className="mb-1 text-xs tabular-nums text-ink-2">{shanghaiLabel(group.created_at)} · #{group.change_id}</h3>
      {group.items.map(item => <ChangeRow key={item.field} item={item} filter={filter} />)}
    </section>)}
  </CenteredModal>
}
