//! 账户进程和监管进程共用的额度协议。
use crate::control_policy::{
    AccountControlRule, AccountControlScopePolicy, AccountControlTriggerBehavior,
    EffectiveAccountControlPolicy,
};

include!(concat!(env!("OUT_DIR"), "/axile.quota.v1.rs"));

impl From<&AccountControlRule> for Limit {
    fn from(rule: &AccountControlRule) -> Self {
        Self {
            limit: rule.limit,
            on_trigger: match rule.on_trigger {
                AccountControlTriggerBehavior::WAIT => "wait",
                AccountControlTriggerBehavior::BLOCK => "block",
            }
            .into(),
        }
    }
}

impl From<&AccountControlScopePolicy> for Scope {
    fn from(scope: &AccountControlScopePolicy) -> Self {
        Self {
            per_minute: scope.per_minute.as_ref().map(Into::into),
            per_day: scope.per_day.as_ref().map(Into::into),
            min_interval_ms: scope.min_interval_ms.as_ref().map(Into::into),
        }
    }
}

impl From<&EffectiveAccountControlPolicy> for Policy {
    fn from(policy: &EffectiveAccountControlPolicy) -> Self {
        Self {
            preset_key: policy.preset_key.clone(),
            timezone: policy.timezone.clone(),
            operations: policy
                .operations
                .iter()
                .map(|(name, op)| {
                    (
                        name.clone(),
                        Operation {
                            priority: op.priority,
                            daily_warning_percent: op.daily_warning_percent,
                            account: Some((&op.account).into()),
                            symbol: op.symbol.as_ref().map(Into::into),
                        },
                    )
                })
                .collect(),
            groups: policy
                .groups
                .iter()
                .map(|(name, scope)| (name.clone(), scope.into()))
                .collect(),
            operation_groups: policy
                .operation_groups
                .iter()
                .map(|(name, members)| {
                    (
                        name.clone(),
                        Members {
                            names: members.iter().cloned().collect(),
                        },
                    )
                })
                .collect(),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Object {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let fields = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        Ok(Self {
            fields: fields.into_iter().map(|(k, v)| (k, v.into())).collect(),
        })
    }
}

impl From<serde_json::Value> for Field {
    fn from(value: serde_json::Value) -> Self {
        use field::Kind;
        use serde_json::Value;
        let kind = match value {
            Value::Null => return Self::default(),
            Value::Bool(v) => Kind::Flag(v),
            Value::Number(v) => match v.as_i64() {
                Some(n) => Kind::Integer(n),
                None if v.is_u64() => Kind::Unsigned(v.as_u64().unwrap()),
                None => Kind::Decimal(v.as_f64().unwrap()),
            },
            Value::String(v) => Kind::Text(v),
            Value::Array(items) => Kind::List(List {
                items: items.into_iter().map(Into::into).collect(),
            }),
            Value::Object(fields) => Kind::Object(Object {
                fields: fields.into_iter().map(|(k, v)| (k, v.into())).collect(),
            }),
        };
        Self { kind: Some(kind) }
    }
}
