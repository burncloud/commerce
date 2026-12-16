//! Gross margins are by service cohort. Period flows use the posting time of each document.
use crate::{Book, Contract, Entry, Error, Invoice, Movement, Result, State, Trade, Write};
use std::collections::BTreeMap;

/// Sales dimensions derived from the matched contract, never from user labels.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum By {
    /// Account holding the sale.
    Customer,
    /// Official service model.
    Model,
    /// Actual serving channel of the purchase.
    Channel,
    /// Supplier on the final contract.
    Supplier,
}

/// Aggregate for an order cohort, including subsequent confirmations and refunds.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct Margin {
    /// Number of sales or zero-revenue requests.
    pub orders: u64,
    /// Revenue after refunds.
    pub revenue: u128,
    /// Initial cost estimate.
    pub estimated_cost: u128,
    /// Confirmed final cost including zero-revenue requests.
    pub confirmed_cost: u128,
    /// Confirmed cost of zero-revenue requests, already included in confirmed cost.
    pub zero_revenue_cost: u128,
    /// Number of requests without final cost confirmation.
    pub pending: u64,
}

impl Margin {
    /// Signed realized profit in USD nanos when every cost is confirmed.
    /// # Errors
    /// Returns overflow if the public aggregate cannot be represented in signed nanos.
    pub fn actual(self) -> Result<Option<i128>> {
        if self.pending != 0 {
            return Ok(None);
        }
        let net = i128::try_from(self.revenue).map_err(|_| Error::Overflow)?;
        let cost = i128::try_from(self.confirmed_cost).map_err(|_| Error::Overflow)?;
        Ok(Some(net - cost))
    }
}

/// Per-document evidence for a request, including the decision to settle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Trace {
    /// Original sale and its purchase evidence.
    pub order: Trade,
    /// Customer contract and price revision.
    pub sale: Contract,
    /// Supplier contract and price revision.
    pub purchase: Contract,
    /// Final supplier document when received.
    pub invoice: Option<Invoice>,
    /// Open case blocking supplier payment, if any.
    pub dispute: Option<String>,
    /// Matching batch if settlement is confirmed.
    pub batch: Option<String>,
    /// Amount of the sale not yet covered by receipts.
    pub receivable: u64,
    /// Verified refunds after allocation.
    pub refunded: u64,
}

/// Changes posted during an interval. All values are USD nanos.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flows {
    /// Gross sales from wallet-backed orders.
    pub sales: u128,
    /// Customer cash received. This does not increase sales.
    pub received: u128,
    /// Receipts applied toward sales.
    pub allocated: u128,
    /// Refunds on already paid sales.
    pub refunds: u128,
    /// Supplier bill lines confirmed in the interval.
    pub billed: u128,
    /// Transfers to supplier advance balances.
    pub advanced: u128,
    /// Advance applied to final invoices.
    pub offset: u128,
    /// Additional cash paid to settle invoices.
    pub paid_direct: u128,
    /// Initial estimated cost of orders in this interval.
    pub estimates: u128,
    /// Initial estimates released by invoice confirmation.
    pub confirmed_estimates: u128,
}

/// Outstanding balances at a UTC boundary. No conversion or implicit netting.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Balances {
    /// Sales not yet covered by allocated receipts.
    pub receivable: u128,
    /// Received funds not yet allocated to sales.
    pub unallocated: u128,
    /// Verified supplier invoices not yet settled.
    pub payable: u128,
    /// Unused supplier advances.
    pub prepaid: u128,
    /// Estimated costs awaiting final invoice documents.
    pub pending_estimates: u128,
}

fn net(start: u128, plus: u128, minus: u128) -> Result<u128> {
    start
        .checked_add(plus)
        .ok_or(Error::Overflow)?
        .checked_sub(minus)
        .ok_or(Error::Mismatch)
}

impl Balances {
    /// Roll balances forward using only the supplied movements.
    /// # Errors
    /// Rejects overflow and flows that would create impossible negative balances.
    pub fn apply(self, f: Flows) -> Result<Self> {
        Ok(Self {
            receivable: net(self.receivable, f.sales, f.allocated)?,
            unallocated: net(self.unallocated, f.received, f.allocated)?,
            payable: net(
                self.payable,
                f.billed,
                f.paid_direct.checked_add(f.offset).ok_or(Error::Overflow)?,
            )?,
            prepaid: net(self.prepaid, f.advanced, f.offset)?,
            pending_estimates: net(self.pending_estimates, f.estimates, f.confirmed_estimates)?,
        })
    }
}

/// A half-open accounting period in UTC milliseconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Statement {
    /// All balances strictly before the start.
    pub opening: Balances,
    /// Movements from start inclusive to end exclusive.
    pub changes: Flows,
    /// Opening with changes applied.
    pub closing: Balances,
    /// Watermark preventing entry of older movements.
    pub locked_before: u64,
}

