//! Immutable cash evidence and allocations. No call in this module initiates a transfer.
use crate::entries::valid;
use crate::state::State;
use crate::{Book, Entry, Error, Result, Write};
use std::collections::{BTreeMap, BTreeSet};

/// An imported amount is always denominated in USD nanos.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[cfg_attr(feature = "reports", derive(serde::Deserialize))]
pub struct Nanos(pub u64);

/// One locally verified movement or accounting allocation.
/// Source references for bank movements must include the relevant issuer namespace.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "reports", derive(serde::Deserialize))]
#[cfg_attr(feature = "reports", serde(deny_unknown_fields))]
pub enum Movement {
    /// A wallet credit reconciled to one received bank payment.
    Credit {
        /// Source bank receipt number.
        receipt: String,
        /// Wallet credit reference within the account.
        credit: String,
        /// Customer credited by the wallet.
        account: String,
        /// Receipt timestamp in UTC milliseconds.
        at_ms: u64,
        /// Amount that must match the wallet posting.
        amount: Nanos,
    },
    /// Allocate part of a matching customer receipt to a sale.
    Apply {
        /// Allocation identity.
        id: String,
        /// Original customer receipt.
        receipt: String,
        /// Customer owning both documents.
        account: String,
        /// Sale request reference.
        request: String,
        /// Allocation timestamp in UTC milliseconds.
        at_ms: u64,
        /// Amount of the receivable covered by this allocation.
        amount: Nanos,
    },
    /// A refund confirmed by an independent payment record.
    Refund {
        /// Unique outgoing bank receipt.
        receipt: String,
        /// Original paid allocation.
        allocation: String,
        /// Customer receiving the refund.
        account: String,
        /// Payment timestamp in UTC milliseconds.
        at_ms: u64,
        /// Amount deducted from recognized revenue.
        amount: Nanos,
    },
    /// Money sent to a supplier before invoice settlement.
    Advance {
        /// Unique outgoing bank receipt.
        receipt: String,
        /// Supplier that received the advance.
        supplier: String,
        /// Transfer time in UTC milliseconds.
        at_ms: u64,
        /// Total prepaid amount.
        amount: Nanos,
    },
    /// Confirmation of one batch paying a set of final invoice lines in full.
    Settle(Settlement),
}

/// Confirmation of disbursement. Cash plus advance applied must equal the bills.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "reports", derive(serde::Deserialize))]
#[cfg_attr(feature = "reports", serde(deny_unknown_fields))]
pub struct Settlement {
    /// Unique batch reference.
    pub id: String,
    /// All invoice lines must belong to this supplier.
    pub supplier: String,
    /// Payment timestamp in UTC milliseconds.
    pub at_ms: u64,
    /// Final invoice line identifiers, unique within the batch.
    pub invoices: Vec<String>,
    /// Source advance receipt and nonzero offset if applied.
    pub advance: Option<(String, Nanos)>,
    /// Unique outgoing bank receipt and nonzero amount if paid directly.
    pub cash: Option<(String, Nanos)>,
}

pub(super) fn key(m: &Movement) -> &str {
    match m {
        Movement::Credit { receipt, .. }
        | Movement::Refund { receipt, .. }
        | Movement::Advance { receipt, .. } => receipt,
        Movement::Apply { id, .. } => id,
        Movement::Settle(b) => &b.id,
    }
}

impl Movement {
    pub(super) fn at(&self) -> u64 {
        match self {
            Self::Credit { at_ms, .. }
            | Self::Apply { at_ms, .. }
            | Self::Refund { at_ms, .. }
            | Self::Advance { at_ms, .. } => *at_ms,
            Self::Settle(b) => b.at_ms,
        }
    }

    pub(super) fn encode(&self) -> String {
        match self {
            Self::Credit {
                receipt,
                credit,
                account,
                at_ms,
                amount: Nanos(n),
            } => format!(
                "D|{receipt}|{}|{account}|{at_ms}|{n}",
                crate::entries::escape_request(credit)
            ),
            Self::Apply {
                id,
                receipt,
                account,
                request,
                at_ms,
                amount: Nanos(n),
            } => format!(
                "A|{id}|{receipt}|{account}|{}|{at_ms}|{n}",
                crate::entries::escape_request(request)
            ),
            Self::Refund {
                receipt,
                allocation,
                account,
                at_ms,
                amount: Nanos(n),
            } => format!("R|{receipt}|{allocation}|{account}|{at_ms}|{n}"),
            Self::Advance {
                receipt,
                supplier,
                at_ms,
                amount: Nanos(n),
            } => format!("P|{receipt}|{supplier}|{at_ms}|{n}"),
            Self::Settle(b) => {
                let (advance, offset) = b
                    .advance
                    .as_ref()
                    .map_or(("", 0), |(k, v)| (k.as_str(), v.0));
                let (receipt, paid) = b.cash.as_ref().map_or(("", 0), |(k, v)| (k.as_str(), v.0));
                format!(
                    "B|{}|{}|{}|{advance}|{offset}|{receipt}|{paid}|{}",
                    b.id,
                    b.supplier,
                    b.at_ms,
                    b.invoices.join(",")
                )
            }
        }
    }

