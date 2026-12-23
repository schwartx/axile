"""Compare isolated complete-service HTTP reads and fact writes on frozen fixtures.

Each arm starts the real Axum listener in read-only diagnostic mode. A sibling
process times HTTP transfers and writes to the isolated SQLite copy through the
native execution and ledger APIs. Timings are grouped by transport. The RSS
observer samples the server and its descendants, excluding the writer.

Database preparation and migration are deliberately outside measured windows.
Supply baseline/candidate databases produced from the same JSONL fixture by
``benchmark_business_fact_storage.py``. Timing and RSS use separate workers.
"""

from __future__ import annotations

# The driver and isolated arms share this source-only evidence oracle.
try:
    from benchmark_business_fact_storage import (
        harness_manifest,
        initialize_benchmark_database,
        native_artifact,
        native_target,
        native_terminal,
        source_manifest,
        sqlite_settings,
    )
    from business_facts_contract import business_evidence
except ModuleNotFoundError:
    from scripts.benchmark_business_fact_storage import (
        harness_manifest,
        initialize_benchmark_database,
        native_artifact,
        native_target,
        native_terminal,
        source_manifest,
        sqlite_settings,
    )
    from scripts.business_facts_contract import business_evidence

import argparse
import asyncio
import hashlib
import http.client
import json
import os
import signal
import socket
import sqlite3
import statistics
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from copy import deepcopy
from pathlib import Path
from unittest.mock import patch
from urllib.parse import urlsplit

SAMPLE_SECONDS = 0.005
HEAD_FIELDS = ("id", "execution_id", "created_at", "is_success")


def digest_file(path: Path) -> str:
    """Hash an input without loading it into observer memory."""
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def semantic_hash(value: object) -> str:
    """Preserve null, zero, booleans and collection ordering in comparisons."""
    encoded = json.dumps(
        business_evidence(value), sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":")
    )
    return hashlib.sha256(encoded.encode()).hexdigest()


def source_tree_hash(root: Path) -> str:
    """Freeze application, Rust, SQL, Cargo inputs and packaged native artifacts."""
    return semantic_hash(source_manifest(root))


def source_identity(root: Path) -> dict:
    """Record archive provenance without requiring a Git checkout or Git calls."""
    archive = root / "BASELINE_SOURCE.json"
    if archive.exists():
        return json.loads(archive.read_text())
    return {"kind": "worktree snapshot", "identity": "application source hash recorded separately"}


def fixture_manifest(path: Path) -> dict:
    """Require the deterministic seed manifest and verify its complete byte hash."""
    manifest = json.loads(path.with_suffix(path.suffix + ".manifest.json").read_text())
    if digest_file(path) != manifest["sha256"]:
        raise AssertionError("Frozen fixture differs from its manifest")
    return manifest


def common_semantics(endpoint: str, body: dict, arm: str) -> object:
    """Select matching facts across intentionally different response models."""
    if endpoint == "history":
        return {"count": body["count"], "data": [{key: item[key] for key in HEAD_FIELDS} for item in body["data"]]}
    if endpoint == "detail":
        legacy = arm in {"baseline", "legacy"}
        item = body["data"][0] if legacy else body
        return {
            "head": {key: item[key] for key in HEAD_FIELDS},
            "input": item["raw_input"] if legacy else item["input"],
            "result": item["raw_result"] if legacy else item["result"],
        }
    return body


@contextmanager
def network_guard(port: int | None = None):
    """Allow only the independent client's exact loopback listener."""
    connect = socket.socket.connect
    connect_ex = socket.socket.connect_ex

    def allow_loopback(listener: int):
        nonlocal port
        port = listener

    def check(connection, address):
        if connection.family in (socket.AF_INET, socket.AF_INET6) and (
            port is None or address[:2] != ("127.0.0.1", port)
        ):
            raise AssertionError("Benchmark outbound connection forbidden")

    def guarded(connection, address):
        check(connection, address)
        return connect(connection, address)

    def guarded_ex(connection, address):
        check(connection, address)
        return connect_ex(connection, address)

    with patch.object(socket.socket, "connect", guarded), patch.object(socket.socket, "connect_ex", guarded_ex):
        yield allow_loopback


