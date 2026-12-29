import { useEffect, useState } from 'react'
import { Copy, Download, RotateCw } from 'lucide-react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { create } from 'zustand'
import { useLocation } from 'react-router'
import type { Operation } from '@/lib/api/operation'
import { useDiagnostic } from './diagnostics'

const plainText = 'max-h-[40dvh] select-text overflow-auto rounded-lg bg-fill p-3 font-mono text-xs leading-relaxed whitespace-pre-wrap text-ink-1 [overflow-wrap:anywhere] focus-visible:outline-2 focus-visible:outline-accent'
const link = 'inline-flex min-h-7 cursor-pointer items-center gap-1 rounded text-[13px] text-accent underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-accent'
const button = 'inline-flex min-h-9 cursor-pointer items-center gap-1.5 rounded-lg border border-line px-3 text-[13px] text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent'

/** Show confirmed decisions only. The original progress remains authoritative
 * even if the matching decoder or the last block has not arrived yet. */
export function DiagnosticSummary({ target, failed }: { target: Operation; failed: boolean }) {
  const { report, error } = useDiagnostic(target, true)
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

// Python puts the exception and the innermost frame at the end.
function showError(node: HTMLPreElement | null) {
  if (node) node.scrollTop = node.scrollHeight
}

function Snapshot({ target, onClose }: { target: Operation; onClose: () => void }) {
  const [refresh, setRefresh] = useState(0)
  const [feedback, setFeedback] = useState('')
  const { report, error } = useDiagnostic(target, false, refresh)
  const [includePython, setIncludePython] = useState(false)
  const text = includePython ? report?.fullText : report?.text
  const retry = () => { setIncludePython(false); setFeedback(''); setRefresh(value => value + 1) }
  const copy = async (value: string) => {
    try {
      await navigator.clipboard.writeText(value)
      setFeedback('已复制预览中的全部文字')
    } catch {
      setFeedback('无法写入剪贴板，请保存文本或手动复制。')
    }
  }

  return <CenteredModal open onClose={onClose} title="诊断信息" widthClassName="w-[820px]"
    footer={<div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-[22px] py-3">
      <span className="mr-auto text-[12px] text-ink-2" role="status">{feedback}</span>
      {(error || !!report?.gaps.length) && <button type="button" onClick={retry} className={button}><RotateCw aria-hidden size={14} />重新读取</button>}
      {text && <>
        <button type="button" className={button} onClick={() => download(text, target.runId)}><Download aria-hidden size={14} />保存文本</button>
        <button type="button" className="inline-flex min-h-9 cursor-pointer items-center gap-1.5 rounded-lg bg-ink-1 px-3 text-[13px] text-surface focus-visible:outline-2 focus-visible:outline-accent"
          onClick={() => void copy(text)}><Copy aria-hidden size={14} />复制预览全文</button>
      </>}
    </div>}>
    <div className="min-w-0 space-y-3 text-[13px] leading-relaxed text-ink-2 [overflow-wrap:anywhere]">
      {!report && <p role="status" className="py-5">{error ?? '正在读取本次操作…'}</p>}
      {report && <>
        <p className="text-ink-3">操作 <span className="font-mono select-all">{target.runId}</span> · {report.count.toLocaleString('zh-CN')} 条记录</p>
        {!!report.gaps.length && <ul className="space-y-1 text-warn" aria-label="记录缺口">{report.gaps.map(reason => <li key={reason}>{reason}</li>)}</ul>}
        {!!report.tracebacks.length && <section>
          <h3 className="font-medium text-ink-1">Python 异常</h3>
          {report.tracebacks.map((traceback, i) => <pre key={i} ref={showError} tabIndex={0} dir="ltr"
            aria-label="Python 异常回溯" className={plainText + ' mt-1'}>{traceback}</pre>)}
        </section>}
        {!!report.messages.length && <section>
          <h3 className="font-medium text-ink-1">操作过程</h3>
          <ol className="mt-1 max-h-40 list-decimal space-y-1 overflow-y-auto pl-6 marker:text-ink-3">
            {report.messages.map(([message], i) => <li key={i}>{message}</li>)}
          </ol>
        </section>}
        <section>
          <h3 className="font-medium text-ink-1">分享预览</h3>
          {report.fullText && <label className="mt-1 flex min-h-7 w-fit cursor-pointer items-center gap-2 text-ink-1">
            <input type="checkbox" className="size-4 cursor-pointer accent-accent" checked={includePython}
              onChange={event => { setIncludePython(event.target.checked); setFeedback('') }} />
            在分享中包含 Python 异常原文和回溯中的代码行
          </label>}
          {includePython && <p className="text-warn">异常和代码行可能包含密钥或其他敏感信息。</p>}
          <p className="mt-1 mb-2">下方是复制或保存的全部内容，可能包含真实账号、持仓和委托数据。请核对后再分享。</p>
          <pre aria-label="诊断信息全文" dir="ltr" tabIndex={0}
            className={plainText}>{text}</pre>
        </section>
      </>}
    </div>
  </CenteredModal>
}

// A watch can temporarily remove the account frame during a worker
// replacement. Keep this explicit selection outside the initiating control.
const usePreview = create<{ selected?: Operation }>(() => ({}))

function closeDiagnostic() {
  usePreview.setState({ selected: undefined })
}

export function DiagnosticHost() {
  const selected = usePreview(state => state.selected)
  const { pathname } = useLocation()
  useEffect(() => closeDiagnostic, [pathname])
  return selected ? <Snapshot key={selected.accountId + '/' + selected.runId} target={selected} onClose={closeDiagnostic} /> : null
}

export function DiagnosticButton({ target, label = '复制诊断信息' }: { target?: Operation; label?: string }) {
  if (!target?.runId) return null
  return <button type="button" aria-haspopup="dialog" className={link} onClick={() => usePreview.setState({ selected: target })}>
    <Copy aria-hidden size={13} />{label}
  </button>
}
