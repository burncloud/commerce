//! Match independent USD documents and prevent settlement while a bill is disputed.
mod common;
use commerce::{Book, By, Dispute, Error, Movement, Nanos, Reference, Settlement, Source, Write};
use common::{invoice, setup, trade};

fn reference(source: Source, party: &str, id: &str) -> Reference {
    Reference {
        source,
        party: party.into(),
        id: id.into(),
    }
}

fn payment(at_ms: u64) -> Movement {
    Movement::Settle(Settlement {
        id: "batch".into(),
        supplier: "vendor".into(),
        at_ms,
        invoices: vec!["bill1".into()],
        cash: Some(("wire".into(), Nanos(71))),
        advance: None,
    })
}

#[test]
fn compare_wallet_bank_and_invoice_streams_in_both_directions() {
    let b = setup();
    let book = &b.book;
    book.trade(trade()).unwrap();
    book.invoice(invoice()).unwrap();
    book.movement(Movement::Credit {
        receipt: "bank".into(),
        credit: "c".into(),
        account: "alice".into(),
        at_ms: 2,
        amount: Nanos(102),
    })
    .unwrap();
    book.movement(payment(12)).unwrap();
    let mut sources = vec![
        (reference(Source::Receipt, "alice", "bank"), Nanos(102)),
        (reference(Source::Wallet, "alice", "c"), Nanos(102)),
        (reference(Source::Revenue, "alice", "req1"), Nanos(100)),
        (reference(Source::Invoice, "vendor", "bill1"), Nanos(71)),
        (reference(Source::Payment, "vendor", "wire"), Nanos(71)),
    ];
    assert_eq!(book.reconcile(sources.clone()).unwrap(), Vec::new());
    sources.push(sources[0].clone());
    assert!(matches!(
        book.reconcile(sources.clone()),
        Err(Error::Conflict)
    ));
    sources.pop();
    sources.pop();
    sources[1].1 = Nanos(101);
    sources.push((reference(Source::Refund, "bob", "unknown"), Nanos(0)));
    let differences = book.reconcile(sources).unwrap();
    assert_eq!(differences.len(), 3);
    assert!(differences
        .iter()
        .any(|d| d.recorded == Some(Nanos(102)) && d.external == Some(Nanos(101))));
    assert!(differences
        .iter()
        .any(|d| d.recorded == Some(Nanos(71)) && d.external.is_none()));
    assert!(differences
        .iter()
        .any(|d| d.recorded.is_none() && d.external == Some(Nanos(0))));
}

#[test]
fn disputed_invoice_cannot_be_settled_or_published_as_final_profit() {
    let b = setup();
    b.book.trade(trade()).unwrap();
    b.book.invoice(invoice()).unwrap();
    let mut dispute = Dispute {
        id: "case".into(),
        supplier: "vendor".into(),
        invoice: "bill1".into(),
        evidence: "import1".into(),
        at_ms: 12,
    };
    assert_eq!(b.book.dispute(dispute.clone()).unwrap(), Write::Recorded);
    let book = Book::open(&b.dir).unwrap();
    assert_eq!(book.dispute(dispute.clone()).unwrap(), Write::Replay);
    assert_eq!(book.profit("alice", "req1").unwrap().actual, None);
    assert_eq!(
        book.margins(By::Supplier, 0, 20).unwrap()["vendor"]
            .actual()
            .unwrap(),
        None
    );
    assert_eq!(
        book.trace("alice", "req1").unwrap().dispute.as_deref(),
        Some("case")
    );
    assert!(matches!(book.movement(payment(13)), Err(Error::Conflict)));
    assert!(matches!(
        book.resolve("case", "import1", 13),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        book.resolve("case", "approved", 11),
        Err(Error::OutOfTerm)
    ));
    assert_eq!(
        book.resolve("case", "approved", 14).unwrap(),
        Write::Recorded
    );
    assert_eq!(book.resolve("case", "approved", 14).unwrap(), Write::Replay);
    assert!(matches!(book.movement(payment(13)), Err(Error::OutOfTerm)));
    book.movement(payment(14)).unwrap();
    assert_eq!(book.profit("alice", "req1").unwrap().actual, Some(29));
    dispute.id = "case2".into();
    dispute.at_ms = 15;
    assert!(matches!(book.dispute(dispute), Err(Error::Conflict)));
}

#[test]
fn all_nanos_are_exact_through_reopen_including_u64_max() {
    let b = setup();
    for (n, v) in [0, 1, 9, 100, 1_000_000_001, u64::MAX]
        .into_iter()
        .enumerate()
    {
        let mut row = trade();
        row.request = format!("order-{n}");
        row.revenue = v;
        row.estimated = u64::MAX - v;
        b.book.trade(row.clone()).unwrap();
        let mut bill = invoice();
        bill.id = format!("bill-{n}");
        bill.request = row.request.clone();
        bill.amount = v;
        b.book.invoice(bill).unwrap();
        let p = Book::open(&b.dir)
            .unwrap()
            .profit("alice", &row.request)
            .unwrap();
        assert_eq!(p.actual, Some(0));
        assert_eq!(p.estimated, 2 * i128::from(v) - i128::from(u64::MAX));
    }
    assert!(b.book.statement(0, 15).unwrap().closing.payable > u128::from(u64::MAX));
}

#[test]
fn review_evidence_is_single_use_across_reopened_cases() {
    let b = setup();
    b.book.trade(trade()).unwrap();
    b.book.invoice(invoice()).unwrap();
    let issue = |id: &str, evidence: &str, at_ms| Dispute {
        id: id.into(),
        supplier: "vendor".into(),
        invoice: "bill1".into(),
        evidence: evidence.into(),
        at_ms,
    };
    b.book.dispute(issue("case", "doc1", 12)).unwrap();
    b.book.resolve("case", "doc2", 13).unwrap();
    let book = Book::open(&b.dir).unwrap();
    for previous in ["doc1", "doc2"] {
        assert!(matches!(
            book.dispute(issue("again", previous, 14)),
            Err(Error::Conflict)
        ));
    }
    book.dispute(issue("again", "doc3", 14)).unwrap();
    for previous in ["doc1", "doc2"] {
        assert!(matches!(
            book.resolve("again", previous, 15),
            Err(Error::Conflict)
        ));
    }
    assert_eq!(book.profit("alice", "req1").unwrap().actual, None);
    book.resolve("again", "doc4", 15).unwrap();
    assert_eq!(book.resolve("again", "doc4", 15).unwrap(), Write::Replay);
}
