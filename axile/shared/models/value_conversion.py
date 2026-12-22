"""保留规划时价格币种到审计金额币种的换算依据。"""

from dataclasses import dataclass, field
from typing import Annotated, Any

from msgspec import Meta

from axile.shared._native._trading import PriceValueConversion as PriceValueConversion


@dataclass(kw_only=True, frozen=True)
class _ConversionInput:
    """一单位原生价格对应的账户计价金额；不改变报单与成交价格。"""

    price_currency: Annotated[str, Meta(min_length=1, description="交易所原生价格币种")]
    value_currency: Annotated[str, Meta(min_length=1, description="审计金额币种")]
    rate: Annotated[float, Meta(gt=0, description="原生价格到审计金额的汇率")]
    reference: Annotated[dict[str, Any], Meta(description="规划时冻结的参考汇率证据")] = field(default_factory=dict)


# msgspec 构造 dataclass 时会绕过 PyO3 的 __new__，先用普通字段校验输入。
PriceValueConversion.__input_schema__ = _ConversionInput
PriceValueConversion.__annotations__ = _ConversionInput.__annotations__
PriceValueConversion.__snapshot_fields__ = tuple(_ConversionInput.__annotations__)
