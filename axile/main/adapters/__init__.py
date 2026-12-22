"""原生主服务按需调用的 Python 插件和脚本适配入口。"""

import asyncio
import inspect
import json
from importlib import import_module

from axile.shared.adapter_input import AdapterError, parse_body
from axile.shared.db.models.account import AccountControlConfigError
from axile.shared.serialization import to_payload

__all__ = ["AdapterError", "invoke", "parse_body"]


async def invoke(action: str, data: bytes) -> bytes:
    """调用由 Rust 路由固定指定的函数，客户端不能传入函数名。"""
    module, name = action.rsplit(".", 1)
    function = getattr(import_module(f"axile.main.adapters.{module}"), name)
    args = json.loads(data)
    if module == "algorithms":
        from axile.main.adapters.algorithms import ensure_algorithms

        await ensure_algorithms()
    try:
        if inspect.iscoroutinefunction(function):
            result = await function(**args)
        else:
            result = await asyncio.to_thread(function, **args)
    except AccountControlConfigError as exc:
        raise AdapterError(500, exc.details) from exc
    if isinstance(result, bytes):
        return result
    return json.dumps(to_payload(result, mode="json"), ensure_ascii=False, allow_nan=False).encode()
