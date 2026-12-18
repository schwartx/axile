"""渠道共享的下单前资料屏障与执行固定副本。"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import replace

from axile.channels.algorithm_scopes import is_futures_product_scope
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.futures_combination import parse_combination_legs
from axile.executor.instrument_catalog import CatalogError, InstrumentCatalogProvider, LocalInstrumentCatalogProvider
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol


def resolve_symbols(execution):
    """按渠道解析目标与限制，冲突时拒绝下单。不改动账户原始配置。"""
    (execution.target, execution.policy, execution.forbidden_symbols, execution.risk_symbols, execution.last_target) = (
        resolve_plan_symbols(
            execution.owner,
            execution.target,
            execution.policy,
            execution.forbidden_symbols,
            execution.risk_symbols,
            execution.last_target,
            execution.gm_session,
        )
    )


def resolve_plan_symbols(owner, target, policy, forbidden, risk, previous, session):
    """预览与交易共用别名、品种限制和冲突检查。"""
    futures = policy.channel_type in ("ctp", "tq")

    def scope(code):
        return futures and is_futures_product_scope(code)

    symbols = [*target.targets, *previous, *policy.symbol_algorithms, *policy.trade_rules]
    symbols.extend(code for code in (*forbidden, *risk) if not scope(code))
    resolve = owner.prepare_symbols(symbols, policy.futures_close_policy, session)
    if not resolve:
        return target, policy, forbidden, risk, previous

    def mapping(values):
        normalized = {}
        sources = {}
        for raw, value in values.items():
            symbol = resolve(raw)
            if symbol in normalized and normalized[symbol] != value:
                raise ValueError(f"{policy.channel_type} 代码 {sources[symbol]} 与 {raw} 都对应 {symbol}，但配置不一致")
            normalized[symbol] = value
            sources.setdefault(symbol, raw)
        return normalized

    def codes(values):
        return list(dict.fromkeys(code if scope(code) else resolve(code) for code in values))

    target = replace(target, targets=mapping(target.targets))
    policy = replace(
        policy, trade_rules=mapping(policy.trade_rules), symbol_algorithms=mapping(policy.symbol_algorithms)
    )
    return target, policy, codes(forbidden), codes(risk), mapping(previous)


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

    def prepare_symbols(self, symbols, close_policy, session):
        """交易前一次加载所需合约资料。"""
        self._futures_close_policy = close_policy
        self._catalog_frozen = False
        self._catalog_records = {}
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
        return self._resolve_trade_symbol

    def _release_execution(self) -> None:
        """执行结束后解除固定资料，不清空主服务缓存。"""
        self._catalog_frozen = False
        self._catalog_prepare_deadline = None
