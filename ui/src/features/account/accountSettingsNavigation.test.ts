import { expect, test } from 'bun:test'
import { accountSettingsUrl, readAccountSettings } from './accountSettingsNavigation'

test('从任意工作区切换账户设置栏目时保留原位置和筛选', () => {
  const origin = { pathname: '/accounts/8/executions', search: '?status=running', hash: '#latest' }
  const opened = new URL(accountSettingsUrl(origin, 8, 'basic'), 'http://localhost')
  const next = new URL(accountSettingsUrl(opened, 8, 'holdings'), opened)
  expect(readAccountSettings(next.search)).toEqual({ accountId: 8, section: 'holdings' })
  expect(next.pathname + next.hash).toBe(origin.pathname + origin.hash)
  expect(next.searchParams.get('status')).toBe('running')
  expect(next.searchParams.getAll('accountSettings')).toHaveLength(1)
})

test('无有效账户和栏目时不打开弹窗', () => {
  expect(readAccountSettings('?accountSettings=basic')).toBeNull()
  expect(readAccountSettings('?settingsAccount=7&accountSettings=unknown')).toBeNull()
})
