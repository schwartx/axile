"""真实原生业务阶段与测试侧 SQL 事实检查；独立进程核对在线数据库。"""

from tests.support import sqlite_oracle


def sql(path, statement, parameters=()):
    return sqlite_oracle.online(sqlite_oracle.sql, path, statement, parameters)


def rows(path, name):
    return sql(path, f'SELECT * FROM "{name}"')


def seed_account(path, account_id=1):
    sql(
        path,
        "INSERT OR IGNORE INTO account (id,name,market,broker_type,brokerage,created_at_us,updated_at_us) "
        "VALUES (?,'oracle','cn_futures','ctp','',0,0)",
        (account_id,),
    )
