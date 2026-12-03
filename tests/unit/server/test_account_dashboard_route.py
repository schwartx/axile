"""仪表盘一次读取原生快照后组合渠道估值与实时进度。"""

from unittest.mock import AsyncMock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.server.api.deps import get_scheduler
from axile.server.api.routes import account_crud
from axile.server.target_sizing import resolve_account_target, resolve_signal_target
from tests.unit.server.test_account_control_routes import _build_account


class _Scheduler:
    def get_job(self, _id):
        return None


def _client(monkeypatch, assets, *, target=None, quantities=None, target_mode="weight"):
    snapshot = (
        {
            "id": 1,
            "account_id": 1,
            "portfolio_id": 7,
            "raw_weights": target,
            "normalized_weights": target,
            "target_mode": target_mode,
            "execution_id": "frozen",
            "source": "execution",
            "calculated_at": "2026-08-26T21:35:10",
        }
        if target is not None
        else None
    )
    evidence = {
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
        }
        if snapshot is not None
        else {},
    }
    account = to_payload(_build_account(), mode="json") | {"connection": {"status": "uninitialized"}}
    context = {
        "accounts": [account],
        "inputs": {
            "1": {
                "observation": {"assets": assets, "created_at": "2026-08-26T21:35:11"} if assets is not None else None,
                "latest": {"display_status": "SUCCEEDED", "is_success": 1, "created_at": "2026-08-26T21:35:11"},
                "performance": {
                    "snapshot_id": None,
                    "status": "empty",
                    "computed_at": None,
                    "observed_at": None,
                    "account_equity": None,
                    "account_daily_return": None,
                    "points": [],
                },
                "target": resolve_account_target(evidence, get_channel(account["trade_channel"]).canonicalize_symbol),
                "portfolio_id": 7,
            }
        },
    }
    operation = AsyncMock(return_value=context)
    monkeypatch.setattr(account_crud, "native_operation", operation)
    app = FastAPI()
    app.include_router(account_crud.router, prefix="/account")
    app.dependency_overrides[get_scheduler] = _Scheduler
    return TestClient(app), operation


def test_dashboard_counts_off_symbols_zero_when_lots_already_match(monkeypatch):
    equity = 992_670.6124999999
    positions = [
        {
            "symbol": "c2611",
            "volume": 1.0,
            "market_value": 22800.0,
            "direction": "多头",
            "extra": {"net_position": 1.0},
        },
        {
            "symbol": "rb2610",
            "volume": 4.0,
            "market_value": 123100.0,
            "direction": "多头",
            "extra": {"net_position": 4.0},
        },
        {
            "symbol": "TA701",
            "volume": 2.0,
            "market_value": 55000.0,
            "direction": "空头",
            "extra": {"net_position": -2.0},
        },
        {
            "symbol": "m2701",
            "volume": 1.0,
            "market_value": 32960.0,
            "direction": "空头",
            "extra": {"net_position": -1.0},
        },
    ]
    client, operation = _client(
        monkeypatch,
        {"total_asset": equity, "positions": positions},
        target={"TA2701": -0.08, "c2611": 0.03, "m2701": -0.06, "rb2610": 0.13},
        quantities={"TA2701": -2, "c2611": 1, "m2701": -1, "rb2610": 4},
    )
    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    item = response.json()["data"][0]
    assert item["off_symbol_count"] == 0
    assert item["holdings_count"] == 4
    assert item["positions"] == [{key: value for key, value in row.items() if key != "extra"} for row in positions]
    assert item["total_asset"] == equity
    assert item["last_output_status"] == "SUCCEEDED"
    operation.assert_awaited_once_with(
        "account_dashboard_context",
        {
            "live_sessions": account_crud.public_session_views(),
            "archived": False,
            "include_archived": False,
        },
        account_crud.canonical_target_symbols,
    )


@pytest.mark.parametrize("long_leverage, short_leverage", [(3.5, 2), (0, 0), (None, None)])
def test_dashboard_includes_configured_leverages(monkeypatch, long_leverage, short_leverage):
    client, operation = _client(monkeypatch, None)
    operation.return_value["accounts"][0].update(long_leverage=long_leverage, short_leverage=short_leverage)
    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    item = response.json()["data"][0]
    assert item["long_leverage"] == long_leverage
    assert item["short_leverage"] == short_leverage


