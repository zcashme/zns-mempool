//! Hands the viewing keys to zecd, which scans them all in one shared database.

use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use percent_encoding::percent_decode_str;
use url::Url;
use zecd::{
    config::{AppConfig, ConfigOverrides},
    fleet::{load_manifests, write_manifest},
    wallet::shard::ShardMember,
};

/// One active row of `zn_view_keys`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wallet {
    pub recipient_address: String,
    pub table: String,
    pub key: ShardMember,
}

/// Writes one key file per wallet. If the keys differ from last time, the shared database is
/// deleted first: zecd cannot drop a key or move its birthday, so it rescans.
pub fn prepare(data_dir: &Path, node_rpc_url: &Url, wallets: &[Wallet]) -> Result<AppConfig> {
    let config = zecd_config(data_dir, node_rpc_url)?;
    let keys: Vec<_> = wallets.iter().map(|w| w.key.clone()).collect();
    let (current, unreadable) = load_manifests(&config.fleet.manifest_dir)?;
    if current != keys || !unreadable.is_empty() {
        let fleet = data_dir.join("fleet");
        if fleet.exists() {
            tracing::info!("viewing keys changed; rebuilding the zecd database");
            fs::remove_dir_all(&fleet).context("failed to delete the old zecd database")?;
        }
        // Viewing keys are private.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&fleet)?;
        for key in &keys {
            write_manifest(&config.fleet.manifest_dir, key)?;
        }
    }
    Ok(config)
}

fn zecd_config(data_dir: &Path, node: &Url) -> Result<AppConfig> {
    ensure!(node.scheme() == "http", "NODE_RPC_URL must be http://");
    let host = node.host_str().context("NODE_RPC_URL has no host")?;
    let port = node.port_or_known_default().unwrap_or(80);
    let mut config = AppConfig::resolve_overrides(&ConfigOverrides {
        datadir: Some(data_dir.to_owned()),
        network: Some("main".into()),
        server: Some(format!("zebra://{host}:{port}")),
        ..Default::default()
    })
    .map_err(|e| anyhow!("zecd rejected its settings: {e:#}"))?;
    config.fleet.enabled = true;
    // Keeps every key in one database, however far apart their birthdays are.
    config.fleet.cohort_depth = 5_000_000;
    let decode = |s| percent_decode_str(s).decode_utf8().map(String::from);
    if let Some(password) = node.password() {
        config.zebra.rpc_user = Some(decode(node.username())?);
        config.zebra.rpc_password = Some(decode(password)?.into());
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(name: &str, birthday: u32) -> Wallet {
        Wallet {
            recipient_address: name.into(),
            table: name.into(),
            key: ShardMember {
                name: name.into(),
                ufvk: format!("uview1{name}"),
                birthday: birthday.into(),
            },
        }
    }

    #[test]
    fn database_is_rebuilt_only_when_keys_change() {
        let dir = std::env::temp_dir().join(format!("zns-mempool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let node = "http://me:p%40ss@127.0.0.1:4001".parse().unwrap();
        let mut wallets = vec![wallet("a", 3_260_000), wallet("b", 3_732_719)];

        let config = prepare(&dir, &node, &wallets).unwrap();
        assert!(config.fleet.enabled);
        assert_eq!(config.backend.server, "zebra://127.0.0.1:4001");
        assert_eq!(config.zebra.rpc_password.unwrap().expose(), "p@ss");
        assert!(config.fleet.manifest_dir.starts_with(dir.join("fleet")));
        assert!(config.fleet.dir.starts_with(dir.join("fleet")));

        fs::create_dir_all(&config.fleet.dir).unwrap();
        prepare(&dir, &node, &wallets).unwrap();
        assert!(config.fleet.dir.exists(), "a restart keeps the database");

        wallets[1].key.birthday = 3_700_000.into();
        prepare(&dir, &node, &wallets).unwrap();
        assert!(!config.fleet.dir.exists(), "a new birthday rebuilds it");

        wallets.pop();
        prepare(&dir, &node, &wallets).unwrap();
        let (keys, _) = load_manifests(&config.fleet.manifest_dir).unwrap();
        assert_eq!(keys.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
