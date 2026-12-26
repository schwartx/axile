import { errorOperation, type Operation } from '@/lib/api/operation'

export interface ErrorEvidence {
  label: string
  value: string
  prefix?: string
  structured?: object
}

export interface ErrorInfo {
  message: string
  evidence: ErrorEvidence[]
  operation?: Operation
}

/** 格式化已选定的业务字段。 */
export function errorValueText(value: unknown): string {
  if (typeof value === 'string') return value
  try { return JSON.stringify(value, (_key, item) => ['bigint', 'undefined', 'function', 'symbol'].includes(typeof item) || (typeof item === 'number' && !Number.isFinite(item)) ? String(item) : item, 2) ?? String(value) }
  catch { return String(value) }
}

/** 判断浏览器 fetch 是否在收到 HTTP 响应前失败。 */
export function isConnectionError(error: unknown): boolean {
  if (!(error instanceof TypeError)) return false
  return ['Failed to fetch', 'Load failed', 'NetworkError when attempting to fetch resource.'].includes(error.message)
}

export function shortErrorReason(error: unknown, maxLength = 160): string {
  const value = error && typeof error === 'object' && 'message' in error ? error.message : error
  const raw = error instanceof Error ? error.message : typeof value === 'string' ? value : ''
  const normalized = raw.replace(/\s+/g, ' ').trim()
  const message = isConnectionError(error)
    ? '无法连接 axile 服务'
    : normalized || '未知错误'
  return message.length <= maxLength ? message : `${message.slice(0, maxLength - 1)}…`
}

export function errorInfo(error: unknown, evidence: ErrorEvidence[] = []): ErrorInfo {
  return { message: shortErrorReason(error), evidence, operation: errorOperation(error) }
}
