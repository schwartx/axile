import { createRoot } from 'react-dom/client'
import type { ComponentType } from 'react'
import '@/styles/theme.css'
import '@/stores/accessibility'
import './core/story.css'

const articles = import.meta.glob<{ default: ComponentType }>('./articles/*/index.tsx')
const slug = new URLSearchParams(location.search).get('article')
const load = articles[`./articles/${slug}/index.tsx`]
const root = document.getElementById('story')!

if (slug && load) {
  document.title = `${slug.toUpperCase()} · Axile 执行算法图解`
  load().then(
    ({ default: Article }) => {
      createRoot(root).render(<Article />)
    },
    () => {
      root.replaceChildren(document.querySelector<HTMLTemplateElement>('#story-failure')!.content)
    },
  )
} else {
  root.textContent = '未找到这篇算法图解。'
}
