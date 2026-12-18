import { createClient } from '@connectrpc/connect'
import { createGrpcWebTransport } from '@connectrpc/connect-web'
import { AccountService, FleetService, type AccountUpdate, type AccountSummary, type EquitySample } from '@/lib/api/runtime/account_pb'

export type { AccountUpdate, AccountSummary, EquitySample }
export { Fact } from '@/lib/api/runtime/account_pb'

function transport(path: string) {
  return createGrpcWebTransport({
    baseUrl: `${import.meta.env.BASE_URL}api/v1/${path}`,
    useBinaryFormat: true,
  })
}

export const commands = (id: number) => createClient(AccountService, transport(`runtime/${id}`))
export const fleet = createClient(FleetService, transport('fleet'))
export const decode = <T>(bytes: Uint8Array): T => JSON.parse(new TextDecoder().decode(bytes))

export function watchAccount(accountId: number, options: { assets?: boolean; equity: boolean; activitySymbol?: string; activityLimit?: number }, signal: AbortSignal) {
  return commands(accountId).watch({ assets: true, ...options }, { signal })
}
