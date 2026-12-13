import { useState } from 'react'
import { ValueSlider } from '@/components/ui/ValueSlider'
import { Choice, Dial, Switch, StoryLink } from '../../core/controls'
import { Story, Chapter } from '../../core/Story'
import { useFrames, useReadingPosition, type Scene, lot, stack, range } from '../../core/motion'
import { NumberTicker } from '@/components/ui/NumberTicker'
import './twap.css'
import { time, timeline } from './timeline'
import { schedule } from './simulation'

export default function Twap() {
  const position = useReadingPosition(),
    chapter = Math.round(position)
  const [first, setFirst] = useState(6)
  const [limits, change] = useState<Record<number, number>>({ 1: 12, 8: 5, 9: 11 })
  const rows = schedule(10, { ...limits, 0: first })
  const { step, seek, controls } = useFrames(9, 1, chapter === 4)
  const current = rows[step],
    last = rows[9]
  const [n, count] = useState(10),
    [minutes, duration] = useState(5)
  const [advanced, expand] = useState(false),
    [wait, setWait] = useState(60)
  const [cap, setCap] = useState(9)
  const interval = (60 * minutes) / n
  const lab = schedule(n, Object.fromEntries(range(n).map((i) => [i, cap])))
  const final = lab[n - 1]
  const opening: Scene = {
    title: '100 手买单，卖一只有 12 手',
    note: '左边是要买的 100 手。右边是此刻挂在卖一、卖二和卖三的委托，每层一手。',
    map: (i) => lot(102 + 60 * Math.floor(i / 25), 314 - (i % 25) * 8),
    drawing: (
      <>
        <path className="rule" d="M54 346H713 M368 54V397" />
        <text x="192" y="61" className="large">
          买入 100 手
        </text>
        <text x="192" y="384">
          你的委托
        </text>
        <text x="546" y="61" className="bold">
          此刻的卖盘
        </text>
        {[12, 18, 26].map((v, k) => (
          <g key={k} transform={'translate(' + (436 + 110 * k) + ' 0)'}>
            {stack(0, 314, v)}
            <text y={314 - v * 7 - 28} className={k ? 'medium' : 'selected'}>
              {v} 手
            </text>
            <text y="382">{['卖一', '卖二', '卖三'][k]}</text>
            <text y="411" className="bold">
              {101 + k}
            </text>
          </g>
        ))}
      </>
    ),
  }

  return (
    <Story
      position={position}
      lots={100}
      pending="待买"
      outstanding={chapter >= 2 && chapter !== 3 ? '本片未成交' : undefined}
    >
      <Chapter label="一笔买单" kicker="时间加权平均" scene={opening}>
        <h1>TWAP</h1>
        <p className="lead">
          你还要买 100 手。眼下，愿意按 101 卖给你的只有 12 手。把卖二、卖三也买完，一共才 56 手。
        </p>
        <p>
          假如你有五分钟，可以先买 10 手。等半分钟，再看一次卖盘。期间可能有人来补单，也可能连 101
          这个价都找不到了。
        </p>
        <p>TWAP 把买入分散到这五分钟里。我们跟着这 100 手走一遍，看看每次轮到它下单，究竟报多少。</p>
        <StoryLink className="next" href="#s1">
          把这笔买单摊开 ↓
        </StoryLink>
      </Chapter>
      <Chapter label="分配时间" scene={timeline(rows, 300, -1)}>
        <h2>五分钟，十次买入机会</h2>
        <p>
          从现在开始，每过 30 秒报一笔。第一笔现在就报，第二笔在 00:30，最后一笔在 04:30，留出最后半分钟等成交。
        </p>
        <p>
          100 手分成十份，每份 10 手。按这个进度，第一分钟结束时应该买到 <b>20 手</b>，两分半时买到 50
          手，五分钟时买到 100 手。
        </p>
        <p>图上每一摞都一样高。等第一笔成交回报回来，后面的报单量就可能变了。</p>
      </Chapter>
      <Chapter label="第一笔成交" scene={timeline(rows, 300, 0)}>
        <h2>第一笔报了 10 手，买到 {first} 手</h2>
        <p>
          刚才卖一还有 12 手。假设买单到达时，
          {first === 0 ? (
            '这一档已经被买空。'
          ) : (
            <>
              按 101 还能买到 <b>{first} 手</b>。
            </>
          )}
          这半分钟里
          {first === 10 ? '第一笔已经全部成交。' : <>没有新的卖单补进来。余下 {10 - first} 手已确认撤销。</>}
        </p>
        <Dial name="第一笔成交量" value={first} max={10} set={setFirst} />
        <p>
          如果下一笔照旧报 10 手，就算全部成交，前两笔合计买到 {10 + first} 手。
          {first === 10 ? '正好赶上进度。' : '离第一分钟的目标还差 ' + (10 - first) + ' 手。'}
        </p>
        <small>拖动滑块试试。实色薄片代表已经买到的手数。</small>
      </Chapter>
      <Chapter label="第二笔报量" scene={timeline(rows, 300, 1, true)}>
        <h2>00:30，这次要报 {20 - first} 手</h2>
        <p>
          看第二摞。
          {first === 10 ? (
            '第一笔没有留下欠量，第二笔只需报原定的 10 手。'
          ) : (
            <>
              原来这里有 10 手。第一笔没买到的 <b>{10 - first} 手</b>
              也移了过来。上一张委托已经撤掉，这些量会按新的盘口重新报价。
            </>
          )}
        </p>
        <p>到了第二片，计划累计买入 20 手。扣掉收到成交回报的部分，就知道这次要报多少。</p>
        <div className="equation">
          20 − {first} ={' '}
          <b>
            <NumberTicker value={20 - first} scrub /> 手
          </b>
        </div>
        <Dial name="调整第一笔成交量" value={first} max={10} set={setFirst} />
        <small>第一笔每多成交一手，第二笔就少报一手。前两片的累计目标始终是 20 手。</small>
      </Chapter>
      <Chapter label="逐笔回放" scene={timeline(rows, 300, step)}>
        <h2>
          第 {step + 1} 笔，{current.missing ? '还差 ' + current.missing + ' 手' : '赶上了计划'}
        </h2>
        <p>
          到 {time(step * 30)}，已经买到 {current.before} 手。这一片的累计目标是 {current.target} 手，所以报了{' '}
          <b>{current.order} 手</b>。这次成交 {current.filled} 手，累计买到 {current.total} 手。
        </p>
        <div className="between">
          <strong>
            {time(step * 30)}　发出第 {step + 1} 笔
          </strong>
          {controls}
        </div>
        <ValueSlider
          label="逐笔回放"
          min={0}
          max={9}
          step={1}
          value={step}
          onChange={seek}
          formatValue={(v) => String(v + 1)}
        />
        <Dial
          name="本笔成交量"
          max={current.order}
          value={current.filled}
          set={(v) => {
            seek(step)
            if (step === 0) setFirst(v)
            else change({ ...limits, [step]: v })
          }}
        />
        <p>
          {step < 9 ? (
            <>
              下一笔要报{' '}
              <b>
                {rows[step + 1].target} − {current.total} = {rows[step + 1].order} 手
              </b>
              。{current.missing ? '其中 ' + current.missing + ' 手是这次没买到的。' : '这次没有留下欠量。'}
            </>
          ) : (
            '这已经是最后一笔了。'
          )}
        </p>
        <small>
          每摞上方标出已结束各笔的成交量、当前报单量和后续计划量。修改过的成交量会作为该笔的成交上限保留。假设未成交委托均及时撤销。
        </small>
      </Chapter>
      <Chapter label="最后一笔" scene={timeline(rows, 300, 9)}>
        <h2>到 04:30，还要买 {last.order} 手</h2>
        <p>
          前九笔合计买到 {last.before} 手。
          {last.order > 10
            ? '前面欠下 ' + (last.order - 10) + ' 手，全都落在了最后一笔。'
            : '进度正好，最后照常报 10 手。'}
          这次能不能买够，取决于最后这张委托的成交回报。
        </p>
        <Dial
          name="最后一笔成交量"
          value={last.filled}
          max={last.order}
          set={(v) => change({ ...limits, 9: v })}
        />
        <p>
          最后买到{' '}
          <b>
            {last.before} + {last.filled} = {last.total} 手
          </b>
          。
          {last.missing
            ? '计划已经走完，仍有 ' + last.missing + ' 手没买到。没有第十一笔自动接手。'
            : '这一次买够了 100 手。'}
        </p>
        <StoryLink className="next" href="#s4" onClick={() => seek(8)}>
          回到第九笔，少买几手试试 ↑
        </StoryLink>
      </Chapter>
      <Chapter label="参数实验室" scene={timeline(lab, minutes * 60, n - 1)}>
        <h2>把同样的 100 手再分一次</h2>
        <p>重新从零开始。假设每次报单最多能买到 {cap} 手。保持这个条件，换个片数，看看最后一摞有多高。</p>
        <div className="field">
          计划时长
          <Choice
            name="计划时长"
            items={['1 分钟', '3 分钟', '5 分钟', '10 分钟']}
            value={minutes + ' 分钟'}
            set={(v) => duration(parseInt(v))}
          />
        </div>
        <div className="field">
          切片数量
          <Choice
            name="切片数量"
            items={['5 片', '10 片', '20 片']}
            value={n + ' 片'}
            set={(v) => count(parseInt(v))}
          />
        </div>
        <Dial name="每笔最多成交" value={cap} max={25} set={setCap} />
        <p>
          每 <b>{interval} 秒</b>计划买 {100 / n} 手。最后一笔报 {final.order} 手，成交 {final.filled} 手。
          {final.missing ? '合计还差 ' + final.missing + ' 手。' : '全部买够。'}
        </p>
        <Switch name="查看单片等待时间" id="wait" description="hint" checked={advanced} set={expand} />
        {advanced && <Dial name="单片等待上限" min={1} max={120} value={wait} unit=" 秒" set={setWait} />}
        <small id="hint">
          每片最多等 {Math.min(wait, interval)} 秒，取等待上限 {wait} 秒和片间隔 {interval}{' '}
          秒中较小的值。这里固定了每笔的成交上限，所以只改时长会改变节奏，成交量保持不变。
        </small>
        <p>
          实际买入时，主动报价取卖一，被动报价取买一。两种报价都可能留下余量。计划时长用来安排报单，实际结束时间可能推迟，成交均价也可能偏离市场的时间加权平均价。
        </p>
        <small>本地教学模拟。实际成交以持仓和订单回报为准。</small>
        <StoryLink className="next" href="#s0">
          回到第一张盘口 ↑
        </StoryLink>
      </Chapter>
    </Story>
  )
}
