"""同一个原生扩展提供数据库和交易接口。"""

import sys

from axile.shared._native import _core as _core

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


def _bind():
    from axile.algorithms.utils.clock import clock_now_us
    from axile.shared.constants import trading
    from axile.shared.models import execution_result as result
    from axile.shared.serialization import from_payload

    enums = (
        trading.OrderDirection, trading.OrderType, trading.PositionDirection, result.ExecutionStatus,
        result.ExecutionReasonFamily, result.ExecutionOutcome, result.TargetSizingStatus,
    )
    _trading._bind(clock_now_us, from_payload, {enum.__name__: {e.value: e for e in enum} for enum in enums})


_bind()
