"""渠道共享的下单前资料屏障与执行固定副本。"""

from __future__ import annotations

from dataclasses import replace

from axile.channels.algorithm_scopes import is_futures_product_scope
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.futures_combination import parse_combination_legs
from axile.executor.instrument_catalog import CatalogError
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol


def resolve_plan_symbols(owner, target, account, forbidden, risk, previous, session):
    """预览与交易共用别名、品种限制和冲突检查。"""
    futures = account.trade_channel in ("ctp", "tq")

    def scope(code):
        return futures and is_futures_product_scope(code)

    rules = account.trade_rules or {}
    symbols = [*target.targets, *previous, *rules]
    symbols.extend(code for code in (*forbidden, *risk) if not scope(code))
    resolve = owner.prepare_symbols(symbols, account.futures_close_policy, session)
    if not resolve:
        return target, rules, forbidden, risk, previous

    def mapping(values):
        normalized = {}
        sources = {}
        for raw, value in values.items():
            symbol = resolve(raw)
            if symbol in normalized and normalized[symbol] != value:
                raise ValueError(
                    f"{account.trade_channel} 代码 {sources[symbol]} 与 {raw} 都对应 {symbol}，但配置不一致"
                )
            normalized[symbol] = value
            sources.setdefault(symbol, raw)
        return normalized

    def codes(values):
        return list(dict.fromkeys(code if scope(code) else resolve(code) for code in values))

    target = replace(target, targets=mapping(target.targets))
    return target, mapping(rules), codes(forbidden), codes(risk), mapping(previous)


def ensure_instrument_symbols(executor, symbols: list[str], timeout: float | None = None) -> None:
    """递归补齐期权标的及组合腿，并保留本次的独立引用。"""
    if not symbols:
        return
    broker = executor.broker

    def checkpoint():
        broker._catalog_checkpoint()
        executor.handle_termination_checkpoint()

    if executor._catalog_frozen:
        checkpoint()
        missing = [symbol for symbol in symbols if _catalog_record(broker, symbol) is None]
        if missing:
            raise CatalogError(f"执行固定资料中缺少合约: {', '.join(dict.fromkeys(missing))}")
        return
    if timeout is None and not broker._catalog_requires_specs:
        timeout = 15.0
    deadline = None if timeout is None else clock_monotonic() + timeout
    required = list(dict.fromkeys(symbols))
    while True:
        checkpoint()
        remaining = None if deadline is None else deadline - clock_monotonic()
        if remaining is not None and remaining <= 0:
            raise CatalogError("等待合约资料超时", "CATALOG.TIMEOUT")
        rows = executor._instrument_provider.ensure(
            required, checkpoint, remaining, require_specs=broker._catalog_requires_specs
        )
        dependencies: list[str] = []
        for record in rows.values():
            underlying = str(record.extra.get("UnderlyingInstrID", "") or "")
            if record.kind == "OPTION" and underlying:
                dependencies.append(f"{record.exchange}.{underlying.split('.')[-1]}")
            if record.kind == "COMBINE":
                dependencies.extend(f"{record.exchange}.{leg}" for leg in parse_combination_legs(record.symbol) or ())
        available = {alias for row in rows.values() for alias in (row.key, row.symbol)}
        missing = [symbol for symbol in dict.fromkeys(dependencies) if symbol not in available]
        if not missing:
            broker._catalog_records.update({row.key: row for row in rows.values()})
            broker._install_catalog(rows)
            return
        required = list(dict.fromkeys([*required, *missing]))


def _catalog_record(broker, symbol: str) -> Instrument | None:
    normalized = normalize_catalog_symbol(symbol)
    matches = [r for r in broker._catalog_records.values() if normalized in {r.key, r.symbol}]
    if len(matches) > 1:
        raise CatalogError(f"合约代码存在交易所歧义: {symbol}", "CATALOG.AMBIGUOUS")
    if matches and matches[0].expired():
        raise CatalogError(f"合约已下市: {symbol}", "CATALOG.EXPIRED")
    return matches[0] if matches else None


def prepare_quotes(executor, symbols: list[str]) -> None:
    """完整天勤行情代码可以直接订阅，CTP 需要先解析合约。"""
    broker = executor.broker
    if executor.channel_type == "tq":
        missing = [s for s in symbols if "." not in s and _catalog_record(broker, s) is None]
    else:
        missing = [s for s in symbols if s not in broker._instruments]
    ensure_instrument_symbols(executor, missing)


def prepare_symbols(executor, symbols, close_policy, session):
    """交易前一次加载所需合约资料。"""
    broker = executor.broker
    executor._futures_close_policy = close_policy
    executor._catalog_frozen = False
    broker._catalog_records = {}
    started = clock_monotonic()
    executor._catalog_prepare_deadline = None if broker._catalog_requires_specs else started + 15.0
    try:
        executor.handle_termination_checkpoint()
        if executor.channel_type == "ctp":
            symbols.extend(p.symbol for p in executor.initial_account_assets().positions)
        else:
            from axile.executor.tq.fills import _catalog_related_symbols

            symbols.extend(_catalog_related_symbols(executor))
        remaining = (
            None
            if executor._catalog_prepare_deadline is None
            else max(0.0, executor._catalog_prepare_deadline - clock_monotonic())
        )
        ensure_instrument_symbols(executor, symbols, remaining)
        broker._catalog_checkpoint()
        executor.handle_termination_checkpoint()
        executor._catalog_frozen = True
    finally:
        executor._catalog_prepare_deadline = None
    return broker._resolve_trade_symbol
