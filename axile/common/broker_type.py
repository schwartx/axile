"""定义开放的交易接口标识类型."""

from __future__ import annotations


class BrokerType(str):
    """
    表示可由运行时插件扩展的交易接口标识.

    接受任意非空字符串，可用交易接口由 :mod:`axile.brokers` 注册表维护。
    """

    def __new__(cls, value: object) -> BrokerType:
        """
        创建规范化的交易接口标识.

        Parameters
        ----------
        value : object
            原始交易接口字符串。

        Returns
        -------
        BrokerType
            去除首尾空白并转为小写的交易接口标识。

        Raises
        ------
        ValueError
            原始值不是字符串或字符串为空时抛出。
        """
        if not isinstance(value, str) or not value.strip():
            raise ValueError("交易接口标识必须是非空字符串")
        return super().__new__(cls, value.strip().lower())
