//! Reads the viewing keys from Postgres and keeps the reserve tables up to date.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sqlx::PgPool;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_protocol::consensus::MainNetwork;

use crate::{
    rows::{Row, Status, same_receiver},
    wallets::Wallet,
};

const BATCH: usize = 500;

/// The rows a table already holds for one wallet, by transaction and direction.
pub type Saved = HashMap<(String, bool), Row>;

/// The active viewing keys, oldest first so that adding each one rewinds zecd as little as possible.
pub async fn load_view_keys(db: &PgPool) -> Result<Vec<Wallet>> {
    let rows: Vec<(String, String, String, Option<i64>)> = sqlx::query_as(
        "select recipient_address, view_key, reserve_table_name, birthday_height
         from public.zn_view_keys where is_active
         order by birthday_height nulls first, recipient_address",
    )
    .fetch_all(db)
    .await
    .context("failed to load view keys")?;
    rows.into_iter()
        .map(|(recipient_address, view_key, table, birthday)| {
            UnifiedFullViewingKey::decode(&MainNetwork, view_key.trim())
                .map_err(|e| anyhow::anyhow!("invalid view key for {recipient_address}: {e}"))?;
            // The name goes into SQL and into a file name.
            if table.is_empty()
                || table.len() > 63
                || !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                bail!("invalid table name: {table}");
            }
            Ok(Wallet {
                recipient_address,
                view_key,
                table,
                birthday: birthday.and_then(|h| u32::try_from(h).ok()),
            })
        })
        .collect()
}

pub async fn prepare_table(db: &PgPool, table: &str) -> Result<()> {
    for sql in [
        format!(
            r#"create table if not exists public."{table}" (
                recipient_address text not null,
                txid text not null,
                pool text not null,
                amount_zats bigint not null,
                is_outgoing boolean not null default false,
                status text not null default 'mempool',
                blockheight bigint,
                detected_at timestamptz not null default now(),
                memo text,
                fee_zats bigint default 0,
                payee_address text,
                payment_outputs jsonb,
                primary key (recipient_address, txid, is_outgoing)
            )"#
        ),
        format!(
            r#"alter table public."{table}"
                add column if not exists fee_zats bigint default 0,
                add column if not exists payee_address text,
                add column if not exists payment_outputs jsonb"#
        ),
        // zecd only knows payments it saw itself, so it cannot expire older pending rows.
        format!(
            r#"update public."{table}" set status = 'expired'
                where status = 'mempool' and detected_at < now() - interval '1 hour'"#
        ),
    ] {
        sqlx::query(&sql)
            .execute(db)
            .await
            .with_context(|| format!("failed to prepare {table}"))?;
    }
    if let Err(err) = sqlx::query(&format!(
        r#"alter publication supabase_realtime add table public."{table}""#
    ))
    .execute(db)
    .await
    {
        tracing::debug!(%err, table, "not added to supabase_realtime (it may already be a member)");
    }
    Ok(())
}

pub async fn load_saved(db: &PgPool, wallet: &Wallet) -> Result<Saved> {
    // As JSON, so a table that does not have the newer columns yet still loads.
    let rows: Vec<String> = sqlx::query_scalar(&format!(
        r#"select to_jsonb(t)::text from public."{}" t where recipient_address = $1"#,
        wallet.table
    ))
    .bind(&wallet.recipient_address)
    .fetch_all(db)
    .await
    .with_context(|| format!("failed to read {}", wallet.table))?;
    rows.iter()
        .map(|json| {
            let mut row: Row = serde_json::from_str(json)
                .with_context(|| format!("unexpected row in {}", wallet.table))?;
            // Aliases come from the address book, not from zecd, so they are not compared.
            for payment in row.payment_outputs.iter_mut().flatten() {
                if let Some(payment) = payment.as_object_mut() {
                    payment.remove("payee_aliases");
                }
            }
            Ok((key(&row), row))
        })
        .collect()
}

fn key(row: &Row) -> (String, bool) {
    (row.txid.clone(), row.is_outgoing)
}

