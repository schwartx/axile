CREATE TABLE account_change (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    change_id INTEGER NOT NULL,
    account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
    field TEXT NOT NULL,
    old_value TEXT CHECK(old_value IS NULL OR json_valid(old_value)),
    new_value TEXT CHECK(new_value IS NULL OR json_valid(new_value)),
    created_at_us INTEGER NOT NULL CHECK(typeof(created_at_us)='integer')
);
INSERT INTO account_change(id,change_id,account_id,field,old_value,new_value,created_at_us)
SELECT id,id,account_id,'portfolio_id',
       lag(json_quote(portfolio_id)) OVER (PARTITION BY account_id ORDER BY id),
       json_quote(portfolio_id),created_at_us
FROM portfolioaccount ORDER BY id;
CREATE INDEX ix_change_time ON account_change(account_id,created_at_us,id);
CREATE INDEX ix_change_field ON account_change(account_id,field,created_at_us,id);
CREATE INDEX ix_change_boundary ON account_change(account_id,field,id);
CREATE INDEX ix_change_group ON account_change(account_id,change_id);
