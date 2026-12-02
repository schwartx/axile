import { ChevronDown, Database, Search } from 'lucide-react'
import { useEffect, useId, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Row } from '@/features/account/editUi'
import { useRemountFade } from '@/lib/viewTransition'
import { CatalogDownload, catalogButton } from './CatalogDownload'
import { contractKey, deleteCatalogEntry, getCatalogPage, type CatalogPage, type ContractSpec } from './catalogApi'
import { inputStyle } from './ProductPicker'

const kinds: Record<string, string> = { OPTION: '期权', COMBINE: '组合' }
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
  const detailId = useId()
  const [search, setSearch] = useState('')
  const [resultSearch, setResultSearch] = useState('')
  const [browseProduct, setBrowseProduct] = useState<string | null>(null)
  const [searchProduct, setSearchProduct] = useState<string | null>(null)
  const [browsePage, setBrowsePage] = useState(1)
  const [searchPage, setSearchPage] = useState(1)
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
  const tableRef = useRef<HTMLDivElement>(null)
  const downloadTrigger = useRef<HTMLButtonElement>(null)
  const cancelRef = useRef<HTMLButtonElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const query = search.trim()
  const page = query ? searchPage : browsePage

  useEffect(() => {
    if (!open) return
    const controller = new AbortController()
    setLoading(true)
    setLoadError(null)
    const timer = window.setTimeout(() => {
      void getCatalogPage(query, page, controller.signal).then(result => {
        if (controller.signal.aborted) return
        setData(result)
        setResultSearch(query)
      }, cause => {
        if (!controller.signal.aborted) setLoadError(cause)
      }).finally(() => { if (!controller.signal.aborted) setLoading(false) })
    }, query ? 150 : 0)
    return () => { window.clearTimeout(timer); controller.abort() }
  }, [open, page, revision, query])

  useEffect(() => { if (pending) cancelRef.current?.focus() }, [pending])

  const currentPage = data?.page ?? 1
  const pages = data ? Math.max(1, Math.ceil(data.group_total / data.page_size)) : 1
  const groups = new Map<string, ContractSpec[]>()
  for (const row of data?.rows ?? []) {
    const key = `${row.exchange}.${row.product_code}`
    const contracts = groups.get(key)
    if (contracts) contracts.push(row)
    else groups.set(key, [row])
  }
  const preferredProduct = resultSearch ? searchProduct : browseProduct
  const activeKey = preferredProduct && groups.has(preferredProduct) ? preferredProduct : groups.keys().next().value
  const activeRows = activeKey ? groups.get(activeKey) ?? [] : []
  const activeProduct = activeRows[0]
  const hasMixedMultipliers = activeRows.some(row => row.multiplier !== activeProduct.multiplier)
  const hasMixedTicks = activeRows.some(row => row.tick !== activeProduct.tick)
  const detailFade = useRemountFade(activeKey)
  const selectPage = resultSearch ? setSearchPage : setBrowsePage
  const waitingForPage = loading || resultSearch !== query
  useEffect(() => { if (tableRef.current) tableRef.current.scrollTop = 0 }, [activeKey, currentPage, resultSearch])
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
        <span aria-live="polite">{data ? `共 ${data.group_total} 个品种 · ${data.total} 个合约` : loading ? '读取中…' : ''}</span>
        {pages > 1 && <div className="flex items-center gap-2 tabular-nums">
          <button type="button" className={catalogButton} disabled={waitingForPage || currentPage <= 1}
            onClick={() => selectPage(currentPage - 1)}>上一页</button>
          <span>{currentPage} / {pages}</span>
          <button type="button" className={catalogButton} disabled={waitingForPage || currentPage >= pages}
            onClick={() => selectPage(currentPage + 1)}>下一页</button>
        </div>}
      </div>
    </div>}>
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
    <div className="flex shrink-0 flex-wrap items-center gap-2 pb-3">
      <div className="relative min-w-40 flex-1">
        <Search size={15} aria-hidden className="pointer-events-none absolute top-2.5 left-3 text-ink-3" />
        <input ref={searchRef} type="search" aria-label="搜索合约资料" placeholder="搜索合约代码或品种，如 rb2701、螺纹钢"
          className={`${inputStyle} w-full pl-9`} value={search} maxLength={96}
          onChange={event => { setSearch(event.target.value); setSearchPage(1); setPending(null); setSearchProduct(null) }} />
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
    <div className="grid h-[clamp(18rem,54vh,32rem)] shrink-0 grid-rows-[auto_minmax(0,1fr)] overflow-hidden rounded-lg border border-line lg:grid-cols-[220px_minmax(0,1fr)] lg:grid-rows-1"
      aria-busy={waitingForPage}>
      <section aria-label="品种总览" className="flex max-h-36 min-h-0 min-w-0 flex-col border-b border-line lg:max-h-none lg:border-r lg:border-b-0">
        <h3 className="flex min-h-10 shrink-0 items-center border-b border-line px-3 text-[13px] font-medium text-ink-2">品种</h3>
        <ul className="min-h-0 flex-1 space-y-0.5 overflow-y-auto p-1.5">
          {Array.from(groups, ([key, rows]) => {
            const { product_name: name, product_code: code } = rows[0]
            return <li key={key}>
              <button type="button" aria-pressed={activeKey === key} aria-controls={detailId}
                onClick={() => (resultSearch ? setSearchProduct : setBrowseProduct)(key)}
                className="flex w-full cursor-pointer items-center gap-1.5 rounded px-2 py-2 text-left text-[13px] text-ink-2 transition-colors hover:bg-fill focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent aria-pressed:bg-accent-soft aria-pressed:text-ink-1 motion-reduce:transition-none">
                <span className="min-w-0 truncate font-medium">{name || code}</span>
                {name && name !== code && <span className="shrink-0 font-mono text-ink-2">{code}</span>}
                <span className="ml-auto shrink-0 pl-1 text-[12px] text-ink-2">{rows.length} 个合约</span>
              </button>
            </li>
          })}
        </ul>
      </section>
      <section id={detailId} aria-labelledby={`${detailId}-heading`} className="flex min-h-0 min-w-0 flex-col">
        <div className="flex min-h-10 shrink-0 flex-wrap items-center justify-between gap-x-4 gap-y-1 border-b border-line px-3 py-2">
          <h3 id={`${detailId}-heading`} className="text-[13px] font-medium">
            {activeProduct ? activeProduct.product_name || activeProduct.product_code : '合约明细'}
            {activeProduct?.product_name && activeProduct.product_name !== activeProduct.product_code &&
              <span className="ml-2 font-mono font-normal text-ink-2">{activeProduct.product_code}</span>}
          </h3>
          {activeProduct && <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[12px] text-ink-2 tabular-nums">
            {!hasMixedMultipliers && <span>乘数 {activeProduct.multiplier}</span>}
            {!hasMixedTicks && <span>最小价位 {activeProduct.tick}</span>}
            <span>{activeRows.length} 个合约</span>
          </div>}
        </div>
        <div ref={tableRef} className="min-h-0 flex-1 overflow-auto outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-accent"
          role="region" aria-label="已保存的期货合约资料" tabIndex={0}>
          {activeProduct ? <table className={`w-full table-fixed border-separate border-spacing-0 text-left text-[13px] tabular-nums ${hasMixedMultipliers || hasMixedTicks ? 'min-w-[550px]' : 'min-w-[390px]'}`}>
            <colgroup>
              <col />
              {hasMixedMultipliers && <col className="w-[12%]" />}
              {hasMixedTicks && <col className="w-[14%]" />}
              <col className="w-[24%]" /><col className="w-[15%]" /><col className="w-[13%]" />
            </colgroup>
            <thead className="sticky top-0 z-[1] bg-surface text-ink-2 [&_th]:border-b [&_th]:border-line [&_th]:px-3 [&_th]:py-2 [&_th]:font-normal">
              <tr>
                <th scope="col">合约</th>
                {hasMixedMultipliers && <th scope="col" className="text-right">乘数</th>}
                {hasMixedTicks && <th scope="col" className="text-right">最小价位</th>}
                <th scope="col">到期日</th><th scope="col">来源</th><th scope="col">操作</th>
              </tr>
            </thead>
            <tbody key={activeKey} className={`${detailFade ? 'panel-fade-in' : ''} [&_td]:border-b [&_td]:border-line [&_td]:px-3 [&_td]:py-2`}>
              {activeRows.map(row => <tr key={contractKey(row)} className="hover:bg-fill">
                <td className="[overflow-wrap:anywhere]">
                  <span className="font-mono">{contractKey(row)}</span>
                  {row.kind !== 'FUTURE' && <span className="ml-2 text-[12px] text-ink-2">{kinds[row.kind] ?? row.kind}</span>}
                </td>
                {hasMixedMultipliers && <td className="text-right">{row.multiplier}</td>}
                {hasMixedTicks && <td className="text-right">{row.tick}</td>}
                <td className="whitespace-nowrap">{row.expiry ? `${row.expiry.slice(0, 4)}-${row.expiry.slice(4, 6)}-${row.expiry.slice(6, 8)}` : '—'}</td>
                <td>{sources[row.source] ?? row.source}</td><td>
                  <button type="button" aria-label={`删除 ${contractKey(row)}`} disabled={deleting || downloading || waitingForPage}
                    className="cursor-pointer rounded px-1 py-1 text-ink-2 hover:text-warn focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45"
                    onClick={event => { trigger.current = event.currentTarget; setDeleteError(null); setShowDownload(false); setMessage(''); setPending(row) }}>删除</button>
                </td>
              </tr>)}
            </tbody>
          </table> : loadError == null && <p className="py-12 text-center text-[13px] text-ink-2">
            {loading ? '正在读取合约资料…' : query ? '没有匹配的合约' : '还没有合约资料，可按品种下载。'}
          </p>}
        </div>
      </section>
    </div>
    </div>
  </CenteredModal>
}
