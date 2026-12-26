import { ChevronDown, Database, Search } from 'lucide-react'
import { memo, useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { useRowBatches } from '@/components/ui/useRowBatches'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { AdvancedSettingRow, advancedButton } from '@/features/init/AdvancedSettingRow'
import { CatalogDownload, catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { contractKey, deleteCatalogEntry, getCatalogPage, type CatalogPage, type ContractSpec } from '@/features/instrumentCatalog/catalogApi'
import { inputStyle } from '@/features/instrumentCatalog/ProductPicker'

const kinds: Record<string, string> = { OPTION: '期权', COMBINE: '组合' }
const sources: Record<string, string> = { ctp: 'CTP', tq: '天勤' }
const productGrid = 'grid grid-cols-[minmax(0,1fr)_3.25rem_4.5rem_3.75rem] items-center gap-x-2 px-2'

type DeleteRequest = (row: ContractSpec, button: HTMLButtonElement) => void

const batchSize = 32
const sampleRow = (root: HTMLElement) => root.querySelector('tbody tr:nth-child(2)')

// 切换搜索状态时只重排可视按钮。首个按钮始终参与布局，窄屏换行时更新占位高度。
function observeButton(button: HTMLButtonElement | null) {
  const table = button?.closest('table')
  if (!table || !button) return
  const measure = () => table.style.setProperty('--catalog-button-height', getComputedStyle(button).height)
  const observer = new ResizeObserver(measure)
  observer.observe(button)
  measure()
  return () => observer.disconnect()
}

type RowProps = { rows: ContractSpec[]; requestDelete: DeleteRequest }

const ContractBatch = memo(function ContractBatch({ rows, start, requestDelete }: RowProps & { start: number }) {
  return <tbody className="[&_td]:border-b [&_td]:border-line [&_td]:px-3 [&_td]:py-2">
    {rows.slice(start, start + batchSize).map(row => {
      return <tr key={contractKey(row)} className="hover:bg-fill">
        <td className="[overflow-wrap:anywhere]">
          <span className="font-mono">{contractKey(row)}</span>
          {row.kind !== 'FUTURE' && <span className="ml-2 text-[12px] text-ink-2">{kinds[row.kind] ?? row.kind}</span>}
        </td>
        <td className="whitespace-nowrap">{row.expiry ? `${row.expiry.slice(0, 4)}-${row.expiry.slice(4, 6)}-${row.expiry.slice(6, 8)}` : '—'}</td>
        <td>{sources[row.source] ?? row.source}</td>
        <td style={row === rows[0] ? undefined : { contentVisibility: 'auto', height: 'calc(var(--catalog-button-height, 1lh + .5rem) + 1rem + 1px)' }}>
          <button ref={row === rows[0] ? observeButton : undefined} type="button" aria-label={`删除 ${contractKey(row)}`}
            className="cursor-pointer rounded px-1 py-1 text-ink-2 hover:text-warn focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45"
            onClick={event => requestDelete(row, event.currentTarget)}>删除</button>
        </td>
      </tr>
    })}
  </tbody>
})

/** 退场保留可视行及原滚动位置，避免整个长表在禁用交互时重算样式。 */
function offscreenBatches(region: HTMLElement | null) {
  const bodies = region?.querySelector('table')?.tBodies
  if (!region || !bodies || bodies.length <= 3) return null
  const viewport = region.getBoundingClientRect()
  const gaps = new Map<number, number>()
  for (let i = 0; i < bodies.length; i++) {
    const rect = bodies[i].getBoundingClientRect()
    if (rect.bottom < viewport.top || rect.top > viewport.bottom) gaps.set(i * batchSize, rect.height)
  }
  return gaps
}

const ContractRows = memo(function ContractRows({ rows, requestDelete, closingGaps }: RowProps & {
  closingGaps: Map<number, number> | null
}) {
  const { firstGap, ready, next } = useRowBatches<HTMLTableSectionElement>(rows.length, batchSize, sampleRow)
  const entries = []
  for (let start = 0; start < rows.length; start += batchSize) {
    const reserved = closingGaps?.get(start)
    if (ready.has(start) && reserved == null) {
      entries.push(<ContractBatch key={start} start={start} rows={rows} requestDelete={requestDelete} />)
    } else {
      const size = Math.min(batchSize, rows.length - start)
      entries.push(<tbody key={start} aria-hidden data-record-gap={start} ref={start === next ? firstGap : undefined}>
        <tr><td colSpan={4} style={{ height: reserved ?? `calc(var(--record-height, 45px) * ${size})`, padding: 0, border: 0 }} /></tr>
      </tbody>)
    }
  }
  return entries
})

export function InstrumentCatalogSetting() {
  const [open, setOpen] = useState(false)
  return <AdvancedSettingRow label="期货合约资料">
    <button type="button" aria-haspopup="dialog" aria-expanded={open} onClick={() => setOpen(true)}
      className={advancedButton}>
      <Database size={15} aria-hidden />管理合约资料
    </button>
    <InstrumentCatalogModal open={open} onClose={() => setOpen(false)} />
  </AdvancedSettingRow>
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
  const overviewRef = useRef<HTMLDivElement>(null)
  const tableRef = useRef<HTMLDivElement>(null)
  const [closingGaps, setClosingGaps] = useState<Map<number, number> | null>(null)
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
  const groups = useMemo(() => {
    const result = new Map<string, ContractSpec[]>()
    for (const row of data?.rows ?? []) {
      const key = `${row.exchange}.${row.product_code}`
      const contracts = result.get(key)
      if (contracts) contracts.push(row)
      else result.set(key, [row])
    }
    return result
  }, [data])
  const requestDelete = useCallback((row: ContractSpec, button: HTMLButtonElement) => {
    trigger.current = button
    setDeleteError(null)
    setShowDownload(false)
    setMessage('')
    setPending(row)
  }, [])
  const preferredProduct = resultSearch ? searchProduct : browseProduct
  const activeKey = preferredProduct && groups.has(preferredProduct) ? preferredProduct : groups.keys().next().value
  const activeRows = activeKey ? groups.get(activeKey) ?? [] : []
  const activeProduct = activeRows[0]
  const selectPage = resultSearch ? setSearchPage : setBrowsePage
  const waitingForPage = loading || resultSearch !== query
  useLayoutEffect(() => { if (tableRef.current) tableRef.current.scrollTop = 0 }, [activeKey, currentPage, resultSearch])
  useLayoutEffect(() => {
    const list = overviewRef.current
    const active = list?.querySelector('button[aria-pressed="true"]')
    if (!list || !active) return
    // 只滚动总览本身，给吸顶表头留出位置。
    const viewport = list.getBoundingClientRect()
    const top = list.firstElementChild?.getBoundingClientRect().bottom ?? viewport.top
    const row = active.getBoundingClientRect()
    if (row.top < top) list.scrollTop += row.top - top - 6
    else if (row.bottom > viewport.bottom) list.scrollTop += row.bottom - viewport.bottom + 6
  }, [activeKey, data, resultSearch])
  const refresh = () => setRevision(value => value + 1)
  const close = () => {
    setClosingGaps(offscreenBatches(tableRef.current))
    setPending(null)
    setShowDownload(false)
    setDownloadMounted(false)
    setDeleteError(null)
    setMessage('')
    onClose()
  }
  const cancelDelete = () => {
    setPending(null)
    const button = trigger.current
    if (button?.isConnected && !button.matches(':disabled')) button.focus()
    else searchRef.current?.focus()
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
  const pageButton = (offset: -1 | 1) => {
    const target = currentPage + offset
    const boundary = target < 1 || target > pages
    const blocked = boundary || waitingForPage
    // 保留焦点，连续按回车可以继续翻页，等待响应时不重复发起请求。
    return <button type="button" aria-disabled={blocked} tabIndex={boundary ? -1 : undefined}
      className={`${catalogButton} aria-disabled:cursor-default aria-disabled:opacity-45`}
      onClick={() => {
        if (blocked) return
        if (!deleting) setPending(null)
        selectPage(target)
      }}>{offset < 0 ? '上一页' : '下一页'}</button>
  }
  const toggleDownload = <button type="button" ref={downloadTrigger} aria-expanded={showDownload} className={`${catalogButton} w-32`} disabled={downloading}
    onClick={() => { setDownloadMounted(true); setShowDownload(value => !value); setPending(null) }}>
    {showDownload ? '收起下载' : '下载合约资料'} <ChevronDown size={15} aria-hidden className={`transition-transform duration-[180ms] motion-reduce:transition-none ${showDownload ? 'rotate-180' : ''}`} />
  </button>

  return <CenteredModal open={open} title="期货合约资料" widthClassName="w-[1040px]" onClose={close}
    onEscape={pending ? cancelDelete : undefined} closeDisabled={downloading || deleting} scrollBody={false}
    footer={<div className="space-y-2 border-t border-line px-[22px] py-3.5">
      {pending && <div className="flex flex-wrap items-center justify-between gap-2 rounded-md bg-warn-soft px-3 py-2 text-[13px]">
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
          {pageButton(-1)}
          <span>{currentPage} / {pages}</span>
          {pageButton(1)}
        </div>}
      </div>
    </div>}>
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
    <CatalogDownload key={String(open)} open={showDownload} load={downloadMounted} toggle={toggleDownload}
      browseSearch={<div className="relative w-full">
        <Search size={15} aria-hidden className="pointer-events-none absolute top-2.5 left-3 text-ink-3" />
        <input ref={searchRef} type="search" aria-label="搜索合约资料" placeholder="搜索合约代码或品种，如 rb2705、螺纹钢"
          className={`${inputStyle} w-full pl-9`} value={search} maxLength={96}
          onChange={event => { setSearch(event.target.value); setSearchPage(1); setPending(null); setSearchProduct(null) }} />
      </div>}
      onBusy={setDownloading} onSaved={text => {
        setMessage(text); setShowDownload(false); refresh()
        window.requestAnimationFrame(() => downloadTrigger.current?.focus())
      }} />
    {loadError != null && <ErrorNotice title="读取合约资料失败" error={loadError} intent="read" variant="compact" hasData={!!data} onRetry={refresh} />}
    <div className="grid h-[clamp(18rem,54vh,32rem)] shrink-0 grid-rows-[auto_minmax(0,1fr)] overflow-hidden rounded-lg border border-line lg:grid-cols-[420px_minmax(0,1fr)] lg:grid-rows-1"
      aria-busy={waitingForPage}>
      <section aria-label="品种总览" className="flex max-h-40 min-h-0 min-w-0 flex-col border-b border-line lg:max-h-none lg:border-r lg:border-b-0">
        <div ref={overviewRef} className="min-h-0 flex-1 overflow-y-auto">
          <div className="sticky top-0 z-[1] border-b border-line bg-surface px-1.5">
            <div className={`${productGrid} min-h-10 text-[13px] font-medium text-ink-2`} aria-hidden="true">
              <span>品种</span><span className="text-right">乘数</span><span className="text-right">最小价位</span><span className="text-right">合约数</span>
            </div>
          </div>
          <ul className="space-y-0.5 p-1.5">
            {Array.from(groups, ([key, rows]) => {
              const { product_name: name, product_code: code, multiplier, tick } = rows[0]
              return <li key={key}>
                <button type="button" aria-pressed={activeKey === key} aria-controls={detailId}
                  onClick={() => {
                    if (key !== activeKey && !deleting) setPending(null)
                    const selectProduct = resultSearch ? setSearchProduct : setBrowseProduct
                    selectProduct(key)
                  }}
                  className={`${productGrid} min-h-10 w-full cursor-pointer rounded py-2 text-left text-[13px] text-ink-2 tabular-nums transition-colors hover:bg-fill focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent aria-pressed:bg-accent-soft aria-pressed:text-ink-1 motion-reduce:transition-none`}>
                  <span className="flex items-center gap-1.5">
                    <span className="min-w-0 truncate font-medium">{name || code}</span>
                    {name && name !== code && <span className="shrink-0 font-mono text-ink-2">{code}</span>}
                  </span>
                  <span className="text-right"><span className="sr-only">乘数 </span>{multiplier}</span>
                  <span className="text-right"><span className="sr-only">最小价位 </span>{tick}</span>
                  <span className="text-right"><span className="sr-only">合约数 </span>{rows.length}</span>
                </button>
              </li>
            })}
          </ul>
        </div>
      </section>
      <section id={detailId} aria-label={activeProduct ? `${activeProduct.product_name || activeProduct.product_code}合约明细` : '合约明细'} className="flex min-h-0 min-w-0 flex-col">
        <div ref={tableRef} className="min-h-0 flex-1 overflow-auto [scrollbar-gutter:stable] outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-accent"
          role="region" aria-label="已保存的期货合约资料" tabIndex={0}>
          {activeProduct ? <fieldset disabled={deleting || downloading || waitingForPage} className="m-0 min-w-0 border-0 p-0">
            <table className="w-full min-w-[390px] table-fixed border-separate border-spacing-0 text-left text-[13px] tabular-nums">
              <colgroup>
                <col />
                <col className="w-[24%]" /><col className="w-[15%]" /><col className="w-[13%]" />
              </colgroup>
              <thead className="sticky top-0 z-[1] bg-surface text-ink-2 [&_th]:h-10 [&_th]:border-b [&_th]:border-line [&_th]:px-3 [&_th]:font-normal">
                <tr>
                  <th scope="col">合约</th><th scope="col">到期日</th><th scope="col">来源</th><th scope="col">操作</th>
                </tr>
              </thead>
              <ContractRows key={`${activeKey}:${currentPage}:${resultSearch}`} rows={activeRows}
                closingGaps={open ? null : closingGaps} requestDelete={requestDelete} />
            </table>
          </fieldset> : loadError == null && <p className="py-12 text-center text-[13px] text-ink-2">
            {loading ? '正在读取合约资料…' : query ? '没有匹配的合约' : '还没有合约资料，可按品种下载。'}
          </p>}
        </div>
      </section>
    </div>
    </div>
  </CenteredModal>
}
