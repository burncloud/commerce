//! Single-publication accounting imports and point-in-time reconciliation.
use crate::{
    Book, Contract, Difference, Entry, Error, Invoice, Journal, Movement, Nanos, Reference, Result,
    State, Statement, Trade, Write,
};
use std::collections::BTreeMap;

/// Externally verified documents, in dependency order.
#[derive(Default)]
pub struct Batch {
    /// Customer and supplier contract revisions.
    pub contracts: Vec<Contract>,
    /// Matched wallet orders.
    pub trades: Vec<Trade>,
    /// Matched final supplier costs.
    pub invoices: Vec<Invoice>,
    /// Receipts, allocations and settlements in posting order.
    pub movements: Vec<Movement>,
}

/// Results from the same locked snapshot as the import.
pub struct Reconciled {
    /// Newly added documents, zero on exact replay.
    pub added: usize,
    /// USD flows and balances in the given period.
    pub period: Statement,
    /// Remaining confirmed payables by supplier before the period end.
    pub due: BTreeMap<String, u128>,
    /// All outstanding estimates at the cutoff, including zero estimates.
    pub pending: Vec<(String, String)>,
    /// IDs omitted from the current signed cash manifest, including non-cash allocations.
    pub missing_movements: Vec<String>,
    /// Unresolved disputes by case ID at the reporting cutoff.
    pub disputes: Vec<String>,
    /// All differences against the complete submitted evidence.
    pub differences: Vec<Difference>,
}

impl Book {
    /// Check a whole batch, reconcile and publish it once. A structural conflict
    /// aborts every write. Unmatched evidence stays visible as a difference.
    /// # Errors
    /// Rejects invalid documents, periods, arithmetic and storage errors.
    pub fn import(
        &self,
        batch: Batch,
        start: u64,
        end: u64,
        evidence: Vec<(Reference, Nanos)>,
    ) -> Result<Reconciled> {
        let mut journal = Journal::open(&self.dir, false)?;
        let mut state = State::load(&journal.text)?;
        let declared: std::collections::BTreeSet<String> = batch
            .movements
            .iter()
            .map(|m| crate::cash::key(m).to_owned())
            .collect();
        let mut added = 0;
        for entry in batch
            .contracts
            .into_iter()
            .map(Entry::Contract)
            .chain(batch.trades.into_iter().map(Entry::Trade))
            .chain(batch.invoices.into_iter().map(Entry::Invoice))
            .chain(batch.movements.into_iter().map(|mut m| {
                if let Movement::Settle(b) = &mut m {
                    b.invoices.sort();
                }
                Entry::Cash(m)
            }))
        {
            let line = entry.encode();
            if state.apply(entry)? == Write::Recorded {
                journal.text.push_str(&line);
                journal.text.push('\n');
                added += 1;
            }
        }
        let period = state.statement(start, end)?;
        let mut due = BTreeMap::<String, u128>::new();
        let mut pending = Vec::new();
        for (order, line) in &state.orders {
            if line.trade.at_ms >= end {
                continue;
            }
            let Some(bill) = line.invoice.as_ref().filter(|i| i.at_ms < end) else {
                pending.push(order.clone());
                continue;
            };
            let balance = due.entry(bill.supplier.clone()).or_default();
            if let Some(id) = state
                .money
                .settled
                .get(&(bill.supplier.clone(), bill.id.clone()))
            {
                if state.money.records.get(id).ok_or(Error::Missing)?.at() < end {
                    continue;
                }
            }
            *balance = balance
                .checked_add(u128::from(bill.amount))
                .ok_or(Error::Overflow)?;
        }
        if due.values().try_fold(0u128, |s, n| s.checked_add(*n)) != Some(period.closing.payable) {
            return Err(Error::Mismatch);
        }
        let missing_movements = state
            .money
            .records
            .keys()
            .filter(|k| !declared.contains(*k))
            .cloned()
            .collect();
        let disputes = state
            .disputes
            .iter()
            .filter(|(id, case)| {
                case.at_ms < end && state.resolutions.get(*id).is_none_or(|(_, at)| *at >= end)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let differences = state.reconcile(evidence)?;
        if added > 0 {
            journal.save()?;
        }
        Ok(Reconciled {
            added,
            period,
            due,
            pending,
            missing_movements,
            disputes,
            differences,
        })
    }
}
