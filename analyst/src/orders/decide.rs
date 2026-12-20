//! The one decision function: a company's limits and a parsed announcement in,
//! buy or not out. The history checks replay it over past orders and the live
//! path calls it on each new one, so the two cannot differ.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::money::{Currency, Money};
use super::parse::{NoCapacity, NoValue, Order, OrderKind, Parsed};

/// A fixed exchange rate from one order currency to the limits' currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FxRate {
    /// The order currency the rate converts from.
    pub from: Currency,
    /// Units of the limits' currency per unit of `from`, as a decimal string.
    #[serde(with = "super::money::decimal_string")]
    pub rate: Decimal,
    /// The date the rate is from.
    pub as_of: NaiveDate,
    /// Where it was read.
    pub source: String,
}

/// The unit a company's limits are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitUnit {
    /// An order's value, in the limits' currency.
    Money,
    /// An order's capacity, in MW (NEX-364): for companies whose orders state
    /// the rated power sold rather than a value, such as wind turbine makers.
    CapacityMw,
}

impl LimitUnit {
    /// The unit as stored in `order_limit_versions.unit` and shown.
    pub fn as_str(&self) -> &'static str {
        match self {
            LimitUnit::Money => "money",
            LimitUnit::CapacityMw => "capacity_mw",
        }
    }

    /// The unit named `name` (`money`, `capacity_mw`).
    pub fn parse(name: &str) -> Option<LimitUnit> {
        match name {
            "money" => Some(LimitUnit::Money),
            "capacity_mw" => Some(LimitUnit::CapacityMw),
            _ => None,
        }
    }
}

/// Limits on an order's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoneyLimits {
    /// The currency of the limits, normally the company's reporting currency.
    pub currency: Currency,
    /// Buy when a `firm` order is worth at least this.
    pub min_firm_value: Decimal,
    /// The same for `framework` orders; `None`: never buy on those.
    pub min_framework_value: Option<Decimal>,
    /// Fixed rates from other order currencies to `currency`.
    pub fx_rates: Vec<FxRate>,
}

/// Limits on an order's capacity, in MW.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityLimits {
    /// Buy when a `firm` order is at least this many MW.
    pub min_firm_capacity_mw: Decimal,
    /// The same for `framework` orders; `None`: never buy on those.
    pub min_framework_capacity_mw: Option<Decimal>,
}

/// What a company's limits measure an order by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitSize {
    /// Its value.
    Money(MoneyLimits),
    /// Its capacity.
    CapacityMw(CapacityLimits),
}

/// The limits of one company, as one version stores them. In JSON they are
/// flat: `unit` (`money` when absent), then `currency`, `min_firm_value`,
/// `min_framework_value` and `fx_rates` for money, or `min_firm_capacity_mw`
/// and `min_framework_capacity_mw` for capacity; mixing the two is an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LimitsWire", into = "LimitsWire")]
pub struct Limits {
    /// What orders are measured by, and the minimum of each kind.
    pub size: LimitSize,
    /// How long to hold, in trading minutes (capped at the session close).
    pub hold_minutes: u32,
}

/// [`Limits`] as written in JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LimitsWire {
    /// `money` (the default) or `capacity_mw`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<LimitUnit>,
    /// Money only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<Currency>,
    /// Money only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::money::optional_decimal_string"
    )]
    pub min_firm_value: Option<Decimal>,
    /// Money only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::money::optional_decimal_string"
    )]
    pub min_framework_value: Option<Decimal>,
    /// Money only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx_rates: Option<Vec<FxRate>>,
    /// Capacity only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::money::optional_decimal_string"
    )]
    pub min_firm_capacity_mw: Option<Decimal>,
    /// Capacity only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::money::optional_decimal_string"
    )]
    pub min_framework_capacity_mw: Option<Decimal>,
    /// Both.
    pub hold_minutes: u32,
}

impl TryFrom<LimitsWire> for Limits {
    type Error = String;

