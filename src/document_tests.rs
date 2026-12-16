//! Exercise the actual document validator before any journal I/O.
use super::*;

fn agreement(side: Side, party: &str, id: &str) -> Contract {
    Contract {
        id: id.into(),
        side,
        party: party.into(),
        model: "m".into(),
        channel: "channel".into(),
        price_version: "v1".into(),
        start_ms: 10,
        end_ms: 20,
    }
}

fn trade() -> Trade {
    Trade {
        account: "a".into(),
        request: "r".into(),
        sale: "sale".into(),
        purchase: "buy".into(),
        at_ms: 10,
        revenue: 12,
        estimated: 9,
    }
}

fn contracts() -> State {
    let mut s = State::default();
    for c in [
        agreement(Side::Sale, "a", "sale"),
        agreement(Side::Purchase, "v", "buy"),
    ] {
        assert_eq!(s.apply(Entry::Contract(c)).unwrap(), Write::Recorded);
    }
    s
}

fn bill() -> Invoice {
    Invoice {
        id: "invoice".into(),
        supplier: "v".into(),
        request: "r".into(),
        account: "a".into(),
        at_ms: 11,
        amount: 16,
    }
}

#[test]
fn sale_and_purchase_terms_are_separate_immutable_and_half_open() {
    for side in [Side::Sale, Side::Purchase] {
        let mut s = State::default();
        let mut original = agreement(side, "party", "one");
        s.apply(Entry::Contract(original.clone())).unwrap();
        original.price_version = "v2".into();
        assert!(matches!(
            s.apply(Entry::Contract(original.clone())),
            Err(Error::Conflict)
        ));
        original.id = "two".into();
        original.end_ms = 30;
        original.start_ms = 19;
        assert!(matches!(
            s.apply(Entry::Contract(original.clone())),
            Err(Error::Conflict)
        ));
        original.start_ms = 20;
        assert_eq!(s.apply(Entry::Contract(original)).unwrap(), Write::Recorded);
    }
}

#[test]
fn sales_validate_customer_service_time_and_exact_request_replay() {
    let mut s = contracts();
    for at in [9, 20, u64::MAX] {
        assert!(matches!(
            s.apply(Entry::Trade(Trade {
                at_ms: at,
                ..trade()
            })),
            Err(Error::OutOfTerm)
        ));
    }
    assert!(matches!(
        s.apply(Entry::Trade(Trade {
            account: "b".into(),
            ..trade()
        })),
        Err(Error::WrongParty)
    ));
    assert_eq!(s.apply(Entry::Trade(trade())).unwrap(), Write::Recorded);
    assert_eq!(s.apply(Entry::Trade(trade())).unwrap(), Write::Replay);
    assert!(matches!(
        s.apply(Entry::Trade(Trade {
            revenue: 13,
            ..trade()
        })),
        Err(Error::Conflict)
    ));
    assert_eq!(s.line("a", "r").unwrap().receivable, 12);
}

#[test]
fn purchase_requires_the_original_channel_and_matching_supplier() {
    let mut s = contracts();
    let mut other = agreement(Side::Purchase, "vendor2", "other");
    other.channel = "c2".into();
    s.apply(Entry::Contract(other)).unwrap();
    assert!(matches!(
        s.apply(Entry::Trade(Trade {
            purchase: "other".into(),
            ..trade()
        })),
        Err(Error::WrongParty)
    ));
    s.apply(Entry::Trade(trade())).unwrap();
    assert!(matches!(
        s.apply(Entry::Invoice(Invoice {
            supplier: "vendor2".into(),
            ..bill()
        })),
        Err(Error::WrongParty)
    ));
    assert!(matches!(
        s.apply(Entry::Invoice(Invoice { at_ms: 9, ..bill() })),
        Err(Error::OutOfTerm)
    ));
    assert!(s.line("a", "r").unwrap().invoice.is_none());
}

#[test]
fn invoice_replaces_estimate_only_once_and_preserves_losses() {
    let mut s = contracts();
    s.apply(Entry::Trade(trade())).unwrap();
    assert_eq!(s.line("a", "r").unwrap().profit().actual, None);
    assert_eq!(s.line("a", "r").unwrap().profit().estimated, 3);
    s.apply(Entry::Invoice(bill())).unwrap();
    assert_eq!(s.apply(Entry::Invoice(bill())).unwrap(), Write::Replay);
    assert!(matches!(
        s.apply(Entry::Invoice(Invoice {
            amount: 12,
            ..bill()
        })),
        Err(Error::Conflict)
    ));
    assert_eq!(s.line("a", "r").unwrap().profit().actual, Some(-4));
}

