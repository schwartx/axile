"""同一个原生扩展提供数据库和交易接口。"""

import sys
from importlib import import_module
from pathlib import Path

_core = import_module("axile.shared._native._core")
Instrument = _core.Instrument
_trading = _core._trading
sys.modules[f"{__name__}._trading"] = _trading


def configure_plugins(directories=()):
    """内置插件限定在安装目录，外部目录由应用显式提供。"""
    _trading.plugin_paths([Path(__file__).resolve().parent / "plugins", *directories])


_trading.plugin_adapter(Path(__file__).resolve().parent / "adapters" / "python")
configure_plugins()


def _bind():
    from axile.algorithms.utils.clock import clock_now_us
    from axile.shared.constants import trading
    from axile.shared.serialization import from_payload

    enums = (trading.OrderDirection, trading.OrderType, trading.PositionDirection, trading.TargetSizingStatus)
    _trading._bind(clock_now_us, from_payload, {enum.__name__: {e.value: e for e in enum} for enum in enums})


_bind()
