"""HTTP 路由共享的原生读取和响应转换。"""

from collections.abc import Callable
from typing import Any

from fastapi import HTTPException, Response
from starlette.concurrency import run_in_threadpool

from axile.common.notification_function import NotificationFunctionResult
from axile.server._native import _core
from axile.server.core.db import analysis_store


def notification_result(result: NotificationFunctionResult, success: str) -> dict[str, Any]:
    """保留试跑输出和原始错误位置。"""
    return {
        "ok": result.ok,
        "message": success if result.ok else result.error or "运行失败",
        "error_line": result.error_line,
        "traceback": result.traceback,
        "output": result.output,
    }


def account_error(error: _core.NativeError, **statuses: int) -> HTTPException:
    """仅用于以 code、message 返回原生错误的账户接口。"""
    code, message = error.args[:2]
    status = {"ACCOUNT_NOT_FOUND": 404, "ACCOUNT_CONFLICT": 409, **statuses}.get(code, 503)
    return HTTPException(status, detail={"code": code, "message": message})


async def analysis_json(read: Callable[..., bytes], *args: Any, record_detail: bool = False) -> Response:
    """在线程池读取原生分析快照，直接返回已编码的 JSON。"""
    try:
        content = await run_in_threadpool(read, analysis_store(), *args)
        return Response(content=content, media_type="application/json")
    except _core.NativeError as error:
        if error.args[0] == "ACCOUNT_NOT_FOUND":
            raise HTTPException(404, detail="账户不存在") from error
        if record_detail and error.args[0] == "RECORD_NOT_FOUND":
            raise HTTPException(404, detail="执行记录不存在") from error
        raise HTTPException(503, detail={"code": error.args[0], "message": error.args[1]}) from error
