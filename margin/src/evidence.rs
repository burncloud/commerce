//! Bind every invoice line to a unique supplier, signed document and original attempt.
use super::{decode, ensure, object, verify, Permit, Result, INVALID, LIMIT};
use ring::digest::{digest, SHA256};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Control {
    pub(super) supplier: String,
    pub(super) channel: String,
    pub(super) statement_id: String,
    pub(super) public_key: String,
    from_ms: i64,
    until_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    decision: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    schema: String,
    account: String,
    realm: String,
    supplier: String,
    trace: String,
    reference: String,
    statement_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    action: String,
    statement: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bill {
    schema: String,
    channel: String,
    statement_id: String,
    currency: String,
    from_ms: i64,
    until_ms: i64,
    lines: Vec<Line>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Line {
    pub(super) id: String,
    trace: String,
    pub(super) model: String,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    cost_nanos: String,
}

impl Line {
    pub(super) fn usage(&self) -> [u64; 3] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.output_tokens,
        ]
    }

    pub(super) fn amount(&self) -> Result<u64> {
        let amount = self.cost_nanos.parse::<u64>().map_err(|_| INVALID)?;
        ensure(self.cost_nanos == amount.to_string(), INVALID)?;
        Ok(amount)
    }
}

fn id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

fn trace(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 36
        && b[14] == b'4'
        && matches!(b[19], b'8' | b'9' | b'a' | b'b')
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit() && !c.is_ascii_uppercase()
            }
        })
}

struct Verified<'a> {
    control: &'a Control,
    sha256: String,
    lines: BTreeMap<String, Line>,
}

impl<'a> Verified<'a> {
    fn parse(c: &'a Control, envelope: &Envelope) -> Result<Self> {
        ensure(
            id(&c.channel)
                && id(&c.statement_id)
                && id(&c.supplier)
                && envelope.action == "supplier",
            INVALID,
        )?;
        let raw = &envelope.statement;
        verify(&c.public_key, raw, &envelope.signature)?;
        let bill: Bill = object(raw)?;
        ensure(
            bill.schema == "burncloud.supplier.v1"
                && bill.currency == "USD"
                && bill.channel == c.channel
                && bill.statement_id == c.statement_id
                && bill.from_ms == c.from_ms
                && bill.until_ms == c.until_ms
                && bill.lines.len() <= LIMIT,
            INVALID,
        )?;
        let shape: serde_json::Value = object(raw)?;
        ensure(
            shape["lines"]
                .as_array()
                .is_some_and(|a| a.iter().all(serde_json::Value::is_object)),
            INVALID,
        )?;
        let mut lines = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for line in bill.lines {
            ensure(
                id(&line.id)
                    && trace(&line.trace)
                    && ids.insert(line.id.clone())
                    && (1..=256).contains(&line.model.len())
                    && !line.model.chars().any(char::is_control)
                    && line.usage().iter().all(|n| i64::try_from(*n).is_ok()),
                INVALID,
            )?;
            line.amount()?;
            ensure(lines.insert(line.trace.clone(), line).is_none(), INVALID)?;
        }
        Ok(Self {
            control: c,
            sha256: hex::encode(digest(&SHA256, raw.as_bytes())),
            lines,
        })
    }
}

pub(super) struct Charges<'a> {
    verified: BTreeMap<&'a str, Verified<'a>>,
    approvals: BTreeMap<String, Decision>,
}

pub(super) struct Charge<'a> {
    pub(super) control: &'a Control,
    pub(super) line: Option<Line>,
    pub(super) review: Option<String>,
}

impl<'a> Charges<'a> {
    pub(super) fn authenticate(p: &'a Permit, raw: &str) -> Result<Self> {
        let envelopes: Vec<Envelope> = serde_json::from_str(raw).map_err(|_| INVALID)?;
        let shape: serde_json::Value = serde_json::from_str(raw).map_err(|_| INVALID)?;
        ensure(
            shape
                .as_array()
                .is_some_and(|a| a.iter().all(serde_json::Value::is_object)),
            INVALID,
        )?;
        ensure(
            p.suppliers.len() == envelopes.len() && envelopes.len() <= LIMIT,
            INVALID,
        )?;
        let mut verified = BTreeMap::new();
        let mut traces = BTreeSet::new();
        for (control, envelope) in p.suppliers.iter().zip(envelopes.iter()) {
            ensure(
                control.from_ms == p.from_ms
                    && control.until_ms == p.until_ms
                    && control.public_key != p.reader_key,
                INVALID,
            )?;
            let statement = Verified::parse(control, envelope)?;
            ensure(
                statement.lines.keys().all(|k| traces.insert(k.clone()))
                    && traces.len() <= LIMIT
                    && verified
                        .insert(control.channel.as_str(), statement)
                        .is_none(),
                INVALID,
            )?;
        }
        let mut approvals = BTreeMap::new();
        let mut refs = BTreeSet::new();
        for signed in &p.reviews {
            let key = p.reviewer_key.as_deref().ok_or(INVALID)?;
            ensure(
                key != p.reader_key && p.suppliers.iter().all(|c| c.public_key != key),
                INVALID,
            )?;
            verify(key, &signed.decision, &signed.signature)?;
            let review: Decision = object(&signed.decision)?;
            decode::<32>(&review.statement_sha256)?;
            ensure(
                review.schema == "burncloud.failed-charge.v1"
                    && review.account == p.account
                    && review.realm == p.realm
                    && id(&review.reference)
                    && refs.insert(review.reference.clone())
                    && approvals.insert(review.trace.clone(), review).is_none(),
                INVALID,
            )?;
        }
        Ok(Self {
            verified,
            approvals,
        })
    }

    pub(super) fn take(
        &mut self,
        channel: &str,
        attempt: &str,
        at: i64,
        failed: bool,
    ) -> Result<Option<Charge<'a>>> {
        let Some(doc) = self.verified.get_mut(channel) else {
            return Ok(None);
        };
        ensure(
            (doc.control.from_ms..doc.control.until_ms).contains(&at),
            INVALID,
        )?;
        let line = doc.lines.remove(attempt);
        let review = if let Some(r) = self.approvals.remove(attempt) {
            ensure(
                failed
                    && line.is_some()
                    && r.statement_sha256 == doc.sha256
                    && r.supplier == doc.control.supplier,
                INVALID,
            )?;
            Some(r.reference)
        } else {
            None
        };
        Ok(Some(Charge {
            control: doc.control,
            line,
            review,
        }))
    }

    pub(super) fn unmatched(&self) -> Result<Vec<serde_json::Value>> {
        ensure(self.approvals.is_empty(), INVALID)?;
        let mut rows = Vec::new();
        for doc in self.verified.values() {
            for (trace, line) in &doc.lines {
                rows.push(serde_json::json!({"request":null,"trace":trace,"supplier":doc.control.supplier,
                    "channel":doc.control.channel,"statement_id":doc.control.statement_id,"line":line.id,
                    "model":line.model,"usage":line.usage(),"billed_nanos":line.cost_nanos,
                    "reason":"no_local_match","statement_sha256":doc.sha256}));
            }
        }
        Ok(rows)
    }

    pub(super) fn finish(self) -> Result<()> {
        ensure(
            self.approvals.is_empty() && self.verified.values().all(|doc| doc.lines.is_empty()),
            "unmatched supplier evidence",
        )
    }
}
