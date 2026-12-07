"""调仓预览保留未知持仓与明确空仓的区别。"""

from unittest.mock import AsyncMock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from axile.common.serialization import from_payload, to_payload
from axile.server import target_sizing
from axile.server.api.routes import account_execution
from axile.server.db.models.account import AccountSnapshot
from tests.unit.server.test_account_control_routes import _build_account


def _client(monkeypatch, target, assets, *, quantities, target_mode="weight", signal=False, reference_quotes=None):
    snapshot = {
        "id": 2,
        "account_id": 1,
        "portfolio_id": 7,
        "raw_weights": target,
        "normalized_weights": target,
        "target_mode": target_mode,
        "source": "execution",
        "execution_id": "frozen",
        "calculated_at": "2026-08-26T21:35:10",
    }
    account = to_payload(_build_account())
    if signal:
        account["trade_channel"] = account_execution.SIGNAL_CHANNEL
        snapshot.update(source="signal", execution_id=None, signal_quantities=quantities)
    if reference_quotes is not None:
        snapshot.update(source="manual", execution_id=None, reference_quotes=reference_quotes)
    monkeypatch.setattr(
        account_execution,
        "_get_account_or_404",
        AsyncMock(return_value=from_payload(AccountSnapshot, account)),
    )
    monkeypatch.setattr(account_execution, "get_latest_portfolio_id_by_account_id", AsyncMock(return_value=7))
    latest = AsyncMock(return_value=snapshot)
    monkeypatch.setattr(account_execution, "get_latest_account_target_snapshot", latest)
    native = AsyncMock(
        return_value=target_sizing.resolve_account_target(
            {
                "snapshot": snapshot,
                "previous": [],
                "executions": {
                    "frozen": {
                        "artifact_versions": {"target_snapshot": 2},
                        "record_id": 1 if quantities is not None else None,
                        "input_id": "input:frozen",
                        "target_context": {},
                        "sizings": {
                            symbol: {
                                "sizing_mode": target_mode,
                                "reason_code": "COMMON.SIZING.QUANTIZED",
                                "target_quantity": quantity,
                            }
                            for symbol, quantity in (quantities or {}).items()
                        },
                    }
                },
            },
            str,
        )
    )
    monkeypatch.setattr(target_sizing, "native_operation", native)
    monkeypatch.setattr(
        account_execution,
        "latest_asset_snapshot",
        AsyncMock(return_value={"assets": assets, "created_at": "2026-08-26T21:35:11"}),
    )
    app = FastAPI()
    app.include_router(account_execution.router, prefix="/account")
    return TestClient(app), latest, native


@pytest.mark.parametrize("target_mode", ["weight", "quantity"])
@pytest.mark.parametrize("available", [False, True])
@pytest.mark.parametrize("target", [{}, {"rb2610": 0.1}], ids=["flat-target", "open-target"])
@pytest.mark.parametrize(
    "assets, known",
    [
        ({"total_asset": 100}, False),
        ({"total_asset": 100, "positions": None}, False),
        ({"total_asset": 100, "positions": "invalid"}, False),
        ({"total_asset": 100, "positions": []}, True),
    ],
    ids=["missing", "null", "invalid", "flat"],
)
def test_rebalance_plan_distinguishes_unknown_positions_from_flat(
    monkeypatch, target, assets, known, available, target_mode
):
    client, latest, native = _client(
        monkeypatch,
        target,
        assets,
        quantities={symbol: 1 for symbol in target} if available else None,
        target_mode=target_mode,
    )
    response = client.get("/account/1/rebalance_plan")
    assert response.status_code == 200, response.text
    plan = response.json()
    assert plan["off_symbol_count"] == (len(target) if known and available else None)
    if not known or not available:
        assert plan["rows"] == []
    latest.assert_awaited_once_with(1, 7)
    if known:
        native.assert_awaited_once_with(
            "account_target_view",
            {
                "channel": "ctp",
                "pairs": [{"account_id": 1, "portfolio_id": 7, "snapshot_id": 2}],
            },
            target_sizing.canonical_target_symbols,
        )
    else:
        native.assert_not_awaited()
    assert plan["target_mode"] == target_mode
    assert plan["observed_at"] == "2026-08-26T21:35:11"
    assert plan["target_calculated_at"] == "2026-08-26T21:35:10"


def test_quantity_rebalance_plan_uses_frozen_rounded_quantity(monkeypatch):
    client, _, _ = _client(
        monkeypatch,
        {"XAUUSD": 0.015},
        {"positions": [{"symbol": "XAUUSD", "volume": 0.02, "direction": "多头"}]},
        quantities={"XAUUSD": 0.02},
        target_mode="quantity",
    )
    response = client.get("/account/1/rebalance_plan")
    assert response.status_code == 200, response.text
    plan = response.json()
    assert plan["off_symbol_count"] == 0
    assert plan["rows"][0]["target_quantity"] == 0.02
    assert plan["rows"][0]["action"] == "aligned"


