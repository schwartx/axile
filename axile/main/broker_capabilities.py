"""根据交易接口插件声明探测运行时依赖可用性."""

from __future__ import annotations

import importlib.util

from axile.brokers import get_broker_plugin


def missing_packages(broker_type: str) -> list[str]:
    """
    返回交易接口缺失的依赖包名列表.

    Parameters
    ----------
    broker_type : str
        待探测的交易接口。

    Returns
    -------
    list[str]
        该交易接口尚未安装的第三方包名；列表为空表示依赖齐备。
    """
    plugin = get_broker_plugin(broker_type)
    missing: list[str] = []
    if not plugin.installed:
        missing.append(plugin.descriptor.broker_type)
    for package in plugin.required_modules:
        try:
            found = importlib.util.find_spec(package) is not None
        except (ImportError, ValueError):
            found = False
        if not found:
            missing.append(package)
    return missing


def install_extra(broker_type: str) -> str | None:
    """
    返回交易接口对应的 pyproject extra 名.

    Parameters
    ----------
    broker_type : str
        待查询的交易接口。

    Returns
    -------
    str | None
        可选依赖 extra 名；外部独立插件未使用公开包 extra 时返回 ``None``。
    """
    return get_broker_plugin(broker_type).install_extra
