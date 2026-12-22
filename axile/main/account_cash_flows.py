"""账户流水同步复用已就绪 worker，不发起转账。"""

from axile.algorithms.utils.clock import clock_now_iso
from axile.shared.connection_state import connection_config_key
from axile.shared.db.models.account import Account
from axile.shared.models.cash_flow import BrokerCashFlow
from axile.shared.native_store import native_operation
from axile.shared.serialization import to_payload


async def save_cash_flows(account: Account, rows: list[BrokerCashFlow]) -> dict:
    """由存储事务校验并去重保存同一账户配置的交易接口流水。"""
    return await native_operation(
        "cash_flow_operation",
        {
            "op": "sync",
            "account_id": account.id,
            "rows": to_payload(rows, mode="json"),
            "now": clock_now_iso(),
            "config_key": connection_config_key(account.broker_type, account.account_config),
        },
    )
