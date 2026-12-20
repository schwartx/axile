"""同一个原生扩展提供数据库和交易接口。"""

import sys

from axile.server._native import _core as _core

_trading = _core._trading
sys.modules[f"{__name__}._trading"] = _trading


def native_model(schema):
    """在 PyO3 类型上声明 dataclass 字段，保留原有初始化签名和反射信息。"""
    model = getattr(_trading, schema.__name__)
    for name, value in vars(schema).items():
        if name not in {"__dict__", "__weakref__"}:
            setattr(model, name, value)
    return model


def _bind():
    from axile.common.serialization import from_payload
    from axile.executor.algorithms.utils.clock import clock_now_us
    from axile.executor.constants import trading
    from axile.executor.models import execution_result as result

    enums = (
        trading.OrderDirection, trading.OrderType, trading.PositionDirection, result.ExecutionStatus,
        result.ExecutionReasonFamily, result.ExecutionOutcome, result.TargetSizingStatus,
    )
    _trading._bind(clock_now_us, from_payload, {enum.__name__: {e.value: e for e in enum} for enum in enums})


_bind()
