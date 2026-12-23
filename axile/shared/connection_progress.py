"""交易接口的连接步骤声明。"""

from dataclasses import dataclass
from typing import Annotated, Literal

from msgspec import Meta

type ConnectionStepUpdate = Literal["running", "passed", "skipped"]


@dataclass(kw_only=True, frozen=True)
class ConnectionStepDefinition:
    """交易接口声明的一个真实连接阶段。"""

    id: Annotated[str, Meta(pattern="^[a-z][a-z0-9_]*$")]
    label: Annotated[str, Meta(min_length=1)]

    __forbid_unknown__ = True
