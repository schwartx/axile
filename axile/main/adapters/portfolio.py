"""在隔离的 Python 进程试跑组合脚本。"""

from typing import Any

from axile.main.adapters import AdapterError, parse_body
from axile.portfolio.function import PortfolioFunctionError, _error_from_exception
from axile.portfolio.runner import calculate_sample_portfolio
from axile.portfolio.simulation import SimulationAccount
from axile.shared.error_details import json_error_value


def sample(code: str, simulation_account: dict, cache_prefix: str | None = None) -> dict[str, Any]:
    """将 Rust 准备的快照转换成用户脚本可见的 Python 对象。"""
    try:
        simulation = parse_body(SimulationAccount, simulation_account)
    except (TypeError, KeyError, OverflowError, AttributeError) as exc:
        raise AdapterError(422, f"模拟账户快照无效: {exc}") from exc
    output: dict[str, str] = {}
    try:
        target = calculate_sample_portfolio(code, simulation, output, cache_prefix=cache_prefix)
    except BaseException as exc:  # noqa: BLE001 - 用户脚本和子进程 IPC 错误都须保留定位信息
        error = exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)
        return {"error": json_error_value({"message": str(error), **vars(error)}), "output": output}
    return {"targets": target.targets, "mode": target.mode, "output": output}