    pub(super) fn decode(parts: &[&str]) -> Result<Self> {
        let num = |n: &str| n.parse::<u64>().map_err(|_| Error::Corrupt);
        Ok(match parts {
            ["D", receipt, credit, account, at, n] => Self::Credit {
                receipt: (*receipt).into(),
                credit: crate::entries::unescape_request(credit),
                account: (*account).into(),
                at_ms: num(at)?,
                amount: Nanos(num(n)?),
            },
            ["A", id, receipt, account, request, at, n] => Self::Apply {
                id: (*id).into(),
                receipt: (*receipt).into(),
                account: (*account).into(),
                request: crate::entries::unescape_request(request),
                at_ms: num(at)?,
                amount: Nanos(num(n)?),
            },
            ["R", receipt, allocation, account, at, n] => Self::Refund {
                receipt: (*receipt).into(),
                allocation: (*allocation).into(),
                account: (*account).into(),
                at_ms: num(at)?,
                amount: Nanos(num(n)?),
            },
            ["P", receipt, supplier, at, n] => Self::Advance {
                receipt: (*receipt).into(),
                supplier: (*supplier).into(),
                at_ms: num(at)?,
                amount: Nanos(num(n)?),
            },
            ["B", id, supplier, at, a, x, c, y, bills] => Self::Settle(Settlement {
                id: (*id).into(),
                supplier: (*supplier).into(),
                at_ms: num(at)?,
                advance: (!a.is_empty()).then_some(((*a).into(), Nanos(num(x)?))),
                cash: (!c.is_empty()).then_some(((*c).into(), Nanos(num(y)?))),
                invoices: bills.split(',').map(str::to_owned).collect(),
            }),
            _ => return Err(Error::Corrupt),
        })
    }
}

#[derive(Default)]
pub(super) struct Cash {
    pub(super) records: BTreeMap<String, Movement>,
    credits: BTreeSet<(String, String)>,
    references: BTreeSet<String>,
    remaining: BTreeMap<String, (String, u64, u64)>,
    refundable: BTreeMap<String, (String, String, u64, u64)>,
    advances: BTreeMap<String, (String, u64, u64)>,
    pub(super) settled: BTreeMap<(String, String), String>,
}

fn take(source: &mut (String, u64, u64), party: &str, at: u64, n: u64) -> Result<()> {
    if source.0 != party {
        return Err(Error::WrongParty);
    }
    if source.1 > at {
        return Err(Error::OutOfTerm);
    }
    source.2 = source.2.checked_sub(n).ok_or(Error::Mismatch)?;
    Ok(())
}

impl State {
    pub(super) fn record(&mut self, m: Movement) -> Result<Write> {
        let id = key(&m);
        if !valid(id) {
            return Err(Error::Invalid);
        }
        let cash = &mut self.money;
        if let Some(old) = cash.records.get(id) {
            return if old == &m {
                Ok(Write::Replay)
            } else {
                Err(Error::Conflict)
            };
        }
        if !cash.references.insert(id.to_owned()) {
            return Err(Error::Conflict);
        }
        self.allocate(&m)?;
        self.money.records.insert(id.to_owned(), m);
        Ok(Write::Recorded)
    }

