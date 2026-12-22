//! 同一组累计桶和诊断记录供流内镜像、结束提交与实时采样使用。
use super::*;

impl Counters {
    pub(super) fn remember_fields(
        &mut self,
        id: &str,
        index: usize,
        fields: MetadataFields,
    ) -> Result<()> {
        let state = self
            .1
            .get_mut(id)
            .ok_or_else(|| Error::internal("流控会话已结束"))?;
        for i in self.0.controls.get_mut(id).unwrap().expired.drain(..) {
            state.fields.remove(&i);
        }
        if !fields.is_empty() {
            state.fields.insert(index, fields);
        }
        Ok(())
    }

    pub(super) fn deltas_for(
        session: &ControlSession,
        io: &Identity,
        id: &str,
        index: Option<usize>,
    ) -> Result<Vec<wire::Delta>> {
        let execution = io.execution_id.as_deref().unwrap();
        let account = io.account_id.unwrap() as i64;
        Ok(session
            .deltas(index)?
            .into_iter()
            .map(
                |(((date, symbol, kind, start, op), source), (count, last))| {
                    let scope = if symbol.is_some() {
                        "symbol"
                    } else {
                        "account"
                    };
                    let uid = format!(
                        "{execution}:{id}:{date}:{kind}:{start}:{scope}:{}:{op}:{source}",
                        symbol.as_deref().unwrap_or("-")
                    );
                    wire::Delta {
                        account_id: account,
                        execution_id: execution.into(),
                        context_kind: io.context_kind.clone(),
                        source,
                        control_date: date,
                        bucket_type: kind,
                        bucket_start: start,
                        scope_type: scope.into(),
                        symbol,
                        operation: op,
                        delta_count: count,
                        last_allowed_ms: last,
                        delta_uid: uid,
                    }
                },
            )
            .collect())
    }

    pub(super) fn event(
        &self,
        io: &Identity,
        id: &str,
        session: &ControlSession,
        i: usize,
        row: &AuditRow,
    ) -> Result<wire::Record> {
        let (receipt, source, outcome, order) = row;
        let ((_, priority, op, symbol, entered), ms, waits, blocked, warning) = receipt;
        let mut data = wire::Metadata {
            fields: self.1[id].fields.get(&i).cloned().unwrap_or_default(),
            order_id: order.clone(),
            ..Default::default()
        };
        let groups = session.groups_for(op);
        if !waits.is_empty() || !groups.is_empty() || *priority != 100 || ms > entered {
            data.wait = Some(wire::WaitDetails {
                waited_ms: (ms - entered).max(0),
                rules: waits
                    .iter()
                    .map(|(_, h)| format!("{}.{}", h.1, h.2 .0))
                    .collect(),
                priority: *priority,
                groups,
            });
        }
        data.account_control_wait_hits = waits
            .iter()
            .map(|(at, h)| detail(io, session, op, symbol.as_deref(), *at, h))
            .collect::<Result<_>>()?;
        if let Some(h) = blocked {
            data.account_control_hit = Some(detail(io, session, op, symbol.as_deref(), *ms, h)?);
        }
        let (date, created) = session.control_timestamp(*ms)?;
        let execution = io.execution_id.as_ref().unwrap();
        let account = io.account_id.unwrap() as i64;
        if let Some((used, limit, percent, threshold)) = warning {
            data.quota_warning = Some(wire::Warning {
                account_id: account,
                execution_id: execution.clone(),
                operation: op.clone(),
                control_date: date.clone(),
                timezone: session.timezone.name().into(),
                occurred_at_ms: *ms,
                used: *used,
                limit: *limit,
                warning_percent: *percent,
                threshold_count: *threshold,
                remaining: (*limit - *used).max(0),
                source: "axile_local_allowed".into(),
            });
        }
        let decision = if blocked.is_some() {
            "blocked"
        } else {
            "allowed"
        };
        let seq = i + 1;
        let uid = format!(
            "{}:{id}:{seq}:{op}:{}:{decision}",
            execution,
            symbol.as_deref().unwrap_or("-")
        );
        Ok(wire::Record {
            account_id: account,
            execution_id: execution.clone(),
            context_kind: io.context_kind.clone(),
            broker_type: io.broker_type.clone(),
            source: source.clone(),
            seq: seq as u64,
            control_date: date,
            created_at: created,
            occurred_at_ms: *ms,
            event_uid: uid,
            outcome: outcome.clone(),
            operation: op.clone(),
            symbol: symbol.clone(),
            decision: decision.into(),
            counted: blocked.is_none(),
            metadata: Some(data),
        })
    }
}
