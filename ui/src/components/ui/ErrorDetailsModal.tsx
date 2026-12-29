import { CenteredModal } from '@/components/ui/CenteredModal'
import { DiagnosticButton } from '@/features/diagnostics/Diagnostics'
import type { ErrorInfo } from '@/lib/errorInfo'

export function ErrorDetailsModal({ selection, onClose }: {
  selection: { title: string; info: ErrorInfo } | null
  onClose: () => void
}) {
  if (!selection) return null
  const { title, info } = selection
  return <CenteredModal open title={title} onClose={onClose} widthClassName="w-[520px]">
    <div className="space-y-2 text-[14px] leading-relaxed break-words text-ink-2">
      <p>{info.message}</p>
      {info.evidence.map(({ label, value }) => <p key={label}>{label} · {value}</p>)}
      <DiagnosticButton target={info.operation} failure={{ title, message: info.message }} />
    </div>
  </CenteredModal>
}
