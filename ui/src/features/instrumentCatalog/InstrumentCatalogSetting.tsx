import { ChevronDown, Database, Search } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Row } from '@/features/account/editUi'
import { CatalogDownload, catalogButton } from './CatalogDownload'
import { contractKey, deleteCatalogEntry, getCatalogPage, type CatalogPage, type ContractSpec } from './catalogApi'
import { inputStyle } from './ProductPicker'

const kinds: Record<string, string> = { FUTURE: '期货', OPTION: '期权', COMBINE: '组合' }
const sources: Record<string, string> = { ctp: 'CTP', tq: '天勤' }

export function InstrumentCatalogSetting() {
  const [open, setOpen] = useState(false)
  return <Row label="期货合约资料" span>
    <button type="button" aria-haspopup="dialog" aria-expanded={open} onClick={() => setOpen(true)}
      className="inline-flex h-10 shrink-0 cursor-pointer items-center gap-2 rounded-[9px] border border-ink-3/30 bg-surface px-3 text-[14px] font-medium text-ink-1 transition-colors duration-150 hover:border-ink-3/50 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent motion-reduce:transition-none">
      <Database size={16} aria-hidden />管理合约资料
    </button>
    <InstrumentCatalogModal open={open} onClose={() => setOpen(false)} />
  </Row>
}

