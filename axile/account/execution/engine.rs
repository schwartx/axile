//! 执行命令在同一进程内传递。只有实际需要该命令的 I/O 适配器才提取载荷。
use super::facts::PyQuantities;
use axile_accounting::engine::{self, Command};
use pyo3::prelude::*;

#[pyclass(frozen, name = "OrderState", module = "axile.shared._native._trading")]
pub(super) struct PyOrderState {
    pub row: engine::OrderView,
}

super::facts::view! { PyOrderState {
    ids: Vec<String> = (0),
    status: str = (1),
    quantity: f64 = (2),
    filled_quantity: f64 = (3),
    pending: f64 = (4),
    price: f64 = (5),
    initial_price: f64 = (6),
}
    #[getter]
    fn filled(&self) -> bool {
        self.row.1 == "filled"
    }
}

#[pyclass(frozen, name = "Progress", module = "axile.shared._native._trading")]
pub(super) struct PyProgress {
    pub row: engine::PositionView,
}

// 持仓和可用量取自同一轮计算。只读进度时无须构造单独的持仓对象。
super::facts::view! { PyProgress {
    setup: (f64, f64, f64, bool, bool, bool) = (1),
    filled: f64 = (2,0),
    pending: f64 = (2,1),
    remaining: f64 = (2,2),
    available: f64 = (2,3),
    finished: bool = (2,4),
}
    #[getter]
    fn position(&self) -> Option<PyQuantities> {
        self.row.0.map(|row| PyQuantities { row })
    }
}

// 算法启动和完成回调共享同一个命令。
#[pyclass(frozen)]
pub(super) struct PyCommand {
    pub command: std::sync::Arc<Command>,
    pub feed: super::feed::SharedFeed,
}
