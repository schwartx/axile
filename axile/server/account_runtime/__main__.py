"""在独立配置目录运行账户服务，或单独验证一个账户的启动握手。"""

import argparse
import asyncio
import json
import os
from pathlib import Path


async def _run(args):
    from axile.server.account_runtime import account_pb2 as pb
    from axile.server.account_runtime import account_services
    from axile.server.account_runtime.transport import PROTOCOL_VERSION
    from axile.server.core.db import initialize_database
    from axile.server.core.log_config import setup_logging
    from axile.server.native_store import native_call

    if args.serve:
        from axile.server.app import _app, lifespan

        async with lifespan(_app):
            await asyncio.Event().wait()
        return
    setup_logging()
    await native_call(initialize_database)
    async with account_services() as supervisor:
        handle = await supervisor.get(args.account_id)
        result = {
            "account_id": handle.binding.account_id,
            "instance_id": handle.binding.instance_id,
            "protocol": PROTOCOL_VERSION,
            "pid": handle.process.pid,
        }
        if args.connect:
            connection = await handle.stub.Connect(pb.ConnectRequest(force=True))
            result.update(
                manually_disconnected=connection.manually_disconnected,
                ready=connection.ready,
                trading_day=connection.trading_day,
            )
        else:
            identity = await handle.stub.Identify(pb.Empty(), timeout=3)
            result["manually_disconnected"] = identity.manually_disconnected
        print(json.dumps(result))


def main():
    """配置显式指定，避免误用旧服务的默认数据库。"""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path, help="独立服务的 TOML 配置")
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--account-id", type=int, help="启动指定账户并验证握手，完成后退出")
    action.add_argument("--serve", action="store_true", help="恢复独立数据库内的任务和自动交易排程")
    parser.add_argument("--connect", action="store_true", help="验证握手后显式登录并核对交易账户")
    args = parser.parse_args()
    if args.connect and args.serve:
        parser.error("--connect 仅适用于单账户检查")
    os.environ["AXILE_CONFIG_TOML"] = str(args.config.resolve(strict=True))
    try:
        asyncio.run(_run(args))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
