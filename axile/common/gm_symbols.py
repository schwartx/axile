"""GM 证券代码转换的兼容入口，解析与输入归一化由原生交易模块负责。"""

from axile.server._native._trading import GMSymbolResolver, StandardInput

GM_SYMBOL_RESOLVER = GMSymbolResolver()


def normalize_gm_standard_input(standard_input: StandardInput) -> StandardInput:
    """返回使用 Axile A 股代码的 GM 标准输入副本."""
    return GM_SYMBOL_RESOLVER.normalize_input(standard_input)


__all__ = ["GMSymbolResolver", "GM_SYMBOL_RESOLVER", "normalize_gm_standard_input"]
