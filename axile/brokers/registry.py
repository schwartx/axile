"""提供进程内交易接口插件注册表与入口点加载能力."""

from __future__ import annotations

from importlib import metadata
from threading import RLock

from axile.brokers.connection_progress import connection_progress_scope
from axile.brokers.contracts import BrokerPlugin
from axile.shared.market import Market, MarketSchedule
from axile.shared.serialization import from_payload, parse_input

ENTRY_POINT_GROUP = "axile.brokers"


class DuplicateBrokerError(ValueError):
    """同一交易接口标识被重复注册时抛出."""


class BrokerPluginLoadError(RuntimeError):
    """交易接口入口点无法加载或返回非法对象时抛出."""


_registry: dict[str, BrokerPlugin] = {}
_registered_entry_points: dict[str, metadata.EntryPoint] = {}
_lock = RLock()
_builtins_loaded = False
_entry_points_loaded = False


def _register_unchecked(plugin: BrokerPlugin, *, source: str) -> None:
    """在持有注册表锁时登记一个已验证插件."""
    broker_type = plugin.descriptor.broker_type
    existing = _registry.get(broker_type)
    if existing is not None:
        raise DuplicateBrokerError(
            f"交易接口 {broker_type!r} 重复注册：已有 {existing.bind_broker!r}，新来源为 {source}"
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


def _consume_entry_point_result(result: object, *, source: str) -> BrokerPlugin | None:
    """消费入口点加载结果并按约定完成注册."""
    if isinstance(result, BrokerPlugin):
        _register_unchecked(result, source=source)
        return result
    if callable(result):
        returned = result()
        if returned is None:
            return None
        if isinstance(returned, BrokerPlugin):
            _register_unchecked(returned, source=source)
            return returned
    raise TypeError("入口点必须导出 BrokerPlugin，或导出返回 BrokerPlugin/None 的无参函数")


def _load_entry_points() -> None:
    """从 ``axile.brokers`` 入口点加载当前环境安装的外部交易接口."""
    global _entry_points_loaded
    if _entry_points_loaded:
        return

    entry_points = metadata.entry_points().select(group=ENTRY_POINT_GROUP)
    ordered = sorted(entry_points, key=lambda item: (item.name, item.value))
    snapshot = dict(_registry)
    origins: dict[str, metadata.EntryPoint] = {}
    try:
        for entry_point in ordered:
            source = f"entry point {entry_point.name}={entry_point.value}"
            try:
                plugin = _consume_entry_point_result(entry_point.load(), source=source)
                if plugin is not None:
                    origins[plugin.descriptor.broker_type] = entry_point
            except DuplicateBrokerError:
                raise
            except Exception as exc:
                raise BrokerPluginLoadError(f"加载交易接口插件失败：{source}：{exc}") from exc
    except Exception:
        _registry.clear()
        _registry.update(snapshot)
        raise
    _registered_entry_points.update(origins)
    _entry_points_loaded = True


def _ensure_loaded() -> None:
    """确保当前进程已加载内置交易接口与所有交易接口入口点."""
    with _lock:
        _load_builtins()
        _load_entry_points()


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
    _ensure_loaded()
    return _registry.get(str(broker_type).strip().lower())


def list_brokers() -> tuple[BrokerPlugin, ...]:
    """
    按稳定注册顺序返回当前进程的全部交易接口插件.

    Returns
    -------
    tuple[BrokerPlugin, ...]
        内置交易接口在前，外部入口点按入口点名称排序后追加。
    """
    _ensure_loaded()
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


def get_registered_broker_entry_point(broker_type: str) -> metadata.EntryPoint | None:
    """查找已注册交易接口的入口点，供执行环境归属核验。"""
    with _lock:
        return _registered_entry_points.get(broker_type.strip().lower())


def login(runtime):
    """登录指定账户。"""
    plugin = runtime.plugin
    if plugin.connect_account is None:
        raise NotImplementedError("当前交易接口不支持连接交易账户")
    plugin.connect_account(from_payload(plugin.account_config_model, runtime.config.account_config))


def create(runtime):
    """创建柜台实例并绑定当前连接的回调。"""
    plugin = runtime.plugin
    factory = plugin.trading_broker_factory
    if factory is None:
        raise ValueError("该交易接口不支持交易执行")
    config = parse_input(
        plugin.account_config_model, {**runtime.config.account_config, "broker_type": runtime.broker_type}
    )
    with connection_progress_scope(runtime._progress):
        return factory(config)


def history_prices(runtime, symbol, closes):
    """查询历史价格并上报进度。"""
    plugin = runtime.plugin
    if not plugin.history_prices or not plugin.configure_market_data:
        raise NotImplementedError("该交易接口不支持历史行情")
    from axile.shared.market_data import market_config

    market = market_config(runtime.broker_type, runtime.config.account_config)
    return plugin.history_prices(market, symbol, closes, None, runtime.advance)


def history_trades(runtime, orders):
    """查询历史成交并上报进度。"""
    provider = runtime.plugin.history_trades
    if provider is None:
        raise NotImplementedError("该交易接口不支持历史成交")
    return provider(runtime.config.account_config, orders, runtime.advance)
