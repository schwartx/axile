/** 系统 / 诊断类接口。 */
import { apiGet } from '@/lib/api/client'
import type {
  AlgorithmInfo,
  ChannelCapability,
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
type ChannelMetadata = Omit<ChannelCapability, 'futures_close'> & {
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

/** 渠道只携带策略配置，所有期货渠道共用一份规则表。 */
export async function getChannelCapabilities(signal?: AbortSignal): Promise<ChannelCapability[]> {
  const [channels, table] = await Promise.all([
    apiGet<ChannelMetadata[]>('/capabilities/channels', signal),
    apiGet<PresetTable>('/capabilities/futures-close-presets', signal),
  ])
  const presets = expandPresets(table)
  return channels.map(({ futures_close, units, ...channel }) => {
    if (futures_close && futures_close.preset_version !== table.version) throw new Error('期货平仓预设版本不一致')
    return {
      ...channel,
      futures_close: futures_close && { ...futures_close, presets },
      units: units.quantity_kind === 'base_asset' ? { ...units, quantity_label: '' } : units,
    }
  })
}

/** 使用账户保存时的渠道规则校验品种，返回规范代码。 */
export function validateAlgorithmScope(channel: string, code: string, signal?: AbortSignal): Promise<{ code: string }> {
  return apiGet(`/capabilities/channels/${encodeURIComponent(channel)}/algorithm-scope?code=${encodeURIComponent(code)}`, signal)
}

/** 已注册算法列表（内置 + 用户自定义）；渠道/槽位过滤在前端完成。 */
export function getAlgorithms(signal?: AbortSignal): Promise<AlgorithmInfo[]> {
  return apiGet<AlgorithmInfo[]>('/algorithms', signal)
}

export function getDirectories(path?: string, signal?: AbortSignal, algorithms = false): Promise<DirectoryListing> {
  const query = path ? `?path=${encodeURIComponent(path)}` : ''
  return apiGet<DirectoryListing>(`${algorithms ? '/algorithms/discover' : '/utils/directories'}${query}`, signal)
}
