//! Contract and order references are immutable. Currency is USD, amounts are nanos.
use crate::{Error, Result};

/// Which side of a transaction the contract governs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "reports", derive(serde::Deserialize))]
#[cfg_attr(feature = "reports", serde(deny_unknown_fields))]
pub enum Side {
    /// Customer sales.
    Sale,
    /// Supplier purchases.
    Purchase,
}

/// A unique contract revision for one party, official model and actual channel.
/// The UTC millisecond interval includes its start and excludes its end.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "reports", derive(serde::Deserialize))]
#[cfg_attr(feature = "reports", serde(deny_unknown_fields))]
pub struct Contract {
    /// Immutable source reference.
    pub id: String,
    /// Governing side.
    pub side: Side,
    /// Customer account or supplier identity.
    pub party: String,
    /// Official model identifier.
    pub model: String,
    /// Actual upstream channel.
    pub channel: String,
    /// Immutable reference to terms including price and discounts.
    pub price_version: String,
    /// Inclusive UTC start.
    pub start_ms: u64,
    /// Exclusive UTC end.
    pub end_ms: u64,
}

/// A reconciled wallet revenue line plus a separate purchase estimate.
/// Zero revenue can represent a failed request with a supplier cost.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Trade {
    /// Customer account.
    pub account: String,
    /// Wallet request identity within the account.
    pub request: String,
    /// Customer contract revision.
    pub sale: String,
    /// Supplier contract revision.
    pub purchase: String,
    /// UTC millisecond timestamp of this event.
    pub at_ms: u64,
    /// Posted revenue in USD nanos.
    pub revenue: u64,
    /// Estimated procurement cost in USD nanos.
    pub estimated: u64,
}

/// A final supplier invoice line, uniquely identified within its supplier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invoice {
    /// Immutable source reference.
    pub id: String,
    /// Customer account.
    pub account: String,
    /// Wallet request identity within the account.
    pub request: String,
    /// Supplier identity from the purchase contract.
    pub supplier: String,
    /// UTC millisecond timestamp of this event.
    pub at_ms: u64,
    /// Final supplier cost in USD nanos.
    pub amount: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Entry {
    Contract(Contract),
    Trade(Trade),
    Invoice(Invoice),
    Cash(crate::Movement),
    Close(u64),
    Dispute(crate::Dispute),
    Resolve(String, String, u64),
}

pub(super) fn valid(id: &str) -> bool {
    (1..=192).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_./:@+".contains(&c))
}

pub(super) fn request_id(id: &str) -> bool {
    (1..=255).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

pub(super) fn credit_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('\0')
}

pub(super) fn escape_request(id: &str) -> String {
    id.replace('%', "%25")
        .replace('|', "%7C")
        .replace('\n', "%0A")
        .replace('\r', "%0D")
}

pub(super) fn unescape_request(id: &str) -> String {
    id.replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%7C", "|")
        .replace("%25", "%")
}

fn number(raw: &str) -> Result<u64> {
    raw.parse().map_err(|_| Error::Corrupt)
}

impl Entry {
    pub(super) fn encode(&self) -> String {
        match self {
            Self::Dispute(d) => format!(
                "Q|{}|{}|{}|{}|{}",
                d.id, d.supplier, d.invoice, d.evidence, d.at_ms
            ),
            Self::Resolve(id, evidence, at) => format!("V|{id}|{evidence}|{at}"),
            Self::Close(at) => format!("L|{at}"),
            Self::Cash(m) => m.encode(),
            Self::Contract(c) => format!(
                "C|{}|{}|{}|{}|{}|{}|{}|{}",
                c.id,
                match c.side {
                    Side::Sale => "S",
                    Side::Purchase => "P",
                },
                c.party,
                c.model,
                c.channel,
                c.price_version,
                c.start_ms,
                c.end_ms
            ),
            Self::Trade(t) => format!(
                "T|{}|{}|{}|{}|{}|{}|{}",
                t.account,
                escape_request(&t.request),
                t.sale,
                t.purchase,
                t.at_ms,
                t.revenue,
                t.estimated
            ),
            Self::Invoice(i) => format!(
                "I|{}|{}|{}|{}|{}|{}",
                i.id,
                i.account,
                escape_request(&i.request),
                i.supplier,
                i.at_ms,
                i.amount
            ),
        }
    }

    pub(super) fn decode(line: &str) -> Result<Self> {
        let fields: Vec<_> = line.split('|').collect();
        let event = match fields.as_slice() {
            ["C", id, side, party, model, channel, price, start, end] => Self::Contract(Contract {
                id: (*id).into(),
                side: match *side {
                    "S" => Side::Sale,
                    "P" => Side::Purchase,
                    _ => return Err(Error::Corrupt),
                },
                party: (*party).into(),
                model: (*model).into(),
                channel: (*channel).into(),
                price_version: (*price).into(),
                start_ms: number(start)?,
                end_ms: number(end)?,
            }),
            ["T", account, request, sale, purchase, at, revenue, estimated] => Self::Trade(Trade {
                account: (*account).into(),
                request: unescape_request(request),
                sale: (*sale).into(),
                purchase: (*purchase).into(),
                at_ms: number(at)?,
                revenue: number(revenue)?,
                estimated: number(estimated)?,
            }),
            ["I", id, account, request, supplier, at, amount] => Self::Invoice(Invoice {
                id: (*id).into(),
                account: (*account).into(),
                request: unescape_request(request),
                supplier: (*supplier).into(),
                at_ms: number(at)?,
                amount: number(amount)?,
            }),
            ["Q", id, supplier, invoice, evidence, at] => Self::Dispute(crate::Dispute {
                id: (*id).into(),
                supplier: (*supplier).into(),
                invoice: (*invoice).into(),
                evidence: (*evidence).into(),
                at_ms: number(at)?,
            }),
            ["V", id, evidence, at] => Self::Resolve((*id).into(), (*evidence).into(), number(at)?),
            ["L", at] => Self::Close(number(at)?),
            other => Self::Cash(crate::Movement::decode(other)?),
        };
        if event.encode() != line {
            return Err(Error::Corrupt);
        }
        Ok(event)
    }
}
