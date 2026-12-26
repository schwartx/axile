import { createContext } from 'react'
import { ApiError } from '@/lib/api/client'

/** 仅在当前账户异常已有统一入口时，收起功能区域中的同源错误。 */
export const AccountConnectionContext = createContext<{ accountId: number; handled: boolean } | null>(null)

export function isAccountConnectionError(error: unknown): boolean {
  return error instanceof ApiError && error.accountConnection
}
