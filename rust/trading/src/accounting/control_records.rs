//! 同一组累计桶和诊断记录供流内镜像、结束提交与实时采样使用。
use super::*;

impl PyRisk {
    pub(super) fn remember_fields(
        &mut self,
        id: &str,
        index: usize,
        fields: &Bound<'_, PyDict>,
    ) -> PyResult<()> {
        let state = self
            .1
            .get_mut(id)
            .ok_or_else(|| PyRuntimeError::new_err("流控会话已结束"))?;
        for i in self.0.controls.get_mut(id).unwrap().expired.drain(..) {
            state.fields.remove(&i);
        }
        if !fields.is_empty() {
            let data = state.fields.entry(index).or_insert_with(|| json!({}));
            for (key, value) in fields.iter() {
                let key = key.extract::<String>()?;
                if !matches!(
                    key.as_str(),
                    "account_control_hit" | "account_control_wait_hits" | "quota_warning"
                ) {
                    data[key] = axile_storage::control_input(&value)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn deltas_for(
        session: &ControlSession,
        io: &Bound<'_, PyAny>,
        id: &str,
        index: Option<usize>,
    ) -> PyResult<Vec<Value>> {
        let execution = io.getattr("execution_id")?.extract::<String>()?;
        let account = io.getattr("account_id")?.extract::<i64>()?;
        let context = io.getattr("context_kind")?.extract::<String>()?;
        Ok(session
            .deltas(index)
            .map_err(error)?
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
                    json!({
                        "account_id":account,"execution_id":execution,"context_kind":context,
                        "source":source,"control_date":date,"bucket_type":kind,"bucket_start":start,
                        "scope_type":scope,"symbol":symbol,"operation":op,"delta_count":count,
                        "last_allowed_ms":last,"delta_uid":uid,
                    })
                },
            )
            .collect())
    }

    pub(super) fn event(
        &self,
        io: &Bound<'_, PyAny>,
        id: &str,
        session: &ControlSession,
        i: usize,
        row: &AuditRow,
    ) -> PyResult<Value> {
        let (receipt, source, outcome, order) = row;
        let ((_, priority, op, symbol, entered), ms, waits, blocked, warning) = receipt;
        let mut data = self.1[id]
            .fields
            .get(&i)
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(order) = order {
            data["order_id"] = json!(order);
        }
        let groups = session.groups_for(op);
        if !waits.is_empty() || !groups.is_empty() || *priority != 100 || ms > entered {
            data["waited_ms"] = json!((ms - entered).max(0));
            data["rules"] = json!(waits
                .iter()
                .map(|(_, h)| format!("{}.{}", h.1, h.2 .0))
                .collect::<Vec<_>>());
            data["priority"] = json!(priority);
            data["groups"] = json!(groups);
        }
        if !waits.is_empty() {
            data["account_control_wait_hits"] = Value::Array(
                waits
                    .iter()
                    .map(|(at, h)| detail(io, session, op, symbol.as_deref(), *at, h))
                    .collect::<PyResult<_>>()?,
            );
        }
        if let Some(h) = blocked {
            data["account_control_hit"] = detail(io, session, op, symbol.as_deref(), *ms, h)?;
        }
        let (date, created) = session.control_timestamp(*ms).map_err(error)?;
        let execution = io.getattr("execution_id")?.extract::<Option<String>>()?;
        let account = io.getattr("account_id")?.extract::<Option<u128>>()?;
        if let Some((used, limit, percent, threshold)) = warning {
            data["quota_warning"] = json!({
                "account_id":account,"execution_id":execution,"operation":op,"control_date":date,
                "timezone":session.timezone.name(),"occurred_at_ms":ms,"used":used,"limit":limit,
                "warning_percent":percent,"threshold_count":threshold,"remaining":(*limit-*used).max(0),
                "source":"axile_local_allowed",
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
            execution.as_deref().unwrap_or("None"),
            symbol.as_deref().unwrap_or("-")
        );
        Ok(json!({
            "account_id":account,"execution_id":execution,
            "context_kind":io.getattr("context_kind")?.extract::<String>()?,
            "broker_type":io.getattr("broker_type")?.extract::<String>()?,
            "source":source,"seq":seq,"control_date":date,"created_at":created,"occurred_at_ms":ms,
            "event_uid":uid,"outcome":outcome,"operation":op,"symbol":symbol,"decision":decision,
            "counted":blocked.is_none(),"metadata":data,
        }))
    }
}
