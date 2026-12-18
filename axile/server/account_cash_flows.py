"""账户流水同步复用已就绪 worker，不发起转账。"""

from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.cash_flow import ChannelCashFlow
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation


async def save_cash_flows(account: AccountContext, rows: list[ChannelCashFlow]) -> dict:
    """校验并去重保存同一账户配置的渠道流水。"""
    if len(rows) > 10000:
        raise ValueError("渠道流水响应无效")
    payload = to_payload(rows, mode="json")
    for row in payload:
        parse_input(ChannelCashFlow, row)
    return await native_operation(
        "cash_flow_operation",
        {
            "op": "sync",
            "account_id": account.id,
            "rows": payload,
            "now": clock_now_iso(),
            "config_key": connection_config_key(account.trade_channel, account.account_config),
        },
    )
