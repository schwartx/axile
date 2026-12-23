"""公开交易接口信息。原生清单由 Rust 发现，Python 注册表仅保存 SDK 工厂。"""

import json
from functools import partial

from axile.brokers.descriptor import (
    CN_FUTURES,
    CN_STOCK,
    AlgorithmReference,
    BrokerAccountField,
    BrokerAccountFieldClipboard,
    BrokerAccountFieldCondition,
    BrokerAccountFieldConstraints,
    BrokerAccountForm,
    BrokerAccountNotice,
    BrokerAccountOption,
    BrokerAlgorithmScope,
    BrokerConnectionValidation,
    BrokerDefaults,
    BrokerDescriptor,
    BrokerEndpointConstraints,
    BrokerInfo,
    BrokerLeverage,
    BrokerNumberConstraints,
    BrokerPortfolioPreset,
    BrokerUi,
    BrokerUnits,
    ConnectionStepDefinition,
    FuturesCloseCapability,
    Market,
    MarketSchedule,
)
from axile.brokers.python import registry
from axile.brokers.python.config import BaseAccountConfig
from axile.brokers.python.contracts import BrokerPlugin
from axile.brokers.python.registry import (
    ENTRY_POINT_GROUP,
    BrokerPluginLoadError,
    DuplicateBrokerError,
    register_broker,
)
from axile.portfolio.simulation import SimulationAccount
from axile.shared._native import _core
from axile.shared.serialization import from_payload, validate_input

__all__ = [
    "CN_FUTURES",
    "CN_STOCK",
    "ENTRY_POINT_GROUP",
    "Market",
    "MarketSchedule",
    "AlgorithmReference",
    "BaseAccountConfig",
    "BrokerConnectionValidation",
    "ConnectionStepDefinition",
    "FuturesCloseCapability",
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


def _scope(broker_type: str, code: str) -> str:
    return _core.algorithm_context(broker_type, "", [code])[1][0]


def _info(info: dict) -> BrokerInfo:
    key = info["descriptor"]["broker_type"]
    if info.get("adapter") == "python":
        return registry.get_broker_plugin(key)
    info["algorithm_scope_key"] = partial(_scope, key)
    return validate_input(from_payload(BrokerInfo, info))


def get_broker_plugin(broker_type: str) -> BrokerInfo:
    """读取单个原生接口时无需加载 Python SDK。"""
    key = str(broker_type).strip().lower()
    info = _core.native_manifest(key)
    return _info(info) if info is not None else registry.get_broker_plugin(key)


def list_brokers() -> tuple[BrokerInfo, ...]:
    """按 Rust 目录顺序返回接口。"""
    return tuple(_info(item) for item in json.loads(_core.broker_manifests(include_adapters=True)))


def find_market(market_id: str | None) -> Market | None:
    """展示历史记录时，原市场插件可能已卸载。"""
    market = _core.broker_market(market_id) if market_id else None
    return from_payload(Market, market) if market else None


def get_market(market_id: str) -> Market:
    """按稳定 ID 查找市场，未注册的市场不能按无规则限制处理。"""
    market = find_market(market_id)
    if market is None:
        raise ValueError(f"未注册市场 {market_id!r}")
    return market
