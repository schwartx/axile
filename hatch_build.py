"""Validate native artifacts and tag wheels for the build host."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path
from typing import Any

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from packaging.tags import sys_tags


def verify_native_extension(extension: Path) -> None:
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
    if not all(callable(getattr(module, entry, None)) for entry in ('Risk', 'Executor', 'Leg', 'Quota', 'dispatch', 'start_account_storage', 'mark_contracts', 'settle_follow', 'AccountLedger', 'ReplayCapture', 'prepare_execution', 'product_deadlines', 'volume_bounds')):
        raise RuntimeError('Missing trading functions')
    if not module.futures_close_presets(True) or not module.futures_close_presets(False):
        raise RuntimeError('Missing futures close presets')
    if not all(callable(getattr(module.AccountLedger, method, None)) for method in ('bind_replay', 'initial_execution')):
        raise RuntimeError('Missing account ledger')
    if not all(callable(getattr(module, name, None)) for name in ('OrderSweep','preview_weights','clear_targets','closed_result','stage_execution','futures_scope')):
        raise RuntimeError('Missing account operations')
    if not all(callable(getattr(module.Risk, method, None)) for method in ('open_control', 'open_message', 'control_snapshot', 'flush_control',
            'wait_control', 'close_control', 'interrupt', 'control_fields', 'control_mirror', 'confirm', 'finish')):
        raise RuntimeError('Missing account risk control')
    if not all(callable(getattr(module.Executor, method, None)) for method in ('advance', 'respond', 'strategy_position', 'execution_result')):
        raise RuntimeError('Missing execution engine')
    if not all(callable(getattr(module.MarketFeed, method, None)) for method in ('quote', 'watch', 'request', 'close')):
        raise RuntimeError('Missing execution market feed')
    basis = module.AccountAssets(available_cash=1, total_asset=1, market_value=0, currency="USD", update_time="1970-01-01T00:00:00Z", source="live")
    if not module.AccountLedger().install_assets(basis, None, (None, None), None, None):
        raise RuntimeError('Incompatible account synchronization')
    wallet = module.AccountLedger()
    wallet.wallet_snapshot(({}, "USD", {}, {"USD": 1}, None, set()), (1, 1, ("", 0), "", None), [], wallet.revision, (None, False))
    if wallet.estimate_wallet(0, 1)[0][0] != 1:
        raise RuntimeError('Incompatible account ledger')
    valuation, session = module.mark_contracts({"wallet": 1, "legs": {}}, {}, False)
    if valuation["equity"] != 1 or session.settle({}, {})["equity"] != 1:
        raise RuntimeError('Incompatible contract simulation API')
verify_trading(module._trading)
if getattr(module, 'ANALYSIS_FACT_SCHEMA', None) != 42:
    raise RuntimeError('Native extension requires analysis fact schema 42')
if getattr(module, 'PUBLIC_HEAD', None) != '0053':
    raise RuntimeError('Native extension requires public migration head 0053')
if getattr(module, 'EXECUTION_REPLAY_SCHEMA', None) != 2 or not hasattr(module.ExecutionReplayWriter, 'append_bytes'):
    raise RuntimeError('Native extension requires execution replay schema 2')
if getattr(module, 'TRANSFER_PACKAGE_VERSION', None) != 1:
    raise RuntimeError('Native extension requires transfer package API 1')
required = (
    'AccountRuntime', 'AccountClock', 'Store', 'cash_flow_operation', 'close_database', 'journal', 'activity_symbols', 'execution_records',
    'execution_record_detail', 'asset_snapshots',
    'account_performance', 'analysis_query', 'analysis_save_quotes', 'analysis_update', 'account_returns', 'latest_execution_event', 'latest_cash_flow_change', 'last_execution', 'account_directory',
    'analysis_commit_confirmed',
    'persist_execution_state', 'freeze_execution_input', 'freeze_execution_after_assets',
    'watch_database', 'queue_next_retry', 'queue_enqueue', 'queue_recover', 'queue_claim', 'queue_fail', 'queue_release',
    'migration_current', 'migration_check', 'migration_upgrade', 'migration_downgrade',
    'execution_notification_context', 'execution_result_view',
    'list_execution_events_json', 'list_execution_artifacts_json',
    'account_public', 'cash_flow_operation', 'account_archive', 'execution_read', 'supplement_create_group',
    'resident_accounts', 'notifications_get_system_json',
    'AccountControlOverride', 'EffectiveAccountControlPolicy',
    'notifications_pending', 'execution_accepted', 'execution_started', 'execution_receipts', 'execution_cancel_requested', 'execution_receipt', 'control_monitor_recover', 'resolve_control_policy',
    'logging_start', 'logging_emit', 'logging_stats', 'logging_close',
    'logging_console', 'logging_archive', 'logging_span', 'logging_scope',
    'logging_invalid', 'logging_console_failed', 'logging_archive_failed',
    'ExecutionReplayWriter', 'ReplayReadOwner', 'ReplayIndex', 'execution_replay_rebuild',
    'AccountSupervisor', 'RpcError', 'recover_interrupted',
    'InstrumentCatalog',
    'scan_algorithm_directory', 'transfer_data', 'EvidenceZip', 'account_target_view', 'project_target_view',
)
missing = [name for name in required if not callable(getattr(module, name, None))]
if missing:
    raise RuntimeError(f'Native extension missing required entrypoints: {missing}')
"""
    try:
        subprocess.run(
            [sys.executable, "-I", "-c", probe, str(extension.resolve())],
            check=True,
            capture_output=True,
            text=True,
            timeout=20,
        )
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f"Native extension is incompatible with this build host/API: {error.stderr}") from error


class NativeAnalysisBuildHook(BuildHookInterface):
    """Require the host-native PyO3 extension."""

    def initialize(self, version: str, build_data: dict[str, Any]) -> None:
        """Include validated native artifacts with the crate's CPython 3.12 stable ABI tag."""
        native_dir = Path(self.root) / "axile" / "shared" / "_native"
        extension = native_dir / ("_core.pyd" if os.name == "nt" else "_core.abi3.so")
        verify_native_extension(extension)
        build_data.setdefault("force_include", {})[str(extension)] = extension.relative_to(Path(self.root)).as_posix()
        # A local build has not been audited for manylinux/musllinux compliance.
        platform = next(tag.platform for tag in sys_tags() if not tag.platform.startswith(("manylinux", "musllinux")))
        build_data["pure_python"] = False
        build_data["tag"] = f"cp312-abi3-{platform}"
