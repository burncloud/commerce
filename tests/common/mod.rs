use commerce::{Book, Contract, Invoice, Side, Trade};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

pub struct Fixture {
    pub book: Book,
    pub dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

pub fn contract(id: &str, side: Side, party: &str) -> Contract {
    Contract {
        id: id.into(),
        side,
        party: party.into(),
        model: "model".into(),
        channel: "local".into(),
        price_version: "v1".into(),
        start_ms: 1,
        end_ms: 100,
    }
}

pub fn setup() -> Fixture {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "commerce-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    let book = Book::open(&dir).unwrap();
    book.contract(contract("sell", Side::Sale, "alice"))
        .unwrap();
    book.contract(contract("buy", Side::Purchase, "vendor"))
        .unwrap();
    Fixture { book, dir }
}

pub fn trade() -> Trade {
    Trade {
        account: "alice".into(),
        request: "req1".into(),
        sale: "sell".into(),
        purchase: "buy".into(),
        at_ms: 10,
        revenue: 100,
        estimated: 70,
    }
}

pub fn invoice() -> Invoice {
    Invoice {
        id: "bill1".into(),
        account: "alice".into(),
        request: "req1".into(),
        supplier: "vendor".into(),
        at_ms: 11,
        amount: 71,
    }
}
