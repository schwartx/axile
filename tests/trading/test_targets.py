"""交易限制必须在清仓目标生成时生效。"""

from types import SimpleNamespace

from axile.executor.constants.trading import PositionDirection
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server._native import _core, _trading
from tests.support.account_snapshot import account_snapshot


def test_unmentioned_and_risky_holdings_are_closed_but_forbidden_symbols_never_trade():
    holdings = [(s, 1, PositionDirection.LONG) for s in ("rb2610", "ag2612", "cu2610")]
    account = account_snapshot(total_asset=400, positions=holdings)
    targets = {"rb2610": 0.1, "ag2612": 0.2}
    closed = {**targets, "cu2610": 0}
    assert account.update_curr_target(dict(targets)) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, risk_symbols=["cu2610"]) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, forbidden_symbols=["cu2610", "IF2609"]) == targets


def test_overnight_plan_never_liquidates_an_unmentioned_day_only_holding():
    """目标只含黄金，不能把日盘股指持仓补零后送入夜盘平仓计划。"""
    book = _trading.AccountLedger()
    assets = account_snapshot(positions=[("IF2609", 1, PositionDirection.LONG)])
    assert book.install_assets(assets, None, ("run", None), None, None)
    request = SimpleNamespace(
        book=book,
        config=SimpleNamespace(trade_channel="ctp"),
        target=PortfolioTarget(targets={"au2612": 1}),
        last_target={},
        forbidden_symbols=[],
        risk_symbols=[],
        pending_order_terminals=[],
        pending_positions={},
        close_all_positions=False,
    )
    midnight = 86400
    plan = _trading.prepare_execution(request, ("ctp", True, midnight, 22 * 60, midnight + 95400))
    assert plan.closed_symbols == ["IF2609"]
    assert plan.allows("au2612", midnight + 95399)
    assert not plan.allows("au2612", midnight + 95400)
    book.open_control("local", (None, "sim"), "algorithm", _core.AccountControlPolicy(timezone="UTC"), 0)
    book.start_engine("run", None, (False, False), 1, plan, "local")
    commands, *_ = book.advance("run", 0.0, 0)
    assert commands[0].planning_inputs(False) == [("au2612", 1.0, False)]
