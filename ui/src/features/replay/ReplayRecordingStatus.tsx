import { Topic, useAccountTopic } from '@/lib/api/accountWatch'

const labels: Record<string, string> = { disabled: '已关闭', waiting_connection: '已开启，等待账户正常连接', starting: '录制设置待生效', recording: '正在记录', closing: '正在结束本段记录', error: '录制状态异常', unsupported: '当前交易接口暂不支持录制' }
const reasons: Record<string, string> = { replay_disk_space_low: '磁盘剩余空间不足，录制已停止' }

/** 保存意愿与 worker 实际生效分开，录制状态不会触发连接或交易。 */
export function ReplayRecordingStatus({ accountId }: { accountId: number }) {
  const frame = useAccountTopic(accountId, Topic.RECORDING)
  const state = frame?.recording
  const label = state ? labels[state.state] ?? '状态未知' : frame === undefined ? '正在读取实际状态…' : '实际状态未知'
  const warning = frame === null || state?.state === 'error' || state?.state === 'unsupported'
  return <div className="contents text-[12px] leading-5 text-ink-2">
    <span role="status" className={warning ? 'col-span-full text-warn' : 'sr-only'}>{label}</span>
    {(state?.reason || state?.error) && <p className="col-span-full text-warn">{reasons[state.reason ?? state.error ?? ''] ?? state.reason ?? state.error}</p>}
  </div>
}
