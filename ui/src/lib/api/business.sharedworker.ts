import { attachPage } from '@/lib/api/streamHub'

self.addEventListener('connect', event => attachPage((event as MessageEvent).ports[0]))
