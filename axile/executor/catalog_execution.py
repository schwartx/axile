"""渠道共享的下单前资料屏障与执行固定副本。"""

from __future__ import annotations

from collections.abc import Callable, Mapping

from axile.channels.algorithm_scopes import is_futures_product_scope
from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.futures_combination import parse_combination_legs
from axile.executor.instrument_catalog import CatalogError, InstrumentCatalogProvider, LocalInstrumentCatalogProvider
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol
from axile.server._native._trading import StandardInput


def normalize_catalog_input(standard: StandardInput, channel: str, resolve: Callable[[str], str]) -> StandardInput:
    """解析合约别名，同一合约的配置冲突必须阻断执行。品种范围保留交易所前缀。"""
    updates: dict[str, object] = {}
    for field in ("curr_target", "last_target", "symbol_algorithms", "trade_rules"):
        values = getattr(standard, field)
        normalized = {}
        sources = {}
        for raw, value in values.items():
            symbol = resolve(raw)
            if symbol in normalized and normalized[symbol] != value:
                raise ValueError(
                    f"{channel} 输入字段 {field} 中的代码 {sources[symbol]} 与 {raw} 都对应 {symbol}，但配置不一致"
                )
            normalized[symbol] = value
            sources.setdefault(symbol, raw)
        if normalized != values:
            updates[field] = normalized
    for field in ("forbidden_symbols", "risk_symbols"):
        codes = getattr(standard, field)
        symbols = list(dict.fromkeys(code if is_futures_product_scope(code) else resolve(code) for code in codes))
        if symbols != codes:
            updates[field] = symbols
    return copy_data(standard, update=updates) if updates else standard


class CatalogExecutionMixin:
    """CTP/TQ 的公共准备步骤，不改变其他渠道。"""

    _catalog_requires_specs = False

    _instrument_provider: InstrumentCatalogProvider
    _catalog_records: dict[str, Instrument]
    _catalog_frozen: bool

    def futures_exchange(self, symbol: str) -> str:
        """返回交易所标识供常驻账本选择平仓规则。"""
        raise NotImplementedError

    def _single_close_offset(self, symbol: str, sell: bool, volume: float) -> str:
        policy = self._futures_close_policy
        return getattr(self, "ledger").single_close_offset(
            symbol, sell, volume, (self.futures_exchange(symbol), policy.overrides, policy.fallback)
        )

    def _init_instrument_catalog(self) -> None:
        self._futures_close_policy = FuturesClosePolicy()
        self._instrument_provider = LocalInstrumentCatalogProvider()
        self._catalog_records = {}
        self._catalog_frozen = False

    def set_instrument_catalog_provider(self, provider: InstrumentCatalogProvider) -> None:
        """连接前注入主服务共享目录。"""
        self._instrument_provider = provider

    def _catalog_checkpoint(self) -> None:
        getattr(self, "handle_termination_checkpoint")()

    def _install_catalog(self, rows: Mapping[str, Instrument]) -> None:
        raise NotImplementedError

    def _catalog_related_symbols(self) -> list[str]:
        raise NotImplementedError

    def _ensure_instrument_symbols(self, symbols: list[str], timeout: float | None = None) -> None:
        """递归补齐期权标的及组合腿，并保留本次的独立引用。"""
        if not symbols:
            return
        if self._catalog_frozen:
            self._catalog_checkpoint()
            missing = [symbol for symbol in symbols if self._catalog_record(symbol) is None]
            if missing:
                raise CatalogError(f"执行固定资料中缺少合约: {', '.join(dict.fromkeys(missing))}")
            return
        if timeout is None and not self._catalog_requires_specs:
            timeout = 15.0
        deadline = None if timeout is None else clock_monotonic() + timeout
        required = list(dict.fromkeys(symbols))
        while True:
            self._catalog_checkpoint()
            remaining = None if deadline is None else deadline - clock_monotonic()
            if remaining is not None and remaining <= 0:
                raise CatalogError("等待合约资料超时", "CATALOG.TIMEOUT")
            rows = self._instrument_provider.ensure(
                required, self._catalog_checkpoint, remaining, require_specs=self._catalog_requires_specs
            )
            dependencies: list[str] = []
            for record in rows.values():
                underlying = str(record.extra.get("UnderlyingInstrID", "") or "")
                if record.kind == "OPTION" and underlying:
                    dependencies.append(f"{record.exchange}.{underlying.split('.')[-1]}")
                if record.kind == "COMBINE":
                    dependencies.extend(
                        f"{record.exchange}.{leg}" for leg in parse_combination_legs(record.symbol) or ()
                    )
            available = {alias for row in rows.values() for alias in (row.key, row.symbol)}
            missing = [symbol for symbol in dict.fromkeys(dependencies) if symbol not in available]
            if not missing:
                self._catalog_records.update({row.key: row for row in rows.values()})
                self._install_catalog(rows)
                return
            required = list(dict.fromkeys([*required, *missing]))

    def _catalog_record(self, symbol: str) -> Instrument | None:
        normalized = normalize_catalog_symbol(symbol)
        matches = [r for r in self._catalog_records.values() if normalized in {r.key, r.symbol}]
        if len(matches) > 1:
            raise CatalogError(f"合约代码存在交易所歧义: {symbol}", "CATALOG.AMBIGUOUS")
        if matches and matches[0].expired():
            raise CatalogError(f"合约已下市: {symbol}", "CATALOG.EXPIRED")
        return matches[0] if matches else None

    def _prepare_instrument_catalog(self, standard_input: StandardInput) -> None:
        """所有必要资料齐全后才允许 planning；取消及失败不发送订单。"""
        self._futures_close_policy = copy_data(standard_input.futures_close_policy, deep=True)
        self._catalog_frozen = False
        self._catalog_records = {}
        symbols = []
        for values in (
            standard_input.curr_target,
            standard_input.last_target,
            standard_input.trade_rules,
            standard_input.symbol_algorithms,
        ):
            symbols.extend(values)
        symbols.extend(
            code
            for code in (*standard_input.forbidden_symbols, *standard_input.risk_symbols)
            if not is_futures_product_scope(code)
        )
        started = clock_monotonic()
        self._catalog_prepare_deadline = None if self._catalog_requires_specs else started + 15.0
        try:
            symbols.extend(self._catalog_related_symbols())
            remaining = (
                None
                if self._catalog_prepare_deadline is None
                else max(0.0, self._catalog_prepare_deadline - clock_monotonic())
            )
            self._ensure_instrument_symbols(symbols, remaining)
            self._catalog_checkpoint()
            self._catalog_frozen = True
        finally:
            self._catalog_prepare_deadline = None

    def _release_execution(self) -> None:
        """执行结束后解除固定资料，不清空主服务缓存。"""
        self._catalog_frozen = False
        self._catalog_prepare_deadline = None
