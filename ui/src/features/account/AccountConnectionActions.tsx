import { useState, type ReactNode } from 'react'
import { Unlink } from 'lucide-react'
import { ConfirmModal, type ConfirmSpec } from '@/components/ui/ConfirmModal'
import { restartAccount } from '@/lib/api/accounts'
import { useToastStore } from '@/stores/ui'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { AccountConnectButton } from '@/features/account/AccountConnectButton'
import { useConnectionOperation, useConnectionOperations } from '@/stores/connectionOperations'
import { useLiveConnection } from '@/stores/liveConnection'
import { connectionPresentation } from '@/features/account/connectionProblem'
import type { AccountConnectionDetail } from '@/types/api'

/** 弹窗与外部入口共享连接操作，结果状态只消费账户订阅。 */
export function AccountConnectionActions({ accountId, detail, children }: {
  accountId: number; detail: AccountConnectionDetail; children?: ReactNode
}) {
  const [confirm, setConfirm] = useState<ConfirmSpec | null>(null)
  const [restarting, setRestarting] = useState(false)
  const toast = useToastStore(s => s.toast)
  const instance = detail.instanceId
  const restart = async (id: string) => {
    setRestarting(true)
    try {
      await restartAccount(accountId, id)
      toast('账户进程已重启，请核对连接、持仓和挂单。')
    } catch (error) {
      toast(error instanceof Error ? error.message : '账户进程重启失败')
    } finally {
      setRestarting(false)
    }
  }
  const { pending } = useConnectionOperation(accountId)
  const synced = useLiveConnection(state => state.connected)
  const busy = restarting || !synced || pending !== null || detail.status === 'connecting' || detail.status === 'recovering'
  const channelAction = detail.status === 'unavailable' ? connectionPresentation(detail.presentation).actions?.find(action => action.intent === 'connect_account') : undefined
  const needsConnection = detail.status === 'disconnected' || detail.status === 'uninitialized'
  return <section className="space-y-2 border-t border-line px-[22px] py-3 text-[13px]">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex flex-wrap gap-2">
        {channelAction ? <button type="button" disabled={busy}
          onClick={() => void useConnectionOperations.getState().run(accountId, 'connect-account')}
          className="cursor-pointer rounded-lg bg-ink-1 px-3 py-2 text-surface disabled:cursor-default disabled:opacity-50">
          <InkRewrite text={pending === 'connect-account' ? '正在连接…' : channelAction.label} tone="label" />
        </button> : <AccountConnectButton accountId={accountId} prominent={needsConnection} />}
        {!needsConnection && <button type="button" disabled={busy} onClick={() => void useConnectionOperations.getState().run(accountId, 'disconnect')}
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-line px-3 py-2 text-ink-2 disabled:cursor-default disabled:text-ink-3">
          <Unlink size={14} className="shrink-0" aria-hidden />
          <InkRewrite text={pending === 'disconnect' ? '正在断开…' : '断开连接'} tone="label" />
        </button>}
        {instance && <button type="button" disabled={restarting || !synced}
          className="cursor-pointer rounded-lg border border-line px-3 py-2 text-warn hover:bg-fill disabled:opacity-50"
          onClick={() => setConfirm({
            title: '强制重启账户进程',
            body: '仅在账户无响应时使用。将立即中断账户 ' + accountId + ' 的在途任务，柜台挂单不会自动撤销。重启后请核对持仓和委托。',
            danger: true, okText: '强制重启', onConfirm: () => void restart(instance),
          })}>{restarting ? '重启中…' : '重启进程'}</button>}
      </div>
      <ConfirmModal spec={confirm} onClose={() => setConfirm(null)} />
      <div className="ml-auto flex flex-wrap items-center gap-2">{children}</div>
    </div>
  </section>
}
