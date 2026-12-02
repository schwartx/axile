import { Download } from 'lucide-react'
import { useEffect, useState, type ReactNode } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { OverflowText } from '@/components/ui/OverflowText'
import { Select } from '@/components/ui/Select'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { apiGet } from '@/lib/api/client'
import { useConnectionOperation } from '@/stores/connectionOperations'
import { useAccountConnection } from '@/stores/liveConnection'
import type { Account } from '@/types/api'
import { ProductPicker } from './ProductPicker'
import { downloadSpecs, getProducts, type Product } from './catalogApi'

export const catalogButton = 'inline-flex min-h-9 shrink-0 cursor-pointer items-center justify-center gap-1.5 rounded-[9px] border border-line bg-surface px-3 py-1.5 text-[13px] text-ink-1 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45'
const sources = [{ value: 'tq', label: '天勤' }, { value: 'ctp', label: 'CTP' }] as const

export function CatalogDownload({ open, load, toggle, browseSearch, onSaved, onBusy }: {
  open: boolean; load: boolean; toggle: ReactNode; browseSearch: ReactNode
  onSaved: (message: string) => void; onBusy: (busy: boolean) => void
}) {
  const [products, setProducts] = useState<Product[]>([])
  const [selected, setSelected] = useState<string[]>([])
  const [accounts, setAccounts] = useState<Account[] | null>(null)
  const [selectedAccountId, setSelectedAccountId] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const [productError, setProductError] = useState<unknown>(null)
  const [productRetry, setProductRetry] = useState(0)

  useEffect(() => {
    if (!load) return
    const controller = new AbortController()
    setProductError(null)
    void getProducts(controller.signal).then(setProducts, cause => {
      if (!controller.signal.aborted) setProductError(cause)
    })
    return () => controller.abort()
  }, [load, productRetry])

  useEffect(() => {
    if (!load) return
    const controller = new AbortController()
    void apiGet<{ data: Account[] }>('/account/', controller.signal).then(({ data }) => {
      if (!controller.signal.aborted) setAccounts(data)
    }, cause => { if (!controller.signal.aborted) setError(cause) })
    return () => controller.abort()
  }, [load])

  const options = sources.flatMap(({ value: source, label: groupLabel }) => (accounts ?? []).flatMap(account =>
    account.id !== null && account.trade_channel === source ? [{ value: account.id, label: account.name, source, groupLabel }] : []))
  const account = options.find(option => option.value === selectedAccountId) ?? (options.length === 1 ? options[0] : undefined)
  const missingSources = sources.filter(({ value }) => !options.some(option => option.source === value))

  const connectionAccount = account?.source === 'ctp' ? account.value : null
  const connection = useAccountConnection(connectionAccount ?? -1)
  const connectionBusy = useConnectionOperation(connectionAccount ?? -1).pending !== null
  const ready = connection.status === 'ready' && connection.worker_alive !== false && !connectionBusy
  const canDownload = !!account && selected.length > 0 && !busy && (connectionAccount === null || ready)

  const download = async () => {
    if (!account || !canDownload) return
    setBusy(true)
    onBusy(true)
    setError(null)
    try {
      const result = await downloadSpecs({ source: account.source, account_id: account.value, products: selected })
      onSaved(`下载完成 · 新增 ${result.added} 条 · 更新 ${result.updated} 条${result.kept ? ` · 保留柜台资料 ${result.kept} 条` : ''}${result.missing.length ? ` · 未取得 ${result.missing.join('、')}` : ''}`)
    } catch (cause) {
      setError(cause)
    } finally { setBusy(false); onBusy(false) }
  }

  return <form className="@container shrink-0 space-y-2 pb-3" onSubmit={event => { event.preventDefault(); if (open) void download() }}>
    <div className="flex flex-wrap items-center gap-2">
      <div className={`min-w-40 basis-80 motion-safe:@min-[56rem]:transition-[flex-grow] motion-safe:@min-[56rem]:duration-[180ms] ease-[cubic-bezier(0.4,0,0.2,1)] ${open ? 'grow' : 'grow-0'}`}>
        {open ? <ProductPicker products={products} selected={selected} onChange={setSelected} disabled={busy || !products.length} /> : browseSearch}
      </div>
      {toggle}
      <div inert={!open} className={`ml-auto flex max-w-full flex-wrap items-center justify-end gap-2 motion-safe:transition-opacity ${open ? 'opacity-100 motion-safe:delay-[40ms] motion-safe:duration-[140ms]' : 'hidden opacity-0 motion-safe:duration-[120ms] @min-[56rem]:flex'}`}>
        <div className="flex min-h-9 w-72 max-w-full items-center rounded-[9px] border border-line bg-surface">
          <Select<number | null> ariaLabel={account ? `下载账户，${account.label}，${account.groupLabel}` : '下载账户'}
            appearance="inline" value={account?.value ?? null} disabled={busy || !options.length} options={options}
            className="min-w-0 flex-1 self-stretch gap-1 px-2 py-1.5 text-[13px]"
            placeholder={!accounts ? '读取账户…' : options.length ? '选择下载账户' : '没有下载账户'}
            selectedValue={account && <span className="flex min-w-0 items-center gap-1.5">
              <OverflowText text={account.label} /><span className="shrink-0 text-ink-2">· {account.groupLabel}</span>
            </span>}
            menuHeader={missingSources.length > 0 && <p className="px-3 pt-2 text-[12px] text-ink-3">
              {missingSources.map(({ label }) => label).join('、')}暂无账户
            </p>}
            onChange={value => { setSelectedAccountId(value); setError(null) }} />
          {connectionAccount !== null && <fieldset className="min-w-0 shrink-0 basis-[8.5rem] border-l border-line px-1" disabled={busy}>
            <AccountConnectionStatus key={connectionAccount} accountId={connectionAccount} />
          </fieldset>}
        </div>
        <button type="submit" className={`${catalogButton} w-32 border-accent bg-accent-soft`}
          disabled={!canDownload}>
          <Download size={15} aria-hidden />{busy ? '下载中…' : selected.length ? `下载 ${selected.length} 个品种` : '下载所选品种'}
        </button>
      </div>
    </div>
    {open && productError != null && <ErrorNotice title="品种列表读取失败" intent="read" error={productError} variant="compact" onRetry={() => setProductRetry(value => value + 1)} />}
    {open && error != null && <ErrorNotice title="操作失败" intent="mutation" error={error} variant="compact" />}
  </form>
}
