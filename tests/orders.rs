//! Acceptance tests for commercial orders and procurement evidence.
mod common;
use commerce::{Book, Error, Side, Write};
use common::{contract, invoice, setup, trade};
use std::{fs, sync::Barrier, thread};

#[test]
fn linked_versions_are_immutable_and_half_open() {
    let b = setup();
    let book = &b.book;
    let sale = contract("sell", Side::Sale, "alice");
    assert_eq!(book.contract(sale.clone()).unwrap(), Write::Replay);
    let mut revision = sale.clone();
    revision.id = "rev".into();
    assert!(matches!(
        book.contract(revision.clone()),
        Err(Error::Conflict)
    ));
    revision.start_ms = 100;
    revision.end_ms = 110;
    book.contract(revision).unwrap();
    let mut bad = trade();
    bad.at_ms = 100;
    assert!(matches!(book.trade(bad.clone()), Err(Error::OutOfTerm)));
    bad.at_ms = 1;
    assert_eq!(book.trade(bad.clone()).unwrap(), Write::Recorded);
    bad.revenue = 0;
    assert!(matches!(book.trade(bad), Err(Error::Conflict)));
    let mut edited = sale;
    edited.price_version = "v2".into();
    assert!(matches!(book.contract(edited), Err(Error::Conflict)));
}

#[test]
fn invoice_matches_only_the_serving_supplier_and_customer() {
    let b = setup();
    let book = &b.book;
    assert!(matches!(book.invoice(invoice()), Err(Error::Missing)));
    let mut wrong = trade();
    wrong.account = "bob".into();
    assert!(matches!(book.trade(wrong), Err(Error::WrongParty)));
    let mut diff = contract("other", Side::Purchase, "other");
    diff.channel = "other".into();
    book.contract(diff).unwrap();
    let mut invalid = trade();
    invalid.purchase = "other".into();
    assert!(matches!(book.trade(invalid), Err(Error::WrongParty)));
    book.trade(trade()).unwrap();
    assert!(matches!(book.profit("bob", "req1"), Err(Error::Missing)));
    let p = book.profit("alice", "req1").unwrap();
    assert_eq!(p.estimated, 30);
    assert_eq!(p.actual, None);
    let mut bill = invoice();
    bill.supplier = "foreign".into();
    assert!(matches!(book.invoice(bill), Err(Error::WrongParty)));
    assert_eq!(book.invoice(invoice()).unwrap(), Write::Recorded);
    assert_eq!(book.invoice(invoice()).unwrap(), Write::Replay);
    assert_eq!(
        Book::open(&b.dir)
            .unwrap()
            .profit("alice", "req1")
            .unwrap()
            .actual,
        Some(29)
    );
    let mut duplicate = invoice();
    duplicate.amount = 72;
    assert!(matches!(book.invoice(duplicate), Err(Error::Conflict)));
}

#[test]
fn competing_imports_have_one_winner_and_recover_from_stale_temp() {
    let b = setup();
    let gate = Barrier::new(8);
    thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    gate.wait();
                    Book::open(&b.dir).unwrap().trade(trade()).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|&&v| v == Write::Recorded).count(), 1);
    });
    fs::write(b.dir.join("commerce.new"), b"partial").unwrap();
    let book = Book::open(&b.dir).unwrap();
    book.invoice(invoice()).unwrap();
    assert!(!b.dir.join("commerce.new").exists());
}

#[test]
fn invalid_documents_and_truncated_or_missing_histories_fail_closed() {
    let b = setup();
    let mut item = trade();
    item.request = "bad\nrow".into();
    assert!(matches!(b.book.trade(item), Err(Error::Invalid)));
    let ledger = b.dir.join("commerce.usd");
    let mut bytes = fs::read(&ledger).unwrap();
    bytes.pop();
    fs::write(&ledger, bytes).unwrap();
    assert!(matches!(Book::open(&b.dir), Err(Error::Corrupt)));
    fs::remove_file(&ledger).unwrap();
    assert!(Book::open(&b.dir).is_err());
}
