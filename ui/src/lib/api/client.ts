import { type Operation, operationFrom } from './operation'
/**
 * 薄 API 客户端 —— 统一 baseURL 与错误归一。
 *
 * 后端仅绑定 loopback，不提供应用级鉴权；不得通过反向代理或端口转发暴露服务。
 * dev 下 `/api` 由 Vite 代理到 127.0.0.1:1419（见 vite.config.ts）。
 */

const BASE = '/api/v1'

/** 只保留重试、表单和账户连接提示所需的状态，以及本次操作的引用。 */
export class ApiError extends Error {
  operation?: Operation
  readonly code: string | null
  readonly accountConnection: boolean

  constructor(readonly status: number, message: string, options: { code?: string | null; accountConnection?: boolean } = {}) {
    super(message)
    this.name = 'ApiError'
    this.code = options.code ?? null
    this.accountConnection = options.accountConnection === true
  }
}

type ErrorBody = {
  detail?: unknown
  message?: unknown
  code?: unknown
  error_scope?: unknown
}

/** 仅区分表单字段和校验说明。 */
function validationMessage(detail: unknown): string | null {
  if (!Array.isArray(detail)) return null
  const messages = detail.flatMap((issue) => {
    if (!issue || typeof issue !== 'object') return []
    const { loc, msg } = issue as { loc?: unknown; msg?: unknown }
    if (typeof msg !== 'string') return []
    const path = Array.isArray(loc) ? (loc[0] === 'body' ? loc.slice(1) : loc).map(String).join('.') : ''
    return [path ? `${path}：${msg}` : msg]
  })
  return messages.length ? messages.join('\n') : null
}

export function apiErrorFromBody(status: number, statusText: string, body: unknown): ApiError {
  const payload = body && typeof body === 'object' ? body as ErrorBody : {}
  const detail = payload.detail && typeof payload.detail === 'object' ? payload.detail as ErrorBody : {}
  const textMessage = typeof body === 'string' ? body : statusText
  const message = typeof payload.message === 'string'
    ? payload.message
    : typeof payload.detail === 'string'
      ? payload.detail
      : typeof detail.message === 'string' ? detail.message
        : (validationMessage(payload.detail) ?? textMessage) || `HTTP ${status}`
  return new ApiError(status, message, {
    code: typeof payload.code === 'string' ? payload.code : typeof detail.code === 'string' ? detail.code : null,
    accountConnection: (payload.error_scope ?? detail.error_scope) === 'account_connection',
  })
}

function headers(extra?: HeadersInit): HeadersInit {
  return { 'Content-Type': 'application/json', ...(extra as Record<string, string>) }
}

async function checkResponse(res: Response): Promise<void> {
  if (!res.ok) {
    const body: unknown = await res.json().catch(() => null)
    const error = apiErrorFromBody(res.status, res.statusText, body)
    error.operation = operationFrom(res)
    throw error
  }
}

async function parse<T>(res: Response): Promise<T> {
  await checkResponse(res)
  if (res.status === 204) return undefined as T
  return (await res.json()) as T
}

/** 读取二进制响应，失败时沿用 JSON 接口的错误解析；取消覆盖响应体读取。 */
export async function apiGetBlob(path: string, signal?: AbortSignal): Promise<Blob> {
  const res = await fetch(BASE + path, { signal })
  await checkResponse(res)
  const blob = await res.blob()
  signal?.throwIfAborted()
  return blob
}

/** 发起 GET 请求。`signal` 用于配合轮询取消。 */
export async function apiGet<T>(path: string, signal?: AbortSignal): Promise<T> {
  const res = await fetch(BASE + path, { headers: headers(), signal })
  return parse<T>(res)
}

let pendingWrites = 0
export function hasPendingWrites() { return pendingWrites > 0 }

async function write<T>(path: string, init: RequestInit, received?: (response: Response) => void): Promise<T> {
  pendingWrites++
  try {
    const res = await fetch(BASE + path, init)
    received?.(res)
    return await parse<T>(res)
  } finally {
    pendingWrites--
  }
}

/** 发起带 JSON body 的写请求（POST/PATCH/DELETE）。 */
export async function apiSend<T>(
  method: 'POST' | 'PUT' | 'PATCH' | 'DELETE',
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  received?: (response: Response) => void,
): Promise<T> {
  return write<T>(path, {
    method,
    headers: headers(),
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
  }, received)
}

/** 上传 multipart 文件；浏览器负责生成 Content-Type boundary。 */
export async function apiUpload<T>(path: string, file: File): Promise<T> {
  const body = new FormData()
  body.append('file', file)
  return write<T>(path, { method: 'POST', body })
}

/** HTTP 200 may still carry an unsuccessful test result. Preserve the server-issued scope. */
export async function apiTrial<T extends object>(path: string, body: unknown, signal?: AbortSignal): Promise<T & { operation?: Operation }> {
  let operation: Operation | undefined
  const result = await apiSend<T>('POST', path, body, signal, response => { operation = operationFrom(response) })
  return { ...result, operation }
}
