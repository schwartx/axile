"""交易接口插件声明、依赖探测及品种校验。"""

import importlib.util
from typing import Any

from axile.brokers import list_brokers
from axile.brokers.algorithm_scopes import futures_algorithm_scope, uppercase_algorithm_scope
from axile.brokers.connection_progress import connection_plan
from axile.brokers.contracts import AlgorithmScopeKey, BrokerPlugin, _symbol_scope
from axile.brokers.registry import market_schedules
from axile.shared._native import _trading
from axile.shared.account_fields import public_fields
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.market import CN_STOCK
from axile.shared.serialization import to_payload


def snapshot() -> dict[str, Any]:
    """一次交付市场、账户字段及插件声明，由原生服务缓存。"""
    plugins = list_brokers()
    brokers = {p.descriptor.broker_type: _capabilities(p) for p in plugins}
    keys: dict[AlgorithmScopeKey, str] = {
        futures_algorithm_scope: "futures",
        uppercase_algorithm_scope: "uppercase",
        _symbol_scope: "symbol",
    }
    return {
        "brokers": brokers,
        "scope_keys": {p.descriptor.broker_type: keys.get(p.algorithm_scope_key) for p in plugins},
        "broker_order": list(brokers),
        "cash_flow_brokers": {
            p.descriptor.broker_type: {
                "currency": p.descriptor.currency,
                "sync_supported": p.descriptor.cash_flow_sync,
            }
            for p in plugins
        },
        "markets": market_schedules(),
        "public_fields": public_fields(include_secrets=True),
    }


def _missing_packages(plugin: BrokerPlugin) -> list[str]:
    missing: list[str] = []
    if plugin.library_installed is False:
        missing.append(plugin.descriptor.broker_type)
    for package in plugin.required_modules:
        try:
            found = importlib.util.find_spec(package) is not None
        except (ImportError, ValueError):
            found = False
        if not found:
            missing.append(package)
    return missing


def _capabilities(plugin: BrokerPlugin) -> dict[str, Any]:
    descriptor = plugin.descriptor
    public = to_payload(
        descriptor,
        mode="json",
        include={
            "equity_help",
            "futures_close",
            "algorithm_scope",
            "broker_type",
            "label",
            "description",
            "icon",
            "market",
            "currency",
            "units",
            "ui",
            "replay",
            "defaults",
            "leverage",
            "account_form",
            "portfolio",
            "simulation_account",
            "connection_steps",
            "connection_validation",
        },
    )
    public["realtime_equity"] = descriptor.valuation is not None
    if market := descriptor.market:
        schedule = dict(_trading.MARKET_SCHEDULES[market.schedule])
        if market == CN_STOCK:
            schedule["phases"] = STOCK_SPECIAL_WINDOWS
        public["market"]["schedule"] = schedule
    if descriptor.connection_validation is not None:
        public["connection_validation"]["steps"] = [
            to_payload(step, mode="json") for step in connection_plan(descriptor.broker_type, "validation")
        ]
    missing = _missing_packages(plugin)
    public.update(available=not missing, missing_packages=missing, install_extra=plugin.install_extra)
    public["supports_trading"] = plugin.library_installed is not None or plugin.create_broker is not None
    public["signal_quotes"] = plugin.signal_quotes
    public["signal_parameters"] = plugin.signal_parameters
    public["history_repair"] = [
        kind
        for kind, provider in (
            ("quotes", plugin.history_prices),
            ("trades", plugin.history_trades),
            ("income", plugin.income_history),
        )
        if provider
    ]
    public["independent_market_data"] = not missing and plugin.market_fields is not None
    return public
