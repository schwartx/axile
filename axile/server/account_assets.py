"""账户资产主动查询服务."""

from __future__ import annotations

import asyncio
import json

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import from_payload, to_payload
from axile.server._native._trading import AccountAssets
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.asset_snapshots import save_manual_asset_snapshot
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import AccountContext
from axile.server.execution.runtime_locks import clear_account_asset_refresh, try_register_account_asset_refresh

_refreshes: dict[int, tuple[str, asyncio.Task[None]]] = {}


async def query_account_assets(account: AccountContext) -> AccountAssets:
    """查询最新账户资产。"""
    if account.trade_channel == SIGNAL_CHANNEL:
        from axile.server.signal_service import calculate_signal

        return (await calculate_signal(account, None)).assets
    response = await rpc(existing(account).stub.GetAssets, pb.Empty())
    return from_payload(AccountAssets, json.loads(response.assets_json))


async def _save_signal(account: AccountContext) -> None:
    from axile.server.signal_service import calculate_signal

    assert account.id is not None
    try:
        assets = (await calculate_signal(account, None)).assets
        await save_manual_asset_snapshot(account.id, to_payload(assets, mode="json"))
    finally:
        clear_account_asset_refresh(account.id)


async def refresh_signal_assets(account: AccountContext) -> bool:
    """相同配置共用计算任务，断开请求不取消已开始的快照写入。"""
    account_id = account.id
    assert account_id is not None
    key = connection_config_key(account.trade_channel, account.account_config)
    previous = _refreshes.get(account_id)
    if previous and previous[0] == key and not previous[1].done():
        await asyncio.shield(previous[1])
        return True
    if not await try_register_account_asset_refresh(account_id):
        return False
    task = asyncio.create_task(_save_signal(account))
    _refreshes[account_id] = key, task

    def completed(done: asyncio.Task[None]) -> None:
        if _refreshes.get(account_id) == (key, done):
            _refreshes.pop(account_id)
        if not done.cancelled():
            done.exception()

    task.add_done_callback(completed)
    await asyncio.shield(task)
    return True
