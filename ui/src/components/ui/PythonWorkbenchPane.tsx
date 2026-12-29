import { readLayoutPreference, saveLayoutPreference } from '@/lib/layoutPreferences'
import { ResizeHandle } from '@/components/ui/ResizeHandle'
import { PythonCheckStatus } from '@/components/ui/PythonCheckStatus'
import { codeProblems, type CodeProblem, type PythonChecks } from '@/components/ui/pythonChecks'
import { useErrorPresentation } from '@/lib/errorPresentation'
import { useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, type Ref } from 'react'
import { PythonFunctionEditor, PythonRunResultBody, type PythonEditorHandle, type PythonValidationState } from '@/components/ui/PythonFunctionEditor'
import { CopyProblems, ProblemRow } from '@/components/ui/PythonProblems'
import { PythonRunPanel } from '@/components/ui/PythonRunPanel'
import { Segmented } from '@/components/ui/Segmented'
import { TriangleAlert } from 'lucide-react'
import type { PythonEditorKind } from '@/components/ui/pythonEditorContract'

const DEFAULT_SPLIT = 0.35
type OutputTab = 'problems' | 'result' | 'output'

function storedSplit(storageKey: string): number | null {
  const raw = readLayoutPreference(storageKey)
  if (raw == null) return null
  const stored = Number(raw)
  return Number.isFinite(stored) && stored >= 0 && stored <= 0.8 ? stored : null
}

