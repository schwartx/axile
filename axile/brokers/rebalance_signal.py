"""信号账户取数脚本的输入类型。"""

from typing import NotRequired, TypedDict


class SignalAccountContext(TypedDict):
    """账户取数函数收到的账户和市场信息。"""

    account_id: int | None
    market: str
    name: NotRequired[str]
