"""独立行情驱动的本地模拟柜台。"""

from typing import NotRequired, TypedDict


class SignalAccountContext(TypedDict):
    """账户取数函数收到的账户和市场信息。"""

    account_id: int | None
    market: str
    name: NotRequired[str]