/** 工作台的代码区、静态问题与试跑结果；业务页提供代码、执行行为和状态栏槽位。 */
export function PythonWorkbenchPane({
  kind,
  code, onChange, running, runDisabled = false, stale, result, onRun, editorRef, statusTarget, compactStatus, storageKey,
  title, dirty = false, docHref, onResizeChange, savedCode, draftKey, localOnly, inputError, onChecks, skipEmptyChecks = false, showProblemsRef,
}: {
  kind: PythonEditorKind
  code: string
  savedCode?: string
  draftKey?: string
  localOnly?: boolean
  onChange: (code: string) => void
  running: boolean
  runDisabled?: boolean
  stale: boolean
  result: PythonValidationState | null
  onRun?: () => void
  editorRef: Ref<PythonEditorHandle>
  statusTarget: HTMLElement | null
  compactStatus?: boolean
  inputError?: string | null
  skipEmptyChecks?: boolean
  storageKey: string
  title: string
  dirty?: boolean
  docHref?: string
  onResizeChange?: (resizing: boolean) => void
  onChecks?: (checks: PythonChecks) => void
  showProblemsRef?: Ref<() => void>
}) {
  const [problemsOpen, setProblemsOpen] = useState(false)
  const [checks, setChecks] = useState<PythonChecks | null>(null)
  const [problems, setProblems] = useState<CodeProblem[]>([])
  const [activeTab, setActiveTab] = useState<OutputTab>('problems')
  const [savedSplit] = useState(() => storedSplit(storageKey))
  const [split, setSplit] = useState(savedSplit ?? DEFAULT_SPLIT)
  const [customSplit, setCustomSplit] = useState(savedSplit != null)
  const [resizing, setResizing] = useState(false)
  const [header, setHeader] = useState<HTMLDivElement | null>(null)
  const paneRef = useRef<HTMLDivElement>(null)
  const internalEditorRef = useRef<PythonEditorHandle>(null)
  const supportsOutput = kind === 'portfolio' || kind === 'account_notification' || kind === 'system_notification'
  const showOutputTabs = Boolean(onRun || showProblemsRef)
  const streams = (['stdout', 'stderr'] as const).filter((stream) => result?.output?.[stream])
  const hasOutput = streams.length > 0

  useImperativeHandle(showProblemsRef, () => () => {
    setActiveTab('problems')
    setProblemsOpen(true)
  }, [])

  useEffect(() => {
    if (inputError || result) {
      setActiveTab(inputError ? 'problems' : result?.valid && hasOutput ? 'output' : 'result')
      setProblemsOpen(true)
    }
  }, [inputError, result, hasOutput])

  const waitingForCode = skipEmptyChecks && !code.trim()
  const currentChecks = !waitingForCode && checks?.document === code ? checks : null
  const checking = !currentChecks || currentChecks.lsp.status === 'checking' || currentChecks.contract.status === 'checking'
  const listRef = useRef<HTMLDivElement>(null)
  const previousHeight = useRef(0)
  useLayoutEffect(() => {
    const list = listRef.current
    if (!list) { previousHeight.current = 0; return }
    if (checking) {
      previousHeight.current = list.offsetHeight
      return
    }
    const height = list.offsetHeight
    const from = previousHeight.current
    previousHeight.current = 0
    if (height < from && !window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
      const run = list.animate([{ height: `${from}px` }, { height: `${height}px` }], { duration: 200, easing: 'ease-out' })
      return () => run.cancel()
    }
  }, [checking, activeTab])
  const lspFailure = useErrorPresentation(currentChecks?.lsp.error)
  const contractFailure = useErrorPresentation(currentChecks?.contract.error)
  const checkFailed = (currentChecks?.lsp.status === 'failed' && lspFailure.local)
    || (currentChecks?.contract.status === 'failed' && contractFailure.local)
  const checkUnavailable = (currentChecks?.lsp.status === 'failed' && !lspFailure.local)
    || (currentChecks?.contract.status === 'failed' && !contractFailure.local)
  const quickFixFailure = useErrorPresentation(currentChecks?.quickFixError)
  const quickFixFailed = !!currentChecks?.quickFixError && quickFixFailure.local
  useEffect(() => { if ((checkFailed || quickFixFailed) && result == null) setProblemsOpen(true) }, [checkFailed, quickFixFailed, result])
  const outputTabs = [
    {
      value: 'problems' as const,
      label: '代码问题',
      badge: problems.length > 0 || checkFailed || quickFixFailed ? <span className="rounded-full bg-warn/15 px-1.5 text-[10px] tabular-nums text-warn">{problems.length || '!'}</span> : undefined,
    },
    { value: 'result' as const, label: '试跑结果' },
    ...(supportsOutput ? [{ value: 'output' as const, label: '输出' }] : []),
  ]
  const setResizingState = (value: boolean) => {
    setResizing(value)
    onResizeChange?.(value)
  }
  const splitAt = (clientY: number) => {
    const bounds = paneRef.current?.getBoundingClientRect()
    if (!bounds) return split
    const available = bounds.height - 5 - 36
    if (available <= 0) return split
    const minShare = Math.min(0.45, 36 / available)
    return Math.min(Math.max((bounds.bottom - clientY - 36 - 2.5) / available, minShare), 1 - minShare)
  }
  const currentSplit = () => {
    const available = (paneRef.current?.getBoundingClientRect().height ?? 0) - 41
    const panelHeight = paneRef.current?.querySelector('section[aria-label="代码检查"]')?.getBoundingClientRect().height ?? 0
    return available > 0 ? Math.max(0, panelHeight - 36) / available : split
  }
  const persistSplit = (value: number) => {
    setSplit(value)
    setCustomSplit(true)
    saveLayoutPreference(storageKey, value)
  }
  const fitProblems = activeTab === 'problems' && !customSplit && !resizing
  const rows = problemsOpen
    ? fitProblems
      ? 'minmax(0, 1fr) 5px 36px fit-content(40%)'
      : `minmax(0, ${1 - split}fr) 5px 36px minmax(0, ${split}fr)`
    : 'minmax(0, 1fr) 0px 36px minmax(0, 0fr)'
  const run = () => {
    if (!onRun || running || runDisabled || !code.trim()) return
    setActiveTab('result')
    setProblemsOpen(true)
    onRun()
  }

  return (
    <div ref={paneRef} className={`grid min-h-0 transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${resizing ? '!transition-none' : ''}`} style={{ gridTemplateRows: waitingForCode ? 'minmax(0, 1fr)' : rows }}>
      <div className="flex min-h-[420px] min-w-0 flex-col bg-code-bg md:min-h-0">
        <div ref={setHeader} className="h-8 flex-none" />
        <PythonFunctionEditor
          kind={kind}
          ref={(handle) => {
            internalEditorRef.current = handle
            if (typeof editorRef === 'function') editorRef(handle)
            else if (editorRef) editorRef.current = handle
          }}
          headerTarget={header}
          statusTarget={statusTarget}
          compactStatus={compactStatus}
          onChecks={(next) => {
            setChecks(next)
            // 两路检查分别返回。等本轮结束再替换列表，避免输入时反复折叠详情。
            if (next.lsp.status !== 'checking' && next.contract.status !== 'checking') {
              setProblems(previous => codeProblems(next, previous))
            }
            onChecks?.(next)
          }}
          layout="workbench"
          fill
          code={code}
          savedCode={savedCode}
          draftKey={draftKey}
          localOnly={localOnly}
          skipEmptyChecks={skipEmptyChecks}
          onChange={onChange}
          running={running}
          runDisabled={runDisabled || !onRun}
          stale={stale}
          result={result}
          onRun={run}
          workbenchTitle={title}
          workbenchDirty={dirty}
          docHref={docHref}
        />
      </div>
      {!waitingForCode && <ResizeHandle
        aria-label="调整代码与问题的高度" orientation="horizontal"
        value={split} min={0} max={0.8} step={-0.05}
        aria-valuetext={fitProblems ? '代码问题按内容高度展开' : `${Math.round(split * 100)}%`}
        disabled={!problemsOpen} title="拖动分配代码与问题的高度 · 双击恢复默认"
        className={problemsOpen ? 'block' : 'invisible'}
        valueAt={splitAt} keyboardValue={() => fitProblems ? currentSplit() : split}
        onChange={setSplit} onCommit={persistSplit} onReset={() => persistSplit(DEFAULT_SPLIT)}
        onResizeChange={setResizingState}
      />}
      {!waitingForCode && <PythonRunPanel
        kind="problems"
        title="代码检查"
        hideTitle={showOutputTabs}
        headerExtra={showOutputTabs && <Segmented size="sm" className="my-auto" value={activeTab} options={outputTabs} onChange={(tab) => { setActiveTab(tab); setProblemsOpen(true) }} />}
        statusOverride={inputError && !problemsOpen ? <span className="ml-auto self-center px-3 text-[12px] text-warn">请配置函数</span>
          : activeTab !== 'problems' ? <span className="ml-auto self-center px-3 text-[12px] text-ink-3">{running ? '试跑中…' : stale ? '上次试跑结果' : result ? (result.valid ? '试跑通过' : '试跑失败') : '尚未试跑'}</span>
          : <><span className="ml-auto min-w-0 truncate self-center px-3 text-[12px] text-ink-3">{localOnly ? '代码辅助需连接 Axile' : checkFailed ? '检查失败' : checkUnavailable ? '检查暂不可用' : quickFixFailed ? '快速修复暂不可用' : (currentChecks?.lsp.status === 'succeeded' || currentChecks?.lsp.status === 'disabled') && currentChecks?.contract.status === 'succeeded' ? '检查完成' : '检查中…'}</span>
            {problems.length > 0 && <CopyProblems problems={problems} disabled={checking} />}</>}
        contentOverride={(
          activeTab === 'problems' ? (
            <div className="-mx-3.5 -my-3 divide-y divide-line/60">
              {inputError && <p role="alert" className="flex items-start gap-2.5 px-3.5 py-2 text-[13px] text-warn">
                <TriangleAlert size={15} className="mt-0.5 flex-none" aria-hidden />
                {inputError}
              </p>}
              <div ref={listRef} className="divide-y divide-line/60" aria-busy={checking}>
                {(!checking || !problems.length) && <PythonCheckStatus checks={currentChecks} onRetry={() => internalEditorRef.current?.check()} onQuickFixRetry={() => internalEditorRef.current?.retryQuickFix()} />}
                {problems.map(problem => (
                  <div key={problem.key} inert={checking}>
                    <ProblemRow problem={problem} reveal={() => internalEditorRef.current?.revealLine(problem.line)}
                      toggle={() => setProblems(items => items.map(item => item.key === problem.key ? { ...item, open: !item.open } : item))} />
                  </div>
                ))}
              </div>
            </div>
          ) : (
            <div className="space-y-3">
              {stale && <p className="text-[12px] text-ink-3">代码已修改，以下为旧结果</p>}
              {running ? <p className="text-[13px] text-ink-3">试跑中…</p> : !result ? <p className="text-[13px] text-ink-3">尚未试跑</p> : activeTab === 'output' ? (
                hasOutput ? streams.map((stream) => (
                  <div key={stream}>
                    <h3 className="mb-1 font-mono text-[12px] text-ink-3">{stream}</h3>
                    <pre className="whitespace-pre-wrap wrap-break-word font-mono text-[13px] text-ink-2">{result.output?.[stream]}</pre>
                  </div>
                )) : <p className="text-[13px] text-ink-3">本次试跑无输出。</p>
              ) : (
                <>
                  {!stale && result.errorLine != null && <button type="button" className="text-[12px] text-accent" onClick={() => internalEditorRef.current?.revealLine(result.errorLine!)}>定位到第 {result.errorLine} 行</button>}
                  <PythonRunResultBody result={result} stale={stale}
                    editor={{ script: kind === 'portfolio' ? 'portfolio' : 'notification', errorLine: result.errorLine,
                      revealLine: line => internalEditorRef.current?.revealLine(line) }} />
                </>
              )}
            </div>
          )
        )}
        open={problemsOpen}
        onToggle={() => setProblemsOpen((open) => !open)}
        className="border-t border-line"
        running={running}
        result={result}
        stale={false}
        onRevealError={(line) => internalEditorRef.current?.revealLine(line)}
      />}
    </div>
  )
}
