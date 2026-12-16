//! Authenticated gateway reports and optional private commercial imports.
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection, Row};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod account;
mod evidence;
mod post;
mod report;

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "invalid evidence";
const DENIED: &str = "access denied";
const STORAGE: &str = "account snapshot unavailable";
const LIMIT: usize = 4096;

fn ensure(ok: bool, error: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(error)
    }
}

fn object<T: DeserializeOwned>(raw: &str) -> Result<T> {
    ensure(raw.trim_ascii_start().starts_with('{'), INVALID)?;
    serde_json::from_str(raw).map_err(|_| INVALID)
}

fn decode<const N: usize>(s: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    ensure(!s.bytes().any(|b| b.is_ascii_uppercase()), INVALID)?;
    hex::decode_to_slice(s, &mut bytes).map_err(|_| INVALID)?;
    Ok(bytes)
}

fn verify(key: &str, raw: &str, signature: &str) -> Result<()> {
    UnparsedPublicKey::new(&ED25519, decode::<32>(key)?)
        .verify(raw.as_bytes(), &decode::<64>(signature)?)
        .map_err(|_| INVALID)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Permit {
    account: String,
    realm: String,
    reader_key: String,
    reviewer_key: Option<String>,
    from_ms: i64,
    until_ms: i64,
    suppliers: Vec<evidence::Control>,
    reviews: Vec<evidence::Review>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    query: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    schema: String,
    realm: String,
    account: String,
    currency: String,
    from_ms: i64,
    until_ms: i64,
    expires_ms: i64,
}

impl Permit {
    fn authorize(&self, proof: &Proof, now: i64) -> Result<()> {
        verify(&self.reader_key, &proof.query, &proof.signature).map_err(|_| DENIED)?;
        let q: Query = object(&proof.query).map_err(|_| DENIED)?;
        ensure(
            q.schema == "burncloud.margin.v1"
                && !self.realm.is_empty()
                && self.realm == q.realm
                && !self.account.is_empty()
                && self.account == q.account
                && q.currency == "USD"
                && self.from_ms >= 0
                && self.from_ms < self.until_ms
                && q.from_ms == self.from_ms
                && q.until_ms == self.until_ms
                && now < q.expires_ms
                && q.expires_ms <= now.saturating_add(300_000),
            DENIED,
        )
    }
}

struct Snapshot {
    rows: Vec<sqlx::postgres::PgRow>,
    credits: BTreeMap<String, u64>,
}

async fn snapshot(p: &Permit, posting: bool) -> Result<Snapshot> {
    let url = std::env::var("DATABASE_URL").map_err(|_| STORAGE)?;
    let mut db = PgConnection::connect(&url).await.map_err(|_| STORAGE)?;
    let mut tx = db.begin().await.map_err(|_| STORAGE)?;
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET LOCAL statement_timeout='30s'",
        "SET LOCAL lock_timeout='3s'",
    ] {
        sqlx::query(sql)
            .execute(&mut *tx)
            .await
            .map_err(|_| STORAGE)?;
    }
    let supported: bool = sqlx::query_scalar(
        "SELECT first_ms <= $2 AND $3 <= floor(extract(epoch FROM transaction_timestamp())*1000)::bigint
          AND NOT EXISTS(SELECT 1 FROM relay_dispatches d WHERE d.account=$1
              AND NOT EXISTS(SELECT 1 FROM relay_attempts a WHERE a.account=$1 AND a.request=d.request AND a.trace=d.trace))
         FROM relay_attempt_epoch WHERE singleton")
        .bind(&p.account).bind(p.from_ms).bind(p.until_ms)
        .fetch_one(&mut *tx).await.map_err(|_| STORAGE)?;
    ensure(supported, STORAGE)?;
    let rows = sqlx::query(account::QUERY)
        .bind(&p.account)
        .bind(p.from_ms)
        .bind(p.until_ms)
        .fetch_all(&mut *tx)
        .await
        .map_err(|_| STORAGE)?;
    let mut credits = BTreeMap::new();
    if posting {
        for row in sqlx::query("SELECT c.credit_id,e.amount FROM credits c
           LEFT JOIN entries e ON e.account_id=c.account AND e.reference_kind='credit' AND e.reference=c.credit_id
            AND e.currency=c.currency AND e.amount=c.amount AND e.at=c.at AND e.account_kind='available' AND e.direction='credit'
           WHERE c.account=$1 AND c.currency='usd' AND c.at >= $2 AND c.at < $3
           LIMIT 4097")
            .bind(&p.account).bind(p.from_ms).bind(p.until_ms)
            .fetch_all(&mut *tx).await.map_err(|_| STORAGE)? {
            let id:String=row.try_get(0).map_err(|_| STORAGE)?;
            let amount:i64=row.try_get(1).map_err(|_| STORAGE)?;
            ensure(credits.insert(id,u64::try_from(amount).map_err(|_| STORAGE)?).is_none(),STORAGE)?;
        }
        ensure(credits.len() <= LIMIT, STORAGE)?;
    }
    tx.commit().await.map_err(|_| STORAGE)?;
    ensure(
        (posting || !rows.is_empty()) && rows.len() <= LIMIT,
        STORAGE,
    )?;
    Ok(Snapshot { rows, credits })
}

fn read(mut reader: impl Read, max: u64) -> Result<String> {
    let mut text = String::new();
    reader
        .by_ref()
        .take(max + 1)
        .read_to_string(&mut text)
        .map_err(|_| INVALID)?;
    ensure(text.len() as u64 <= max, INVALID)?;
    Ok(text)
}

fn run() -> Result<(Value, bool)> {
    let mut args = std::env::args_os().skip(1);
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--post")) {
        return post::run();
    }
    let (Some(control), Some(envelopes), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: commerce-margin CONTROL.json STATEMENTS.json");
    };
    let policy: Permit = object(&read(
        std::fs::File::open(control).map_err(|_| DENIED)?,
        1_048_576,
    )?)?;
    let proof = object(&read(std::io::stdin().lock(), 8192)?).map_err(|_| DENIED)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DENIED)?;
    policy.authorize(&proof, i64::try_from(now.as_millis()).map_err(|_| DENIED)?)?;
    let raw = read(
        std::fs::File::open(envelopes).map_err(|_| INVALID)?,
        8 * 1024 * 1024,
    )?;
    let mut charges = evidence::Charges::authenticate(&policy, &raw)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| STORAGE)?;
    let rows = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(45), snapshot(&policy, false))
            .await
            .map_err(|_| STORAGE)?
    })?;
    let mut customer = report::Summary::default();
    let mut channels = BTreeMap::<String, report::Summary>::new();
    let mut models = BTreeMap::<String, report::Summary>::new();
    let mut requests = BTreeMap::<String, report::Summary>::new();
    let mut details = Vec::new();
    for row in rows.rows {
        let channel: String = row.try_get("channel").map_err(|_| STORAGE)?;
        let request: String = row.try_get("request").map_err(|_| STORAGE)?;
        let attempt = report::evaluate(&row, &channel, &mut charges)?;
        for summary in [
            &mut customer,
            channels.entry(channel).or_default(),
            models.entry(attempt.model.clone()).or_default(),
            requests.entry(request).or_default(),
        ] {
            summary.record(&attempt)?;
        }
        details.push(attempt.detail);
    }
    charges.finish()?;
    let complete = customer.complete();
    let data = json!({
        "account":policy.account,"currency":"USD","from_ms":policy.from_ms,"until_ms":policy.until_ms,
        "customer":customer.render()?,"channels":report::render(channels)?,
        "models":report::render(models)?,"requests":report::render(requests)?,"attempts":details
    });
    Ok((data, complete))
}