def imported_sources(root: Path) -> dict[str, str]:
    """Reject editable installs that resolve any Axile module outside this arm."""
    paths = {}
    for name, module in tuple(sys.modules.items()):
        filename = getattr(module, "__file__", None)
        if (name == "axile" or name.startswith("axile.")) and filename:
            imported = Path(filename).absolute()
            resolved = imported.resolve()
            if not imported.is_relative_to(root / "axile") or (
                imported.suffix == ".py" and not resolved.is_relative_to(root / "axile")
            ):
                raise RuntimeError(f"Wrong Axile import source: {name}")
            paths[name] = str(resolved)
    return paths


async def serve(config: dict) -> None:
    """Run the production read routes with background activity disabled."""
    deadline = time.monotonic() + config["timeout"]

    initialize_benchmark_database(Path(config["database"]))
    from axile.main.app import running_server

    root = Path(config["root"]).resolve()
    imported_sources(root)
    artifact = native_artifact(root)
    with closing(sqlite3.connect(config["database"])) as monitor:
        monitor_settings = sqlite_settings(monitor)

    def reject_subprocess(event, _arguments):
        if event == "subprocess.Popen":
            raise AssertionError("Benchmark service may not start child processes")

    sys.addaudithook(reject_subprocess)
    async with running_server(diagnostic=True) as address:
        readiness = Path(config["ready"])
        pending = readiness.with_suffix(".pending")
        pending.write_text(json.dumps({"port": urlsplit(address).port}))
        pending.replace(readiness)
        while not Path(config["stop"]).exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("Service self-watchdog exceeded the worker deadline")
            await asyncio.sleep(0.01)

    paths = imported_sources(root)
    source_evidence = {
        "root": str(root),
        "module_count": len(paths),
        "verified_all_axile_imports": True,
        "key_modules": {name: paths[name] for name in ("axile.main.app", "axile.shared._native._core")},
        "module_paths_sha256": semantic_hash(paths),
        "frozen_source_tree_sha256": config["source_tree_sha256"],
        "native_analysis": "background lifecycle disabled, subprocesses rejected",
        "native_artifact": artifact,
        "sqlite_settings": {
            "monitor_connection": monitor_settings,
            "native_connections": None,
            "native_scope": "connection-local native PRAGMAs are unobserved",
        },
    }
    Path(config["sources"]).write_text(json.dumps(source_evidence, indent=2))


def endpoint_paths(config: dict) -> dict[str, str]:
    """Use each version's real cold-detail route and matching common routes."""
    base = "/api/v1/account"
    history = f"{base}/execute_records/{config['account_id']}"
    detail = (
        f"{history}?record_id={config['record_id']}&limit=1"
        if config.get("response_layout", config["arm"]) in {"baseline", "legacy"}
        else f"{history}/{config['record_id']}"
    )
    return {
        "accounts": f"{base}/{config['account_id']}",
        "history": history + "?limit=20",
        "detail": detail,
    }


def write_payload(template: dict, execution_id: str) -> dict:
    """Give each execution distinct order and fill identities in the account ledger."""
    item = deepcopy(template)
    item["execution_id"] = execution_id
    for symbol in item["raw_result"]["symbol_results"].values():
        for order in symbol["orders"]:
            order["order_id"] = f"{execution_id}-{order['order_id']}"
        for trade in symbol["trades"]:
            trade["order_id"] = f"{execution_id}-{trade['order_id']}"
            trade["trade_id"] = f"{execution_id}-{trade['trade_id']}"
    return item


def request(config: dict, endpoint: str, phase: str, payload: dict | None = None) -> tuple[dict, object]:
    """Time a native operation or an HTTP transfer, excluding HTTP JSON decoding."""
    from axile.shared.native_store import native_operation_sync

    sample = {"endpoint": endpoint, "phase": phase}
    if endpoint == "write":
        started = time.monotonic()
        native_target(payload)
        result = native_terminal(payload)
        ended = time.monotonic()
        body = {"id": result["record_id"], "execution_id": result["execution_id"], "is_success": result["is_success"]}
        sample["transport"] = "native"
    elif endpoint == "last_target":
        started = time.monotonic()
        result = native_operation_sync(
            "execution_read", {"op": "last_target", "account_id": config["account_id"], "target_mode": "weight"}
        )
        ended = time.monotonic()
        body = result["target"]
        sample["transport"] = "native"
    else:
        with closing(http.client.HTTPConnection("127.0.0.1", config["port"], timeout=10)) as connection:
            started = time.monotonic()
            connection.request("GET", endpoint_paths(config)[endpoint])
            response = connection.getresponse()
            data = response.read()
            ended = time.monotonic()
            if response.status != 200:
                raise RuntimeError(f"Benchmark {endpoint} returned HTTP {response.status}")
            sample.update(transport="http", bytes=len(data))
            body = json.loads(data)
    sample.update(start=started, end=ended, seconds=ended - started)
    return sample, body


