import { signalFunctions } from '@/features/account/useAccountNavigation'
import { useId, useRef, useState, type ReactNode } from 'react'
import { ChoiceGroup } from '@/components/ui/ChoiceGroup'
import { ConnectionField } from '@/components/ui/ConnectionField'
import type { PythonEditorHandle } from '@/components/ui/PythonFunctionEditor'
import { PythonWorkbenchPane } from '@/components/ui/PythonWorkbenchPane'
import { Skeleton, SkeletonLines } from '@/components/ui/Skeleton'
import { useBrokerCatalogStore } from '@/stores/brokers'
import { SignalFuturesConnection } from './SignalFuturesConnection'
import { SignalGmConnection } from './SignalGmConnection'
import { SignalQuoteTest } from './SignalQuoteTest'
import { SignalSetupColumns } from './SignalSetupColumns'
import { signalQuoteOptions, TUSHARE_API_URL, TUSHARE_URL_CONSTRAINTS, type SignalDraft, type SignalQuoteErrors } from './signalData'

function QuoteSourceSkeleton({ kind, onDone }: { kind: SignalDraft['quoteKind']; onDone: () => void }) {
  return <div aria-hidden onAnimationEnd={onDone}
    className="pointer-events-none absolute inset-0 z-10 overflow-hidden bg-canvas motion-safe:animate-[panel-fade-in_180ms_ease-out_reverse_both] motion-reduce:hidden">
    {kind === 'custom' ? (
      <div className="flex h-full flex-col overflow-hidden rounded-[8px] border border-line bg-code-bg">
        <div className="flex h-8 shrink-0 items-center border-b border-line bg-surface px-3"><Skeleton className="h-3 w-20" /></div>
        <SkeletonLines rows={5} className="w-2/3 p-4" />
        <div className="mt-auto flex h-9 shrink-0 items-center border-t border-line bg-surface px-3"><Skeleton className="h-3 w-24" /></div>
      </div>
    ) : (
      <div className="grid gap-3">
        <Skeleton className="h-[67px]" />
        {(kind === 'tushare' || kind === 'tq') && <Skeleton className="h-[67px]" />}
        {kind === 'gm' && <>
          <Skeleton className="h-4 w-28" />
          <Skeleton className="h-44" />
          <Skeleton className="h-20" />
        </>}
      </div>
    )}
  </div>
}

