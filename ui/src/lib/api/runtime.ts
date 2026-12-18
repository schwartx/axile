import { createClient } from '@connectrpc/connect'
import { createGrpcWebTransport } from '@connectrpc/connect-web'
import { AccountService, type AccountUpdate } from '@/lib/api/runtime/account_pb'

export type { AccountUpdate }
export { Fact } from '@/lib/api/runtime/account_pb'

function transport(accountId: number) {
  return createGrpcWebTransport({
    baseUrl: `${import.meta.env.BASE_URL}api/v1/runtime/${accountId}`,
    useBinaryFormat: true,
  })
}

export const commands = (id: number) => createClient(AccountService, transport(id))
export const decode = <T>(bytes: Uint8Array): T => JSON.parse(new TextDecoder().decode(bytes))

export function watchAccount(accountId: number, options: { equity: boolean; activitySymbol?: string; activityLimit?: number }, signal: AbortSignal) {
  return commands(accountId).watch({ ...options, assets: true }, { signal })
}
