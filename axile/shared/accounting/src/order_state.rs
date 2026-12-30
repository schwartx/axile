//! 单笔委托的生命周期。活跃累计是下界，终态给出最终量，逐笔由账本独立去重。

use crate::activity;
use crate::execution::{filled_quantity, same_fill};
use std::cmp::Ordering;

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
    Identity,
    Terms,
    FinishReason,
    FinalQuantity,
    Overfill,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Gap {
    Trades,
    Report,
}

pub(crate) struct OrderView {
    pub status: &'static str,
    pub effective: f64,
    pub remaining: f64,
    pub gap: Option<Gap>,
}

impl OrderState {
    pub fn observed(status: &str, filled: f64, volume: f64) -> Result<Self, Conflict> {
        if !volume.is_finite() || volume <= 0. || !filled.is_finite() || filled < 0. {
            return Err(Conflict::Terms);
        }
        use FinishReason::*;
        use OrderState::*;
        Ok(match status {
            activity::FILLED => Finished(Filled, filled),
            activity::CANCELED => Finished(Canceled, filled),
            activity::REJECTED => Finished(Rejected, filled),
            activity::EXPIRED => Finished(Expired, filled),
            activity::PENDING | activity::PARTIALLY_FILLED | activity::SUBMITTED => Working(filled),
            activity::UNKNOWN if filled == 0. => Unobserved,
            _ => return Err(Conflict::Terms),
        })
    }

    pub fn reported(self) -> f64 {
        match self {
            Self::Unobserved => 0.,
            Self::Working(q) | Self::Finished(_, q) => q,
        }
    }

    pub fn terminal(self) -> bool {
        matches!(self, Self::Finished(..))
    }

    pub fn merge(
        self,
        other: Self,
        version: Option<Ordering>,
        stale: bool,
    ) -> Result<Self, Conflict> {
        use OrderState::*;
        // 查询期间有新事实时，旧快照只能证明累计下界，不能确认撤单。
        let other = if stale || (version == Some(Ordering::Less) && !self.terminal()) {
            if other.reported() <= self.reported() {
                return Ok(self);
            }
            Working(other.reported())
        } else {
            other
        };
        match (self, other) {
            (Unobserved, state) | (state, Unobserved) => Ok(state),
            (Working(a), Working(b)) => Ok(Working(a.max(b))),
            (Working(q), done @ Finished(_, total)) | (done @ Finished(_, total), Working(q))
                if q <= total =>
            {
                Ok(done)
            }
            // 只有柜台明确给出的版本能订正终态，累计量仍不可回退。
            (Finished(_, a), Finished(_, b)) if version == Some(Ordering::Greater) && b >= a => {
                Ok(other)
            }
            (Finished(_, a), Finished(_, b)) if version == Some(Ordering::Less) && b <= a => {
                Ok(self)
            }
            (Finished(a, _), Finished(b, _)) if a != b => Err(Conflict::FinishReason),
            (a, b) if a == b => Ok(a),
            _ => Err(Conflict::FinalQuantity),
        }
    }

    pub fn validate(self, volume: f64, traded: f64, replaced: f64) -> Result<(), Conflict> {
        let occupied = self.reported().max(traded) + replaced;
        if occupied > volume && !same_fill(occupied, volume) {
            return Err(Conflict::Overfill);
        }
        use FinishReason::*;
        match self {
            Self::Finished(Filled, q) if !same_fill(q, volume) => Err(Conflict::FinalQuantity),
            Self::Finished(Rejected, q) if q != 0. => Err(Conflict::FinalQuantity),
            Self::Finished(_, q) if traded > q && !same_fill(traded, q) => {
                Err(Conflict::FinalQuantity)
            }
            _ => Ok(()),
        }
    }

    pub fn view(self, volume: f64, traded: f64) -> OrderView {
        use FinishReason::*;
        use OrderState::*;
        let reported = self.reported();
        let effective = filled_quantity(volume, reported, traded);
        let status = match self {
            Unobserved => activity::UNKNOWN,
            Working(_) if effective > 0. => activity::PARTIALLY_FILLED,
            Working(_) => activity::PENDING,
            Finished(Filled, _) => activity::FILLED,
            Finished(Canceled, _) => activity::CANCELED,
            Finished(Rejected, _) => activity::REJECTED,
            Finished(Expired, _) => activity::EXPIRED,
        };
        let gap = if self == Unobserved {
            Some(Gap::Report)
        } else if same_fill(reported, traded) {
            None
        } else if traded < reported {
            Some(Gap::Trades)
        } else {
            Some(Gap::Report)
        };
        OrderView {
            status,
            effective,
            remaining: (volume - effective).max(0.),
            gap,
        }
    }
}
