import time
from types import SimpleNamespace

import pytest

from axile.channels.rebalance_signal import SignalAccountConfig, SignalAssets, SignalQuoteSource
from axile.executor.instrument_catalog import InstrumentCatalog
from axile.executor.instrument_catalog_records import Instrument
from axile.executor.models.unified_price import UnifiedPriceData
from axile.server import instrument_catalog, signal_runner
from axile.server.execution.worker_backend import manager
from tests.conftest import initialize_native_database
from tests.sqlite_oracle import connect


def test_ctp_specs_survive_restart_and_only_restore_for_signals(native_database, monkeypatch):
    # Reproduce a database created by the previous 0037 build.
    with connect(native_database) as db:
        db.execute("DROP TABLE instrument_catalog")
    initialize_native_database(native_database)

    backend = SimpleNamespace(instrument_catalog=InstrumentCatalog())
    monkeypatch.setattr(instrument_catalog, "database_path", lambda: str(native_database))
    monkeypatch.setattr(instrument_catalog, "get_worker_backend_manager", lambda: backend)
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
