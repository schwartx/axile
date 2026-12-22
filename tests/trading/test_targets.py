"""交易限制必须在清仓目标生成时生效。"""

import pytest

from axile.shared._native import _trading
from axile.shared.constants.trading import PositionDirection
from tests.support.account_snapshot import account_snapshot


def test_unmentioned_and_risky_holdings_are_closed_but_forbidden_symbols_never_trade():
    holdings = [(s, 1, PositionDirection.LONG) for s in ("rb2610", "ag2612", "cu2610")]
    account = account_snapshot(total_asset=400, positions=holdings)
    targets = {"rb2610": 0.1, "ag2612": 0.2}
    closed = {**targets, "cu2610": 0}
    assert account.update_curr_target(dict(targets)) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, risk_symbols=["cu2610"]) == closed
    assert account.update_curr_target({**targets, "cu2610": 0.05}, forbidden_symbols=["cu2610", "IF2609"]) == targets


def test_contract_alias_never_creates_a_second_liquidation_target():
    target = {"SHFE.au2612": 1.0, "SHFE.au2702": 0.5, "DCE.m2701": 0.2}
    result = _trading.position_targets(target, {"au2612"}, ["SHFE.au2702"], ["DCE.m"], "ctp")
    assert result == {"au2612": 1.0, "m2701": 0.0}


def test_gm_stock_aliases_cannot_bypass_controls_or_hide_conflicting_targets():
    target = {"SHSE.600000": 0.3, "SZSE.000001": 0.2, "920000.BJ": 0.1}
    result = _trading.position_targets(target, {"600000.SH"}, ["000001.SZ"], ["BJSE.920000"], "gm")
    assert result == {"600000.SH": 0.3, "920000.BJ": 0.0}
    with pytest.raises(ValueError, match="配置不一致"):
        _trading.position_targets({**target, "600000.SH": 0.5}, set(), [], [], "gm")
