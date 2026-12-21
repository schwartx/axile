"""跨 CTP/TQ 的不可变合约基础资料，不包含行情或账户权限。"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from types import MappingProxyType
from typing import Any
from zoneinfo import ZoneInfo

from axile.algorithms.utils.clock import clock_now
from axile.brokers.cn_futures import canonicalize_cn_futures_symbol
from axile.shared._native import Instrument

EXCHANGES = ("CFFEX", "SHFE", "DCE", "CZCE", "INE", "GFEX")
_CTP_CLASSES = {"1": "FUTURE", "2": "OPTION", "6": "OPTION"}
_SHANGHAI = ZoneInfo("Asia/Shanghai")


@dataclass(frozen=True)
class InstrumentRecord:
    """现有 CTP 转换器使用的原生字段只读视图。"""

    values: Mapping[str, object]

    def __getattr__(self, name: str) -> Any:
        """保持现有原生字段属性读取契约。"""
        try:
            return self.values[name]
        except KeyError as exc:
            raise AttributeError(name) from exc


def _number(value: object) -> float:
    if value is None:
        return 0
    if isinstance(value, bool) or not isinstance(value, (str, int, float)):
        raise ValueError("合约基础规格须为数值")
    return float(value or 0)


def catalog_date() -> str:
    """按交易时钟获取合约到期判断使用的上海日期。"""
    return clock_now(tz=_SHANGHAI).strftime("%Y%m%d")


def normalize_catalog_symbol(symbol: str, *, reference_year: int | None = None) -> str:
    """保留交易所限定，规范郑商所年份别名。"""
    exchange, separator, local = symbol.partition(".")
    if not separator:
        local, exchange = exchange, ""
    local = canonicalize_cn_futures_symbol(local, reference_year=reference_year)
    return f"{exchange}.{local}" if exchange else local


def to_ctp(record: Instrument) -> InstrumentRecord:
    """转换为 CTP 原生字段只读视图。"""
    fields = dict(record.extra)
    fields.setdefault("ProductClass", {"FUTURE": "1", "OPTION": "2"}[record.kind])
    fields.update(
        InstrumentID=record.symbol,
        ExchangeID=record.exchange,
        VolumeMultiple=record.multiplier,
        PriceTick=record.tick,
        ExpireDate=record.expiry,
    )
    return InstrumentRecord(MappingProxyType(fields))


def from_ctp(row: Mapping[str, object]) -> Instrument | None:
    """转换原生 CTP 静态资料，按生命周期过滤下市合约。"""
    kind = _CTP_CLASSES.get(str(row.get("ProductClass", "")))
    if kind is None or str(row.get("InstLifePhase", "")) == "3":
        return None
    excluded = {"IsTrading", "LongMarginRatio", "ShortMarginRatio"}
    record = Instrument(
        str(row.get("ExchangeID", "")),
        str(row.get("InstrumentID", "")),
        kind,
        _number(row.get("VolumeMultiple")),
        _number(row.get("PriceTick")),
        str(row.get("ExpireDate", "") or ""),
        extra={k: v for k, v in row.items() if k not in excluded},
    )
    return None if record.expired() else record
