"""TqSdk 完整代码与 Axile 通用合约代码之间的映射."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass

from axile.channels.cn_futures import canonicalize_cn_futures_symbol, czce_is_option_instrument
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.instrument_catalog_records import EXCHANGES, Instrument

_TRADE_CLASSES = frozenset({"FUTURE", "OPTION", "COMBINE"})
_TRADE_EXCHANGES = frozenset({"CFFEX", "SHFE", "DCE", "CZCE", "INE", "GFEX"})


@dataclass(frozen=True, slots=True)
class TQInstrument:
    """一条不可变的天勤合约目录记录."""

    symbol: str
    instrument_id: str
    exchange_id: str
    ins_class: str
    expired: bool = False

    @classmethod
    def from_record(cls, row: Instrument) -> TQInstrument:
        """从合约目录提取天勤解析所需的字段。"""
        return cls(row.key, row.symbol, row.exchange, row.kind)

    @classmethod
    def quote_only(cls, symbol: str) -> TQInstrument | None:
        """未知交易所的完整代码只允许行情查询。"""
        exchange, separator, local = symbol.partition(".")
        if separator and exchange not in EXCHANGES:
            return cls(symbol, local, exchange, "QUOTE_ONLY")
        return None

    @property
    def tradable(self) -> bool:
        """返回该记录是否属于 v1 可交易的国内衍生品."""
        return not self.expired and self.ins_class in _TRADE_CLASSES and self.exchange_id in _TRADE_EXCHANGES


class TQSymbolResolver:
    """解析 CTP InstrumentID，并对未知和重名代码显式失败."""

    def __init__(
        self,
        instruments: list[TQInstrument],
        *,
        reference_year: int | None = None,
        loader: Callable[[str], list[TQInstrument]] | None = None,
    ) -> None:
        self._by_full: dict[str, TQInstrument] = {item.symbol: item for item in instruments}
        by_local: dict[str, list[TQInstrument]] = {}
        for item in instruments:
            by_local.setdefault(item.instrument_id, []).append(item)
        self._by_local: dict[str, list[TQInstrument]] = by_local
        self._reference_year: int = reference_year or clock_now().year
        self._loader = loader

    def _load_missing(self, symbol: str) -> None:
        if self._loader is None:
            return
        for item in self._loader(symbol):
            self._by_full[item.symbol] = item
            current = self._by_local.setdefault(item.instrument_id, [])
            current[:] = [old for old in current if old.symbol != item.symbol]
            current.append(item)

    def _czce_alias_candidates(self, symbol: str) -> list[TQInstrument]:
        exchange_id: str | None = None
        local_symbol = symbol
        if "." in symbol:
            exchange_id, local_symbol = symbol.split(".", 1)
            if exchange_id != "CZCE":
                return []
        native_symbol = canonicalize_cn_futures_symbol(local_symbol, reference_year=self._reference_year)
        if native_symbol == local_symbol:
            return []
        want_class = "OPTION" if czce_is_option_instrument(native_symbol) else "FUTURE"
        return [
            item
            for item in self._by_local.get(native_symbol, [])
            if item.exchange_id == "CZCE" and item.ins_class == want_class
        ]

    @staticmethod
    def _select(symbol: str, candidates: list[TQInstrument]) -> TQInstrument:
        if not candidates:
            raise ValueError(f"天勤合约目录中不存在品种: {symbol}")
        if len(candidates) == 1:
            return candidates[0]
        live = [item for item in candidates if not item.expired]
        selected = live or candidates
        if len(selected) != 1:
            names = ", ".join(sorted(item.symbol for item in selected))
            raise ValueError(f"品种 {symbol} 对应多个天勤代码，无法自动选择: {names}")
        return selected[0]

    def to_tq(self, symbol: str, *, for_trade: bool = False) -> str:
        """将通用 symbol 转换为 TqSdk 完整代码."""
        candidates = self._candidates(symbol)
        if not candidates and symbol not in self._by_full and symbol not in self._by_local and self._loader is not None:
            self._load_missing(symbol)
            candidates = self._candidates(symbol)
        if not candidates and "." in symbol:
            if for_trade:
                raise ValueError(f"品种 {symbol} 不属于当前 TqSdk 账户可交易的国内衍生品")
            return symbol
        item = self._select(symbol, candidates)
        if for_trade and not item.tradable:
            raise ValueError(f"品种 {item.symbol} 仅支持行情查询，不能下单")
        return item.symbol

    def _candidates(self, symbol: str) -> list[TQInstrument]:
        if "." in symbol:
            item = self._by_full.get(symbol)
            return [item] if item is not None else self._czce_alias_candidates(symbol)
        return self._by_local.get(symbol) or self._czce_alias_candidates(symbol)

    def to_axile(self, symbol: str) -> str:
        """将 TqSdk 完整代码转换为通用代码；非衍生品保留完整代码."""
        item = self._by_full.get(symbol)
        if item is not None and item.ins_class in _TRADE_CLASSES:
            return item.instrument_id
        return symbol

    def instrument(self, symbol: str) -> TQInstrument | None:
        """返回通用或完整代码对应的目录记录."""
        try:
            tq_symbol = self.to_tq(symbol)
            return self._by_full.get(tq_symbol)
        except ValueError:
            return None


__all__ = ["TQInstrument", "TQSymbolResolver"]
