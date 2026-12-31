//! Copies shielded payments for every key in `zn_view_keys` to Postgres. zecd finds them.

mod rows;
mod store;
mod wallets;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use sqlx::PgPool;
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{self, Instant},
};
use tracing::{error, info, warn};
use zecd::{
    node::{Node, NodeBuilder},
    wallet::read::{TxQuery, query_transactions},
};

use crate::{store::Saved, wallets::Wallet};

const POLL: Duration = Duration::from_secs(2);
const KEY_CHECK: Duration = Duration::from_secs(30);

struct Settings {
    node_rpc_url: String,
    data_dir: PathBuf,
    /// Log what would change in Postgres instead of writing it.
    dry_run: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let env = |name| std::env::var(name).with_context(|| format!("{name} is required"));
    let settings = Settings {
        node_rpc_url: env("NODE_RPC_URL")?,
        data_dir: env("DATA_DIR")?.into(),
        dry_run: match std::env::var("DRY_RUN").as_deref() {
            Err(_) | Ok("" | "0" | "false") => false,
            Ok("1" | "true") => true,
            Ok(other) => bail!("DRY_RUN must be true or false, not {other}"),
        },
    };
    let db = PgPool::connect(&env("DATABASE_URL")?)
        .await
        .context("failed to connect to Postgres")?;

    let mut terminate = signal(SignalKind::terminate())?;
    let mut wallets = store::load_view_keys(&db).await?;
    loop {
        info!(
            wallets = wallets.len(),
            dry_run = settings.dry_run,
            "starting"
        );
        let node = start_zecd(&settings, &wallets).await?;
        let next = tokio::select! {
            result = sync_to_postgres(&settings, node.as_ref(), &db, &wallets) => result.map(Some),
            _ = terminate.recv() => Ok(None),
            _ = tokio::signal::ctrl_c() => Ok(None),
        };
        // Always stop zecd cleanly, so its database is closed before we exit or restart it.
        if let Some(node) = node {
            node.shutdown().await;
        }
        match next? {
            Some(changed) => wallets = changed,
            None => return Ok(()),
        }
    }
}

async fn start_zecd(settings: &Settings, wallets: &[Wallet]) -> Result<Option<Node>> {
    if wallets.is_empty() {
        warn!("zn_view_keys has no active keys");
        return Ok(None);
    }
    let config = wallets::prepare(&settings.data_dir, &settings.node_rpc_url, wallets)?;
    let node = NodeBuilder::new(config)
        .start()
        .await
        .context("zecd did not start")?;
    Ok(Some(node))
}

/// Copies changes until the viewing keys change, then returns the new keys.
async fn sync_to_postgres(
    settings: &Settings,
    node: Option<&Node>,
    db: &PgPool,
    wallets: &[Wallet],
) -> Result<Vec<Wallet>> {
    let mut tables = Vec::new();
    for wallet in wallets {
        if !settings.dry_run {
            store::prepare_table(db, &wallet.table).await?;
        }
        tables.push(store::load_saved(db, wallet).await?);
    }

    let mut keys_checked = Instant::now();
    loop {
        if let Some(node) = node {
            for (i, (wallet, saved)) in wallets.iter().zip(&mut tables).enumerate() {
                let name = wallets::zecd_name(i, wallet);
                sync_wallet(settings, node, db, wallet, &name, saved).await?;
            }
        }
        if keys_checked.elapsed() >= KEY_CHECK {
            keys_checked = Instant::now();
            match store::load_view_keys(db).await {
                Ok(current) if current != wallets => return Ok(current),
                Ok(_) => {}
                Err(err) => error!("keeping the current keys: {err:#}"),
            }
        }
        time::sleep(POLL).await;
    }
}

async fn sync_wallet(
    settings: &Settings,
    node: &Node,
    db: &PgPool,
    wallet: &Wallet,
    name: &str,
    saved: &mut Saved,
) -> Result<()> {
    let rpc = |what| move |e: zecd::error::RpcError| anyhow!("{what}: {}", e.message);
    // Read before the transactions, so it never promises more than they show.
    let info = node
        .wallet(Some(name))
        .get_wallet_info()
        .await
        .with_context(|| format!("zecd has no status for {}", wallet.table))?;
    if let Some(reason) = info.import_error {
        bail!("zecd refused the key for {}: {reason}", wallet.table);
    }
    let location = node.wallet_location(Some(name)).map_err(rpc("no wallet"))?;
    let Some(account) = location.account else {
        return Ok(()); // zecd has not added this key yet
    };
    let me = account.expose_uuid();
    let transactions = tokio::task::block_in_place(|| {
        query_transactions(&location.engine_dir, location.scope, &TxQuery::default())
    })?;
    let rows = transactions
        .iter()
        .flat_map(|tx| rows::from_zecd(me, tx))
        .collect();
    let changes = store::changes(saved, rows, info.enhanced_through);
    if changes.is_empty() {
        return Ok(());
    }

    if settings.dry_run {
        for row in &changes {
            let old = saved.get(&(row.txid.clone(), row.is_outgoing));
            info!(table = wallet.table, txid = row.txid, outgoing = row.is_outgoing,
                differs = ?row.differs_from(old), "dry run: would write");
        }
    } else if let Err(err) = store::write(db, wallet, &changes).await {
        warn!("will retry: {err:#}");
        return Ok(());
    } else {
        info!(table = wallet.table, rows = changes.len(), "saved");
    }
    store::remember(saved, changes);
    Ok(())
}
