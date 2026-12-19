import { useMemo } from 'react'
import { useSearchParams } from 'react-router'
import { ListToolbar } from '@/components/ListToolbar'
import { Card } from '@/components/ui/Card'
import { ArchiveAction } from '@/features/account/ArchiveAction'
import { shanghaiLabel } from '@/features/history/costs'
import { Plus } from 'lucide-react'
import { Link } from '@/components/ui/nav'
import { useChannelCatalogStore } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import { FleetView, FleetSkeleton, FleetSummary } from '@/features/dashboard/FleetView'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import type { AccountOverview } from '@/types/api'

/** 所有账户列表：不论几个账户都是稳定的舰队着陆页，点卡片进入单账户详情。 */
function CurrentAccounts({ accounts }: { accounts: AccountOverview[] | null }) {
  const channels = useChannelCatalogStore((store) => store.channels)
  const portfolios = useDomainStore((s) => s.portfolios)
  const error = useDomainStore((s) => s.accountsError)

  const nameMap = useMemo(() => {
    const m = new Map<number, string>()
    for (const p of portfolios ?? []) if (p.id != null) m.set(p.id, p.name)
    return m
  }, [portfolios])

  // 首次加载：无数据时才 loading / 报错；已有数据则一直渲染（失联降级由顶栏体现）。
  if (accounts == null) {
    if (error) return <ErrorNotice intent="read" title="账户加载失败" error={error} />
    return <FleetSkeleton />
  }

  if (accounts.length === 0) {
    return (
      <div className="rounded-card bg-card px-8 py-14 text-center">
        <p className="text-[17px] font-[650]">还没有账户</p>
        <p className="mt-2 text-[14.5px] leading-relaxed text-ink-2">
          连接交易所账户后，axile 会接管它的持仓目标与定时执行。
        </p>
        <Link
          to="/setup/acct/channel"
          className="mt-6 inline-flex items-center gap-1.5 rounded-chip bg-accent-solid px-4 py-2 text-[14px] font-medium text-on-accent transition-colors duration-150 hover:underline motion-reduce:transition-none"
        >
          <Plus size={14} aria-hidden />新建账户
        </Link>
      </div>
    )
  }

  return <FleetView items={accounts} portfolioNames={nameMap} channels={channels ?? []} />
}


/** 归档账户只读取目录，不启动实时账户订阅。 */
export function DashboardPage() {
  const [params] = useSearchParams()
  const archived = params.get('archived') === '1'
  const accounts = useDomainStore((s) => s.accounts)
  const archive = useDomainStore(s => s.archived)
  const complete = useDomainStore(s => s.accountIds?.length === s.accounts?.length && !s.accountsError)
  return <section>
    <ListToolbar kind="账户">
      {!archived && complete && accounts != null && accounts.length > 0 && <FleetSummary items={accounts} />}
    </ListToolbar>
    {!archived ? <CurrentAccounts accounts={accounts} /> : <div className="space-y-3">
      {archive === null && <p className="text-sm text-ink-2">加载已归档账户…</p>}
      {archive?.length === 0 && <p className="text-sm text-ink-2">没有已归档账户。</p>}
      {archive?.map(account => <Card key={account.account_id} className="flex flex-wrap items-center justify-between gap-3 p-5">
        <div><Link to={`/accounts/${account.account_id}`} className="font-semibold hover:text-accent">{account.name}</Link>
          <p className="mt-1 text-sm text-ink-2">归档于 {shanghaiLabel(account.archived_at!)}</p></div>
        <ArchiveAction kind="account" id={account.account_id} name={account.name} archivedAt={account.archived_at} />
      </Card>)}
    </div>}
  </section>
}
