//! Reprice from the original quote and allocate sales only to the final serving attempt.
use super::evidence::Charges;
use super::{ensure, object, Result, INVALID, STORAGE};
use commerce::Margin;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Row};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Quote {
    model: String,
    channel: String,
    cost: [u64; 3],
    selling: [u64; 3],
}

fn price(tokens: [u64; 3], mut rates: [u64; 3]) -> Result<u64> {
    ensure(
        rates[0] > 0 && rates[2] > 0 && rates[1] <= rates[0],
        STORAGE,
    )?;
    if rates[1] == 0 {
        rates[1] = rates[0];
    }
    let total = tokens
        .into_iter()
        .zip(rates)
        .try_fold(0_u128, |sum, (count, rate)| {
            sum.checked_add(u128::from(count) * u128::from(rate))
                .ok_or(STORAGE)
        })?;
    u64::try_from(total.div_ceil(1_000_000)).map_err(|_| STORAGE)
}

pub(super) struct Attempt {
    pub(super) model: String,
    pub(super) detail: Value,
    pub(super) last: bool,
    pub(super) failed: bool,
    pub(super) revenue: u64,
    pub(super) estimated: Option<u64>,
    pub(super) actual: Option<u64>,
}

fn meter(row: &PgRow) -> Result<Option<[u64; 3]>> {
    let field = |name: &str| -> Result<Option<u64>> {
        row.try_get::<Option<i64>, _>(name)
            .map_err(|_| STORAGE)?
            .map(|n| u64::try_from(n).map_err(|_| STORAGE))
            .transpose()
    };
    match (
        field("input_tokens")?,
        field("cached_input_tokens")?,
        field("output_tokens")?,
    ) {
        (Some(i), Some(c), Some(o)) => Ok(Some([i, c, o])),
        (None, None, None) => Ok(None),
        _ => Err(STORAGE),
    }
}

pub(super) fn evaluate(row: &PgRow, channel: &str, docs: &mut Charges<'_>) -> Result<Attempt> {
    let field = |k: &str| row.try_get::<&str, _>(k).map_err(|_| STORAGE);
    let flag = |k: &str| row.try_get::<bool, _>(k).map_err(|_| STORAGE);
    let trace = field("trace")?;
    let quote: Quote = object(field("quote")?)?;
    let last = flag("last_attempt")?;
    let status: Option<i16> = row.try_get("status").map_err(|_| STORAGE)?;
    let local: Option<bool> = row.try_get("local_rejection").map_err(|_| STORAGE)?;
    let at: i64 = row.try_get("registered_ms").map_err(|_| STORAGE)?;
    ensure(
        flag("coherent")?
            && quote.channel == channel
            && !quote.model.is_empty()
            && status.is_some() == local.is_some(),
        STORAGE,
    )?;
    let rejected = status.is_some_and(|code| code >= 300);
    let served = last && status.is_some_and(|code| (200..300).contains(&code));
    ensure(last || status.is_none_or(|code| code >= 300), STORAGE)?;
    let usage = meter(row)?;
    let revenue = if last {
        field("revenue")?.parse::<u64>().map_err(|_| STORAGE)?
    } else {
        0
    };
    let estimated = if served {
        let tokens = usage.ok_or(STORAGE)?;
        ensure(
            (field("state")? == "settled" || tokens == [0; 3])
                && price(tokens, quote.selling)? == revenue,
            STORAGE,
        )?;
        Some(price(tokens, quote.cost)?)
    } else {
        ensure(
            !last || (field("state")? == "released" && revenue == 0 && usage.is_none()),
            STORAGE,
        )?;
        None
    };
    let failed = rejected && local == Some(false);
    let bill = docs.take(channel, trace, at, failed)?;
    let line = bill.as_ref().and_then(|b| b.line.as_ref());
    let cost = line.map(super::evidence::Line::amount).transpose()?;
    let review = bill.as_ref().and_then(|b| b.review.as_deref());
    let (actual, reason) = match line {
        _ if bill.is_none() => (None, "missing_statement"),
        _ if status.is_none() => (None, "unverified_dispatch"),
        Some(l) if l.model != field("upstream_model")? => (None, "model"),
        Some(_) if local == Some(true) => (None, "billed_local_rejection"),
        Some(_) if failed && review.is_none() => (None, "billed_rejection"),
        Some(_) if failed => (cost, "reviewed_rejection"),
        None if rejected => (Some(0), "unbilled_rejection"),
        None => (None, "missing_supplier_line"),
        Some(l) if Some(l.usage()) != usage => (None, "token_breakdown"),
        Some(_) if cost != estimated => (None, "supplier_cost"),
        Some(_) => (cost, "matched"),
    };
    let detail = json!({
        "request":field("request")?,"trace":trace,"channel":channel,"status":status,
        "supplier":bill.as_ref().map(|b|&b.control.supplier),
        "statement_id":bill.as_ref().map(|b|&b.control.statement_id),
        "line":line.map(|l|&l.id),"review":review,"reason":reason,
        "revenue_nanos":revenue.to_string(),"billed_nanos":cost.map(|v|v.to_string()),
        "confirmed_nanos":actual.map(|v|v.to_string())
    });
    Ok(Attempt {
        model: quote.model,
        detail,
        last,
        failed: !served,
        revenue,
        estimated,
        actual,
    })
}

