//! Hands the viewing keys to zecd: one small file per key, all scanned in one shared database.

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, bail};
use percent_encoding::percent_decode_str;
use url::Url;
use zecd::config::{AppConfig, ConfigOverrides};

/// Sapling activation: no shielded payment that zecd can find is older.
const EARLIEST_BIRTHDAY: u32 = 419_200;

/// One active row of `zn_view_keys`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wallet {
    pub recipient_address: String,
    pub view_key: String,
    pub table: String,
    pub birthday: Option<u32>,
}

/// The name zecd knows a wallet by. Numbered because two wallets may share a table.
pub fn zecd_name(index: usize, wallet: &Wallet) -> String {
    format!("{index:03}-{}", wallet.table)
}

/// Writes zecd's settings and key files under `data_dir`. If the keys differ from last time, the
/// shared database is deleted first: zecd cannot drop a key or move its birthday, so it rescans.
pub fn prepare(data_dir: &Path, node_rpc_url: &str, wallets: &[Wallet]) -> Result<AppConfig> {
    create_private_dir(data_dir)?;
    let fleet = data_dir.join("fleet");
    let keys = fleet.join("zec/wallets.d");
    let wanted = key_files(wallets);
    if read_key_files(&keys)? != wanted {
        if fleet.exists() {
            tracing::info!("viewing keys changed; rebuilding the zecd database");
            fs::remove_dir_all(&fleet).context("failed to delete the old zecd database")?;
        }
        create_private_dir(&keys)?;
        for (name, contents) in &wanted {
            write_private(&keys.join(name), contents)?;
        }
    }
    let conf = data_dir.join("zecd.toml");
    write_private(&conf, &settings(data_dir, node_rpc_url)?)?;
    AppConfig::resolve_overrides(&ConfigOverrides {
        conf: Some(conf),
        datadir: Some(data_dir.to_owned()),
        ..Default::default()
    })
    .context("zecd rejected its settings")
}

fn key_files(wallets: &[Wallet]) -> BTreeMap<String, String> {
    wallets
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let birthday = w.birthday.unwrap_or(0).max(EARLIEST_BIRTHDAY);
            (
                format!("{}.toml", zecd_name(i, w)),
                format!(
                    "ufvk = {}\nbirthday = {birthday}\n",
                    quoted(w.view_key.trim())
                ),
            )
        })
        .collect()
}

fn read_key_files(dir: &Path) -> Result<BTreeMap<String, String>> {
    if !dir.exists() {
        return Ok(BTreeMap::new());
    }
    fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Ok((name, fs::read_to_string(entry.path())?))
        })
        .collect()
}

fn settings(data_dir: &Path, node_rpc_url: &str) -> Result<String> {
    let url = Url::parse(node_rpc_url).context("NODE_RPC_URL is not a valid URL")?;
    if url.scheme() != "http" {
        bail!("NODE_RPC_URL must start with http://");
    }
    let host = url.host_str().context("NODE_RPC_URL has no host")?;
    let port = url.port_or_known_default().unwrap_or(80);
    let mut out = format!(
        "network = \"main\"\ndatadir = {}\n\n[backend]\nserver = {}\n\n\
         # cohort_depth keeps every key in one database, however far apart their birthdays are.\n\
         [fleet]\nenabled = true\ncohort_depth = 5000000\n",
        quoted(&data_dir.to_string_lossy()),
        quoted(&format!("zebra://{host}:{port}")),
    );
    if let Some(password) = url.password() {
        let decode = |s| percent_decode_str(s).decode_utf8().map(|s| quoted(&s));
        out.push_str(&format!(
            "\n[zebra]\nrpc_user = {}\nrpc_password = {}\n",
            decode(url.username())?,
            decode(password)?
        ));
    }
    Ok(out)
}

/// A JSON string is also a valid TOML string.
fn quoted(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("failed to create {}", dir.display()))
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(table: &str, birthday: u32) -> Wallet {
        Wallet {
            recipient_address: format!("addr-{table}"),
            view_key: format!("uview1{table}"),
            table: table.into(),
            birthday: Some(birthday),
        }
    }

    #[test]
    fn database_is_rebuilt_only_when_keys_change() {
        let dir = std::env::temp_dir().join(format!("zns-mempool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rpc = "http://127.0.0.1:4001";
        let mut wallets = vec![wallet("a", 3_260_000), wallet("b", 3_732_719)];

        let config = prepare(&dir, rpc, &wallets).unwrap();
        assert!(config.fleet.enabled);
        assert_eq!(config.fleet.cohort_depth, 5_000_000);
        assert_eq!(config.fleet.manifest_dir, dir.join("fleet/zec/wallets.d"));

        let database = dir.join("fleet/zec/shards/marker");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        fs::write(&database, "").unwrap();
        prepare(&dir, rpc, &wallets).unwrap();
        assert!(database.exists(), "a restart keeps the database");

        wallets[1].birthday = Some(3_700_000);
        prepare(&dir, rpc, &wallets).unwrap();
        assert!(!database.exists(), "a new birthday rebuilds it");

        wallets.pop();
        prepare(&dir, rpc, &wallets).unwrap();
        assert_eq!(read_key_files(&config.fleet.manifest_dir).unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn node_login_is_decoded_from_the_url() {
        let toml = settings(Path::new("/data"), "http://me:p%40ss%22@127.0.0.1:8232").unwrap();
        assert!(toml.contains(r#"server = "zebra://127.0.0.1:8232""#));
        assert!(toml.contains(r#"rpc_password = "p@ss\"""#));
        assert!(settings(Path::new("/data"), "https://example.com").is_err());
    }
}
