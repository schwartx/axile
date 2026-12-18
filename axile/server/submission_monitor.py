"""按已确认原生报撤调用产生持久化到值预警，与交易额度独立。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Annotated

from loguru import logger
from msgspec import Meta

from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.server.native_store import native_operation
from axile.server.order_submissions import submission_database


@dataclass(kw_only=True)
class SubmissionMonitorUpdate:
    """两个自然日调用阈值；空值禁用，正整数启用。"""

    order_limit: Annotated[int, Meta(ge=1, le=1000000000)] | None = field(default=None)
    combined_limit: Annotated[int, Meta(ge=1, le=1000000000)] | None = field(default=None)

    __forbid_unknown__ = True


async def save_submission_monitor(account_id: int, update: SubmissionMonitorUpdate, timezone: str) -> dict:
    """保存后立即重评估；重复保存相同配置不制造新版本或重复预警。"""
    receipt = await native_operation(
        "save_submission_monitor",
        {"account_id": account_id, **to_payload(update), "timezone": timezone, "now_ms": clock_now_ms()},
        database=submission_database(),
    )
    if receipt["changed"]:
        logger.info(
            "原生报撤监测配置更新 account_id={} previous={} current={}",
            account_id,
            receipt["previous"],
            receipt["current"],
        )
    return receipt["monitor"]
