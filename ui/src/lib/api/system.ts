/** 系统 / 诊断类接口。 */
import { apiGet } from '@/lib/api/client'
import type {
  AlgorithmInfo,
  BrokerCapability,
  DirectoryListing,
  FuturesCloseCapability,
} from '@/types/api'

/** 探测后端存活。`GET /utils/health-check/` 返回裸 `true`。 */
export function healthCheck(signal?: AbortSignal): Promise<boolean> {
  return apiGet<boolean>('/utils/health-check/', signal)
}

type PresetRow = [priority: 'Y' | 'T', yesterdayFee: string | null, todayFee: string | null]
type PresetTable = {
  version: string
  exchanges: Record<string, { can_choose: boolean; products: Record<string, PresetRow> }>
}
type BrokerMetadata = Omit<BrokerCapability, 'futures_close'> & {
  futures_close?: Omit<FuturesCloseCapability, 'presets'> | null
}

function expandPresets(table: PresetTable): FuturesCloseCapability['presets'] {
  return Object.entries(table.exchanges).flatMap(([exchange, { can_choose, products }]) =>
    Object.entries(products).map(([product, [priority, yesterday_fee, today_fee]]) => ({
      product, exchange, can_choose, yesterday_fee, today_fee,
      priority: priority === 'Y' ? 'yesterday_first' as const : 'today_first' as const,
    })),
  )
}

/** 交易接口只携带策略配置，所有期货交易接口共用一份规则表。 */
export async function getBrokerCapabilities(signal?: AbortSignal): Promise<BrokerCapability[]> {
  const [brokers, table] = await Promise.all([
    apiGet<BrokerMetadata[]>('/capabilities/brokers', signal),
    apiGet<PresetTable>('/capabilities/futures-close-presets', signal),
  ])
  const presets = expandPresets(table)
  return brokers.map(({ futures_close, units, ...broker }) => {
    if (futures_close && futures_close.preset_version !== table.version) throw new Error('期货平仓预设版本不一致')
    return {
      ...broker,
      futures_close: futures_close && { ...futures_close, presets },
      units: units.quantity_kind === 'base_asset' ? { ...units, quantity_label: '' } : units,
    }
  })
}

/** 使用账户保存时的交易接口规则校验品种，返回规范代码。 */
export function validateAlgorithmScope(broker_type: string, code: string, signal?: AbortSignal): Promise<{ code: string }> {
  return apiGet(`/capabilities/brokers/${encodeURIComponent(broker_type)}/algorithm-scope?code=${encodeURIComponent(code)}`, signal)
}

/** 已注册算法列表（内置 + 用户自定义）；交易接口/槽位过滤在前端完成。 */
export function getAlgorithms(signal?: AbortSignal): Promise<AlgorithmInfo[]> {
  return apiGet<AlgorithmInfo[]>('/algorithms', signal)
}

export function getDirectories(path?: string, signal?: AbortSignal, algorithms = false): Promise<DirectoryListing> {
  const query = path ? `?path=${encodeURIComponent(path)}` : ''
  return apiGet<DirectoryListing>(`${algorithms ? '/algorithms/discover' : '/utils/directories'}${query}`, signal)
}
