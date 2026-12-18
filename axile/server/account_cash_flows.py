"""账户流水同步复用已就绪 worker，不发起转账。"""

from axile.channels import get_channel
from axile.common.serialization import from_payload, to_payload
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.cash_flow import ChannelCashFlow
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import AccountContext
from axile.server.native_store import native_operation


async def sync_cash_flows(account: AccountContext) -> dict:
    """读取渠道可查询的流水，并在单个事务中去重落库。"""
    if not get_channel(str(account.trade_channel)).descriptor.cash_flow_sync:
        raise NotImplementedError("该渠道暂不支持流水同步，请手工录入")
    reply = await rpc(existing(account).stub.GetCashFlows, pb.Empty())
    return await save_cash_flows(account, reply)


async def save_cash_flows(account: AccountContext, reply: pb.CashFlows) -> dict:
    """校验并去重保存同一账户配置的渠道流水。"""
    if len(reply.rows) > 10000:
        raise ValueError("渠道流水响应无效")
    rows = [
        to_payload(
            from_payload(ChannelCashFlow, {field.name: getattr(row, field.name) for field in row.DESCRIPTOR.fields}),
            mode="json",
        )
        for row in reply.rows
    ]
    return await native_operation(
        "cash_flow_operation",
        {
            "op": "sync",
            "account_id": account.id,
            "rows": rows,
            "now": clock_now_iso(),
            "config_key": connection_config_key(account.trade_channel, account.account_config),
        },
    )
