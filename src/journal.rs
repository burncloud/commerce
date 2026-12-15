//! Atomic snapshot replacement for a local, append-only sequence of accepted entries.
use crate::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const LIMIT: u64 = 16 * 1024 * 1024;
const FORMAT: &[u8] = b"BC-USD-1\n";

pub(super) struct Journal {
    dir: PathBuf,
    guard: File,
    pub(super) text: String,
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |sum, b| {
        (sum ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    OpenOptions::new()
        .write(true)
        .open(path.join("commerce.usd"))?
        .sync_all()?;
    Ok(())
}

impl Journal {
    pub(super) fn open(path: &Path, create: bool) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(path.join("commerce.lock"))?;
        lock.lock()?;
        let cold = lock.metadata()?.len() == 0;
        let mut file = Self {
            dir: path.to_owned(),
            guard: lock,
            text: String::new(),
        };
        let ledger = path.join("commerce.usd");
        if create && cold && !ledger.try_exists()? {
            file.save()?;
        }
        let mut bytes = Vec::new();
        File::open(ledger)?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT
            || bytes.len() < FORMAT.len() + 8
            || !bytes.starts_with(FORMAT)
        {
            return Err(Error::Corrupt);
        }
        let (body, end) = bytes.split_at(bytes.len() - 8);
        if checksum(body).to_le_bytes() != end || !body.ends_with(b"\n") {
            return Err(Error::Corrupt);
        }
        std::str::from_utf8(&body[FORMAT.len()..])
            .map_err(|_| Error::Corrupt)?
            .clone_into(&mut file.text);
        if cold {
            file.guard.write_all(FORMAT)?;
            file.guard.sync_all()?;
        }
        sync_dir(path)?;
        Ok(file)
    }

    pub(super) fn save(&self) -> Result<()> {
        let mut data = FORMAT.to_vec();
        data.extend_from_slice(self.text.as_bytes());
        data.extend_from_slice(&checksum(&data).to_le_bytes());
        if data.len() as u64 > LIMIT {
            return Err(Error::Capacity);
        }
        let next = self.dir.join("commerce.new");
        if next.try_exists()? {
            fs::remove_file(&next)?;
        }
        let mut file = File::create_new(&next)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(next, self.dir.join("commerce.usd"))?;
        sync_dir(&self.dir).map_err(|_| Error::Uncertain)
    }
}
