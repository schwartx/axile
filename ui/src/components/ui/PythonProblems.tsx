import { Check, ChevronRight, CircleX, Copy, TriangleAlert } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { Tooltip } from '@/components/ui/Tooltip'
import type { CodeProblem } from '@/components/ui/pythonChecks'

export function ProblemRow({ problem, toggle, reveal }: {
  problem: CodeProblem
  toggle: () => void
  reveal: () => void
}) {
  const { line, summary, details, open } = problem
  const id = useId()
  const location = `第 ${line} 行`
  return <div>
    <div className={`relative flex items-start gap-2.5 px-3.5 py-2 text-[13px] leading-5 transition-colors duration-100 motion-reduce:transition-none hover:bg-fill ${open ? 'bg-bg-subtle' : ''}`}>
      <CircleX size={15} className="mt-0.5 shrink-0 text-warn" aria-hidden />
      <button type="button" aria-expanded={details ? open : undefined} aria-controls={details ? id : undefined}
        className="min-w-0 flex-1 cursor-pointer text-left wrap-anywhere text-ink-1 after:absolute after:inset-0 focus-visible:outline-2 focus-visible:outline-accent"
        onClick={details ? toggle : reveal}>{summary}</button>
      <button type="button" className="relative -my-2 shrink-0 cursor-pointer py-2 text-[11px] text-ink-3 transition-colors duration-100 hover:text-accent focus-visible:outline-2 focus-visible:outline-accent motion-reduce:transition-none"
        aria-label={`定位到${location}`} onClick={reveal}>{location}</button>
      {details && <ChevronRight size={14} aria-hidden className={`pointer-events-none mt-0.5 shrink-0 text-ink-3 transition-transform duration-180 motion-reduce:transition-none ${open ? 'rotate-90' : ''}`} />}
    </div>
    {details && <div id={id} inert={!open} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
      <div className="min-h-0 overflow-hidden">
        <div className="cursor-text select-text whitespace-pre-wrap wrap-anywhere py-2 pr-3.5 pl-10 font-mono text-[12px] leading-5 text-ink-2">{details}</div>
      </div>
    </div>}
  </div>
}

export function CopyProblems({ problems, disabled }: { problems: CodeProblem[]; disabled: boolean }) {
  const [status, setStatus] = useState<'idle' | 'copied' | 'failed'>('idle')
  useEffect(() => {
    if (status === 'idle') return
    const timer = window.setTimeout(() => setStatus('idle'), 1500)
    return () => window.clearTimeout(timer)
  }, [status])
  const copy = async () => {
    const text = problems.map(({ source, line, summary, details, open }) =>
      `[${source}] 第 ${line} 行\n${summary}${open ? '\n\n' + details : ''}`).join('\n\n')
    try {
      await navigator.clipboard.writeText(text)
      setStatus('copied')
    } catch {
      setStatus('failed')
    }
  }
  const label = status === 'failed' ? '复制失败，请重试' : status === 'copied' ? '已复制' : '复制全部代码问题'
  const feedback = status === 'failed' ? <TriangleAlert size={14} className="text-warn" /> : <Check size={14} className="text-accent" />
  const icon = 'col-start-1 row-start-1 transition-[opacity,scale] duration-150 motion-reduce:transition-none'
  return <Tooltip content={label}>
    <button type="button" aria-label={label} disabled={disabled} onClick={() => void copy()}
      className="mr-2 grid size-7 shrink-0 cursor-pointer place-items-center self-center rounded text-ink-2 hover:bg-fill hover:text-accent focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-40">
      <Copy size={14} aria-hidden className={`${icon} ${status !== 'idle' ? 'scale-75 opacity-0' : ''}`} />
      <span aria-hidden className={`${icon} ${status === 'idle' ? 'scale-75 opacity-0' : ''}`}>{feedback}</span>
      <span className="sr-only" role="status">{status !== 'idle' && label}</span>
    </button>
  </Tooltip>
}
