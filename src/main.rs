//! Copies shielded payments for every key in `zn_view_keys` to Postgres. zecd finds them.

mod rows;
mod store;
mod wallets;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use sqlx::PgPool;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};
use zecd::{
    node::{Node, NodeBuilder},
    wallet::read::list_transactions,
};

use crate::{
    rows::{AddressBook, Row},
    wallets::Wallet,
};

/// How often payments are copied, and after how many copies the keys and address book are read again.
const POLL: Duration = Duration::from_secs(2);
const POLLS_PER_RELOAD: usize = 15;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let env = |name| std::env::var(name).with_context(|| format!("{name} is required"));
    let node_rpc_url = env("NODE_RPC_URL")?.parse()?;
    let data_dir = PathBuf::from(env("DATA_DIR")?);
    let db = PgPool::connect(&env("DATABASE_URL")?)
        .await
        .context("failed to connect to Postgres")?;

    let mut terminate = signal(SignalKind::terminate())?;
    let mut wallets = store::load_view_keys(&db).await?;
    loop {
        info!(wallets = wallets.len(), "starting");
        let node = if wallets.is_empty() {
            warn!("waiting for an active key in zn_view_keys");
            None
        } else {
            let config = wallets::prepare(&data_dir, &node_rpc_url, &wallets)?;
            let node = NodeBuilder::new(config).start().await;
            Some(node.context("zecd did not start")?)
        };
        let changed = tokio::select! {
            result = copy_payments(node.as_ref(), &db, &wallets) => result.map(Some),
            _ = terminate.recv() => Ok(None),
        };
        // Always stop zecd cleanly, so its database is closed before we exit or restart it.
        if let Some(node) = node {
            node.shutdown().await;
        }
        match changed? {
            Some(new) => wallets = new,
            None => return Ok(()),
        }
    }
}

/// Copies new and changed payments until the viewing keys change, then returns the new keys.
async fn copy_payments(
    node: Option<&Node>,
    db: &PgPool,
    wallets: &[Wallet],
) -> Result<Vec<Wallet>> {
    for wallet in wallets {
        store::prepare_table(db, &wallet.table).await?;
    }
    let mut book = store::load_address_book(db).await?;
    let mut copied: Vec<Vec<Row>> = vec![Vec::new(); wallets.len()];
    loop {
        for _ in 0..POLLS_PER_RELOAD {
            for (wallet, copied) in wallets.iter().zip(&mut copied) {
                let (rows, complete) = read_wallet(node, &wallet.key.name, &book)
                    .await
                    .with_context(|| format!("failed to read {}", wallet.table))?;
                let new: Vec<_> = rows.iter().filter(|row| !copied.contains(row)).collect();
                match store::write(db, wallet, &new, complete).await {
                    Ok(0) => {}
                    Ok(saved) => info!(table = wallet.table, saved),
                    Err(err) => {
                        error!("will retry: {err:#}");
                        continue;
                    }
                }
                if complete {
                    *copied = rows;
                }
            }
            tokio::time::sleep(POLL).await;
        }
        match tokio::try_join!(store::load_view_keys(db), store::load_address_book(db)) {
            Ok((current, _)) if current != wallets => return Ok(current),
            Ok((_, current)) => book = current,
            Err(err) => error!("keeping the current keys and address book: {err:#}"),
        }
    }
}

/// The rows zecd has every memo and payee for, and whether it has finished scanning.
async fn read_wallet(
    node: Option<&Node>,
    name: &str,
    book: &AddressBook,
) -> Result<(Vec<Row>, bool)> {
    let node = node.context("zecd is not running")?;
    // Read before the transactions, so it never promises more than they show.
    let info = node.wallet(Some(name)).get_wallet_info().await?;
    if let Some(reason) = info.import_error {
        bail!("zecd refused the key: {reason}");
    }
    let at = node
        .wallet_location(Some(name))
        .map_err(|e| anyhow!("{}", e.message))?;
    let Some(me) = at.account else {
        return Ok((Vec::new(), false)); // zecd has not added this key yet
    };
    let transactions = tokio::task::block_in_place(|| list_transactions(&at.engine_dir, at.scope))?;
    let rows = transactions
        .iter()
        .filter(|tx| tx.mined_height <= info.enhanced_through.or(Some(0)))
        .flat_map(|tx| rows::from_zecd(me.expose_uuid(), tx, book))
        .collect();
    Ok((rows, info.enhanced_through.is_some()))
}
