"""按需加载交易模型，CLI 帮助无需加载原生扩展。"""

from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from axile._api import *  # noqa: F403


def __getattr__(name: str) -> Any:
    """首次访问公共交易接口时加载原生模块。"""
    if name.startswith("_") and name != "__all__":
        raise AttributeError(name)
    from axile import _api

    return getattr(_api, name)
