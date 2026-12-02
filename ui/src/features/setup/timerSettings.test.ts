import { expect, test } from 'bun:test'
import { defaultGMSessions } from './cron'
import { timerSettingsChange } from './timerSettings'

const cronExpr = '18 9 * * 1-5'
const paused = { cronExpr: '', autoOn: false, supplement: null, gmSessions: null }

test('信号暂停保留已存节奏和补发，再启动时复用同一排程', () => {
  const supplement = { count: 2, interval_minutes: 5 }
  const saved = { cronExpr, isStarted: true, supplement }
  expect(timerSettingsChange(true, 'ctp', saved, paused)).toEqual({
    patch: { is_started: false }, message: '已暂停',
  })
  expect(timerSettingsChange(true, 'ctp', { ...saved, isStarted: false }, { ...paused, cronExpr, autoOn: true, supplement })).toEqual({
    patch: { is_started: true }, message: '已启动',
  })
})

test('调仓信号只修改补发时，也提交基础 cron', () => {
  const supplement = { count: 2, interval_minutes: 5 }
  const active = { ...paused, cronExpr, autoOn: true }
  const saved = { cronExpr, isStarted: true }
  expect(timerSettingsChange(true, 'ctp', saved, { ...active, supplement })?.patch).toEqual({ cron_expr: cronExpr, supplement })
  expect(timerSettingsChange(true, 'ctp', { ...saved, supplement }, active)?.patch).toEqual({ cron_expr: cronExpr, supplement: null })
})

test('信号暂停时修改 GM 阶段不清空节奏', () => {
  const gmSessions = defaultGMSessions()
  gmSessions.opening_locked = { enabled: true, time: '09:22' }
  expect(timerSettingsChange(true, 'gm', { cronExpr, isStarted: false }, { ...paused, gmSessions })).toEqual({
    patch: { channel_options: { gm: gmSessions } }, message: '节奏已更新',
  })
})

test('交易账户关闭定时节奏时同时清除补发', () => {
  const current = { cronExpr, isStarted: true, supplement: { count: 2, interval_minutes: 1 } }
  expect(timerSettingsChange(false, 'ctp', current, paused)).toEqual({
    patch: { cron_expr: '', supplement: null }, message: '已关闭自动调仓节奏',
  })
})
