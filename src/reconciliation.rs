//! Independent statement matching and explicit supplier invoice holds.
use crate::entries::valid;
use crate::{Book, Entry, Error, Movement, Nanos, Result, State, Write};
use std::collections::BTreeMap;

/// Identity of one independent document line.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Reference {
    /// Originating document stream.
    pub source: Source,
    /// Customer for inbound or refunded money, supplier for procurement.
    pub party: String,
    /// Unique identifier in this stream and party scope.
    pub id: String,
}

/// Independent streams to compare. Receipt reversals and credits remain distinct.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Source {
    /// Revenue per wallet request.
    Revenue,
    /// Wallet top-up per credit ID.
    Wallet,
    /// Inbound bank payment.
    Receipt,
    /// Final supplier invoice.
    Invoice,
    /// Outgoing cash paid to the supplier, including advances.
    Payment,
    /// Cash reimbursed to the customer.
    Refund,
}

/// Each side of a mismatch. Missing evidence is distinct from zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Difference {
    /// Unmatched document identity.
    pub reference: Reference,
    /// Amount locally recognized.
    pub recorded: Option<Nanos>,
    /// Counterpart amount.
    pub external: Option<Nanos>,
}

/// A disputed final invoice line. An existing case is immutable.
/// Resolve only when independent evidence confirms the unchanged original amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispute {
    /// Case identifier.
    pub id: String,
    /// Invoice issuer.
    pub supplier: String,
    /// Invoice line to freeze.
    pub invoice: String,
    /// Reference to the independent discrepancy report.
    pub evidence: String,
    /// UTC milliseconds of review.
    pub at_ms: u64,
}

impl State {
    fn documents(&self) -> BTreeMap<Reference, Nanos> {
        let mut map = BTreeMap::new();
        let mut push = |source: Source, party: &str, id: &str, value: Nanos| {
            map.insert(
                Reference {
                    source,
                    party: party.into(),
                    id: id.into(),
                },
                value,
            );
        };
        for row in self.orders.values() {
            let t = &row.trade;
            push(Source::Revenue, &t.account, &t.request, Nanos(t.revenue));
            if let Some(i) = &row.invoice {
                push(Source::Invoice, &i.supplier, &i.id, Nanos(i.amount));
            }
        }
        for movement in self.money.records.values() {
            match movement {
                Movement::Credit {
                    receipt,
                    credit,
                    account,
                    amount,
                    ..
                } => {
                    push(Source::Receipt, account, receipt, *amount);
                    push(Source::Wallet, account, credit, *amount);
                }
                Movement::Refund {
                    receipt,
                    account,
                    amount,
                    ..
                } => push(Source::Refund, account, receipt, *amount),
                Movement::Advance {
                    receipt,
                    supplier,
                    amount,
                    ..
                } => push(Source::Payment, supplier, receipt, *amount),
                Movement::Settle(b) => {
                    if let Some((receipt, amount)) = &b.cash {
                        push(Source::Payment, &b.supplier, receipt, *amount);
                    }
                }
                Movement::Apply { .. } => {}
            }
        }
        map
    }

    pub(super) fn dispute(&mut self, d: Dispute) -> Result<Write> {
        if !valid(&d.id) || !valid(&d.evidence) {
            return Err(Error::Invalid);
        }
        if let Some(old) = self.disputes.get(&d.id) {
            return if *old == d {
                Ok(Write::Replay)
            } else {
                Err(Error::Conflict)
            };
        }
        let key = (d.supplier.clone(), d.invoice.clone());
        let order = self.bills.get(&key).ok_or(Error::Missing)?;
        let line = self.orders.get_mut(order).ok_or(Error::Missing)?;
        if self.money.settled.contains_key(&key) || line.dispute.is_some() {
            return Err(Error::Conflict);
        }
        if d.at_ms < line.reviewed_at {
            return Err(Error::OutOfTerm);
        }
        if !self.case_evidence.insert(d.evidence.clone()) {
            return Err(Error::Conflict);
        }
        line.dispute = Some(d.id.clone());
        self.disputes.insert(d.id.clone(), d);
        Ok(Write::Recorded)
    }

    pub(super) fn resolve(&mut self, id: String, evidence: String, at: u64) -> Result<Write> {
        let case = self.disputes.get(&id).ok_or(Error::Missing)?;
        if !valid(&evidence) || evidence == case.evidence {
            return Err(Error::Invalid);
        }
        if let Some((existing, ts)) = self.resolutions.get(&id) {
            return if *existing == evidence && *ts == at {
                Ok(Write::Replay)
            } else {
                Err(Error::Conflict)
            };
        }
        if at < case.at_ms {
            return Err(Error::OutOfTerm);
        }
        let key = (case.supplier.clone(), case.invoice.clone());
        let order = self.bills.get(&key).ok_or(Error::Missing)?;
        let line = self.orders.get_mut(order).ok_or(Error::Missing)?;
        if line.dispute.as_ref() != Some(&id) {
            return Err(Error::Conflict);
        }
        if !self.case_evidence.insert(evidence.clone()) {
            return Err(Error::Conflict);
        }
        line.reviewed_at = at;
        line.dispute = None;
        self.resolutions.insert(id, (evidence, at));
        Ok(Write::Recorded)
    }
}

impl Book {
    /// Compare complete independent statements against the current book, including extra rows.
    /// # Errors
    /// Duplicate or malformed references and unreadable journal data are errors.
    pub fn reconcile(
        &self,
        external: impl IntoIterator<Item = (Reference, Nanos)>,
    ) -> Result<Vec<Difference>> {
        self.read()?.reconcile(external)
    }

    /// Block payment and final profit publication on a disputed supplier invoice.
    /// # Errors
    /// Requires an unpaid invoice and unique review evidence in an open period.
    pub fn dispute(&self, case: Dispute) -> Result<Write> {
        self.post(Entry::Dispute(case))
    }

    /// Confirm an unchanged disputed invoice against a separate resolution document.
    /// # Errors
    /// Rejects missing, conflicting or closed cases, missing evidence and journal failures.
    pub fn resolve(&self, id: &str, evidence: &str, at_ms: u64) -> Result<Write> {
        self.post(Entry::Resolve(id.into(), evidence.into(), at_ms))
    }
}

impl State {
    pub(super) fn reconcile(
        &self,
        external: impl IntoIterator<Item = (Reference, Nanos)>,
    ) -> Result<Vec<Difference>> {
        let expected = self.documents();
        let mut supplied = BTreeMap::new();
        for (k, v) in external {
            let id_ok = match k.source {
                Source::Revenue => crate::entries::request_id(&k.id),
                Source::Wallet => crate::entries::credit_id(&k.id),
                Source::Receipt | Source::Invoice | Source::Payment | Source::Refund => {
                    valid(&k.id)
                }
            };
            if !id_ok || !valid(&k.party) {
                return Err(Error::Invalid);
            }
            if supplied.insert(k, v).is_some() {
                return Err(Error::Conflict);
            }
        }
        let mut out = Vec::new();
        for (k, v) in expected {
            let other = supplied.remove(&k);
            if other != Some(v) {
                out.push(Difference {
                    reference: k,
                    recorded: Some(v),
                    external: other,
                });
            }
        }
        out.extend(supplied.into_iter().map(|(reference, amount)| Difference {
            reference,
            recorded: None,
            external: Some(amount),
        }));
        Ok(out)
    }
}
