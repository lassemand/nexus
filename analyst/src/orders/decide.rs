//! The one decision function: a company's limits and a parsed announcement in,
//! buy or not out. The history checks replay it over past orders and the live
//! path calls it on each new one, so the two cannot differ.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::money::{Currency, Quantity, Unit};
use super::parse::{NoValue, Order, OrderKind, Parsed};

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

/// The limits of one company, as one version stores them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// The unit of the limits, chosen by the setup agent or the owner.
    /// `currency` is read as the same field, for proposals written before
    /// NEX-364.
    #[serde(alias = "currency")]
    pub unit: Unit,
    /// Buy when a `firm` order is at least this big, in `unit`.
    #[serde(with = "super::money::decimal_string")]
    pub min_firm_value: Decimal,
    /// The same for `framework` orders; `None`: never buy on those.
    #[serde(default, with = "super::money::optional_decimal_string")]
    pub min_framework_value: Option<Decimal>,
    /// Buy at the announcement that brings the day's `firm` orders together
    /// to this, in `unit` (NEX-373); `None`: orders are never summed. At
    /// least `min_firm_value`.
    #[serde(default, with = "super::money::optional_decimal_string")]
    pub min_day_value: Option<Decimal>,
    /// How long to hold, in trading minutes (capped at the session close).
    pub hold_minutes: u32,
    /// Fixed rates from other currencies to `unit`, when `unit` is one.
    #[serde(default)]
    pub fx_rates: Vec<FxRate>,
}

impl Limits {
    /// Limits in `unit`, without a day total.
    pub fn new(
        unit: Unit,
        min_firm_value: Decimal,
        min_framework_value: Option<Decimal>,
        hold_minutes: u32,
        fx_rates: Vec<FxRate>,
    ) -> Limits {
        Limits {
            unit,
            min_firm_value,
            min_framework_value,
            min_day_value: None,
            hold_minutes,
            fx_rates,
        }
    }

    /// The same limits with this day total.
    pub fn with_min_day_value(mut self, min_day_value: Option<Decimal>) -> Limits {
        self.min_day_value = min_day_value;
        self
    }

    /// The limits' unit, when it is a currency.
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

    /// `size` in the limits' unit: as it is when its unit is theirs, with a
    /// fixed rate when both are currencies; `None` otherwise (another unit,
    /// or a currency without a rate).
    pub fn convert(&self, size: Quantity) -> Option<Decimal> {
        if size.unit == self.unit {
            return Some(size.amount);
        }
        let (Unit::Currency(from), Unit::Currency(_)) = (size.unit, self.unit) else {
            return None;
        };
        let rate = self.fx_rates.iter().find(|r| r.from == from)?;
        size.amount.checked_mul(rate.rate)
    }

    /// The order's size in the limits' unit, or why there is none.
    pub fn size_of(&self, order: &Order) -> Result<Decimal, Undetermined> {
        let value = order.value.ok_or(Undetermined::NoValue(
            order.reason.unwrap_or(NoValue::NoAmount),
        ))?;
        self.convert(value).ok_or(Undetermined::NoFxRate)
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
    /// The company was bought already that trading day (only with
    /// `min_day_value`, NEX-373).
    AlreadyBoughtToday,
}

impl NoBuy {
    /// The reason as stored and logged.
    pub fn as_str(&self) -> &'static str {
        match self {
            NoBuy::NotAnOrder => "not_an_order",
            NoBuy::KindNotBought => "kind_not_bought",
            NoBuy::FrameworkNotBought => "framework_not_bought",
            NoBuy::BelowLimit => "below_limit",
            NoBuy::AlreadyBoughtToday => "already_bought_today",
        }
    }
}

/// Why the decision cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undetermined {
    /// The order's value could not be read (the parser's reason).
    NoValue(NoValue),
    /// The order's size is in another unit than the limits', and no fixed
    /// rate converts it (a currency without a rate, or MW against a currency).
    NoFxRate,
}

