"""交易账户账本读取。"""

from __future__ import annotations

from axile.common.serialization import from_payload
from axile.server._native._trading import AccountAssets
from axile.server.account_runtime.supervisor import get_supervisor, session
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import Account


async def query_account_assets(account: Account) -> AccountAssets:
    """只读当前账本，不触发柜台查询。"""
    response = await rpc(get_supervisor().get_assets(session(account)))
    return from_payload(AccountAssets, response)
