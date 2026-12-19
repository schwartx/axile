import { useEffect } from 'react'
import { create } from 'zustand'
import { getPortfolios } from '@/lib/api/portfolios'
import type { AccountOverview, AccountLink, PortfolioLite } from '@/types/api'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'

interface DomainState {
  accountIds: number[] | null
  archived: AccountLink[] | null
  accounts: AccountOverview[] | null
  accountsError: Error | null
  portfolios: PortfolioLite[] | null
  /** 组合列表最近一次加载错误；保留旧数据，冷拉失败时供页面重试。 */
  portfoliosError: Error | null
  refreshPortfolios: () => Promise<void>
}

let portfoliosCtrl: AbortController | null = null

export const useDomainStore = create<DomainState>((set) => ({
  accountIds: null,
  accounts: null,
  portfolios: null,
  archived: null,
  accountsError: null,
  portfoliosError: null,

  refreshPortfolios: async () => {
    portfoliosCtrl?.abort()
    const ctrl = new AbortController()
    portfoliosCtrl = ctrl
    try {
      const res = await getPortfolios(ctrl.signal)
      if (ctrl.signal.aborted) return
      set({ portfolios: res.data, portfoliosError: null })
    } catch (error) {
      if (ctrl.signal.aborted) return
      set({ portfoliosError: error instanceof Error ? error : new Error(String(error)) })
    }
  },
}))

export function useDomainSync() {
  const refreshPortfolios = useDomainStore((s) => s.refreshPortfolios)
  useReadRecovery(refreshPortfolios)
  useEffect(() => { void refreshPortfolios() }, [refreshPortfolios])
}
