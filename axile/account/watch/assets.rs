//! 资产观测按原始行比较，只有变化行需要生成协议对象。持仓顺序变化时发送完整快照。
use super::Rows;
use crate::runtime::{
    ledger::{snapshot::live_position, Ledger},
    pb, Error, Result,
};
use axile_accounting::{assets::Detail, resident::PositionRow};
use std::sync::Arc;

#[derive(Default)]
pub(super) enum Source {
    #[default]
    Empty,
    Basis(Arc<Vec<Detail>>),
    Live(u64, Vec<Detail>),
}

impl Source {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Basis(v) => v.len(),
            Self::Live(_, v) => v.len(),
        }
    }
}

impl Rows {
    pub(super) fn assets(&mut self, ledger: &Ledger) -> Result<pb::AccountAssets> {
        let book = ledger.lock();
        let (basis, mut header) = book.asset_basis(None)?;
        let missing = || Error::unavailable("账户持仓尚未核清");
        let changes = if book.basis_current() {
            if !book.readable(None) {
                return Err(missing());
            }
            let current = basis.shared_details();
            drop(book);
            self.observed(current)
        } else {
            let rows = book.position_rows(None).ok_or_else(missing)?;
            let changes = self.projected(book.layout().ok_or_else(missing)?, rows);
            header.2 = (self.assets.len() == 0).then_some(0.);
            changes
        };
        Ledger::wire_assets(header, changes)
    }

    fn observed(&mut self, current: Arc<Vec<Detail>>) -> Vec<Detail> {
        let previous = std::mem::replace(&mut self.assets, Source::Basis(current.clone()));
        if let Source::Basis(old) = previous {
            if Arc::ptr_eq(&old, &current) {
                self.indices = Some(Vec::new());
                return Vec::new();
            }
            if old.len() == current.len()
                && old
                    .iter()
                    .zip(current.iter())
                    .all(|(a, b)| a.0 == b.0 && a.1 == b.1)
            {
                self.indices = Some(Vec::new());
                return old
                    .iter()
                    .zip(current.iter())
                    .enumerate()
                    .filter_map(|(i, (a, b))| {
                        if a == b {
                            return None;
                        }
                        self.index(i);
                        Some(b.clone())
                    })
                    .collect();
            }
        }
        self.reset = true;
        current.as_ref().clone()
    }

    fn projected<'a>(
        &mut self,
        layout: u64,
        rows: impl Iterator<Item = PositionRow<'a>>,
    ) -> Vec<Detail> {
        if let Source::Live(previous, old) = &mut self.assets {
            // LiveLedger 在新增、移除、清仓或重建基准时更换布局代次。
            if layout == *previous {
                let mut indices = Vec::new();
                let mut changed = Vec::new();
                for (i, (r, p)) in rows.into_iter().zip(old).enumerate() {
                    let (_, _, volume, today, cost, frozen, _, free, avg, unit) = r;
                    if (volume, today, cost, Some(frozen), free, avg, unit)
                        != (p.2, p.8 .0 .0, p.8 .0 .1, p.8 .4, p.3, p.5, p.8 .0 .4)
                    {
                        *p = live_position(r);
                        indices.push(i as u32);
                        changed.push(p.clone());
                    }
                }
                self.indices = Some(indices);
                return changed;
            }
        }
        let all: Vec<_> = rows.into_iter().map(live_position).collect();
        self.assets = Source::Live(layout, all.clone());
        self.reset = true;
        all
    }
}
