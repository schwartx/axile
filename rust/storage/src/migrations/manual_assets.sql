CREATE TABLE account_manual_asset (
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    observed_at_us INTEGER NOT NULL,
    total_asset REAL NOT NULL,
    PRIMARY KEY(account_id, observed_at_us)
);

CREATE TABLE execution_asset_reference (
    record_id INTEGER PRIMARY KEY REFERENCES executerecord(id) ON DELETE CASCADE,
    snapshot_id INTEGER NOT NULL REFERENCES account_asset_snapshot(id) ON DELETE CASCADE
);
CREATE INDEX execution_asset_reference_snapshot ON execution_asset_reference(snapshot_id);
