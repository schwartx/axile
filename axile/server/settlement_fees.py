"""按结算单核对已有成交，保留手工修正。"""

import json

from loguru import logger

from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import AccountContext
from axile.server.execution.runtime_locks import clear_account_asset_refresh, try_register_account_asset_refresh
from axile.server.native_store import native_operation
from axile.server.repositories import get_account_snapshot


async def reconcile_fees(account: AccountContext, result: dict, day: str) -> dict:
    """只接收服务端向当前柜台查询到的单份结算单。"""
    documents = result["documents"]
    if len(documents) != 1:
        raise ValueError("需要一份明确的结算单才能核对手续费")
    document = documents[0]
    if day and day != document["trading_day"]:
        raise ValueError("结算单日期不符")
    return await native_operation(
        "settlement_fees",
        {
            "account_id": account.id,
            "config_key": connection_config_key(account.trade_channel, account.account_config),
            "trading_day": document["trading_day"],
            "currency": document["currency"],
            "content": document["content"],
        },
    )


async def sync_latest_fees(account_id: int) -> None:
    """盘前准备完成后复用空闲会话，账单不可用不影响通道就绪状态。"""
    account = await get_account_snapshot(account_id)
    if not account or account.trade_channel != "ctp" or not account.is_started or account.archived_at:
        return
    if not await try_register_account_asset_refresh(account_id):
        return
    try:
        result = json.loads((await rpc(existing(account).stub.GetSettlementInfo, pb.StatementDate())).statement_json)
        if result["documents"]:
            report = await reconcile_fees(account, result, "")
            logger.info("结算单手续费核对 account_id={} result={}", account_id, report)
    finally:
        clear_account_asset_refresh(account_id)
