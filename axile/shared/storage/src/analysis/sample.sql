-- 仅保存执行时点的计算结果。手动刷新和结算权益仍读原始事实。
CREATE TABLE analysis_sample (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    observed_at_us INTEGER NOT NULL,
    record_id INTEGER NOT NULL,
    asset REAL,
    executable REAL,
    target REAL,
    used INTEGER NOT NULL,
    target_used INTEGER NOT NULL,
    missing_target INTEGER NOT NULL,
    missing_price INTEGER NOT NULL,
    target_missing_target INTEGER NOT NULL,
    target_missing_price INTEGER NOT NULL,
    fallback INTEGER NOT NULL,
    PRIMARY KEY(account_id, observed_at_us)
) WITHOUT ROWID;
