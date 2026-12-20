"""执行前冻结输入，执行后暂存结果，终态事务提交后才唤醒通知。"""

from __future__ import annotations

from typing import Any
from uuid import uuid4

from loguru import logger

from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.domain.execution import ExecutionTerminateMode
from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.executor.request import execution_timeout
from axile.executor.termination import TERMINATION_TRIGGER_OPERATOR, TERMINATION_TRIGGER_TIMEOUT, ExecutionTerminated
from axile.server._native import _core
from axile.server._native._trading import record_conclusion
from axile.server.db.models.base import now_str
from axile.server.execution.receipts import Receipt
from axile.server.native_store import native_operation, native_operation_sync


def input_facts(account, evidence, target, previous, *, clear=False):
    """仅在审计与通知边界展开交易事实，绝不读取渠道凭据。"""
    from axile.server.execution.inputs import public_account

    facts = {
        "channel_type": str(account.trade_channel),
        "trade_rules": account.trade_rules or {},
        "futures_close_policy": to_payload(account.futures_close_policy, mode="json"),
        "execution_timeout": execution_timeout(account, clear),
        "product_algorithms": {},
        **evidence,
    }
    if clear:
        facts["close_all_positions"] = True
    if target is None:
        return facts
    facts.update(
        forbidden_symbols=[] if clear else account.forbidden_symbols or [],
        risk_symbols=[] if clear else account.risk_symbols or [],
        curr_target=target.targets,
        target_mode=target.mode,
        last_target=evidence.get("last_target", previous),
        feishu_account=public_account(account),
    )
    if target.closed_symbols:
        facts["portfolio_closed_symbols"] = target.closed_symbols
    return facts


def freeze_input(row: Receipt, facts: dict, assets: dict) -> None:
    """下单前同步提交脱敏输入和账户快照。"""
    request = {
        "account_id": row.account_id,
        "execution_id": row.execution_id,
        "payload": facts,
        "input_id": str(uuid4()),
        "created_at": now_str(),
        "before_assets": assets,
    }
    try:
        native_operation_sync("freeze_execution_input", request)
    except _core.NativeError as error:
        raise ValueError(str(error.args[1]) if len(error.args) > 1 else str(error)) from None


def _record(account_id, execution_id, result, success, created_at):
    return {
        "account_id": account_id,
        "execution_id": execution_id,
        "raw_result": result,
        "is_success": int(success),
        "created_at": created_at,
        "input_id": str(uuid4()),
        "result_input_id": str(uuid4()),
    }


def stage_termination(row: Receipt, result: dict[str, object]) -> None:
    """终止只保存已取得的部分事实，撤单反馈在最终事务提交。"""
    request = _record(
        row.account_id, row.execution_id, {**to_payload(result, mode="json"), "outcome": "terminated"}, False, now_str()
    )
    request["stage_only"] = True
    native_operation_sync("persist_execution_state", request)


async def finish_staged(row: Receipt, staged):
    """传递暂存记录身份和通知所需的输入，不重传交易明细。"""
    return await _commit(
        {
            "account_id": row.account_id,
            "execution_id": row.execution_id,
            "staged_id": staged["record_id"],
            "notification": staged["notification"],
        }
    )


async def _commit(request: dict[str, Any]) -> dict[str, Any]:
    """同一份请求只在写锁竞争时重试，终态、补发和 Outbox 由 Rust 同事务提交。"""
    from axile.server.execution.notification_outbox import wake_notifications

    retrying = False
    while True:
        try:
            stored = await native_operation("persist_execution_state", request)
            break
        except _core.NativeError as error:
            if error.args[:1] in {("BUSINESS_FACTS",), ("BUSINESS_FACTS_REFERENCE",)}:
                raise ValueError(error.args[1]) from None
            if error.args[:1] != ("EXECUTION_WRITE_BUSY",):
                raise
            if not retrying:
                logger.warning(
                    "执行结果写入被 SQLite 锁阻塞，将重试 account_id={} execution_id={}：{}",
                    request["account_id"],
                    request["execution_id"],
                    error.args[1],
                )
                retrying = True
            await clock_async_sleep(1.0)
    wake_notifications(stored["account_id"])
    return stored


