CREATE TABLE "portfolioaccount" (
	account_id INTEGER NOT NULL,
	portfolio_id INTEGER,
	"created_at_us" INTEGER CHECK ("created_at_us" IS NULL OR typeof("created_at_us")='integer') NOT NULL,
	id INTEGER NOT NULL,
	PRIMARY KEY (id),
	FOREIGN KEY(account_id) REFERENCES account (id) ON DELETE CASCADE,
	FOREIGN KEY(portfolio_id) REFERENCES portfolio (id) ON DELETE CASCADE
);
INSERT INTO portfolioaccount(account_id,portfolio_id,created_at_us,id)
SELECT account_id,json_extract(new_value,'$'),created_at_us,id FROM account_change ORDER BY id;
CREATE INDEX ix_portfolioaccount_account_id_id ON portfolioaccount(account_id,id);
