"""CTP 结算单按真实账户归档，下载与采用分开。"""

from typing import cast

from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server.connection_state import connection_config_key
from axile.server.db.models.account import Account
from axile.server.native_store import native_operation


async def statement_operation(account: Account, op: str, **fields) -> dict:
    """绑定读取时的配置，柜台请求返回后若账户已切换则拒绝写入。"""
    return await native_operation(
        "ctp_statements",
        {
            "account_id": account.id,
            "config_key": connection_config_key(account.trade_channel, account.account_config),
            "op": op,
            "now": clock_now_iso(),
            **fields,
        },
    )


async def archive_statements(account: Account, result: dict[str, object]) -> None:
    """保留柜台返回的完整文档组，缺单或多币种结果不替换历史原件。"""
    documents = cast(list[dict], result["documents"])
    if not documents or any(doc["currency"] not in ("", "CNY") for doc in documents):
        return
    saved = await statement_operation(account, "save", documents=documents)
    for document in documents:
        document.update(saved)


async def read_statement(runtime, day):
    """手工查询和盘前校准共用同一读取与归档路径。"""
    from axile.executor.ctp import query_statement

    if runtime.channel_type != "ctp":
        raise NotImplementedError("此账户不支持该查询")
    result = await runtime.read(lambda owner: query_statement(owner, day))
    await archive_statements(runtime.config, result)
    return result