fn between(start: u64, end: u64) -> Result<std::ops::Range<u64>> {
    if start >= end {
        return Err(Error::Invalid);
    }
    Ok(start..end)
}

impl State {
    fn flows(&self, range: std::ops::Range<u64>) -> Flows {
        let mut f = Flows::default();
        for line in self.orders.values() {
            if range.contains(&line.trade.at_ms) {
                f.sales += u128::from(line.trade.revenue);
                f.estimates += u128::from(line.trade.estimated);
            }
            if let Some(i) = &line.invoice {
                if range.contains(&i.at_ms) {
                    f.billed += u128::from(i.amount);
                    f.confirmed_estimates += u128::from(line.trade.estimated);
                }
            }
        }
        for m in self
            .money
            .records
            .values()
            .filter(|m| range.contains(&m.at()))
        {
            match m {
                Movement::Credit { amount, .. } => f.received += u128::from(amount.0),
                Movement::Apply { amount, .. } => f.allocated += u128::from(amount.0),
                Movement::Refund { amount, .. } => f.refunds += u128::from(amount.0),
                Movement::Advance { amount, .. } => f.advanced += u128::from(amount.0),
                Movement::Settle(batch) => {
                    if let Some((_, n)) = &batch.advance {
                        f.offset += u128::from(n.0);
                    }
                    if let Some((_, n)) = &batch.cash {
                        f.paid_direct += u128::from(n.0);
                    }
                }
            }
        }
        f
    }
}

impl Book {
    /// Fetch immutable contract, order, billing and supplier batch evidence.
    /// # Errors
    /// Requires an existing order of the exact account and a valid journal.
    pub fn trace(&self, account: &str, request: &str) -> Result<Trace> {
        let s = self.read()?;
        let line = s.line(account, request)?;
        let get = |name: &str| s.contracts.get(name).cloned().ok_or(Error::Missing);
        let batch = line
            .invoice
            .as_ref()
            .and_then(|i| s.money.settled.get(&(i.supplier.clone(), i.id.clone())))
            .cloned();
        Ok(Trace {
            order: line.trade.clone(),
            sale: get(&line.trade.sale)?,
            purchase: get(&line.trade.purchase)?,
            invoice: line.invoice.clone(),
            dispute: line.dispute.clone(),
            batch,
            receivable: line.receivable,
            refunded: line.refunded,
        })
    }

    /// Summarize a service cohort using confirmed evidence known at query time.
    /// Only trusted accounting operators may access the book across customers.
    /// # Errors
    /// Returns errors for invalid periods or journal failures.
    pub fn margins(&self, by: By, start: u64, end: u64) -> Result<BTreeMap<String, Margin>> {
        let range = between(start, end)?;
        let s = self.read()?;
        let mut groups = BTreeMap::<String, Margin>::new();
        for line in s.orders.values().filter(|l| range.contains(&l.trade.at_ms)) {
            let c = s
                .contracts
                .get(&line.trade.purchase)
                .ok_or(Error::Missing)?;
            let key = match by {
                By::Customer => &line.trade.account,
                By::Model => &c.model,
                By::Channel => &c.channel,
                By::Supplier => &c.party,
            };
            let row = groups.entry(key.clone()).or_default();
            row.orders += 1;
            row.revenue += u128::from(line.trade.revenue) - u128::from(line.refunded);
            row.estimated_cost += u128::from(line.trade.estimated);
            if let Some(bill) = line.invoice.as_ref().filter(|_| line.dispute.is_none()) {
                row.confirmed_cost += u128::from(bill.amount);
                if line.trade.revenue == 0 {
                    row.zero_revenue_cost += u128::from(bill.amount);
                }
            } else {
                row.pending += 1;
            }
        }
        Ok(groups)
    }

    /// Generate a period statement. Each event uses its own posting timestamp.
    /// # Errors
    /// Rejects invalid ranges, inconsistent balances or journal failures.
    pub fn statement(&self, start: u64, end: u64) -> Result<Statement> {
        self.read()?.statement(start, end)
    }

    /// Permanently reject new financial entries dated before this UTC millisecond.
    /// Only call after approval of the reconciled period. Exact replays remain valid.
    /// # Errors
    /// A decreasing or zero watermark, or a journal failure, returns an error.
    pub fn close_before(&self, end: u64) -> Result<Write> {
        self.post(Entry::Close(end))
    }
}

impl State {
    pub(super) fn statement(&self, start: u64, end: u64) -> Result<Statement> {
        let range = between(start, end)?;
        let state = self;
        let opening = Balances::default().apply(state.flows(0..start))?;
        let changes = state.flows(range);
        let closing = opening.apply(changes)?;
        if closing != Balances::default().apply(state.flows(0..end))? {
            return Err(Error::Mismatch);
        }
        Ok(Statement {
            opening,
            changes,
            closing,
            locked_before: state.locked_before,
        })
    }
}
