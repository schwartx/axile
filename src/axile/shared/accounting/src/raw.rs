//! 交易接口已经筛选过的公开报文。账本只转存它，不参与身份、相等性或版本判断。
use std::sync::Arc;

#[derive(Clone, Default)]
pub struct RawPayload(Option<Arc<str>>);

impl From<&str> for RawPayload {
    fn from(text: &str) -> Self {
        Self((!text.is_empty()).then(|| Arc::from(text)))
    }
}

impl RawPayload {
    // 内部派生更新没有交易接口报文，不能抹掉上次柜台回报。
    pub(crate) fn refresh(&mut self, incoming: Self) {
        if incoming.0.is_some() {
            *self = incoming;
        }
    }

    pub fn for_display(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }
}
