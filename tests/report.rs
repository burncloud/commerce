//! Verify service cohorts, cash conservation, accounting boundaries and replays.
mod common;
use commerce::{
    Balances, Book, By, Error, Flows, Margin, Movement, Nanos, Settlement, Side, Write,
};
use common::{contract, invoice, setup, trade};

#[test]
fn grouping_matches_exact_orders_and_never_estimates_unconfirmed_profit() {
    let b = setup();
    let book = &b.book;
    book.contract(contract("sell-b", Side::Sale, "bob"))
        .unwrap();
    book.trade(trade()).unwrap();
    book.invoice(invoice()).unwrap();
    let mut failure = trade();
    failure.sale = "sell-b".into();
    failure.account = "bob".into();
    failure.revenue = 0;
    failure.estimated = 11;
    book.trade(failure).unwrap();
    let both = book.margins(By::Model, 0, 11).unwrap();
    assert_eq!(both["model"].pending, 1);
    assert_eq!(both["model"].actual().unwrap(), None);
    let mut late = invoice();
    late.account = "bob".into();
    late.id = "bill2".into();
    late.at_ms = 12;
    late.amount = 41;
    book.invoice(late).unwrap();
    let customers = book.margins(By::Customer, 0, 11).unwrap();
    assert_eq!(customers["alice"].actual().unwrap(), Some(29));
    assert_eq!(customers["bob"].actual().unwrap(), Some(-41));
    let expected = Margin {
        orders: 2,
        revenue: 100,
        estimated_cost: 81,
        confirmed_cost: 112,
        zero_revenue_cost: 41,
        pending: 0,
    };
    for (by, label) in [
        (By::Model, "model"),
        (By::Channel, "local"),
        (By::Supplier, "vendor"),
    ] {
        let groups = book.margins(by, 10, 11).unwrap();
        assert_eq!(groups[label], expected);
        assert_eq!(groups[label].actual().unwrap(), Some(-12));
    }
    assert!(book.margins(By::Customer, 0, 10).unwrap().is_empty());
    assert!(book.margins(By::Model, 1, 1).is_err());
}

#[test]
fn period_report_preserves_opening_and_releases_estimates_only_at_confirmation() {
    let b = setup();
    let book = &b.book;
    book.movement(Movement::Credit {
        receipt: "bank".into(),
        credit: "c1".into(),
        account: "alice".into(),
        at_ms: 2,
        amount: Nanos(102),
    })
    .unwrap();
    book.movement(Movement::Advance {
        receipt: "paid".into(),
        supplier: "vendor".into(),
        at_ms: 2,
        amount: Nanos(80),
    })
    .unwrap();
    book.trade(trade()).unwrap();
    book.invoice(invoice()).unwrap();
    book.movement(Movement::Apply {
        id: "a1".into(),
        receipt: "bank".into(),
        account: "alice".into(),
        request: "req1".into(),
        at_ms: 13,
        amount: Nanos(99),
    })
    .unwrap();
    book.movement(Movement::Refund {
        receipt: "refund".into(),
        account: "alice".into(),
        allocation: "a1".into(),
        at_ms: 14,
        amount: Nanos(8),
    })
    .unwrap();
    book.movement(Movement::Settle(Settlement {
        id: "p1".into(),
        supplier: "vendor".into(),
        at_ms: 14,
        invoices: vec!["bill1".into()],
        advance: Some(("paid".into(), Nanos(70))),
        cash: Some(("wire".into(), Nanos(1))),
    }))
    .unwrap();
    let start = book.statement(0, 11).unwrap();
    assert_eq!(
        start.closing,
        Balances {
            receivable: 100,
            unallocated: 102,
            payable: 0,
            prepaid: 80,
            pending_estimates: 70
        }
    );
    let next = book.statement(11, 14).unwrap();
    assert_eq!(next.opening, start.closing);
    assert_eq!(
        next.closing,
        Balances {
            receivable: 1,
            unallocated: 3,
            payable: 71,
            prepaid: 80,
            pending_estimates: 0
        }
    );
    let end = book.statement(14, 15).unwrap();
    assert_eq!(end.opening, next.closing);
    assert_eq!(
        end.changes,
        Flows {
            refunds: 8,
            offset: 70,
            paid_direct: 1,
            ..Flows::default()
        }
    );
    assert_eq!(
        end.closing,
        Balances {
            receivable: 1,
            unallocated: 3,
            payable: 0,
            prepaid: 10,
            pending_estimates: 0
        }
    );
    let trace = book.trace("alice", "req1").unwrap();
    assert_eq!(trace.receivable, 1);
    assert_eq!(trace.refunded, 8);
    assert_eq!(trace.batch.as_deref(), Some("p1"));
    assert_eq!(trace.purchase.price_version, "v1");
    assert_eq!(trace.sale.party, "alice");
    assert!(book.trace("bob", "req1").is_err());
    assert_eq!(book.profit("alice", "req1").unwrap().actual, Some(21));
    assert_eq!(book.statement(0, 15).unwrap().closing, end.closing);
}

