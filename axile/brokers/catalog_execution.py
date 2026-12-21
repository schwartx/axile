"""按需加载国内期货合约及期权标的资料。"""

from __future__ import annotations

from axile.brokers.cn_futures import axile_symbol
from axile.shared._native import _trading
from axile.shared.instrument_catalog import CatalogError
from axile.shared.instrument_catalog_records import Instrument, normalize_catalog_symbol


def ensure_instrument_symbols(runtime, symbols: list[str]) -> None:
    """复用已有合约，按批补查缺失资料及期权标的。"""
    if not symbols:
        return
    broker = runtime.broker

    def check_catalog():
        broker._catalog_checkpoint()
        _check_catalog(runtime)

    check_catalog()
    missing = [s for s in dict.fromkeys(symbols) if _catalog_record(broker, s) is None]
    if missing:
        load_symbols(broker, runtime.catalog, missing, check_catalog)


def load_symbols(broker, catalog, symbols, check_catalog):
    """加载所需合约及关联标的。"""
    if not symbols:
        return
    required = list(dict.fromkeys(symbols))
    while True:
        check_catalog()
        rows = catalog.ensure(required, check_catalog, require_specs=broker._catalog_requires_specs)
        dependencies: list[str] = []
        for record in rows.values():
            underlying = str(record.extra.get("UnderlyingInstrID", "") or "")
            if record.kind == "OPTION" and underlying:
                dependencies.append(normalize_catalog_symbol(f"{record.exchange}.{underlying.split('.')[-1]}"))
        available = {row.key: row for row in rows.values()}
        missing = [symbol for symbol in dict.fromkeys(dependencies) if symbol not in available]
        if not missing:
            broker._catalog_records.update(available)
            broker._install_catalog()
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


def prepare_quotes(runtime, symbols: list[str]) -> None:
    """完整天勤行情代码可以直接订阅，CTP 需要先解析合约。"""
    if runtime.broker_type not in ("ctp", "tq") or runtime.catalog is None or not symbols:
        return
    broker = runtime.broker
    if runtime.broker_type == "tq":
        missing = [s for s in symbols if "." not in s and _catalog_record(broker, s) is None]
    else:
        missing = [s for s in symbols if s not in broker._instruments]
    ensure_instrument_symbols(runtime, missing)


def _resolve_mapping(broker_type, values, resolve):
    result = {}
    sources = {}
    for raw, value in values.items():
        code = resolve(raw)
        if code in result and result[code] != value:
            raise ValueError(f"{broker_type} 代码 {sources[code]} 与 {raw} 都对应 {code}，但配置不一致")
        result[code] = value
        sources.setdefault(code, raw)
    return result


def resolve_symbols(broker_type, fields, runtime=None):
    """整理目标和规则的代码，保留交易所限定，查询推迟到实际定量时。"""
    mappings = ("curr_target", "last_target", "trade_rules")
    lists = ("forbidden_symbols", "risk_symbols", "portfolio_closed_symbols", "held")
    scopes = set()
    if broker_type in ("ctp", "tq"):
        scopes = {s for name in lists if name != "held" for s in fields.get(name, ()) if _trading.futures_scope(s) == s}
        resolve = axile_symbol
        if runtime is not None:
            keys = {}
            for name in (*mappings, *lists):
                for symbol in fields.get(name, ()):
                    if "." not in symbol or symbol in scopes:
                        continue
                    code = resolve(symbol)
                    key = normalize_catalog_symbol(symbol)
                    if keys.setdefault(code, key) != key:
                        raise CatalogError(f"合约代码存在交易所歧义: {code}", "CATALOG.AMBIGUOUS")
            runtime.broker._trade_keys = keys
    elif broker_type == "gm":
        from axile.brokers.gm.symbols import GM_SYMBOL_RESOLVER

        resolve = GM_SYMBOL_RESOLVER.normalize
    else:
        from axile.brokers.registry import find_broker_plugin

        plugin = runtime.plugin if runtime is not None else find_broker_plugin(broker_type)
        if plugin is None:
            return False
        resolve = plugin.canonicalize_symbol
    for name in mappings:
        if name in fields:
            fields[name] = _resolve_mapping(broker_type, fields[name], resolve)
    for name in lists:
        if name in fields:
            fields[name] = list(dict.fromkeys(s if s in scopes else resolve(s) for s in fields[name]))
    return bool(scopes)


def position_inputs(broker_type, target, held, forbidden, risk):
    """没有在线目录时也按相同规则处理目标、持仓和名单。"""
    fields = dict(curr_target=target or {}, held=held, forbidden_symbols=forbidden, risk_symbols=risk)
    products = resolve_symbols(broker_type, fields)
    return (
        list(fields["curr_target"].items()),
        set(fields["held"]),
        set(fields["forbidden_symbols"]),
        set(fields["risk_symbols"]),
        products,
    )


def _check_catalog(runtime):
    guard = _trading.get_control_session(runtime)
    if guard is not None:
        guard.checkpoint()
