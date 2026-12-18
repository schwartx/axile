import { createClient } from '@connectrpc/connect'
import { createGrpcWebTransport } from '@connectrpc/connect-web'
import { AccountService, type AccountUpdate } from '@/lib/api/runtime/account_pb'

export type { AccountUpdate }

export function watchAccount(
  accountId: number,
  options: { equity: boolean },
  signal: AbortSignal,
): AsyncIterable<AccountUpdate> {
  const transport = createGrpcWebTransport({
    baseUrl: `${import.meta.env.BASE_URL}api/v1/runtime/${accountId}`,
    useBinaryFormat: true,
  })
  return createClient(AccountService, transport).watch(options, { signal })
}