    fn try_from(wire: LimitsWire) -> Result<Limits, String> {
        let unit = wire.unit.unwrap_or(LimitUnit::Money);
        let size = match unit {
            LimitUnit::Money => {
                if wire.min_firm_capacity_mw.is_some() || wire.min_framework_capacity_mw.is_some() {
                    return Err("capacity limits need unit capacity_mw".to_owned());
                }
                LimitSize::Money(MoneyLimits {
                    currency: wire
                        .currency
                        .ok_or_else(|| "money limits need a currency".to_owned())?,
                    min_firm_value: wire
                        .min_firm_value
                        .ok_or_else(|| "money limits need min_firm_value".to_owned())?,
                    min_framework_value: wire.min_framework_value,
                    fx_rates: wire.fx_rates.unwrap_or_default(),
                })
            }
            LimitUnit::CapacityMw => {
                if wire.currency.is_some()
                    || wire.min_firm_value.is_some()
                    || wire.min_framework_value.is_some()
                    || wire.fx_rates.as_ref().is_some_and(|r| !r.is_empty())
                {
                    return Err("capacity limits take no currency, value or fx_rates".to_owned());
                }
                LimitSize::CapacityMw(CapacityLimits {
                    min_firm_capacity_mw: wire
                        .min_firm_capacity_mw
                        .ok_or_else(|| "capacity limits need min_firm_capacity_mw".to_owned())?,
                    min_framework_capacity_mw: wire.min_framework_capacity_mw,
                })
            }
        };
        Ok(Limits {
            size,
            hold_minutes: wire.hold_minutes,
        })
    }
}

impl From<Limits> for LimitsWire {
    fn from(limits: Limits) -> LimitsWire {
        let mut wire = LimitsWire {
            unit: Some(limits.unit()),
            hold_minutes: limits.hold_minutes,
            ..LimitsWire::default()
        };
        match limits.size {
            LimitSize::Money(m) => {
                wire.currency = Some(m.currency);
                wire.min_firm_value = Some(m.min_firm_value);
                wire.min_framework_value = m.min_framework_value;
                wire.fx_rates = Some(m.fx_rates);
            }
            LimitSize::CapacityMw(c) => {
                wire.min_firm_capacity_mw = Some(c.min_firm_capacity_mw);
                wire.min_framework_capacity_mw = c.min_framework_capacity_mw;
            }
        }
        wire
    }
}

impl Limits {
    /// Money limits.
    pub fn money(
        currency: Currency,
        min_firm_value: Decimal,
        min_framework_value: Option<Decimal>,
        hold_minutes: u32,
        fx_rates: Vec<FxRate>,
    ) -> Limits {
        Limits {
            size: LimitSize::Money(MoneyLimits {
                currency,
                min_firm_value,
                min_framework_value,
                fx_rates,
            }),
            hold_minutes,
        }
    }

    /// Capacity limits, in MW.
    pub fn capacity(
        min_firm_capacity_mw: Decimal,
        min_framework_capacity_mw: Option<Decimal>,
        hold_minutes: u32,
    ) -> Limits {
        Limits {
            size: LimitSize::CapacityMw(CapacityLimits {
                min_firm_capacity_mw,
                min_framework_capacity_mw,
            }),
            hold_minutes,
        }
    }

    /// The unit of the limits.
    pub fn unit(&self) -> LimitUnit {
        match self.size {
            LimitSize::Money(_) => LimitUnit::Money,
            LimitSize::CapacityMw(_) => LimitUnit::CapacityMw,
        }
    }

    /// The limits' currency; `None` for capacity limits.
    pub fn currency(&self) -> Option<Currency> {
        match &self.size {
            LimitSize::Money(m) => Some(m.currency),
            LimitSize::CapacityMw(_) => None,
        }
    }

    /// The fixed rates; empty for capacity limits.
    pub fn fx_rates(&self) -> &[FxRate] {
        match &self.size {
            LimitSize::Money(m) => &m.fx_rates,
            LimitSize::CapacityMw(_) => &[],
        }
    }

    /// The firm limit, in the limits' unit.
    pub fn min_firm(&self) -> Decimal {
        match &self.size {
            LimitSize::Money(m) => m.min_firm_value,
            LimitSize::CapacityMw(c) => c.min_firm_capacity_mw,
        }
    }

    /// The framework limit, in the limits' unit; `None`: never bought.
    pub fn min_framework(&self) -> Option<Decimal> {
        match &self.size {
            LimitSize::Money(m) => m.min_framework_value,
            LimitSize::CapacityMw(c) => c.min_framework_capacity_mw,
        }
    }

