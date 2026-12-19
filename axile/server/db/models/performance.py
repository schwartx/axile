"""账户绩效设置与查询参数。"""

from typing import Annotated, Literal

from msgspec import Meta

WeightType = Literal["cs"]
FeeRate = Annotated[float, Meta(ge=0, lt=1)]
RangeKey = Literal["30", "90", "all"]
