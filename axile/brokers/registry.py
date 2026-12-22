"""管理端读取交易接口描述。只有 Python 插件通过 Python 入口点注册。"""

from __future__ import annotations

from importlib import metadata
from threading import RLock

from axile.brokers.contracts import BrokerPlugin
from axile.shared.market import Market, MarketSchedule

ENTRY_POINT_GROUP = "axile.brokers"


class DuplicateBrokerError(ValueError):
    """同一交易接口标识被重复注册时抛出."""


class BrokerPluginLoadError(RuntimeError):
    """交易接口入口点无法加载或返回非法对象时抛出."""


_registry: dict[str, BrokerPlugin] = {}
_lock = RLock()
_builtins_loaded = False
_entry_points_loaded = False


def _register_unchecked(plugin: BrokerPlugin, *, source: str) -> None:
    """在持有注册表锁时登记一个已验证插件."""
    broker_type = plugin.descriptor.broker_type
    existing = _registry.get(broker_type)
    if existing is not None:
        raise DuplicateBrokerError(
            f"交易接口 {broker_type!r} 重复注册：已有 {existing.descriptor.label!r}，新来源为 {source}"
        )
    market = plugin.descriptor.market
    if market is not None:
        for registered in _registry.values():
            other = registered.descriptor.market
            if other and other.id == market.id and other != market:
                raise ValueError(f"市场 {market.id!r} 的名称或交易时段规则不一致")
    _registry[broker_type] = plugin


def register_broker(plugin: BrokerPlugin) -> BrokerPlugin:
    """
    向当前进程注册一个交易接口插件.

    Parameters
    ----------
    plugin : BrokerPlugin
        待注册的完整交易接口插件。

    Returns
    -------
    BrokerPlugin
        原样返回插件，便于模块级声明直接赋值。

    Raises
    ------
    TypeError
        参数不是 ``BrokerPlugin`` 时抛出。
    DuplicateBrokerError
        交易接口标识已经存在时抛出。
    """
    if not isinstance(plugin, BrokerPlugin):
        raise TypeError(f"plugin 必须是 BrokerPlugin，实际为 {type(plugin).__name__}")
    with _lock:
        _register_unchecked(plugin, source="register_broker")
    return plugin


def _load_builtins() -> None:
    """按稳定顺序加载公开包内置交易接口."""
    global _builtins_loaded
    if _builtins_loaded:
        return

    from axile.brokers.builtins import builtin_broker_plugins

    snapshot = dict(_registry)
    try:
        for plugin in builtin_broker_plugins():
            _register_unchecked(plugin, source="公开内置交易接口")
    except Exception:
        _registry.clear()
        _registry.update(snapshot)
        raise
    _builtins_loaded = True


def _load_entry_points() -> None:
    """从 ``axile.brokers`` 入口点加载当前环境安装的外部交易接口."""
    global _entry_points_loaded
    if _entry_points_loaded:
        return

    entry_points = metadata.entry_points().select(group=ENTRY_POINT_GROUP)
    ordered = sorted(entry_points, key=lambda item: (item.name, item.value))
    snapshot = dict(_registry)
    try:
        for entry_point in ordered:
            source = f"entry point {entry_point.name}={entry_point.value}"
            try:
                plugin = entry_point.load()
                if callable(plugin):
                    plugin = plugin()
                    if plugin is None:  # 工厂已调用 register_broker。
                        continue
                if not isinstance(plugin, BrokerPlugin):
                    raise TypeError("入口点必须导出 BrokerPlugin 或返回 BrokerPlugin/None 的无参函数")
                _register_unchecked(plugin, source=source)
            except DuplicateBrokerError:
                raise
            except Exception as exc:
                raise BrokerPluginLoadError(f"加载交易接口插件失败：{source}：{exc}") from exc
    except Exception:
        _registry.clear()
        _registry.update(snapshot)
        raise
    _entry_points_loaded = True


def get_broker_plugin(broker_type: str) -> BrokerPlugin:
    """
    返回指定标识对应的交易接口插件.

    Parameters
    ----------
    broker_type : str
        交易接口标识。

    Returns
    -------
    BrokerPlugin
        已注册的交易接口插件。

    Raises
    ------
    KeyError
        交易接口未注册时抛出。
    """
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
        _load_builtins()
        if key not in _registry:
            _load_entry_points()
        return _registry.get(key)


def list_brokers() -> tuple[BrokerPlugin, ...]:
    """
    按稳定注册顺序返回当前进程的全部交易接口插件.

    Returns
    -------
    tuple[BrokerPlugin, ...]
        内置交易接口在前，外部入口点按入口点名称排序后追加。
    """
    with _lock:
        _load_builtins()
        _load_entry_points()
        return tuple(_registry.values())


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
