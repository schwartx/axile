import { useCallback, useEffect } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { getResidents } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import type { ResidentView } from '@/types/api'

const phases = { reconciling: '核对中', running: '运行中', paused: '已暂停', failed: '已停止', stopped: '已停止' }
const states: Record<string, string> = { working: '已受理', rejected: '已拒绝', unknown: '待核对', sending: '报送中', terminal: '已结束' }
const sides: Record<string, string> = { buy_open: '买开', sell_open: '卖开', sell_close: '卖平', buy_close: '买平' }

export function ResidentStatus({ view }: { view: ResidentView }) {
  const portfolio = view.decision.mode === 'portfolio'
  const residual = Object.entries(view.waiting).filter(([symbol]) => !(symbol in view.decision.instances))
  return <div className="min-w-0 space-y-2 text-sm">
    {residual.map(([symbol, message]) => <p key={symbol} className="text-warn">{symbol} · {message}</p>)}
    {view.instances.length > 0 && <div className="overflow-x-auto">
      <table className="w-full whitespace-nowrap text-right tabular-nums [&_td]:py-2 [&_th]:font-normal [&_th]:pb-2 [&_th:not(:first-child)]:pl-4">
        <caption className="sr-only">已保存的常驻实例</caption>
        <thead className="text-ink-3"><tr><th className="text-left">{portfolio ? '合约 / 插件' : '账户策略'}</th>
          {portfolio && <th>基准净仓</th>}<th>{portfolio ? '实际净仓' : '订阅合约'}</th>{portfolio && <th>偏离量</th>}<th>状态</th></tr></thead>
        {view.instances.map(({ symbol, plugin, health, error, base, position, deviation }) => {
          const issue = error || health?.fault || health?.subscription_error
          const status = !view.is_started ? '未启动' : !health ? (portfolio ? '等待基准仓' : '等待启动')
            : portfolio && health.phase === 'running' && !health.fresh ? '等待行情' : phases[health.phase]
          return <tbody key={symbol} className="border-t border-line">
            <tr><td className="text-left font-medium">{symbol} <span className="font-normal text-ink-3">{plugin}</span></td>
              {portfolio && <td title={base?.version}>{base?.target ?? '—'}</td>}
              <td title={position && ('多 ' + position.long + ' · 空 ' + position.short)}>{portfolio ? position?.net ?? '—' : health?.subscriptions?.join('、') || '无'}</td>
              {portfolio && <td>{deviation != null && deviation > 0 ? '+' : ''}{deviation ?? '—'}</td>}
              <td className={issue ? 'text-warn' : 'text-ink-2'}>{issue ? '需处理' : status}</td></tr>
            {issue && <tr><td colSpan={portfolio ? 5 : 3} className="whitespace-normal break-words text-left text-warn">{issue}</td></tr>}
          </tbody>
        })}
      </table>
    </div>}
    {!!view.orders?.length && <details className="border-t border-line py-2">
      <summary className="cursor-pointer text-ink-2">最近常驻委托 · {view.orders.length} 笔</summary>
      <ul className="divide-y divide-line">
        {view.orders.map(({ symbol, intent, owner, request, state, order_id, day, reason, filled, avg_price }) =>
          <li key={owner + ':' + intent} className="break-words py-2">
            <div>{day} · {symbol} · {request.base ? '增强' : '策略'} · {request.plugin} · {sides[request.side] ?? request.side} {request.quantity} @ {request.market ? '市价' : request.price} · {states[state] ?? state}</div>
            {filled != null && <p>成交 {filled} · 均价 {avg_price?.toLocaleString('zh-CN', { maximumFractionDigits: 10 }) ?? '—'}</p>}
            <div className="text-xs text-ink-3">请求 {intent}{order_id && ' · 委托 ' + order_id}{request.group_id && ' · 保护组 ' + request.group_id}{request.base && ' · 基准版本 ' + request.base.version}</div>
            {reason && <p className="text-warn">{reason}</p>}
          </li>)}
      </ul>
    </details>}
  </div>
}

export function AccountResidents({ accountId, revision }: { accountId: number; revision: string }) {
  const { data, refresh, error } = useRead(useCallback((signal: AbortSignal) => getResidents(accountId, signal), [accountId]),
    { queryKey: 'residents:' + accountId, revision })
  useEffect(() => {
    let timer: number
    let active = true
    const poll = async () => {
      if (document.visibilityState === 'visible') await refresh()
      if (active) timer = window.setTimeout(poll, 5000)
    }
    timer = window.setTimeout(poll, 5000)
    return () => { active = false; window.clearTimeout(timer) }
  }, [refresh])
  return <>
    <ErrorNotice intent="read" title="实例状态读取失败" error={error} onRetry={refresh} />
    {data && <ResidentStatus view={data} />}
  </>
}

export function StrategyHoldings({ positions }: { positions?: import('@/types/api').AccountOverview['positions'] }) {
  if (!positions?.length) return <p className="py-4 text-sm text-ink-3">{positions ? '当前空仓' : '持仓待查询'}</p>
  return <div className="overflow-x-auto py-3">
    <table className="w-full whitespace-nowrap text-right text-sm tabular-nums [&_td]:py-2 [&_th]:pb-2 [&_th]:font-normal [&_th:not(:first-child)]:pl-4">
      <caption className="sr-only">实际持仓</caption>
      <thead className="text-ink-3"><tr><th className="text-left">合约</th><th>方向</th><th>持仓</th><th>可平</th><th>均价</th><th>现价</th></tr></thead>
      <tbody>{positions.map((p, i) => <tr key={p.symbol + p.direction + i} className="border-t border-line">
        <td className="text-left">{p.symbol}</td><td>{p.direction}</td><td>{p.volume}</td>
        <td>{p.availableVolume ?? '—'}</td><td>{p.avgPrice ?? '—'}</td><td>{p.price ?? '—'}</td>
      </tr>)}</tbody>
    </table>
  </div>
}