def run_client(config: dict) -> dict:
    """Drive reads, terminal writes and mixed read/write from a sibling process."""
    from axile.shared.native_store import database_path

    imported_sources(Path(config["root"]).resolve())
    if Path(database_path()).resolve() != Path(config["database"]).resolve():
        raise RuntimeError("Client config points outside its isolated database copy")
    fixture = Path(config["fixture"])
    seed = fixture_manifest(fixture)
    if seed["sha256"] != config["fixture_sha256"]:
        raise AssertionError("Fixture changed before the independent client started")
    with fixture.open() as stream:
        template = json.loads(next(line for line in stream if line.strip()))
    if template["account_id"] != config["account_id"]:
        raise ValueError("Fixture account differs from the requested account")
    samples, semantics, writes = [], {}, []
    initial_count, initial_target = None, None
    for repeat in range(config["repeats"] + 1):
        phase = "cold" if repeat == 0 else "warm"
        for endpoint in ("accounts", "history", "detail", "last_target"):
            sample, body = request(config, endpoint, phase)
            samples.append(sample)
            if endpoint == "history":
                initial_count = body["count"]
                if initial_count != seed["counts"]["executions"]:
                    raise AssertionError("Source database execution count differs from the frozen fixture")
            elif endpoint == "last_target":
                initial_target = body
            digest = semantic_hash(common_semantics(endpoint, body, config.get("response_layout", config["arm"])))
            if endpoint in semantics and semantics[endpoint] != digest:
                raise AssertionError(f"Read changed without writes: {endpoint}")
            semantics[endpoint] = digest
    for index in range(config["writes"]):
        payload = write_payload(template, f"benchmark-service-write-{index}")
        sample, written = request(config, "write", "write", payload)
        if written["execution_id"] != payload["execution_id"] or written["is_success"] != payload["is_success"]:
            raise AssertionError("Terminal writer returned mismatched identity/outcome")
        samples.append(sample)
        writes.append(written)
    with ThreadPoolExecutor(max_workers=3) as executor:
        for index in range(config["mixed"]):
            payload = write_payload(template, f"benchmark-service-mixed-{index}")
            jobs = [
                (endpoint, executor.submit(request, config, endpoint, "mixed", body))
                for endpoint, body in (("write", payload), ("accounts", None), ("detail", None))
            ]
            for endpoint, job in jobs:
                sample, body = job.result()
                samples.append(sample)
                if endpoint == "write":
                    if body["execution_id"] != payload["execution_id"] or body["is_success"] != payload["is_success"]:
                        raise AssertionError("Concurrent terminal writer returned mismatched identity/outcome")
                    writes.append(body)
                elif (
                    endpoint != "write"
                    and semantic_hash(common_semantics(endpoint, body, config.get("response_layout", config["arm"])))
                    != semantics[endpoint]
                ):
                    raise AssertionError(f"Concurrent read changed stable evidence: {endpoint}")
    verified = verify_writes(config, template, writes, initial_count, initial_target)
    imported_sources(Path(config["root"]).resolve())
    return {"samples": samples, "semantics": semantics, "verified_writes": verified}


def verify_writes(config: dict, template: dict, writes: list, initial_count: int, initial_target: object) -> dict:
    """Verify committed native writes through untimed HTTP reads."""
    identities = [row["id"] for row in writes]
    if len(set(identities)) != len(writes):
        raise AssertionError("Distinct source writes reused a terminal record")
    _, history = request(config, "history", "verification")
    if history["count"] != initial_count + len(writes):
        raise AssertionError("Terminal writes did not produce the expected committed count")
    hashes = []
    for written in writes:
        payload = write_payload(template, written["execution_id"])
        expected = semantic_hash({"input": payload["raw_input"], "result": payload["raw_result"]})
        hashes.append(expected)
        _, body = request({**config, "record_id": written["id"]}, "detail", "verification")
        detail = common_semantics("detail", body, config.get("response_layout", config["arm"]))
        if detail["head"]["execution_id"] != written["execution_id"]:
            raise AssertionError("Committed detail points to a different execution")
        if semantic_hash({"input": detail["input"], "result": detail["result"]}) != expected:
            raise AssertionError("Committed source write changed input/result evidence")
    expected_target = template["raw_input"]["curr_target"] if writes and template["is_success"] == 1 else initial_target
    _, target = request(config, "last_target", "verification")
    if semantic_hash(target) != semantic_hash(expected_target):
        raise AssertionError("Committed source writes changed previous-target semantics")
    return {
        "committed_records": len(writes),
        "detail_evidence_sha256": semantic_hash(hashes),
        "last_target_sha256": semantic_hash(target),
    }


