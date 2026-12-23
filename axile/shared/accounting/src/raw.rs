//! 交易接口已经筛选过的公开报文。账本只转存它，不参与身份、相等性或版本判断。
use std::ops::Deref;
use std::sync::{Arc, LazyLock};

#[derive(Clone)]
enum Payload {
    Text(Arc<str>),
    Deferred(Arc<dyn Deref<Target = String> + Send + Sync>),
}

#[derive(Clone, Default)]
pub struct RawPayload(Option<Payload>);

impl From<&str> for RawPayload {
    fn from(text: &str) -> Self {
        Self((!text.is_empty()).then(|| Payload::Text(Arc::from(text))))
    }
}

impl RawPayload {
    /// Capture validated, owned fields only. All ledger copies share the first
    /// read and release the captured fields when the initializer returns.
    pub fn deferred(render: impl FnOnce() -> String + Send + Sync + 'static) -> Self {
        Self(Some(Payload::Deferred(Arc::new(LazyLock::new(render)))))
    }

    // 内部派生更新没有交易接口报文，不能抹掉上次柜台回报。
    pub(crate) fn refresh(&mut self, incoming: Self) {
        if incoming.0.is_some() {
            *self = incoming;
        }
    }

    pub fn for_display(&self) -> &str {
        match &self.0 {
            None => "",
            Some(Payload::Text(text)) => text,
            Some(Payload::Deferred(text)) => text,
        }
    }
}
