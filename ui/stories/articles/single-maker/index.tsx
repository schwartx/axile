import { useState } from 'react'
import { ValueSlider } from '@/components/ui/ValueSlider'
import { Choice, Dial, Switch, StoryLink } from '../../core/controls'
import { Story, Chapter } from '../../core/Story'
import { useFrames, useReadingPosition, type Scene, lot, stack, range } from '../../core/motion'
import { useLab } from './lab'
import './maker.css'
import { tapes, seconds, trials, methods, simulate } from './simulation'

function Log({ result }: { result: ReturnType<typeof simulate> }) {
  return (
    <div className="log" aria-live="polite">
      {result.ledger.map((event, i) => (
        <div key={i}>
          <time>{event.t} 秒</time>
          <span>{event.text}</span>
          <span>累计 {event.done} 手</span>
        </div>
      ))}
    </div>
  )
}

const shelf = (i: number) => lot(101 + 62 * i, 93, 'filled')
function Row({ y, x = 101, dx = 62 }: { y: number; x?: number; dx?: number }) {
  return (
    <>
      {range(10).map((i) => (
        <use key={i} href="#slot" x={x + i * dx} y={y} />
      ))}
    </>
  )
}

function priceAxis(first: number, x: (v: number) => number) {
  return (
    <g className="axis">
      <path d="M55 303H705" className="rule" />
      {range(6).map((i) => (
        <g key={i} transform={'translate(' + x(i) + ' 303)'}>
          <path className="rule" d="M0 0V9" />
          <text y="32">{first + i}</text>
        </g>
      ))}
    </g>
  )
}

