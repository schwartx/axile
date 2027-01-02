"""Validate native artifacts and tag wheels for the build host."""

from __future__ import annotations

import os
import runpy
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from packaging.tags import sys_tags


def verify_native_extension(extension: Path) -> tuple[str, bool]:
    """Load the staged extension in isolation and reject incompatible native APIs."""
    if not extension.is_file():
        raise RuntimeError(f"Required native extension missing: {extension}; run scripts/build_native_analysis.py")
    probe = """
import importlib.util
import sys
from pathlib import Path
name = Path(sys.argv[1]).name.split('.')[0]
spec = importlib.util.spec_from_file_location(name, sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
def verify_trading(module):
    if not all(callable(getattr(module, entry, None)) for entry in ('plugin_adapter', 'plugin_paths', 'Quota', 'dispatch', 'start_account_storage', 'mark_contracts', 'settle_follow', 'StandaloneReports', 'ReplayCapture', 'InstrumentRules')):
        raise RuntimeError('Missing trading functions')
    if not module.futures_close_presets(True) or not module.futures_close_presets(False):
        raise RuntimeError('Missing futures close presets')
    if not all(callable(getattr(module.StandaloneReports, method, None)) for method in ('bind_replay', 'initial_execution', 'on_order', 'on_trade')):
        raise RuntimeError('Missing account report handlers')
    if not all(callable(getattr(module, name, None)) for name in ('futures_scope', 'market_data_error', 'ctp_market_data_error')):
        raise RuntimeError('Missing account operations')
    if hasattr(module, 'Risk') or not callable(module.Quota.dispatch):
        raise RuntimeError('Incompatible account quota API')
    if any(hasattr(module, name) for name in ('Leg', 'Executor', 'prepare_execution', 'AccountLedger', 'preview_weights')):
        raise RuntimeError('Unexpected standalone execution API')
    # This isolated probe loads only the extension. Supply the clock normally bound by the Python package.
    module._bind(lambda: 1_000_000, None, {})
    basis = module.AccountAssets(available_cash=1, total_asset=1, market_value=0, currency="USD", update_time="1970-01-01T00:00:00Z", source="live")
    if not module.StandaloneReports().on_assets(basis, None):
        raise RuntimeError('Incompatible account synchronization')
    wallet = module.StandaloneReports()
    wallet.wallet_snapshot(({}, "USD", {}, {"USD": 1}, None, set()), (1, 1, ("1970-01-01T00:00:00Z", 0), None, None), [], wallet.revision, (None, False))
    if not wallet.basis_current:
        raise RuntimeError('Incompatible account ledger')
    valuation, session = module.mark_contracts({"wallet": 1, "legs": {}}, {}, False)
    if valuation["equity"] != 1 or session.settle({}, {})["equity"] != 1:
        raise RuntimeError('Incompatible contract simulation API')
verify_trading(module._trading)
if not callable(module.StrategyAccount.size_weights):
    raise RuntimeError('Missing account target sizing')
if getattr(module, 'ANALYSIS_FACT_SCHEMA', None) != 42:
    raise RuntimeError('Native extension requires analysis fact schema 42')
if getattr(module, 'PUBLIC_HEAD', None) != '0064':
    raise RuntimeError('Native extension requires public migration head 0064')
if getattr(module, 'EXECUTION_REPLAY_SCHEMA', None) != 2 or not hasattr(module.ExecutionReplayWriter, 'append_bytes'):
    raise RuntimeError('Native extension requires execution replay schema 2')
if getattr(module, 'TRANSFER_PACKAGE_VERSION', None) != 1:
    raise RuntimeError('Native extension requires transfer package API 1')
required = (
    'AccountWorker', 'broker_manifests', 'AccountClock', 'Store', 'cash_flow_operation', 'close_database', 'journal', 'activity_symbols', 'execution_records',
    'execution_record_detail', 'asset_snapshots',
    'analysis_query', 'analysis_save_quotes', 'analysis_update', 'account_returns', 'latest_execution_event', 'latest_cash_flow_change', 'last_execution', 'account_directory',
    'analysis_commit_confirmed',
    'persist_execution_state', 'freeze_execution_input', 'freeze_execution_after_assets',
    'queue_next_retry', 'queue_enqueue', 'queue_recover', 'queue_claim', 'queue_fail', 'queue_release',
    'migration_current', 'migration_check', 'migration_upgrade', 'migration_downgrade',
    'execution_notification_context',
    'list_execution_events_json', 'list_execution_artifacts_json',
    'account_public', 'cash_flow_operation', 'account_archive', 'execution_read', 'supplement_create_group',
    'resident_accounts', 'notifications_get_system_json',
    'AccountControlOverride', 'EffectiveAccountControlPolicy',
    'notifications_pending', 'execution_accepted', 'execution_started', 'execution_receipts', 'execution_cancel_requested', 'execution_receipt', 'control_monitor_recover', 'resolve_control_policy',
    'TraceSite',
    'ExecutionReplayWriter', 'ReplayReadOwner', 'ReplayIndex', 'execution_replay_rebuild',
    'Server', 'trace_collect', 'AccountSupervisor', 'RpcError', 'recover_interrupted',
    'catalog_products', 'tq_to_axile',
    'scan_algorithm_directory', 'transfer_data', 'account_target_view', 'project_target_view',
)
missing = [name for name in required if not callable(getattr(module, name, None))]
if missing:
    raise RuntimeError(f'Native extension missing required entrypoints: {missing}')
print(*module.trace_build())
"""
    try:
        result = subprocess.run(
            [sys.executable, "-I", "-c", probe, str(extension.resolve())],
            check=True,
            capture_output=True,
            text=True,
            timeout=20,
        )
        identity, debug = result.stdout.strip().splitlines()[-1].split()
        return identity, debug == "True"
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f"Native extension is incompatible with this build host/API: {error.stderr}") from error