export function SignalSources({ editorOnly, functionEntry, value, onChange, identity, savedQuoteCode, market, exampleSymbols = [], quoteHeading, quoteFooter, quoteErrors, onValidateQuotes }: {
  editorOnly?: boolean
  functionEntry?: ReactNode
  value: SignalDraft
  onChange: (draft: SignalDraft) => void
  identity: string
  savedQuoteCode: string
  market: string
  exampleSymbols?: string[]
  quoteHeading?: ReactNode
  quoteFooter?: ReactNode
  quoteErrors?: SignalQuoteErrors
  onValidateQuotes?: () => boolean
}) {
  const [skeletonKind, setSkeletonKind] = useState<SignalDraft['quoteKind']>('')
  const [frontHint, setFrontHint] = useState<string | null>(null)
  const quoteEditor = useRef<PythonEditorHandle>(null)
  const [quoteEditorStatus, setQuoteEditorStatus] = useState<HTMLDivElement | null>(null)
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const sourceErrorId = useId()
  const custom = value.quoteKind === 'custom'
  const update = (next: Partial<SignalDraft>) => onChange({ ...value, ...next })
  const quoteFields = value.quoteKind && (
    <div key={value.quoteKind} className={`relative isolate grid min-w-0 gap-3 min-h-0 flex-1 ${custom ? 'grid-rows-[minmax(0,1fr)] max-lg:min-h-72' : 'content-start overflow-y-auto'}`}>
      {value.quoteKind === 'gm' && <SignalGmConnection draft={value} errors={quoteErrors} onChange={update} />}
      {value.quoteKind === 'broker' && <div className="grid gap-1.5 border-t border-line pt-4">
        <h2 className="text-base font-semibold text-ink-1">公共行情</h2>
        <p className="text-sm text-ink-2">自动读取最新价、标记价和盘口。持仓期间自动补取资金费。选择来源账户时沿用该账户的网络和代理。</p>
      </div>}
      {(value.quoteKind === 'ctp' || value.quoteKind === 'tq') && <SignalFuturesConnection
        broker_type={value.quoteKind} draft={value} onChange={update}
        errors={{ ...quoteErrors, md_front: quoteErrors?.md_front ?? frontHint }} />}
      {value.quoteKind === 'tushare' && <div className="grid min-w-0 gap-3">
        <ConnectionField label="Tushare Token" kind="secret" required error={quoteErrors?.tushareToken}
          value={value.tushareToken} onChange={(tushareToken) => update({ tushareToken })} />
        <ConnectionField label="API URL" kind="endpoint" placeholder={TUSHARE_API_URL} constraints={TUSHARE_URL_CONSTRAINTS}
          error={quoteErrors?.tushareUrl} value={value.tushareUrl} onChange={(tushareUrl) => update({ tushareUrl })} />
      </div>}
      {value.quoteKind === 'custom' && (
        <div className="grid min-h-0 min-w-0 grid-rows-[minmax(0,1fr)_auto] overflow-hidden rounded-[8px] border border-line">
          <PythonWorkbenchPane docHref={signalFunctions.quotes.docs} kind="signal_quotes" title="行情函数" code={value.quoteCode} savedCode={savedQuoteCode}
            draftKey={`${identity}:quotes`} storageKey="axile.signalQuotes.editorSplit"
            onChange={(quoteCode) => update({ quoteCode })} editorRef={quoteEditor} statusTarget={quoteEditorStatus} compactStatus={false}
            running={false} stale={false} result={null} inputError={quoteErrors?.quoteCode} />
          <div ref={setQuoteEditorStatus} />
        </div>
      )}
      {skeletonKind === value.quoteKind && <QuoteSourceSkeleton kind={value.quoteKind}
        onDone={() => setSkeletonKind((current) => current === value.quoteKind ? '' : current)} />}
    </div>
  )
  return <div className="flex min-h-0 min-w-0 flex-1 flex-col gap-3">
    {!editorOnly && <div className="flex shrink-0 flex-wrap items-start justify-between gap-4">
      {quoteHeading}
      <div className="ml-auto grid min-w-0 justify-items-end">
        <ChoiceGroup variant="compact" ariaLabel="行情来源" value={value.quoteKind}
          className="flex-wrap justify-end" invalid={Boolean(quoteErrors?.quoteKind)}
          describedBy={quoteErrors?.quoteKind ? sourceErrorId : undefined}
          onChange={(quoteKind) => {
            if (quoteKind === value.quoteKind) return
            setSkeletonKind(window.matchMedia('(prefers-reduced-motion: reduce)').matches ? '' : quoteKind)
            update({ quoteKind })
          }}
          options={signalQuoteOptions(market, brokers ?? [])} />
        {quoteErrors?.quoteKind && <p id={sourceErrorId} role="alert" className="mt-1 text-xs text-warn">{quoteErrors.quoteKind}</p>}
      </div>
    </div>}
    {custom && functionEntry ? functionEntry : <SignalSetupColumns footer={quoteFooter} sidebar={value.quoteKind && (
      <SignalQuoteTest key={value.quoteKind} draft={value} examples={exampleSymbols} onValidate={onValidateQuotes}
        onFrontHint={value.quoteKind === 'ctp' && value.quoteAccountId == null ? setFrontHint : undefined}
        onReveal={line => quoteEditor.current?.revealLine(line)} />
    )}>{quoteFields}</SignalSetupColumns>}
  </div>
}