    fn allocate(&mut self, m: &Movement) -> Result<()> {
        let cash = &mut self.money;
        let id = key(m);
        let at = m.at();
        match m {
            Movement::Credit {
                credit,
                account,
                amount,
                ..
            } => {
                if !valid(account) || !crate::entries::credit_id(credit) || amount.0 == 0 {
                    return Err(Error::Invalid);
                }
                if !cash.credits.insert((account.clone(), credit.clone())) {
                    return Err(Error::Conflict);
                }
                cash.remaining
                    .insert(id.to_owned(), (account.clone(), at, amount.0));
            }
            Movement::Advance {
                supplier, amount, ..
            } => {
                if !valid(supplier) || amount.0 == 0 {
                    return Err(Error::Invalid);
                }
                cash.advances
                    .insert(id.to_owned(), (supplier.clone(), at, amount.0));
            }
            Movement::Apply {
                receipt,
                account,
                request,
                amount,
                ..
            } => {
                if amount.0 == 0 {
                    return Err(Error::Invalid);
                }
                let line = self
                    .orders
                    .get_mut(&(account.clone(), request.clone()))
                    .ok_or(Error::Missing)?;
                if at < line.trade.at_ms {
                    return Err(Error::OutOfTerm);
                }
                take(
                    cash.remaining.get_mut(receipt).ok_or(Error::Missing)?,
                    account,
                    at,
                    amount.0,
                )?;
                line.receivable = line
                    .receivable
                    .checked_sub(amount.0)
                    .ok_or(Error::Mismatch)?;
                cash.refundable.insert(
                    id.to_owned(),
                    (account.clone(), request.clone(), at, amount.0),
                );
            }
            Movement::Refund {
                allocation,
                account,
                amount,
                ..
            } => {
                if amount.0 == 0 {
                    return Err(Error::Invalid);
                }
                let (owner, request, applied, value) =
                    cash.refundable.get_mut(allocation).ok_or(Error::Missing)?;
                if owner != account {
                    return Err(Error::WrongParty);
                }
                if at < *applied {
                    return Err(Error::OutOfTerm);
                }
                *value = value.checked_sub(amount.0).ok_or(Error::Mismatch)?;
                let line = self
                    .orders
                    .get_mut(&(account.clone(), request.clone()))
                    .ok_or(Error::Missing)?;
                line.refunded = line.refunded.checked_add(amount.0).ok_or(Error::Overflow)?;
            }
            Movement::Settle(batch) => self.settle(batch)?,
        }
        Ok(())
    }

    fn settle(&mut self, batch: &Settlement) -> Result<()> {
        if batch.invoices.is_empty()
            || batch.invoices.len() > 1024
            || !batch.invoices.windows(2).all(|v| v[0] < v[1])
        {
            return Err(Error::Invalid);
        }
        let mut due = 0_u64;
        for id in &batch.invoices {
            let key = (batch.supplier.clone(), id.clone());
            let trade_key = self.bills.get(&key).ok_or(Error::Missing)?;
            let line = self.orders.get(trade_key).ok_or(Error::Missing)?;
            let invoice = line.invoice.as_ref().ok_or(Error::Missing)?;
            if line.dispute.is_some() {
                return Err(Error::Conflict);
            }
            if batch.at_ms < line.reviewed_at {
                return Err(Error::OutOfTerm);
            }
            if self.money.settled.insert(key, batch.id.clone()).is_some() {
                return Err(Error::Conflict);
            }
            due = due.checked_add(invoice.amount).ok_or(Error::Overflow)?;
        }
        if let Some((id, amount)) = &batch.advance {
            if amount.0 == 0 {
                return Err(Error::Invalid);
            }
            take(
                self.money.advances.get_mut(id).ok_or(Error::Missing)?,
                &batch.supplier,
                batch.at_ms,
                amount.0,
            )?;
            due = due.checked_sub(amount.0).ok_or(Error::Mismatch)?;
        }
        if let Some((id, amount)) = &batch.cash {
            if !valid(id) || amount.0 == 0 {
                return Err(Error::Invalid);
            }
            if !self.money.references.insert(id.clone()) {
                return Err(Error::Conflict);
            }
            due = due.checked_sub(amount.0).ok_or(Error::Mismatch)?;
        }
        if due != 0 {
            return Err(Error::Mismatch);
        }
        Ok(())
    }
}

impl Book {
    /// Reconcile one externally confirmed movement. No payment is initiated.
    /// # Errors
    /// Rejects missing documents, reused identifiers, mismatched amounts, invalid periods
    /// and persistence failures. A rejected batch has no partial effects.
    pub fn movement(&self, mut movement: Movement) -> Result<Write> {
        if let Movement::Settle(batch) = &mut movement {
            batch.invoices.sort();
        }
        self.post(Entry::Cash(movement))
    }

    /// Return the unallocated amount of a specific advance.
    /// # Errors
    /// Rejects missing receipts, mismatched suppliers and journal failures.
    pub fn available_advance(&self, supplier: &str, receipt: &str) -> Result<Nanos> {
        let state = self.read()?;
        let source = state.money.advances.get(receipt).ok_or(Error::Missing)?;
        if source.0 != supplier {
            return Err(Error::WrongParty);
        }
        Ok(Nanos(source.2))
    }
}
