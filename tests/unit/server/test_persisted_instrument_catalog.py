import time
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from axile.channels.rebalance_signal import SignalAccountConfig, SignalAssets, SignalQuoteSource
from axile.executor.instrument_catalog import InstrumentCatalog
from axile.executor.instrument_catalog_records import Instrument
from axile.executor.models.unified_price import UnifiedPriceData
from axile.server import instrument_catalog, signal_runner
from axile.server.api.routes import instrument_catalog as catalog_routes
from axile.server.core import db as server_db
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.execution.worker_backend import manager
from tests.conftest import initialize_native_database, native_store_call
from tests.sqlite_oracle import connect


def test_catalog_pages_preserve_complete_products_and_match_contracts(native_database):
    def spec(symbol, product_id, expiry, *, underlying=None):
        return {
            "exchange": "SHFE",
            "symbol": symbol,
            "kind": "OPTION" if underlying else "FUTURE",
            "expiry": expiry,
            "multiplier": 10,
            "tick": 1,
            "product_id": product_id,
            "underlying_instr_id": underlying,
        }

    rows = [spec(f"p{code}2701", f"p{code}", "20990201") for code in "abcdefghij"]
    rows.extend(
        [
            spec("rb2701", "RB", "20990201"),
            spec("rb2702", "rb", "20990101"),
            spec("rb2701-C-3000", "rb_o", "20990115", underlying="SHFE.rb2701"),
            spec("rb2703", None, ""),
        ]
    )
    native_store_call(native_database, "instrument_catalog_save", {"rows": rows, "source": "ctp", "updated_at_us": 1})

    def read(page, search="", products=()):
        return native_store_call(
            native_database,
            "instrument_catalog_list",
            {
                "page": page,
                "search": search,
                "products": products,
            },
        )

    first, second = read(1), read(2)
    assert (first["group_total"], first["total"], len(first["rows"])) == (11, 14, 10)
    assert [(row["product_code"], row["symbol"]) for row in second["rows"]] == [
        ("rb", "rb2702"),
        ("rb", "rb2701-C-3000"),
        ("rb", "rb2701"),
        ("rb", "rb2703"),
    ]
    assert len(read(1, "螺纹钢", ("rb",))["rows"]) == 4
    assert [row["symbol"] for row in read(1, "SHFE.rb2702")["rows"]] == ["rb2702"]


def test_download_search_and_delete_saved_specs(native_database, monkeypatch):
    catalog = InstrumentCatalog()
    worker = SimpleNamespace(instrument_catalog=catalog, query_ctp_account=AsyncMock())
    for module in (instrument_catalog, catalog_routes):
        monkeypatch.setattr(module, "get_worker_backend_manager", lambda: worker)
    monkeypatch.setattr(instrument_catalog, "database_path", lambda: str(native_database))
    monkeypatch.setattr(server_db, "database_path", lambda: str(native_database))
    accounts = {
        1: SimpleNamespace(trade_channel="ctp", archived_at=None),
        2: SimpleNamespace(
            trade_channel="tq",
            archived_at=None,
            account_config={"tq_username": "fixture", "tq_password": "fixture-password"},
        ),
        3: SimpleNamespace(trade_channel="tq", archived_at="2026-12-01"),
        4: SimpleNamespace(trade_channel="tq", archived_at=None, account_config={}),
    }
    monkeypatch.setattr(
        catalog_routes,
        "get_account_snapshot",
        AsyncMock(side_effect=accounts.get),
    )
    monkeypatch.setattr(catalog_routes, "ensure_account_current", Mock())
    instrument_catalog.restore_signal_specs()
    row = Instrument("SHFE", "rb2701", "FUTURE", 10, 1, "20990101", {"ProductID": "rb"})
    tq = Mock(return_value=[Instrument("SHFE", "rb2701", "FUTURE", 20, 1, "20990101", {"ProductID": "rb"})])
    monkeypatch.setattr(catalog_routes, "fetch_tq_specs", tq)
    app = FastAPI()
    app.include_router(catalog_routes.router)
    client = TestClient(app)
    base = "/instrument-catalog"

    assert {"code": "rb", "name": "螺纹钢"} in client.get(f"{base}/products").json()
    missing = {"data": [], "download_product": {"code": "rb", "name": "螺纹钢"}}
    assert client.get(f"{base}/search", params={"prefix": "rb"}).json() == missing
    worker.query_ctp_account.assert_not_awaited()
    worker.query_ctp_account.side_effect = AccountConnectionUnavailable("未连接")
    request = {"source": "ctp", "account_id": 1, "products": ["RB"]}
    assert client.post(f"{base}/download", json=request).status_code == 409
    worker.query_ctp_account.side_effect = None
    worker.query_ctp_account.return_value = {"rows": [row.wire()]}
    assert client.post(f"{base}/download", json=request).json()["added"] == 1
    assert worker.query_ctp_account.await_args.args[1:] == ("query_product_instruments", ["SHFE.rb"])
    assert client.get(f"{base}/search", params={"prefix": "RB"}).json() == {
        "data": [{"symbol": "rb2701", "exchange": "SHFE"}],
        "download_product": None,
    }

    tq_request = {"source": "tq", "products": ["rb", "ag"]}
    assert client.post(f"{base}/download", json=tq_request).status_code == 422
    for account_id in (1, 3, 4, 99):
        assert client.post(f"{base}/download", json={**tq_request, "account_id": account_id}).status_code == 422
    assert (
        client.post(f"{base}/download", json={**tq_request, "account_id": 2, "tq_password": "from browser"}).status_code
        == 422
    )
    tq.assert_not_called()

    result = client.post(f"{base}/download", json={**tq_request, "account_id": 2})
    assert result.status_code == 200, result.text
    assert result.json() == {"added": 0, "updated": 0, "kept": 1, "missing": ["ag"]}
    config = tq.call_args.args[0]
    assert (config.username, config.password) == ("fixture", "fixture-password")
    assert tq.call_args.args[1] == ["SHFE.rb", "SHFE.ag"]
    assert worker.query_ctp_account.await_count == 2
    assert catalog.cached_signal_specs(row.key).multiplier == 10
    for search in ("螺纹钢", "RB", "SHFE.rb2701"):
        page = client.get(f"{base}/entries", params={"search": search, "page": 3}).json()
        assert (page["page"], page["total"], page["rows"][0]["source"]) == (1, 1, "ctp")
    catalog.register("connected", lambda _symbols, _timeout: [row], channel="ctp")
    assert catalog.ensure([row.key], require_specs=True) == {row.key: row}
    assert client.delete(f"{base}/entries/SHFE/rb2701").json() == {"deleted": True}
    assert catalog.cached(row.key) == row
    assert catalog.cached_signal_specs(row.key) is None
    assert client.get(f"{base}/entries").json()["total"] == 0
    assert client.get(f"{base}/search", params={"prefix": "rb"}).json() == missing


