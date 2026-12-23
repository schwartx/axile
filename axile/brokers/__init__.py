"""仅在使用 Python Broker SDK 时加载交易接口和注册表。"""

from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from axile.brokers.python.broker import Broker
    from axile.brokers.python.config import BaseAccountConfig
    from axile.brokers.python.registry import (
        ENTRY_POINT_GROUP,
        BrokerPlugin,
        BrokerPluginLoadError,
        DuplicateBrokerError,
        register_broker,
    )

__all__ = [
    "ENTRY_POINT_GROUP",
    "BaseAccountConfig",
    "Broker",
    "BrokerPlugin",
    "BrokerPluginLoadError",
    "DuplicateBrokerError",
    "register_broker",
]


def __getattr__(name: str) -> Any:
    """访问公开 SDK 类型时再加载，Local 行情无需 Python Broker。"""
    if name not in __all__:
        raise AttributeError(name)
    from axile.brokers.python import registry

    return getattr(registry, name)
