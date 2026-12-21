"""启动时仅结算遗留回执，写锁竞争时重试同一请求。"""

from axile.executor.algorithms.utils.clock import clock_async_sleep
from axile.server._native import _core
from axile.server.db.models.base import now_str
from axile.server.native_store import native_operation


async def _recover(operation, **request):
    request["created_at"] = now_str()
    while True:
        try:
            return await native_operation(operation, request)
        except _core.NativeError as error:
            if error.args[:1] != ("EXECUTION_WRITE_BUSY",):
                raise
            await clock_async_sleep(1)


async def recover_interrupted(account_id):
    """账户进程已独占本账户，拉起调度前结算中断记录。"""
    await _recover("recover_interrupted", account_id=account_id)


async def recover_executions_on_startup():
    """主服务在每个账户独占锁内结算，不恢复或重放交易请求。"""
    await _recover("recover_executions_on_startup")
