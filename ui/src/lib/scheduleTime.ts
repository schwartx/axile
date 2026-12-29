/** 排程、账户与执行记录共用北京时间。 */

const TIMEZONE = 'Asia/Shanghai'

interface DateParts {
  year: number
  month: number
  day: number
  hour: number
  minute: number
  second: number
}

const partsFormatter = new Intl.DateTimeFormat('zh-CN', {
  timeZone: TIMEZONE,
  year: 'numeric',
  month: 'numeric',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hourCycle: 'h23',
})

/** 服务端未标时区的时间按北京时间解释，避免跟随浏览器所在地。 */
export function parseBeijingTime(value: string): number {
  const iso = value.trim().replace(' ', 'T')
  if (iso.length === 10) return Date.parse(iso + 'T00:00:00+08:00')
  return Date.parse(/(?:Z|[+-]\d{2}:?\d{2})$/i.test(iso) ? iso : `${iso}+08:00`)
}

function dateParts(value: string | number): DateParts | null {
  const timestamp = typeof value === 'string' ? parseBeijingTime(value) : value
  if (!Number.isFinite(timestamp)) return null
  const values = Object.fromEntries(
    partsFormatter.formatToParts(timestamp)
      .filter(part => part.type !== 'literal')
      .map(part => [part.type, Number(part.value)]),
  )
  return values as unknown as DateParts
}

function pad(value: number): string {
  return String(value).padStart(2, '0')
}

function dayOf(parts: DateParts) {
  return `${parts.year}-${pad(parts.month)}-${pad(parts.day)}`
}

function clock(parts: DateParts, precision: 'minute' | 'second' = 'minute') {
  const minutes = `${pad(parts.hour)}:${pad(parts.minute)}`
  return precision === 'second' ? `${minutes}:${pad(parts.second)}` : minutes
}

export function beijingToday(now = Date.now()) {
  return dayOf(dateParts(now)!)
}

/** day 和 today 都是已换算到北京时间的 YYYY-MM-DD，以周一为一周起点。 */
function relativeDay(day: string, today: string) {
  const daysAgo = (Date.parse(today) - Date.parse(day)) / 86_400_000
  if (daysAgo === 0) return '今天'
  if (daysAgo === 1) return '昨天'
  if (daysAgo === 2) return '前天'
  if (daysAgo === -1) return '明天'
  const sinceMonday = (new Date(today).getUTCDay() + 6) % 7
  if (daysAgo > sinceMonday && daysAgo <= sinceMonday + 7) return '上周'
  return ''
}

function sameYear(day: string, today: string) {
  return day.slice(0, 4) === today.slice(0, 4)
}

export function compactDate(day: string, today: string) {
  return sameYear(day, today) ? day.slice(5) : day
}

export function calendarDate(day: string, today: string) {
  const [year, month, date] = day.split('-')
  const prefix = sameYear(day, today) ? '' : `${year} 年 `
  return `${prefix}${Number(month)} 月 ${Number(date)} 日`
}

export function weekdayLabel(day: string) {
  return '周' + '日一二三四五六'[new Date(day).getUTCDay()]
}

export function executionDate(day: string, today: string) {
  const weekday = weekdayLabel(day)
  if (!sameYear(day, today)) return `${day} ${weekday}`
  const date = day.slice(5)
  const relative = relativeDay(day, today)
  if (relative === '上周') return `上${weekday} ${date}`
  return `${relative || date} ${weekday}`
}

/** 最近一次执行：一天内用相对时间，更早用自然日期。 */
export function formatRecentExecution(iso: string, now = Date.now()): string {
  const timestamp = parseBeijingTime(iso)
  if (!Number.isFinite(timestamp)) return '—'
  const elapsed = Math.max(0, now - timestamp)
  if (elapsed < 60_000) return '刚刚'
  if (elapsed < 3_600_000) return `${Math.floor(elapsed / 60_000)} 分钟前`
  if (elapsed < 86_400_000) return `${Math.floor(elapsed / 3_600_000)} 小时前`

  return formatObservedAt(iso, now)
}

function scheduleTime(iso: string, now: number, mode: 'planned' | 'observed', precision: 'date' | 'minute' | 'second') {
  const target = dateParts(iso)
  const current = dateParts(now)
  if (!target || !current) return '—'
  const day = dayOf(target)
  const today = dayOf(current)
  const relative = relativeDay(day, today)
  const label = relative === '今天' || relative === (mode === 'planned' ? '明天' : '昨天')
    ? relative : calendarDate(day, today)
  return precision === 'date' ? label : `${label} ${clock(target, precision)}`
}

/** 休市日的自然日期，省略没有执行意义的时刻。 */
export function formatPlannedDate(iso: string, now = Date.now()): string {
  return scheduleTime(iso, now, 'planned', 'date')
}

/** 未来计划的自然日期，如「今天 10:00」「明天 15:00」。 */
export function formatPlannedAt(iso: string, now = Date.now()): string {
  return scheduleTime(iso, now, 'planned', 'minute')
}

/** 已观测时间用北京时间的自然日和时刻展示。 */
export function formatObservedAt(iso: string, now = Date.now(), precision: 'minute' | 'second' = 'minute'): string {
  return scheduleTime(iso, now, 'observed', precision)
}

/** 北京时间日期，用作日期行的机器可读值。 */
export function formatBeijingDate(iso: string): string {
  const parts = dateParts(iso)
  return parts ? dayOf(parts) : iso
}

export function formatBeijingMonthDayTime(iso: string): string {
  const parts = dateParts(iso)
  return parts ? `${parts.month}月${parts.day}日 ${clock(parts)}` : '—'
}

/** 未来计划距现在多久；轮询窗口内已到点的任务显示「即将执行」。 */
export function formatTimeUntil(iso: string, now = Date.now()): string {
  const timestamp = parseBeijingTime(iso)
  if (!Number.isFinite(timestamp)) return '—'
  const remaining = timestamp - now
  if (remaining <= 0) return '即将执行'
  if (remaining < 3_600_000) return `${Math.max(1, Math.ceil(remaining / 60_000))} 分钟后`
  if (remaining < 86_400_000) return `${Math.ceil(remaining / 3_600_000)} 小时后`
  return `${Math.ceil(remaining / 86_400_000)} 天后`
}

/** 完整北京时间，用于悬浮确认精确时刻。 */
export function formatBeijingTimestamp(iso: string): string {
  const parts = dateParts(iso)
  if (!parts) return iso
  return `${dayOf(parts)} ${clock(parts, 'second')}（北京时间）`
}
