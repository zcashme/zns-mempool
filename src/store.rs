use std::collections::HashMap;

use anyhow::{Context, Result};
use sqlx::PgPool;
use zcash_keys::address::Address;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_protocol::consensus::MainNetwork;

use crate::{decrypt::Wallet, scanner::DetectedOutput, scanner::Status};

pub async fn ensure_table_exists(db: &PgPool, reserve_table_name: &str) -> Result<()> {
    if reserve_table_name.is_empty()
        || reserve_table_name.len() > 63
        || !reserve_table_name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_')
    {
        anyhow::bail!("invalid table name: {}", reserve_table_name);
    }

    sqlx::query(&format!(
        r#"CREATE TABLE IF NOT EXISTS public."{tbl}" (
            recipient_address text NOT NULL,
            txid text NOT NULL,
            pool text NOT NULL,
            amount_zats bigint NOT NULL,
            is_outgoing boolean NOT NULL DEFAULT false,
            status text NOT NULL DEFAULT 'mempool',
            blockheight bigint,
            detected_at timestamptz NOT NULL DEFAULT now(),
            memo text,
            fee_zats bigint DEFAULT 0,
            PRIMARY KEY (recipient_address, txid, is_outgoing)
        )"#,
        tbl = reserve_table_name,
    ))
    .execute(db)
    .await?;

    sqlx::query(&format!(
        r#"ALTER TABLE public."{tbl}"
            ADD COLUMN IF NOT EXISTS payee_address text,
            ADD COLUMN IF NOT EXISTS payment_outputs jsonb"#,
        tbl = reserve_table_name,
    ))
    .execute(db)
    .await?;

    sqlx::query(&format!(
        r#"ALTER TABLE public."{tbl}" ADD COLUMN IF NOT EXISTS fee_zats bigint DEFAULT 0"#,
        tbl = reserve_table_name,
    ))
    .execute(db)
    .await?;

    if let Err(e) = sqlx::query(&format!(
        r#"ALTER PUBLICATION supabase_realtime ADD TABLE public."{tbl}""#,
        tbl = reserve_table_name,
    ))
    .execute(db)
    .await
    {
        tracing::warn!(%e, table = reserve_table_name, "failed to add table to supabase_realtime (may already be a member)");
    }

    Ok(())
}

pub async fn load_view_keys(db: &PgPool) -> Result<Vec<Wallet>> {
    let rows = sqlx::query!(
        "select recipient_address, view_key, reserve_table_name, birthday_height
         from public.zn_view_keys
         where is_active = true"
    )
    .fetch_all(db)
    .await
    .context("failed to load view keys")?;

    let mut wallets = Vec::with_capacity(rows.len());
    for row in rows {
        let ufvk = UnifiedFullViewingKey::decode(&MainNetwork, &row.view_key).map_err(|e| {
            anyhow::anyhow!(
                "invalid view key for {recipient}: {e}",
                recipient = row.recipient_address
            )
        })?;

        ensure_table_exists(db, &row.reserve_table_name).await?;

        wallets.push(Wallet {
            recipient_address: row.recipient_address,
            ufvk,
            reserve_table_name: row.reserve_table_name,
            birthday_height: row.birthday_height,
        });
    }
    Ok(wallets)
}

/// Returns the maximum confirmed block height in the transactions table, if any.
pub async fn max_confirmed_height(db: &PgPool, reserve_table_name: &str) -> Result<Option<i64>> {
    let max_height: Option<i64> = sqlx::query_scalar(&format!(
        "select max(blockheight) from public.{reserve_table_name} where status = '{}'",
        Status::Confirmed.as_str()
    ))
    .fetch_one(db)
    .await
    .with_context(|| format!("failed to query max blockheight in {reserve_table_name}"))?;
    Ok(max_height)
}

/// A deployment must revisit old summary rows even when they are outside the
/// normal 100-block reorg window. NULL means never enriched; [] is valid when
/// the transaction only contains change for this wallet.
pub async fn earliest_unenriched_height(db: &PgPool, wallet: &Wallet) -> Result<Option<i64>> {
    sqlx::query_scalar(&format!(
        "select min(blockheight) from public.{} where recipient_address=$1
         and status='confirmed' and blockheight>=0 and payment_outputs is null",
        wallet.reserve_table_name
    ))
    .bind(&wallet.recipient_address)
    .fetch_one(db)
    .await
    .context("failed to find historical outputs needing enrichment")
}