    /// The limit for an order of `kind`; `None` for a kind never bought.
    pub fn limit_for(&self, kind: OrderKind) -> Option<Decimal> {
        match kind {
            OrderKind::Firm => Some(self.min_firm()),
            OrderKind::Framework => self.min_framework(),
            OrderKind::Option | OrderKind::Intent | OrderKind::Negative => None,
        }
    }

    /// `money` in the limits' currency, with the fixed rate when it is in
    /// another; `None` when there is no rate for its currency, or the limits
    /// are in capacity.
    pub fn convert(&self, money: Money) -> Option<Decimal> {
        let LimitSize::Money(m) = &self.size else {
            return None;
        };
        if money.currency == m.currency {
            return Some(money.amount);
        }
        let rate = m.fx_rates.iter().find(|r| r.from == money.currency)?;
        money.amount.checked_mul(rate.rate)
    }

    /// The order's size in the limits' unit, or why there is none.
    pub fn size_of(&self, order: &Order) -> Result<Decimal, Undetermined> {
        match &self.size {
            LimitSize::Money(_) => {
                let value = order.value.ok_or(Undetermined::NoValue(
                    order.reason.unwrap_or(NoValue::NoAmount),
                ))?;
                self.convert(value).ok_or(Undetermined::NoFxRate)
            }
            LimitSize::CapacityMw(_) => {
                order.capacity.map(|c| c.mw).ok_or(Undetermined::NoCapacity(
                    order
                        .capacity_reason
                        .unwrap_or(NoCapacity::NoCapacityFigure),
                ))
            }
        }
    }
}

/// Why an announcement is not bought.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoBuy {
    /// The announcement is not an order.
    NotAnOrder,
    /// An `option`, `intent` or `negative` order: never bought.
    KindNotBought,
    /// A `framework` order, and the limits buy none (`min_framework_value` empty).
    FrameworkNotBought,
    /// The order is smaller than the limit.
    BelowLimit,
}

impl NoBuy {
    /// The reason as stored and logged.
    pub fn as_str(&self) -> &'static str {
        match self {
            NoBuy::NotAnOrder => "not_an_order",
            NoBuy::KindNotBought => "kind_not_bought",
            NoBuy::FrameworkNotBought => "framework_not_bought",
            NoBuy::BelowLimit => "below_limit",
        }
    }
}

/// Why the decision cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undetermined {
    /// The order's value could not be read (the parser's reason).
    NoValue(NoValue),
    /// The order is in a currency the limits have no rate for.
    NoFxRate,
    /// The limits are in capacity and the order's capacity could not be read
    /// (the parser's reason).
    NoCapacity(NoCapacity),
}

impl Undetermined {
    /// The reason as stored and logged.
    pub fn as_str(&self) -> &'static str {
        match self {
            Undetermined::NoValue(_) => "no_value",
            Undetermined::NoFxRate => "no_fx_rate",
            Undetermined::NoCapacity(_) => "no_capacity",
        }
    }
}

/// The decision on one announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    /// Buy: the order is at least the limit of its kind.
    Buy {
        /// The order's size in the limits' unit: its value in the limits'
        /// currency, or its capacity in MW.
        #[serde(with = "super::money::decimal_string")]
        value: Decimal,
    },
    /// Do not buy.
    NoBuy {
        /// Why.
        reason: NoBuy,
    },
    /// Cannot tell; nothing is bought.
    Undetermined {
        /// Why.
        reason: Undetermined,
    },
}

impl Decision {
    /// True for [`Decision::Buy`].
    pub fn is_buy(&self) -> bool {
        matches!(self, Decision::Buy { .. })
    }
}

