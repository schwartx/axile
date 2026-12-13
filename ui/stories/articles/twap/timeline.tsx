import { lot, type Scene } from '../../core/motion'
import type { schedule } from './simulation'
export const time = (n: number) => [Math.floor(n / 60), n % 60].map((v) => String(v).padStart(2, '0')).join(':')
type Rows = ReturnType<typeof schedule>
const xAt = (i: number, n = 10) => 380 + (i - (n - 1) / 2) * (n === 5 ? 128 : 660 / n)
export function timeline(rows: Rows, seconds: number, at: number, merged = false): Scene {
  const n = rows.length,
    size = 100 / n
  const row = rows[at]
  const interval = seconds / n
  const peak = Math.max(size, ...rows.slice(0, at + 1).map((r) => r.order))
  const pitch = Math.min(n === 20 ? 6 : 11, 162 / peak)
  const x = (i: number) => xAt(i, n)
  const last = rows[n - 1]
  const full = at === n - 1
  const title =
    at < 0
      ? '每 ' + interval + ' 秒，计划买 ' + size + ' 手'
      : merged
        ? '第二笔报 ' + row.order + ' 手'
        : full
          ? n + ' 片结束，买到 ' + last.total + ' 手'
          : '第 ' + (at + 1) + ' 笔，成交 ' + row.filled + ' 手'
  return {
    title,
    compact: n === 20,
    note:
      at < 0
        ? '下方是计划报单时刻。第一笔从 00:00 开始，最后一笔在 ' + time(seconds - interval) + ' 报出。'
        : merged
          ? '第二片累计目标 20 手，减去已经买到的 ' + row.before + ' 手。这一摞还在等成交回报。'
          : full
            ? '累计成交 ' +
              last.total +
              ' 手。' +
              (last.missing
                ? '最后一摞有 ' + last.missing + ' 手未成交，已经没有下一片。'
                : '这次正好买够 100 手。')
            : '第 ' +
              (at + 1) +
              ' 片结束，累计成交 ' +
              row.total +
              ' 手。' +
              (row.missing
                ? '还差 ' + row.missing + ' 手，下一笔要报 ' + rows[at + 1].order + ' 手。'
                : '进度赶上了计划。'),
    map: (i) => {
      const group = Math.floor(i / size)
      if (group > at) return lot(x(group), 320 - (i % size) * pitch)
      const k = rows.findIndex((r, j) => j < at && i < r.total)
      if (k >= 0) return lot(x(k), 320 - (i - rows[k].before) * pitch, 'filled')
      return lot(
        x(at),
        320 - (i - row.before) * pitch,
        merged ? 'pending' : i < row.total ? 'filled' : 'revoked',
      )
    },
    drawing: (
      <>
        <g className="tw-numbers">
          {(at < 0
            ? [
                ['总量', '100 手'],
                ['计划时长', time(seconds)],
                ['切片', n + ' 片'],
              ]
            : merged
              ? [
                  ['累计目标', '20 手'],
                  ['已成交', row.before + ' 手'],
                  ['本次报单', row.order + ' 手'],
                ]
              : [
                  ['累计目标', row.target + ' 手'],
                  ['累计成交', row.total + ' 手'],
                  ['还差', row.missing + ' 手'],
                ]
          ).map(([label, v], i) => (
            <g key={label} transform={'translate(' + (155 + 225 * i) + ' 0)'}>
              <text y="35">{label}</text>
              <text className={i === 1 ? 'large selected' : 'large'} y="76">
                {v}
              </text>
            </g>
          ))}
        </g>
        <path className="rule" d="M38 103H722 M36 358H724" />
        {at >= 0 && (
          <g className="pointer" style={{ transform: 'translateX(' + x(at) + 'px)' }}>
            <rect
              x={n === 20 ? -16 : -31}
              width={n === 20 ? 32 : 62}
              y="116"
              height="231"
              rx="8"
              fill="var(--soft)"
            />
            <path d="M-6 351H6L0 358Z" fill="var(--a)" />
          </g>
        )}
        {rows.map((r, k) => {
          const past = k < at,
            active = k === at
          const count = past ? r.filled : active ? r.order : size
          return (
            <g key={k} transform={'translate(' + x(k) + ' 0)'}>
              <text className={active ? 'selected' : 'medium'} y={320 - count * pitch - 22}>
                {count}
              </text>
              <path className="rule" d="M0 358v9" />
              {!active && (n < 20 || (k % 2 === 0 && k < n - 2)) && (
                <text y="391" className={active ? 'selected' : ''}>
                  {time(k * interval)}
                </text>
              )}
              {active && (
                <text y="391" className="selected">
                  {time(k * interval)}
                </text>
              )}
            </g>
          )
        })}
      </>
    ),
  }
}
