//! 单笔委托、同一委托版本的柜台事实。发送回执仅在附带真实快照时参与合并。
//! 活跃回报的累计量是下界，终态回报给出最终量。逐笔合计由账本去重后提供。

use crate::activity;
use crate::execution::{filled_quantity, same_fill};
use crate::reports::Gap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinishReason {
    Filled,
    Canceled,
    Rejected,
    Expired,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum OrderState {
    #[default]
    Unobserved,
    Working(f64),
    Finished(FinishReason, f64),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    FinishReason,
    FinalQuantity,
    Overfill,
}

pub(crate) struct OrderView {
    pub status: &'static str,
    pub effective: f64,
    pub remaining: f64,
    pub gap: Option<Gap>,
}

impl OrderState {
    pub fn merge(self, other: Self) -> Result<Self, Conflict> {
        use OrderState::*;
        match (self, other) {
            (Unobserved, state) | (state, Unobserved) => Ok(state),
            (Working(a), Working(b)) => Ok(Working(a.max(b))),
            (Working(q), done @ Finished(_, total)) | (done @ Finished(_, total), Working(q))
                if q <= total =>
            {
                Ok(done)
            }
            (Finished(a, _), Finished(b, _)) if a != b => Err(Conflict::FinishReason),
            (a, b) if a == b => Ok(a),
            _ => Err(Conflict::FinalQuantity),
        }
    }

    fn status(self, volume: f64, effective: f64) -> Result<&'static str, Conflict> {
        use FinishReason::*;
        use OrderState::*;
        Ok(match self {
            Unobserved => activity::UNKNOWN,
            Working(_) if effective > 0. => activity::PARTIALLY_FILLED,
            Working(_) => activity::PENDING,
            Finished(Filled, q) if same_fill(q, volume) => activity::FILLED,
            Finished(Rejected, 0.) => activity::REJECTED,
            Finished(Canceled, _) => activity::CANCELED,
            Finished(Expired, _) => activity::EXPIRED,
            Finished(..) => return Err(Conflict::FinalQuantity),
        })
    }

    pub fn view(self, volume: f64, traded: f64) -> Result<OrderView, Conflict> {
        use OrderState::*;
        let reported = match self {
            Unobserved => 0.,
            Working(q) | Finished(_, q) => q,
        };
        let effective = filled_quantity(volume, reported, traded);
        if effective > volume {
            return Err(Conflict::Overfill);
        }
        let gap = if self == Unobserved {
            Some(Gap::Report)
        } else if same_fill(reported, traded) {
            None
        } else if traded < reported {
            Some(Gap::Trades)
        } else if matches!(self, Finished(..)) {
            return Err(Conflict::FinalQuantity);
        } else {
            Some(Gap::Report)
        };
        Ok(OrderView {
            status: self.status(volume, effective)?,
            effective,
            remaining: volume - effective,
            gap,
        })
    }
}