impl Undetermined {
    /// The reason as stored and logged.
    pub fn as_str(&self) -> &'static str {
        match self {
            Undetermined::NoValue(_) => "no_value",
            Undetermined::NoFxRate => "no_fx_rate",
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
    /// Buy: the day's firm orders together reach `min_day_value` with this
    /// one, which is below the limit alone (NEX-373).
    DayTotal {
        /// The day's sum in the limits' unit, this order included.
        #[serde(with = "super::money::decimal_string")]
        total: Decimal,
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
    /// True for [`Decision::Buy`] and [`Decision::DayTotal`].
    pub fn is_buy(&self) -> bool {
        matches!(self, Decision::Buy { .. } | Decision::DayTotal { .. })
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

    use super::super::parse::Order;
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    fn limits() -> Limits {
        Limits::new(
            Unit::Currency(Currency::SEK),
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

    fn limits_in_mw(framework: Option<&str>) -> Limits {
        Limits::new(Unit::Mw, d("250"), framework.map(d), 120, Vec::new())
    }

    fn order_in_mw(kind: OrderKind, mw: Option<&str>) -> Parsed {
        Parsed::Order(Order {
            kind,
            value: mw.map(|mw| Quantity {
                amount: d(mw),
                unit: Unit::Mw,
            }),
            evidence: None,
            reason: mw.is_none().then_some(NoValue::AmbiguousValue),
        })
    }

    fn order(kind: OrderKind, value: Option<(&str, Currency)>) -> Parsed {
        Parsed::Order(Order {
            kind,
            value: value.map(|(amount, currency)| Quantity {
                amount: d(amount),
                unit: Unit::Currency(currency),
            }),
            evidence: None,
            reason: value.is_none().then_some(NoValue::AmbiguousValue),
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
        let limits = limits_in_mw(None);
        assert_eq!(
            decide(&limits, &order_in_mw(OrderKind::Firm, Some("293"))),
            Decision::Buy { value: d("293") }
        );
        assert_eq!(
            decide(&limits, &order_in_mw(OrderKind::Firm, Some("250"))),
            Decision::Buy { value: d("250") },
            "a capacity exactly at the limit is a buy"
        );
        assert_eq!(
            decide(&limits, &order_in_mw(OrderKind::Firm, Some("68"))),
            Decision::NoBuy {
                reason: NoBuy::BelowLimit
            }
        );
        assert_eq!(
            decide(&limits, &order_in_mw(OrderKind::Framework, Some("900"))),
            Decision::NoBuy {
                reason: NoBuy::FrameworkNotBought
            }
        );
        assert!(decide(
            &limits_in_mw(Some("500")),
            &order_in_mw(OrderKind::Framework, Some("900"))
        )
        .is_buy());
        assert_eq!(
            decide(&limits, &order_in_mw(OrderKind::Intent, Some("1200"))),
            Decision::NoBuy {
                reason: NoBuy::KindNotBought
            }
        );
    }

    #[test]
    fn a_size_in_another_unit_is_undetermined() {
        let decision = decide(
            &limits_in_mw(None),
            &order(OrderKind::Firm, Some(("900000000", Currency::SEK))),
        );
        assert_eq!(
            decision,
            Decision::Undetermined {
                reason: Undetermined::NoFxRate
            }
        );
        assert_eq!(decision_reason(&decision), "no_fx_rate");
        assert_eq!(
            decide(&limits(), &order_in_mw(OrderKind::Firm, Some("900"))),
            Decision::Undetermined {
                reason: Undetermined::NoFxRate
            },
            "a fixed rate never converts MW"
        );
        assert_eq!(
            decide(&limits_in_mw(None), &order_in_mw(OrderKind::Firm, None)),
            Decision::Undetermined {
                reason: Undetermined::NoValue(NoValue::AmbiguousValue)
            }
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
        let json = serde_json::to_value(limits_in_mw(Some("500"))).expect("json");
        assert_eq!(json["unit"], "MW");
        assert_eq!(json["min_firm_value"], "250");
        assert_eq!(json["min_framework_value"], "500");
        let back: Limits = serde_json::from_value(json).expect("back");
        assert_eq!(back, limits_in_mw(Some("500")));
        assert_eq!(serde_json::to_value(limits()).expect("json")["unit"], "SEK");
        let old = serde_json::json!({"currency": "SEK", "min_firm_value": "1", "hold_minutes": 60});
        assert_eq!(
            serde_json::from_value::<Limits>(old)
                .expect("currency is read as the unit")
                .unit,
            Unit::Currency(Currency::SEK)
        );
        for bad in ["mw", "GW", "kronor", ""] {
            let json = serde_json::json!({"unit": bad, "min_firm_value": "1", "hold_minutes": 60});
            assert!(serde_json::from_value::<Limits>(json).is_err(), "{bad}");
        }
    }
}
