//! Reads the settings from Postgres and keeps the reserve tables up to date.

use anyhow::{Context, Result, ensure};
use sqlx::PgPool;
use zecd::{network::ZNetwork, wallet::shard::ShardMember};

use crate::{rows::Row, wallets::Wallet};

/// Sapling activation: no payment that zecd can find is older.
const EARLIEST_BIRTHDAY: u32 = 419_200;

#[derive(PartialEq)]
pub struct Settings {
    pub wallets: Vec<Wallet>,
    /// Optional full addresses. The chain shows only the one receiver that was paid, so
    /// consumers use these to recognize who it belongs to.
    pub address_book: Vec<String>,
}

pub async fn load_settings(db: &PgPool) -> Result<Settings> {
    // Oldest first, so that adding each key rewinds zecd as little as possible.
    let keys: Vec<(String, String, String, Option<i64>)> = sqlx::query_as(
        "select recipient_address, trim(view_key), reserve_table_name, birthday_height
         from public.zn_view_keys where is_active
         order by birthday_height nulls first, recipient_address",
    )
    .fetch_all(db)
    .await
    .context("failed to load view keys")?;
    let mut wallets = Vec::new();
    for (i, (recipient_address, ufvk, table, birthday)) in keys.into_iter().enumerate() {
        // The name goes into SQL and into a file name.
        ensure!(
            (1..=63).contains(&table.len())
                && table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid table name: {table}"
        );
        let birthday = birthday.and_then(|h| u32::try_from(h).ok()).unwrap_or(0);
        let key = ShardMember {
            name: format!("{i:03}-{table}"), // two wallets may share a table
            ufvk,
            birthday: birthday.max(EARLIEST_BIRTHDAY).into(),
        };
        key.decode_ufvk(ZNetwork::Main)?;
        wallets.push(Wallet {
            recipient_address,
            table,
            key,
        });
    }

    let has_book: bool =
        sqlx::query_scalar("select to_regclass('public.zn_payment_addresses') is not null")
            .fetch_one(db)
            .await?;
    let address_book = if has_book {
        sqlx::query_scalar("select address from public.zn_payment_addresses order by 1")
            .fetch_all(db)
            .await?
    } else {
        Vec::new()
    };
    Ok(Settings {
        wallets,
        address_book,
    })
}

pub async fn prepare_table(db: &PgPool, table: &str) -> Result<()> {
    // The last statement is for payments from before zecd, which it cannot expire.
    let sql = format!(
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
            primary key (recipient_address, txid, is_outgoing)
        );
        alter table public."{table}"
            add column if not exists fee_zats bigint default 0,
            add column if not exists payee_address text,
            add column if not exists payment_outputs jsonb;
        update public."{table}" set status = 'expired'
            where status = 'mempool' and detected_at < now() - interval '1 hour';"#
    );
    sqlx::raw_sql(&sql)
        .execute(db)
        .await
        .with_context(|| format!("failed to prepare {table}"))?;
    let sql = format!(r#"alter publication supabase_realtime add table public."{table}""#);
    if let Err(err) = sqlx::raw_sql(&sql).execute(db).await {
        tracing::debug!(%err, table, "not added to supabase_realtime (it may already be a member)");
    }
    Ok(())
}

