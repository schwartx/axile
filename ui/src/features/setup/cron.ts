/** 账户快捷时点由原生调度器提供。这里仅编辑和回显已保存的五字段 Cron。 */

import { cronRuleError, parseCronRule } from '@/features/setup/cronSettingModel'

export type GMSessions = Record<'opening_cancelable' | 'opening_locked' | 'closing_auction' | 'after_hours', { enabled: boolean; time: string }>

export type StockPhases = Record<keyof GMSessions, { start: string; last: string; end: string; label: string }>

export type MarketSchedule = {
  windows?: { start: string; end: string }[]
  night?: NightSchedule | null
  phases?: StockPhases
} & (
  | { kind: 'unrestricted' }
  | { kind: 'cn_stock' | 'cn_futures'; day: Record<'open' | 'close' | 'm15' | 'm30' | 'm60' | 'm120', string[]> }
)

export const UNRESTRICTED: MarketSchedule = { kind: 'unrestricted' }
export type ScheduleKind = MarketSchedule['kind']

export interface NightSchedule {
  label: string
  range_label: string
  close: string[]
  m15: string[]
  m60: string[]
}

/** 自定义节奏可选频率。 */
export type CustomFreq = 'm15' | 'm30' | 'm60' | 'm120' | 'm240' | 'd1'

/** 自定义节奏锚点（日线/4 小时线取开盘或临收）。 */
export type Anchor = 'open' | 'close'

export const SCHEDULE_NAME: Record<ScheduleKind, string> = {
  unrestricted: '无规则限制',
  cn_stock: 'A股',
  cn_futures: '期货',
}

/** 各调度类型默认预设 id。 */
export const DEFAULT_PRESET: Record<ScheduleKind, string> = {
  unrestricted: 'd1',
  cn_futures: 'close',
  cn_stock: 'open',
}

/** 期货快捷节奏默认并入夜盘；A 股 / 无规则限制没有夜盘开关。 */
export function defaultNightOn(market: ScheduleKind): boolean {
  return market === 'cn_futures'
}

/** 按分钟合并时点。补发次数和间隔独立保存，不写入 Cron。 */
function timesToCron(times: string[], dow = '*'): string[] {
  const byMin: Record<number, number[]> = {}
  for (const point of times) {
    const [hour, minute] = point.split(':').map(Number)
    ;(byMin[minute] = byMin[minute] || []).push(hour)
  }
  return Object.keys(byMin)
    .map(Number)
    .sort((a, b) => a - b)
    .map((minute) => `${minute} ${[...new Set(byMin[minute])].sort((a, b) => a - b).join(',')} * * ${dow}`)
}

interface Preset {
  id: string
  label: string
  sub?: string
  cron: string[]
}

export function presets(schedule: MarketSchedule): Preset[] {
  if (schedule.kind === 'unrestricted') {
    return [
      { id: 'm15', label: '每 15 分钟', sub: '每 15 分', cron: ['0,15,30,45 * * * *'] },
      { id: 'h1', label: '每小时', sub: ':00 起', cron: ['0 * * * *'] },
      { id: 'h4', label: '每 4 小时', sub: '*/4 时', cron: ['0 */4 * * *'] },
      { id: 'd1', label: '每天', sub: '08:00', cron: ['0 8 * * *'] },
    ]
  }
  const { day } = schedule
  return schedule.kind === 'cn_stock' ? [
    { id: 'open', label: '每交易日 · 开盘', sub: day.open[0], cron: timesToCron(day.open) },
    { id: 'close', label: '每交易日 · 临收', sub: day.close[0], cron: timesToCron(day.close) },
    { id: 'm15', label: '盘中每 15 分', cron: timesToCron(day.m15) },
    { id: 'm30', label: '盘中每 30 分', cron: timesToCron(day.m30) },
    { id: 'm60', label: '盘中每 60 分', cron: timesToCron(day.m60) },
  ] : [
    { id: 'close', label: '日盘收盘', sub: day.close[0], cron: timesToCron(day.close) },
    { id: 'm15', label: '日盘每 15 分', cron: timesToCron(day.m15) },
    { id: 'm60', label: '日盘每 60 分', cron: timesToCron(day.m60) },
  ]
}