class NativeAnalysisBuildHook(BuildHookInterface):
    """Require the host-native PyO3 extension."""

    def initialize(self, version: str, build_data: dict[str, Any]) -> None:
        """Include validated native artifacts with the crate's CPython 3.12 stable ABI tag."""
        native_dir = Path(self.root) / "axile" / "shared" / "_native"
        extension = native_dir / ("_core.pyd" if os.name == "nt" else "_core.abi3.so")
        identity, _ = verify_native_extension(extension)
        for folder, name, lib in (
            ("plugins", "single-maker", "single_maker"),
            ("plugins", "twap", "twap"),
            ("adapters", "python", "algorithm_python"),
        ):
            plugin = native_dir / folder / name
            binary = {"win32": f"axile_{lib}.dll", "darwin": f"libaxile_{lib}.dylib"}.get(
                sys.platform, f"libaxile_{lib}.so"
            )
            for file in ("plugin.json", "params.schema.json", binary):
                artifact = plugin / file
                if not artifact.is_file():
                    raise RuntimeError(f"Missing algorithm plugin artifact: {artifact}")
                build_data.setdefault("force_include", {})[str(artifact)] = artifact.relative_to(self.root).as_posix()
        header = Path(self.root) / "sdk/include/axile_plugin.h"
        build_data["force_include"][str(header)] = "axile/sdk/include/axile_plugin.h"
        self._trace_temp = tempfile.TemporaryDirectory(prefix="axile-trace-")
        local = native_dir / "brokers" / "rebalance_signal"
        library = next((p for p in local.glob("*") if p.suffix in {".so", ".dll", ".dylib"}), None)
        if (local / "broker.json").exists() and not library:
            raise ValueError("Missing local broker binary")
        generate = runpy.run_path(str(Path(self.root) / "scripts/trace_maps.py"))["generate"]
        validator = extension.with_name("axile-validate.exe" if sys.platform == "win32" else "axile-validate")
        maps = generate(Path(self._trace_temp.name), identity=identity, local=library, artifacts=(extension, validator))
        build_data.setdefault("shared_data", {}).update(maps)
        build_data.setdefault("force_include", {})[str(extension)] = extension.relative_to(Path(self.root)).as_posix()
        # A local build has not been audited for manylinux/musllinux compliance.
        platform = next(tag.platform for tag in sys_tags() if not tag.platform.startswith(("manylinux", "musllinux")))
        build_data["pure_python"] = False
        build_data["tag"] = f"cp312-abi3-{platform}"

    def finalize(self, version: str, build_data: dict[str, Any], artifact_path: str) -> None:
        """只清理本次构建的临时产物。"""
        self._trace_temp.cleanup()
