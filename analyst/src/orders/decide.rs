//! The one decision function: a company's limits and a parsed announcement in,
//! buy or not out. The history checks replay it over past orders and the live
//! path calls it on each new one, so the two cannot differ.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::money::{Currency, Money};
use super::parse::{NoValue, OrderKind, Parsed};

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
    /// The currency of the limits, normally the company's reporting currency.
    pub currency: Currency,
    /// Buy when a `firm` order is at least this big.
    #[serde(with = "super::money::decimal_string")]
    pub min_firm_value: Decimal,
    /// The same for `framework` orders; `None`: never buy on those.
    #[serde(default, with = "super::money::optional_decimal_string")]
    pub min_framework_value: Option<Decimal>,
    /// How long to hold, in trading minutes (capped at the session close).
    pub hold_minutes: u32,
    /// Fixed rates from other order currencies to `currency`.
    #[serde(default)]
    pub fx_rates: Vec<FxRate>,
}

impl Limits {
    /// `money` in the limits' currency, with the fixed rate when it is in
    /// another; `None` when there is no rate for its currency.
    pub fn convert(&self, money: Money) -> Option<Decimal> {
        if money.currency == self.currency {
            return Some(money.amount);
        }
        let rate = self.fx_rates.iter().find(|r| r.from == money.currency)?;
        money.amount.checked_mul(rate.rate)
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
        /// The order's value in the limits' currency.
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

/// Decides on `parsed` with `limits`. A value exactly at the limit is a buy;
/// `option`, `intent` and `negative` orders are never bought.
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
    let Some(value) = order.value else {
        return Decision::Undetermined {
            reason: Undetermined::NoValue(order.reason.unwrap_or(NoValue::NoAmount)),
        };
    };
    let Some(value) = limits.convert(value) else {
        return Decision::Undetermined {
            reason: Undetermined::NoFxRate,
        };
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
        Limits {
            currency: Currency::SEK,
            min_firm_value: d("20000000"),
            min_framework_value: None,
            hold_minutes: 120,
            fx_rates: vec![FxRate {
                from: Currency::EUR,
                rate: d("11.5"),
                as_of: NaiveDate::from_ymd_opt(2026, 12, 1).expect("date"),
                source: "test".into(),
            }],
        }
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
}