function presetCron(preset: Preset, night?: NightSchedule | null): string[] {
  const { id, cron } = preset
  return night && (id === 'close' || id === 'm15' || id === 'm60')
    ? [...cron, ...timesToCron(night[id])]
    : cron
}

/* ------------------ 高级：结构化时间规则 ------------------ */

/** 定时页 tab。 */
export type TimerTab = 'quick' | 'advanced' | 'custom'

/**
 * 高级编辑器中的一条时间规则。
 *
 * ``draft: true`` 表示空槽（未填完），编译时跳过；日频须有合法 ``time``。
 */
export interface ScheduleRule {
  id: string
  freq: CustomFreq
  /** HH:MM；日频必填，周期类可忽略。 */
  time: string
  /** 周几掩码：0=日 … 6=六；空数组 = 调度默认（无规则限制每天 / 时段市场工作日）。 */
  days: number[]
  /** 时段市场日频/4h 锚点（有合法 time 时优先用 time）。 */
  anchor: Anchor
  /** 空槽：未完成，不参与编译。 */
  draft: boolean
}

const FREQ_LABEL: Record<CustomFreq, string> = {
  m15: '每 15 分钟',
  m30: '每 30 分钟',
  m60: '每小时',
  m120: '每 2 小时',
  m240: '每 4 小时',
  d1: '每天',
}

/** 生成规则 id。 */
export function newRuleId(): string {
  return `r_${Math.random().toString(36).slice(2, 10)}`
}

/** 校验 HH:MM。 */
export function isValidTime(time: string): boolean {
  const m = /^(\d{1,2}):(\d{2})$/.exec(time.trim())
  if (!m) return false
  const h = Number(m[1])
  const min = Number(m[2])
  return h >= 0 && h <= 23 && min >= 0 && min <= 59
}

/** 规则是否可编译（非空槽且参数齐全）。 */
export function isRuleComplete(rule: ScheduleRule): boolean {
  if (rule.draft) return false
  if (rule.freq === 'd1') return isValidTime(rule.time)
  return true
}

/** UI 周几（0=日…6=六）→ 服务端 Cron 第 5 段（0=一…6=日）。 */
export function daysToCronField(days: number[]): string {
  if (!days.length) return '*'
  const sorted = [...new Set(days)].sort((a, b) => a - b)
  if (sorted.length === 7) return '*'
  return sorted.map((day) => (day === 0 ? 6 : day - 1)).sort((a, b) => a - b).join(',')
}

/** 市场默认一条完整规则（进高级 / 重置用）。 */
function defaultScheduleRule(schedule: MarketSchedule): ScheduleRule {
  const anchor = schedule.kind === 'cn_futures' ? 'close' : 'open'
  const time = schedule.kind === 'unrestricted' ? '08:00' : schedule.day[anchor][0]
  return { id: newRuleId(), freq: 'd1', time, days: [], anchor, draft: false }
}

export function ruleFromPreset(schedule: MarketSchedule, presetId: string): ScheduleRule {
  const rule = defaultScheduleRule(schedule)
  if (schedule.kind !== 'unrestricted' && (presetId === 'open' || presetId === 'close')) {
    return { ...rule, time: schedule.day[presetId][0], anchor: presetId }
  }
  const freq = presetId === 'h1' ? 'm60' : presetId === 'h4' ? 'm240' : presetId
  return freq === 'm15' || freq === 'm30' || freq === 'm60' || freq === 'm240'
    ? { ...rule, freq, time: '00:00' } : rule
}

/**
 * 基于已有规则生成空槽（进组合时的第 2 项 / 「再加一条」）。
 * 继承重复维度，日频时刻留空待填。
 */
export function makeEmptySlot(from: ScheduleRule): ScheduleRule {
  return {
    id: newRuleId(),
    freq: 'd1',
    time: '',
    days: [...from.days],
    anchor: from.anchor,
    draft: true,
  }
}

/** 规则人话短标签（右栏列表用）。 */
export function describeRule(rule: ScheduleRule): string {
  if (rule.draft && !isValidTime(rule.time)) return '未完成'
  const dayBit = rule.days.length && rule.days.length < 7
    ? `周${rule.days
        .slice()
        .sort((a, b) => a - b)
        .map((d) => '日一二三四五六'[d])
        .join('')}`
    : ''
  if (rule.freq === 'd1') {
    const t = isValidTime(rule.time) ? rule.time : '—:—'
    return dayBit ? `${dayBit} ${t}` : `每天 ${t}`
  }
  const core = FREQ_LABEL[rule.freq]
  return dayBit ? `${core} · ${dayBit}` : core
}

