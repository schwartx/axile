"""按渠道校验账户算法品种，并将实际合约归入同一品种。"""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, TypeVar

from axile.common.china_futures import FUTURES_PRODUCTS

if TYPE_CHECKING:
    from axile.channels.contracts import ChannelPlugin

_Value = TypeVar("_Value")
FUTURES_SCOPE_PATTERN = r"(?:[A-Za-z]+\.)?[A-Za-z]+"
GM_SCOPE_PATTERN = r"(?:[0-9]{6}\.(?:SH|SZ|BJ)|(?:SHSE|SZSE|BJSE)\.[0-9]{6})"


def futures_algorithm_scope(symbol: str) -> str:
    """将期货品种或月份合约归入交易所限定的品种，排除期权和组合。"""
    from axile.server._native import _trading

    key = _trading.AccountLedger.futures_scope(symbol, FUTURES_PRODUCTS)
    if key is None:
        raise ValueError(f"期货品种未知或交易所不明确: {symbol}")
    return key


def is_futures_product_scope(code: str) -> bool:
    """识别分品种校验返回的规范键，旧月份代码仍按合约处理。"""
    exchange, _, product = code.partition(".")
    return (exchange, product) in FUTURES_PRODUCTS


def gm_algorithm_scope(symbol: str) -> str:
    """复用掘金代码转换，统一使用 Axile 的完整证券代码。"""
    from axile.common.gm_symbols import GM_SYMBOL_RESOLVER

    return GM_SYMBOL_RESOLVER.normalize(symbol.strip().upper())


def uppercase_algorithm_scope(symbol: str) -> str:
    """将大小写不敏感渠道的完整标的代码统一为大写。"""
    return symbol.strip().upper()


def check_algorithm_scope(plugin: ChannelPlugin, code: str) -> None:
    """只检查配置键的格式；执行时检查从合约得到的品种键。"""
    capability = plugin.descriptor.algorithm_scope
    if capability is None:
        raise ValueError(f"{plugin.descriptor.label} 尚未声明品种算法代码格式")
    if len(code) > 80 or re.fullmatch(capability.pattern, code.strip(), re.IGNORECASE) is None:
        raise ValueError(f"品种代码格式不符合 {plugin.descriptor.label} 渠道: {code}")


def normalize_algorithm_scope(plugin: ChannelPlugin, raw: str) -> str:
    """配置输入只接受品种，不能把单合约静默扩大为整个品种。"""
    check_algorithm_scope(plugin, raw)
    return plugin.algorithm_scope_key(raw)


def normalize_algorithm_scopes(plugin: ChannelPlugin, values: dict[str, _Value]) -> dict[str, _Value]:
    """拒绝不同写法指向同一品种。"""
    result = {}
    for raw, value in values.items():
        key = normalize_algorithm_scope(plugin, raw)
        if key in result:
            raise ValueError(f"品种算法配置重复: {raw} 对应 {key}")
        result[key] = value
    return result
