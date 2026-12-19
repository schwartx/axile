"""账户子进程。标准输入只用于一次启动凭证和父进程 EOF，不承载业务请求。"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import sys
import threading
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def _exclusive(database, account_id):
    # 文件名固定，锁随进程退出由内核释放。不可在释放后删除文件，否则会出现两把锁。
    path = database.with_name(f".{database.name}.account-{account_id}.lock")
    with path.open("a+b") as handle:
        if os.name == "nt":
            import msvcrt

            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def _parent_eof(loop, lost, done):
    if os.read(0, 1) == b"" and not done.is_set():
        loop.call_soon_threadsafe(lost.set)
        if not done.wait(15):
            os._exit(125)


async def _serve(account_id, handshake, output, lost, register):
    import grpc

    from axile.channels.rebalance_signal import SIGNAL_CHANNEL
    from axile.executor.algorithms.utils.clock import clock_now_ms
    from axile.server.account_runtime.account_pb2_grpc import add_AccountServiceServicer_to_server
    from axile.server.account_runtime.execution import terminate
    from axile.server.account_runtime.recovery import recover_interrupted
    from axile.server.account_runtime.runtime import Account
    from axile.server.account_runtime.service import AccountService
    from axile.server.account_runtime.transport import OPTIONS, Authorization
    from axile.server.connection_state import begin_connection_instance, connection_config_key
    from axile.server.core.db import database_path
    from axile.server.core.log_config import setup_logging
    from axile.server.execution import notification_outbox
    from axile.server.native_store import native_call, native_operation
    from axile.server.repositories import get_account_snapshot

    # 子进程只提交 Outbox，主进程按持久化顺序统一发送。
    notification_outbox.recovering = True
    database = Path(database_path()).resolve(strict=True)
    if str(database) != handshake["database"]:
        raise RuntimeError("主进程和账户数据库不一致")
    with _exclusive(database, account_id):
        setup_logging()
        from axile.server.algorithm_loading import (
            load_configured_algorithm_directories,
            load_configured_algorithm_modules,
        )

        load_configured_algorithm_directories()
        load_configured_algorithm_modules()
        account = await get_account_snapshot(account_id)
        if not account or account.archived_at:
            output.write("missing\n")
            return False
        if account.trade_channel == SIGNAL_CHANNEL:
            output.write("signal\n")
            return False
        if restart_key := handshake.get("restart_key"):
            if not account.is_started or restart_key != connection_config_key(
                account.trade_channel, account.account_config
            ):
                output.write("retired\n")
                return False
        binding = begin_connection_instance(account)
        if binding is None:
            raise RuntimeError("无法注册账户实例")
        await native_operation("control_monitor_recover", {"account_id": account_id, "now_ms": clock_now_ms()})
        await recover_interrupted(account_id)
        runtime = Account(account, binding)
        # 同一数据库、账户和连接配置共用交接记录，读写均在账户独占锁内。
        orders = database.with_name(f".{database.name}.{account_id}.{binding.config_key}.orders")
        if orders.exists():
            runtime.unresolved_orders.update((symbol, key) for symbol, key in json.loads(orders.read_bytes()))
        service = AccountService(runtime)
        server = grpc.aio.server(interceptors=[Authorization(handshake["token"])], options=OPTIONS)
        add_AccountServiceServicer_to_server(service, server)
        if register is not None:
            register(server, runtime)
        socket = handshake.get("socket")
        transport = grpc.LocalConnectionType.UDS if socket else grpc.LocalConnectionType.LOCAL_TCP
        port = server.add_secure_port(socket or "127.0.0.1:0", grpc.local_server_credentials(transport))
        tasks = []
        try:
            await server.start()
            output.write(f"{port} {binding.instance_id} {binding.config_key}\n")
            output.close()
            tasks = [
                asyncio.create_task(runtime.maintain()),
                asyncio.create_task(runtime.state.publish(runtime)),
                asyncio.create_task(service.shutdown.wait()),
                asyncio.create_task(lost.wait()),
                asyncio.create_task(runtime.schedule.run()),
            ]
            completed, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in completed:
                task.result()
            restart = tasks[-1] in completed or (tasks[0] in completed and tasks[0].result())
            runtime.closing = True
            if lost.is_set() and runtime.task and not runtime.state.progress.execution_id:
                await asyncio.gather(asyncio.shield(runtime.task), return_exceptions=True)
            if lost.is_set() and runtime.terminating:
                await asyncio.gather(asyncio.shield(runtime.terminating), return_exceptions=True)
            if lost.is_set() and runtime.task and runtime.state.progress.execution_id:
                from axile.server.account_runtime import account_pb2 as pb

                await terminate(
                    runtime,
                    pb.TerminateRequest(
                        execution_id=runtime.state.progress.execution_id,
                        reason="主进程已退出",
                        mode=pb.TerminateRequest.CANCEL_PENDING,
                    ),
                )
                if runtime.task:
                    await runtime.task
        finally:
            runtime.closing = True
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            try:
                async with runtime.slot:
                    await native_call(runtime.close, orders)
            finally:
                # 目录注销和最后一批额度确认必须先完成，再结束常驻流。
                runtime.catalog.end_stream()
                runtime.quota.end_stream()
                runtime.state.end_stream()
                await server.stop(0.2)
        return restart


async def _start(account_id, output, register):
    handshake = json.loads(sys.stdin.buffer.readline(4096))
    lost = asyncio.Event()
    done = threading.Event()
    threading.Thread(
        target=_parent_eof,
        args=(asyncio.get_running_loop(), lost, done),
        name="account-parent",
        daemon=True,
    ).start()
    try:
        return await _serve(account_id, handshake, output, lost, register)
    finally:
        done.set()


def main(*, register=None):
    """隔离启动通道和所有 SDK 标准输出。"""
    parser = argparse.ArgumentParser()
    parser.add_argument("--account-id", type=int, required=True)
    args = parser.parse_args()
    with os.fdopen(os.dup(1), "w", encoding="ascii") as output:
        os.dup2(2, 1)
        if asyncio.run(_start(args.account_id, output, register)):
            raise SystemExit(75)


if __name__ == "__main__":
    main()
