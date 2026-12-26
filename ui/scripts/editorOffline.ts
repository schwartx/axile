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
      const html = bundle['index.html']
      if (html?.type !== 'asset') this.error('找不到管理前端 HTML')
      html.source = String(html.source).replace('</head>', `<meta name="axile-ui-version" content="${version}"></head>`)
      this.emitFile({ type: 'asset', fileName: 'assets/ui-version.json', source: JSON.stringify({
        version, assets: files.filter(path => path.startsWith('/assets/')),
      }) })
      this.emitFile({ type: 'asset', fileName: 'editor-sw.js', source: `
const CACHE = 'axile-editor-${version}';
const FILES = ${JSON.stringify(files)};
self.addEventListener('install', event => event.waitUntil((async () => {
  try {
    const cache = await caches.open(CACHE);
    await cache.addAll(FILES.map(path => new Request(path, { cache: 'reload' })));
    const home = await cache.match('/');
    if (!(await home.text()).includes('name="axile-ui-version" content="${version}"')) throw new Error('入口与离线资源版本不一致');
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
  if (request.mode === 'navigate' && (['/', '/index.html', '/editor'].includes(url.pathname) || /^(\\/portfolios\\/[^/]+\\/edit|\\/accounts\\/[^/]+\\/edit\\/notification|\\/settings\\/notification)$/.test(url.pathname))) {
    event.respondWith((async () => {
      const cache = await caches.open(CACHE);
      if (url.pathname === '/editor') return (await cache.match('/')) || fetch(request);
      try { return await fetch(request, { cache: 'no-store' }); } catch { return (await cache.match('/')) || Response.error(); }
    })());
  } else if (url.pathname.startsWith('/assets/') && FILES.includes(url.pathname)) {
    event.respondWith((async () => (await (await caches.open(CACHE)).match(url.pathname)) || fetch(request))());
  }
});
` })
    } },
  }
}
