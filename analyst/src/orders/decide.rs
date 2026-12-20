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

/// The unit of a company's limits: a currency for limits on an order's
/// value, or `MW` for limits on its capacity (NEX-364), for companies whose
/// orders state the rated power sold rather than a value. Written as the
/// currency's ISO code or `MW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LimitUnit {
    /// An order's value in this currency.
    Currency(Currency),
    /// An order's capacity in MW.
    Mw,
}

impl LimitUnit {
    /// The unit as stored and shown: `SEK`, `DKK`, ... or `MW`.
    pub fn as_str(&self) -> &str {
        match self {
            LimitUnit::Currency(currency) => currency.as_str(),
            LimitUnit::Mw => "MW",
        }
    }

    /// The unit written `code`: `MW`, or a currency's ISO code.
    pub fn parse(code: &str) -> Option<LimitUnit> {
        if code == "MW" {
            return Some(LimitUnit::Mw);
        }
        Currency::new(code).map(LimitUnit::Currency)
    }

    /// The currency, for a unit that is one.
    pub fn currency(&self) -> Option<Currency> {
        match self {
            LimitUnit::Currency(currency) => Some(*currency),
            LimitUnit::Mw => None,
        }
    }
}

impl std::fmt::Display for LimitUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for LimitUnit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LimitUnit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<LimitUnit, D::Error> {
        let code = String::deserialize(deserializer)?;
        LimitUnit::parse(&code).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "'{code}' is not a unit: an ISO currency code like SEK, or MW"
            ))
        })
    }
}

/// The limits of one company, as one version stores them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// The unit of the limits: normally the company's reporting currency, or
    /// `MW` for a company whose orders state a capacity. `currency` is read
    /// as the same field, for proposals written before NEX-364.
    #[serde(alias = "currency")]
    pub unit: LimitUnit,
    /// Buy when a `firm` order is at least this big, in `unit`.
    #[serde(with = "super::money::decimal_string")]
    pub min_firm_value: Decimal,
    /// The same for `framework` orders; `None`: never buy on those.
    #[serde(default, with = "super::money::optional_decimal_string")]
    pub min_framework_value: Option<Decimal>,
    /// How long to hold, in trading minutes (capped at the session close).
    pub hold_minutes: u32,
    /// Fixed rates from other order currencies to `unit`; none for `MW`.
    #[serde(default)]
    pub fx_rates: Vec<FxRate>,
}

impl Limits {
    /// Limits on an order's value in `currency`.
    pub fn money(
        currency: Currency,
        min_firm_value: Decimal,
        min_framework_value: Option<Decimal>,
        hold_minutes: u32,
        fx_rates: Vec<FxRate>,
    ) -> Limits {
        Limits {
            unit: LimitUnit::Currency(currency),
            min_firm_value,
            min_framework_value,
            hold_minutes,
            fx_rates,
        }
    }

    /// Limits on an order's capacity, in MW.
    pub fn capacity(
        min_firm_value: Decimal,
        min_framework_value: Option<Decimal>,
        hold_minutes: u32,
    ) -> Limits {
        Limits {
            unit: LimitUnit::Mw,
            min_firm_value,
            min_framework_value,
            hold_minutes,
            fx_rates: Vec::new(),
        }
    }

    /// The limits' currency; `None` for limits in MW.
    pub fn currency(&self) -> Option<Currency> {
        self.unit.currency()
    }

    /// The limit for an order of `kind`; `None` for a kind never bought.
    pub fn limit_for(&self, kind: OrderKind) -> Option<Decimal> {
        match kind {
            OrderKind::Firm => Some(self.min_firm_value),
            OrderKind::Framework => self.min_framework_value,
            OrderKind::Option | OrderKind::Intent | OrderKind::Negative => None,
        }
    }

    /// `money` in the limits' currency, with the fixed rate when it is in
    /// another; `None` when there is no rate for its currency, or the limits
    /// are in MW.
    pub fn convert(&self, money: Money) -> Option<Decimal> {
        let currency = self.currency()?;
        if money.currency == currency {
            return Some(money.amount);
        }
        let rate = self.fx_rates.iter().find(|r| r.from == money.currency)?;
        money.amount.checked_mul(rate.rate)
    }

    /// The order's size in the limits' unit, or why there is none: its value
    /// for limits in a currency, its capacity for limits in MW.
    pub fn size_of(&self, order: &Order) -> Result<Decimal, Undetermined> {
        match self.unit {
            LimitUnit::Currency(_) => {
                let value = order.value.ok_or(Undetermined::NoValue(
                    order.reason.unwrap_or(NoValue::NoAmount),
                ))?;
                self.convert(value).ok_or(Undetermined::NoFxRate)
            }
            LimitUnit::Mw => order.capacity.map(|c| c.mw).ok_or(Undetermined::NoCapacity(
                order
                    .capacity_reason
                    .unwrap_or(NoCapacity::NoCapacityFigure),
            )),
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
        OrderKind::Firm => limits.min_firm_value,
        OrderKind::Framework => match limits.min_framework_value {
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
        with.min_framework_value = Some(d("40000000"));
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
    fn the_unit_is_a_currency_or_mw() {
        let json = serde_json::to_value(mw_limits(Some("500"))).expect("json");
        assert_eq!(json["unit"], "MW");
        assert_eq!(json["min_firm_value"], "250");
        assert_eq!(json["min_framework_value"], "500");
        let back: Limits = serde_json::from_value(json).expect("back");
        assert_eq!(back, mw_limits(Some("500")));
        assert_eq!(serde_json::to_value(limits()).expect("json")["unit"], "SEK");
        let old = serde_json::json!({"currency": "SEK", "min_firm_value": "1", "hold_minutes": 60});
        assert_eq!(
            serde_json::from_value::<Limits>(old)
                .expect("currency is read as the unit")
                .unit,
            LimitUnit::Currency(Currency::SEK)
        );
        for bad in ["mw", "GW", "kronor", ""] {
            let json = serde_json::json!({"unit": bad, "min_firm_value": "1", "hold_minutes": 60});
            assert!(serde_json::from_value::<Limits>(json).is_err(), "{bad}");
        }
    }
}
