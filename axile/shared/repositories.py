"""账户的原生读取入口。"""

from axile.shared.db.models import Account
from axile.shared.native_store import native_operation
from axile.shared.serialization import from_payload


async def get_account(account_id: int) -> Account | None:
    """一次读取账户配置与持久化运行摘要，不携带数据库会话。"""
    value = await native_operation("account_get", {"account_id": account_id})
    return from_payload(Account, value) if value is not None else None