#[test]
fn period_close_blocks_backdating_but_allows_exact_replay() {
    let b = setup();
    b.book.trade(trade()).unwrap();
    b.book.close_before(12).unwrap();
    let book = Book::open(&b.dir).unwrap();
    assert_eq!(book.close_before(12).unwrap(), Write::Replay);
    assert!(matches!(book.close_before(11), Err(Error::OutOfTerm)));
    assert_eq!(book.trade(trade()).unwrap(), Write::Replay);
    assert!(matches!(book.invoice(invoice()), Err(Error::OutOfTerm)));
    let mut new = invoice();
    new.at_ms = 12;
    book.invoice(new).unwrap();
    assert_eq!(book.statement(12, 13).unwrap().locked_before, 12);
    assert_eq!(book.statement(0, 12).unwrap().closing.pending_estimates, 70);
}

#[test]
fn public_balance_input_overflow_and_inconsistent_flows_are_errors() {
    let invalid = Balances {
        receivable: u128::MAX,
        ..Balances::default()
    };
    assert!(matches!(
        invalid.apply(Flows {
            sales: 1,
            ..Flows::default()
        }),
        Err(Error::Overflow)
    ));
    assert!(matches!(
        Balances::default().apply(Flows {
            offset: 1,
            ..Flows::default()
        }),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        Margin {
            confirmed_cost: u128::MAX,
            ..Margin::default()
        }
        .actual(),
        Err(Error::Overflow)
    ));
}

#[test]
fn no_posting_can_escape_the_last_half_open_period() {
    let b = setup();
    let book = &b.book;
    book.trade(trade()).unwrap();
    let mut i = invoice();
    i.at_ms = u64::MAX;
    assert!(matches!(book.invoice(i), Err(Error::OutOfTerm)));
    let advance = |at_ms| Movement::Advance {
        receipt: "latest".into(),
        supplier: "vendor".into(),
        at_ms,
        amount: Nanos(77),
    };
    assert!(matches!(
        book.movement(advance(u64::MAX)),
        Err(Error::OutOfTerm)
    ));
    book.movement(advance(u64::MAX - 1)).unwrap();
    assert_eq!(book.statement(0, u64::MAX).unwrap().closing.prepaid, 77);
    assert_eq!(
        book.available_advance("vendor", "latest").unwrap(),
        Nanos(77)
    );
    book.close_before(u64::MAX).unwrap();
    let late = Movement::Advance {
        receipt: "ghost".into(),
        supplier: "vendor".into(),
        at_ms: u64::MAX,
        amount: Nanos(77),
    };
    assert!(matches!(book.movement(late), Err(Error::OutOfTerm)));
    assert!(matches!(
        Book::open(&b.dir)
            .unwrap()
            .available_advance("vendor", "ghost"),
        Err(Error::Missing)
    ));
}

#[test]
fn partial_invoice_import_can_finish_after_close_without_rewriting_history() {
    let b = setup();
    let mut other = trade();
    other.request = "req2".into();
    let mut first = invoice();
    first.at_ms = 15;
    let mut late = invoice();
    late.request.clone_from(&other.request);
    late.id = "bill2".into();
    late.at_ms = 30;
    let import = |invoices| {
        b.book.import(
            commerce::Batch {
                trades: vec![trade(), other.clone()],
                invoices,
                ..commerce::Batch::default()
            },
            0,
            40,
            Vec::new(),
        )
    };
    let initial = import(vec![first.clone()]).unwrap();
    assert_eq!(initial.added, 3);
    assert_eq!(initial.pending, [("alice".to_owned(), "req2".to_owned())]);
    b.book.close_before(20).unwrap();
    let mut changed = first.clone();
    changed.at_ms = 30;
    assert!(matches!(
        import(vec![changed, late.clone()]),
        Err(Error::Conflict)
    ));
    let mut backdated = late.clone();
    backdated.at_ms = 15;
    assert!(matches!(
        import(vec![first.clone(), backdated]),
        Err(Error::OutOfTerm)
    ));
    let both = vec![first, late];
    let completed = import(both.clone()).unwrap();
    assert_eq!(completed.added, 1);
    assert_eq!(completed.pending, Vec::<(String, String)>::new());
    assert_eq!(import(both).unwrap().added, 0);
    let book = Book::open(&b.dir).unwrap();
    assert_eq!(book.statement(0, 20).unwrap().changes.billed, 71);
    assert_eq!(book.statement(20, 40).unwrap().changes.billed, 71);
}