fn main() -> ExitCode {
    match run() {
        Ok((data, complete)) => {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{data}").and_then(|()| out.flush()).is_err() {
                return ExitCode::FAILURE;
            }
            if complete {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        Err(msg) => {
            eprintln!("commerce-margin: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{object, Permit, Proof};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    #[test]
    fn signed_reader_is_bound_to_account_realm_usd_and_a_short_window() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let grant = Permit {
            account: "a".into(),
            realm: "test".into(),
            reader_key: hex::encode(key.public_key()),
            reviewer_key: None,
            from_ms: 1,
            until_ms: 9,
            suppliers: vec![],
            reviews: vec![],
        };
        let data = json!({"schema":"burncloud.margin.v1","realm":"test","account":"a","currency":"USD",
            "from_ms":1,"until_ms":9,"expires_ms":300_010});
        let query = data.to_string();
        let proof = Proof {
            signature: hex::encode(key.sign(query.as_bytes())),
            query,
        };
        assert!(grant.authorize(&proof, 10).is_ok());
        assert!(grant.authorize(&proof, 9).is_err());
        assert!(grant.authorize(&proof, 300_010).is_err());
        for (field, value) in [("account", "b"), ("realm", "prod"), ("currency", "CNY")] {
            let mut changed = data.clone();
            changed[field] = json!(value);
            let query = changed.to_string();
            let signed = Proof {
                signature: hex::encode(key.sign(query.as_bytes())),
                query,
            };
            assert!(grant.authorize(&signed, 10).is_err());
        }
        assert!(object::<Proof>(r#"["q","s"]"#).is_err());
        assert!(object::<Proof>(r#"{"query":"x","query":"y","signature":"s"}"#).is_err());
    }
}