#[derive(Default)]
pub(super) struct Summary {
    margin: Margin,
    attempts: u64,
    failed_cost: u128,
    unknown_estimates: u64,
}

impl Summary {
    pub(super) fn record(&mut self, a: &Attempt) -> Result<()> {
        self.attempts = self.attempts.checked_add(1).ok_or(INVALID)?;
        let m = &mut self.margin;
        m.orders = m.orders.checked_add(u64::from(a.last)).ok_or(INVALID)?;
        m.revenue = m
            .revenue
            .checked_add(u128::from(a.revenue))
            .ok_or(INVALID)?;
        if let Some(estimate) = a.estimated {
            m.estimated_cost = m
                .estimated_cost
                .checked_add(u128::from(estimate))
                .ok_or(INVALID)?;
        } else {
            self.unknown_estimates = self.unknown_estimates.checked_add(1).ok_or(INVALID)?;
        }
        if let Some(actual) = a.actual {
            let cost = u128::from(actual);
            m.confirmed_cost = m.confirmed_cost.checked_add(cost).ok_or(INVALID)?;
            if a.revenue == 0 {
                m.zero_revenue_cost = m.zero_revenue_cost.checked_add(cost).ok_or(INVALID)?;
            }
            if a.failed {
                self.failed_cost = self.failed_cost.checked_add(cost).ok_or(INVALID)?;
            }
        } else {
            m.pending = m.pending.checked_add(1).ok_or(INVALID)?;
        }
        Ok(())
    }

    pub(super) fn complete(&self) -> bool {
        self.margin.pending == 0
    }

    pub(super) fn render(&self) -> Result<Value> {
        let m = self.margin;
        Ok(
            json!({"orders":m.orders,"attempts":self.attempts,"pending":m.pending,
            "revenue_nanos":m.revenue.to_string(),
            "known_estimate_nanos":m.estimated_cost.to_string(),"unknown_estimates":self.unknown_estimates,
            "confirmed_cost_nanos":m.confirmed_cost.to_string(),"failed_cost_nanos":self.failed_cost.to_string(),
            "actual_cost_nanos":self.complete().then(|| m.confirmed_cost.to_string()),
            "profit_nanos":m.actual().map_err(|_|INVALID)?.map(|v|v.to_string())}),
        )
    }
}

pub(super) fn render(groups: BTreeMap<String, Summary>) -> Result<BTreeMap<String, Value>> {
    groups
        .into_iter()
        .map(|(k, v)| Ok((k, v.render()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{price, Attempt, Summary};
    use serde_json::Value;

    #[test]
    fn cache_fallback_rounds_once_and_rejects_bad_rates_or_overflow() {
        assert_eq!(price([1, 1, 1], [100, 50, 1]), Ok(1));
        assert_eq!(price([1, 2, 0], [1_000_000, 0, 1]), Ok(3));
        assert_eq!(
            price([10, 3, 7], [2_500_000_000, 1_250_000_000, 10_000_000_000]),
            Ok(98_750)
        );
        for rates in [[0, 0, 1], [1, 2, 1], [1, 0, 0], [u64::MAX; 3]] {
            assert!(price([u64::MAX; 3], rates).is_err());
        }
    }

    #[test]
    fn many_failures_never_create_sales_and_missing_amount_blocks_profit() {
        let mut customer = Summary::default();
        let mut attempt = Attempt {
            model: "m".into(),
            detail: Value::Null,
            last: false,
            failed: true,
            revenue: 0,
            estimated: None,
            actual: Some(100),
        };
        for _ in 0..4095 {
            customer.record(&attempt).unwrap();
        }
        attempt.last = true;
        attempt.failed = false;
        attempt.revenue = 1;
        attempt.estimated = Some(1);
        attempt.actual = Some(2);
        customer.record(&attempt).unwrap();
        let result = customer.render().unwrap();
        assert_eq!(result["orders"], 1);
        assert_eq!(result["attempts"], 4096);
        assert_eq!(result["profit_nanos"], "-409501");
        assert_eq!(result["failed_cost_nanos"], "409500");
        attempt.actual = None;
        customer.record(&attempt).unwrap();
        let pending = customer.render().unwrap();
        assert_eq!(pending["pending"], 1);
        assert!(pending["profit_nanos"].is_null() && pending["actual_cost_nanos"].is_null());
    }
}
