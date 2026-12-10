import { useCallback, useEffect, useRef, useState } from 'react'
import { Segmented } from '@/components/ui/Segmented'
import { ArchiveAction } from '@/features/account/ArchiveAction'
import { getPortfolios } from '@/lib/api/portfolios'
import { usePolling } from '@/lib/hooks/usePolling'
import { withViewTransition } from '@/lib/viewTransition'
import { shanghaiLabel } from '@/features/history/costs'
import { useSearchParams, useViewTransitionState } from 'react-router'
import { Copy, LoaderCircle, Play, Plus, Trash2 } from 'lucide-react'
import { Link, useNavigate } from '@/components/ui/nav'
import { Card } from '@/components/ui/Card'
import { PinButton } from '@/components/ui/PinButton'
import { PinnedCardList } from '@/components/ui/PinnedCardList'
import { usePinnedCards } from '@/hooks/usePinnedCards'
import { Skeleton } from '@/components/ui/Skeleton'
import { Tooltip } from '@/components/ui/Tooltip'
import { IdentityHover } from '@/components/ui/IdentityHover'
import { ConfirmModal, type ConfirmSpec } from '@/components/ui/ConfirmModal'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { CreatePortfolioModal } from '@/features/portfolio/CreatePortfolioModal'
import { TargetChips } from '@/features/portfolio/TargetChips'
import { usePortfoliosTargets } from '@/features/portfolio/usePortfoliosTargets'
import { portfolioNameVtName } from '@/features/portfolio/viewTransition'
import { portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import {
  portfolioRollup,
  PORTFOLIO_ROLLUP_ICON,
  PORTFOLIO_ROLLUP_TEXT_CLASS,
} from '@/features/portfolio/portfolioRollup'
import { deletePortfolio, refreshPortfolioTargetSnapshot, setPortfolioArchived } from '@/lib/api/portfolios'
import { getDashboard } from '@/lib/api/accounts'
import {
  formatTargetWeight,
  formatTargetUpdatedAt,
  portfolioTargetState,
  targetDirectionClass,
  type PortfolioTargetState,
} from '@/features/portfolio/portfolioCardSummary'
import { channelLabel } from '@/features/dashboard/display'
import { useDomainStore } from '@/stores/domain'
import { useChannelCatalogStore } from '@/stores/channels'
import { useToastStore } from '@/stores/ui'
import type { AccountDashboardItem, PortfolioLite } from '@/types/api'

/** 组合列表 /portfolios —— 组合的「家」，保证每个组合始终可达 + 管理入口。 */
function CurrentPortfolios() {
  const navigate = useNavigate()
  const toast = useToastStore((s) => s.toast)
  const [confirm, setConfirm] = useState<ConfirmSpec | null>(null)
  const [deleteError, setDeleteError] = useState<Error | null>(null)
  const [blockedDeletion, setBlockedDeletion] = useState<{ portfolio: PortfolioLite; followers: AccountDashboardItem[] } | null>(null)
  const [checkingDelete, setCheckingDelete] = useState(false)
  const deleteCheckLock = useRef(false)
  const [archiving, setArchiving] = useState(false)
  const [archiveError, setArchiveError] = useState<Error | null>(null)
  const archiveLock = useRef(false)
  const [searchParams, setSearchParams] = useSearchParams()
  const [createMode, setCreateMode] = useState<'new' | PortfolioLite | null>(null)

  // 「新建组合」深链（侧栏 / 设置首页）：弹层打开后立即抹掉 ?new=1，不把弹层态留在历史里。
  useEffect(() => {
    if (searchParams.get('new') === '1') {
      setCreateMode('new')
      setSearchParams({}, { replace: true })
    }
  }, [searchParams, setSearchParams])

  const portfolios = useDomainStore((s) => s.portfolios)
  const accounts = useDomainStore((s) => s.accounts)
  const channels = useChannelCatalogStore((s) => s.channels)
  const portfoliosError = useDomainStore((s) => s.portfoliosError)
  const accountsError = useDomainStore((s) => s.accountsError)
  const refreshPortfolios = useDomainStore((s) => s.refreshPortfolios)

  const followersOf = (pid: number | null): AccountDashboardItem[] =>
    pid == null ? [] : (accounts ?? []).filter((a) => a.portfolio_id === pid)
  const blockedPortfolio = blockedDeletion?.portfolio
  const blockedFollowers = blockedDeletion?.followers ?? []

  const archiveBlockedPortfolio = async () => {
    if (blockedPortfolio?.id == null || archiveLock.current) return
    archiveLock.current = true
    setArchiving(true)
    setArchiveError(null)
    try {
      await setPortfolioArchived(blockedPortfolio.id, true)
      toast('组合已归档')
      setBlockedDeletion(null)
      void refreshPortfolios()
    } catch (error) {
      setArchiveError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      archiveLock.current = false
      setArchiving(false)
    }
  }

  const askDelete = async (p: PortfolioLite) => {
    if (p.id == null || accounts == null || accountsError || deleteCheckLock.current) return
    deleteCheckLock.current = true
    setCheckingDelete(true)
    setDeleteError(null)
    try {
      const archived = await getDashboard(undefined, true)
      const { accounts: currentAccounts, accountsError: currentError } = useDomainStore.getState()
      if (currentAccounts == null || currentError) throw currentError ?? new Error('绑定关系暂不可用，请稍后重试')
      const followers = [...currentAccounts, ...archived.data].filter(account => account.portfolio_id === p.id)
      if (followers.length > 0) {
        setArchiveError(null)
        setBlockedDeletion({ portfolio: p, followers })
        return
      }
    } catch (error) {
      setDeleteError(error instanceof Error ? error : new Error(String(error)))
      return
    } finally {
      deleteCheckLock.current = false
      setCheckingDelete(false)
    }
    setConfirm({
      title: '删除组合',
      body: `删除「${p.name}」。此操作不可撤销。`,
      okText: '删除',
      danger: true,
      onConfirm: async () => {
        setDeleteError(null)
        try {
          await deletePortfolio(p.id!)
          toast('组合已删除')
          void refreshPortfolios()
        } catch (e) {
          setDeleteError(e instanceof Error ? e : new Error(String(e)))
        }
      },
    })
  }

  const { pins, listRef, togglePin } = usePinnedCards('axile-pinned-portfolios')

  // 目标快照页面层统一拉取：卡片目标态与页头判词同一份派生结果，不各自为政。
  const targetFetches = usePortfoliosTargets((portfolios ?? []).map(p => p.id))
  const isPinned = (p: PortfolioLite) => p.id != null && pins.has(p.id)
  const list = [...(portfolios ?? [])].sort((a, b) => Number(isPinned(b)) - Number(isPinned(a)))
  const targetStates = list.map((p): PortfolioTargetState =>
    p.id == null
      ? { kind: 'uncalculated' }
      : portfolioTargetState(
          targetFetches[p.id]?.snapshot ?? null,
          targetFetches[p.id]?.loading ?? true,
          targetFetches[p.id]?.error ?? null,
          !!targetFetches[p.id]?.error,
        ),
  )
  const targetsReady = list.every((p) => p.id == null || (targetFetches[p.id] !== undefined && !targetFetches[p.id].loading))
  const unboundCount = accounts != null && !accountsError
    ? list.filter((p) => followersOf(p.id).length === 0).length
    : null
  const rollup = portfolioRollup({ total: list.length, targetStates, unboundCount, targetsReady })
  const onlyArchivedFollowers = blockedFollowers.length > 0 && blockedFollowers.every(account => account.archived_at)

  return <>
    <span className={`inline-flex items-center gap-1.5 text-[17px] font-[640] ${PORTFOLIO_ROLLUP_TEXT_CLASS[rollup.key]}`}>
      {rollup.text !== '组合' && rollup.key !== 'todo' && <span aria-hidden>{PORTFOLIO_ROLLUP_ICON[rollup.key]}</span>}
      {rollup.text}
    </span>
    <button
      type="button"
      onClick={() => setCreateMode('new')}
      className="inline-flex cursor-pointer items-center gap-1.5 rounded-chip border border-line px-3 py-1.5 text-[13px] text-ink-2 transition-colors duration-150 hover:border-border-strong hover:text-ink-1 motion-reduce:transition-none"
    >
      <Plus size={14} aria-hidden />新建组合
    </button>

    <div className="mt-2 w-full">
      {portfolios == null && !portfoliosError && (
        <div className="grid grid-cols-[repeat(auto-fill,minmax(min(100%,360px),1fr))] gap-4">
          {Array.from({ length: 2 }, (_, index) => (
            <Card key={index} className="px-6 py-4" aria-busy="true">
              <div className="flex items-center gap-3">
                <Skeleton className="h-5 w-32" />
                <Skeleton className="h-5 w-16" />
                <Skeleton className="ml-auto h-8 w-16" />
              </div>
              <div className="mt-3 grid grid-cols-3 gap-3 border-t border-line pt-3">
                {Array.from({ length: 3 }, (_, metric) => <Skeleton key={metric} className="h-9 w-full" />)}
              </div>
              <Skeleton className="mt-3 h-10 w-full" />
              <div className="mt-3 border-t border-line pt-3"><Skeleton className="h-6 w-2/3" /></div>
            </Card>
          ))}
        </div>
      )}
      <ErrorNotice intent="read"
        title={portfolios == null ? '组合加载失败' : '组合更新失败'}
        error={portfoliosError} hasData={portfolios != null}
        variant={portfolios == null ? 'section' : 'stale'}
        onRetry={refreshPortfolios}
      />
      <ErrorNotice intent="mutation" title="删除组合失败" error={deleteError} variant="mutation" />

      {portfolios != null && list.length === 0 && (
        <Card className="p-8 text-center">
          <p className="text-[16px] font-[620]">还没有组合</p>
          <p className="mt-2 text-[15px] text-ink-2">组合是「交易什么」的来源，可被多个账户复用。</p>
          <button
            type="button"
            onClick={() => setCreateMode('new')}
            className="mt-6 inline-flex cursor-pointer items-center gap-1.5 rounded-chip bg-accent-solid px-4 py-2 text-[14px] font-medium text-on-accent transition-colors duration-150 hover:underline motion-reduce:transition-none"
          >
            <Plus size={14} aria-hidden />新建组合
          </button>
        </Card>
      )}

      {list.length > 0 && (
        <PinnedCardList listRef={listRef} pinnedCount={list.filter(isPinned).length}
          columns="grid-cols-[repeat(auto-fill,minmax(min(100%,360px),1fr))]">
          {list.map((p, index) => {
            const targetFetch = p.id == null ? undefined : targetFetches[p.id]
            const contextChannel = accounts?.find((account) => account.account_id === targetFetch?.snapshot?.context_account_id)?.trade_channel
            return <div key={p.id} data-pin-id={p.id} className="relative min-w-0">
              <PortfolioCard p={p} pinned={isPinned(p)} onTogglePin={togglePin}
                targetState={targetStates[index]} targetFetch={targetFetch}
                quantityUnit={portfolioQuantityUnit(channels ?? [], p.market, contextChannel)}
                followers={followersOf(p.id)} accountsReady={accounts != null} accountsError={accountsError} checkingDelete={checkingDelete} onDelete={askDelete} onDuplicate={setCreateMode} />
            </div>
          })}
        </PinnedCardList>
      )}

      <CreatePortfolioModal
        open={createMode != null}
        duplicateFrom={createMode === 'new' ? null : createMode}
        onClose={() => setCreateMode(null)}
        onCreated={(created) => {
          setCreateMode(null)
          if (created.id != null) navigate(`/portfolios/${created.id}/edit`)
        }}
      />
      <ConfirmModal spec={confirm} onClose={() => setConfirm(null)} />
      {blockedPortfolio && <CenteredModal open title="无法删除组合" onClose={() => setBlockedDeletion(null)} closeDisabled={archiving}
        footer={onlyArchivedFollowers && <div className="flex justify-end border-t border-line px-[22px] py-4">
          <button type="button" disabled={archiving} onClick={() => void archiveBlockedPortfolio()}
            className="cursor-pointer rounded-lg bg-ink-1 px-4 py-2 text-sm text-surface focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:opacity-40">
            {archiving ? '归档中…' : '归档组合'}
          </button>
        </div>}>
        <p className="text-sm text-ink-2">以下{onlyArchivedFollowers ? '已归档' : ''}账户仍绑定「{blockedPortfolio.name}」：</p>
        <ul className="my-3 space-y-2">
          {blockedFollowers.map(account => <li key={account.account_id}>
            <PortfolioFollowerLink account={account} showId />
          </li>)}
        </ul>
        <p className="mb-4 text-sm text-ink-2">{onlyArchivedFollowers
          ? '建议归档组合，保留配置与绑定。'
          : '请先在未归档账户中改绑或解绑。'}</p>
        <ErrorNotice intent="mutation" title="归档组合失败" error={archiveError} variant="compact" />
      </CenteredModal>}
    </div>
  </>
}

/** 组合列表卡。抽成组件以便每卡独立用 useViewTransitionState 挂共享名（共享元素 FLIP）。目标态由页面层统一取数后传入。 */
function PortfolioCard({
  p,
  pinned,
  onTogglePin,
  targetState,
  targetFetch,
  quantityUnit,
  followers,
  accountsReady,
  accountsError,
  checkingDelete,
  onDelete,
  onDuplicate,
}: {
  p: PortfolioLite
  pinned: boolean
  onTogglePin: (id: number) => void
  targetState: PortfolioTargetState
  targetFetch?: import('@/features/portfolio/usePortfoliosTargets').PortfolioTargetFetch
  quantityUnit: string
  followers: AccountDashboardItem[]
  accountsReady: boolean
  accountsError: Error | null
  checkingDelete: boolean
  onDelete: (p: PortfolioLite) => void
  onDuplicate: (p: PortfolioLite) => void
}) {
  const navigate = useNavigate()
  const toast = useToastStore((s) => s.toast)
  const [running, setRunning] = useState(false)
  const [runError, setRunError] = useState<Error | null>(null)
  const runLock = useRef(false)
  const runPortfolio = async () => {
    if (p.id == null || runLock.current) return
    runLock.current = true
    setRunning(true)
    setRunError(null)
    try {
      await refreshPortfolioTargetSnapshot(p.id)
      await targetFetch?.refresh()
      toast(`「${p.name}」组合函数执行完成`)
    } catch (cause) {
      setRunError(cause instanceof Error ? cause : new Error(String(cause)))
    } finally {
      runLock.current = false
      setRunning(false)
    }
  }
  const to = `/portfolios/${p.id}/edit`
  // 仅「正在跳去本组合工作台」时给组合名挂共享名，与工作台标题槽配对做平移放大。
  const nameVt = useViewTransitionState(to)
  return (
    <Card
      className="flex h-full min-w-0 flex-col px-6 py-4"
      onClick={() => navigate(to)}
    >
      <div className="flex min-w-0 items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <IdentityHover name={p.name} id={p.id} kind="组合" createdAt={p.created_at}>
            <Link
              to={to}
              aria-label={`编辑组合：${p.name}`}
              onClick={(event) => event.stopPropagation()}
              className="block rounded-sm text-[16px] leading-snug font-[620] [overflow-wrap:anywhere] hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
              style={nameVt && p.id != null ? { viewTransitionName: portfolioNameVtName(p.id) } : undefined}
            >
              {p.name}
            </Link>
          </IdentityHover>
          <div className="mt-1 flex flex-wrap items-center gap-x-2 text-[12px] text-ink-3">
            <span>{p.market}</span>
            {accountsReady && !accountsError && followers.length === 0 && <span>未绑定</span>}
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1" onClick={(e) => e.stopPropagation()}>
          {p.id != null && <PinButton label="置顶组合" name={p.name} pinned={pinned} onToggle={() => onTogglePin(p.id!)} />}
          <Tooltip content={running ? '正在执行组合函数…' : '执行组合函数并更新目标快照'}>
            <button
              type="button"
              aria-label={running ? '正在执行组合函数' : '执行组合函数'}
              aria-busy={running}
              disabled={running || p.id == null}
              className="grid h-8 w-8 cursor-pointer place-items-center rounded-lg border border-line text-ink-2 transition-colors duration-150 enabled:hover:border-ink-3/40 enabled:hover:text-ink-1 disabled:cursor-not-allowed disabled:opacity-45 motion-reduce:transition-none"
              onClick={() => void runPortfolio()}
            >
              {running ? <LoaderCircle size={14} className="animate-spin motion-reduce:animate-none" aria-hidden /> : <Play size={14} aria-hidden />}
            </button>
          </Tooltip>
          <Tooltip content="复制组合">
            <button
              type="button"
              aria-label={`复制组合：${p.name}`}
              disabled={p.id == null}
              className="grid h-8 w-8 cursor-pointer place-items-center rounded-lg border border-line text-ink-2 enabled:hover:border-ink-3/40 enabled:hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-not-allowed disabled:opacity-45"
              onClick={() => onDuplicate(p)}
            >
              <Copy size={14} aria-hidden />
            </button>
          </Tooltip>
          {p.id != null && <ArchiveAction kind="portfolio" id={p.id} name={p.name} iconOnly
            className="grid h-8 w-8 cursor-pointer place-items-center rounded-lg border border-line text-ink-2 enabled:hover:border-warn/55 enabled:hover:bg-warn-soft enabled:hover:text-warn focus-visible:border-warn/55 focus-visible:bg-warn-soft focus-visible:text-warn disabled:cursor-not-allowed disabled:opacity-45"
            onChanged={() => useDomainStore.getState().refreshPortfolios()} />}
          <Tooltip content={checkingDelete ? '正在确认绑定关系…' : accountsReady && !accountsError ? '删除组合' : '绑定关系确认后才能删除'}>
            <button
              type="button"
              aria-label="删除组合"
              className="grid h-8 w-8 cursor-pointer place-items-center rounded-lg border border-line text-ink-2 enabled:hover:border-warn/55 enabled:hover:bg-warn-soft enabled:hover:text-warn focus-visible:border-warn/55 focus-visible:bg-warn-soft focus-visible:text-warn disabled:cursor-not-allowed disabled:opacity-45"
              disabled={checkingDelete || !accountsReady || Boolean(accountsError)}
              aria-busy={checkingDelete}
              onClick={() => onDelete(p)}
            >
              <Trash2 size={14} aria-hidden />
            </button>
          </Tooltip>
        </div>
      </div>

      <TargetSummary state={targetState} quantityUnit={quantityUnit} />
      <div onClick={(event) => event.stopPropagation()}>
        <ErrorNotice intent="mutation" title="组合函数执行失败" error={runError} variant="compact" contextKey={p.id ?? undefined} onRetry={running ? undefined : () => void runPortfolio()} />
      </div>
      <div onClick={(event) => event.stopPropagation()}><ErrorNotice intent="read" title={`${p.name} 目标读取失败`} error={targetFetch?.error} hasData={targetFetch?.snapshot != null} evidence={[{ label: '组合 ID', value: String(p.id) }]} variant={targetFetch?.snapshot ? 'stale' : 'compact'} updatedAt={targetFetch?.updatedAt} onRetry={targetFetch?.refresh} contextKey={p.id ?? undefined} /></div>

      <div className="mt-auto min-w-0 pt-3">
        <div className={`min-w-0 border-t border-line pt-3 text-[13.5px] text-ink-3 ${accountsReady && !accountsError && followers.length === 0 ? 'hidden' : ''}`}>
          <div className="grid min-w-0 gap-2">
            {accountsError ? (
              <span>绑定关系暂不可用</span>
            ) : !accountsReady ? (
              <Skeleton className="h-7 w-36" />
            ) : (
              followers.map((follower) => <PortfolioFollowerLink key={follower.account_id} account={follower} />)
            )}
          </div>
        </div>
        <div className={`min-w-0 ${accountsReady && !accountsError && followers.length === 0 ? 'border-t border-line pt-3' : 'pt-2.5'}`}>
          <TargetTimestamp state={targetState} snapshot={targetFetch?.snapshot} />
        </div>
      </div>
    </Card>
  )
}

function TargetSummary({ state, quantityUnit }: { state: PortfolioTargetState; quantityUnit: string }) {
  if (state.kind === 'loading') {
    return (
      <div className="mt-3 grid grid-cols-3 gap-5 border-t border-line pt-3" aria-busy="true" aria-label="正在读取组合目标">
        {Array.from({ length: 3 }, (_, index) => (
          <div key={index}><Skeleton className="h-3 w-14" /><Skeleton className="mt-2 h-4 w-20" /></div>
        ))}
        <div className="col-span-3 mt-1.5 flex gap-1.5" aria-hidden="true">
          {Array.from({ length: 4 }, (_, index) => (
            <Skeleton key={index} className="h-6 w-28" />
          ))}
        </div>
      </div>
    )
  }

  if (state.kind === 'unavailable' || state.kind === 'uncalculated') {
    const text = state.kind === 'unavailable'
      ? '目标暂不可用'
      : '尚无目标快照'
    return (
      <div className="mt-3 flex min-h-[62px] items-center border-t border-line pt-3">
        <span className="text-[14px] text-ink-3">{text}</span>
      </div>
    )
  }

  const summary = state.kind === 'empty'
    ? { mode: state.mode, activeCount: 0, grossExposure: 0, netExposure: 0, entries: [] }
    : state.summary
  return (
    <div className="mt-3 border-t border-line pt-3">
      {summary.mode === 'quantity' ? <div className="flex items-baseline justify-between gap-3">
        <span className="text-[14px] font-[550] text-ink-2">目标持仓</span>
        <span className="text-[12.5px] text-ink-3">{summary.activeCount} 个品种</span>
      </div> : <div className="grid grid-cols-3 gap-3">
        <Metric label="目标品种" value={`${summary.activeCount} 个`} quiet />
        <Metric label="总敞口" value={formatTargetWeight(summary.grossExposure, false)} />
        <Metric label="净敞口" value={formatTargetWeight(summary.netExposure)} valueClass={targetDirectionClass(summary.netExposure)} />
      </div>}
      {state.kind === 'ready' && <TargetChips entries={summary.entries} quantityUnit={quantityUnit} />}
    </div>
  )
}

function Metric({
  label,
  value,
  valueClass = 'text-ink-1',
  quiet = false,
}: {
  label: string
  value: string
  valueClass?: string
  quiet?: boolean
}) {
  return (
    <div className="min-w-0">
      <div className="text-[12.5px] text-ink-3">{label}</div>
      <div className={`mt-0.5 truncate ${quiet ? 'text-[14.5px] font-[580]' : 'text-[16px] font-[640]'} ${valueClass}`}>{value}</div>
    </div>
  )
}

function TargetTimestamp({ state, snapshot }: {
  state: PortfolioTargetState
  snapshot?: import('@/types/api').TargetWeightSnapshot | null
}) {
  const accounts = useDomainStore((store) => store.accounts)
  const contextId = snapshot?.context_account_id
  const context = contextId == null ? '无账户' : accounts?.find(account => account.account_id === contextId)?.name ?? `#${contextId}`
  if (state.kind !== 'ready' && state.kind !== 'empty') {
    return <span className="text-[12.5px] text-ink-3">{state.kind === 'loading' ? '正在读取目标…' : state.kind === 'unavailable' ? '目标暂不可用' : '尚未计算'}</span>
  }
  return (
    <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5 text-[12px] leading-relaxed text-ink-3">
      <div>目标计算于 {formatTargetUpdatedAt(state.calculatedAt)}</div>
      <div className="[overflow-wrap:anywhere]">计算上下文：{context}</div>
    </div>
  )
}

function PortfolioFollowerLink({ account, showId = false }: { account: AccountDashboardItem; showId?: boolean }) {
  const to = `/accounts/${account.account_id}`
  const transitioning = useViewTransitionState(to)
  return (
    <Link
      to={to}
      className="-m-1 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 rounded-md p-1 text-inherit hover:bg-fill focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
      onClick={(event) => event.stopPropagation()}
      aria-label={`查看账户 ${account.name}，${channelLabel(account.trade_channel, account.market)}`}
    >
      <span
        className="min-w-0 text-[14px] font-[580] text-ink-1 [overflow-wrap:anywhere]"
        style={transitioning ? { viewTransitionName: `account-name-${account.account_id}` } : undefined}
      >
        {account.name}
      </span>
      {showId && <span className="text-[12px] text-ink-3">#{account.account_id}{account.archived_at ? ' · 已归档' : ''}</span>}
      <span className="text-[12px] text-ink-3" style={transitioning ? { viewTransitionName: `account-channel-${account.account_id}` } : undefined}>
        {channelLabel(account.trade_channel, account.market)}
      </span>
    </Link>
  )
}


/** 归档组合只读，不挂载当前组合的运行与复制入口。 */
export function PortfoliosPage() {
  const [params, setParams] = useSearchParams()
  const archived = params.get('archived') === '1'
  const refresh = useDomainStore(s => s.refreshPortfolios)
  const archive = usePolling(useCallback((signal: AbortSignal) => getPortfolios(signal, 'archived'), []), {
    queryKey: 'archived-portfolios', intervalMs: 0, enabled: archived,
  })
  return <section className="flex flex-wrap items-center gap-x-3 gap-y-2">
    <Segmented value={archived ? 'archived' : 'current'} size="sm" ariaLabel="组合范围"
      options={[{ value: 'current', label: '当前' }, { value: 'archived', label: '已归档' }]}
      onChange={value => withViewTransition(() => { const next = new URLSearchParams(params); if (value === 'archived') next.set('archived', '1'); else next.delete('archived'); setParams(next) })} />
    {!archived ? <CurrentPortfolios /> : <div className="mt-2 w-full space-y-3">
      <ErrorNotice intent="read" title="已归档组合加载失败" error={archive.error} onRetry={archive.refresh} />
      {archive.loading && <p className="text-sm text-ink-2">加载已归档组合…</p>}
      {archive.data?.data.length === 0 && <p className="text-sm text-ink-2">没有已归档组合。</p>}
      {archive.data?.data.map(portfolio => <Card key={portfolio.id} className="flex flex-wrap items-center justify-between gap-3 p-5">
        <div><Link to={`/portfolios/${portfolio.id}/edit`} className="font-semibold hover:text-accent">{portfolio.name}</Link>
          <p className="mt-1 text-sm text-ink-2">归档于 {shanghaiLabel(portfolio.archived_at!)}</p></div>
        {portfolio.id != null && <ArchiveAction kind="portfolio" id={portfolio.id} name={portfolio.name} archivedAt={portfolio.archived_at}
          onChanged={async () => { await refresh(); await archive.refresh() }} />}
      </Card>)}
    </div>}
  </section>
}
