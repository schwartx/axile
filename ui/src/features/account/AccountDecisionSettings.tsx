import { useCallback, useState } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Segmented } from '@/components/ui/Segmented'
import { Select } from '@/components/ui/Select'
import { getResidents, type AccountUpdatePayload } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import type { Account, AccountDecision, ResidentBinding, ResidentView } from '@/types/api'
import { AccountConfigDialog } from './AccountConfigDialog'
import { TEXT } from './editUi'
import { ResidentStatus } from './ResidentStatus'

type Mode = AccountDecision['mode']
type Draft = Omit<ResidentBinding, 'params'> & { symbol: string; params: string; id: number }
const modes = [{ value: 'portfolio', label: '组合调仓' }, { value: 'strategy', label: '独立策略' }] as const
const action = 'rounded-lg px-2 py-1.5 text-sm text-accent hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent'

function initial(account: Account) {
  const mode = account.decision?.mode ?? 'portfolio'
  const rows = Object.entries(account.decision?.instances ?? {}).map(([symbol, b], id) =>
    ({ ...b, symbol, id, params: JSON.stringify(b.params, null, 2) }))
  const strategy = account.decision?.strategy
  return { mode, portfolio: mode === 'portfolio' ? rows : [], strategy: strategy ? [{ ...strategy, symbol: '', id: 0, params: JSON.stringify(strategy.params, null, 2) }] : [] }
}

function serialize(mode: Mode, rows: Draft[]): AccountDecision {
  const instances: Record<string, ResidentBinding> = Object.create(null)
  for (const { id: _id, symbol: raw, params, ...binding } of rows) {
    const symbol = raw.trim()
    if (mode === 'portfolio' && !symbol) throw new Error('请填写合约')
    if (!binding.plugin) throw new Error('请选择插件')
    if (instances[symbol]) throw new Error(symbol + ' 只能绑定一个插件')
    if (!(binding.max_order > 0) || (mode === 'strategy' ? !(binding.max_position > 0)
      : !(binding.max_add >= 0 && binding.max_reduce >= 0 && binding.max_add + binding.max_reduce > 0)))
      throw new Error(symbol + ' 的单笔和持仓上限需大于零，增减仓至少放开一项')
    try {
      const value: unknown = JSON.parse(params)
      if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error()
      const parsed = { ...binding, params: value as Record<string, unknown> }
      if (mode === 'strategy') return { mode, instances, strategy: parsed }
      instances[symbol] = parsed
    } catch { throw new Error(symbol + ' 的插件参数应为 JSON 对象') }
  }
  return { mode, instances }
}

function BindingEditor({ row, mode, catalog = [], change, remove }: {
  row: Draft; mode: Mode; catalog?: ResidentView['catalog']; change: (patch: Partial<Draft>) => void; remove: () => void
}) {
  const options = catalog.filter(p => p.kind === (mode === 'portfolio' ? 'algorithm' : 'strategy'))
  const selected = options.find(p => p.id === row.plugin)
  const choices = options.map(p => ({ value: p.id, label: [p.id, p.language, p.version].join(' · ') }))
  if (row.plugin && !selected) choices.push({ value: row.plugin, label: row.plugin + ' · 当前不可用' })
  const number = (key: 'max_order' | 'max_position' | 'max_add' | 'max_reduce', label: string) =>
    <label className="min-w-0 space-y-1"><span>{label}</span>
      <input className={TEXT} type="number" step="any" min={0}
        placeholder="必填"
        value={row[key] == null || Number.isNaN(row[key]) ? '' : row[key]}
        onChange={e => change({ [key]: e.target.valueAsNumber })} />
    </label>
  return <fieldset className="min-w-0 space-y-3 border-t border-line py-3 text-sm text-ink-2">
    <legend className="sr-only">{mode === 'strategy' ? '账户策略' : row.symbol || '新合约'}插件</legend>
    <div className="grid gap-3 @sm:grid-cols-2">
      {mode === 'portfolio' && <label className="min-w-0 space-y-1"><span>合约代码</span>
        <input className={TEXT} value={row.symbol} placeholder="填写完整代码" onChange={e => change({ symbol: e.target.value })} /></label>}
      <div className="min-w-0 space-y-1"><div>插件</div>
        <Select ariaLabel="插件" value={row.plugin} className="w-full" options={choices}
          placeholder={choices.length ? '请选择' : '没有兼容插件'} onChange={plugin => change({ plugin })} /></div>
    </div>
    <div className="grid grid-cols-2 gap-3 @md:grid-cols-4">
      {number('max_order', '单笔上限')}
      {mode === 'strategy' ? number('max_position', '持仓上限') : <>{number('max_add', '最多增仓')}{number('max_reduce', '最多减仓')}</>}
    </div>
    <label className="block space-y-1"><span>插件参数</span>
      <textarea spellCheck={false} className={TEXT + ' block font-mono text-sm'} value={row.params} rows={2}
        onChange={e => change({ params: e.target.value })} /></label>
    {selected && <details><summary className="cursor-pointer">参数说明</summary>
      <pre className="max-h-48 overflow-auto bg-fill p-2 text-xs">{JSON.stringify(selected.params_schema, null, 2)}</pre></details>}
    <div className="flex items-center justify-between">
      <label className="flex items-center gap-2"><input type="checkbox" checked={row.paused}
        onChange={e => change({ paused: e.target.checked })} />暂停{mode === 'strategy' ? '账户策略' : '此合约'}</label>
      <button type="button" className={action} onClick={remove}>移除</button>
    </div>
  </fieldset>
}

