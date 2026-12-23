"""返回固定原始目标权重的示例。"""

from axile.portfolio.context import Context


def calculate_portfolio(context: Context) -> dict[str, float]:
    """返回目标权重，正数为多头，负数为空头。"""
    return {"rb2701": 0.4, "ag2612": -0.25}