function compileScheduleRule(schedule: MarketSchedule, rule: ScheduleRule): string[] {
  if (!isRuleComplete(rule)) return []
  const dow = daysToCronField(rule.days)
  if (rule.freq === 'd1') return timesToCron([rule.time.trim()], dow)
  if (schedule.kind === 'unrestricted') {
    const expression = { m15: '0,15,30,45 *', m30: '0,30 *', m60: '0 *', m120: '0 */2', m240: '0 */4' }
    return [`${expression[rule.freq]} * * ${dow}`]
  }
  const key = rule.freq === 'm240' ? rule.anchor : rule.freq
  return timesToCron(schedule.day[key], dow)
}

/**
 * 定时「意图」：快捷预设 / 高级规则列表 / 裸 cron / 补发。

 * Notes
 * -----
 * 向导跨步骤保存此意图以便回显与再编辑；``cron_expr`` 由 :func:`resolveCronList` 现算。
 * 当前 tab 是唯一生效来源：自定义表达式 / 高级规则 / 快捷预设。
 */
export interface TimerIntent {
  presetIds: string[]
  gm_sessions?: GMSessions | null
  nightOn?: boolean
  supN: number
  supM: number
  rawCron: string
  /** 当前生效的定时模式：快捷 | 高级 | 自定义。 */
  timerTab: TimerTab
  /** 高级：时间规则列表；长度 ≥2 时 UI 显示右栏组合列表。 */
  scheduleRules?: ScheduleRule[]
  /** 高级右栏当前选中的规则 id。 */
  selectedRuleId?: string
}

/** 按当前编辑页签生成基础触发规则。 */
export function resolveCronList(schedule: MarketSchedule, t: TimerIntent): string[] {
  if (t.timerTab === 'custom') return t.rawCron.split('|').map((s) => s.trim()).filter(Boolean)
  if (t.timerTab === 'advanced' && t.scheduleRules?.length) {
    return t.scheduleRules.flatMap(rule => compileScheduleRule(schedule, rule))
  }
  const choices = presets(schedule)
  const out = t.presetIds.flatMap(id => {
    const p = choices.find(choice => choice.id === id)
    return p ? presetCron(p, t.nightOn ? schedule.night : null) : []
  })
  return [...new Set(out)]
}

/**
 * 校验裸 crontab：每条规则须为 5 段（分 时 日 月 周）。

 * Parameters
 * ----------
 * raw : str
 *     裸 crontab 文本，多条用 ``|`` 分隔。

 * Returns
 * -------
 * str | None
 *     不合法时返回错误提示；合法或为空时返回 ``None``。
 */
export function cronError(raw: string): string | null {
  const rules = raw
    .split('|')
    .map((s) => s.trim())
    .filter(Boolean)
  if (raw.trim() && !rules.length) return '自定义节奏不能为空。'
  for (const rule of rules) {
    const error = cronRuleError(parseCronRule(rule, 'validation'))
    if (error) return '自定义节奏格式有误：' + error
  }
  return null
}

/** 拼成后端要的单字符串（`|` 分隔）。 */
export function cronToExpr(list: string[]): string {
  return list.join(' | ')
}

/* ------------------ cron → 人话反解 ------------------ */

/** 规范化单条 cron：把逗号列表排序去重，其余段原样，便于与正向编译产物字符串比对。 */
function normCronLine(line: string): string {
  const seg = line.trim().split(/\s+/)
  if (seg.length !== 5) return line.trim()
  return seg
    .map((s) => (s.includes(',') ? [...new Set(s.split(','))].map(Number).sort((a, b) => a - b).join(',') : s))
    .join(' ')
}

/** 规范化整份 cron（多条以 `|` 或换行分隔）为可比较的稳定串。 */
function normCronSet(expr: string): string {
  return [...new Set(expr.split(/[|\n]/).map(normCronLine).filter(Boolean))].sort().join(' | ')
}

interface FixedCronTime {
  time: string
  dow: string
}

