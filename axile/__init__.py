"""CLI 帮助和日志命令不需要加载原生交易模型。"""

from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from axile._api import *  # noqa: F403


def __getattr__(name: str) -> Any:
    """首次访问公共交易接口时加载原生模块。"""
    if name.startswith("_") and name != "__all__":
        raise AttributeError(name)
    from axile import _api

    return getattr(_api, name)
