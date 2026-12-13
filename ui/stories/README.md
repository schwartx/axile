# 执行算法图解

管理页和阅读页共用一次 Vite 构建。算法选择器用 `Object.keys(import.meta.glob(...))` 只取入口路径。点击「阅读图解」后，新标签页打开 `/stories/index.html?article=twap`。阅读页的动态导入只加载选中的文章。路径使用真实 HTML 文件，便于 Axile 的静态文件路由直接处理。

## 新增文章

1. 在 `articles/<算法 method 的小写形式>/index.tsx` 默认导出一个 React 组件。保留连字符。目录名决定入口，管理页无需手工注册。
2. 参考 [TWAP](articles/twap/index.tsx) 用 `useReadingPosition()` 获取连续进度。将进度和总手数传给 `Story`，每个直接子元素用 `Chapter` 声明导航名、分镜和正文。顺序决定章节号和锚点，从 `#s0` 开始。
3. 每个分镜提供 `title`、`note`、`drawing` 和 `map(i)`。同一个 i 始终代表同一手，返回 `lot(x, y, state)`。坐标范围为 760 × 442。滚动插值、反向还原和减少动态效果由骨架处理。
4. 把模拟计算、插图和文章专属样式留在文章目录。共用控件见 [controls.tsx](core/controls.tsx)。主题从管理端共享，Tailwind 自动扫描排除了 stories。新增工具样式可参考 [story.css](core/story.css) 的 `@reference` 和 `@apply`。不要在管理入口或公共骨架静态导入文章。

## 验证加载边界

在 ui 目录执行 `bun run typecheck` 和 `bun run build`。用新来源预览生产产物，等离线编辑器的 Service Worker 安装完成。检查网络请求和 Cache Storage，管理页不应下载阅读页或文章文件。点击入口并验证新标签页只加载对应文章，原标签页仍保留参数草稿。换算法检查导航、跨章滚动、回放和无图解时的入口隐藏。
