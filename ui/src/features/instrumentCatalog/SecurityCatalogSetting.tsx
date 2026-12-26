import { BookOpen, Download } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Select } from '@/components/ui/Select'
import { AdvancedSettingRow, advancedButton } from '@/features/init/AdvancedSettingRow'
import { apiGet, apiSend } from '@/lib/api/client'
import { useDomainStore } from '@/stores/domain'
import { catalogButton } from './CatalogDownload'
import { inputStyle } from './ProductPicker'
import { securitiesChanged, securitiesPath, type Security } from './useSecurityNames'

interface Page { sources: number[]; rows: Security[]; total: number; page: number; page_size: number }
const categories: Record<number, string> = { 1: '股票', 2: '基金', 8: '可转债' }

export function SecurityCatalogSetting() {
  const [open, setOpen] = useState(false)
  return <AdvancedSettingRow label="证券基础资料">
    <button type="button" aria-haspopup="dialog" aria-expanded={open} className={advancedButton} onClick={() => setOpen(true)}>
      <BookOpen size={15} aria-hidden />管理证券资料
    </button>
    {open && <SecurityCatalog onClose={() => setOpen(false)} />}
  </AdvancedSettingRow>
}

function SecurityCatalog({ onClose }: { onClose: () => void }) {
  const accounts = useDomainStore(s => s.accounts)
  const [sources, setSources] = useState<number[]>([])
  const options = (accounts ?? []).filter(a => sources.includes(a.account_id)).map(a => ({ value: a.account_id, label: a.name }))
  const [source, setSource] = useState<number | null>(null)
  const account = options.find(o => o.value === source) ?? (options.length === 1 ? options[0] : undefined)
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(1)
  const [revision, setRevision] = useState(0)
  const [data, setData] = useState<Page>()
  const [loadError, setLoadError] = useState<unknown>()
  const [error, setError] = useState<unknown>()
  const [pending, setPending] = useState<Security>()
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState('')
  const cancel = useRef<HTMLButtonElement>(null)
  const query = search.trim()
  const pages = data ? Math.max(1, Math.ceil(data.total / data.page_size)) : 1
  const current = data?.page ?? 1

  useEffect(() => {
    const controller = new AbortController()
    setLoadError(null)
    setData(undefined)
    const params = new URLSearchParams({ search: query, page: String(page) })
    const timer = window.setTimeout(() => {
      void apiGet<Page>(securitiesPath + '?' + params, controller.signal).then(result => {
        if (controller.signal.aborted) return
        setData(result)
        setSources(result.sources)
      }, cause => { if (!controller.signal.aborted) setLoadError(cause) })
    }, query ? 150 : 0)
    return () => { window.clearTimeout(timer); controller.abort() }
  }, [query, page, revision])

  useEffect(() => { if (pending) cancel.current?.focus() }, [pending])

  const save = async () => {
    if (busy || (!pending && !account)) return
    setBusy(true)
    setError(null)
    setMessage('')
    try {
      if (pending) {
        await apiSend('DELETE', securitiesPath + '/' + encodeURIComponent(pending.symbol))
        setMessage('已删除 ' + pending.symbol + ' 的资料')
        setPending(undefined)
        setPage(data?.rows.length === 1 ? Math.max(1, current - 1) : current)
      } else {
        const result = await apiSend<{ count: number }>('POST', securitiesPath + '/download', { account_id: account?.value })
        setMessage('已更新 ' + result.count + ' 条证券资料')
        setPage(1)
        setSearch('')
      }
      window.dispatchEvent(new Event(securitiesChanged))
      setRevision(r => r + 1)
    } catch (cause) { setError(cause) } finally { setBusy(false) }
  }

  return <CenteredModal open title="证券基础资料" widthClassName="w-[880px]" onClose={onClose} closeDisabled={busy}
    subtitle="所有 A 股账户共享。仅从掘金下载静态资料，不保存交易日数据。"
    footer={<div className="flex flex-wrap items-center gap-2 border-t border-line px-[22px] py-3 text-[13px] text-ink-2">
      {pending ? <>
        <span className="flex-1">从所有账户的共享资料中删除 {pending.symbol} {pending.sec_name}？</span>
        <button type="button" className={catalogButton} ref={cancel} disabled={busy} onClick={() => { setPending(undefined); setError(null) }}>取消</button>
        <button type="button" className={catalogButton} disabled={busy} onClick={save}>{busy ? '删除中…' : '确认删除'}</button>
      </> : <>
        <span className="flex-1" role="status">{message}</span>
        {data && <span>共 {data.total} 条 · {current} / {pages} 页</span>}
        <button type="button" className={catalogButton} disabled={busy || current <= 1} onClick={() => setPage(current - 1)}>上一页</button>
        <button type="button" className={catalogButton} disabled={busy || current >= pages} onClick={() => setPage(current + 1)}>下一页</button>
      </>}
    </div>}>
    <div className="flex flex-wrap items-center gap-2 pb-3">
      <input className={inputStyle + ' flex-1'} aria-label="搜索证券代码或名称" placeholder="搜索证券代码或名称" type="search"
        value={search} disabled={busy || !!pending} onChange={e => { setSearch(e.target.value); setPage(1); setMessage('') }} />
      <Select<number | null> ariaLabel="掘金行情账户" options={options} value={account?.value ?? null}
        placeholder={options.length ? '选择掘金行情账户' : '暂无掘金行情账户'} className="min-h-9 w-48 text-[13px]"
        disabled={busy || !!pending || !options.length} onChange={v => { setSource(v); setError(null) }} />
      <button type="button" className={catalogButton} disabled={busy || !!pending || !account} onClick={save}>
        <Download size={15} aria-hidden />{busy && !pending ? '下载中…' : '下载更新'}
      </button>
    </div>
    {error != null && <ErrorNotice title={pending ? '删除失败' : '下载失败'} error={error} intent="mutation" variant="compact" />}
    {loadError != null ? <ErrorNotice title="读取证券资料失败" error={loadError} intent="read" variant="compact" onRetry={() => setRevision(r => r + 1)} />
      : !data?.rows.length ? <p className="py-12 text-center text-[13px] text-ink-3">
        {!data ? '正在读取…' : query ? '没有匹配的证券' : '暂无证券资料，请使用配置了掘金行情的账户下载。'}
      </p> : <div className="quiet-scrollbar max-h-[48dvh] overflow-auto">
        <table className="w-full whitespace-nowrap text-start text-[13px] tabular-nums text-ink-1">
          <thead className="sticky top-0 bg-dialog text-ink-3"><tr>
            {['证券代码', '名称', '类别', '板块代码', '最小价位', '交易制度', '操作'].map(label =>
              <th key={label} className="px-2 py-2 text-start font-medium">{label}</th>)}
          </tr></thead>
          <tbody>{data.rows.map(row => <tr key={row.symbol} className="border-t border-line hover:bg-fill">
            <td className="px-2">{row.symbol}</td><td className="px-2">{row.sec_name}</td>
            <td className="px-2">{categories[row.sec_type1]}</td><td className="px-2">{row.board}</td>
            <td className="px-2">{row.price_tick}</td><td className="px-2">T+{row.trade_n}</td>
            <td className="px-2"><button type="button" className="cursor-pointer py-2 text-ink-2 hover:text-ink-1 disabled:opacity-45"
              aria-label={'删除 ' + row.symbol} disabled={busy || !!pending} onClick={() => { setPending(row); setError(null) }}>删除</button></td>
          </tr>)}</tbody>
        </table>
      </div>}
  </CenteredModal>
}