/** CronTrigger 周字段→人话；仅接受 ``*`` 或显式数字列表。 */
function describeDow(dow: string): string | null {
  if (dow === '*') return '每天'
  if (!/^\d(?:,\d)*$/.test(dow)) return null
  const days = [...new Set(dow.split(',').map(Number))].sort((a, b) => a - b)
  if (!days.length || days.some((day) => day < 0 || day > 6)) return null
  if (days.length === 7) return '每天'
  const labels = ['一', '二', '三', '四', '五', '六', '日']
  return `每周${days.map((day) => labels[day]).join('、')}`
}

/** 仅解析无日/月限制的单一固定时刻。 */
function parseFixedCronTime(line: string): FixedCronTime | null {
  const [minute, hour, dom, month, dow, ...rest] = line.trim().split(/\s+/)
  if (rest.length || dom !== '*' || month !== '*' || describeDow(dow) == null) return null
  if (!/^\d{1,2}$/.test(minute) || !/^\d{1,2}$/.test(hour)) return null
  const m = Number(minute)
  const h = Number(hour)
  if (m > 59 || h > 23) return null
  return { time: `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}`, dow }
}

/** 常见五段 Cron 的保守型人话描述；无法无损表达时返回 ``null``。 */
function describeCommonCron(expr: string): string | null {
  const lines = expr.split(/[|\n]/).map((line) => line.trim()).filter(Boolean)
  if (!lines.length) return null

  const fixed = lines.map(parseFixedCronTime)
  if (fixed.every((item): item is FixedCronTime => item != null)) {
    const dow = fixed[0]!.dow
    if (!fixed.every((item) => item.dow === dow)) return null
    const prefix = describeDow(dow)
    if (!prefix) return null
    const times = [...new Set(fixed.map((item) => item.time))].sort()
    return `${prefix} ${times.join('、')}`
  }

  if (lines.length !== 1) return null
  const [minute, hour, dom, month, dow, ...rest] = lines[0]!.split(/\s+/)
  if (rest.length || dom !== '*' || month !== '*' || dow !== '*') return null
  const minuteStep = minute.match(/^\*\/(\d{1,2})$/)
  if (minuteStep && hour === '*') {
    const step = Number(minuteStep[1])
    return step >= 1 && step <= 59 ? `每 ${step} 分钟` : null
  }
  if (minute === '0' && hour === '*') return '每小时'
  const hourStep = hour.match(/^\*\/(\d{1,2})$/)
  if (minute === '0' && hourStep) {
    const step = Number(hourStep[1])
    return step >= 1 && step <= 23 ? `每 ${step} 小时` : null
  }
  return null
}

/**
 * 反解基础 cron 为设置向导同款人话。
 *
 * 仅匹配基础预设，其余尝试通用五段描述，不从偏移推断补发。
 *
 * @param schedule 目标市场，决定候选预设集。
 * @param cronExpr 存储的 crontab（多条以 `|` 或换行分隔）。
 * @returns 人话短语；无法归类时为 ``null``。
 */
export function describeCron(schedule: MarketSchedule, cronExpr: string, gmSessions?: GMSessions | null): string | null {
  const target = normCronSet(cronExpr)
  if (!target) return null
  const hit = tryMatchPreset(schedule, target)
  if (hit) {
    const { label, sub } = hit.preset
    const time = sub && /^\d{1,2}:\d{2}$/.test(sub) ? ` ${sub}` : ''
    const night = hit.nightOn ? ` · ${schedule.night?.label}` : ''
    return label + time + night + gmSessionsSummary(gmSessions)
  }
  const description = describeCommonCron(target)
  return description ? description + gmSessionsSummary(gmSessions) : null
}

/* ------------------ cron → 编辑器意图反解（账户编辑页） ------------------ */

/**
 * 定时编辑器完整状态：在 :interface:`TimerIntent` 上增加「自动调仓」总开关。
 *
 * 空 ``cron_expr`` 对应 ``autoOn: false``（仅手动）；有表达式则 ``autoOn: true`` 并尽量回填
 * 快捷预设 / 高级规则 / 自定义模式。
 */
export interface TimerEditorState extends TimerIntent {
  autoOn: boolean
  nightOn: boolean
  timerTab: TimerTab
  scheduleRules: ScheduleRule[]
  selectedRuleId: string
}

