import { ChevronDown, Download, Pencil } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { ApiError, apiGet, apiSend } from '@/lib/api/client'
import { useDomainStore } from '@/stores/domain'
import { SignalAccountPicker } from './SignalAccountPicker'
import { preferredSignalAccount } from './signalAccountSources'

const path = '/instrument-catalog/product-rules'
const rates = { long: '多头保证金', short: '空头保证金', open: '开仓手续费', close: '平仓手续费', close_today: '平今手续费' }
const fields = ['volume_multiple', 'tick', ...Object.keys(rates).flatMap(key => [key + '_ratio', key + '_per_lot'])]
interface Rule { source: string; sample: string | null; updated: string; values: Record<string, number> }
interface Product { code: string; name: string }
const percent = new Intl.NumberFormat('zh-CN', { style: 'percent', maximumSignificantDigits: 12 })
const amount = new Intl.NumberFormat('zh-CN', { maximumSignificantDigits: 12 })

function rateText(ratio: number, perLot: number) {
  if (!perLot) return ratio ? percent.format(ratio) : '0'
  const fixed = amount.format(perLot) + ' 元/手'
  return ratio ? percent.format(ratio) + ' + ' + fixed : fixed
}

export function ProductRules() {
  const [open, setOpen] = useState(false)
  return <>
    <button type="button" className={catalogButton} onClick={() => setOpen(true)}>管理品种参数</button>
    {open && <RulesDialog close={() => setOpen(false)} />}
  </>
}
function RulesDialog({ close }: { close: () => void }) {
  const [products, setProducts] = useState<Product[]>([])
  const [rules, setRules] = useState<Record<string, Rule>>({})
  const [code, setCode] = useState('')
  const [account, setAccount] = useState<number | null>(null)
  const [draft, setDraft] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const cancelRequested = useRef(false)
  const [stopping, setStopping] = useState(false)
  const [progress, setProgress] = useState<{ name: string; done: number; total: number } | null>(null)
  const [status, setStatus] = useState('')
  const [errors, setErrors] = useState<string[]>([])
  const [editing, setEditing] = useState(false)
  const [downloadingPanel, setDownloadingPanel] = useState(false)
  const [loadError, setLoadError] = useState<unknown>(null)
  const accounts = useDomainStore(state => state.accounts)
  useEffect(() => {
    if (downloadingPanel && accounts && account === null) setAccount(preferredSignalAccount('ctp'))
  }, [downloadingPanel, accounts, account])
  const [retry, setRetry] = useState(0)
  useEffect(() => {
    setLoadError(null)
    const controller = new AbortController()
    Promise.all([apiGet<Product[]>('/instrument-catalog/products', controller.signal), apiGet<Record<string, Rule>>(path, controller.signal)])
      .then(([items, saved]) => {
        setProducts(items)
        setRules(Object.fromEntries(Object.entries(saved).map(([key, value]) => [key.split('.')[1]!.toLowerCase(), value])))
        setDownloadingPanel(Object.keys(saved).length === 0)
      }).catch(e => { if (!controller.signal.aborted) setLoadError(e) })
    return () => controller.abort()
  }, [retry])
  const current = rules[code]
  const value = (key: string) => draft[key] ?? String(current?.values[key] ?? '')
  const complete = fields.every(key => value(key).trim() && Number.isFinite(Number(value(key))))
  const missing = products.filter(product => !rules[product.code])
  async function download(batch: Product[]) {
    setBusy(true)
    setErrors([])
    setDraft({})
    cancelRequested.current = false
    setStopping(false)
    let count = 0
    let processed = 0
    for (const [i, product] of batch.entries()) {
      if (cancelRequested.current) break
      setProgress({ name: product.name, done: i, total: batch.length })
      try {
        const rule = await apiSend<Rule>('POST', `${path}/${product.code}/download?account_id=${account}`)
        setRules(old => ({ ...old, [product.code]: rule }))
        count++
      } catch (error) { setErrors(old => [...old, product.name + ' · ' + String(error)]) }
      processed++
    }
    setBusy(false)
    setProgress(null)
    const result = processed < batch.length ? `已取消 · 剩余 ${batch.length - processed} 个未下载` : '下载完成'
    setStatus(`${result} · 已更新 ${count} 个品种${count < processed ? ` · 失败 ${processed - count} 个` : ''}`)
  }
  async function save() {
    setBusy(true)
    setErrors([])
    try {
      const rule = await apiSend<Rule>('PUT', path + '/' + code, Object.fromEntries(fields.map(key => [key, Number(value(key))])))
      setRules(old => ({ ...old, [code]: rule }))
      setDraft({})
      setStatus('已保存品种参数')
      setEditing(false)
    } catch (error) { setErrors([String(error)]) } finally { setBusy(false) }
  }
  const ready = products.length > 0 && !loadError
  const dirty = Object.keys(draft).some(key => value(key) !== String(current?.values[key] ?? ''))
  function cancelEdit() {
    setEditing(false)
    setDraft({})
  }
  function numberField(key: string, label: string) {
    if (!editing) return <span className="num tabular-nums">{value(key)}</span>
    const raw = value(key)
    const parsed = raw.trim() ? Number(raw) : NaN
    const step = key.endsWith('_ratio') ? 0.00001 : key === 'volume_multiple' ? 1 : 0.01
    return <div className="flex justify-end"><StepperNumberInput size="sm" decimal selectOnFocus min={0}
      ariaLabel={label} step={step} value={raw} displayValue={Number.isFinite(parsed) ? parsed : undefined} disabled={busy} stepButtonTabIndex={-1}
      onChange={next => setDraft({ ...draft, [key]: next })} /></div>
  }
  const footer = ready && !progress && <div className="flex flex-wrap items-center justify-between gap-2 border-t border-line px-5 py-3 text-[13px]">
    <span role="status" className="text-ink-2">{status || (dirty ? '有未保存的修改' : `已配置 ${Object.keys(rules).length} / ${products.length} 个品种`)}</span>
    {editing ? <div className="flex gap-2">
      <button type="button" className={catalogButton} disabled={busy} onClick={cancelEdit}>取消</button>
      <button type="button" className="min-h-9 rounded-[9px] bg-accent-solid px-4 font-medium text-on-accent disabled:opacity-45"
        disabled={busy || !complete || !dirty} onClick={() => void save()}>保存品种参数</button>
    </div> : null}
  </div>
  return <CenteredModal open title="期货品种模拟参数" widthClassName="w-[960px]" closeDisabled={busy} onClose={close}
    subtitle="所有期货信号账户共用" footer={footer}>
    {loadError ? <ErrorNotice title={loadError instanceof ApiError && loadError.status === 404 ? '当前服务未提供品种参数接口' : '品种参数加载失败'}
      intent="read" error={loadError} onRetry={() => setRetry(n => n + 1)} /> :
      !ready ? <p role="status" className="py-6 text-sm text-ink-2">正在读取品种目录…</p> :
      <div className="space-y-4 pb-3 text-[13px]">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="font-semibold">{editing ? products.find(p => p.code === code)?.name + ' · ' + code : '全部品种'}</h3>
          <button type="button" className={catalogButton} disabled={busy || editing} aria-expanded={downloadingPanel}
            onClick={() => setDownloadingPanel(v => !v)}><Download size={14} />批量下载<ChevronDown size={14}
              className={`transition-transform motion-reduce:transition-none ${downloadingPanel ? 'rotate-180' : ''}`} /></button>
        </div>
        <div className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${downloadingPanel ? 'grid-rows-[1fr]' : 'grid-rows-[0fr] !mt-0'}`} inert={!downloadingPanel}>
          <div className="min-h-0 overflow-hidden"><div className="space-y-3 rounded-lg bg-fill p-3">
            <p className="text-ink-2">按品种下载到期最晚的在市合约。全量更新会覆盖已有参数，包括手工修改。</p>
            <fieldset disabled={busy} className="flex flex-wrap items-center justify-between gap-2">
              <SignalAccountPicker broker_type="ctp" label="下载来源" accountId={account} onChange={setAccount} showConnection />
              {!progress && <div className="flex flex-wrap gap-2">
                <button type="button" className={catalogButton} disabled={!account || !missing.length} onClick={() => void download(missing)}>
                  补齐缺失 {missing.length} 个品种
                </button>
                <button type="button" className={catalogButton} disabled={!account} onClick={() => void download(products)}>
                  更新全部 {products.length} 个品种
                </button>
              </div>}
            </fieldset>
            {progress && <div className="space-y-1.5 text-xs text-ink-2">
              <div className="flex items-center gap-3">
                <div role="status" className="flex flex-1 flex-wrap justify-between gap-x-2 tabular-nums">
                  <span>{stopping ? '正在结束当前查询' : '正在下载'} · {progress.name}</span>
                  <span>已处理 {progress.done} / {progress.total} 个品种</span>
                </div>
                <button type="button" className={catalogButton} disabled={stopping}
                  onClick={() => { cancelRequested.current = true; setStopping(true) }}>取消下载</button>
              </div>
              <StatementProgress label="品种参数下载进度" done={progress.done} total={progress.total} />
            </div>}
          </div></div>
        </div>
        {!editing ? <div className="max-h-[48dvh] overflow-auto rounded-md border border-line">
          <table className="w-full whitespace-nowrap text-right tabular-nums">
            <thead className="sticky top-0 z-10 bg-surface text-xs text-ink-2">
              <tr>{['品种', '取样合约', '合约乘数', '最小变动价位', ...Object.values(rates), '来源'].map((name, index) =>
                <th key={name} className={`px-3 py-2 font-medium ${index === 0 ? 'sticky left-0 bg-surface text-left' : ''}`}>{name}</th>)}</tr>
            </thead>
            <tbody>{products.map(product => {
              const rule = rules[product.code]
              return <tr key={product.code} className="border-t border-line">
                <th scope="row" className="sticky left-0 bg-surface px-3 py-2 text-left font-medium">
                  <button type="button" disabled={busy} aria-label={`编辑${product.name}参数`}
                    className="inline-flex w-full cursor-pointer items-center gap-1.5 rounded text-left hover:text-accent focus-visible:outline-accent disabled:opacity-45"
                    onClick={() => { setCode(product.code); setEditing(true); setDownloadingPanel(false); setStatus('') }}>
                    {product.name}<span className="text-xs text-ink-3">{product.code}</span><Pencil size={12} aria-hidden className="ml-auto text-ink-3" />
                  </button>
                </th>
                {rule ? <>
                  <td className="px-3">{rule.sample ?? '—'}</td>
                  <td className="px-3">{rule.values.volume_multiple}</td><td className="px-3">{rule.values.tick}</td>
                  {Object.keys(rates).map(k => <td key={k} className="px-3">{rateText(rule.values[k + '_ratio'], rule.values[k + '_per_lot'])}</td>)}
                  <td className="px-3 text-ink-2">{rule.source}</td>
                </> : <td colSpan={9} className="px-3 text-left text-ink-3">待配置</td>}
              </tr>
            })}</tbody>
          </table>
        </div> : <>
          {current && <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-ink-2">
            <span>来源 · {current.source}</span>{current.sample && <span>取样合约 · {current.sample}</span>}
            <span>更新 · {new Date(current.updated).toLocaleString('zh-CN', { hour12: false })}</span>
          </div>}
          <div className="grid grid-cols-2 gap-4 border-y border-line py-3">{Object.entries({volume_multiple: '合约乘数', tick: '最小变动价位'}).map(([key, label]) =>
            <div key={key} className="flex flex-wrap items-center justify-between gap-2"><span className="text-ink-2">{label}</span>{numberField(key, label)}</div>)}</div>
          <div className="overflow-x-auto"><table className={`w-full table-fixed text-right ${editing ? 'min-w-[460px]' : ''}`}><thead className="text-xs text-ink-2"><tr>
            <th className="pb-2 text-left font-medium">项目</th><th className="pb-2 font-medium">金额比例（1 = 100%）</th><th className="pb-2 font-medium">元 / 手</th>
          </tr></thead><tbody>{Object.entries(rates).map(([key, label]) =>
            <tr key={key} className="border-t border-line"><th scope="row" className="py-2 text-left font-medium">{label}</th>
              <td className="py-1 pl-2">{numberField(key + '_ratio', label + '金额比例')}</td>
              <td className="py-1 pl-2">{numberField(key + '_per_lot', label + '元/手')}</td></tr>)}</tbody></table></div>
        </>}
        {errors.length > 0 && <details open={errors.length === 1} className="text-warn"><summary>操作失败 · {errors.length} 项</summary>
          {errors.map((e,i) => <p key={i} className="mt-1">{e}</p>)}</details>}
      </div>}
  </CenteredModal>
}
