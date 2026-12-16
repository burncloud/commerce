//! Archive the authenticated input independently of successful matching or payment.
//! A retry can never overwrite an earlier submission.
//! An order is a single successful dispatch. Multi-attempt costs
//! require the separate attempt-level report, never silently skipped.
//! Trusted local operator import. The gateway wallet remains strictly read-only.
use super::{
    ensure, evidence::Charges, object, read, report, snapshot, verify, Permit, Proof, Result,
    Snapshot, DENIED, INVALID, LIMIT, STORAGE,
};
use commerce::{
    Balances, Batch, Book, Contract, Invoice, Movement, Nanos, Reference, Side, Source, Trade,
};
use ring::digest::{digest, SHA256};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::{
    fs::File,
    io::Write,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    scope: Permit,
    bank_key: String,
    finance_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    schema: String,
    control_sha256: String,
    expires_ms: u64,
    currency: String,
    posted_ms: u64,
    #[serde(default)]
    invoice_times: Vec<(String, u64)>,
    report_from: u64,
    report_until: u64,
    contracts: Vec<Contract>,
    statements: String,
    bank: Proof,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bank {
    schema: String,
    realm: String,
    account: String,
    currency: String,
    movements: Vec<Movement>,
}

fn sha(s: &str) -> String {
    hex::encode(digest(&SHA256, s.as_bytes()))
}

fn reference(source: Source, party: &str, id: &str, n: Nanos) -> (Reference, Nanos) {
    (
        Reference {
            source,
            party: party.into(),
            id: id.into(),
        },
        n,
    )
}

fn contract<'a>(
    terms: &'a [Contract],
    side: Side,
    model: &str,
    channel: &str,
    at: u64,
    price: &str,
) -> Result<&'a Contract> {
    let mut choices = terms.iter().filter(|c| {
        c.side == side
            && c.model == model
            && c.channel == channel
            && (c.start_ms..c.end_ms).contains(&at)
    });
    let first = choices.next().ok_or(INVALID)?;
    ensure(
        choices.next().is_none() && first.price_version == price,
        INVALID,
    )?;
    Ok(first)
}

fn balances(b: Balances) -> Value {
    json!({"receivable":b.receivable.to_string(),"unallocated":b.unallocated.to_string(),
        "payable":b.payable.to_string(),"prepaid":b.prepaid.to_string(),"pending_estimates":b.pending_estimates.to_string()})
}

fn archive(dir: &Path, control: &str, raw: &str) -> Result<String> {
    let data = json!({"control":control,"proof":raw}).to_string();
    let id = sha(&data);
    let path = dir.join(format!("origin-{id}.json"));
    let lock = File::options()
        .read(true)
        .write(true)
        .open(dir.join("commerce.lock"))
        .map_err(|_| STORAGE)?;
    lock.lock().map_err(|_| STORAGE)?;
    if path.try_exists().map_err(|_| STORAGE)? {
        ensure(
            std::fs::read_to_string(&path).map_err(|_| STORAGE)? == data,
            STORAGE,
        )?;
    } else {
        let tmp = dir.join("origin.pending");
        if tmp.try_exists().map_err(|_| STORAGE)? {
            std::fs::remove_file(&tmp).map_err(|_| STORAGE)?;
        }
        let mut f = File::create_new(&tmp).map_err(|_| STORAGE)?;
        f.write_all(data.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|_| STORAGE)?;
        drop(f);
        std::fs::hard_link(&tmp, &path).map_err(|_| STORAGE)?;
        std::fs::remove_file(&tmp).map_err(|_| STORAGE)?;
    }
    #[cfg(unix)]
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| STORAGE)?;
    Ok(id)
}

fn apply_invoice_times(invoices: &mut [Invoice], times: Vec<(String, u64)>) -> Result<()> {
    ensure(times.len() <= invoices.len(), INVALID)?;
    let mut remaining = std::collections::BTreeMap::new();
    for (id, at) in times {
        ensure(remaining.insert(id, at).is_none(), INVALID)?;
    }
    for invoice in invoices {
        if let Some(at) = remaining.remove(&invoice.id) {
            ensure(at <= invoice.at_ms, INVALID)?;
            invoice.at_ms = at;
        }
    }
    ensure(remaining.is_empty(), INVALID)
}

struct Import {
    batch: Batch,
    sources: Vec<(Reference, Nanos)>,
    details: Vec<Value>,
    incomplete: bool,
}