/** 构造一份「关自动 + 市场默认节奏」草稿（打开开关后可立刻用）。 */
export function defaultTimerEditorState(schedule: MarketSchedule): TimerEditorState {
  const market = schedule.kind
  const rule = defaultScheduleRule(schedule)
  return {
    autoOn: false,
    presetIds: [DEFAULT_PRESET[market]],
    nightOn: defaultNightOn(market),
    supN: 0,
    supM: 1,
    rawCron: '',
    timerTab: 'quick',
    scheduleRules: [rule],
    selectedRuleId: rule.id,
  }
}

/** 解析 cron 第 5 段（周）为 days 掩码；无法识别返回 null。 */
function parseDowField(dow: string): number[] | null {
  if (dow === '*') return []
  if (!/^\d+(,\d+)*$/.test(dow)) return null
  const cronDays = [...new Set(dow.split(',').map(Number))].filter((d) => d >= 0 && d <= 6)
  const days = cronDays.map((day) => (day === 6 ? 0 : day + 1)).sort((a, b) => a - b)
  return days.length ? days : null
}

/**
 * 尝试把「每条均为单一时刻」的 cron 反解成高级日频规则列表。
 *
 * 仅支持 ``M H * * DOW``（分/时为单个数字）；列表分钟、步长、DOM/MON 非 ``*`` 时放弃。
 */
function tryParseDailyRules(cronExpr: string): ScheduleRule[] | null {
  const lines = cronExpr
    .split(/[|\n]/)
    .map((s) => s.trim())
    .filter(Boolean)
  if (!lines.length) return null
  const rules: ScheduleRule[] = []
  for (const line of lines) {
    const parts = line.split(/\s+/)
    if (parts.length !== 5) return null
    const [min, hour, dom, mon, dow] = parts
    if (dom !== '*' || mon !== '*') return null
    if (!/^\d{1,2}$/.test(min) || !/^\d{1,2}$/.test(hour)) return null
    const days = parseDowField(dow)
    if (days == null) return null
    const h = Number(hour)
    const m = Number(min)
    if (h > 23 || m > 59) return null
    const time = `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}`
    rules.push({
      id: newRuleId(),
      freq: 'd1',
      time,
      days,
      anchor: 'open',
      draft: false,
    })
  }
  return rules
}

/**
 * 仅匹配基础预设，不从旧 cron 推断补发。
 */
function tryMatchPreset(schedule: MarketSchedule, target: string) {
  for (const preset of presets(schedule)) {
    for (const nightOn of schedule.night ? [false, true] : [false]) {
      const cron = presetCron(preset, nightOn ? schedule.night : null)
      if (normCronSet(cron.join(' | ')) === target) return { preset, nightOn }
    }
  }
  return null
}

/**
 * 从存储的 ``cron_expr`` 反解为定时编辑器状态（向导 / 账户编辑共用）。
 *
 * 优先级：空 → 关自动；单基础预设 → 快捷；纯日频多时刻 → 高级规则；其余 → 高级+自定义表达式。
 *
 * Parameters
 * ----------
 * schedule : MarketSchedule
 *     市场时段、快捷时点与可选特殊阶段。
 * cronExpr : str
 *     后端存的 crontab（``|`` 或换行分隔）。
 *
 * Returns
 * -------
 * TimerEditorState
 *     可直接喂给 :component:`TimerEditor` 的完整状态。
 */