/// The rows that are ready and differ from what is saved. `complete_to` is the block up to which
/// zecd has every memo and payee, or `None` while it is still scanning.
pub fn changes(saved: &Saved, rows: Vec<Row>, complete_to: Option<u32>) -> Vec<Row> {
    rows.into_iter()
        .filter_map(|mut row| {
            let old = saved.get(&key(&row));
            let ready = match row.blockheight {
                Some(height) => complete_to.is_some_and(|done| height <= done),
                // While zecd rechecks blocks after a reorg, confirmed payments look unconfirmed.
                None => {
                    complete_to.is_some() || old.is_none_or(|old| old.status != Status::Confirmed)
                }
            };
            if let Some(old) = old {
                row.fee_zats = row.fee_zats.or(old.fee_zats);
                row.memo = row.memo.or_else(|| old.memo.clone());
            }
            (ready && old != Some(&row)).then_some(row)
        })
        .collect()
}

pub fn remember(saved: &mut Saved, rows: Vec<Row>) {
    saved.extend(rows.into_iter().map(|row| (key(&row), row)));
}

pub async fn write(db: &PgPool, wallet: &Wallet, rows: &[Row]) -> Result<()> {
    let book = address_book(db).await?;
    let sql = format!(
        r#"insert into public."{0}" as t (
            recipient_address, txid, is_outgoing, status, blockheight, pool,
            amount_zats, fee_zats, memo, payee_address, payment_outputs
        )
        select $1, r.* from jsonb_to_recordset($2::text::jsonb) as r(
            txid text, is_outgoing boolean, status text, blockheight bigint, pool text,
            amount_zats bigint, fee_zats bigint, memo text, payee_address text,
            payment_outputs jsonb
        )
        on conflict (recipient_address, txid, is_outgoing) do update set
            status = excluded.status,
            blockheight = excluded.blockheight,
            pool = excluded.pool,
            amount_zats = excluded.amount_zats,
            fee_zats = coalesce(excluded.fee_zats, t.fee_zats),
            memo = coalesce(excluded.memo, t.memo),
            payee_address = excluded.payee_address,
            payment_outputs = excluded.payment_outputs"#,
        wallet.table
    );
    for batch in rows.chunks(BATCH) {
        let mut batch = batch.to_vec();
        for payment in batch
            .iter_mut()
            .flat_map(|r| r.payment_outputs.iter_mut().flatten())
        {
            payment["payee_aliases"] = json!(aliases(payment, &book));
        }
        sqlx::query(&sql)
            .bind(&wallet.recipient_address)
            .bind(serde_json::to_string(&batch)?)
            .execute(db)
            .await
            .with_context(|| format!("failed to write to {}", wallet.table))?;
    }
    Ok(())
}

/// The optional address book lets consumers recognize a full Unified Address from the one
/// receiver that the chain shows.
async fn address_book(db: &PgPool) -> Result<Vec<String>> {
    let exists: bool =
        sqlx::query_scalar("select to_regclass('public.zn_payment_addresses') is not null")
            .fetch_one(db)
            .await?;
    if !exists {
        return Ok(Vec::new());
    }
    Ok(
        sqlx::query_scalar("select address from public.zn_payment_addresses")
            .fetch_all(db)
            .await?,
    )
}