def sample_rss(pid: int, stop: threading.Event, samples: list) -> None:
    """Sum live service and descendant RSS in each single sampling iteration."""
    import psutil

    parent = psutil.Process(pid)
    while not stop.is_set():
        try:
            processes = [parent, *parent.children(recursive=True)]
        except psutil.NoSuchProcess:
            break
        values = []
        for process in processes:
            try:
                values.append((process.pid, process.memory_info().rss))
            except psutil.NoSuchProcess:
                pass
        samples.append((time.monotonic(), sum(value for _, value in values), len(values) - 1))
        stop.wait(SAMPLE_SECONDS)


def memory_evidence(samples: list, requests: list) -> dict:
    """Do not add independent child high-water marks or invent unsampled peaks."""
    for request_sample in requests:
        if request_sample["transport"] != "http":
            continue
        window = [rss for when, rss, _ in samples if request_sample["start"] <= when <= request_sample["end"]]
        request_sample["sampled_combined_peak_bytes"] = max(window) if window else None
    return {
        "sampled_combined_process_peak_bytes": max((rss for _, rss, _ in samples), default=None),
        "sampled_max_children": max((children for _, _, children in samples), default=0),
        "sample_count": len(samples),
    }


def kill_group(process: subprocess.Popen) -> None:
    """Clean up only this benchmark's isolated process group."""
    if process.poll() is None:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    process.wait(timeout=5)


def read_json_when_ready(path: Path, process: subprocess.Popen, deadline: float) -> dict:
    """Bound startup waits and fail promptly if the service exits."""
    while time.monotonic() < deadline:
        if path.exists():
            return json.loads(path.read_text())
        if process.poll() is not None:
            raise RuntimeError("HTTP service failed; inspect its isolated server.log")
        time.sleep(0.01)
    raise TimeoutError("HTTP service startup exceeded its hard deadline")


