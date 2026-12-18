//! Frozen position preview: absent/degraded evidence is never flat.

use rusqlite::{Connection, OptionalExtension, Statement};

pub(crate) struct PositionReader<'a> {
    root: Statement<'a>,
    positions: Statement<'a>,
}

impl<'a> PositionReader<'a> {
    pub(crate) fn new(connection: &'a Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            root: connection.prepare("SELECT a.asset_id,a.positions_kind,a.positions_count,a.source FROM business_asset_binding b JOIN business_asset_snapshot a ON a.asset_id=b.asset_id WHERE b.record_id=?1 AND b.path='/account_assets'")?,
            positions: connection.prepare("SELECT symbol,volume,direction FROM business_asset_position WHERE asset_id=?1 ORDER BY ordinal")?,
        })
    }

    pub(crate) fn read(
        &mut self,
        record: i64,
    ) -> Result<Option<Vec<(String, f64, String)>>, String> {
        let root = self
            .root
            .query_row([record], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<usize>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((asset, kind, count, source)) = root else {
            return Ok(None);
        };
        if kind != "array"
            || source
                .as_deref()
                .is_some_and(crate::business_facts_ops::encode::degraded_source)
        {
            return Ok(None);
        }
        let mut rows = self
            .positions
            .query([asset])
            .map_err(|error| error.to_string())?;
        let mut seen = 0;
        let mut output = Vec::new();
        let mut valid = true;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            seen += 1;
            let quantity: Option<f64> = row.get(1).map_err(|error| error.to_string())?;
            let Some(quantity) = quantity.filter(|value| value.is_finite()) else {
                valid = false;
                continue;
            };
            if quantity == 0.0 {
                continue;
            }
            output.push((
                row.get::<_, Option<String>>(0)
                    .map_err(|error| error.to_string())?
                    .unwrap_or_default(),
                quantity,
                row.get::<_, Option<String>>(2)
                    .map_err(|error| error.to_string())?
                    .unwrap_or_default(),
            ));
        }
        if count != Some(seen) {
            return Err(format!(
                "SOURCE_FACTS_INCOMPLETE: record {record}: incomplete positions"
            ));
        }
        Ok(valid.then_some(output))
    }
}