@pytest.mark.parametrize(
    "assets",
    [
        None,
        {"total_asset": 0, "available_cash": 0, "positions": []},
        {
            "total_asset": 1000,
            "available_cash": 724.25,
            "positions": [{"symbol": str(i), "volume": 1, "market_value": -i} for i in range(1, 15)],
        },
    ],
)
def test_dashboard_empty_zero_and_top_twelve(monkeypatch, assets):
    client, _ = _client(monkeypatch, assets)
    monkeypatch.setattr(
        account_crud.live_hub,
        "progress_for",
        lambda _: {
            "status": "running",
            "execution_id": "live",
            "kind": "rebalance",
            "phase": "submitting",
        },
    )
    monkeypatch.setattr(account_crud, "get_running_execution_id", lambda _: "registry")
    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    item = response.json()["data"][0]
    assert item["off_symbol_count"] is None
    assert item["running_execution_id"] == "live" and item["running_phase"] == "submitting"
    assert item["currency"] == "CNY" and item["performance"]["status"] == "empty"
    assert item["holdings_count"] == (None if assets is None else 14 if assets["positions"] else 0)
    assert item["position_weights"] == (list(range(14, 2, -1)) if assets and assets["positions"] else [])
    assert (item["asset_observed_at"] is None) == (assets is None)
    assert item["available_cash"] == (assets or {}).get("available_cash")
    assert "assets" not in item and "target_weights" not in item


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
def test_dashboard_distinguishes_unknown_positions_from_flat(
    monkeypatch, target, assets, known, available, target_mode
):
    client, _ = _client(
        monkeypatch,
        assets,
        target=target,
        quantities={symbol: 1 for symbol in target} if available else None,
        target_mode=target_mode,
    )
    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    item = response.json()["data"][0]
    assert item["holdings_count"] == (0 if known else None)
    assert item["positions"] == ([] if known else None)
    assert item["off_symbol_count"] == (len(target) if known and available else None)
    assert item["position_weights"] == []
    assert item["asset_observed_at"] == "2026-08-26T21:35:11"


def test_quantity_dashboard_uses_frozen_rounded_quantity(monkeypatch):
    client, _ = _client(
        monkeypatch,
        {"positions": [{"symbol": "XAUUSD", "volume": 0.02, "direction": "多头"}]},
        target={"XAUUSD": 0.015},
        quantities={"XAUUSD": 0.02},
        target_mode="quantity",
    )
    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    assert response.json()["data"][0]["off_symbol_count"] == 0


@pytest.mark.parametrize(
    ("mode", "quantities", "positions_known", "expected", "pending"),
    [
        ("weight", {"rb2610": 2}, True, 0, None),
        ("weight", {"rb2610": 3}, True, 1, None),
        ("quantity", None, True, 0, None),
        ("weight", None, True, None, "target"),
        ("weight", {"rb2610": 2}, False, None, "positions"),
    ],
)
def test_signal_dashboard_reconciles_saved_quantities_without_market_value(
    monkeypatch, mode, quantities, positions_known, expected, pending
):
    client, operation = _client(
        monkeypatch,
        {
            "total_asset": 100_000,
            "positions": [{"symbol": "rb2610", "volume": 2, "direction": "多头"}],
            "extra": {"positions_known": positions_known},
        },
        target={"rb2610": 2 if mode == "quantity" else 0.1},
        target_mode=mode,
    )
    context = operation.return_value
    context["accounts"][0]["trade_channel"] = account_crud.SIGNAL_CHANNEL
    stored = context["inputs"]["1"]
    stored["latest"] = None
    target = {"rb2610": 2 if mode == "quantity" else 0.1}
    stored["target"] = resolve_signal_target(
        {
            "account_id": 1,
            "raw_weights": target,
            "normalized_weights": target,
            "target_mode": mode,
            "calculated_at": "2026-08-26T21:35:10",
            "source": "signal",
            "signal_quantities": quantities,
        }
    )

    response = client.get("/account/dashboard")
    assert response.status_code == 200, response.text
    item = response.json()["data"][0]
    assert item["position_weights"] == []
    assert item["positions"] == ([{"symbol": "rb2610", "volume": 2, "direction": "多头"}] if positions_known else None)
    assert item["off_symbol_count"] == expected
    assert item["signal_reconciliation_pending"] == pending
