//! Reconstruct validated documents in posting order.
use crate::entries::valid;
use crate::{Contract, Entry, Error, Invoice, Profit, Result, Side, Trade, Write};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct State {
    pub(super) case_evidence: BTreeSet<String>,
    pub(super) disputes: BTreeMap<String, crate::Dispute>,
    pub(super) resolutions: BTreeMap<String, (String, u64)>,
    pub(super) locked_before: u64,
    pub(super) contracts: BTreeMap<String, Contract>,
    pub(super) orders: BTreeMap<(String, String), Line>,
    pub(super) bills: BTreeMap<(String, String), (String, String)>,
    pub(super) money: crate::cash::Cash,
}

pub(super) struct Line {
    pub(super) dispute: Option<String>,
    pub(super) reviewed_at: u64,
    pub(super) trade: Trade,
    pub(super) receivable: u64,
    pub(super) refunded: u64,
    pub(super) invoice: Option<Invoice>,
}

impl Line {
    pub(super) fn profit(&self) -> Profit {
        let sales = i128::from(self.trade.revenue) - i128::from(self.refunded);
        Profit {
            estimated: sales - i128::from(self.trade.estimated),
            actual: self
                .invoice
                .as_ref()
                .filter(|_| self.dispute.is_none())
                .map(|i| sales - i128::from(i.amount)),
        }
    }
}

fn replay<T: PartialEq>(same: &T, new: &T) -> Result<Write> {
    if same == new {
        Ok(Write::Replay)
    } else {
        Err(Error::Conflict)
    }
}

impl State {
    pub(super) fn load(text: &str) -> Result<Self> {
        let mut state = Self::default();
        for row in text.split_terminator('\n') {
            if state
                .apply(Entry::decode(row)?)
                .map_err(|_| Error::Corrupt)?
                != Write::Recorded
            {
                return Err(Error::Corrupt);
            }
        }
        Ok(state)
    }

    pub(super) fn line(&self, account: &str, request: &str) -> Result<&Line> {
        self.orders
            .get(&(account.to_owned(), request.to_owned()))
            .ok_or(Error::Missing)
    }

    pub(super) fn apply(&mut self, entry: Entry) -> Result<Write> {
        let (at, outcome) = match entry {
            Entry::Dispute(d) => (d.at_ms, self.dispute(d)?),
            Entry::Resolve(id, evidence, at) => (at, self.resolve(id, evidence, at)?),
            Entry::Trade(t) => (t.at_ms, self.add_trade(t)?),
            Entry::Invoice(i) => (i.at_ms, self.add_invoice(i)?),
            Entry::Cash(m) => (m.at(), self.record(m)?),
            Entry::Contract(c) => return self.add_contract(c),
            Entry::Close(end) => {
                if end == 0 || end < self.locked_before {
                    return Err(Error::OutOfTerm);
                }
                if end == self.locked_before {
                    return Ok(Write::Replay);
                }
                self.locked_before = end;
                return Ok(Write::Recorded);
            }
        };
        if at == u64::MAX || (at < self.locked_before && outcome == Write::Recorded) {
            return Err(Error::OutOfTerm);
        }
        Ok(outcome)
    }

    fn add_contract(&mut self, c: Contract) -> Result<Write> {
        if c.start_ms >= c.end_ms
            || ![&c.id, &c.party, &c.model, &c.channel, &c.price_version]
                .iter()
                .all(|v| valid(v))
        {
            return Err(Error::Invalid);
        }
        if let Some(previous) = self.contracts.get(&c.id) {
            return replay(previous, &c);
        }
        if self.contracts.values().any(|old| {
            old.party == c.party
                && old.model == c.model
                && old.side == c.side
                && old.channel == c.channel
                && old.start_ms < c.end_ms
                && old.end_ms > c.start_ms
        }) {
            return Err(Error::Conflict);
        }
        self.contracts.insert(c.id.clone(), c);
        Ok(Write::Recorded)
    }

    fn add_trade(&mut self, t: Trade) -> Result<Write> {
        if !crate::entries::request_id(&t.request) {
            return Err(Error::Invalid);
        }
        let key = (t.account.clone(), t.request.clone());
        if let Some(line) = self.orders.get(&key) {
            return replay(&line.trade, &t);
        }
        let sale = self.contracts.get(&t.sale).ok_or(Error::Missing)?;
        let purchase = self.contracts.get(&t.purchase).ok_or(Error::Missing)?;
        if sale.side != Side::Sale
            || purchase.side != Side::Purchase
            || sale.party != t.account
            || sale.model != purchase.model
            || sale.channel != purchase.channel
        {
            return Err(Error::WrongParty);
        }
        if [sale, purchase]
            .iter()
            .any(|c| !(c.start_ms..c.end_ms).contains(&t.at_ms))
        {
            return Err(Error::OutOfTerm);
        }
        self.orders.insert(
            key,
            Line {
                dispute: None,
                reviewed_at: 0,
                receivable: t.revenue,
                refunded: 0,
                trade: t,
                invoice: None,
            },
        );
        Ok(Write::Recorded)
    }

    fn add_invoice(&mut self, i: Invoice) -> Result<Write> {
        if !valid(&i.id) {
            return Err(Error::Invalid);
        }
        let line = self
            .orders
            .get_mut(&(i.account.clone(), i.request.clone()))
            .ok_or(Error::Missing)?;
        if let Some(old) = &line.invoice {
            return replay(old, &i);
        }
        let purchase = self
            .contracts
            .get(&line.trade.purchase)
            .ok_or(Error::Missing)?;
        if i.supplier != purchase.party {
            return Err(Error::WrongParty);
        }
        if i.at_ms < line.trade.at_ms {
            return Err(Error::OutOfTerm);
        }
        if self
            .bills
            .insert(
                (i.supplier.clone(), i.id.clone()),
                (i.account.clone(), i.request.clone()),
            )
            .is_some()
        {
            return Err(Error::Conflict);
        }
        line.reviewed_at = i.at_ms;
        line.invoice = Some(i);
        Ok(Write::Recorded)
    }
}
