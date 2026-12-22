import { useEffect } from 'react'
import { create } from 'zustand'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'

import { getBrokerCapabilities } from '@/lib/api/system'
import type { BrokerCapability, BrokerType } from '@/types/api'

interface BrokerCatalogState {
  brokers: BrokerCapability[] | null
  loading: boolean
  error: Error | null
  refresh: () => Promise<void>
}

let catalogController: AbortController | null = null

/** 后端运行时注册的交易接口目录。 */
export const useBrokerCatalogStore = create<BrokerCatalogState>((set) => ({
  brokers: null,
  loading: false,
  error: null,
  refresh: async () => {
    catalogController?.abort()
    const controller = new AbortController()
    catalogController = controller
    set({ loading: true, error: null })
    try {
      const brokers = await getBrokerCapabilities(controller.signal)
      if (!controller.signal.aborted) set({ brokers, loading: false })
    } catch (error) {
      if (!controller.signal.aborted) {
        set({ loading: false, error: error instanceof Error ? error : new Error(String(error)) })
      }
    }
  },
}))

/** 同步读取指定交易接口描述；未加载或未注册时返回 ``undefined``。 */
export function getBrokerDescriptor(broker_type: BrokerType | null | undefined): BrokerCapability | undefined {
  if (!broker_type) return undefined
  return useBrokerCatalogStore.getState().brokers?.find((item) => item.broker_type === broker_type)
}

/** 订阅指定交易接口描述。 */
export function useBrokerDescriptor(broker_type: BrokerType | null | undefined): BrokerCapability | undefined {
  return useBrokerCatalogStore((state) => state.brokers?.find((item) => item.broker_type === broker_type))
}

/** 同一市场的交易接口共享市场定义，信号账户按所选 ID 查找。 */
export function useMarket(id: string) {
  return useBrokerCatalogStore((state) => state.brokers?.find((item) => item.market?.id === id)?.market)
}

export function marketLabel(id: string): string {
  return useBrokerCatalogStore.getState().brokers?.find((item) => item.market?.id === id)?.market?.label ?? id
}

/** 在应用根加载一次交易接口目录，并使目录更新触发页面重渲染。 */
export function useBrokerCatalogSync(): void {
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const refresh = useBrokerCatalogStore((state) => state.refresh)
  useReadRecovery(refresh)
  useEffect(() => {
    if (brokers === null) void refresh()
  }, [brokers, refresh])
}
