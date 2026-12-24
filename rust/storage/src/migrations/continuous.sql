-- Keep the invalidation being consumed separate from writes during a claim.
ALTER TABLE account_analysis ADD COLUMN claimed_dirty INTEGER;
CREATE TRIGGER analysis_history_delete AFTER DELETE ON account BEGIN
    DELETE FROM analysis_previous WHERE account_id=OLD.id;
    DELETE FROM analysis_flows WHERE account_id=OLD.id;
    DELETE FROM analysis_checkpoint WHERE account_id=OLD.id;
    DELETE FROM analysis_observation WHERE account_id=OLD.id;
END;
CREATE TRIGGER analysis_history_settings AFTER UPDATE OF backtest ON account_settings
WHEN NEW.backtest IS NOT OLD.backtest BEGIN
    UPDATE account_analysis SET dirty_record=0 WHERE account_id=NEW.account_id;
END;
UPDATE account_analysis SET requested=1,dirty_record=0,source_version=source_version+1,
    running_version=NULL,running_token=NULL WHERE account_id IN (SELECT account_id FROM analysis_state);
