"""账户真源到账户进程的对齐：短事务、外部调用、条件回写。"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from typing import Any, Literal

import grpc
from loguru import logger

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import from_payload
from axile.common.trade_channel import TradeChannel
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.catalog import configure_source
from axile.server.account_runtime.supervisor import get_supervisor
from axile.server.account_runtime.transport import AccountRPCError, rpc
from axile.server.db.models.account import AccountSnapshot
from axile.server.db.models.base import now_str
from axile.server.error_details import exception_details
from axile.server.native_store import native_operation


@dataclass(frozen=True)
class _RuntimeTarget:
    """一次对齐使用的独立快照，不携带数据库会话或懒加载关系。"""

    account: AccountSnapshot
    revision: int
    reset_worker: bool
    attempt_id: int
    last_execution: str = ""


async def _begin_attempt(
    account_id: int,
) -> _RuntimeTarget:
    """一次原生短事务取得独立快照并提交尝试，返回后才接触外部运行态。"""
    try:
        value = await native_operation("runtime_sync_begin_attempt", {"account_id": account_id, "now": now_str()})
    except _core.NativeError as exc:
        if exc.args[0] == "ACCOUNT_NOT_FOUND":
            raise LookupError(f"账户不存在: {account_id}") from exc
        raise
    return _RuntimeTarget(
        account=from_payload(AccountSnapshot, value["account"]),
        revision=value["revision"],
        reset_worker=value["reset_worker"],
        attempt_id=value["attempt_id"],
        last_execution=value["last_execution"],
    )


async def _finish_attempt(
    account_id: int,
    revision: int,
    attempt_id: int,
    error: str | None,
    *,
    status: Literal["pending", "synchronized", "failed"],
) -> dict[str, Any]:
    """审计每次尝试；成功与失败都只能更新自己对应的目标版本。"""
    value = await native_operation(
        "runtime_sync_finish_attempt",
        {
            "account_id": account_id,
            "revision": revision,
            "attempt_id": attempt_id,
            "status": status,
            "error": error,
            "now": now_str(),
        },
    )
    return value


def _runtime_error_text(exc: Exception) -> str:
    """沿用既有文本存储完整原文和 traceback，不改变同步状态分类。"""
    details = exception_details(exc)
    summary = getattr(exc, "execution_error", None)
    parts = [summary, details["technical_detail"], details["traceback"]]
    return "\n\n".join(dict.fromkeys(str(part) for part in parts if part))


async def configure_schedule(handle, account: AccountSnapshot, revision: int):
    """仅在主进程解析 Cron，向账户发送不可执行的时间取值表。"""
    from axile.common.serialization import to_payload
    from axile.server.account_runtime.transport import encode
    from axile.server.cron import compile_rules

    plan = pb.SchedulePlan(revision=revision, rules_json=encode(to_payload(compile_rules(account))))
    await rpc(handle.stub.ConfigureSchedule, plan, timeout=5)
    handle.managed = True


async def _prepare_runtime_target(
    target: _RuntimeTarget,
) -> tuple[Literal["pending", "synchronized", "failed"], str | None]:
    """仅在渠道准备边界识别明确的柜台未初始化；scheduler 错误不能降级。"""
    account = target.account
    supervisor = get_supervisor()
    key = account.id
    assert key is not None
    if account.archived_at is not None or account.trade_channel == SIGNAL_CHANNEL:
        await supervisor.stop_locked(key)
        return "synchronized", None
    if target.reset_worker:
        try:
            await supervisor.stop_locked(key)
        except grpc.aio.AioRpcError as exc:
            if exc.code() == grpc.StatusCode.ABORTED:
                return "pending", "账户正在执行操作，待空闲后重新对齐"
            raise
    if not account.is_started and key not in supervisor.processes:
        return "synchronized", None
    handle = await supervisor.get_locked(key)
    configure_source(handle, account.is_started, target.last_execution)
    await configure_schedule(handle, account, target.revision)
    await rpc(handle.stub.ConfigureReplay, pb.Empty(), timeout=5)
    if not account.is_started or (await rpc(handle.stub.Identify, pb.Empty(), timeout=3)).manually_disconnected:
        return "synchronized", None
    try:
        await rpc(handle.stub.Connect, pb.ConnectRequest(), timeout=None)
    except AccountRPCError as exc:
        if target.account.trade_channel != TradeChannel("ctp") or exc.reason_code != "CTP_NOT_INITIALIZED":
            raise
        logger.warning(
            "账户通道暂未就绪 account_id={} revision={} reason_code={}: {}",
            target.account.id,
            target.revision,
            exc.reason_code,
            exc.execution_error,
        )
        return "pending", _runtime_error_text(exc)
    return "synchronized", None


async def _reconcile_locked(
    account_id: int,
) -> dict[str, Any]:
    """锁内收敛最新目标；外部调用前关闭事务，回写仅影响对应 revision。"""
    while True:
        target = await _begin_attempt(account_id)
        try:
            status, error = await _prepare_runtime_target(target)
        except Exception as exc:  # noqa: BLE001 - 外部状态失败不能回滚账户真源
            status = "failed"
            error = _runtime_error_text(exc)
            logger.exception("账户运行态对齐失败 account_id={} revision={}", account_id, target.revision)
        sync = await _finish_attempt(account_id, target.revision, target.attempt_id, error, status=status)
        if sync["revision"] == target.revision:
            return sync


async def recover_managed_account(account: AccountSnapshot) -> None:
    """在生命周期锁内重新下发最新计划，盘前重建后再核对结算费用。"""
    from axile.server.execution.catalog_preheat import arm_catalog_preheat, preheat_window
    from axile.server.settlement_fees import sync_latest_fees

    assert account.id is not None
    prepare = account.trade_channel in {"ctp", "tq"} and preheat_window()
    if prepare:
        arm_catalog_preheat()
    sync = await _reconcile_locked(account.id)
    if prepare and sync["status"] == "synchronized":
        handle = get_supervisor().current(account.id)
        if handle and not handle.binding.manually_disconnected:
            await sync_latest_fees(account.id)


async def reconcile_account_runtime(account_id: int) -> dict[str, Any]:
    """串行对齐并收敛到最新版本；取消及柜台未初始化保留 pending，交由既有入口重试。"""
    async with get_supervisor().lifecycle(account_id):
        return await _reconcile_locked(account_id)


async def recover_account_runtime_on_startup() -> None:
    """并发恢复独立账户；慢连接只占用本账户任务，不串行阻塞其他账户。"""
    account_ids = await native_operation("runtime_sync_scan", {})

    async def recover(account_id: int) -> None:
        try:
            await reconcile_account_runtime(account_id)
        except Exception:  # noqa: BLE001 - 单账户故障不阻断其他账户恢复
            logger.exception("启动恢复账户运行态失败 account_id={}", account_id)

    # gather 保留各任务的生命周期；取消总任务时同时取消各账户恢复。
    await asyncio.gather(*(recover(account_id) for account_id in account_ids))