async def finish(
    account_id: int,
    execution_id: str,
    result: dict[str, object],
    *,
    error: str | None = None,
    raw_input: dict[str, object] | None = None,
    asset_snapshot_id: int | None = None,
):
    """执行返回或抛错都由原生规则判定结论，包括休市跳过和部分成功。"""
    result = dict(result)
    skipped = record_conclusion(result, error is None, False, error or "")
    if error is not None:
        logger.log("INFO" if skipped else "ERROR", "{}", error)
    request = _record(account_id, execution_id, result, error is None, now_str())
    request["raw_input"] = raw_input
    if asset_snapshot_id is not None:
        request["asset_snapshot_id"] = asset_snapshot_id
    return await _commit(request)


def _termination(
    row: Receipt,
    reason: str | None,
    mode: str,
    now: str,
    *,
    feedback: ExecutionTerminated | None = None,
    interrupted: bool = False,
) -> dict[str, Any]:
    result = {}
    record_conclusion(result, False, True, "")
    cancel = mode == ExecutionTerminateMode.CANCEL_PENDING.value
    attempted = feedback.cancel_attempted if feedback else False
    result["execution_kind"] = row.kind.value
    result["termination"] = {
        "reason": reason,
        "mode": mode,
        "trigger": feedback.trigger if feedback else TERMINATION_TRIGGER_OPERATOR,
        "requested_at": row.cancel_requested_at or now,
        "acked_at": feedback.acked_at if feedback else None,
        "finished_at": now,
        "cancel_attempted": cancel if attempted is None else attempted,
        "cancel_failed_order_ids": feedback.cancel_failed_order_ids if feedback else [],
        "forced": feedback.forced if feedback else interrupted,
        "cancel_unconfirmed": feedback.cancel_unconfirmed if feedback else interrupted and cancel,
        "cancel_details": feedback.cancel_details if feedback else {},
        "cancel_outcomes": feedback.cancel_outcomes if feedback else {},
    }
    return result


def cancelled_record(row: Receipt, reason: str | None, mode: ExecutionTerminateMode, now: str):
    """交易前取消时与终止意图一起写入。"""
    result = _termination(row, reason, mode.value, now)
    return _record(row.account_id, row.execution_id, result, False, now)


async def cancel_receipt(row, reason, mode):
    """准备期取消和终止记录同事务。开跑后的终态由交易线程提交。"""
    if row.status != Status.RUNNING:
        return row
    now = now_str()
    result = await native_operation(
        "execution_cancel_requested",
        {
            "execution_id": row.execution_id,
            "now": now,
            "reason": reason,
            "mode": mode.value,
            "record": cancelled_record(row, reason, mode, now) if row.started_at is None else None,
        },
    )
    return from_payload(Receipt, result)


async def finish_termination(row: Receipt, feedback: ExecutionTerminated | None = None, *, account=None):
    """执行线程的反馈优先。进程中断没有撤单反馈，不能推断已经撤单。"""
    reason = feedback.reason if feedback and feedback.reason is not None else row.cancel_reason
    mode = (feedback.mode if feedback else None) or (row.terminate_mode or ExecutionTerminateMode.GRACEFUL).value
    result = _termination(row, reason, mode, now_str(), feedback=feedback, interrupted=feedback is None)
    request = _record(row.account_id, row.execution_id, result, False, now_str())
    if feedback and feedback.trigger == TERMINATION_TRIGGER_TIMEOUT:
        from axile.common.config import settings
        from axile.common.notification_context import EXECUTION_TIMEOUT_EVENT
        from axile.server.error_notifications import build_system_notification_context

        if settings.system_execution_notification_mode != "default" or settings.exe_err_feishu_key:
            request["timeout_notification"] = build_system_notification_context(
                RuntimeError(f"执行被总超时终止（execution_id={row.execution_id}）：{reason}"),
                account,
                event_type=EXECUTION_TIMEOUT_EVENT,
                execution_id=row.execution_id,
            )
    return await _commit(request)
