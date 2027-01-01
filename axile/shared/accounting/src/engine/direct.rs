//! 自主交易只依赖合约规则、授权和账本。实例在信号到达前可以一直空仓等待。
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderSide {
    BuyOpen,
    SellOpen,
    BuyClose,
    SellClose,
}

impl OrderSide {
    pub fn buy(self) -> bool {
        matches!(self, Self::BuyOpen | Self::BuyClose)
    }
    pub fn closing(self) -> bool {
        matches!(self, Self::BuyClose | Self::SellClose)
    }
    pub fn from_order(buy: bool, closing: bool) -> Self {
        match (buy, closing) {
            (true, false) => Self::BuyOpen,
            (false, false) => Self::SellOpen,
            (true, true) => Self::BuyClose,
            (false, true) => Self::SellClose,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum OrderPrice {
    Limit(f64),
    Market { reference: f64 },
}

/// 合约由交易端口绑定，插件不能替换合约或指定别的实例。
#[derive(Clone, Copy, Debug)]
pub struct OrderRequest {
    pub side: OrderSide,
    pub quantity: f64,
    pub price: OrderPrice,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TradingLimits {
    /// 拆单前的单次委托上限。
    pub max_order: f64,
    /// 每个持仓方向的上限，包含未成交的开仓委托。
    pub max_position: f64,
}

pub struct DirectSpec {
    pub symbol: String,
    pub rules: Rules,
    pub limits: TradingLimits,
}

impl DirectSpec {
    pub(super) fn into_instance(self) -> LedgerResult<TradingInstance> {
        let Self {
            symbol,
            mut rules,
            limits,
        } = self;
        if symbol.trim().is_empty()
            || rules.clear
            || rules.side_targets.is_some()
            || rules.stock && (rules.dual || rules.offset)
            || rules
                .step
                .into_iter()
                .chain(rules.tick)
                .any(|v| !v.is_finite() || v <= 0.)
            || rules.offset && rules.close.is_none()
            || [limits.max_order, limits.max_position]
                .iter()
                .any(|v| !v.is_finite() || *v <= 0.)
        {
            return Err(invalid("自主交易的合约、规则或授权上限无效"));
        }
        if rules.stock || rules.offset {
            rules.step = Some(1.);
        }
        Ok(TradingInstance::new(
            symbol,
            rules,
            TradingPermission::Direct(limits),
            false,
        ))
    }
}

pub(super) struct DirectInstance {
    pub instance: TradingInstance,
    pub baseline: f64,
    done: bool,
}

pub(super) fn prepare(
    book: &Resident,
    specs: Vec<DirectSpec>,
    parallel: usize,
) -> LedgerResult<Vec<DirectInstance>> {
    if specs.is_empty()
        || specs.len() > parallel
        || !book.session.complete
        || book.session.basis.as_ref().is_none_or(|b| b.degraded)
    {
        return Err(invalid("自主交易需要完整账本和有效的并发合约范围"));
    }
    let mut symbols = HashSet::new();
    let mut instances = Vec::new();
    for spec in specs {
        let instance = spec.into_instance()?;
        let symbol = &instance.symbol;
        if !symbols.insert(symbol.clone()) {
            return Err(invalid("自主交易合约重复"));
        }
        book.check_submission(symbol)?;
        if book.session.has_active(symbol) {
            return Err(runtime("自主交易启动前需核清该合约旧单"));
        }
        instances.push(DirectInstance {
            baseline: book.net(symbol)?,
            instance,
            done: false,
        });
    }
    Ok(instances)
}

impl Driver {
    pub(super) fn drive_direct(
        &mut self,
        book: &mut Resident,
        now: f64,
        batch: &mut Batch,
    ) -> LedgerResult<bool> {
        if self.subscribed.is_none() {
            self.subscribed = Some(Stage::Direct);
            self.issue(
                book,
                Action::Subscribe(
                    self.direct
                        .iter()
                        .map(|d| d.instance.symbol.clone())
                        .collect(),
                ),
                batch,
            );
            return Ok(true);
        }
        for d in self.direct.iter_mut().filter(|d| !d.done) {
            let instance = &mut d.instance;
            if instance.orders.id == 0 {
                let id = book.ticket();
                instance.orders.id = id;
                batch.commands.push(Command {
                    ticket: id,
                    leg: id,
                    symbol: instance.symbol.clone(),
                    action: Action::Launch,
                });
            } else if instance.pending.is_some() {
                instance.resolve_waits(book, now, batch);
            } else if instance.progress(book, now, batch, None)? {
                instance.orders.id = 0;
                d.done = true;
            }
        }
        Ok(self.direct.iter().any(|d| !d.done))
    }
}

impl TradingInstance {
    pub(super) fn authorize_intent(
        &self,
        book: &Resident,
        intent: Intent,
    ) -> LedgerResult<(Intent, Option<OrderSide>)> {
        let TradingPermission::Direct(limits) = self.permission else {
            if matches!(intent, Intent::Direct(_)) {
                return Err(invalid("调仓和只减仓实例不能提交自主委托"));
            }
            return Ok((intent, None));
        };
        let (intent, side, quantity) = match intent {
            Intent::Direct(req) => {
                let (price, market) = match req.price {
                    OrderPrice::Limit(p) => (p, false),
                    OrderPrice::Market { reference } if reference.is_finite() && reference > 0. => {
                        (reference, true)
                    }
                    _ => return Err(invalid("市价委托需要有效参考价")),
                };
                (
                    Intent::Submit((Some(req.quantity), price, market, false)),
                    req.side,
                    req.quantity,
                )
            }
            Intent::Replace(handle, (requested, price, market, keep)) => {
                let side = book
                    .session
                    .execution
                    .owned
                    .values()
                    .find(|o| o.leg == self.orders.id && o.handle == handle)
                    .and_then(|o| o.direct)
                    .ok_or_else(|| invalid("改报必须沿用本实例原委托的方向和开平"))?;
                let quantity = match requested {
                    Some(q) => q,
                    None => book.order_view(self.orders.id, handle, false)?.2,
                };
                if !price.is_finite() || price <= 0. {
                    return Err(invalid("改报价格无效"));
                }
                if let Some(tick) = self.rules.tick.filter(|_| !market) {
                    if (price - crate::sizing::quantize(price, tick)?).abs() > tick * 1e-8 {
                        return Err(invalid("改报价格不符合最小价位"));
                    }
                }
                (
                    Intent::Replace(handle, (Some(quantity), price, market, keep)),
                    side,
                    quantity,
                )
            }
            Intent::Cancel(_) | Intent::PrepareReplace(_) => return Ok((intent, None)),
            _ => return Err(invalid("自主委托必须明确方向、开平和数量")),
        };
        if !quantity.is_finite()
            || quantity <= 0.
            || quantity > limits.max_order
            || self.rules.stock && !matches!(side, OrderSide::BuyOpen | OrderSide::SellClose)
        {
            return Err(invalid("自主委托方向或数量超出授权"));
        }
        Ok((intent, Some(side)))
    }
}
