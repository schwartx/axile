"""交易账户账本读取。"""

from __future__ import annotations

from axile.main.supervisor import get_supervisor, session
from axile.shared._native._trading import AccountAssets
from axile.shared.db.models.account import Account
from axile.shared.protocol.transport import rpc
from axile.shared.serialization import from_payload


async def query_account_assets(account: Account) -> AccountAssets:
    """只读当前账本，不触发柜台查询。"""
    response = await rpc(get_supervisor().get_assets(session(account)))
    return from_payload(AccountAssets, response)