export default function Maker() {
  const position = useReadingPosition()
  const chapter = Math.round(position)
  const [focus, look] = useState('买一')
  const [mode, quote] = useState('本方价')
  const [fill, fillTo] = useState(4)
  const [move, shift] = useState(3)
  const [ticks, threshold] = useState(2)
  const [elapsed, clock] = useState(6)
  const gap = 5
  const [used, count] = useState(1)
  const max = 3
  const [late, add] = useState(1)
  const [confirmed, confirm] = useState(true)
  const [name, set] = useState('逐步上涨')
  const [method, select] = useState(methods[2])
  const lab = useLab({ name, set })
  const active = mode === '对手价',
    first = active ? 101 : 100,
    best = first + move
  const priceName = active ? '卖一' : '买一'
  const immediate = active ? 4 : 0
  const left = 10 - fill
  const hold = !left
    ? '原单全部成交。'
    : used >= max
      ? '追价次数已经用完。'
      : move < ticks
        ? '还差 ' + (ticks - move) + ' 跳才触发。'
        : elapsed < gap
          ? '还要等 ' + (gap - elapsed) + ' 秒。'
          : ''
  const extra = hold ? 0 : Math.min(late, left)
  const { step, seek, controls } = useFrames(4, 2, chapter === 4 && !hold)
  const done = fill + (step >= 2 ? extra : 0),
    rest = 10 - done
  const cancelled = !hold && step >= 3 && confirmed && rest > 0
  const renewed = cancelled && step === 4
  const stages = ['原单', '请求撤单', '途中回报', '撤单结果', '核对余量']
  const detail =
    hold ||
    [
      '第一张单还剩 ' + left + ' 手，限价 ' + first + '。',
      '撤单请求已经发出，交易所尚未确认。',
      extra ? '原单又成交 ' + extra + ' 手，累计成交 ' + done + ' 手。' : '没有收到新的成交回报。',
      !rest
        ? '原单全部成交。'
        : confirmed
          ? '交易所确认剩余 ' + rest + ' 手已撤。'
          : '撤单未确认，原单仍可能成交。',
      !rest
        ? '已完成，不再报单。'
        : !confirmed
          ? '旧单未确认撤销，不再挂新单。'
          : '重新取价，按' + priceName + ' ' + best + ' 挂出余下的 ' + rest + ' 手。',
    ][step]
  const prices = tapes[name],
    results = trials.map((plan) => simulate(plan, prices))
  const selected = methods.indexOf(method)
  const result = lab.result
  const x = (i: number) => 85 + 118 * i
  const levels = [19, 13, 9, 4, 4, 11, 15, 20]
  const book: Scene = {
    title: '买卖双方还差一跳',
    note: '灰色是盘口里别人的委托。上方这 10 手是你的买单，还没有报出去。',
    map: (i) => lot(380, 162 - 7 * i),
    drawing: (
      <>
        <text x="380" y="48" className="bold">
          待买入 10 手
        </text>
        <path d="M380 191V250M345 270H415" className="guide" />
        <text x="380" y="295">
          1 跳
        </text>
        {levels.map((qty, i) => {
          const px = 65 + 82 * i + (i > 3 ? 56 : 0)
          const hot = i === (focus === '买一' ? 3 : 4)
          return (
            <g key={i} className={hot ? 'hot' : ''}>
              {stack(px, 340, qty)}
              <text x={px} y={317 - qty * 7}>
                {qty} 手
              </text>
              <text x={px} y="389" className="bold">
                {97 + i}
              </text>
              <text x={px} y="418">
                {['买四', '买三', '买二', '买一', '卖一', '卖二', '卖三', '卖四'][i]}
              </text>
            </g>
          )
        })}
      </>
    ),
  }
  const quoteScene: Scene = {
    title: active ? '按卖一买入' : '加入买一的队伍',
    note: active
      ? '卖一的 4 手先和你成交。还差的 6 手只能留在 101 等卖家。'
      : '同价按时间排队。下面 4 手比你来得早，先轮到它们。',
    map: (i) =>
      i < immediate ? shelf(i) : lot(active ? 498 : 262, 322 - 7 * (i - immediate + (active ? 0 : 4))),
    drawing: (
      <>
        <text x="380" y="45" className="bold">
          已成交 {immediate} 手
        </text>
        <Row y={93} />
        <path className="rule" d="M72 352H686" />
        {stack(262, 322, 4)}
        {!active && stack(498, 322, 4)}
        <text x="262" y="391" className="bold">
          100
        </text>
        <text x="498" y="391" className="bold">
          101
        </text>
        <text x="262" y="200">
          {active ? '原有 4 手' : '前面 4 手 + 你的 10 手'}
        </text>
        <text x="498" y="200">
          {active ? '你的 6 手留在原价' : '可卖 4 手'}
        </text>
        <path d={active ? 'M498 228V153Q498 135 480 135H194V117' : 'M262 210V215'} className="guide" />
      </>
    ),
  }
  const fills: Scene = {
    title: '10 手逐笔成交',
    note: '每收到一笔成交回报，就把相应数量移到上面。已成交和未成交加起来仍是 10 手。',
    map: (i) => (i < fill ? shelf(i) : lot(101 + i * 62, 318)),
    drawing: (
      <>
        <text x="380" y="45" className="bold">
          已成交 {fill} 手
        </text>
        <Row y={93} />
        <Row y={318} />
        {range(10).map((i) => (
          <path
            key={i}
            d={'M' + (101 + 62 * i) + ' 286V134m-6 8 6 -9 6 9'}
            className={i < fill ? 'guide' : 'rule'}
          />
        ))}
        <text x="380" y="380" className="bold">
          限价 {first}　·　还剩 {left} 手
        </text>
        <text x="380" y="417">
          10 − {fill} = {left}
        </text>
      </>
    ),
  }
  const chase: Scene = {
    title: '行情动了，委托还在原价',
    note: hold || '满足追价条件。先申请撤单，之后能否重报还要等交易所的回音。',
    map: (i) => (i < fill ? shelf(i) : lot(x(0), 274 - (i - fill) * 7)),
    drawing: (
      <>
        <Row y={93} />
        <text x="380" y="45" className="bold">
          已成交 {fill} 手
        </text>
        {priceAxis(first, x)}
        <g className="pointer" style={{ transform: 'translateX(' + x(move) + 'px)' }}>
          <text y="172" className="bold">
            {priceName} {best}
          </text>
          <path d="M0 185V293m-6 -8 6 8 6 -8" className="guide" />
        </g>
        <text x={x(0)} y="389">
          {left ? '原单 ' + left + ' 手' : '已完成'}
        </text>
        <g className="pointer warn" style={{ transform: 'translateX(' + x(ticks) + 'px)' }}>
          <path d="M0 344V365" className="rule" />
          <text y="389">门槛 {first + ticks}</text>
        </g>
      </>
    ),
  }
  const cancellation: Scene = {
    title: hold ? '原单的状态' : stages[step],
    note: detail,
    map: (i) =>
      i < done
        ? shelf(i)
        : cancelled && !renewed
          ? lot(101 + 62 * i, 240, 'revoked')
          : lot(x(renewed ? move : 0), 274 - (i - done) * 7),
    drawing: (
      <>
        <Row y={93} />
        <text x="380" y="45" className="bold">
          累计成交 {done} 手
        </text>
        {priceAxis(first, x)}
        {move > 0 && <path className="guide" d={'M132 275H' + (x(move) - 37) + 'm-8 -6 8 6 -8 6'} />}
        <text x={x(0)} y="385">
          {!rest ? '已完成' : cancelled ? '已撤销' : '原单 ' + rest + ' 手'}
        </text>
        {move > 0 && (
          <text x={x(move)} y="385">
            {renewed ? '新单 ' + rest + ' 手' : priceName}
          </text>
        )}
        <text x="380" y="166" className="bold">
          {cancelled && !renewed ? '已撤 ' + rest + ' 手，尚未重报' : '还要买 ' + rest + ' 手'}
        </text>
      </>
    ),
  }
  const comparison: Scene = {
    title: '同一分钟，三种做法',
    note: '下方从左到右每片是一手。实色表示买到了，空心表示还差这些。均价只算实际成交。',
    map: (i) => lot(195 + 49 * i, 226 + selected * 80, i < results[selected].done ? 'filled' : 'unfilled'),
    drawing: (
      <>
        <path d="M105 35V127H700" className="rule" />
        <path d="M593 24H700V127H593Z" fill="var(--soft)" />
        <text x="54" y="47">
          104
        </text>
        <text x="54" y="129">
          100
        </text>
        <path
          key={name}
          className="price-path"
          pathLength={100}
          d={
            'M105 124 ' +
            prices.map((v, i) => 'H' + (105 + seconds[i] * 9.75) + 'V' + (124 - (v - 100) * 21)).join(' ') +
            ' H690'
          }
        />
        {prices.map((v, i) => (
          <circle key={i} cx={105 + seconds[i] * 9.75} cy={124 - (v - 100) * 21} r="4" fill="var(--a)" />
        ))}
        {[0, 20, 40, 50, 60].map((n) => (
          <text key={n} x={105 + n * 9.75} y="154">
            {n}s
          </text>
        ))}
        <text x="51" y="89">
          买一
        </text>
        {results.map((r, j) => (
          <g key={j} transform={'translate(0 ' + (226 + j * 80) + ')'} opacity={selected === j ? 1 : 0.75}>
            <text x="86" y="-4" className={selected === j ? 'selected' : 'medium'}>
              {methods[j]}
            </text>
            <text x="86" y="20">
              {r.finish} 秒
            </text>
            {j !== selected &&
              range(10).map((i) => (
                <use key={i} href="#tile" x={195 + i * 49} className={i < r.done ? 'filled' : 'unfilled'} />
              ))}
            <text x="705" y="-4" className="medium">
              {r.done} 手
            </text>
            <text x="705" y="20">
              {r.avg}
            </text>
          </g>
        ))}
      </>
    ),
  }
  const experiment: Scene = {
    title: lab.leg + ' · 模拟结果',
    note: result
      ? result.unknown
        ? '缺少盘口，无法推算成交。'
        : result.ledger.at(-1)!.text + '。'
      : '请先修正左侧参数。',
    map: (i) => (i < (result?.done ?? 0) ? shelf(i) : lot(101 + i * 62, 226, 'unfilled')),
    drawing: (
      <>
        <text x="380" y="41" className="bold">
          {!result || result.unknown ? '成交量未知' : '已成交 ' + result.done + ' 手'}
        </text>
        <Row y={93} />
        <Row y={226} />
        <text x="380" y="176">
          {result && !result.unknown ? '未成交 ' + (10 - result.done) + ' 手' : '未计算'}
        </text>
        {['成交均价', '用时', '任务数量'].map((v, i) => (
          <g key={v}>
            <text x={152 + i * 228} y="316">
              {v}
            </text>
            <text className="large" x={152 + i * 228} y="364">
              {[result?.avg ?? '—', !result || result.unknown ? '—' : result.finish + ' 秒', '10 手'][i]}
            </text>
          </g>
        ))}
      </>
    ),
  }

  const [adjust, more] = useState(false)
  const snap = (i: number) => seek(i)
  return (
    <Story
      position={position}
      lots={10}
      pending={chapter >= 5 ? '未成交' : '待成交'}
      outstanding={chapter === 4 ? '已撤' : undefined}
    >
      <Chapter label="买一和卖一" kicker="单笔委托" scene={book}>
        <h1>SINGLE-MAKER</h1>
        <p className="lead">
          你想买回 10 手，平掉手里的空头仓位。眼前有人愿意按 101 卖。你也可以出 100，等卖家来找你。
        </p>
        <p>
          SINGLE-MAKER 会把 10 手一次报出去。接下来，它会跟踪这张委托，直到买够、需要换价，或等到约定的时间。
        </p>
        <p>
          先看盘口。左边买家最高出到 <b>100</b>，右边卖家最低要 <b>101</b>
          。中间差了一个最小价位，也就是一跳。
        </p>
        <Choice name="查看盘口" items={['买一', '卖一']} value={focus} set={look} />
        <small>
          {focus === '买一' ? '买一有 4 手在 100 等着买。' : '卖一的 4 手要价 101，再往上一档是 102。'}
        </small>
        <StoryLink className="next" href="#s1">
          往下看这 10 手怎么排队 ↓
        </StoryLink>
      </Chapter>
      <Chapter label="排队或直接买" kicker="报价" scene={quoteScene}>
        <h2>先把这张买单放进盘口</h2>
        <p>
          报 100 时，你加入了买家的队伍。同价按时间排队，前面那 4 手要先成交或撤走。假如此刻有人按 100 卖出 4
          手，你一手也买不到。
        </p>
        <Choice
          name="买单报价"
          value={mode}
          items={['本方价', '对手价']}
          set={(v) => {
            quote(v)
            fillTo(4)
            snap(2)
          }}
        />
        <p>
          {active
            ? '改报 101，卖一的 4 手立即和你成交。卖二开价 102，超过了你的限价，剩余 6 手只能在 101 等。'
            : '试着选「对手价」。把限价提到 101，看看哪几手会先成交。'}
        </p>
        <p>
          跟买家一起排队叫本方价（PASSIVE）。接受卖家的报价叫对手价（ACTIVE）。卖出时恰好反过来，本方取卖一，对手取买一。
        </p>
        <small>两种报价都从同一张盘口开始。继续往下，沿用你选的{mode}。</small>
      </Chapter>
      <Chapter label="一张单的去向" kicker="成交" scene={fills}>
        <h2>报了 10 手，买到了几手</h2>
        <p>目标持仓是 0，当前持仓是 −10。算法算出的差量是 +10，向交易所发出一张限价 {first} 的买入平仓单。</p>
        <p>
          {active
            ? '卖一已经给了你 4 手。假如又有卖家愿意接受 101，成交就会继续。'
            : '等前面的买家离开队伍，终于轮到了你。随后每来一笔成交回报，图里就有薄片移到上方。'}
        </p>
        <Dial
          name="原单累计成交"
          min={immediate}
          max={10}
          value={fill}
          set={(v) => {
            fillTo(v)
            snap(2)
          }}
        />
        <p>
          {left ? (
            <>
              已成交 <b>{fill} 手</b>，还要买 <b>{left} 手</b>。这 {left} 手仍然挂在原单上，算法不会再报一次。
            </>
          ) : (
            '刚好全部成交。核对持仓已回到零，这笔任务就结束了。往左拖几手，可以继续试验追价。'
          )}
        </p>
        <small>如果目标是从空头反手做多，还要等平仓结束并确认持仓，才会开多仓。</small>
      </Chapter>
      <Chapter label="追价的条件" kicker="追价" scene={chase}>
        <h2>{left ? priceName + '变了，原单仍在 ' + first : '买够以后，价格还在变'}</h2>
        <p>
          {left
            ? '出价更高的买家排到了前面。如果想跟上，就得先撤单，再按新价格排队。'
            : '第一张委托已经完成，接下来的行情不会触发新单。'}
          本节打开追价，关闭市价兜底。
        </p>
        <Dial
          name={priceName + '上涨'}
          unit=" 跳"
          max={5}
          value={move}
          set={(v) => {
            shift(v)
            snap(2)
          }}
        />
        <Dial
          name="追价门槛"
          unit=" 跳"
          min={1}
          max={5}
          value={ticks}
          set={(v) => {
            threshold(v)
            snap(2)
          }}
        />
        <p>
          {hold || (
            <>
              偏离了 {move} 跳，达到门槛。若撤单后盘口不再变动，新单会报 <b>{best}</b>
              。门槛只决定什么时候动手。
            </>
          )}
        </p>
        <Choice
          name="追价条件"
          items={['间隔已过', '间隔未到', '次数用完']}
          value={used >= max ? '次数用完' : elapsed < gap ? '间隔未到' : '间隔已过'}
          set={(v) => {
            count(v === '次数用完' ? max : 1)
            clock(v === '间隔未到' ? 2 : 6)
            snap(2)
          }}
        />
        <small>
          单独检验一次追价。假设最短间隔 {gap} 秒，距上次追价 {elapsed} 秒，已用 {used} / {max}{' '}
          次。卖单只看报价向下的偏离。
        </small>
      </Chapter>
      <Chapter label="撤单期间" kicker="撤单" scene={cancellation}>
        <h2>撤单请求和确认之间</h2>
        {hold ? (
          <>
            <p>{hold} 当前这条路径没有发出撤单请求。</p>
            <StoryLink
              className="next"
              href="#s2"
              onClick={() => {
                fillTo(4)
                shift(3)
                threshold(2)
                clock(6)
                count(1)
                snap(2)
              }}
            >
              用成交 4 手、上涨 3 跳的例子再走一遍 ↑
            </StoryLink>
          </>
        ) : (
          <>
            <p>
              原单还有 {left}{' '}
              手。算法发出撤单请求，交易所却可能先回报一笔成交。沿着时间往前走，观察下方还挂着的数量。
            </p>
            <div className="between">
              <strong>{stages[step]}</strong>
              {controls}
            </div>
            <ValueSlider
              label="回放阶段"
              value={step}
              min={0}
              max={4}
              step={1}
              onChange={snap}
              formatValue={(v) => stages[v] ?? ''}
            />
            <Dial
              name="撤单途中成交"
              max={left}
              value={extra}
              set={(v) => {
                add(v)
                snap(4)
              }}
            />
            <Switch
              id="ack"
              name="模拟交易所会确认撤单"
              checked={confirmed}
              description="ack-hint"
              disabled={extra === left}
              set={(v) => {
                confirm(v)
                snap(4)
              }}
            />
            <p id="ack-hint">
              {step < 2 ? (
                '旧单仍有可能成交。'
              ) : !rest ? (
                '10 手全部成交，已经不需要新单了。'
              ) : (
                <>
                  10 − {fill} − {extra} = <b>{rest} 手</b>。
                  {renewed
                    ? '新单只挂这部分。'
                    : cancelled
                      ? '余量已撤，接下来才能重报。'
                      : '还没确认撤销，旧单仍有可能成交。'}
                </>
              )}
            </p>
          </>
        )}
      </Chapter>
      <Chapter label="三种执行结果" kicker="同一段行情" scene={comparison}>
        <h2>如果当时一直等呢</h2>
        <p>
          把 10 手放回起点。三次都在 100 买入排队，等一分钟。第一次不改价，第二次每落后 2
          跳就尝试追价，第三次只在最后 10 秒考虑改报一次卖一，最多让 4 跳。
        </p>
        {lab.tape}
        <p>
          {name === '逐步上涨'
            ? '原价等待的均价最低。再数一下实色薄片，有 6 手根本没买到。'
            : name === '冲高回落'
              ? '价格回到 100，原地等待也能买够。追上去的几手却付了更高的价格。'
              : '买一始终没离开原价两跳，第二次和第一次走出了同样的结果。'}
        </p>
        <Choice
          name="查看逐笔成交"
          value={method}
          items={methods}
          set={(v) => {
            select(v)
            lab.loadPreset(v)
          }}
        />
        <Log result={results[selected]} />
        <Switch id="model" name="查看撮合假设" checked={adjust} set={more} description="model-hint" />
        <small id="model-hint">
          {adjust
            ? '在 0、5、12、20、30、40、50、55、59 秒依次观察盘口。轮到买单的卖出量分别为 0、4、0、0、2、1、0、2、4 手，限价不低于买一才计入。再撮合卖一，每次有 4 手，比买一高一跳。最后判断换价，假定撤单立即确认，最短追价间隔 5 秒，最多追 5 次。'
            : '独立模拟，不计费用。用时算到买够或等待结束。'}
        </small>
      </Chapter>
      <Chapter label="参数实验室" scene={experiment}>
        <h2>改一个条件，再看结果</h2>
        <p>
          沿用「{name}」。
          {lab.plan.deadline && name === '逐步上涨'
            ? '第 50 秒卖一到了 104，只比买一高一跳。可从第一张单的 100 算起，已经差了 4 跳。试着把上限改成 3。'
            : lab.plan.chase
              ? '试试只改追价门槛。观察哪一笔成交消失了，哪一笔换了价格。'
              : '可以在上节切换行情，也可以在这里载入另一组参数。'}
        </p>
        {lab.form}
        {result && <Log result={result} />}
        <h3>回到账户</h3>
        <p>
          新建配置默认报对手价，等待 60 秒，追单和到期改报关闭。想把交易按时间摊开，可以看{' '}
          <StoryLink href="?article=twap">TWAP</StoryLink>。
        </p>
        <p>计时结束，仍要核对实际持仓、成交回报和在场委托。未成交的量不一定已经撤掉。</p>
        <small>
          本地教学模拟，沿用上一节的撮合规则。第 59
          秒后不再生成行情。假定交易接口支持市价单，卖一不足时按卖二成交。缺报价示例中最新价为 99，第 5
          秒恢复行情。实际市价成交没有限价保护。
        </small>
        <StoryLink className="next" href="#s0">
          回到第一张盘口 ↑
        </StoryLink>
      </Chapter>
    </Story>
  )
}
