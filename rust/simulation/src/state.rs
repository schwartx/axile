//! 持久化仍使用原来的 wallet、legs 和今昨均价格式，运行期间只保存一个账本。
use super::{side_suffix, Map};
use axile_accounting::{AccountLedger, AveragePosition, Leg as LedgerLeg};
use serde::{
    de::{Error as _, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

pub(super) type Leg = LedgerLeg<Simulation, AveragePosition>;
pub(super) type DepthUsed = Map<(i64, f64, f64)>;

pub(super) struct Simulation {
    pub key: String,
    pub mark: f64,
    pub isolated: Option<f64>,
    pub pending: bool,
    pub time: i64,
    pub day: String,
}

#[derive(Deserialize)]
#[serde(from = "SavedState")]
pub(crate) struct State {
    pub(super) ledger: AccountLedger<Simulation, AveragePosition>,
    pub(super) consumed: DepthUsed,
    pub(super) delivered: Vec<String>,
}

#[derive(Deserialize)]
struct SavedState {
    wallet: f64,
    #[serde(deserialize_with = "read_legs")]
    legs: Vec<Leg>,
    #[serde(default)]
    consumed: DepthUsed,
    #[serde(default)]
    delivered: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "python", derive(pyo3::IntoPyObject))]
struct SavedLeg<S> {
    symbol: S,
    sign: i8,
    qty: f64,
    basis: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yesterday_basis: Option<f64>,
    mark: f64,
    #[serde(default)]
    today: f64,
    #[serde(default)]
    isolated: Option<f64>,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    day: S,
}

// 直接从持久化映射恢复连续持仓，避免先构建临时 BTreeMap 再复制到向量。
fn read_legs<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Leg>, D::Error> {
    struct Legs;
    impl<'de> Visitor<'de> for Legs {
        type Value = Vec<Leg>;
        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            fmt.write_str("持仓映射")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut rows: M) -> Result<Vec<Leg>, M::Error> {
            let mut legs = Vec::with_capacity(rows.size_hint().unwrap_or_default());
            while let Some((key, leg)) = rows.next_entry::<String, SavedLeg<String>>()? {
                if leg.qty <= 0.
                    || leg.today < 0.
                    || leg.today > leg.qty + 1e-8
                    || leg.basis <= 0.
                    || leg.yesterday_basis.is_some_and(|v| v <= 0.)
                    || !matches!(leg.sign, 1 | -1)
                    || key.strip_suffix(side_suffix(leg.sign)) != Some(leg.symbol.as_str())
                {
                    return Err(M::Error::custom(format!(
                        "{key} 持仓、行情时间或保证金模式与上次账本不一致"
                    )));
                }
                legs.push(Leg {
                    symbol: leg.symbol,
                    sign: leg.sign,
                    position: AveragePosition {
                        qty: leg.qty,
                        today: leg.today,
                        basis: leg.basis,
                        yesterday_basis: leg.yesterday_basis,
                    },
                    data: Simulation {
                        key,
                        mark: leg.mark,
                        isolated: leg.isolated,
                        pending: leg.pending,
                        time: leg.time,
                        day: leg.day,
                    },
                });
            }
            legs.sort_unstable_by(|a, b| a.data.key.cmp(&b.data.key));
            Ok(legs)
        }
    }
    input.deserialize_map(Legs)
}

impl From<SavedState> for State {
    fn from(saved: SavedState) -> Self {
        Self {
            ledger: AccountLedger::new(saved.wallet, saved.legs),
            consumed: saved.consumed,
            delivered: saved.delivered,
        }
    }
}

impl State {
    // 保留原先按持仓键排序的撮合和风险检查顺序。
    pub(super) fn index(&self, key: &str) -> std::result::Result<usize, usize> {
        self.ledger
            .legs
            .binary_search_by(|leg| leg.data.key.as_str().cmp(key))
    }

    pub(super) fn get(&self, key: &str) -> Option<&Leg> {
        self.index(key).ok().map(|i| &self.ledger.legs[i])
    }
}

impl<'a> From<&'a Leg> for SavedLeg<&'a str> {
    fn from(leg: &'a Leg) -> Self {
        let p = &leg.position;
        Self {
            symbol: &leg.symbol,
            sign: leg.sign,
            qty: p.qty,
            basis: p.basis,
            yesterday_basis: p.yesterday_basis,
            mark: leg.data.mark,
            today: p.today,
            isolated: leg.data.isolated,
            pending: leg.data.pending,
            time: leg.data.time,
            day: &leg.data.day,
        }
    }
}

impl Serialize for State {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        struct Legs<'a>(&'a [Leg]);
        impl Serialize for Legs<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map(
                    self.0
                        .iter()
                        .map(|leg| (&leg.data.key, SavedLeg::from(leg))),
                )
            }
        }
        let mut state = serializer.serialize_struct("State", 4)?;
        state.serialize_field("wallet", &self.ledger.balance)?;
        state.serialize_field("legs", &Legs(&self.ledger.legs))?;
        state.serialize_field("consumed", &self.consumed)?;
        state.serialize_field("delivered", &self.delivered)?;
        state.end()
    }
}

// 已消耗深度沿用列表格式，纯今仓或纯昨仓省略昨仓均价。
#[cfg(feature = "python")]
impl<'py> pyo3::IntoPyObject<'py> for &State {
    type Target = pyo3::types::PyDict;
    type Output = pyo3::Bound<'py, Self::Target>;
    type Error = pyo3::PyErr;

    fn into_pyobject(self, py: pyo3::Python<'py>) -> pyo3::PyResult<Self::Output> {
        use pyo3::types::{PyDict, PyDictMethods, PyTupleMethods};
        let legs = PyDict::new(py);
        for leg in &self.ledger.legs {
            let saved = SavedLeg::from(leg);
            let mixed = saved.yesterday_basis.is_some();
            let row = saved.into_pyobject(py)?;
            if !mixed {
                row.del_item("yesterday_basis")?;
            }
            legs.set_item(&leg.data.key, row)?;
        }
        let consumed = PyDict::new(py);
        for (symbol, entry) in &self.consumed {
            consumed.set_item(symbol, entry.into_pyobject(py)?.to_list())?;
        }
        let state = PyDict::new(py);
        state.set_item("wallet", self.ledger.balance)?;
        state.set_item("legs", legs)?;
        state.set_item("consumed", consumed)?;
        state.set_item("delivered", &self.delivered)?;
        Ok(state)
    }
}
