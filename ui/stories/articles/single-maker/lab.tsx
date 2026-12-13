import { useState } from 'react'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Choice, Switch } from '../../core/controls'
import { tapes, defaults, type Plan, closing, trials, simulate } from './simulation'
const limits = {
  wait: ['最长等待', '秒', 1, 3600],
  ticks: ['追价门槛', '跳', 1, 100],
  interval: ['最短间隔', '秒', 0.1, 300],
  count: ['最多追价', '次', 1, 50],
  lead: ['提前改报', '秒', 1, 3599],
  cap: ['最多让价', '跳', 0, Infinity],
} as const
type Field = keyof typeof limits
const presetNames = ['新建默认', '原价等待', '允许追价', '临近截止改报']
export function useLab({ name, set }: { name: string; set: (s: string) => void }) {
  const tape = <Choice name="模拟行情" items={Object.keys(tapes)} value={name} set={set} />
  const [leg, setLeg] = useState('买入平仓')
  const [book, setBook] = useState('盘口完整')
  const opening = leg === '买入开仓'
  const [plan, update] = useState<Plan>(closing)
  const market = (opening ? plan.openType : plan.closeType) === '市价'
  const [draft, edit] = useState<Partial<Record<Field, string>>>({})
  const patch = (v: Partial<Plan>) => update((p) => ({ ...p, ...v }))
  const invalid = (field: Field) => {
    const v = draft[field] ?? String(plan[field])
    const [, , min, max] = limits[field]
    return (
      !v.trim() ||
      !Number.isFinite(+v) ||
      +v < min ||
      +v > max ||
      (field !== 'interval' && !Number.isInteger(+v))
    )
  }
  const field = (key: Field) => {
    const [title, unit, min, max] = limits[key]
    return (
      <div className="field">
        <span>{title}</span>
        <StepperNumberInput
          ariaLabel={title}
          value={draft[key] ?? String(plan[key])}
          min={min}
          max={max === Infinity ? undefined : max}
          unit={unit}
          step={key === 'interval' ? 0.1 : 1}
          decimal={key === 'interval'}
          invalid={invalid(key)}
          onChange={(v) => {
            edit((d) => ({ ...d, [key]: v }))
            patch({ [key]: Number(v) })
          }}
        />
      </div>
    )
  }
  const fields: Field[] = ['wait']
  if (!market && plan.chase) fields.push('ticks', 'interval', 'count')
  if (!market && plan.deadline) fields.push('lead', 'cap')
  const bad = fields.find(invalid)
  const error = bad
    ? '请检查' +
      limits[bad][0] +
      '，允许范围为 ' +
      limits[bad][2] +
      (bad === 'cap' ? ' 及以上' : ' 至 ' + limits[bad][3]) +
      '，' +
      (bad === 'interval' ? '允许小数。' : '请填整数。')
    : !market && plan.chase && plan.interval * plan.count > 600
      ? '最短间隔乘以最多追价次数不能超过 600 秒。'
      : !market && plan.chase && plan.interval < 1 && plan.count > 10
        ? '间隔小于 1 秒时，最多追价 10 次。'
        : !market && plan.deadline && plan.lead >= plan.wait
          ? '提前改报时间必须小于最长等待。'
          : ''
  const result = error ? null : simulate(plan, tapes[name], opening, book === '首报缺报价')

  const [expanded, expand] = useState(false)
  function loadPreset(v: string) {
    edit({})
    setLeg('买入平仓')
    setBook('盘口完整')
    update([defaults, ...trials][presetNames.indexOf(v)])
  }
  const form = (
    <>
      <Choice
        name="参数预设"
        items={presetNames}
        value={presetNames[[defaults, ...trials].indexOf(plan)] ?? ''}
        set={loadPreset}
      />
      <div className="inline-tune">
        {plan.deadline && !market ? (
          <>
            <p>
              离截止还有 <b>{plan.lead} 秒</b>时，算法可以尝试改报一次对手价。最多愿意比第一张单多付多少？
            </p>
            {field('cap')}
          </>
        ) : plan.chase && !market ? (
          field('ticks')
        ) : (
          <p>
            {market
              ? '市价单没有限价保护。'
              : plan.active
                ? '先按卖一报出全部 10 手。'
                : '先按买一挂出全部 10 手。'}
            {!market ? ' 按你的设置等待 ' + plan.wait + ' 秒。' : ''}
          </p>
        )}
      </div>
      <Switch id="more" name="展开完整参数" checked={expanded} set={expand} description="help" />
      {expanded && (
        <div className="advanced">
          <div className="field">
            模拟行情
            {tape}
          </div>
          <div className="field">
            模拟任务 · 10 手<Choice name="模拟任务" items={['买入平仓', '买入开仓']} value={leg} set={setLeg} />
          </div>
          <div className="field">
            开仓订单
            <Choice
              name="开仓订单"
              items={['限价', '市价']}
              value={plan.openType}
              set={(openType) => patch({ openType })}
            />
          </div>
          <div className="field">
            平仓订单
            <Choice
              name="平仓订单"
              items={['限价', '市价']}
              value={plan.closeType}
              set={(closeType) => patch({ closeType })}
            />
          </div>
          <div className="field">
            首报行情
            <Choice name="首报行情" items={['盘口完整', '首报缺报价']} value={book} set={setBook} />
          </div>
          {!market && (
            <>
              <div className="field">
                缺报价时
                <Choice
                  name="盘口缺失处理"
                  items={['跳过', '最新价', '市价']}
                  value={plan.missing}
                  set={(missing) => patch({ missing })}
                />
              </div>
              <div className="field">
                限价方式
                <Choice
                  name="限价方式"
                  items={['本方价', '对手价']}
                  value={plan.active ? '对手价' : '本方价'}
                  set={(v) => patch({ active: v === '对手价', deadline: false })}
                />
              </div>
            </>
          )}
          {field('wait')}
          {!market && (
            <>
              <Switch
                name="允许追单"
                checked={plan.chase}
                id="follow"
                description="help"
                set={(chase) => patch({ chase, market: plan.deadline ? false : plan.market })}
              />
              {plan.chase && (
                <div className="nested">
                  {field('interval')}
                  {field('count')}
                  <Switch
                    name="达到次数上限后请求市价"
                    checked={plan.market}
                    id="fallback"
                    description="help"
                    set={(market) => patch({ market, deadline: market ? false : plan.deadline })}
                  />
                </div>
              )}
              <Switch
                name="到期前改报对手价"
                checked={plan.deadline}
                disabled={plan.active}
                id="deadline"
                description="help"
                set={(deadline) => patch({ deadline, market: deadline && plan.chase ? false : plan.market })}
              />
              {plan.deadline && (
                <div className="nested">
                  <div className="field">
                    改报范围
                    <Choice
                      name="改报范围"
                      items={['仅平仓', '仅开仓', '开仓和平仓']}
                      value={plan.scope}
                      set={(scope) => patch({ scope })}
                    />
                  </div>
                  {field('lead')}
                </div>
              )}
            </>
          )}
        </div>
      )}
      <small id="help">
        开仓和平仓可以分别选订单类型。追单市价兜底与到期改报互斥，启用一项会关闭另一项。到期改报只适用于本方限价单。
      </small>
      {error && <p role="alert">{error}</p>}
    </>
  )
  return { tape, form, result, loadPreset, leg, plan }
}
