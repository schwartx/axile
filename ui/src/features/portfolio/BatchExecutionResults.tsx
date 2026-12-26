import { Link } from '@/components/ui/nav'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { batchResultStatus, type BatchResult } from '@/features/portfolio/batchExecutionSnapshot'

/** 按账户查看受理结果，每次重试拥有独立归属。 */
export function BatchExecutionResults({ portfolioId, results, onRetry }: {
  portfolioId: number
  results: BatchResult[]
  onRetry: (accountId: number, name: string) => Promise<void>
}) {
  return <div role="region" aria-label="批量执行受理结果">
    {results.map(result => <div key={result.accountId} className="mb-3 border-b border-line pb-2 text-[13px]">
      <div>{result.name} · {batchResultStatus(result)}</div>
      {result.trigger && <Link to={`/accounts/${result.accountId}/executions/${result.trigger.execution_id}`} className="break-all text-accent">{result.trigger.execution_id}</Link>}
      <ErrorNotice intent="mutation" title={`${result.name} 执行请求失败`} error={result.error} evidence={[{ label: '账户', value: String(result.accountId) }]}
        onRetry={() => onRetry(result.accountId, result.name)} contextKey={portfolioId} />
    </div>)}
  </div>
}