fn aliases<'a>(payment: &Value, book: &'a [String]) -> Vec<&'a String> {
    let (Some(payee), Some(pool)) = (payment["payee_address"].as_str(), payment["pool"].as_str())
    else {
        return Vec::new();
    };
    book.iter()
        .filter(|address| same_receiver(payee, address, pool))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: Status, blockheight: Option<u32>) -> Row {
        Row {
            txid: "tx".into(),
            is_outgoing: false,
            status,
            blockheight,
            pool: "ironwood".into(),
            amount_zats: 100,
            fee_zats: None,
            memo: None,
            payee_address: None,
            payment_outputs: Some(vec![]),
        }
    }

    fn saved(row: Row) -> Saved {
        let mut saved = Saved::new();
        remember(&mut saved, vec![row]);
        saved
    }

    #[test]
    fn new_payment_is_saved_at_once_and_confirmed_when_complete() {
        let pending = row(Status::Mempool, None);
        let mined = row(Status::Confirmed, Some(10));
        assert_eq!(changes(&Saved::new(), vec![pending.clone()], None).len(), 1);

        let saved = saved(pending);
        assert!(changes(&saved, vec![mined.clone()], None).is_empty());
        assert!(changes(&saved, vec![mined.clone()], Some(9)).is_empty());
        assert_eq!(changes(&saved, vec![mined], Some(10)).len(), 1);
    }

    #[test]
    fn reorg_unconfirms_a_payment_only_after_the_recheck() {
        let saved = saved(row(Status::Confirmed, Some(10)));
        let pending = row(Status::Mempool, None);
        assert!(changes(&saved, vec![pending.clone()], None).is_empty());
        assert_eq!(changes(&saved, vec![pending], Some(12)).len(), 1);
    }

    #[test]
    fn unchanged_rows_are_skipped_and_an_old_fee_survives() {
        let mut old = row(Status::Confirmed, Some(10));
        old.fee_zats = Some(10_000);
        let saved = saved(old);
        assert!(changes(&saved, vec![row(Status::Confirmed, Some(10))], Some(10)).is_empty());
    }

    #[test]
    fn rows_from_before_payee_columns_are_filled_in() {
        let mut old = row(Status::Confirmed, Some(10));
        old.payment_outputs = None;
        let new = row(Status::Confirmed, Some(10));
        assert_eq!(changes(&saved(old), vec![new], Some(10)).len(), 1);
    }

    #[test]
    fn table_rows_load_with_or_without_the_newer_columns() {
        let old = r#"{"txid":"tx","is_outgoing":false,"status":"confirmed","blockheight":10,
            "pool":"ironwood","amount_zats":100,"fee_zats":0,"memo":null,"detected_at":"x"}"#;
        let row: Row = serde_json::from_str(old).unwrap();
        assert_eq!(row.payment_outputs, None);
        assert_eq!(serde_json::to_value(&row).unwrap()["status"], "confirmed");
    }

    /// Run with a throwaway database:
    /// `TEST_DATABASE_URL=postgres://... cargo test -- --ignored`
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn rows_survive_a_round_trip_through_postgres() {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let db = PgPool::connect(&url).await.unwrap();
        let table = "zns_mempool_test";
        let exec = async |sql: &str| sqlx::query(sql).execute(&db).await.unwrap();
        exec("drop table if exists zns_mempool_test").await;
        // A table from before the payee columns, with one stale and one confirmed row.
        exec(
            "create table zns_mempool_test (recipient_address text, txid text, pool text,
             amount_zats bigint, is_outgoing boolean, status text, blockheight bigint,
             detected_at timestamptz default now(), memo text,
             primary key (recipient_address, txid, is_outgoing))",
        )
        .await;
        exec(
            "insert into zns_mempool_test values
             ('me', 'stale', 'ironwood', 1, false, 'mempool', null, now() - interval '1 day', null),
             ('me', 'tx', 'ironwood', 100, false, 'confirmed', 10, now(), 'hello')",
        )
        .await;
        let wallet = Wallet {
            recipient_address: "me".into(),
            view_key: String::new(),
            table: table.into(),
            birthday: None,
        };
        assert_eq!(load_saved(&db, &wallet).await.unwrap().len(), 2);

        prepare_table(&db, table).await.unwrap();
        prepare_table(&db, table).await.unwrap();
        let mut saved = load_saved(&db, &wallet).await.unwrap();
        assert_eq!(saved[&("stale".into(), false)].status, Status::Expired);

        let mut new = row(Status::Confirmed, Some(10));
        new.payment_outputs = Some(vec![json!({"pool": "ironwood", "memo": "h\"i"})]);
        let mut pending = row(Status::Mempool, None);
        pending.txid = "pending".into();
        let rows = vec![new, pending];
        let changed = changes(&saved, rows.clone(), Some(10));
        assert_eq!(changed.len(), 2);
        write(&db, &wallet, &changed).await.unwrap();
        remember(&mut saved, changed);

        // What was written loads back the same, so a restart has nothing to write.
        let loaded = load_saved(&db, &wallet).await.unwrap();
        assert_eq!(loaded[&("tx".into(), false)].memo.as_deref(), Some("hello"));
        assert!(changes(&loaded, rows, Some(10)).is_empty());
        assert_eq!(loaded.len(), 3);
        exec("drop table zns_mempool_test").await;
    }
}
