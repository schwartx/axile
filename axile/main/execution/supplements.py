"""补发组的配置指纹、取消和恢复。"""

import hashlib
import json

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, clock_now
from axile.shared.db.models import Account
from axile.shared.native_store import native_operation
from axile.shared.serialization import to_payload


def fingerprint(account: Account) -> str:
    """仅调度身份、交易接口和绑定参与组去重。"""
    assert account.supplement is not None
    value = [account.cron_expr, to_payload(account.supplement), str(account.broker_type), account.portfolio_id]
    value.append(account.broker_options)
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


async def cancel_groups(account_id: int, reason: str, *, pending_step: str | None = None) -> bool:
    """人工终止覆盖账户全部补发组，调度中断由写事务复核触发步骤。"""
    return await native_operation(
        "supplement_cancel_groups",
        {
            "account_id": account_id,
            "reason": reason,
            "pending_step": pending_step,
            "now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat(),
        },
    )


async def pending_group(account_id: int):
    """进程恢复或执行结束后，从已提交步骤获取最新的实际补发时间。"""
    result = await native_operation(
        "supplement_recover", {"account_id": account_id, "now": clock_now(tz=SCHEDULER_TIMEZONE).isoformat()}
    )
    for item in reversed(result):
        if item["steps"]:
            return item
    return None
