//! 市场成交量口径与委托决策证据。
use super::driver::Leg;
use crate::runtime::price::PriceData;
use std::sync::Arc;

#[derive(Default)]
pub(in crate::runtime) enum Volume {
    #[default]
    Idle,
    Delta(f64),
    Trades(f64),
    Cumulative {
        start: f64,
        last: f64,
        time: i64,
    },
    Lost,
}

impl Volume {
    // 只在首读建立基线。之后每份已接受的累计量都参与核对，不能等下一次轮询。
    pub(in crate::runtime) fn observe(&mut self, data: &PriceData, pushed: bool) {
        match self {
            Self::Delta(total) if pushed => match data.known_volume() {
                Some(n) if !data.volume_is_cumulative && n >= 0. => *total += n,
                _ => *self = Self::Lost,
            },
            Self::Cumulative { last, time, .. } if data.timestamp >= *time => {
                let Some(n) = data
                    .known_volume()
                    .filter(|n| data.volume_is_cumulative && *n >= 0.)
                else {
                    *self = Self::Lost;
                    return;
                };
                if n >= *last {
                    *last = n;
                    *time = data.timestamp;
                } else if data.timestamp > *time {
                    *self = Self::Lost;
                }
            }
            _ => {}
        }
    }
}

impl Leg {
    pub(in crate::runtime) fn decision(
        &self,
        owner: u64,
        leg: u64,
        ticket: u64,
    ) -> Option<Arc<PriceData>> {
        if self.run.engine.owner != owner || self.api.leg() != Some(leg) {
            return None;
        }
        self.inbox.lock().unwrap().decisions.get(&ticket).cloned()
    }
}

impl Volume {
    pub(in crate::runtime) fn interrupt(&mut self, trades: bool) {
        if matches!(
            (trades, &*self),
            (true, Volume::Trades(_)) | (false, Volume::Delta(_) | Volume::Cumulative { .. })
        ) {
            *self = Volume::Lost;
        }
    }
    pub(super) fn read(&mut self, leg: &Leg) -> Result<Option<f64>, &'static str> {
        match *self {
            Volume::Trades(total) | Volume::Delta(total) => return Ok(Some(total)),
            Volume::Cumulative { start, last, .. } => return Ok(Some(last - start)),
            Volume::Lost => return Err("市场成交量观测已中断"),
            Volume::Idle => {}
        }
        let q = leg
            .run
            .engine
            .quotes
            .get(leg.symbol())
            .ok_or("无市场量观测起点")?;
        *self = if q.volume_is_cumulative {
            let Some(n) = q.known_volume().filter(|n| *n >= 0.) else {
                *self = Volume::Lost;
                return Err("市场成交量缺失或累计量已重置");
            };
            Volume::Cumulative {
                start: n,
                last: n,
                time: q.timestamp,
            }
        } else if q.volume_known {
            Volume::Delta(0.)
        } else {
            // 确认订阅期间也会收到成交或断流，先记下本腿的观测起点。
            *self = Volume::Trades(0.);
            return Ok(None);
        };
        Ok(Some(0.))
    }
}