pub async fn write_outputs(db: &PgPool, outputs: &[DetectedOutput]) -> Result<()> {
    if outputs.is_empty() {
        return Ok(());
    }

    let recipient_addresses: Vec<String> = outputs
        .iter()
        .map(|output| output.recipient_address.clone())
        .collect();
    let routes: HashMap<String, String> = sqlx::query!(
        "select recipient_address, reserve_table_name
         from public.zn_view_keys
         where recipient_address = any($1)",
        &recipient_addresses,
    )
    .fetch_all(db)
    .await
    .context("failed to resolve output tables")?
    .into_iter()
    .map(|row| (row.recipient_address, row.reserve_table_name))
    .collect();

    // Optional address book lets consumers recognize a full Unified Address from
    // its on-chain receiver. The other receivers cannot be recovered from a note.
    let has_address_book: bool =
        sqlx::query_scalar("select to_regclass('public.zn_payment_addresses') is not null")
            .fetch_one(db)
            .await?;
    let addresses: Vec<String> = if has_address_book {
        sqlx::query_scalar("select address from public.zn_payment_addresses")
            .fetch_all(db)
            .await?
    } else {
        Vec::new()
    };
    let addresses: Vec<_> = addresses
        .into_iter()
        .filter_map(|s| Address::decode(&MainNetwork, &s).map(|a| (s, a)))
        .collect();

    for output in outputs {
        let reserve_table_name = routes.get(&output.recipient_address).context(format!(
            "no reserve table configured for {}",
            output.recipient_address
        ))?;
        let sql = format!(
            "insert into public.{tbl} (
                recipient_address, txid, pool, amount_zats,
                is_outgoing, status, blockheight, detected_at, memo, fee_zats,
                payee_address, payment_outputs
             ) values ($1, $2, $3, $4, $5, $6, $7, now(), $8, $9, $10, $11::text::jsonb)
             on conflict (recipient_address, txid, is_outgoing) do update
             set status = case
                    when excluded.status = 'confirmed' then 'confirmed'
                    else {tbl}.status
                 end,
                 pool = excluded.pool,
                 amount_zats = excluded.amount_zats,
                 blockheight = coalesce(excluded.blockheight, {tbl}.blockheight),
                 memo = coalesce(excluded.memo, {tbl}.memo),
                 payee_address = excluded.payee_address,
                 payment_outputs = excluded.payment_outputs,
                 fee_zats = excluded.fee_zats",
            tbl = reserve_table_name,
        );
        let memo = output.memo.as_ref().and_then(crate::scanner::text_memo);
        let mut payment_outputs = output.payment_outputs.clone();
        for payment in &mut payment_outputs {
            let aliases: Vec<_> = payment["payee_address"]
                .as_str()
                .and_then(|s| Address::decode(&MainNetwork, s))
                .map(|payee| {
                    addresses
                        .iter()
                        .filter(|(_, a)| {
                            same_receiver(&payee, a, payment["pool"].as_str().unwrap_or(""))
                        })
                        .map(|(s, _)| s.clone())
                        .collect()
                })
                .unwrap_or_default();
            payment["payee_aliases"] = serde_json::json!(aliases);
        }

        sqlx::query(&sql)
            .bind(&output.recipient_address)
            .bind(&output.txid)
            .bind(&output.pool)
            .bind(output.amount_zats)
            .bind(output.is_outgoing)
            .bind(output.status.as_str())
            .bind(output.blockheight)
            .bind(memo)
            .bind(output.fee_zats)
            .bind(&output.payee_address)
            .bind(serde_json::to_string(&payment_outputs)?)
            .execute(db)
            .await
            .with_context(|| format!("failed to write output {} {}", output.txid, output.pool))?;
    }
    Ok(())
}

/// Compare only the receiver actually used by this payment, using the official
/// address decoder. Matching labels, wallet identities, amounts or memos is unsafe.
fn same_receiver(payee: &Address, candidate: &Address, pool: &str) -> bool {
    match (pool, payee, candidate) {
        ("orchard" | "ironwood", Address::Unified(a), Address::Unified(b)) => {
            a.orchard().is_some() && a.orchard() == b.orchard()
        }
        ("sapling", Address::Sapling(a), Address::Sapling(b)) => a == b,
        ("sapling", Address::Sapling(a), Address::Unified(b)) => b.sapling() == Some(a.as_ref()),
        ("transparent", Address::Transparent(a), Address::Transparent(b)) => a == b,
        ("transparent", Address::Transparent(a), Address::Unified(b)) => b.transparent() == Some(a),
        _ => false,
    }
}

pub async fn expire_mempool(db: &PgPool, expiry_seconds: i64) -> Result<u64> {
    let mut total = 0u64;
    let reserve_table_names =
        sqlx::query_scalar!("select distinct reserve_table_name from public.zn_view_keys")
            .fetch_all(db)
            .await
            .context("failed to load reserve tables for mempool expiry")?;

    for name in reserve_table_names {
        let result = sqlx::query(&format!(
            "update public.{name}
             set status = '{}'
             where status = '{}'
               and detected_at < now() - make_interval(secs => $1)",
            Status::Expired.as_str(),
            Status::Mempool.as_str(),
        ))
        .bind(expiry_seconds)
        .execute(db)
        .await
        .with_context(|| format!("failed to expire mempool in {name}"))?;
        total += result.rows_affected();
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_keys::{
        address::UnifiedAddress,
        keys::{UnifiedAddressRequest, UnifiedSpendingKey},
    };
    use zip32::AccountId;

    #[test]
    fn matches_receiver_in_full_unified_address_and_rejects_other_wallets() {
        let make = |seed| {
            UnifiedSpendingKey::from_seed(&MainNetwork, &[seed; 32], AccountId::ZERO)
                .unwrap()
                .to_unified_full_viewing_key()
                .default_address(UnifiedAddressRequest::AllAvailableKeys)
                .unwrap()
                .0
        };
        let full = make(42);
        let other = Address::from(make(43));
        let receiver = Address::from(
            UnifiedAddress::from_receivers(full.orchard().cloned(), None, None, None, None)
                .unwrap(),
        );
        let full = Address::from(full);
        assert_ne!(receiver.encode(&MainNetwork), full.encode(&MainNetwork));
        for pool in ["orchard", "ironwood"] {
            assert!(same_receiver(&receiver, &full, pool));
            assert!(!same_receiver(&receiver, &other, pool));
        }
        assert!(!same_receiver(&receiver, &full, "sapling"));
    }
}
