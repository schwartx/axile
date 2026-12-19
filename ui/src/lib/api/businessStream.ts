import { attachPage, topics, type HubEvent, type PageRequest } from '@/lib/api/streamHub'
import { useAccountSummaries } from './accountWatch'
import { bindRuntime, receiveRuntime, invalidateRuntime } from './runtime'
import { displayAccountNotification, startAccountNotifications, startAlertNotifications } from '@/features/notification/browserNotifications'
import { useTimeCheck } from '@/stores/timeCheck'
import type { TimeCheckEnvelope } from '@/lib/api/timeCheck'
import { useEffect } from 'react'
import { useDomainStore } from '@/stores/domain'
import { useLiveExecStore } from '@/stores/liveExec'
import { useLiveControl, type ControlEnvelope } from '@/stores/liveControl'
import { useLiveConnection } from '@/stores/liveConnection'

interface StreamCursor { stream_id: string; version: number }
function cursor(value: StreamCursor): StreamCursor {
  if (!value || typeof value.stream_id !== 'string' || !Number.isSafeInteger(value.version) || value.version < 0) {
    throw new Error('实时事件缺少有效的流会话或版本')
  }
  return value
}

function openPort() {
  if (typeof SharedWorker !== 'undefined') {
    return new SharedWorker(new URL('./business.sharedworker.ts', import.meta.url), { type: 'module' }).port
  }
  const channel = new MessageChannel()
  attachPage(channel.port1)
  return channel.port2
}

export function startBusinessStream(): () => void {
  let port: MessagePort | undefined
  let stopNotifications: (() => void) | undefined
  const send = (message: PageRequest) => port?.postMessage(message)
  function offline() {
    useLiveConnection.setState({ connected: false, frames: {} })
    useLiveExecStore.getState().disconnect()
  }
  const disconnect = () => {
    controlReady = false
    useLiveControl.getState().disconnect()
    useTimeCheck.getState().disconnect()
  }
  useLiveControl.getState().beginReconnect()
  useTimeCheck.getState().disconnect()
  let controlReady = false

  const fail = (topic: typeof topics[number], message: string) => {
    if (topic === 'time_check') { useTimeCheck.getState().disconnect(message) }
    else if (topic === 'control') { controlReady = false; useLiveControl.getState().disconnect(undefined, message) }
  }
  const handlers = new Map<string, (data: unknown) => void>()
  const listen = <T,>(name: string, receive: (data: T) => void) => {
    handlers.set(name, data => receive(data as T))
  }
  const control = (message: ControlEnvelope, snapshot: boolean) => {
    cursor(message)
    if (!Array.isArray(message.data) || message.kind !== (snapshot ? 'snapshot' : 'update')) throw new Error('流控事件类型或账户列表无效')
    if (!snapshot && !controlReady) return
    useLiveControl.getState().apply(message)
    controlReady = useLiveControl.getState().connected
  }
  listen<ControlEnvelope>('control.snapshot', (message) => control(message, true))
  listen<ControlEnvelope>('control.update', (message) => control(message, false))
  listen<TimeCheckEnvelope>('time_check.snapshot', message => { cursor(message); useTimeCheck.getState().apply(message, true) })
  listen<TimeCheckEnvelope>('time_check.update', message => { cursor(message); useTimeCheck.getState().apply(message) })
  for (const topic of topics) {
    listen<{ message: string }>(`${topic}.error`, (message) => fail(topic, message.message))
  }
  function receive({ data }: MessageEvent<HubEvent>) {
    if (data.type === 'watchLost') {
      invalidateRuntime()
      offline()
      return
    }
    if (data.type === 'watchReady') {
      useLiveConnection.setState({ connected: true })
      useLiveExecStore.setState({ connected: true, error: null })
      return
    }
    if (data.type === 'accounts') {
      const { accounts, accountIds, refreshAccounts } = useDomainStore.getState()
      useDomainStore.setState({ accountIds: data.ids })
      // 仪表盘仍提供卡片字段。成员变更时立即刷新，已有账户的订阅保持不动。
      const previous = accountIds ?? accounts?.map(account => account.account_id)
      if (previous && (previous.length !== data.ids.length || previous.some(id => !data.ids.includes(id)))) {
        void refreshAccounts()
      }
      return
    }
    if (data.type === 'runtime') return receiveRuntime(data)
    if (data.type === 'disconnected') return disconnect()
    if (data.type === 'notification') {
      void displayAccountNotification(data.event).catch(console.error)
      return
    }
    const { name, stream } = data
    const topic = topics.find(key => name.startsWith(key + '.'))
    try {
      handlers.get(name)?.(data.data)
      if (topic && name.endsWith('.snapshot')) send({ type: 'snapshot', topic, stream })
    } catch (error) {
      if (topic) {
        fail(topic, error instanceof Error ? error.message : String(error))
        send({ type: 'retry', topic, stream })
      }
    }
  }
  function start() {
    if (port) return
    port = openPort()
    port.onmessage = receive
    send({ type: 'watchAccounts' })
    bindRuntime(send)
    stopNotifications = startAccountNotifications(query => send({ type: 'notifications', query }))
  }
  function stop() {
    stopNotifications?.()
    bindRuntime()
    send({ type: 'leave' })
    port?.close()
    port = undefined
    offline()
    disconnect()
  }
  start()
  window.addEventListener('pagehide', stop)
  window.addEventListener('pageshow', start)
  const expiry = window.setInterval(() => useLiveControl.getState().expire(Date.now()), 1000)
  return () => {
    window.removeEventListener('pagehide', stop)
    window.removeEventListener('pageshow', start)
    window.clearInterval(expiry)
    stop()
  }
}

/** 应用根挂载一次；保留账户 REST 刷新驱动的执行态对账。 */
export function useBusinessSync(): void {
  useAccountSummaries(useDomainStore(s => s.accountIds) ?? [])
  useEffect(() => startBusinessStream(), [])
  useEffect(startAlertNotifications, [])
  const accounts = useDomainStore((state) => state.accounts)
  useEffect(() => { if (accounts) useLiveExecStore.getState().reconcile(accounts) }, [accounts])
}