impl Import {
    fn from_gateway(
        scope: &Permit,
        order: Order,
        mut charges: Charges<'_>,
        snapshot: &Snapshot,
    ) -> Result<Self> {
        let mut batch = Batch {
            contracts: order.contracts,
            ..Batch::default()
        };
        let mut sources = Vec::new();
        let mut details = Vec::new();
        let mut incomplete = false;
        for row in &snapshot.rows {
            let get = |name: &str| row.try_get::<&str, _>(name).map_err(|_| STORAGE);
            let request = get("request")?;
            let channel = get("channel")?;
            let at = u64::try_from(row.try_get::<i64, _>("service_ms").map_err(|_| STORAGE)?)
                .map_err(|_| STORAGE)?;
            let a = report::evaluate(row, channel, &mut charges)?;
            ensure(a.last && !a.failed && at <= order.posted_ms, INVALID)?;
            let sale = contract(
                &batch.contracts,
                Side::Sale,
                &a.model,
                channel,
                at,
                get("version")?,
            )?;
            let buy = contract(
                &batch.contracts,
                Side::Purchase,
                &a.model,
                channel,
                at,
                get("discount")?,
            )?;
            ensure(
                sale.party == scope.account
                    && (a.detail["supplier"].is_null() || a.detail["supplier"] == buy.party),
                INVALID,
            )?;
            sources.push(reference(
                Source::Revenue,
                &scope.account,
                request,
                Nanos(a.revenue),
            ));
            batch.trades.push(Trade {
                account: scope.account.clone(),
                request: request.into(),
                sale: sale.id.clone(),
                purchase: buy.id.clone(),
                at_ms: at,
                revenue: a.revenue,
                estimated: a.estimated.ok_or(INVALID)?,
            });
            let mut detail = a.detail;
            detail["service_ms"] = json!(at);
            detail["official"] = json!(get("official")?);
            detail["sale"] = json!(sale.id);
            detail["purchase"] = json!(buy.id);
            detail["discount"] = json!(buy.price_version);
            detail["price"] = json!(sale.price_version);
            if let Some(amount) = a.actual {
                let id = invoice_key(&detail)?;
                detail["invoice_key"] = json!(id);
                batch.invoices.push(Invoice {
                    id,
                    account: scope.account.clone(),
                    request: request.into(),
                    supplier: buy.party.clone(),
                    at_ms: order.posted_ms,
                    amount,
                });
            } else {
                incomplete = true;
            }
            details.push(detail);
        }
        apply_invoice_times(&mut batch.invoices, order.invoice_times)?;
        details.extend(charges.unmatched()?);
        for detail in &details {
            if detail["request"].is_null() {
                incomplete = true;
            }
            if let Some(amount) = detail["billed_nanos"].as_str() {
                sources.push(reference(
                    Source::Invoice,
                    detail["supplier"].as_str().ok_or(INVALID)?,
                    &invoice_key(detail)?,
                    Nanos(amount.parse().map_err(|_| INVALID)?),
                ));
            }
        }
        for (key, n) in &snapshot.credits {
            sources.push(reference(Source::Wallet, &scope.account, key, Nanos(*n)));
        }
        Ok(Self {
            batch,
            sources,
            details,
            incomplete,
        })
    }

    fn cash(&mut self, bank: Bank, snapshot: &Snapshot, now: u64) -> Result<()> {
        for m in bank.movements {
            let account = &bank.account;
            let at = match &m {
                Movement::Credit {
                    receipt,
                    credit,
                    account: a,
                    at_ms,
                    amount,
                } => {
                    ensure(
                        a == account && snapshot.credits.get(credit) == Some(&amount.0),
                        INVALID,
                    )?;
                    self.sources
                        .push(reference(Source::Receipt, account, receipt, *amount));
                    *at_ms
                }
                Movement::Refund {
                    receipt,
                    account: a,
                    at_ms,
                    amount,
                    ..
                } => {
                    ensure(a == account, INVALID)?;
                    self.sources
                        .push(reference(Source::Refund, account, receipt, *amount));
                    *at_ms
                }
                Movement::Advance {
                    receipt,
                    supplier,
                    at_ms,
                    amount,
                } => {
                    self.sources
                        .push(reference(Source::Payment, supplier, receipt, *amount));
                    *at_ms
                }
                Movement::Apply {
                    account: a, at_ms, ..
                } => {
                    ensure(a == account, INVALID)?;
                    *at_ms
                }
                Movement::Settle(b) => {
                    ensure(
                        !self.incomplete
                            && b.invoices.iter().all(|id| {
                                self.batch
                                    .invoices
                                    .iter()
                                    .any(|i| &i.id == id && i.supplier == b.supplier)
                            }),
                        INVALID,
                    )?;
                    if let Some((receipt, n)) = &b.cash {
                        self.sources
                            .push(reference(Source::Payment, &b.supplier, receipt, *n));
                    }
                    b.at_ms
                }
            };
            ensure(at <= now, INVALID)?;
            self.batch.movements.push(m);
        }
        Ok(())
    }
}

fn invoice_key(line: &Value) -> Result<String> {
    let parts =
        ["supplier", "channel", "statement_id", "line"].map(|k| line[k].as_str().ok_or(INVALID));
    let [a, b, c, d] = parts;
    Ok(sha(&json!([a?, b?, c?, d?]).to_string()))
}

