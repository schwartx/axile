//! Daily replay point shared by the staged ledger and contribution analysis.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Point {
    pub(crate) account_daily_return: Option<f64>,
    pub(crate) account_equity: Option<f64>,
    pub(crate) account_return: Option<f64>,
    #[serde(rename = "day")]
    pub(crate) date: String,
    pub(crate) difference: Option<f64>,
    pub(crate) execution_id: Option<String>,
    #[serde(rename = "observed_at_us")]
    pub(crate) observed_at: i64,
    pub(crate) portfolio_daily_return: Option<f64>,
    pub(crate) portfolio_return: Option<f64>,
    pub(crate) record_id: Option<i64>,
    pub(crate) sizing_fallback: bool,
    pub(crate) target_portfolio_daily_return: Option<f64>,
    pub(crate) target_portfolio_return: Option<f64>,
}
