import { lazy, Suspense, useEffect, useId, useMemo, useRef, useState } from 'react'
import { ArrowUpRight, CircleAlert, Copy, Download, FileText, RotateCw, Share2, TriangleAlert } from 'lucide-react'
import { create } from 'zustand'
import { useLocation } from 'react-router'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Checkbox } from '@/components/ui/Checkbox'
import { Skeleton, SkeletonGroup, SkeletonLines } from '@/components/ui/Skeleton'
import { Segmented } from '@/components/ui/Segmented'
import { getOperationEvidence } from '@/lib/api/evidence'
import { downloadBlob } from '@/lib/download'
import type { Operation } from '@/lib/api/operation'
import { useDiagnostic, type Report } from './diagnostics'
import { pythonException, type DiagnosticEditor } from './pythonException'

const PythonErrorLine = lazy(() => import('./PythonErrorLine'))
const plainText = 'min-w-0 select-text wrap-anywhere whitespace-pre-wrap font-mono text-xs leading-relaxed text-ink-2'
const link = 'inline-flex min-h-7 cursor-pointer items-center gap-1 rounded text-[13px] text-accent underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-accent'
const button = 'inline-flex min-h-9 cursor-pointer items-center gap-1.5 rounded-lg border border-line px-3 text-[13px] text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent'

interface Selection {
  target: Operation
  failure?: { title: string; message: string }
  editor?: DiagnosticEditor
}

type Tab = 'details' | 'share' | 'evidence'
type ExceptionDetail = ReturnType<typeof pythonException>

/** Show confirmed decisions only. The original progress remains authoritative
 * even if the matching decoder or the last block has not arrived yet. */
export function DiagnosticSummary({ target, failed }: { target: Operation; failed: boolean }) {
  const { report, error } = useDiagnostic(target, 'summary')
  const messages = report?.messages.filter(([, failure]) => failure === failed)
  // Multiple confirmed outcomes can coexist. Never pick a cause by recency.
  const message = [...new Set(messages?.map(([text]) => text))].join('。')
  const fallback = failed && (report?.gaps.length || error) ? '本次诊断信息暂不完整' : null
  if (!message && !fallback) return null
  return <p role="status" className={failed ? 'py-1 text-[13px] text-warn' : 'py-1 text-[13px] text-ink-2'}>{message || fallback}</p>
}

