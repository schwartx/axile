"""公开交易接口信息。原生清单由 Rust 发现，Python 注册表仅保存 SDK 工厂。"""

import json
from functools import cache

from axile.brokers.python import registry
from axile.brokers.python.contracts import BrokerPlugin
from axile.brokers.python.registry import (
    ENTRY_POINT_GROUP,
    BrokerPluginLoadError,
    DuplicateBrokerError,
)
from axile.shared.market import CN_FUTURES, CN_STOCK, Market, MarketSchedule
from axile.shared.models.broker import (
    AlgorithmReference,
    BrokerAccountField,
    BrokerAccountFieldClipboard,
    BrokerAccountFieldCondition,
    BrokerAccountFieldConstraints,
    BrokerAccountForm,
    BrokerAccountNotice,
    BrokerAccountOption,
    BrokerAlgorithmScope,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerEndpointConstraints,
    BrokerInfo,
    BrokerLeverage,
    BrokerNumberConstraints,
    BrokerPortfolioPreset,
    BrokerUi,
    BrokerUnits,
    _symbol_scope,
)
from axile.shared.serialization import from_payload, validate_input
from axile.shared.simulation import SimulationAccount

__all__ = [
    "CN_FUTURES",
    "CN_STOCK",
    "ENTRY_POINT_GROUP",
    "Market",
    "MarketSchedule",
    "AlgorithmReference",
    "BrokerAccountField",
    "BrokerAccountFieldClipboard",
    "BrokerAccountFieldCondition",
    "BrokerAccountFieldConstraints",
    "BrokerAccountForm",
    "BrokerAccountNotice",
    "BrokerAccountOption",
    "BrokerAlgorithmScope",
    "BrokerDefaults",
    "BrokerDescriptor",
    "BrokerLeverage",
    "BrokerEndpointConstraints",
    "BrokerNumberConstraints",
    "BrokerInfo",
    "BrokerPlugin",
    "BrokerPortfolioPreset",
    "BrokerUi",
    "BrokerUnits",
    "BrokerPluginLoadError",
    "DuplicateBrokerError",
    "SimulationAccount",
    "find_market",
    "get_broker_plugin",
    "get_market",
    "list_brokers",
    "register_broker",
]


@cache
def _native_brokers() -> tuple[BrokerInfo, ...]:
    """每个进程只解码一次 Rust 清单，结果只用于读取接口信息。"""
    from axile.algorithms.scopes import futures_algorithm_scope, uppercase_algorithm_scope
    from axile.shared._native import _core

    result = []
    for info in json.loads(_core.broker_manifests()):
        scope = _symbol_scope
        if info["instrument_kind"] in {"futures", "integer_futures"}:
            scope = futures_algorithm_scope
        elif info.get("uppercase_symbols") is True:
            scope = uppercase_algorithm_scope
        info["algorithm_scope_key"] = scope
        if info["descriptor"]["broker_type"] == "ctp":
            info["install_extra"] = "ctp"
        item = validate_input(from_payload(BrokerInfo, info))
        for other in result:
            other.check_market(item)
        result.append(item)
    return tuple(result)


def _check_native(plugin: BrokerPlugin) -> None:
    for item in _native_brokers():
        if item.descriptor.broker_type == plugin.descriptor.broker_type:
            raise DuplicateBrokerError(f"交易接口 {item.descriptor.broker_type!r} 已由原生插件提供")
        item.check_market(plugin)


def register_broker(plugin: BrokerPlugin) -> BrokerPlugin:
    """向 Python 适配器注册工厂，禁止覆盖原生接口。"""
    if not isinstance(plugin, BrokerPlugin):
        raise TypeError(f"plugin 必须是 BrokerPlugin，实际为 {type(plugin).__name__}")
    _check_native(plugin)
    return registry.register_broker(plugin)


def get_broker_plugin(broker_type: str) -> BrokerInfo:
    """查询管理信息。原生接口命中时不触发 Python 插件发现。"""
    key = str(broker_type).strip().lower()
    for item in _native_brokers():
        if item.descriptor.broker_type == key:
            return item
    return registry.get_broker_plugin(key)


def list_brokers() -> tuple[BrokerInfo, ...]:
    """按界面显示顺序返回原生接口和 Python 接口。"""
    plugins = registry.list_brokers()
    for plugin in plugins:
        _check_native(plugin)
    return _native_brokers() + plugins


def find_market(market_id: str | None) -> Market | None:
    """展示历史记录时，原市场插件可能已卸载。"""
    for plugin in list_brokers():
        market = plugin.descriptor.market
        if market and market.id == market_id:
            return market
    return None


def get_market(market_id: str) -> Market:
    """按稳定 ID 查找市场，未注册的市场不能按无规则限制处理。"""
    market = find_market(market_id)
    if market is None:
        raise ValueError(f"未注册市场 {market_id!r}")
    return market


def market_schedules() -> dict[str, MarketSchedule]:
    """账户、预览和绩效使用相同的市场规则。"""
    return {market.id: market.schedule for plugin in list_brokers() if (market := plugin.descriptor.market)}
