"""在隔离环境核验实际安装的发行包、原生迁移和内嵌页面。"""

from __future__ import annotations

import json
import os
import re
import tempfile
import tomllib
from importlib.metadata import version
from pathlib import Path, PurePath


def runtime_config(runtime: PurePath) -> str:
    """使用 TOML 兼容的转义保留 Windows 路径。"""
    database_uri = f"sqlite+aiosqlite:///{(runtime / 'axile.db').as_posix()}"
    return (
        f"sqlalchemy_database_uri = {json.dumps(database_uri)}\n"
        f"app_log_dir = {json.dumps(str(runtime / 'logs'))}\n"
        'environment = "local"\n'
    )


def main() -> None:
    """断言 wheel 内容和运行能力与构建源码一致。"""
    import axile
    from axile.server._native import _core, _trading

    repository = Path(__file__).resolve().parents[1]
    expected = tomllib.loads((repository / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    package = Path(axile.__file__).resolve().parent
    assert not package.is_relative_to(repository), f"必须从隔离环境导入 wheel: {package}"
    assert version("axile") == expected
    ledger = _trading.AccountLedger()
    header = (1000, 900, None, "USD", ("", 0), "live", ("", "", "", None, None, [], None, {}, None, True))
    assert ledger.install_assets((header, []), False, (None, None), None, (None, "day", {}, 0))
    key = ("A", "1")
    assert ledger.submit(key, 2)
    extra = ("", None, "", "", "", None, False, "", "", "")
    assert ledger.report((key, ("BUY", "LIMIT", 2, 100, "已撤销", 1, 100, "", ""), extra), None, False, "")[0]
    trade = (
        ("A", "", "EX", "1"),
        ("1", "", 1, 100, 100),
        ("", None, "BUY", "OPEN", "", None, "", None, "", "", "", ""),
    )
    assert ledger.record_trade(trade, (True, "OPEN"), 10, False, False)[0]
    assert ledger.position_quantities("A")[0] == 1
    quote = (10, (102, 1, None), False, True, True)
    assert ledger.estimate_ctp(ledger.revision, "day", 1, {"A": quote})[0][0] == 1020
    wallet = _trading.AccountLedger()
    funds = (1000, 900, ("", 0), "", None)
    detail = (("A", False, -2, 100, "USDC"), 0, None, -200, "{}")
    indices = {
        asset: (asset, rate, None, None, None, "fixture", "", None) for asset, rate in (("USDT", 1), ("USDC", 1.25))
    }
    assert wallet.wallet_snapshot(({}, True, indices, 1), funds, [detail], wallet.revision, ("run", False))
    assert wallet.execution_position("A", "run")[0] == -2
    wallet.wallet_mark("A", 96, 1, 1, 1)
    assert wallet.estimate_wallet(1, 1)[0][0] == 1010
    wallet.open_control("local", (None, "sim"), "algorithm", _core.AccountControlPolicy(timezone="UTC"), {}, [], [], 0)
    wallet.start_engine(
        "run", None, (False, False, False, False), 1, ([("A", 0.0)], [], set(), set(), set(), []), "local"
    )
    commands, _, _, _, _ = wallet.advance("run", 0.0, 0)
    assert commands[0].kind == "plan" and commands[0].candidates[0][0] == "A"
    assert callable(_trading.settle_follow) and callable(_trading.mark_contracts)
    assert callable(_core.ExecutionReplayWriter.append_bytes)
    assert callable(_core.transfer_data)
    assert _core.TRANSFER_PACKAGE_VERSION == 1
    assert _core.PUBLIC_HEAD == "0046"
    assert _core.ANALYSIS_FACT_SCHEMA == 42
    assert _core.EXECUTION_REPLAY_SCHEMA == 2
    assert callable(_core.instrument_specs_load)
    assert callable(_core.instrument_specs_save)
    assert callable(_core.execution_replay_rebuild)
    assert callable(_core.ReplayIndex)
    static = package / "server" / "_static"
    assert (static / "index.html").is_file()
    assert list(static.rglob("*.wasm")), "wheel 缺少回放 WASM"
    assert (static / "editor-sw.js").is_file(), "wheel 缺少离线编辑器入口"

    with tempfile.TemporaryDirectory(prefix="axile-release-verify-") as directory:
        runtime = Path(directory)
        database = str(runtime / "axile.db")
        config = runtime / "config.toml"
        config.write_text(runtime_config(runtime), encoding="utf-8")
        os.environ["AXILE_CONFIG_TOML"] = str(config)
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0046"
        _core.migration_downgrade(database, '{"public":"0033"}')
        _core.migration_upgrade(database, "{}")
        assert _core.migration_current(database, "{}")["public"] == "0046"

        from fastapi.testclient import TestClient

        from axile.server.app import _app

        with TestClient(_app, raise_server_exceptions=True) as client:
            response = client.get("/")
            assert response.status_code == 200
            resources = re.findall(r'(?:src|href)="(/[^"#]+)"', response.text)
            assert resources, "页面未引用内嵌资源"
            for resource in resources:
                assert client.get(resource).status_code == 200, resource
            worker = client.get("/editor-sw.js")
            assert worker.status_code == 200
            assert "javascript" in worker.headers["content-type"]
        _core.close_database(database)
    print(f"Verified axile=={expected}: {package}; native schemas, migrations, UI and WASM")


if __name__ == "__main__":
    main()
