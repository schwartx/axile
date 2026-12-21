"""防止录制失败吞掉实际成交，或重复录制同一成交。"""

import json

import pytest

from axile.common.serialization import copy_data
from axile.server._native import _core, _trading
from tests.support._business_facts_test_support import rows
from tests.support._execution_test_support import create_account


@pytest.mark.parametrize("early", [False, True])
def test_retransmission_is_booked_and_recorded_once(tmp_path, early, native_database):
    create_account(native_database)
    ledger = _trading.AccountLedger()
    close_storage = _trading.start_account_storage(ledger, native_database, 1)
    capture = _trading.ReplayCapture(lambda: 10)
    root = str(tmp_path)
    capture.start(capture.open(root, 1, "paired", '{"schema_version":2}'))
    ledger.bind_replay(capture)
    fields = dict(trading_day="20260909", exchange_id="SHFE", exchange_order_id="42")
    order = _trading.Order("O", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, avg_price=100, **fields)
    trade = _trading.Trade(
        "0007", "A", "" if early else "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields
    )
    terms = (10, False, False)
    report = None if early else (order, "")

    ledger.prepare_execution("case")
    sending = ledger.begin_send("A", None)
    first, effects = ledger.record_trade(trade, terms, report)
    if early:
        assert not first
        first, effects = ledger.report(order, None, False, "")
    assert effects is not None
    duplicate, _ = ledger.record_trade(copy_data(trade, update={"trade_id": " 7"}), terms, report)
    capture.finish(False)

    assert first and not duplicate
    # 成交先于发送回执也要能保存，后续只补归属，不重复入账。
    ledger.end_send("A", sending)
    ledger.remember_metadata(("A", "O"), ("case", None, None, None, ("A", {})))
    ledger.end_execution()
    ledger.disconnect("drop")
    close_storage()
    (row,) = rows(native_database, "account_trade")
    assert (json.loads(row["trade_id"]), row["execution_id"]) == ("0007", "case")
    assert [trade.trade_id for trade in ledger.order_trades(("A", "O"))] == ["0007"]
    assert json.loads(_core.execution_replay_rebuild(root, 1))["observations"] == 2


def test_broken_recording_clock_cannot_reject_a_fill():
    ledger = _trading.AccountLedger()
    capture = _trading.ReplayCapture(lambda: -1)
    ledger.bind_replay(capture)
    trade = _trading.Trade("T", "A", "O", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN")

    accepted, _ = ledger.record_trade(trade, (10, False, False), None)

    assert accepted
    assert [row.trade_id for row in ledger.order_trades(("A", "O"))] == ["T"]
    with pytest.raises(ValueError, match="replay_writer_error"):
        capture.poll(1)
