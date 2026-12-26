import { resolve } from 'node:path'
import { createHash } from 'node:crypto'
import { normalizePath, type Plugin } from 'vite'

/** Only static resources are cached; trading API responses and writes always use the network. */
export function editorOffline(): Plugin {
  return {
    name: 'axile-offline-editor',
    generateBundle: { order: 'post', handler(_options, bundle) {
      // 从管理入口遍历依赖，保留两端共用的模块，避免安装时预取图解。
      const entry = Object.values(bundle).find(item => item.type === 'chunk' && item.isEntry
        && item.facadeModuleId === normalizePath(resolve(import.meta.dirname, '../index.html')))
      if (!entry) this.error('找不到管理前端入口 index.html')
      const reachable = new Set<string>()
      function visit(name: string) {
        const item = bundle[name]
        if (!item || reachable.has(name)) return
        reachable.add(name)
        item.viteMetadata?.importedCss.forEach(visit)
        item.viteMetadata?.importedAssets.forEach(visit)
        if (item.type === 'chunk') {
          item.imports.forEach(visit)
          item.dynamicImports.forEach(visit)
        }
      }
      visit('index.html')
      visit(entry.fileName)
      const assets = [...reachable]
      const version = createHash('sha256').update(assets.map(name => {
        const asset = bundle[name]!
        return name + createHash('sha256').update(asset.type === 'chunk' ? asset.code : asset.source).digest('hex')
      }).join('\n')).digest('hex').slice(0, 20)
      // The UI imports the replay entry points, but their data/WASM are unnecessary for editing.
      const files = ['/', ...assets.filter(name => !/\.wasm(?:$|[-.])|raw\.worker|analysis\.worker/.test(name)).map(name => `/${name}`)]
      this.emitFile({ type: 'asset', fileName: 'editor-sw.js', source: `
const CACHE = 'axile-editor-${version}';
const FILES = ${JSON.stringify(files)};
self.addEventListener('install', event => event.waitUntil((async () => {
  try {
    const cache = await caches.open(CACHE);
    await cache.addAll(FILES);
  } catch (error) { await caches.delete(CACHE); throw error; }
})()));
self.addEventListener('activate', event => event.waitUntil((async () => {
  for (const key of await caches.keys()) if (key.startsWith('axile-editor-') && key !== CACHE) await caches.delete(key);
  await self.clients.claim();
})()));
self.addEventListener('message', event => {
  if (event.data === 'claim-editor') event.waitUntil(self.clients.claim());
});
self.addEventListener('fetch', event => {
  const request = event.request;
  const url = new URL(request.url);
  if (request.method !== 'GET' || url.origin !== self.location.origin || url.pathname.startsWith('/api/')) return;
  // 首页与在线编辑页都先请求当前版本。断网回退到同一次安装的入口和静态资源。
  const home = url.pathname === '/' || url.pathname === '/index.html';
  if (request.mode === 'navigate' && (home || url.pathname === '/editor' || /^(\\/portfolios\\/[^/]+\\/edit|\\/accounts\\/[^/]+\\/edit\\/notification|\\/settings\\/notification)$/.test(url.pathname))) {
    event.respondWith((async () => {
      const cache = await caches.open(CACHE);
      if (url.pathname === '/editor') return (await cache.match('/')) || fetch(request);
      try { return await fetch(request); } catch { return (await cache.match('/')) || Response.error(); }
    })());
  } else if (FILES.includes(url.pathname)) {
    event.respondWith((async () => (await (await caches.open(CACHE)).match(url.pathname)) || fetch(request))());
  }
});
` })
    } },
  }
}
