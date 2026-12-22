"""国内期货交易接口共用的合约身份与手数量化.

郑商所四位年份代码（``TA2701`` / ``TA2701C5000``）与持仓三位代码
（``TA701`` / ``TA701C5000``）是同一张合约。只按 CZCE 品种表压缩年份，
避免把 ``rb2610``、``cu2606C69000`` 误压。
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from axile.shared._native import _core

EXCHANGES = ("CFFEX", "SHFE", "DCE", "CZCE", "INE", "GFEX")

if TYPE_CHECKING:
    from axile.shared._native._trading import PriceData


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
    normalized = _core.normalize_catalog_symbol(symbol, reference_year)
    return normalized.removeprefix("CZCE.") if normalized != symbol else normalized


normalize_catalog_symbol = _core.normalize_catalog_symbol


axile_symbol = _core.axile_symbol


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
