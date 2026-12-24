-- Daily close rows are insufficient for an intraday window boundary.
CREATE TABLE analysis_observation(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    observed_at_us INTEGER NOT NULL, record_id INTEGER, execution_id TEXT,
    asset REAL, executable REAL, target REAL,
    used INTEGER NOT NULL, target_used INTEGER NOT NULL,
    missing_target INTEGER NOT NULL, missing_price INTEGER NOT NULL,
    target_missing_target INTEGER NOT NULL, target_missing_price INTEGER NOT NULL,
    fallback INTEGER NOT NULL,
    PRIMARY KEY(account_id, observed_at_us)
) WITHOUT ROWID;
CREATE TABLE analysis_checkpoint(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    through_us INTEGER NOT NULL, max_id INTEGER NOT NULL,
    day TEXT NOT NULL, payload TEXT NOT NULL,
    PRIMARY KEY(account_id, day)
) WITHOUT ROWID;
CREATE INDEX ix_analysis_checkpoint_time ON analysis_checkpoint(account_id,through_us);
CREATE TABLE analysis_flows(
    account_id INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    pending INTEGER NOT NULL, entries TEXT NOT NULL
);
-- Temporary display-only curves while a multi-batch repair replaces the book.
CREATE TABLE analysis_previous(
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    range_key TEXT NOT NULL, version TEXT NOT NULL, data_until TEXT,
    computed_at TEXT NOT NULL, chart TEXT NOT NULL,
    PRIMARY KEY(account_id,range_key)
) WITHOUT ROWID;
