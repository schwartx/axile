"""账户进程退出后的执行收尾，不加载交易引擎。"""

from axile.domain.execution import ExecutionTaskStatus as Status
from axile.server.core import db
from axile.server.execution import receipts, records


async def recover_interrupted(account_id):
    """只在旧进程退出后收尾，任何未执行的请求也不自动重发。"""
    for row in await receipts.open_receipts(account_id):
        if row.status == Status.TERMINATING:
            await records.finish_termination(row)
        else:
            reason = "上次执行中断，未自动续跑"
            await records.finish(
                account_id,
                row.execution_id,
                error=reason,
                result={
                    "status": "FAILED",
                    "task_status": "FAILED",
                    "error": reason,
                    "interrupt_reason": "process_interrupted",
                    "outcome": "error",
                    "outcome_reason": "process_interrupted",
                    "execution_kind": row.kind.value,
                },
            )


async def recover_executions_on_startup():
    """独占账户后仅收尾，不从库里恢复命令。"""
    from pathlib import Path

    from axile.server.account_runtime.process import _exclusive

    for key in {row.account_id for row in await receipts.open_receipts()}:
        with _exclusive(Path(db.database_path()).resolve(), key):
            await recover_interrupted(key)
