/** Reserved for issued validation jobs which have no account yet. */
export const PRE_ACCOUNT = -1

export interface Operation {
  accountId: number
  runId: string
}

export function operationFrom(response: Response): Operation | undefined {
  const runId = response.headers.get('x-axile-run')
  const raw = response.headers.get('x-axile-account')
  const accountId = Number(raw)
  return runId && raw && Number.isSafeInteger(accountId) ? { accountId, runId } : undefined
}

export function errorOperation(error: unknown): Operation | undefined {
  if (!error || typeof error !== 'object' || !('operation' in error)) return
  const value = error.operation
  if (!value || typeof value !== 'object' || !('accountId' in value) || !('runId' in value)) return
  if (typeof value.accountId === 'number' && typeof value.runId === 'string') return { accountId: value.accountId, runId: value.runId }
}

/** Preserve the failed request even when no trial result was returned. */
export function trialFailure(cause: unknown) {
  return { ok: false, message: cause instanceof Error ? cause.message : String(cause), operation: errorOperation(cause) }
}
