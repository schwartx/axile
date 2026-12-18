"""补发配置的独立输入模型。"""

from dataclasses import dataclass
from typing import Annotated

from msgspec import Meta


@dataclass(kw_only=True, frozen=True)
class SupplementSettings:
    """基础触发后的独立补发配置。"""

    __forbid_unknown__ = True

    count: Annotated[int, Meta(ge=1, le=10)]
    interval_minutes: Annotated[int, Meta(ge=1, le=60)]
