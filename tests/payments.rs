//! Verify independent receipts, allocations, batches and concurrent posting.
mod common;
use commerce::{Book, Error, Movement, Nanos, Settlement, Write};
use common::{invoice, setup, trade};
use std::{sync::Barrier, thread};

fn credit() -> Movement {
    Movement::Credit {
        receipt: "bank1".into(),
        credit: "wallet1".into(),
        account: "alice".into(),
        at_ms: 5,
        amount: Nanos(130),
    }
}

fn allocate(id: &str, amount: u64) -> Movement {
    Movement::Apply {
        id: id.into(),
        receipt: "bank1".into(),
        account: "alice".into(),
        request: "req1".into(),
        at_ms: 17,
        amount: Nanos(amount),
    }
}

fn batch() -> Settlement {
    Settlement {
        id: "batch1".into(),
        supplier: "vendor".into(),
        at_ms: 16,
        invoices: vec!["bill1".into()],
        advance: Some(("wire1".into(), Nanos(70))),
        cash: Some(("wire2".into(), Nanos(1))),
    }
}

fn advance() -> Movement {
    Movement::Advance {
        receipt: "wire1".into(),
        supplier: "vendor".into(),
        at_ms: 2,
        amount: Nanos(100),
    }
}

#[test]
fn receipts_are_not_revenue_and_partial_refunds_have_a_hard_cap() {
    let b = setup();
    let book = &b.book;
    assert_eq!(book.movement(credit()).unwrap(), Write::Recorded);
    assert_eq!(book.movement(credit()).unwrap(), Write::Replay);
    let mut other = credit();
    if let Movement::Credit { receipt, .. } = &mut other {
        *receipt = "other".into();
    }
    assert!(matches!(book.movement(other), Err(Error::Conflict)));
    assert!(matches!(
        book.movement(allocate("apply", 40)),
        Err(Error::Missing)
    ));
    book.trade(trade()).unwrap();
    book.invoice(invoice()).unwrap();
    book.movement(allocate("apply", 40)).unwrap();
    assert!(matches!(
        book.movement(allocate("extra", 61)),
        Err(Error::Mismatch)
    ));
    assert_eq!(book.profit("alice", "req1").unwrap().actual, Some(29));
    let refund = |id: &str, account: &str, n: u64| Movement::Refund {
        receipt: id.into(),
        allocation: "apply".into(),
        account: account.into(),
        at_ms: 20,
        amount: Nanos(n),
    };
    assert!(matches!(
        book.movement(refund("bank2", "bob", 5)),
        Err(Error::WrongParty)
    ));
    book.movement(refund("bank2", "alice", 30)).unwrap();
    assert!(matches!(
        book.movement(refund("bank3", "alice", 11)),
        Err(Error::Mismatch)
    ));
    assert_eq!(book.profit("alice", "req1").unwrap().actual, Some(-1));
    book.movement(allocate("rest", 60)).unwrap();
    assert!(matches!(
        book.movement(allocate("excess", 1)),
        Err(Error::Mismatch)
    ));
}

#[test]
fn supplier_batch_is_atomic_even_with_errors_after_advance() {
    let b = setup();
    let book = &b.book;
    book.trade(trade()).unwrap();
    book.movement(advance()).unwrap();
    assert_eq!(book.movement(advance()).unwrap(), Write::Replay);
    assert!(matches!(
        book.movement(Movement::Settle(batch())),
        Err(Error::Missing)
    ));
    book.invoice(invoice()).unwrap();
    let mut wrong = batch();
    wrong.cash = Some(("wire1".into(), Nanos(1)));
    assert!(matches!(
        book.movement(Movement::Settle(wrong)),
        Err(Error::Conflict)
    ));
    let mut conflict = batch();
    conflict.cash = None;
    assert!(matches!(
        book.movement(Movement::Settle(conflict)),
        Err(Error::Mismatch)
    ));
    assert_eq!(
        book.available_advance("vendor", "wire1").unwrap(),
        Nanos(100)
    );
    assert!(matches!(
        book.available_advance("other", "wire1"),
        Err(Error::WrongParty)
    ));
    assert_eq!(
        book.movement(Movement::Settle(batch())).unwrap(),
        Write::Recorded
    );
    let restarted = Book::open(&b.dir).unwrap();
    assert_eq!(
        restarted.movement(Movement::Settle(batch())).unwrap(),
        Write::Replay
    );
    assert_eq!(
        restarted.available_advance("vendor", "wire1").unwrap(),
        Nanos(30)
    );
    let mut duplicate = batch();
    duplicate.id = "batch2".into();
    assert!(matches!(
        restarted.movement(Movement::Settle(duplicate)),
        Err(Error::Conflict)
    ));
}

#[test]
fn competing_batches_and_allocation_cannot_double_spend() {
    let b = setup();
    b.book.trade(trade()).unwrap();
    b.book.invoice(invoice()).unwrap();
    b.book.movement(credit()).unwrap();
    b.book.movement(advance()).unwrap();
    let gate = Barrier::new(8);
    let book = &b.book;
    thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let id = format!("ref-{n}");
                let mut row = batch();
                row.id = id.clone();
                row.cash = Some((format!("payment-{n}"), Nanos(1)));
                let start = &gate;
                scope.spawn(move || {
                    start.wait();
                    let a = book.movement(allocate(&id, 100));
                    let mut batched = row;
                    batched.id = format!("batch-{n}");
                    let b = book.movement(Movement::Settle(batched));
                    (a, b)
                })
            })
            .collect();
        let result: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(result.iter().filter(|(a, _)| a.is_ok()).count(), 1);
        assert_eq!(result.iter().filter(|(_, b)| b.is_ok()).count(), 1);
    });
    assert_eq!(
        book.available_advance("vendor", "wire1").unwrap(),
        Nanos(30)
    );
}

#[test]
fn two_line_batch_checks_duplicates_order_and_total_overflow() {
    let b = setup();
    let book = &b.book;
    for n in [1, 2] {
        let mut t = trade();
        t.request = format!("r{n}");
        let mut i = invoice();
        i.id = format!("bill{n}");
        i.request = t.request.clone();
        i.amount = u64::MAX;
        book.trade(t).unwrap();
        book.invoice(i).unwrap();
    }
    let mut s = batch();
    s.invoices.push("bill1".into());
    assert!(matches!(
        book.movement(Movement::Settle(s.clone())),
        Err(Error::Invalid)
    ));
    s.invoices[1] = "bill2".into();
    assert!(matches!(
        book.movement(Movement::Settle(s)),
        Err(Error::Overflow)
    ));
}
