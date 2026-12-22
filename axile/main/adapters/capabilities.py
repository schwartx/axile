"""交易接口插件声明、依赖探测及品种校验。"""

from typing import Any

from axile.brokers import (
    get_broker_plugin,
    list_brokers,
)
from axile.brokers.algorithm_scopes import normalize_algorithm_scope
from axile.brokers.connection_progress import connection_plan
from axile.brokers.registry import market_schedules
from axile.main.adapters import AdapterError
from axile.main.broker_capabilities import install_extra, missing_packages
from axile.shared._native import _trading
from axile.shared.account_fields import public_fields
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS
from axile.shared.market import CN_STOCK
from axile.shared.serialization import to_payload


def snapshot() -> dict[str, Any]:
    """一次交付市场、账户字段及插件声明，由原生服务缓存。"""
    brokers = list_broker_capabilities()
    return {
        "brokers": {b["broker_type"]: b for b in brokers},
        "broker_order": [b["broker_type"] for b in brokers],
        "cash_flow_brokers": {
            p.descriptor.broker_type: {
                "currency": p.descriptor.currency,
                "sync_supported": p.descriptor.cash_flow_sync,
            }
            for p in list_brokers()
        },
        "markets": market_schedules(),
        "public_fields": public_fields(include_secrets=True),
    }


def validate_algorithm_scope(broker_type: str, code: str) -> dict[str, str]:
    """使用与账户保存相同的交易接口规则校验并规范化品种代码。"""
    try:
        plugin = get_broker_plugin(broker_type)
    except KeyError as error:
        raise AdapterError(status_code=404, detail="交易接口不存在") from error
    try:
        normalized = normalize_algorithm_scope(plugin, code)
    except ValueError as error:
        raise AdapterError(status_code=422, detail=str(error)) from error
    return {"code": normalized}


def list_broker_capabilities() -> list[dict[str, Any]]:
    """
    返回各交易接口的依赖可用性.

    Returns
    -------
    list[dict[str, Any]]
        按注册表稳定顺序返回当前进程发现的全部交易接口。

    Notes
    -----
    仅探测本机是否安装了对应依赖（``importlib.util.find_spec``），不判断平台支持；
    交易接口名称、图标、账户表单与默认参数均由插件描述对象下发，前端按结构化数据渲染。
    """
    result = []
    for plugin in list_brokers():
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
        missing = missing_packages(descriptor.broker_type)
        public.update(
            available=not missing, missing_packages=missing, install_extra=install_extra(descriptor.broker_type)
        )
        public["supports_trading"] = plugin.trading_broker_factory is not None
        public["signal_quotes"] = plugin.signal_quotes is not None
        public["signal_parameters"] = plugin.signal_parameters is not None
        public["history_repair"] = [
            kind
            for kind, provider in (
                ("quotes", plugin.history_prices),
                ("trades", plugin.history_trades),
                ("income", plugin.income_history_start),
            )
            if provider is not None
        ]
        public["independent_market_data"] = not missing and plugin.configure_market_data is not None
        result.append(public)
    return result
