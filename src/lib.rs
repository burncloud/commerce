//! Local USD commercial reconciliation against independent wallet and supplier evidence.

/// 返回两数之和。结果超出 `u64` 范围时返回 `None`。
#[must_use]
pub const fn checked_add(left: u64, right: u64) -> Option<u64> {
    left.checked_add(right)
}

#[cfg(test)]
mod tests {
    use super::checked_add;

    #[test]
    fn adds_two_and_two() {
        assert_eq!(checked_add(2, 2), Some(4));
    }

    #[test]
    fn rejects_overflow() {
        assert_eq!(checked_add(u64::MAX, 1), None);
    }
}

mod batch;
pub use batch::{Batch, Reconciled};
mod cash;
mod entries;
mod journal;
mod reconciliation;
mod report;
mod state;

pub use cash::{Movement, Nanos, Settlement};
use entries::Entry;
pub use entries::{Contract, Invoice, Side, Trade};
use journal::Journal;
pub use reconciliation::{Difference, Dispute, Reference, Source};
pub use report::{Balances, By, Flows, Margin, Statement, Trace};
use state::State;
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

/// Commercial document, arithmetic and persistence failures.
#[derive(Debug)]
pub enum Error {
    /// Local storage access failed.
    Io(io::Error),
    /// The stored history cannot be verified.
    Corrupt,
    /// The local book has reached its configured file size limit.
    Capacity,
    /// A unique reference or interval already belongs to a different document.
    Conflict,
    /// The input violates the document format.
    Invalid,
    /// Payment, source or allocation amounts do not reconcile.
    Mismatch,
    /// A required source document does not exist.
    Missing,
    /// The party, channel or model does not match the underlying order.
    WrongParty,
    /// Document timestamps are inconsistent.
    OutOfTerm,
    /// A checked amount exceeded its range.
    Overflow,
    /// Publication succeeded but durability is uncertain. Replay the exact document.
    Uncertain,
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "commerce {self:?}")
    }
}

impl std::error::Error for Error {}
/// Outcome of one book operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Outcome of posting an immutable document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Write {
    /// A new document was durably recorded.
    Recorded,
    /// The same immutable document already existed.
    Replay,
}

/// Gross margins in signed USD nanos.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Profit {
    /// Net revenue less estimated cost.
    pub estimated: i128,
    /// Net revenue less confirmed cost when the final invoice is available.
    pub actual: Option<i128>,
}

/// One trusted operator's local book. Request uniqueness is scoped to the customer.
#[derive(Clone, Debug)]
pub struct Book {
    dir: PathBuf,
}

impl Book {
    /// Open or initialize a private local directory. Use one directory per operator.
    /// # Errors
    /// Returns errors for invalid data, unavailable storage or a missing initialized ledger.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        fs::create_dir_all(path.as_ref())?;
        let book = Self {
            dir: fs::canonicalize(path)?,
        };
        let journal = Journal::open(&book.dir, true)?;
        State::load(&journal.text)?;
        Ok(book)
    }

    fn read(&self) -> Result<State> {
        State::load(&Journal::open(&self.dir, false)?.text)
    }

    fn post(&self, entry: Entry) -> Result<Write> {
        let mut journal = Journal::open(&self.dir, false)?;
        let mut state = State::load(&journal.text)?;
        let line = entry.encode();
        let result = state.apply(entry)?;
        if result == Write::Recorded {
            journal.text.push_str(&line);
            journal.text.push('\n');
            journal.save()?;
        }
        Ok(result)
    }

    /// Register one revision. Exact replays do not change the book.
    /// # Errors
    /// Rejects overlap, edited revisions, invalid identifiers, invalid periods and journal failures.
    pub fn contract(&self, c: Contract) -> Result<Write> {
        self.post(Entry::Contract(c))
    }

    /// Import a uniquely identified order from the wallet with its matched purchase.
    /// # Errors
    /// Rejects changed orders, unknown or mismatched terms, invalid requests and journal failures.
    pub fn trade(&self, t: Trade) -> Result<Write> {
        self.post(Entry::Trade(t))
    }

    /// Attach the final cost. An estimate never confirms an invoice.
    /// # Errors
    /// Rejects missing trades, changed invoices, incorrect suppliers and journal failures.
    pub fn invoice(&self, i: Invoice) -> Result<Write> {
        self.post(Entry::Invoice(i))
    }

    /// Returns signed nanodollar margins. Actual margin remains unknown until billed.
    /// # Errors
    /// Returns an error for an unknown account/request pair or a journal failure.
    pub fn profit(&self, account: &str, request: &str) -> Result<Profit> {
        let state = self.read()?;
        let line = state.line(account, request)?;
        Ok(line.profit())
    }
}

#[cfg(test)]
mod document_tests;
