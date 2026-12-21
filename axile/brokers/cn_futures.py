"""国内期货交易接口共用的合约身份与手数量化.

郑商所四位年份代码（``TA2701`` / ``TA2701C5000``）与持仓三位代码
（``TA701`` / ``TA701C5000``）是同一张合约。只按 CZCE 品种表压缩年份，
避免把 ``rb2610``、``cu2606C69000`` 误压。
"""

from __future__ import annotations

import re
from typing import TYPE_CHECKING

from axile.algorithms.utils.clock import clock_now
from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE
from axile.shared.china_futures import FUTURES_PRODUCTS

if TYPE_CHECKING:
    from axile.shared._native._trading import PriceData

# 期货 TA2701；期权 TA2701C5000（郑商所无 -C- 分隔符）。
_CZCE_CONTRACT = re.compile(r"^(?:CZCE\.)?(?P<product>[A-Za-z]+)(?P<year>\d{2})(?P<month>\d{2})(?P<option>[CP]\d+)?$")
_CZCE_NATIVE_OPTION = re.compile(r"^(?P<product>[A-Za-z]+)\d{3}[CP]\d+$")
_CZCE_PRODUCTS = frozenset(product for exchange, product in FUTURES_PRODUCTS if exchange == "CZCE")


def czce_is_option_instrument(symbol: str) -> bool:
    """判断已压缩的郑商所代码是否为期权（``TA701C5000``）."""
    local = symbol.split(".", 1)[-1]
    match = _CZCE_NATIVE_OPTION.fullmatch(local)
    return match is not None and match["product"] in _CZCE_PRODUCTS


def catalog_year() -> int:
    """按执行时钟读取交易所年份，批量处理合约时共用一次读数。"""
    return clock_now(tz=SCHEDULER_TIMEZONE).year


def canonicalize_cn_futures_symbol(symbol: str, *, reference_year: int | None = None) -> str:
    """
    把郑商所四位年份期货/期权代码收成与持仓一致的三位年代码.

    Parameters
    ----------
    symbol : str
        策略或持仓代码；非郑商所四位年合约原样返回。
    reference_year : int | None, optional
        判定「最近一个同个位年份」的参照年；缺省为当前年。

    Returns
    -------
    str
        可与天勤/CTP 持仓 ``instrument_id`` 对齐的代码。
    """
    match = _CZCE_CONTRACT.fullmatch(symbol)
    if match is None:
        return symbol
    product = match.group("product")
    if product not in _CZCE_PRODUCTS:
        return symbol
    requested_year = 2000 + int(match.group("year"))
    year = reference_year if reference_year is not None else catalog_year()
    native_digit = requested_year % 10
    nearest_year = min(
        (candidate for candidate in range(2000, 2100) if candidate % 10 == native_digit),
        key=lambda candidate: abs(candidate - year),
    )
    if requested_year != nearest_year:
        return symbol
    option = match.group("option") or ""
    return f"{product}{match.group('year')[-1]}{match.group('month')}{option}"


def axile_symbol(symbol: str, *, reference_year: int | None = None) -> str:
    """国内合约使用组合代码；连续合约等行情标识保留原样，不查询目录。"""
    from axile.shared.instrument_catalog_records import EXCHANGES

    exchange, dot, local = symbol.partition(".")
    if dot and exchange not in EXCHANGES:
        return symbol
    if dot and exchange != "CZCE":
        return local
    return canonicalize_cn_futures_symbol(local if dot else symbol, reference_year=reference_year)


def quantize_cn_futures_quantity(weight: float, equity: float, notional_per_unit: float) -> float:
    """
    按国内期货执行器口径把目标权重截成整数手.

    Parameters
    ----------
    weight : float
        带符号目标权重。
    equity : float
        账户总权益。
    notional_per_unit : float
        一手名义（``|市值| / 手数``，即价格 × 合约乘数）。

    Returns
    -------
    float
        向零截断后的目标手数；名义无效时为 0。
    """
    if notional_per_unit <= 0:
        return 0.0
    return float(int(equity * weight / notional_per_unit))


def signal_contract_multiplier(symbol: str, multiplier: object) -> float:
    """读取每手合约乘数。"""
    if isinstance(multiplier, bool) or not isinstance(multiplier, int | float) or not 0 < multiplier < float("inf"):
        raise ValueError(
            f"{symbol} 缺少有效合约乘数，无法换算目标手数。使用 CTP 独立行情时，请在「期货合约资料」中下载对应品种。"
        )
    return multiplier


def signal_contract_rules(symbol: str, quote: PriceData, params: dict) -> dict:
    """使用独立行情、最终保证金与开平费率构建期货模拟参数。"""
    rules = dict(params)
    if rules.keys() & {"book", "events", "mark", "time", "tiers", "price_bound", "history_required"}:
        raise ValueError(f"{symbol} 请分开提供国内期货合约参数和行情事件")
    if rules.pop("is_relative", False):
        raise ValueError(f"{symbol} 柜台返回的是相对保证金，需先合并交易所基准")
    day = quote.trading_day
    if not day:
        raise ValueError(f"{symbol} 缺少交易日 trading_day")
    year = int(str(day)[:4])
    contract = canonicalize_cn_futures_symbol(symbol.rsplit(".", 1)[-1], reference_year=year)
    instrument = canonicalize_cn_futures_symbol(rules.pop("instrument_id"), reference_year=year)
    if instrument.casefold() != contract.casefold():
        raise ValueError(f"{symbol} 合约与费率参数不匹配")
    if not all(k in rules for k in ("long_ratio", "short_ratio", "open_ratio", "close_ratio", "close_today_ratio")):
        raise ValueError(f"{symbol} 来源账户缺少多空保证金或开平仓费率")
    if rules.get("isolated"):
        raise ValueError("国内期货仅支持账户保证金模式")
    unit = signal_contract_multiplier(symbol, rules.pop("volume_multiple", None))
    rules.update(unit=unit, day=str(day), step=1.0)
    return rules
