"""同一个原生扩展提供数据库和交易接口。"""

import sys
from importlib import import_module

_core = import_module("axile.shared._native._core")
Instrument = _core.Instrument
_trading = _core._trading
sys.modules[f"{__name__}._trading"] = _trading


def native_model(schema):
    """在 PyO3 类型上声明 dataclass 字段，保留原有初始化签名和反射信息。"""
    model = getattr(_trading, schema.__name__)
    for name, value in vars(schema).items():
        if name in vars(schema).get("__dataclass_fields__", {}) and name in vars(model):
            continue
        if name not in {"__dict__", "__weakref__"}:
            setattr(model, name, value)
    return model


def _bind(*execution_enums):
    from axile.algorithms.utils.clock import clock_now_us
    from axile.shared.constants import trading
    from axile.shared.serialization import from_payload

    enums = (trading.OrderDirection, trading.OrderType, trading.PositionDirection, *execution_enums)
    _trading._bind(clock_now_us, from_payload, {enum.__name__: {e.value: e for e in enum} for enum in enums})


# 由模型模块在枚举定义完成后绑定，允许它作为首个导入入口。
import_module("axile.shared.models.execution_result")
