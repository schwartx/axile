-- Daily close rows are insufficient for an intraday window boundary.
CREATE TABLE IF NOT EXISTS analysis_observation(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    observed_at_us INTEGER NOT NULL, record_id INTEGER, execution_id TEXT,
    asset REAL, executable REAL, target REAL,
    used INTEGER NOT NULL, target_used INTEGER NOT NULL,
    missing_target INTEGER NOT NULL, missing_price INTEGER NOT NULL,
    target_missing_target INTEGER NOT NULL, target_missing_price INTEGER NOT NULL,
    fallback INTEGER NOT NULL,
    PRIMARY KEY(account_id, observed_at_us)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS analysis_flows(
    account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    pending INTEGER NOT NULL, entries TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS analysis_multiplier(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    path TEXT NOT NULL, multiplier REAL NOT NULL,
    PRIMARY KEY(account_id,path)
) WITHOUT ROWID;
