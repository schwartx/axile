import { range, type Scene } from './motion'
import type { ReactElement, ReactNode } from 'react'
import { ThemeToggle } from '@/components/ThemeToggle'
import { StoryLink } from './controls'
type StageProps = { scenes: Scene[]; position: number; lots: number; pending?: string; outstanding?: string }
function Canvas({ scenes, position, lots, pending = '待成交', outstanding }: StageProps) {
  const start = Math.floor(position),
    end = Math.ceil(position),
    progress = position - start
  const current = Math.round(position),
    scene = scenes[current]
  return (
    <aside className="stage">
      <figure>
        <div className="stage-heading">
          <span>
            {ordinal(current + 1)}　/　{ordinal(scenes.length)}
          </span>
          <strong>{scene.title}</strong>
        </div>
        <svg
          className={start === end ? 'still' : 'scrub'}
          viewBox="0 0 760 442"
          role="img"
          aria-label={scene.title + '。' + scene.note}
        >
          <defs>
            <pattern id="paper" patternUnits="userSpaceOnUse" width="19" height="19">
              <circle cx="1" cy="1" r="1" fill="var(--color-border-strong)" opacity=".52" />
            </pattern>
            <path
              id="slot"
              d="M-26 0L0 -12 26 0 0 12Z"
              fill="none"
              stroke="var(--color-border-strong)"
              strokeDasharray="3 4"
            />
            <g id="tile" stroke="currentColor" strokeLinejoin="round" strokeWidth="1.2">
              <path d="M-26 0L0 -12 26 0V7L0 19 -26 7Z" fill="var(--paper)" />
              <path d="M-26 0L0 -12 26 0 0 12Z" fill="currentColor" fillOpacity="var(--top,.16)" />
              <path d="M-26 0L0 12V19L-26 7Z" fill="currentColor" fillOpacity=".35" />
              <path d="M26 0L0 12V19L26 7Z" fill="currentColor" fillOpacity=".62" />
            </g>
          </defs>
          <rect width="760" height="442" fill="url(#paper)" />
          {scenes.map(
            (s, k) =>
              Math.abs(position - k) < 1 && (
                <g key={k} opacity={Math.max(0, 1 - Math.abs(position - k) * 1.86)}>
                  {s.drawing}
                </g>
              ),
          )}
          {range(lots).map((i) => {
            const from = scenes[start].map(i),
              to = scenes[end].map(i)
            const t = Math.max(0, Math.min(1, (progress - (i % 10) * 0.018) / 0.838))
            const x = from.x + (to.x - from.x) * t
            const lift = Math.min(42, Math.abs(to.x - from.x) * 0.12)
            const y = from.y + (to.y - from.y) * t - 4 * t * (1 - t) * lift
            return (
              <g
                key={i}
                data-lot={i + 1}
                className={'lot ' + (t < 0.5 ? from.state : to.state)}
                style={{
                  transform: 'translate(' + x + 'px,' + y + 'px)',
                  transitionDelay: (i % 10) * 15 + 'ms',
                }}
              >
                <use href="#tile" transform={scene.compact ? 'scale(.57)' : undefined} />
              </g>
            )
          })}
        </svg>
        <div className="legend">
          <span>一层代表 1 手</span>
          <span>{pending}</span>
          <span>已成交</span>
          {outstanding && <span>{outstanding}</span>}
        </div>
        <figcaption>{scene.note}</figcaption>
      </figure>
    </aside>
  )
}

const ordinal = (value: number) => String(value).padStart(2, '0')

type ChapterProps = { label: string; kicker?: string; scene: Scene; children: ReactNode }

export function Chapter({ children }: ChapterProps) {
  return <>{children}</>
}

export function Story({
  children,
  ...stage
}: Omit<StageProps, 'scenes'> & { children: ReactElement<ChapterProps>[] }) {
  const scenes = children.map((c) => c.props.scene)
  const { position } = stage
  const chapter = Math.round(position)
  return (
    <div className="journey">
      <header>
        <StoryLink href="#s0" className="brand">
          <svg width="25" height="28" viewBox="0 0 25 28" fill="none" stroke="var(--a)" strokeWidth="1.6">
            <path d="M1 8 12 2 24 8 12 14Z M1 14 12 20 24 14 M1 20 12 26 24 20" />
          </svg>
          Axile
        </StoryLink>
        <nav aria-label="章节">
          {children.map(({ props: { label } }, i) => (
            <StoryLink key={label} href={'#s' + i} aria-current={chapter === i ? 'location' : undefined}>
              <small>{ordinal(i + 1)}</small>
              {label}
            </StoryLink>
          ))}
        </nav>
        <ThemeToggle />
        <i className="progress" style={{ transform: 'scaleX(' + (position + 1) / children.length + ')' }} />
      </header>
      <main>
        <article className="copy">
          {children.map((part, i) => (
            <section key={part.props.label} id={'s' + i}>
              <div className="kicker">
                {i === 0 ? '执行算法图解' : ordinal(i + 1)}　 /　 {part.props.kicker ?? part.props.label}
              </div>
              {part}
            </section>
          ))}
        </article>
        <Canvas {...stage} scenes={scenes} />
      </main>
    </div>
  )
}