/// Saves the rows that differ from the table and returns how many did. Until zecd is `complete`
/// it may be rechecking blocks after a reorg, so a confirmed payment is not unconfirmed yet.
pub async fn write(db: &PgPool, wallet: &Wallet, rows: &[&Row], complete: bool) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let sql = format!(
        r#"insert into public."{0}" as t (recipient_address, txid, is_outgoing, status,
            blockheight, pool, amount_zats, fee_zats, memo, payee_address, payment_outputs)
        select $1, txid, is_outgoing, status,
            blockheight, pool, amount_zats, fee_zats, memo, payee_address, payment_outputs
        from jsonb_populate_recordset(null::public."{0}", $2::jsonb)
        on conflict (recipient_address, txid, is_outgoing) do update set
            (status, blockheight, pool, amount_zats, fee_zats, memo, payee_address, payment_outputs)
            = (excluded.status, excluded.blockheight, excluded.pool, excluded.amount_zats,
               coalesce(excluded.fee_zats, t.fee_zats), coalesce(excluded.memo, t.memo),
               excluded.payee_address, excluded.payment_outputs)
        where ($3 or t.status <> 'confirmed' or excluded.status = 'confirmed')
            and (t.status, t.blockheight, t.pool, t.amount_zats, t.fee_zats, t.memo,
                 t.payee_address, t.payment_outputs)
            is distinct from (excluded.status, excluded.blockheight, excluded.pool,
                 excluded.amount_zats, coalesce(excluded.fee_zats, t.fee_zats),
                 coalesce(excluded.memo, t.memo), excluded.payee_address,
                 excluded.payment_outputs)"#,
        wallet.table
    );
    let done = sqlx::query(&sql)
        .bind(&wallet.recipient_address)
        .bind(serde_json::to_string(rows)?)
        .bind(complete)
        .execute(db)
        .await
        .with_context(|| format!("failed to write to {}", wallet.table))?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Run with a throwaway database:
    /// `TEST_DATABASE_URL=postgres://... cargo test -- --ignored`
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn rows_are_saved_only_when_ready_and_changed() {
        let url = std::env::var("TEST_DATABASE_URL").unwrap();
        let db = PgPool::connect(&url).await.unwrap();
        // A table from before the payee columns, with one stale and one confirmed payment.
        sqlx::raw_sql(
            "drop table if exists zns_mempool_test;
             create table zns_mempool_test (recipient_address text, txid text, pool text,
                amount_zats bigint, is_outgoing boolean, status text, blockheight bigint,
                detected_at timestamptz default now(), memo text, fee_zats bigint,
                primary key (recipient_address, txid, is_outgoing));
             insert into zns_mempool_test values
                ('me', 'stale', 'ironwood', 1, false, 'mempool', null, now() - interval '1 day', null, null),
                ('me', 'old', 'ironwood', 5, false, 'confirmed', 9, now(), 'hello', 10000);",
        )
        .execute(&db)
        .await
        .unwrap();
        let wallet = Wallet {
            recipient_address: "me".into(),
            table: "zns_mempool_test".into(),
            key: ShardMember {
                name: String::new(),
                ufvk: String::new(),
                birthday: 0.into(),
            },
        };
        let saved = async |txid: &str| -> Value {
            let sql = "select to_jsonb(t)::text from zns_mempool_test t where txid = $1";
            let row: String = sqlx::query_scalar(sql)
                .bind(txid)
                .fetch_one(&db)
                .await
                .unwrap();
            serde_json::from_str(&row).unwrap()
        };
        prepare_table(&db, &wallet.table).await.unwrap();
        prepare_table(&db, &wallet.table).await.unwrap();
        assert_eq!(saved("stale").await["status"], "expired");

        // An old row gets its payments, but keeps the fee and memo zecd did not report.
        let old = Row {
            txid: "old".into(),
            status: "confirmed",
            blockheight: Some(9),
            pool: "ironwood".into(),
            amount_zats: 5,
            payment_outputs: vec![json!({"memo": "h\"i"})],
            ..Row::default()
        };
        assert_eq!(write(&db, &wallet, &[&old], true).await.unwrap(), 1);
        let row = saved("old").await;
        assert_eq!(
            (&row["memo"], &row["fee_zats"]),
            (&json!("hello"), &json!(10000))
        );
        assert_eq!(row["payment_outputs"], json!([{"memo": "h\"i"}]));
        assert_eq!(write(&db, &wallet, &[&old], true).await.unwrap(), 0);

        // A reorg unconfirms it only once zecd has finished rechecking.
        let dropped = Row {
            status: "mempool",
            blockheight: None,
            ..old.clone()
        };
        assert_eq!(write(&db, &wallet, &[&dropped], false).await.unwrap(), 0);
        assert_eq!(write(&db, &wallet, &[&dropped], true).await.unwrap(), 1);
        assert_eq!(saved("old").await["blockheight"], Value::Null);

        // A new payment is saved at once, even while zecd is still scanning.
        let new = Row {
            txid: "new".into(),
            ..dropped
        };
        assert_eq!(write(&db, &wallet, &[&new], false).await.unwrap(), 1);
        assert_eq!(saved("new").await["status"], "mempool");
        sqlx::raw_sql("drop table zns_mempool_test")
            .execute(&db)
            .await
            .unwrap();
    }
}
