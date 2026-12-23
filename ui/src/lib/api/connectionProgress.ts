import type * as pb from './runtime/account_pb'
import { command } from '@/lib/api/runtime'
import { apiGet } from '@/lib/api/client'

export type ConnectionStepStatus = 'pending' | 'running' | 'passed' | 'failed' | 'skipped'
export interface ConnectionStepError {
  reason_code: string
  message: string
  error_id?: number | null
  details?: string | null
  traceback?: string | null
}
export type ConnectionCell = string | number | boolean | null

export interface ConnectionKeyValueDetails {
  title: string
  rows: Array<{ key: string; value: ConnectionCell }>
}
export interface ConnectionTableColumn {
  key: string
  label: string
  type: 'text' | 'number' | 'date' | 'time'
  filterable?: boolean
}
export interface ConnectionTableSummary {
  kind: 'table'
  title: string
  summary: string
  description?: string | null
  columns: ConnectionTableColumn[]
  row_count: number
}
export interface ConnectionTable extends ConnectionTableSummary {
  rows: ConnectionCell[][]
}
export type ConnectionStepDetails = ConnectionKeyValueDetails | ConnectionTableSummary
export function isConnectionTable(details: ConnectionStepDetails): details is ConnectionTableSummary {
  return 'kind' in details && details.kind === 'table'
}


export interface ConnectionStep {
  id: string
  label: string
  status: ConnectionStepStatus
  started_at?: string | null
  finished_at?: string | null
  error?: ConnectionStepError | null
  details?: ConnectionStepDetails | null
}
export interface ConnectionRun {
  run_id: string
  broker_type: string
  purpose: 'connect' | 'recovery' | 'validation'
  status: 'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled'
  steps: ConnectionStep[]
  created_at: string
  finished_at: string | null
  error: ConnectionStepError | null
}
export type ConnectionProgressSource = { kind: 'validation'; validationId: string }
  | { kind: 'account'; accountId: number; runId: string }

export function connectionSourceKey(source: ConnectionProgressSource): string {
  return source.kind === 'validation' ? `validation/${source.validationId}` : `account/${source.accountId}/${source.runId}`
}
function cell(data?: pb.ConnectionCell): ConnectionCell {
  return data?.value.value ?? null
}

function summary(data: pb.ConnectionTable | pb.StepDetails): ConnectionTableSummary {
  return {
    kind: 'table', title: data.title, summary: data.summary ?? '', description: data.description,
    row_count: data.rowCount, columns: data.columns.map(column => ({
      key: column.key, label: column.label, type: column.type as ConnectionTableColumn['type'], filterable: column.filterable,
    })),
  }
}

export function connectionRun(run: pb.ConnectionRun): ConnectionRun {
  return {
    run_id: run.runId, broker_type: run.brokerType, purpose: run.purpose as ConnectionRun['purpose'],
    status: run.status as ConnectionRun['status'], created_at: run.createdAt, finished_at: run.finishedAt ?? null,
    error: run.error ? { reason_code: run.error.reasonCode, message: run.error.message } : null,
    steps: run.steps.map(({ id, label, status, startedAt, finishedAt, error, details }) => ({
      id, label, status: status as ConnectionStepStatus, started_at: startedAt, finished_at: finishedAt,
      error: error ? { reason_code: error.reasonCode, message: error.message } : null,
      details: !details ? null : details.kind === 'table' ? summary(details) : {
        title: details.title, rows: details.rows.map(row => ({ key: row.key, value: cell(row.value) })),
      },
    })),
  }
}

export async function getConnectionTable(source: ConnectionProgressSource, stepId: string, signal?: AbortSignal): Promise<ConnectionTable> {
  if (source.kind === 'validation') {
    return apiGet<ConnectionTable>(`/broker-validations/${encodeURIComponent(source.validationId)}/steps/${encodeURIComponent(stepId)}/table`, signal)
  }
  const reply = await command(source.accountId, 'getConnectionTable', { runId: source.runId, stepId }, { signal })
  return { ...summary(reply), rows: reply.rows.map(row => row.cells.map(cell)) }
}

/** 数值表示完成步骤，不估算耗时；会话核对完成前不显示 100%。 */
export function connectionCompletion(progress: Pick<ConnectionRun, 'steps' | 'status'>) {
  const total = progress.steps.length
  const passed = progress.steps.filter(step => step.status === 'passed').length
  const completed = progress.status === 'succeeded' ? total : Math.min(passed, Math.max(0, total - 1))
  return { completed, total, percent: total ? completed / total * 100 : 0 }
}
