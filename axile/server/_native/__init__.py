"""同一个原生扩展提供数据库和交易接口。"""

import sys
from datetime import datetime

from axile.server._native import _core as _core

_trading = _core._trading
sys.modules[f"{__name__}._trading"] = _trading


def _clock_us():
    from axile.executor.algorithms.utils.clock import clock_now_us

    return clock_now_us()


def _direction(self):
    from axile.executor.constants.trading import OrderDirection, PositionDirection

    return (OrderDirection if isinstance(self, _trading.Order) else PositionDirection)(self._direction)


def _order_type(self):
    from axile.executor.constants.trading import OrderType

    return OrderType(self._order_type)


def _conversion(self):
    from axile.executor.models.value_conversion import PriceValueConversion

    fields = self._value_conversion
    return None if fields is None else PriceValueConversion(**fields)


def _reduce(self):
    from axile.common.serialization import from_payload

    return from_payload, (type(self), self._snapshot())


def _order_dict(self):
    fields = self._order_dict()
    fields.update(direction=self.direction, order_type=self.order_type)
    return fields


_create = _trading.AccountAssets.create


def _assets(available_cash, total_asset, positions_data, channel_type="unknown", currency="CNY"):
    positions = [
        _trading.Position(**{"market_value": None, **item}) if isinstance(item, dict) else item
        for item in positions_data
    ]
    return _create(available_cash, total_asset, positions, channel_type, currency)


def _sizing(fields):
    from axile.executor.models.execution_result import TargetSizingDecision, TargetSizingStatus

    fields["status"] = TargetSizingStatus(fields["status"])
    return TargetSizingDecision(**fields)


_preview = _trading.preview_weights


def preview_weights(book, inputs):
    """对外保留原有的定量决策类型。"""
    return {symbol: _sizing(fields) for symbol, fields in _preview(book, inputs).items()}


def _annotate(rows, strategies, *, public):
    for symbol, fields in rows.items():
        if isinstance(fields["sizing"], dict):
            pricing = strategies[symbol].pricing
            if public or pricing is not None:
                fields["sizing"] = _sizing(fields["sizing"])
                if pricing is not None:
                    pricing.annotate(fields["sizing"])


def execution_symbols(self, run, strategies, assets, inputs=None):
    """向算法调用方返回带枚举的执行结果。"""
    from axile.executor.models.execution_result import AlgorithmResult, ExecutionReasonFamily, ExecutionStatus

    status, rows = self._execution_symbols(run, strategies, assets, inputs)
    _annotate(rows, strategies, public=True)
    results = {}
    for symbol, fields in rows.items():
        fields["status"] = ExecutionStatus(fields["status"])
        if fields["reason_family"] is not None:
            fields["reason_family"] = ExecutionReasonFamily(fields["reason_family"])
        results[symbol] = AlgorithmResult(**fields)
    return status, results


def stage_execution(self, run, request, inputs, strategies, references, assets, notification):
    """只为需要渠道标注的定量结果构造模型，随后交回原生存储。"""
    data, assets = self._stage_summary(run, request, inputs, strategies, references, assets)
    _annotate(data["raw_result"]["symbol_results"], strategies, public=False)
    return _trading._stage(data, assets, notification)


for cls in (
    _trading.Order,
    _trading.Trade,
    _trading.Position,
    _trading.PositionFee,
    _trading.AccountAssets,
    _trading.PriceData,
):
    cls.__reduce__ = _reduce
for cls in (_trading.Order, _trading.Trade):
    cls.create = cls
    cls.value_conversion = property(_conversion)
_trading.Order._clock_us = staticmethod(_clock_us)
_trading.Order.direction = _trading.Position.direction = property(_direction)
_trading.Order.order_type = property(_order_type)
_trading.Order.to_dict = _order_dict
_trading.PriceData.to_dict = _trading.PriceData._snapshot
_trading.PriceData.timestamp_datetime = property(lambda self: datetime.fromtimestamp(self._timestamp_seconds))
_trading.AccountAssets.create = staticmethod(_assets)
_trading.preview_weights = preview_weights
_trading.Executor.execution_symbols = execution_symbols
_trading.Executor.stage_execution = stage_execution