pub(super) fn run() -> Result<(Value, bool)> {
    let mut args = std::env::args_os().skip(2);
    let (Some(control), Some(dir), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: commerce-margin --post CONTROL.json BOOK_DIR");
    };
    let config = read(File::open(control).map_err(|_| DENIED)?, 1_048_576)?;
    let policy: Policy = object(&config)?;
    let p = &policy.scope;
    ensure(
        !p.account.is_empty()
            && !p.realm.is_empty()
            && p.from_ms >= 0
            && p.from_ms < p.until_ms
            && p.reviews.is_empty()
            && policy.finance_key != policy.bank_key
            && [&policy.finance_key, &policy.bank_key]
                .iter()
                .all(|k| *k != &p.reader_key && p.suppliers.iter().all(|c| &c.public_key != *k)),
        DENIED,
    )?;
    let raw = read(std::io::stdin().lock(), 16 * 1024 * 1024)?;
    let proof: Proof = object(&raw)?;
    verify(&policy.finance_key, &proof.query, &proof.signature).map_err(|_| DENIED)?;
    let order: Order = object(&proof.query)?;
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| DENIED)?
            .as_millis(),
    )
    .map_err(|_| DENIED)?;
    ensure(
        order.schema == "burncloud.post.v1"
            && order.currency == "USD"
            && order.control_sha256 == sha(&config)
            && order.expires_ms > now
            && order.expires_ms <= now.saturating_add(300_000)
            && order.posted_ms <= now
            && order.report_from < order.report_until
            && order.report_until <= now
            && order.contracts.len() <= LIMIT,
        DENIED,
    )?;
    verify(&policy.bank_key, &order.bank.query, &order.bank.signature)?;
    let bank: Bank = object(&order.bank.query)?;
    ensure(
        bank.schema == "burncloud.cash.v1"
            && bank.realm == p.realm
            && bank.account == p.account
            && bank.currency == "USD"
            && bank.movements.len() <= LIMIT,
        INVALID,
    )?;
    let charges = Charges::authenticate(p, &order.statements)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| STORAGE)?;
    let snapshot = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(45), snapshot(p, true))
            .await
            .map_err(|_| STORAGE)?
    })?;
    let (start, end) = (order.report_from, order.report_until);
    let mut import = Import::from_gateway(p, order, charges, &snapshot)?;
    import.cash(bank, &snapshot, now)?;
    let book = Book::open(&dir).map_err(|_| STORAGE)?;
    let origin = archive(Path::new(&dir), &config, &raw)?;
    let result = book
        .import(import.batch, start, end, import.sources)
        .map_err(|_| "book rejected import")?;
    let differences:Vec<_>=result.differences.iter().map(|d|json!({"source":format!("{:?}",d.reference.source),"party":d.reference.party,
        "id":d.reference.id,"recorded":d.recorded.map(|n|n.0.to_string()),"external":d.external.map(|n|n.0.to_string())})).collect();
    let complete = !import.incomplete
        && differences.is_empty()
        && result.pending.is_empty()
        && result.missing_movements.is_empty()
        && result.disputes.is_empty();
    let f = result.period.changes;
    let due: std::collections::BTreeMap<_, _> =
        result.due.iter().map(|(k, n)| (k, n.to_string())).collect();
    let movement_totals = json!({"sales":f.sales.to_string(),"received":f.received.to_string(),"allocated":f.allocated.to_string(),
        "refunds":f.refunds.to_string(),"billed":f.billed.to_string(),"advanced":f.advanced.to_string(),
        "offset":f.offset.to_string(),"paid_direct":f.paid_direct.to_string(),"estimates":f.estimates.to_string(),
        "confirmed_estimates":f.confirmed_estimates.to_string()});
    Ok((
        json!({"origin":origin,"currency":"USD","from_ms":start,"until_ms":end,"added":result.added,
        "opening":balances(result.period.opening),"changes":movement_totals,"closing":balances(result.period.closing),
        "due":due,"pending":result.pending,"missing_movements":result.missing_movements,"disputes":result.disputes,"details":import.details,"differences":differences,"complete":complete}),
        complete,
    ))
}

#[cfg(test)]
mod tests {
    use super::{apply_invoice_times, Invoice};

    #[test]
    fn mixed_invoice_times_are_explicit_and_match_exactly_once() {
        let line = |id: &str| Invoice {
            id: id.into(),
            account: "alice".into(),
            request: id.into(),
            supplier: "vendor".into(),
            at_ms: 30,
            amount: 71,
        };
        let mut invoices = [line("a"), line("b")];
        apply_invoice_times(&mut invoices, Vec::new()).unwrap();
        assert_eq!(invoices, [line("a"), line("b")]);
        apply_invoice_times(&mut invoices, vec![("a".into(), 15)]).unwrap();
        assert_eq!((invoices[0].at_ms, invoices[1].at_ms), (15, 30));
        for times in [
            vec![("x".into(), 10)],
            vec![("a".into(), 15), ("a".into(), 15)],
            vec![("b".into(), 31)],
        ] {
            assert!(apply_invoice_times(&mut invoices, times).is_err());
        }
    }
}
