"""Python 适配器的 SDK 工厂注册表。"""

from __future__ import annotations

from functools import cache
from importlib import metadata
from threading import RLock

from axile.brokers.python.contracts import BrokerPlugin

ENTRY_POINT_GROUP = "axile.brokers"


class DuplicateBrokerError(ValueError):
    """同一交易接口标识被重复注册时抛出."""


class BrokerPluginLoadError(RuntimeError):
    """交易接口入口点无法加载或返回非法对象时抛出."""


_lock = RLock()


def _register(plugins: dict[str, BrokerPlugin], plugin: BrokerPlugin, *, source: str) -> None:
    """检查接口标识和市场声明后登记插件。"""
    broker_type = plugin.descriptor.broker_type
    existing = plugins.get(broker_type)
    if existing is not None:
        raise DuplicateBrokerError(
            f"交易接口 {broker_type!r} 重复注册：已有 {existing.descriptor.label!r}，新来源为 {source}"
        )
    for item in plugins.values():
        item.check_market(plugin)
    plugins[broker_type] = plugin


def register_broker(plugin: BrokerPlugin) -> BrokerPlugin:
    """在当前进程注册 Python 交易接口。"""
    if not isinstance(plugin, BrokerPlugin):
        raise TypeError(f"plugin 必须是 BrokerPlugin，实际为 {type(plugin).__name__}")
    from axile.shared._native import _core
    from axile.shared.serialization import to_payload

    broker_type = plugin.descriptor.broker_type
    if _core.native_manifest(broker_type) is not None:
        raise DuplicateBrokerError(f"交易接口 {broker_type!r} 已由原生插件提供")
    if plugin.descriptor.market:
        _core.check_broker_market(to_payload(plugin.descriptor.market, mode="json"))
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
                if not isinstance(plugin, BrokerPlugin):
                    raise TypeError("入口点必须导出 BrokerPlugin 或返回 BrokerPlugin/None 的无参函数")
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