function download(text: string, runId: string) {
  const url = URL.createObjectURL(new Blob([text], { type: 'text/plain;charset=utf-8' }))
  const link = document.createElement('a')
  link.href = url
  link.download = 'diagnostics-' + runId + '.txt'
  link.click()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function DetailSkeleton() {
  return <SkeletonGroup label="正在加载诊断详情" className="space-y-4 overflow-hidden">
    <Skeleton className="h-9 w-44 rounded-[10px]" />
    <div className="space-y-2 pt-1">
      <Skeleton className="h-5 w-44" />
      <Skeleton className="h-4 w-3/5 max-w-80" />
    </div>
    <div className="space-y-2 pt-2">
      <Skeleton className="h-4 w-28" />
      <Skeleton className="h-10" />
    </div>
    <div className="space-y-3 border-t border-line pt-4">
      <Skeleton className="h-4 w-32" />
      <SkeletonLines rows={3} className="w-5/6" />
      <SkeletonLines rows={3} className="ml-4 w-2/3" />
    </div>
  </SkeletonGroup>
}

function Timeline({ report, failure, exceptions, loading }: {
  report?: Report; loading: boolean; failure?: Selection['failure']; exceptions: ExceptionDetail[]
}) {
  // A matching line highlights a step without turning it into a business conclusion.
  const locations = exceptions.flatMap(({ frame }) => frame ? ['第 ' + frame.line + ' 行'] : [])
  const title = failure?.title ?? (exceptions.length ? 'Python 异常' : undefined)
  return <aside className="quiet-scrollbar min-h-0 min-w-0 border-t border-line bg-bg-subtle p-4 md:overflow-y-auto md:overscroll-contain md:border-t-0 md:border-r md:p-5 dark:bg-bg">
    {title && <h3 className="mb-5 flex items-start gap-2 text-sm font-semibold text-warn">
      <TriangleAlert className="mt-0.5 shrink-0" size={16} aria-hidden />{title}
    </h3>}
    <h3 className="font-medium text-ink-1">操作过程</h3>
    {loading && <SkeletonGroup label="正在加载操作过程" className="mt-3 space-y-3">
      {['w-3/5', 'w-1/2', 'w-2/3', 'w-1/2'].map((width, i) => (
        <div key={i} className="flex h-5 items-center gap-2">
          <Skeleton className="mx-[5px] size-[5px] rounded-full" />
          <Skeleton className={'h-3.5 ' + width} />
        </div>
      ))}
    </SkeletonGroup>}
    {!!report?.messages.length && <ol className="mt-3 leading-5 motion-safe:animate-[panel-fade-in_150ms_ease-out]">
      {report.messages.map(([message, failed], i) => {
        const highlight = failed || locations.some(location => message.includes(location))
        return (
          <li key={i} className="relative flex gap-2 pb-3 last:pb-0 before:absolute before:top-2.5 before:-bottom-2.5 before:left-[7px] before:w-px before:bg-ink-3/30 last:before:hidden">
            <span aria-hidden className="relative grid h-5 w-[15px] shrink-0 place-items-center">
              {highlight
                ? <CircleAlert size={15} className="rounded-full bg-bg-subtle text-warn dark:bg-bg" />
                : <span className="size-[5px] rounded-full bg-ink-3" />}
            </span>
            <span className={highlight ? 'font-semibold text-warn' : ''}>{message}</span>
          </li>
        )
      })}
    </ol>}
    {report && !report.messages.length && <p className="mt-3 text-ink-2">暂无可显示的操作步骤</p>}
  </aside>
}

function PythonDetails({ detail, editor }: { detail: ExceptionDetail; editor?: DiagnosticEditor }) {
  const { type, message, frame, traceback } = detail
  const canReveal = frame && editor && editor.script === frame.script && (editor.errorLine == null || editor.errorLine === frame.line)
  return <section className="space-y-4">
    <div>
      <h3 className="font-mono text-base font-semibold text-warn">{type}</h3>
      {message && <p className="mt-1 font-mono text-sm whitespace-pre-wrap text-ink-1">{message}</p>}
    </div>
    {frame && <div>
      <div className="mb-1 flex min-h-7 flex-wrap items-center justify-between gap-x-2">
        <span className="font-medium text-ink-1">{frame.label} · 第 {frame.line} 行</span>
        {canReveal && <button type="button" className={link} onClick={() => {
          closeDiagnostic()
          requestAnimationFrame(() => editor.revealLine(frame.line))
        }}>定位到代码<ArrowUpRight size={14} aria-hidden /></button>}
      </div>
      {frame.code && <div className="overflow-hidden rounded-r-md border-l-2 border-warn bg-code-bg px-2 py-1.5">
        <Suspense fallback={<pre className={plainText}>{frame.code}</pre>}><PythonErrorLine code={frame.code} /></Suspense>
      </div>}
    </div>}
    <div className="border-t border-line pt-4">
      <h4 className="mb-2 font-medium text-ink-1">完整 Python 回溯</h4>
      <pre aria-label="Python 异常回溯" dir="ltr" className={plainText}>{traceback}</pre>
    </div>
  </section>
}

function Details({ report, selection, exceptions }: { report: Report; selection: Selection; exceptions: ExceptionDetail[] }) {
  const { failure, editor } = selection
  if (exceptions.length) return <div className="divide-y divide-line space-y-6">
    {exceptions.map((detail, i) => <PythonDetails key={i} detail={detail} editor={editor} />)}
  </div>
  const reasons = [...new Set(report.messages.filter(([, failed]) => failed).map(([message]) => message))]
  return <section className="space-y-3">
    {failure && <p className="text-sm text-ink-1">{failure.message}</p>}
    {reasons.map(reason => <p key={reason} className="text-sm text-warn">{reason}</p>)}
    {!failure && !reasons.length && <p>本次操作没有单独的诊断结论。可在操作过程中查看已记录的步骤。</p>}
  </section>
}

function Snapshot({ initial }: { initial?: Selection }) {
  // Keep the selection through fade-out. A hot reload can remount the body
  // after the selection has already been cleared.
  const [selection] = useState(initial)
  return selection && <DiagnosticContent selection={selection} />
}

function DiagnosticContent({ selection }: { selection: Selection }) {
  const { target, failure } = selection
  const panelId = useId()
  const body = useRef<HTMLDivElement>(null)
  const [refresh, setRefresh] = useState(0)
  const [feedback, setFeedback] = useState('')
  const [tab, setTab] = useState<Tab>('details')
  const [includePython, setIncludePython] = useState(false)
  const sharing = tab === 'share'
  const exporting = tab === 'evidence'
  const request = useRef<AbortController | null>(null)
  const [downloading, setDownloading] = useState(false)
  useEffect(() => () => request.current?.abort(), [])
  const { report, error, refreshing } = useDiagnostic(target, sharing ? 'full' : 'detail', refresh)
  const loading = !report && !error
  const text = includePython ? report?.fullText : report?.text
  const exceptions = useMemo(() => report?.tracebacks.map(pythonException) ?? [], [report])
  const python = exceptions.length > 0
  const saveEvidence = async () => {
    if (request.current) return
    const controller = new AbortController()
    request.current = controller
    setDownloading(true)
    setFeedback('')
    try {
      const blob = await getOperationEvidence(target, includePython, controller.signal)
      if (controller.signal.aborted) return
      downloadBlob(blob, 'axile-operation-' + target.runId.replace(/[^a-zA-Z0-9_-]/g, '_') + '-internal.zip')
      setFeedback('已发起下载')
    } catch (cause) {
      if (!controller.signal.aborted) setFeedback(cause instanceof Error ? cause.message : '下载失败，请重试。')
    } finally {
      if (request.current === controller) {
        request.current = null
        setDownloading(false)
        setIncludePython(false)
      }
    }
  }
  const changeTab = (next: Tab) => {
    request.current?.abort()
    request.current = null
    setDownloading(false)
    setIncludePython(false)
    setFeedback('')
    setTab(next)
    body.current?.scrollTo({ top: 0 })
  }
  const retry = () => { setIncludePython(false); setFeedback(''); setRefresh(value => value + 1) }
  const copy = async (value: string, success: string) => {
    try {
      await navigator.clipboard.writeText(value)
      setFeedback(success)
    } catch {
      setFeedback('无法写入剪贴板，请手动复制。')
    }
  }

  return <>
    <div ref={body} className="quiet-scrollbar grid min-h-0 flex-1 auto-rows-max overflow-y-auto overscroll-contain text-[13px] leading-relaxed wrap-anywhere text-ink-2 md:auto-rows-auto md:grid-cols-[min(30%,300px)_minmax(0,1fr)] md:grid-rows-1 md:overflow-hidden">
      <Timeline loading={loading} report={report} failure={failure} exceptions={exceptions} />
      <section className="row-start-1 flex min-h-0 min-w-0 flex-col gap-4 p-4 md:col-start-2 md:p-5">
        {loading && <DetailSkeleton />}
        {error && <p role="alert" className="text-warn">{error}{report && (sharing && !text ? ' 仍可查看诊断详情。' : ' 当前显示上次读取的内容。')}</p>}
        {report && <>
          <div className="flex shrink-0 flex-wrap items-center justify-between gap-2">
            <Segmented<Tab> ariaLabel="诊断视图" panelId={panelId} value={tab} onChange={changeTab} className="bg-track"
              options={[{ value: 'details', label: python ? 'Python 异常' : '诊断详情' }, { value: 'share', label: '分享预览' }, { value: 'evidence', label: '内部诊断包' }]} />
            {tab === 'details' && python && <button type="button" className={link} onClick={() => void copy(report.tracebacks.join('\n'), '已复制完整 Python 回溯')}>
              <Copy size={14} aria-hidden />复制回溯
            </button>}
          </div>
          <div key={tab} id={panelId} role="tabpanel" aria-labelledby={panelId + '-' + tab} tabIndex={0}
            className="motion-safe:animate-[panel-fade-in_150ms_ease-out] quiet-scrollbar min-h-0 flex-1 space-y-4 rounded-sm focus-visible:outline-2 focus-visible:outline-accent md:overflow-y-auto md:overscroll-contain md:pr-2">
            {!!report.gaps.length && <ul className="space-y-1 text-warn" aria-label="记录缺口">{report.gaps.map(reason => <li key={reason}>{reason}</li>)}</ul>}
            {sharing && !text && refreshing && <SkeletonGroup label="正在加载分享预览" className="space-y-4">
              <Skeleton className="h-5 w-3/5" />
              <SkeletonLines rows={8} />
            </SkeletonGroup>}
            {sharing && text && <>
              <div className="text-ink-1">
                {report.fullText && <Checkbox showLabel label="包含 Python 异常原文及回溯代码" describedBy={panelId + '-disclosure'}
                  disabled={refreshing} checked={includePython} toggle={() => { setIncludePython(value => !value); setFeedback('') }} />}
                <p id={panelId + '-disclosure'} className={`text-xs leading-relaxed ${report.fullText ? 'pl-6' : ''} ${includePython ? 'text-warn' : 'text-ink-2'}`}>
                  {includePython ? '异常原文和代码可能包含密钥，请一并核对账号、持仓和委托数据。' : '分享内容可能包含真实账号、持仓和委托数据，请核对后再分享。'}
                </p>
              </div>
              <pre aria-label="诊断信息全文" dir="ltr" className={plainText + ' rounded-lg bg-fill p-3 text-ink-1'}>{text}</pre>
            </>}
            {exporting && <>
              <p>ZIP 只包含本次操作的清单和二进制 Trace，供开发者用对应版本的源码排查。交易回执、委托和成交请从执行详情导出。</p>
              <div>
                {python && <Checkbox showLabel label="包含本次 Python 异常原文及回溯代码" describedBy={panelId + '-zip'}
                  disabled={downloading} checked={includePython} toggle={() => { setIncludePython(value => !value); setFeedback('') }} />}
                <p id={panelId + '-zip'} className={`text-xs leading-relaxed ${python ? 'pl-6' : ''} ${includePython ? 'text-warn' : 'text-ink-2'}`}>
                  {includePython ? '异常和出错行可能包含密钥，请确认接收方可以查看。' : 'Trace 可能包含真实账号、持仓和委托数据，仅交给可信的接收方。'}
                </p>
              </div>
            </>}
            {tab === 'details' && <Details report={report} selection={selection} exceptions={exceptions} />}
          </div>
        </>}
      </section>
    </div>
    <footer className="flex shrink-0 flex-wrap items-center justify-end gap-1 border-t border-line px-4 py-3 sm:gap-2 sm:px-5">
      <div className="mr-auto flex flex-wrap items-center gap-x-2 text-xs text-ink-3">
        <button type="button" title={target.runId} aria-label="复制操作编号" className={link + ' text-xs text-ink-3'}
          onClick={() => void copy(target.runId, '已复制操作编号')}><span className="hidden sm:inline">操作</span><span className="font-mono">{target.runId.slice(0, 6)}…{target.runId.slice(-4)}</span><Copy size={13} aria-hidden /></button>
        {loading && <Skeleton className="h-3 w-14" />}
        {report && !exporting && <span>{report.text ? '分享记录' : '详情记录'} {report.count.toLocaleString('zh-CN')} 条</span>}
        <span className="text-ink-2" role="status">{feedback}</span>
      </div>
      {(error || refreshing || !!report?.gaps.length) && <button type="button" onClick={retry} title="重新读取" disabled={refreshing || downloading} aria-busy={refreshing}
        className={button + ' justify-center disabled:cursor-default disabled:opacity-50 max-sm:w-9 max-sm:px-0'}>
        <RotateCw aria-hidden size={14} /><span className="max-sm:sr-only">{refreshing ? '读取中…' : '重新读取'}</span>
      </button>}
      {sharing && text && <button type="button" className={button} disabled={refreshing} onClick={() => download(text, target.runId)}><Download aria-hidden size={14} />保存文本</button>}
      <button type="button" aria-busy={downloading} disabled={downloading || (sharing ? !text || refreshing : !report)} className="inline-flex min-h-9 cursor-pointer items-center gap-1.5 rounded-lg bg-ink-1 px-3 text-[13px] text-surface focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45"
        onClick={() => {
          if (exporting) void saveEvidence()
          else if (sharing && text) void copy(text, '已复制预览中的全部文字')
          else if (!sharing) {
            changeTab('share')
            document.getElementById(panelId + '-share')?.focus({ preventScroll: true })
          }
        }}>
        {exporting ? <><Download aria-hidden size={14} />{downloading ? '正在生成…' : '下载内部 ZIP'}</> : sharing ? <><Copy aria-hidden size={14} />复制预览全文</> : <><Share2 aria-hidden size={14} />分享诊断</>}
      </button>
    </footer>
  </>
}

// An account worker can be replaced while the snapshot is open.
const usePreview = create<{ selected?: Selection; version: number }>(() => ({ version: 0 }))

function closeDiagnostic() {
  usePreview.setState({ selected: undefined })
}

export function DiagnosticHost() {
  const { selected, version } = usePreview()
  const { pathname } = useLocation()
  useEffect(() => closeDiagnostic, [pathname])
  return <CenteredModal open={!!selected} fadeOnly onClose={closeDiagnostic} title="诊断信息"
    widthClassName="w-[1200px] h-[min(760px,86dvh)]" scrollBody={false} bodyPadding={false}>
    <Snapshot key={version} initial={selected} />
  </CenteredModal>
}

export function DiagnosticButton({ target, label = '查看诊断信息', failure, editor }: Partial<Selection> & { label?: string }) {
  if (!target?.runId) return null
  const open = () => usePreview.setState(state => ({ selected: { target, failure, editor }, version: state.version + 1 }))
  return <button type="button" aria-haspopup="dialog" className={link} onClick={open}>
    <FileText aria-hidden size={13} />{label}
  </button>
}
