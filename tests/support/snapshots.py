"""为交易用例构造局部变动的原生快照。"""


def copy_data(value, *, update):
    """仅替换指定字段，保留快照构造器和交易类型。"""
    return type(value)(**{key: getattr(value, key) for key in value.__snapshot_fields__ if key not in update}, **update)