function parseTimerIntent(schedule: MarketSchedule, cronExpr: string): TimerEditorState {
  const market = schedule.kind
  const trimmed = cronExpr.trim()
  if (!trimmed) return defaultTimerEditorState(schedule)
  const hit = tryMatchPreset(schedule, normCronSet(trimmed))
  if (hit) {
    const rule = ruleFromPreset(schedule, hit.preset.id)
    return {
      autoOn: true,
      presetIds: [hit.preset.id],
      nightOn: hit.nightOn,
      supN: 0,
      supM: 1,
      rawCron: '',
      timerTab: 'quick',
      scheduleRules: [rule],
      selectedRuleId: rule.id,
    }
  }

  const daily = tryParseDailyRules(trimmed)
  if (daily?.length) {
    return {
      autoOn: true,
      presetIds: [DEFAULT_PRESET[market]],
      nightOn: false,
      supN: 0,
      supM: 1,
      rawCron: '',
      timerTab: 'advanced',
      scheduleRules: daily,
      selectedRuleId: daily[0]!.id,
    }
  }

  // 无法结构化：进高级自定义模式，保留原表达式（| 归一）。
  const rule = defaultScheduleRule(schedule)
  const raw = trimmed
    .split(/[|\n]/)
    .map((s) => s.trim())
    .filter(Boolean)
    .join(' | ')
  return {
    autoOn: true,
    presetIds: [DEFAULT_PRESET[market]],
    nightOn: false,
    supN: 0,
    supM: 1,
    rawCron: raw,
    timerTab: 'custom',
    scheduleRules: [rule],
    selectedRuleId: rule.id,
  }
}

/**
 * 将编辑器状态编译为后端 ``cron_expr``；关自动返回空串。
 */
export function timerStateToCronExpr(schedule: MarketSchedule, state: TimerEditorState): string {
  return state.autoOn ? cronToExpr(resolveCronList(schedule, state)) : ''
}

/**
 * 比较两份 cron 表达式是否语义相同（忽略分隔符、空白、条目顺序与逗号段内排序）。
 */
export function cronExprEqual(a: string, b: string): boolean {
  return normCronSet(a) === normCronSet(b)
}

/** 自定义模式的内容错误；无则 null。 */
export function timerEditorError(state: TimerEditorState, schedule: MarketSchedule): string | null {
  if (!state.autoOn) return null
  if (schedule.phases) {
    for (const [key, value] of Object.entries(state.gm_sessions ?? {})) {
      const { start, last } = schedule.phases[key as keyof GMSessions]
      if (key === 'opening_locked') {
        if (!/^\d{2}:\d{2}$/.test(value.time) || value.time < start || value.time > last) {
          return `早盘不可撤单阶段触发时间须在 ${start}–${last}。`
        }
      } else if (value.time !== start) return `特殊阶段触发时间固定为 ${start}。`
      if (key === 'after_hours' && value.enabled) return '当前交易接口尚未验证盘后定价交易能力，暂不能启用。'
    }
  }
  return state.timerTab === 'custom' ? (state.rawCron.trim() ? cronError(state.rawCron) : '自定义节奏不能为空。') : null
}

export function gmTimerSessions(schedule: MarketSchedule, state: Pick<TimerIntent, 'gm_sessions'>): GMSessions | null {
  if (!schedule.phases) return null
  return state.gm_sessions ?? Object.fromEntries(
    Object.entries(schedule.phases).map(([name, phase]) => [name, { enabled: false, time: phase.start }]),
  ) as GMSessions
}

export type Supplement = { count: number; interval_minutes: number }

/** 读取独立配置；旧表达式绝不反推补发关系。 */
export function parseSavedTimer(schedule: MarketSchedule, cronExpr: string, supplement?: Supplement | null, gmSessions?: GMSessions | null): TimerEditorState {
  const parsed = parseTimerIntent(schedule, cronExpr)
  return { ...parsed, gm_sessions: gmSessions, supN: supplement?.count ?? 0, supM: supplement?.interval_minutes ?? 1 }
}

export function timerSupplement(state: Pick<TimerEditorState, 'autoOn' | 'supN' | 'supM'>): Supplement | null {
  return state.autoOn && state.supN > 0 ? { count: state.supN, interval_minutes: state.supM } : null
}

function gmSessionsSummary(sessions?: GMSessions | null): string {
  const labels = { opening_cancelable: '早盘可撤', opening_locked: '早盘不可撤', closing_auction: '收盘竞价', after_hours: '盘后定价' }
  return sessions ? Object.entries(sessions).filter(([, value]) => value.enabled)
    .map(([key, value]) => ` · ${labels[key as keyof GMSessions]} ${value.time}`).join('') : ''
}

/** 普通账户创建时，关闭自动调仓的草稿不能在之后连接账户时变成有效排程。 */
export function accountCreationSchedule(schedule: MarketSchedule, state: TimerEditorState) {
  return {
    is_started: state.autoOn,
    cron_expr: timerStateToCronExpr(schedule, state),
    supplement: timerSupplement(state),
  }
}
