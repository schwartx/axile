"""交易账户账本读取。"""

from __future__ import annotations

import json

from axile.common.serialization import from_payload
from axile.server._native._trading import AccountAssets
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import AccountContext


async def query_account_assets(account: AccountContext) -> AccountAssets:
    """只读当前账本，不触发柜台查询。"""
    response = await rpc(existing(account).stub.GetAssets, pb.Empty())
    return from_payload(AccountAssets, json.loads(response.assets_json))