def observe(config: dict, directory: Path, mode: str) -> dict:
    """Run fresh database/service/client processes and an independent RSS observer."""
    directory.mkdir(mode=0o700)
    working = directory / "working.sqlite"
    with (
        closing(sqlite3.connect(Path(config["database"]).as_uri() + "?mode=ro", uri=True)) as source,
        closing(sqlite3.connect(working)) as destination,
    ):
        source.backup(destination)
    working.chmod(0o600)
    config = {
        **config,
        "database": str(working),
        "ready": str(directory / "ready.json"),
        "stop": str(directory / "stop"),
        "sources": str(directory / "sources.json"),
    }
    config_path = directory / "worker.json"
    config_path.write_text(json.dumps(config))
    settings = directory / "config.toml"
    settings.write_text(
        f'sqlalchemy_database_uri = "sqlite+aiosqlite:///{working}"\n'
        f'app_log_dir = {json.dumps(str(directory / "logs"))}\nenvironment = "local"\n'
    )
    environment = {key: value for key, value in os.environ.items() if not key.startswith(("AXILE_", "PYTHONPATH"))}
    environment.update(
        AXILE_CONFIG_TOML=str(settings),
        PYTHONPATH=str(Path(config["root"])),
        PYTHONHASHSEED="0",
        OMP_NUM_THREADS="1",
        OPENBLAS_NUM_THREADS="1",
    )
    command = [sys.executable, str(Path(__file__).resolve())]
    stop, samples, thread = threading.Event(), [], None
    with (directory / "server.log").open("w") as log:
        process = subprocess.Popen(
            [*command, "--server", str(config_path)],
            cwd=directory,
            env=environment,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        started = time.monotonic()
        deadline = started + config["timeout"]
        try:
            if mode == "rss":
                thread = threading.Thread(target=sample_rss, args=(process.pid, stop, samples), daemon=True)
                thread.start()
            config.update(read_json_when_ready(Path(config["ready"]), process, min(started + 20, deadline - 5)))
            startup_seconds = time.monotonic() - started
            config_path.write_text(json.dumps(config))
            result = subprocess.run(
                [*command, "--client", str(config_path)],
                cwd=directory,
                env=environment,
                capture_output=True,
                text=True,
                timeout=max(0.01, deadline - time.monotonic() - 3),
                check=False,
            )
            if result.returncode:
                (directory / "client.log").write_text(result.stderr)
                raise RuntimeError("HTTP workload failed; inspect its isolated client.log")
            measured = json.loads(result.stdout)
            idle_start = time.monotonic()
            stop.wait(min(0.1, max(0, deadline - idle_start - 3)))
            idle_end = time.monotonic()
            Path(config["stop"]).touch()
            process.wait(timeout=max(0.01, deadline - time.monotonic()))
            if process.returncode:
                raise RuntimeError("Service did not shut down cleanly")
        finally:
            kill_group(process)
            stop.set()
            if thread:
                thread.join(timeout=2)
    measured.update(startup_seconds=startup_seconds, sources=json.loads(Path(config["sources"]).read_text()))
    if mode == "rss":
        measured.update(memory_evidence(samples, measured["samples"]))
        idle = [rss for when, rss, _ in samples if idle_start <= when <= idle_end]
        measured["sampled_after_workload_median_bytes"] = statistics.median(idle) if idle else None
        if measured["sampled_max_children"]:
            raise AssertionError("Analysis-disabled service unexpectedly created a descendant process")
    return measured


def aggregate(runs: list[dict]) -> dict:
    """Keep latency samples separate from memory instrumentation and cold reads."""
    result = {}
    for arm in ("baseline", "candidate"):
        items = [run for run in runs if run["arm"] == arm]
        rows = [sample for run in items if run["mode"] == "timing" for sample in run["samples"]]
        grouped = {"http": {}, "native": {}}
        for key in sorted({(row["phase"], row["endpoint"]) for row in rows}):
            selected = [row for row in rows if (row["phase"], row["endpoint"]) == key]
            latencies = sorted(row["seconds"] for row in selected)
            transport = selected[0]["transport"]
            metrics = grouped[transport]["/".join(key)] = {
                "sample_count": len(selected),
                "p50_seconds": statistics.median(latencies),
                "p95_seconds": latencies[max(0, (95 * len(latencies) + 99) // 100 - 1)],
            }
            if transport == "http":
                metrics["response_bytes"] = sorted({row["bytes"] for row in selected})
        result[arm] = {
            **grouped,
            "sampled_combined_process_peak_bytes": max(
                (run["sampled_combined_process_peak_bytes"] for run in items if run["mode"] == "rss"), default=None
            ),
            "rss_sample_count": sum(run.get("sample_count", 0) for run in items),
            "sampled_after_workload_median_bytes": [
                run["sampled_after_workload_median_bytes"] for run in items if run["mode"] == "rss"
            ],
        }
    return result


def compare(args) -> None:
    """Alternate arms over immutable semantic seed copies; never run migrations here."""
    args.output = args.output.resolve()
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    databases = {arm: getattr(args, arm + "_database").resolve() for arm in ("baseline", "candidate")}
    hashes = {arm: digest_file(path) for arm, path in databases.items()}
    harness_hash = digest_file(Path(__file__))
    harness_files = harness_manifest(Path(__file__))
    oracle_path = Path(__file__).with_name("business_facts_contract.py")
    oracle_hash = digest_file(oracle_path)
    roots = {arm: getattr(args, arm).resolve() for arm in ("baseline", "candidate")}
    source_hashes = {arm: source_tree_hash(root) for arm, root in roots.items()}
    source_identities = {arm: source_identity(root) for arm, root in roots.items()}
    seed = fixture_manifest(args.fixture)
    runs = []
    expected = None
    for mode in args.modes:
        for iteration in range(args.runs):
            pair = iteration + getattr(args, "pair_index", 0)
            arms = ("baseline", "candidate") if pair % 2 == 0 else ("candidate", "baseline")
            for arm in arms:
                config = {
                    "arm": arm,
                    "response_layout": getattr(args, arm + "_layout", "typed"),
                    "root": str(roots[arm]),
                    "source_tree_sha256": source_hashes[arm],
                    "database": str(databases[arm]),
                    "fixture": str(args.fixture.resolve()),
                    "fixture_sha256": seed["sha256"],
                    "account_id": args.account_id,
                    "record_id": args.record_id,
                    "repeats": args.repeats,
                    "writes": args.writes,
                    "mixed": args.mixed,
                    "timeout": args.timeout,
                }
                measured = observe(config, args.output / f"{mode}-{iteration}-{arm}", mode)
                semantic_evidence = {**measured["semantics"], "verified_writes": measured["verified_writes"]}
                if expected is not None and semantic_evidence != expected:
                    raise AssertionError("Baseline/candidate evidence semantics differ")
                expected = semantic_evidence
                runs.append({"arm": arm, "mode": mode, "iteration": iteration, **measured})
                (args.output / "runs.json").write_text(json.dumps(runs, indent=2))
    if hashes != {arm: digest_file(path) for arm, path in databases.items()}:
        raise AssertionError("Frozen source database changed")
    if source_hashes != {arm: source_tree_hash(root) for arm, root in roots.items()}:
        raise AssertionError("Application source files changed during the benchmark")
    if source_identities != {arm: source_identity(root) for arm, root in roots.items()}:
        raise AssertionError("Application source provenance changed during the benchmark")
    if fixture_manifest(args.fixture) != seed:
        raise AssertionError("Frozen fixture or manifest changed during the benchmark")
    if digest_file(Path(__file__)) != harness_hash:
        raise AssertionError("Benchmark harness changed during its execution")
    if harness_manifest(Path(__file__)) != harness_files:
        raise AssertionError("Shared benchmark harness changed during its execution")
    if digest_file(oracle_path) != oracle_hash:
        raise AssertionError("Business oracle changed during the benchmark")
    report = {
        "oracle_sha256": oracle_hash,
        "data_kind": "synthetic",
        "fixture": seed,
        "database_sha256": hashes,
        "application_source_sha256": source_hashes,
        "application_source_identity": source_identities,
        "response_layout": {arm: getattr(args, arm + "_layout", "typed") for arm in roots},
        "harness_sha256": harness_hash,
        "harness_files": harness_files,
        "summary": aggregate(runs),
        "semantic_hashes": expected,
        "measurement_scope": "Axum diagnostic reads over loopback HTTP, native target and execution writes including ledger fills, native previous-target reads",
        "rss_scope": "simultaneous sampled service plus descendants; sibling client including writer and observer excluded; shared pages may count twice; short peaks may be missed",
        "sample_seconds": SAMPLE_SECONDS,
        "native_analysis": "disabled equally",
        "limits": [
            "No trading/broker_type/scheduler/analysis lifecycle and no live account acceptance",
            "Cold is first use per endpoint in one fresh service; preceding endpoints may warm imports/DB; OS page cache is retained",
            "DB creation/migration excluded; full process peak includes app startup and untimed committed-evidence rereads",
            "Small repeat counts are descriptive and cannot establish production tail latency",
            "History payload reduction and complete detail reconstruction are separate scenarios",
            "The absolute worker deadline has a separate emergency cleanup allowance up to seven seconds",
        ],
    }
    (args.output / "report.json").write_text(json.dumps(report, indent=2))
    print(json.dumps(report, indent=2))


def main() -> None:
    """Dispatch isolated workers or an explicitly scheduled comparison."""
    if len(sys.argv) == 3 and sys.argv[1] in {"--server", "--client"}:
        config = json.loads(Path(sys.argv[2]).read_text())
        sys.path.insert(0, str(Path(config["root"])))
        if sys.argv[1] == "--server":
            with network_guard():
                asyncio.run(serve(config))
        else:
            with network_guard(config["port"]):
                print(json.dumps(run_client(config)))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    for arm in ("baseline", "candidate"):
        parser.add_argument("--" + arm, type=Path, required=True)
        parser.add_argument("--" + arm + "-database", type=Path, required=True)
        parser.add_argument("--" + arm + "-layout", choices=("legacy", "typed"), default="typed")
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--account-id", type=int, default=1)
    parser.add_argument("--record-id", type=int, default=1)
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument(
        "--pair-index", type=int, default=0, help="Keep alternating order when pairs run as separate short jobs"
    )
    parser.add_argument("--modes", nargs="+", choices=("timing", "rss"), default=("timing", "rss"))
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--writes", type=int, default=3)
    parser.add_argument("--mixed", type=int, default=2)
    parser.add_argument(
        "--timeout",
        type=int,
        default=25,
        help="Absolute worker deadline; cleanup allowance remains inside the outer 30-second job",
    )
    args = parser.parse_args()
    if min(args.runs, args.repeats, args.writes, args.mixed, args.timeout) < 1:
        parser.error("All workload counts and timeout must be positive")
    if args.timeout > 25 or args.pair_index < 0:
        parser.error("Use a 1..25 second worker deadline and a nonnegative pair index")
    compare(args)


if __name__ == "__main__":
    main()
