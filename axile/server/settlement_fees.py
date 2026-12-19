"""按结算单核对已有成交，保留手工修正。"""

from loguru import logger

from axile.executor.quota import dispatch
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import Account
from axile.server.native_store import native_operation


async def reconcile_fees(account: Account, result: dict) -> dict:
    """只接收服务端向当前柜台查询到的单份结算单。"""
    documents = result["documents"]
    if len(documents) != 1:
        raise ValueError("需要一份明确的结算单才能核对手续费")
    document = documents[0]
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


async def sync_latest_fees(runtime) -> None:
    """盘前仅借用已就绪的会话，不主动登录柜台。"""
    from axile.server.ctp_statements import archive_statements

    account = runtime.config
    try:
        result = await runtime.read(
            lambda executor: dispatch(
                executor, "ReqQrySettlementInfo", lambda: executor.broker.query_settlement_info("")
            )
        )
        await archive_statements(account, result)
        if result["documents"]:
            report = await reconcile_fees(account, result)
            logger.info("结算单手续费核对 account_id={} result={}", account.id, report)
    except Exception:
        logger.exception("盘前手续费核对失败 account_id={}", account.id)
