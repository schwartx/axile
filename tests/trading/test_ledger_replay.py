"""防止录制失败吞掉实际成交，或把去重后的账本状态误当成全部输入。"""

import json

import pytest

from axile.server._native import _core, _trading


def test_paired_retransmission_is_recorded_twice_but_booked_once(tmp_path):
    ledger = _trading.AccountLedger()
    capture = _trading.ReplayCapture(lambda: 10, 0, "paired")
    root = str(tmp_path)
    capture.start(capture.open(root, 1, "paired", '{"schema_version":2}'))
    ledger.bind_replay(capture)
    order = _trading.Order("O", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, avg_price=100)
    trade = _trading.Trade("T", "A", "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN")
    frame = (trade, (10, False, False), (order, ""))

    first, _ = ledger.record_trade(*frame)
    duplicate, _ = ledger.record_trade(*frame)
    capture.finish(False)

    assert first and not duplicate
    assert json.loads(_core.execution_replay_rebuild(root, 1))["observations"] == 4


def test_broken_recording_clock_cannot_reject_a_fill():
    ledger = _trading.AccountLedger()
    capture = _trading.ReplayCapture(lambda: -1, 0, "broken")
    ledger.bind_replay(capture)
    trade = _trading.Trade("T", "A", "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN")

    accepted, _ = ledger.record_trade(trade, (10, False, False), None)

    assert accepted
    assert [row.trade_id for row in ledger.order_trades(("A", "O"))] == ["T"]
    with pytest.raises(ValueError, match="replay_writer_error"):
        capture.poll(1)
