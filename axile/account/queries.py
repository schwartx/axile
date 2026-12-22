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


def query(data: bytes, *, standalone: bool = False) -> bytes:
    """启动管道与已认证的内部 RPC 使用同一组固定操作。"""
    request = json.loads(data)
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
    if op == "quotes":
        from axile.account.market_data import read_quotes

        return read_quotes(**request)
    if op == "history":
        from axile.account.account_analysis import history_prices

        return history_prices(**request)
    if op == "income":
        from axile.account.account_analysis import income_start

        return income_start(**request)
    if op == "signal":
        from axile.account.account_signal import test_signal_quotes

        return asyncio.run(test_signal_quotes(**request, standalone=standalone))
    from axile.account.account_lifecycle import prepare_copy, prepare_create

    if op == "create":
        return asyncio.run(prepare_create(**request))
    if op == "copy":
        return asyncio.run(prepare_copy(**request))
    raise ValueError("未知账户插件请求")