function InstrumentCatalogModal({ open, onClose }: { open: boolean; onClose: () => void }) {
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(1)
  const [data, setData] = useState<CatalogPage | null>(null)
  const [loading, setLoading] = useState(false)
  const [revision, setRevision] = useState(0)
  const [showDownload, setShowDownload] = useState(false)
  const [downloadMounted, setDownloadMounted] = useState(false)
  const [downloading, setDownloading] = useState(false)
  const [deleting, setDeleting] = useState(false)
  const [pending, setPending] = useState<ContractSpec | null>(null)
  const [message, setMessage] = useState('')
  const [loadError, setLoadError] = useState<unknown>(null)
  const [deleteError, setDeleteError] = useState<unknown>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  const downloadTrigger = useRef<HTMLButtonElement>(null)
  const cancelRef = useRef<HTMLButtonElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)

  useEffect(() => {
    if (!open) return
    const controller = new AbortController()
    setLoading(true)
    setLoadError(null)
    const timer = window.setTimeout(() => {
      void getCatalogPage(search.trim(), page, controller.signal).then(setData, cause => {
        if (!controller.signal.aborted) setLoadError(cause)
      }).finally(() => { if (!controller.signal.aborted) setLoading(false) })
    }, search ? 150 : 0)
    return () => { window.clearTimeout(timer); controller.abort() }
  }, [open, page, revision, search])

  useEffect(() => { if (pending) cancelRef.current?.focus() }, [pending])

  const currentPage = data?.page ?? 1
  const pages = data ? Math.max(1, Math.ceil(data.total / data.page_size)) : 1
  const refresh = () => setRevision(value => value + 1)
  const close = () => {
    setPending(null)
    setShowDownload(false)
    setDownloadMounted(false)
    setDeleteError(null)
    setMessage('')
    onClose()
  }
  const cancelDelete = () => {
    setPending(null)
    trigger.current?.focus()
  }
  const remove = async () => {
    if (!pending) return
    setDeleting(true)
    setDeleteError(null)
    try {
      const result = await deleteCatalogEntry(pending)
      setMessage(result.deleted ? `已删除 ${contractKey(pending)} 的本地资料` : `${contractKey(pending)} 已不在本地目录中`)
      setPending(null)
      searchRef.current?.focus()
      refresh()
    } catch (cause) { setDeleteError(cause) }
    finally { setDeleting(false) }
  }

  return <CenteredModal open={open} title="期货合约资料" widthClassName="w-[1040px]" onClose={close}
    closeDisabled={downloading || deleting} scrollBody={false}
    footer={<div className="space-y-2 border-t border-line px-[22px] py-3.5">
      {pending && <div className="flex flex-wrap items-center justify-between gap-2 rounded-md bg-warn-soft px-3 py-2 text-[13px]" onKeyDown={event => {
        if (event.key === 'Escape' && !deleting) { event.stopPropagation(); event.preventDefault(); cancelDelete() }
      }}>
        <p>删除 <span className="font-mono">{contractKey(pending)}</span> 的本地资料？下次查到时可重新保存。</p>
        <div className="flex gap-2">
          <button type="button" ref={cancelRef} className={catalogButton} disabled={deleting} onClick={cancelDelete}>取消</button>
          <button type="button" className={`${catalogButton} border-warn/55 text-warn`} disabled={deleting}
            onClick={() => void remove()}>{deleting ? '删除中…' : '确认删除'}</button>
        </div>
      </div>}
      {deleteError != null && <ErrorNotice title="删除合约资料失败" error={deleteError} intent="mutation" variant="compact" />}
      {message && <p role="status" className="text-[13px] text-ink-2">{message}</p>}
      <div className="flex flex-wrap items-center justify-between gap-2 text-[13px] text-ink-2">
        <span aria-live="polite">{data ? `共 ${data.total} 条` : loading ? '读取中…' : ''}</span>
        {pages > 1 && <div className="flex items-center gap-2 tabular-nums">
          <button type="button" className={catalogButton} disabled={loading || currentPage <= 1}
            onClick={() => setPage(currentPage - 1)}>上一页</button>
          <span>{currentPage} / {pages}</span>
          <button type="button" className={catalogButton} disabled={loading || currentPage >= pages}
            onClick={() => setPage(currentPage + 1)}>下一页</button>
        </div>}
      </div>
    </div>}>
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
    <div className="flex shrink-0 flex-wrap items-center gap-2 pb-3">
      <div className="relative min-w-40 flex-1">
        <Search size={15} aria-hidden className="pointer-events-none absolute top-2.5 left-3 text-ink-3" />
        <input ref={searchRef} type="search" aria-label="搜索合约资料" placeholder="搜索合约代码或品种，如 rb2701、螺纹钢"
          className={`${inputStyle} w-full pl-9`} value={search} maxLength={96}
          onChange={event => { setSearch(event.target.value); setPage(1); setPending(null) }} />
      </div>
      <button type="button" ref={downloadTrigger} aria-expanded={showDownload} aria-controls="catalog-download" className={catalogButton} disabled={downloading}
        onClick={() => { setDownloadMounted(true); setShowDownload(value => !value); setPending(null) }}>
        下载合约资料 <ChevronDown size={15} aria-hidden className={`transition-transform duration-200 motion-reduce:transition-none ${showDownload ? 'rotate-180' : ''}`} />
      </button>
    </div>
    <div id="catalog-download" inert={!showDownload} aria-hidden={!showDownload}
      className={`grid shrink-0 transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${showDownload ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
      <div className={`min-h-0 overflow-hidden ${showDownload ? '[&:has([data-product-suggestions])]:overflow-visible' : ''}`}>
        {downloadMounted && <CatalogDownload onBusy={setDownloading} onSaved={text => {
          setMessage(text); setShowDownload(false); refresh()
          window.requestAnimationFrame(() => downloadTrigger.current?.focus())
        }} />}
      </div>
    </div>
    {loadError != null && <ErrorNotice title="读取合约资料失败" error={loadError} intent="read" variant="compact" hasData={!!data} onRetry={refresh} />}
    <div className="min-h-36 flex-1 overflow-auto rounded-lg border border-line outline-none focus-visible:ring-1 focus-visible:ring-accent"
      role="region" aria-label="已保存的期货合约资料" aria-busy={loading} tabIndex={0}>
      <table className="w-full min-w-[650px] border-separate border-spacing-0 text-left text-[13px] tabular-nums">
        <thead className="sticky top-0 bg-surface text-ink-2 [&_th]:border-b [&_th]:border-line [&_th]:px-3 [&_th]:py-2 [&_th]:font-normal">
          <tr><th scope="col">合约</th><th scope="col">品种</th><th scope="col">类型</th><th scope="col" className="text-right">乘数</th>
            <th scope="col" className="text-right">最小价位</th><th scope="col">到期日</th><th scope="col">来源</th><th scope="col">操作</th></tr>
        </thead>
        <tbody className="[&_td]:border-b [&_td]:border-line [&_td]:px-3 [&_td]:py-2 [&_tr:last-child_td]:border-b-0">
          {data?.rows.map(row => <tr key={contractKey(row)} className="hover:bg-fill">
            <td className="font-mono whitespace-nowrap">{contractKey(row)}</td><td>{row.product_name || row.product_id || '—'}</td>
            <td>{kinds[row.kind] ?? row.kind}</td><td className="text-right">{row.multiplier}</td><td className="text-right">{row.tick}</td>
            <td className="whitespace-nowrap">{row.expiry ? `${row.expiry.slice(0, 4)}-${row.expiry.slice(4, 6)}-${row.expiry.slice(6, 8)}` : '—'}</td>
            <td>{sources[row.source] ?? row.source}</td><td>
              <button type="button" aria-label={`删除 ${contractKey(row)}`} disabled={deleting || downloading || loading}
                className="cursor-pointer rounded px-1 py-1 text-ink-2 hover:text-warn focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45"
                onClick={event => { trigger.current = event.currentTarget; setDeleteError(null); setShowDownload(false); setMessage(''); setPending(row) }}>删除</button>
            </td>
          </tr>)}
        </tbody>
      </table>
      {!data?.rows.length && loadError == null && <p className="sticky left-0 py-12 text-center text-[13px] text-ink-2">
        {loading ? '正在读取合约资料…' : search ? '没有匹配的合约' : '还没有合约资料，可按品种下载。'}
      </p>}
    </div>
    </div>
  </CenteredModal>
}
