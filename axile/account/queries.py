"""仅由主管发起的插件读取和启动前校验，不建立交易连接。"""

import asyncio
import json

from axile.shared.adapter_input import AdapterError
from axile.shared.db.models.account import AccountControlConfigError
from axile.shared.protocol.transport import encode
from axile.shared.serialization import to_payload


def load_algorithms():
    """加载本账户使用的用户算法。"""
    from axile.algorithms.algorithm_loading import (
        load_configured_algorithm_directories,
        load_configured_algorithm_modules,
    )

    load_configured_algorithm_directories()
    load_configured_algorithm_modules()


def query(request: dict, standalone: bool) -> bytes:
    """只处理需要 Python 模型、算法或自定义脚本的草稿。"""
    try:
        op = request.pop("op")
        if standalone and op in {"create", "copy"}:
            load_algorithms()
        result = _read(op, request, standalone)
        return encode({"result": to_payload(result, mode="json")})
    except AdapterError as exc:
        return encode({"status": exc.status_code, "detail": json.loads(exc.detail_json)})
    except AccountControlConfigError as exc:
        return encode({"status": 500, "detail": exc.details})


def _read(op, request, standalone):
    if op == "signal":
        from axile.account.account_signal import test_signal_quotes

        return asyncio.run(test_signal_quotes(**request, standalone=standalone))
    from axile.account.account_lifecycle import prepare_copy, prepare_create

    if op == "create":
        return asyncio.run(prepare_create(**request))
    if op == "copy":
        return asyncio.run(prepare_copy(**request))
    raise ValueError("未知账户插件请求")
