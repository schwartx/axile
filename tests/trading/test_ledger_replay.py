"""防止录制失败吞掉实际成交，或重复录制同一成交。"""

import json

import pytest

from axile.shared._native import _core, _trading
from tests.support._business_facts_test_support import rows
from tests.support._execution_test_support import account_reports, create_account
from tests.support.snapshots import copy_data


@pytest.mark.parametrize("early", [False, True])
def test_retransmission_is_booked_and_recorded_once(tmp_path, early, native_database):
    create_account(native_database)
    capture = _trading.ReplayCapture(_core.AccountClock(10))
    root = str(tmp_path)
    capture.start(capture.open(root, 1, "paired", '{"schema_version":2}'))
    fields = dict(trading_day="20260909", exchange_id="SHFE", exchange_order_id="42")
    order = _trading.Order("O", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, avg_price=100, **fields)
    trade = _trading.Trade(
        "0007", "A", "" if early else "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields
    )
    report = None if early else order

    with account_reports(native_database) as ledger:
        ledger.bind_replay(capture)
        first = ledger.on_trade(trade, unit=10, order=report)
        if early:
            assert not first
            first = ledger.on_order(order)
        duplicate = ledger.on_trade(
            copy_data(trade, update={"trade_id": " 7", "realized_pnl": -2.5}), unit=10, order=report
        )
        capture.finish(False)

        assert first and not duplicate
        # 成交先于发送回执也要能保存，后续只补归属，不重复入账。
        ledger.remember_metadata(("A", "O"), ("case", None, None, None, ("A", {})))
        ledger.disconnected("drop")
    (row,) = rows(native_database, "account_trade")
    assert (json.loads(row["trade_id"]), row["execution_id"]) == ("0007", "case")
    # 重报可能首次给出盈亏，去重不能丢弃它或再记一笔成交。
    assert row["realized_pnl"] == -2.5 and "raw" not in json.loads(row["extra"])
    assert [(trade.trade_id, trade.realized_pnl) for trade in ledger.order_trades(("A", "O"))] == [("0007", -2.5)]
    assert json.loads(_core.execution_replay_rebuild(root, 1))["observations"] == 2


def test_broken_recording_clock_cannot_reject_a_fill():
    ledger = _trading.StandaloneReports()
    capture = _trading.ReplayCapture(_core.AccountClock(-1))
    ledger.bind_replay(capture)
    trade = _trading.Trade("T", "A", "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN")

    accepted = ledger.on_trade(trade, unit=10)

    assert accepted
    assert [row.trade_id for row in ledger.order_trades(("A", "O"))] == ["T"]
    with pytest.raises(ValueError, match="replay_writer_error"):
        capture.poll(1)