#[test]
fn credits_and_advances_are_not_sales_or_supplier_invoices() {
    let mut s = State::default();
    for movement in [
        Movement::Credit {
            receipt: "bank".into(),
            credit: "credit".into(),
            account: "a".into(),
            at_ms: 1,
            amount: Nanos(10),
        },
        Movement::Advance {
            receipt: "advance".into(),
            supplier: "v".into(),
            at_ms: 1,
            amount: Nanos(7),
        },
    ] {
        assert_eq!(s.record(movement.clone()).unwrap(), Write::Recorded);
        assert_eq!(s.record(movement).unwrap(), Write::Replay);
    }
    assert!(s.orders.is_empty());
    assert!(s.bills.is_empty());
    assert_eq!(s.money.records.len(), 2);
    let bal = Balances::default()
        .apply(Flows {
            received: 10,
            advanced: 7,
            ..Flows::default()
        })
        .unwrap();
    assert_eq!(
        (bal.receivable, bal.payable, bal.unallocated, bal.prepaid),
        (0, 0, 10, 7)
    );
}

#[test]
fn payment_batch_requires_exact_sum_and_cannot_offset_twice() {
    for (cash, expected) in [(8, false), (9, true), (10, false)] {
        let mut s = contracts();
        s.apply(Entry::Trade(trade())).unwrap();
        s.apply(Entry::Invoice(bill())).unwrap();
        s.record(Movement::Advance {
            receipt: "wire".into(),
            supplier: "v".into(),
            at_ms: 5,
            amount: Nanos(7),
        })
        .unwrap();
        let mut batch = Settlement {
            id: "settle".into(),
            supplier: "v".into(),
            invoices: vec!["invoice".into()],
            advance: Some(("wire".into(), Nanos(7))),
            cash: Some(("balance".into(), Nanos(cash))),
            at_ms: 12,
        };
        let result = s.record(Movement::Settle(batch.clone()));
        if expected {
            assert_eq!(result.unwrap(), Write::Recorded);
            assert_eq!(
                s.record(Movement::Settle(batch.clone())).unwrap(),
                Write::Replay
            );
            batch.id = "different".into();
            assert!(matches!(
                s.record(Movement::Settle(batch)),
                Err(Error::Conflict)
            ));
        } else {
            assert!(matches!(result, Err(Error::Mismatch)));
        }
    }
}

#[test]
fn period_roll_forward_does_not_net_unrelated_ledgers() {
    let first = Balances::default()
        .apply(Flows {
            received: 17,
            sales: 12,
            allocated: 10,
            estimates: 9,
            advanced: 7,
            ..Flows::default()
        })
        .unwrap();
    assert_eq!(
        (first.receivable, first.unallocated, first.pending_estimates),
        (2, 7, 9)
    );
    let end = first
        .apply(Flows {
            billed: 16,
            confirmed_estimates: 9,
            paid_direct: 9,
            offset: 7,
            ..Flows::default()
        })
        .unwrap();
    assert_eq!((end.payable, end.pending_estimates, end.prepaid), (0, 0, 0));
    assert!(matches!(
        end.apply(Flows {
            offset: 1,
            ..Flows::default()
        }),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        end.apply(Flows {
            received: u128::MAX,
            ..Flows::default()
        }),
        Err(Error::Overflow)
    ));
}

#[test]
fn cohort_margin_blocks_pending_cost_and_never_floors_losses() {
    let m = Margin {
        orders: 2,
        revenue: 12,
        confirmed_cost: 16,
        pending: 1,
        ..Margin::default()
    };
    assert_eq!(m.actual().unwrap(), None);
    assert_eq!(Margin { pending: 0, ..m }.actual().unwrap(), Some(-4));
    assert!(matches!(
        Margin {
            pending: 0,
            confirmed_cost: u128::MAX,
            ..m
        }
        .actual(),
        Err(Error::Overflow)
    ));
}

#[test]
fn replayed_journal_documents_cannot_create_another_sale() {
    let mut text = String::new();
    for e in [
        Entry::Contract(agreement(Side::Sale, "a", "sale")),
        Entry::Contract(agreement(Side::Purchase, "v", "buy")),
        Entry::Trade(trade()),
    ] {
        text.push_str(e.encode().trim_end());
        text.push('\n');
    }
    assert_eq!(State::load(&text).unwrap().orders.len(), 1);
    text.push_str(&Entry::Trade(trade()).encode());
    assert!(matches!(State::load(&text), Err(Error::Corrupt)));
}
