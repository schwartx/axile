"""主进程和账户共用的公开配置字段。"""

from hashlib import sha256

from axile.shared.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE

DEFAULT_NOTIFICATION_HASH = sha256(DEFAULT_ACCOUNT_NOTIFICATION_CODE.strip().encode()).hexdigest()


def public_fields(*, include_secrets: bool = False) -> dict[str, object]:
    """复用交易接口表单白名单，更新回包不回显连接密钥。"""
    from axile.brokers import list_brokers

    return {
        "broker_fields": {
            plugin.descriptor.broker_type: [
                field.name
                for field in plugin.descriptor.account_form.fields
                if include_secrets or field.kind != "secret"
            ]
            for plugin in list_brokers()
        },
        "default_notification_hash": DEFAULT_NOTIFICATION_HASH,
    }
