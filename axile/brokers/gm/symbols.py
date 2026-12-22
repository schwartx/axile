"""GM 证券代码与账户代码的转换，不依赖已登录的柜台。"""

from axile.shared._native._trading import GMSymbolResolver

GM_SYMBOL_RESOLVER = GMSymbolResolver()
