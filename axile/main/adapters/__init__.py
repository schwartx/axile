"""原生主服务按需调用的 Python 插件和脚本适配入口。"""

import asyncio
import inspect
from functools import partial

from axile.main.adapters.input import AccountControlConfigError, AdapterError, parse_body
from axile.shared.serialization import to_payload

__all__ = ["AdapterError", "callbacks", "parse_body"]


def callbacks():
    """在主服务启动时绑定入口，每次执行仍使用请求携带的用户代码。"""
    from axile.brokers.local.quotes import test_custom_quotes
    from axile.main.adapters import account_feishu, algorithms, editor, portfolio
    from axile.portfolio import trial_http

    return {
        "notification": partial(_invoke, account_feishu.run),
        "notification_requirements": partial(_invoke, account_feishu.requirements),
        "validate_notification": partial(_invoke, account_feishu.validate_notification),
        "custom_quotes": partial(_invoke, test_custom_quotes),
        "portfolio_sample": partial(_invoke, portfolio.sample),
        "trial_cache_prefix": partial(_invoke, trial_http.cache_prefix),
        "clear_trial_cache": partial(_invoke, trial_http.clear_cache),
        "editor_contract": partial(_invoke, editor.contract),
        "list_algorithms": partial(_algorithm, algorithms.list_registered_algorithms),
        "load_algorithm": partial(_algorithm, algorithms.load_algorithm_file),
    }


async def _algorithm(function, args):
    from axile.main.adapters.algorithms import ensure_algorithms

    await ensure_algorithms()
    return await _invoke(function, args)


async def _invoke(function, args):
    try:
        if inspect.iscoroutinefunction(function):
            result = await function(**args)
        else:
            result = await asyncio.to_thread(function, **args)
    except AccountControlConfigError as exc:
        raise AdapterError(500, exc.details) from exc
    return to_payload(result, mode="json")
