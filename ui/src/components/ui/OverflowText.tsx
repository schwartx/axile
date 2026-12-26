import { useLayoutEffect, useRef, useState, type CSSProperties } from 'react'

import { Tooltip } from '@/components/ui/Tooltip'
import {
  OVERFLOW_TEXT_DELAY_MS,
  overflowTextDistance,
  overflowTextDuration,
} from '@/components/ui/overflowTextMotion'

type OverflowTextStyle = CSSProperties & {
  '--overflow-text-delay': string
  '--overflow-text-distance': string
  '--overflow-text-duration': string
}

interface OverflowTextProps {
  /** 单行显示的完整文本。 */
  text: string
  /** 槽位的布局、字色与排版类；组件自身负责单行裁切。 */
  className?: string
}

/**
 * 单行溢出文本：静态时显示省略号，悬停后在原槽内播放完整内容。
 *
 * 静态层维持原有行高与省略号；播放层绝对定位，不参与布局。只有实测溢出时才挂动效，
 * 系统偏好减少动态效果时保留静态省略，在提示层中显示完整文本。
 */
export function OverflowText({ text, className = '' }: OverflowTextProps) {
  const [viewport, setViewport] = useState<HTMLSpanElement | null>(null)
  const contentRef = useRef<HTMLSpanElement>(null)
  const [distance, setDistance] = useState(0)
  const [reduceMotion, setReduceMotion] = useState(false)

  // 表格可能有数千个文本槽。仅悬停的槽位需要播放层、尺寸观察和动态效果偏好。
  useLayoutEffect(() => {
    const content = contentRef.current
    if (!viewport || !content) return
    const media = window.matchMedia?.('(prefers-reduced-motion: reduce)')
    const measure = () => setDistance(overflowTextDistance(content.offsetWidth, viewport.clientWidth))
    const updateMotion = () => setReduceMotion(!!media?.matches)
    updateMotion()
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(viewport)
    observer.observe(content)
    media?.addEventListener('change', updateMotion)
    return () => {
      observer.disconnect()
      media?.removeEventListener('change', updateMotion)
    }
  }, [viewport, text])

  const duration = overflowTextDuration(distance)
  const style: OverflowTextStyle | undefined = distance > 0 ? {
    '--overflow-text-delay': `${OVERFLOW_TEXT_DELAY_MS}ms`,
    '--overflow-text-distance': `${distance}px`,
    '--overflow-text-duration': `${duration}ms`,
  } : undefined

  return (
    <span
      onMouseEnter={event => setViewport(event.currentTarget)}
      onMouseLeave={() => {
        setViewport(null)
        setDistance(0)
      }}
      className={`overflow-text relative block min-w-0 ${className}`.trim()}
      data-overflow={distance > 0 ? 'true' : 'false'}
      style={style}
    >
      <span className="overflow-text-static block truncate">{text}</span>
      {viewport && (
        <span className="overflow-text-motion pointer-events-none invisible absolute inset-0 overflow-hidden" aria-hidden>
          <span ref={contentRef} key={text} className="overflow-text-track block w-max min-w-full whitespace-nowrap">
            {text}
          </span>
        </span>
      )}
      {viewport && distance > 0 && reduceMotion && (
        <Tooltip content={text} initiallyHovered>
          <span className="pointer-events-none absolute inset-0" aria-hidden />
        </Tooltip>
      )}
    </span>
  )
}