def test_ctp_specs_survive_restart_for_signals_and_search(native_database, monkeypatch):
    # Reproduce a database created by the previous 0037 build.
    with connect(native_database) as db:
        db.execute("DROP TABLE instrument_catalog")
    initialize_native_database(native_database)

    backend = SimpleNamespace(instrument_catalog=InstrumentCatalog())
    monkeypatch.setattr(instrument_catalog, "database_path", lambda: str(native_database))
    monkeypatch.setattr(instrument_catalog, "get_worker_backend_manager", lambda: backend)
    monkeypatch.setattr(catalog_routes, "get_worker_backend_manager", lambda: backend)
    monkeypatch.setattr(manager, "get_worker_backend_manager", lambda: backend)
    instrument_catalog.restore_signal_specs()
    catalog = backend.instrument_catalog

    first = Instrument("DCE", "m2701", "FUTURE", 10, 1, "20990101", {"ProductID": "m"})
    option = Instrument(
        "DCE",
        "m2701-C-3000",
        "OPTION",
        10,
        0.5,
        "20990101",
        {"ProductID": "m_o", "UnderlyingInstrID": "m2701", "StrikePrice": 3000},
    )

    def query(symbols, _timeout):
        return [option] if symbols is None else [first]

    catalog.register("connected", query, channel="ctp")
    assert catalog.ensure([first.key], require_specs=True) == {first.key: first}
    refresh = catalog.refresh()
    deadline = time.monotonic() + 4
    while (task := catalog.task(refresh["task_id"])) and task["status"] == "running" and time.monotonic() < deadline:
        time.sleep(0.01)
    assert task and task["status"] == "succeeded", task
    assert catalog.cached(first.key) is None
    assert catalog.cached_signal_specs(first.key) == first

    with connect(native_database) as db:
        assert db.execute(
            "SELECT symbol,product_id,underlying_instr_id,source FROM instrument_catalog ORDER BY symbol"
        ).fetchall() == [("m2701", "m", None, "ctp"), ("m2701-C-3000", "m_o", "m2701", "ctp")]
        assert "extra" not in {row[1] for row in db.execute("PRAGMA table_info(instrument_catalog)")}
        db.execute("UPDATE instrument_catalog SET expiry='20000101' WHERE kind='OPTION'")

    catalog.close()
    backend.instrument_catalog = InstrumentCatalog()
    instrument_catalog.restore_signal_specs()
    assert backend.instrument_catalog.cached(first.key) is None
    assert backend.instrument_catalog.cached_signal_specs(option.key) is None
    app = FastAPI()
    app.include_router(catalog_routes.router)
    assert TestClient(app).get("/instrument-catalog/search", params={"prefix": "m"}).json() == {
        "data": [{"symbol": "m2701", "exchange": "DCE"}],
        "download_product": None,
    }

    pytest.importorskip("openctp_ctp")
    source = SignalQuoteSource(kind="ctp", md_front="tcp://quotes.example.test:15000")
    quote = UnifiedPriceData(
        symbol=first.symbol,
        last_price=3000,
        bids=[],
        asks=[],
        volume=1,
        timestamp=1795417200000,
        update_time="2026-11-23T15:00:00+08:00",
        extra={"exchange_id": "DCE"},
    )
    monkeypatch.setattr(signal_runner, "read_configured_market_data", lambda *_args, **_kwargs: {first.symbol: quote})
    config = SignalAccountConfig(
        quote_source=source, manual_assets=SignalAssets(total_asset=90_000, available_cash=90_000, currency="CNY")
    )
    code = """\
def calculate_portfolio(context):
    quote = context.get_quote('m2701')
    notional = quote.last_price * quote.extra['volume_multiple']
    return {'mode': 'quantity', 'targets': {'m2701': int(context.account.total_asset / notional)}}
"""
    result = signal_runner.run_signal(config, {"account_id": 8, "name": "2w", "market": "期货"}, code, 5)
    assert result.target_quantities() == {"m2701": 3}
