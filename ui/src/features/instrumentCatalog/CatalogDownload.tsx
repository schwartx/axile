import { Download } from 'lucide-react'
import { useEffect, useState } from 'react'
import { ChoiceGroup } from '@/components/ui/ChoiceGroup'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Select } from '@/components/ui/Select'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { apiGet } from '@/lib/api/client'
import { useConnectionOperation } from '@/stores/connectionOperations'
import { useAccountConnection } from '@/stores/liveConnection'
import type { Account } from '@/types/api'
import { ProductPicker } from './ProductPicker'
import { downloadSpecs, getProducts, type Product } from './catalogApi'

export const catalogButton = 'inline-flex min-h-9 shrink-0 cursor-pointer items-center justify-center gap-1.5 rounded-[9px] border border-line bg-surface px-3 py-1.5 text-[13px] text-ink-1 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45'
const sources = [{ value: 'tq', label: '天勤' }, { value: 'ctp', label: 'CTP 账户' }] as const
type Source = typeof sources[number]['value']

export function CatalogDownload({ onSaved, onBusy }: { onSaved: (message: string) => void; onBusy: (busy: boolean) => void }) {
  const [source, setSource] = useState<Source>('tq')
  const [products, setProducts] = useState<Product[]>([])
  const [selected, setSelected] = useState<string[]>([])
  const [accounts, setAccounts] = useState<Account[] | null>(null)
  const [accountIds, setAccountIds] = useState<Partial<Record<Source, number>>>({})
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const [productError, setProductError] = useState<unknown>(null)
  const [productRetry, setProductRetry] = useState(0)

  useEffect(() => {
    const controller = new AbortController()
    setProductError(null)
    void getProducts(controller.signal).then(setProducts, cause => {
      if (!controller.signal.aborted) setProductError(cause)
    })
    return () => controller.abort()
  }, [productRetry])

  useEffect(() => {
    const controller = new AbortController()
    void apiGet<{ data: Account[] }>('/account/', controller.signal).then(({ data }) => {
      if (!controller.signal.aborted) setAccounts(data)
    }, cause => { if (!controller.signal.aborted) setError(cause) })
    return () => controller.abort()
  }, [])

  const available = (accounts ?? []).filter(account => account.trade_channel === source && account.id !== null)
  const accountId = accountIds[source] ?? (available.length === 1 ? available[0].id : null)
  const accountLabel = source === 'ctp' ? 'CTP 账户' : '天勤账户'

  const connectionAccount = source === 'ctp' ? accountId : null
  const connection = useAccountConnection(connectionAccount ?? -1)
  const connectionBusy = useConnectionOperation(connectionAccount ?? -1).pending !== null
  const ready = connection.status === 'ready' && connection.worker_alive !== false && !connectionBusy

  const download = async () => {
    if (busy || !selected.length || accountId === null || (source === 'ctp' && !ready)) return
    setBusy(true)
    onBusy(true)
    setError(null)
    try {
      const result = await downloadSpecs({ source, account_id: accountId, products: selected })
      onSaved(`下载完成 · 新增 ${result.added} 条 · 更新 ${result.updated} 条${result.kept ? ` · 保留柜台资料 ${result.kept} 条` : ''}${result.missing.length ? ` · 未取得 ${result.missing.join('、')}` : ''}`)
    } catch (cause) {
      setError(cause)
    } finally { setBusy(false); onBusy(false) }
  }

  return <form className="shrink-0 space-y-3 border-t border-line py-3" onSubmit={event => { event.preventDefault(); void download() }}>
    <div className="flex flex-wrap items-center gap-2">
      <ChoiceGroup ariaLabel="资料来源" variant="compact" value={source} options={[...sources]} disabled={busy}
      onChange={value => { setSource(value); setError(null) }} />
      <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
          <Select ariaLabel={accountLabel} value={accountId} disabled={busy || !available.length}
            className="w-44 max-w-full justify-between px-3 py-2 text-[13px]"
            options={available.map(account => ({ value: account.id, label: account.name }))}
            placeholder={!accounts ? '读取账户…' : available.length ? '选择账户' : `没有${accountLabel}`}
            onChange={value => {
              if (value === null) return
              setAccountIds(previous => ({ ...previous, [source]: value })); setError(null)
            }} />
          {connectionAccount !== null && <fieldset className="min-w-0" disabled={busy}>
            <AccountConnectionStatus accountId={connectionAccount} />
          </fieldset>}
      </div>
    </div>
    <ProductPicker products={products} selected={selected} onChange={setSelected} disabled={busy || !products.length}
      action={<div className="ml-auto flex min-h-9 flex-wrap items-center justify-end gap-2">
        {connectionAccount !== null && !ready && !connectionBusy && connection.status !== 'connecting' && connection.status !== 'recovering' &&
          <span className="text-[12px] text-ink-2">{connection.status === 'unknown' ? '等待连接状态' : '请先连接账户'}</span>}
        <button type="submit" className={`${catalogButton} min-w-32 border-accent bg-accent-soft`}
          disabled={busy || !selected.length || accountId === null || (source === 'ctp' && !ready)}>
          <Download size={15} aria-hidden />{busy ? '下载中…' : selected.length ? `下载 ${selected.length} 个品种` : '下载所选品种'}
        </button>
      </div>} />
    {productError != null && <ErrorNotice title="品种列表读取失败" intent="read" error={productError} variant="compact" onRetry={() => setProductRetry(value => value + 1)} />}
    {error != null && <ErrorNotice title="操作失败" intent="mutation" error={error} variant="compact" />}
  </form>
}