/// Decides on `parsed` with `limits`. A value (or capacity) exactly at the
/// limit is a buy; `option`, `intent` and `negative` orders are never bought.
pub fn decide(limits: &Limits, parsed: &Parsed) -> Decision {
    let order = match parsed {
        Parsed::NotAnOrder => {
            return Decision::NoBuy {
                reason: NoBuy::NotAnOrder,
            }
        }
        Parsed::Order(order) => order,
    };
    let limit = match order.kind {
        OrderKind::Firm => limits.min_firm(),
        OrderKind::Framework => match limits.min_framework() {
            Some(limit) => limit,
            None => {
                return Decision::NoBuy {
                    reason: NoBuy::FrameworkNotBought,
                }
            }
        },
        OrderKind::Option | OrderKind::Intent | OrderKind::Negative => {
            return Decision::NoBuy {
                reason: NoBuy::KindNotBought,
            }
        }
    };
    let value = match limits.size_of(order) {
        Ok(value) => value,
        Err(reason) => return Decision::Undetermined { reason },
    };
    if value >= limit {
        Decision::Buy { value }
    } else {
        Decision::NoBuy {
            reason: NoBuy::BelowLimit,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::super::parse::{NoCapacity, Order};
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    fn limits() -> Limits {
        Limits::money(
            Currency::SEK,
            d("20000000"),
            None,
            120,
            vec![FxRate {
                from: Currency::EUR,
                rate: d("11.5"),
                as_of: NaiveDate::from_ymd_opt(2026, 12, 1).expect("date"),
                source: "test".into(),
            }],
        )
    }

    fn mw_limits(framework: Option<&str>) -> Limits {
        Limits::capacity(d("250"), framework.map(d), 120)
    }

    fn mw_order(kind: OrderKind, mw: Option<&str>) -> Parsed {
        Parsed::Order(Order {
            kind,
            value: None,
            evidence: None,
            reason: Some(NoValue::NoAmount),
            capacity: mw.map(|mw| super::super::Capacity { mw: d(mw) }),
            capacity_evidence: None,
            capacity_reason: mw.is_none().then_some(NoCapacity::AmbiguousCapacity),
        })
    }

    fn order(kind: OrderKind, value: Option<(&str, Currency)>) -> Parsed {
        Parsed::Order(Order {
            kind,
            value: value.map(|(amount, currency)| Money {
                amount: d(amount),
                currency,
            }),
            evidence: None,
            reason: value.is_none().then_some(NoValue::AmbiguousValue),
            capacity: None,
            capacity_evidence: None,
            capacity_reason: Some(NoCapacity::NoCapacityFigure),
        })
    }

    #[test]
    fn a_value_at_the_limit_is_a_buy() {
        let decision = decide(
            &limits(),
            &order(OrderKind::Firm, Some(("20000000", Currency::SEK))),
        );
        assert_eq!(
            decision,
            Decision::Buy {
                value: d("20000000")
            }
        );
        let decision = decide(
            &limits(),
            &order(OrderKind::Firm, Some(("19999999.99", Currency::SEK))),
        );
        assert_eq!(
            decision,
            Decision::NoBuy {
                reason: NoBuy::BelowLimit
            }
        );
    }

    #[test]
    fn foreign_orders_use_the_fixed_rate() {
        let decision = decide(
            &limits(),
            &order(OrderKind::Firm, Some(("2000000", Currency::EUR))),
        );
        assert_eq!(
            decision,
            Decision::Buy {
                value: d("23000000.0")
            }
        );
        let decision = decide(
            &limits(),
            &order(OrderKind::Firm, Some(("2000000", Currency::USD))),
        );
        assert_eq!(
            decision,
            Decision::Undetermined {
                reason: Undetermined::NoFxRate
            }
        );
    }

    #[test]
    fn kinds_that_are_never_bought() {
        for kind in [OrderKind::Option, OrderKind::Intent, OrderKind::Negative] {
            let decision = decide(&limits(), &order(kind, Some(("900000000", Currency::SEK))));
            assert_eq!(
                decision,
                Decision::NoBuy {
                    reason: NoBuy::KindNotBought
                }
            );
        }
        assert_eq!(
            decide(&limits(), &Parsed::NotAnOrder),
            Decision::NoBuy {
                reason: NoBuy::NotAnOrder
            }
        );
    }

    #[test]
    fn frameworks_need_their_own_limit() {
        let framework = order(OrderKind::Framework, Some(("50000000", Currency::SEK)));
        assert_eq!(
            decide(&limits(), &framework),
            Decision::NoBuy {
                reason: NoBuy::FrameworkNotBought
            }
        );
        let mut with = limits();
        if let LimitSize::Money(m) = &mut with.size {
            m.min_framework_value = Some(d("40000000"));
        }
        assert!(decide(&with, &framework).is_buy());
    }

    #[test]
    fn no_value_is_undetermined() {
        assert_eq!(
            decide(&limits(), &order(OrderKind::Firm, None)),
            Decision::Undetermined {
                reason: Undetermined::NoValue(NoValue::AmbiguousValue)
            }
        );
    }

    #[test]
    fn limits_round_trip_as_json() {
        let json = serde_json::to_value(limits()).expect("json");
        assert_eq!(json["min_firm_value"], "20000000");
        assert_eq!(json["fx_rates"][0]["rate"], "11.5");
        let back: Limits = serde_json::from_value(json).expect("back");
        assert_eq!(back, limits());
    }

    #[test]
    fn capacity_limits_decide_on_megawatts() {
        let limits = mw_limits(None);
        assert_eq!(
            decide(&limits, &mw_order(OrderKind::Firm, Some("293"))),
            Decision::Buy { value: d("293") }
        );
        assert_eq!(
            decide(&limits, &mw_order(OrderKind::Firm, Some("250"))),
            Decision::Buy { value: d("250") },
            "a capacity exactly at the limit is a buy"
        );
        assert_eq!(
            decide(&limits, &mw_order(OrderKind::Firm, Some("68"))),
            Decision::NoBuy {
                reason: NoBuy::BelowLimit
            }
        );
        assert_eq!(
            decide(&limits, &mw_order(OrderKind::Framework, Some("900"))),
            Decision::NoBuy {
                reason: NoBuy::FrameworkNotBought
            }
        );
        assert!(decide(
            &mw_limits(Some("500")),
            &mw_order(OrderKind::Framework, Some("900"))
        )
        .is_buy());
        assert_eq!(
            decide(&limits, &mw_order(OrderKind::Intent, Some("1200"))),
            Decision::NoBuy {
                reason: NoBuy::KindNotBought
            }
        );
    }

    #[test]
    fn an_order_with_only_a_value_is_undetermined_under_capacity_limits() {
        let decision = decide(
            &mw_limits(None),
            &order(OrderKind::Firm, Some(("900000000", Currency::SEK))),
        );
        assert_eq!(
            decision,
            Decision::Undetermined {
                reason: Undetermined::NoCapacity(NoCapacity::NoCapacityFigure)
            }
        );
        assert_eq!(decision_reason(&decision), "no_capacity");
        assert_eq!(
            decide(&mw_limits(None), &mw_order(OrderKind::Firm, None)),
            Decision::Undetermined {
                reason: Undetermined::NoCapacity(NoCapacity::AmbiguousCapacity)
            }
        );
        assert_eq!(
            decide(&limits(), &mw_order(OrderKind::Firm, Some("900"))),
            Decision::Undetermined {
                reason: Undetermined::NoValue(NoValue::NoAmount)
            },
            "money limits never use a capacity"
        );
    }

    fn decision_reason(decision: &Decision) -> &'static str {
        match decision {
            Decision::Undetermined { reason } => reason.as_str(),
            _ => "",
        }
    }

    #[test]
    fn capacity_limits_round_trip_and_reject_a_currency() {
        let json = serde_json::to_value(mw_limits(Some("500"))).expect("json");
        assert_eq!(json["unit"], "capacity_mw");
        assert_eq!(json["min_firm_capacity_mw"], "250");
        assert_eq!(json["min_framework_capacity_mw"], "500");
        assert!(json.get("currency").is_none());
        let back: Limits = serde_json::from_value(json).expect("back");
        assert_eq!(back, mw_limits(Some("500")));
        let mixed = serde_json::json!({
            "unit": "capacity_mw", "currency": "DKK", "min_firm_capacity_mw": "250",
            "hold_minutes": 60
        });
        assert!(serde_json::from_value::<Limits>(mixed).is_err());
        let no_unit = serde_json::json!({"min_firm_capacity_mw": "250", "hold_minutes": 60});
        assert!(serde_json::from_value::<Limits>(no_unit).is_err());
        let money =
            serde_json::json!({"currency": "SEK", "min_firm_value": "1", "hold_minutes": 60});
        assert_eq!(
            serde_json::from_value::<Limits>(money)
                .expect("money")
                .unit(),
            LimitUnit::Money
        );
    }
}
