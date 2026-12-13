"""交易限制必须在清仓目标生成时生效。"""

from axile.executor.models.unified_account_assets import PositionDirection
from tests.trading.test_base_executor_symbol_dispatch import _assets


def test_unmentioned_and_risky_holdings_are_closed_but_forbidden_symbols_never_trade():
    holdings = [(s, 1, PositionDirection.LONG) for s in ("rb2610", "ag2612", "cu2610")]
    account = _assets(total_asset=400, positions=holdings)
    targets = {"rb2610": 0.1, "ag2612": 0.2}
    closed = {**targets, "cu2610": 0}
    assert account.update_curr_target(dict(targets)) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, risk_symbols=["cu2610"]) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, forbidden_symbols=["cu2610", "IF2609"]) == targets