export function AccountDecisionSettings({ accountId, account, onSaved, onSavingChange }: {
  accountId: number; account: Account; onSaved: () => void; onSavingChange?: (saving: boolean) => void
}) {
  const current = useRead(useCallback((signal: AbortSignal) => getResidents(accountId, signal, true), [accountId]),
    { queryKey: 'resident-settings:' + accountId, revision: account.updated_at })
  const [changes, setChanges] = useState<ReturnType<typeof initial> | null>(null)
  const [accepted, setAccepted] = useState<ResidentView['held']>(null)
  const draft = changes ?? initial(account)
  const mode = draft.mode
  const rows = draft[mode]
  const switching = mode !== (account.decision?.mode ?? 'portfolio')
  const update = (next: Draft[]) => {
    setChanges({ ...draft, [mode]: next })
    setAccepted(null)
  }
  const reset = () => { setChanges(null); setAccepted(null) }
  const view = current.data
  const held = view?.held ?? (switching ? null : view?.partial_held)
  let patch: AccountUpdatePayload | null = {}
  let problem = ''
  if (changes) {
    try {
      const decision = serialize(mode, rows)
      patch = { decision }
      if (switching) {
        patch.is_started = false
        if (mode === 'strategy') patch.portfolio_id = null
      }
      if (accepted && JSON.stringify(accepted) === JSON.stringify(held)) patch.accept_positions = accepted
    } catch (e) {
      patch = null
      problem = (e as Error).message
    }
  }
  return <div className="mx-auto max-w-[720px] space-y-6">
    <AccountConfigDialog accountId={accountId} title="交易模式" patch={patch} onReset={reset} onSavingChange={onSavingChange}
      onSaved={() => { reset(); onSaved(); void current.refresh() }}>
      <div className="space-y-2" data-setting="交易模式">
        <Segmented<Mode> radio ariaLabel="交易模式" options={[...modes]} value={mode}
          onChange={mode => { setChanges({ ...draft, mode }); setAccepted(null) }} />
        <p className="text-sm leading-6 text-ink-2">{mode === 'strategy'
          ? '一个插件管理整个账户，自行订阅行情和选择交易合约。持仓上限按每个合约多空合计计算。'
          : '组合决定基准仓。可为个别合约绑定常驻增强插件，其他合约仍按原算法调仓。'}</p>
        {switching && <p className="text-sm text-warn">保存将停用原插件并暂停账户{mode === 'strategy' && '，解除组合绑定'}。已有持仓将保留，核清委托和保护后才能切换。</p>}
      </div>
      <div data-setting="插件">
        <div className="flex items-center justify-between pb-2">
          <h4 className="font-medium">{mode === 'strategy' ? '独立策略' : '常驻增强'}</h4>
          {(mode === 'portfolio' || !rows.length) && <button type="button" className={action} onClick={() => update([...rows, {
            id: (rows.at(-1)?.id ?? -1) + 1, symbol: '', plugin: '', params: '{}', max_order: 1,
            max_position: mode === 'strategy' ? 1 : 0, max_add: mode === 'portfolio' ? 1 : 0, max_reduce: 0, paused: true,
          }])}>{mode === 'portfolio' ? '添加合约' : '选择策略'}</button>}
        </div>
        {view?.catalog_error && <p role="alert" className="text-sm text-warn">{view.catalog_error}</p>}
        {view?.catalog && !view.catalog.some(p => p.kind === (mode === 'strategy' ? 'strategy' : 'algorithm')) &&
          <p className="py-2 text-sm text-ink-3">未找到兼容的常驻插件。安装插件后刷新列表。</p>}
        {rows.map(row => <BindingEditor key={mode + row.id} row={row} mode={mode} catalog={view?.catalog}
          change={value => update(rows.map(r => r === row ? { ...r, ...value } : r))} remove={() => update(rows.filter(r => r !== row))} />)}
      </div>
      {problem && <p role="alert" className="text-sm text-warn">{problem}</p>}
      {changes && held && !!Object.keys(held).length && <div data-setting="持仓交接" className="space-y-1 text-sm">
        {view?.partial_held && <p className="text-warn">仅列出已核清的持仓。其他合约需核清后才能交接。</p>}
        {Object.entries(held).map(([symbol, [long, short]]) => <p key={symbol}>{symbol} · 多 {long} · 空 {short}</p>)}
        <label className="flex items-center gap-2"><input type="checkbox" checked={!!patch?.accept_positions}
          onChange={e => setAccepted(e.target.checked ? held : null)} />若变更交易归属，确认交接以上持仓</label>
      </div>}
    </AccountConfigDialog>
    <div className="space-y-2">
      <div className="flex items-center justify-between"><h4 className="font-medium">当前运行状态</h4>
        <button type="button" className={action} disabled={current.refreshing} onClick={() => void current.refresh()}>刷新</button></div>
      <ErrorNotice title="读取常驻实例失败" intent="read" error={current.error} onRetry={current.refresh} />
      {view && <ResidentStatus view={view} />}
    </div>
  </div>
}
