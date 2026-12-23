"""隔离原生 SDK；只通过私有管道接收配置，返回进度及表格。"""

import json
import os
import signal
import sys
import tempfile
import threading


def _stop(_signum: int, _frame: object) -> None:
    """允许主线程进入交易接口验证器的 finally 释放原生 API。"""
    raise SystemExit(0)


def main() -> None:
    """一次进程只验证一个配置，退出时关闭进度管道。"""
    # 先隔离 SDK 的原生输出，避免凭据和柜台响应写进服务日志或进度通道。
    with os.fdopen(os.dup(1), "wb") as output:
        with open(os.devnull, "w") as sink:
            os.dup2(sink.fileno(), 1)
            os.dup2(sink.fileno(), 2)
        if os.name != "nt":
            signal.signal(signal.SIGTERM, _stop)
        request = json.load(sys.stdin.buffer)
        tempfile.tempdir = request["temp_dir"]
        _validate(request, output)


def _validate(request, output) -> None:
    from axile.brokers import BrokerPlugin, get_broker_plugin
    from axile.shared.connection_progress import ConnectionProgressTracker, ConnectionRun, connection_step_error
    from axile.shared.error_details import exception_details
    from axile.shared.serialization import from_payload, parse_input, to_payload

    run = from_payload(ConnectionRun, request["progress"])
    tracker = ConnectionProgressTracker(run.broker_type, "validation", run=run)
    lock = threading.Lock()

    def send(step=None):
        data = tracker.snapshot()
        if step in tracker.tables:
            data["tables"] = {step: to_payload(tracker.tables[step], mode="json")}
        output.write(json.dumps(data, ensure_ascii=False, allow_nan=False).encode() + b"\n")
        output.flush()

    def report(step, status, details=None):
        with lock:
            if run.status not in {"queued", "running"} or status not in {"running", "passed"}:
                return
            if not any(item.id == step for item in run.steps):
                return
            run.status = "running"
            tracker.step(step, status, details if isinstance(details, dict) else None)
            send(step)

    plugin = get_broker_plugin(run.broker_type)
    from axile.shared._native import _core

    try:
        if plugin.descriptor.connection_validation is None:
            raise ValueError("交易接口不支持连接验证")
        config = _core.native_account_config(run.broker_type, request["account_config"], None)
        if config is None:
            assert isinstance(plugin, BrokerPlugin)
            config = to_payload(parse_input(plugin.account_config_model, request["account_config"]), mode="json")
    except (TypeError, ValueError) as exc:
        output.write(json.dumps({"invalid": exception_details(exc)}).encode() + b"\n")
        return
    output.write(b'{"accepted":true}\n')
    output.flush()
    try:
        _core.validate_connection(run.broker_type, config, report)
    except Exception as exc:  # noqa: BLE001 - 在进程边界保留原始诊断
        with lock:
            error = connection_step_error(exc)
            if not any(step.status != "pending" for step in run.steps):
                error.message = "连接验证初始化失败"
            tracker.finish("failed", error)
            send()
    else:
        with lock:
            tracker.finish()
            send()


if __name__ == "__main__":
    main()