def test_all_closed_calculation_keeps_last_complete_execution_target_for_account_display(monkeypatch):
    client, latest, native = _client(
        monkeypatch,
        {"c2701": 1, "m2701": -2},
        {
            "positions": [
                {"symbol": "c2701", "volume": 1, "direction": "多头"},
                {"symbol": "m2701", "volume": 1, "direction": "空头"},
            ]
        },
        quantities={"c2701": 1, "m2701": -2},
        target_mode="quantity",
    )
    retained = latest.return_value
    latest.return_value = {
        **retained,
        "id": 4,
        "execution_id": "closed",
        "normalized_weights": {},
        "calculated_at": "2026-08-26T21:35:11",
        "portfolio_closed_symbols": ["c2701", "m2701"],
    }
    previous = AsyncMock(return_value=[{**latest.return_value, "id": 3}, retained])
    monkeypatch.setattr(account_execution, "get_previous_account_target_snapshots", previous)

    snapshot = client.get("/account/1/target_snapshot")
    response = client.get("/account/1/rebalance_plan")
    assert snapshot.status_code == response.status_code == 200
    plan = response.json()
    assert plan["off_symbol_count"] == 1
    assert plan["target_calculated_at"] == retained["calculated_at"] == snapshot.json()["calculated_at"]
    assert plan["observed_at"] == "2026-08-26T21:35:11"
    assert (
        plan["closed_calculation"]
        == snapshot.json()["closed_calculation"]
        == {
            "calculated_at": "2026-08-26T21:35:11",
            "symbols": ["c2701", "m2701"],
        }
    )
    assert [(row["symbol"], row["current_quantity"], row["target_quantity"]) for row in plan["rows"]] == [
        ("m2701", -1, -2),
        ("c2701", 1, 1),
    ]
    assert native.await_count == 2
    assert all(call.args[1]["pairs"][0]["snapshot_id"] == 2 for call in native.await_args_list)
    previous.assert_awaited_with(1, 7, before_id=4)


def test_manual_ctp_quantity_plan_compares_holdings_before_execution(monkeypatch):
    quote_time = "2026-12-04T15:03:57.808000+08:00"
    client, _, native = _client(
        monkeypatch,
        {"DCE.c2701": 3},
        {"positions": [{"symbol": "c2701", "volume": 2, "direction": "多头"}]},
        quantities=None,
        target_mode="quantity",
        reference_quotes={"DCE.c2701": {"symbol": "c2701", "update_time": quote_time}},
    )

    response = client.get("/account/1/rebalance_plan")
    assert response.status_code == 200, response.text
    plan = response.json()
    assert plan["strategy_quantity"] is True
    assert plan["off_symbol_count"] == 1
    assert plan["rows"] == [
        {
            "symbol": "c2701",
            "current_weight": None,
            "target_weight": None,
            "current_quantity": 2,
            "target_quantity": 3,
            "action": "increase",
            "side": "buy",
            "aligned": False,
            "reference_quote_time": quote_time,
        }
    ]
    native.assert_not_awaited()


def test_closed_calculation_keeps_zero_target_for_a_held_open_symbol(monkeypatch):
    client, latest, native = _client(
        monkeypatch,
        {},
        {"positions": [{"symbol": "c2701", "volume": 1, "direction": "多头"}]},
        quantities={},
        target_mode="quantity",
    )
    latest.return_value["portfolio_closed_symbols"] = ["m2701"]
    native.return_value["portfolio_closed_symbols"] = ["m2701"]
    previous = AsyncMock()
    monkeypatch.setattr(account_execution, "get_previous_account_target_snapshots", previous)
    response = client.get("/account/1/rebalance_plan")
    assert response.status_code == 200
    plan = response.json()
    assert plan["off_symbol_count"] == 1
    assert plan["rows"][0]["action"] == "close"
    assert "closed_calculation" not in plan
    previous.assert_not_awaited()


def test_signal_rebalance_plan_compares_quantities_without_market_value(monkeypatch):
    client, _, native = _client(
        monkeypatch,
        {"rb2610": 0.1},
        {
            "total_asset": 100_000,
            "positions": [{"symbol": "rb2610", "volume": 2, "direction": "多头"}],
            "extra": {"positions_known": True},
        },
        quantities={"rb2610": 3},
        signal=True,
    )
    response = client.get("/account/1/rebalance_plan")
    assert response.status_code == 200, response.text
    plan = response.json()
    assert plan["off_symbol_count"] == 1
    assert plan["rows"][0]["current_weight"] is None
    assert plan["rows"][0]["target_quantity"] == 3
    native.assert_not_awaited()
