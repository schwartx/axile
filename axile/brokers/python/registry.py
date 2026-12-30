"""Python 适配器的 SDK 工厂注册表。"""

from __future__ import annotations

import json
from collections.abc import Callable
from dataclasses import dataclass, field, is_dataclass
from functools import cache
from importlib import metadata, resources
from threading import RLock

from axile.brokers.python.broker import Broker
from axile.brokers.python.config import BaseAccountConfig
from axile.brokers.python.market_data import MarketDataFactory
from axile.shared.order_param_model import OrderParamModel

ENTRY_POINT_GROUP = "axile.brokers"


@dataclass(frozen=True, slots=True, kw_only=True)
class BrokerPlugin:
    """从插件包读取静态清单，工厂仅负责运行时行为。"""

    module: str
    account_config_model: type[BaseAccountConfig]
    create_broker: Callable[[BaseAccountConfig], Broker] | None = None
    configure_market_data: MarketDataFactory | None = None
    connect_account: Callable[[BaseAccountConfig], None] | None = None
    schedule_settings_model: type | None = None
    algorithm_scope_key: Callable[[str], str] | None = None
    max_parallel_symbols: int | None = None
    manifest: dict = field(init=False, repr=False)

    def __post_init__(self) -> None:
        """拒绝适配器无法履行的能力声明。"""
        if not issubclass(self.account_config_model, BaseAccountConfig):
            raise TypeError("account_config_model 必须继承 BaseAccountConfig")
        if self.schedule_settings_model is not None and not is_dataclass(self.schedule_settings_model):
            raise TypeError("schedule_settings_model 必须是 dataclass")
        data = json.loads(resources.files(self.module).joinpath("broker.json").read_bytes())
        if self.create_broker is None and self.configure_market_data is None:
            raise ValueError("插件必须提供交易或独立行情工厂")
        fields = data.get("market_fields")
        if fields is not None and not isinstance(fields, list):
            raise ValueError("market_fields 必须是字段名列表")
        if (self.configure_market_data is None) != (fields is None):
            raise ValueError("独立行情工厂和 market_fields 必须一起声明")
        for key in (
            "history_trades",
            "history_prices",
            "income_history",
            "signal_quotes",
            "independent_parameters",
            "simulation_import",
            "settlement_queries",
        ):
            if data.get(key):
                raise ValueError(f"Python 适配器不支持 {key}")
        data["supports_trading"] = self.create_broker is not None
        data["custom_algorithm_scopes"] = self.algorithm_scope_key is not None
        data["select_equity"] = data["descriptor"].get("valuation") == "stock"
        if self.max_parallel_symbols is not None:
            data["max_parallel_symbols"] = self.max_parallel_symbols
        object.__setattr__(self, "manifest", data)

    @property
    def order_param_model(self) -> OrderParamModel:
        """供适配器在建连前注入委托模型。"""
        return OrderParamModel(self.manifest.get("order_param_model", "unknown"))


class DuplicateBrokerError(ValueError):
    """同一交易接口标识被重复注册时抛出."""


class BrokerPluginLoadError(RuntimeError):
    """交易接口入口点无法加载或返回非法对象时抛出."""


_lock = RLock()


def _register(plugins: dict[str, BrokerPlugin], plugin: BrokerPlugin, *, source: str) -> None:
    """避免 Python 工厂相互覆盖，跨插件的清单校验由 Rust 负责。"""
    if not isinstance(plugin, BrokerPlugin):
        raise TypeError(f"{source} 必须提供 BrokerPlugin")
    broker_type = plugin.manifest["descriptor"]["broker_type"]
    if broker_type in plugins:
        raise DuplicateBrokerError(f"Python 交易接口 {broker_type!r} 重复注册，来源为 {source}")
    plugins[broker_type] = plugin


def register_broker(plugin: BrokerPlugin) -> BrokerPlugin:
    """在当前进程注册 Python 交易接口。"""
    with _lock:
        _register(_registry(), plugin, source="register_broker")
    return plugin


@cache
def _registry() -> dict[str, BrokerPlugin]:
    """在锁内初始化注册表，全部内置声明通过校验后才可见。"""
    from axile.brokers.gm.plugin import plugin as gm
    from axile.brokers.tq.plugin import plugin as tq

    plugins: dict[str, BrokerPlugin] = {}
    for plugin in (gm(), tq()):
        _register(plugins, plugin, source="内置交易接口")
    return plugins


@cache
def _load_entry_points() -> None:
    """只在枚举或查询未知接口时加载外部 Python 插件。"""
    plugins = _registry()
    entries = metadata.entry_points(group=ENTRY_POINT_GROUP)
    ordered = sorted(entries, key=lambda item: (item.name, item.value))
    # 外部工厂可以直接调用 register_broker，加载失败时一并回滚。
    snapshot = plugins.copy()
    try:
        for entry_point in ordered:
            source = f"entry point {entry_point.name}={entry_point.value}"
            try:
                plugin = entry_point.load()
                if callable(plugin):
                    plugin = plugin()
                    if plugin is None:  # 工厂已调用 register_broker。
                        continue
                _register(plugins, plugin, source=source)
            except DuplicateBrokerError:
                raise
            except Exception as exc:
                raise BrokerPluginLoadError(f"加载交易接口插件失败：{source}：{exc}") from exc
    except Exception:
        plugins.clear()
        plugins.update(snapshot)
        raise


def get_broker_plugin(broker_type: str) -> BrokerPlugin:
    """返回供适配器创建 SDK 实例的 Python 工厂。"""
    plugin = find_broker_plugin(broker_type)
    if plugin is None:
        raise KeyError(f"未注册交易接口: {str(broker_type).strip().lower()}")
    return plugin


def find_broker_plugin(broker_type: str) -> BrokerPlugin | None:
    """未绑定账户的独立目标计算可省略交易接口。"""
    if not broker_type:
        return None
    key = str(broker_type).strip().lower()
    with _lock:
        plugins = _registry()
        if key not in plugins:
            _load_entry_points()
        return plugins.get(key)


def list_brokers() -> tuple[BrokerPlugin, ...]:
    """列出内置及第三方 Python 交易接口。"""
    with _lock:
        _load_entry_points()
        return tuple(_registry().values())
