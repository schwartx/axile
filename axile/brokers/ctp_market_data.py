"""CTP 账户行情与匿名行情共用原生接口。"""

from collections.abc import Mapping

from axile.shared.models.account_config import CTPAccountConfig


def ctp_market(front: object, account: Mapping[str, object] | None = None) -> dict[str, str]:
    """只有显式指定行情前置的信号源可使用空凭据。"""
    if not isinstance(front, str):
        raise ValueError("缺少 CTP 行情前置地址")
    fields = {"md_front": CTPAccountConfig.validate_front(front)}
    for name in ("broker_id", "investor_id", "password"):
        value = ""
        if account is not None:
            value = account.get(name)
            if not isinstance(value, str):
                raise ValueError(f"缺少 CTP 行情字段 {name}")
            CTPAccountConfig.validate_required_field(value, name)
        fields[name] = value
    return fields
