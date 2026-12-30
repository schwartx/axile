/** 证据包下载采用二进制接口，不从页面已有数据拼包。 */
import type { Operation } from '@/lib/api/operation'
import { ApiError, apiGetBlob } from '@/lib/api/client'
import { evidenceUrl, type EvidenceOptions, type EvidenceTarget } from '@/features/account/evidenceExport'

export function getEvidencePackage(target: EvidenceTarget, options: EvidenceOptions, signal: AbortSignal): Promise<Blob> {
  return getZip(evidenceUrl(target, options), signal)
}

export function getOperationEvidence(target: Operation, includePython: boolean, signal: AbortSignal): Promise<Blob> {
  const params = new URLSearchParams({ account_id: String(target.accountId), profile: 'internal' })
  if (includePython) params.set('include_python_exception', 'true')
  return getZip('/diagnostics/' + encodeURIComponent(target.runId) + '/evidence?' + params, signal)
}

async function getZip(url: string, signal: AbortSignal): Promise<Blob> {
  const blob = await apiGetBlob(url, signal)
  if (blob.type.split(';')[0].trim().toLowerCase() !== 'application/zip' || blob.size === 0) {
    throw new ApiError(502, '服务返回的证据文件格式不正确，请重试。', { code: 'EVIDENCE_INVALID_RESPONSE' })
  }
  return blob
}
