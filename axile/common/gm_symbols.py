"""GM 证券代码转换的兼容入口，解析由原生交易模块负责。"""

from axile.server._native._trading import GMSymbolResolver

GM_SYMBOL_RESOLVER = GMSymbolResolver()


__all__ = ["GMSymbolResolver", "GM_SYMBOL_RESOLVER"]
