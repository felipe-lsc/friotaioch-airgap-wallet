use anyhow::{Context, Result, anyhow};
use directories::ProjectDirs;
use keyring::Entry;
use std::{fs, path::PathBuf};

use crate::model::WalletStore;

const RPC_SECRET_SERVICE: &str = "com.friotaioch.airgap-wallet.rpc";
const RPC_SECRET_ACCOUNT: &str = "local-frio-node";

fn data_file() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("com", "Friotaioch", "AirGapWallet")
        .ok_or_else(|| anyhow!("Could not find a safe per-user application data directory."))?;
    fs::create_dir_all(dirs.config_dir())
        .context("Could not create the wallet settings directory")?;
    Ok(dirs.config_dir().join("wallet-store.json"))
}

pub fn load_store() -> Result<WalletStore> {
    let path = data_file()?;
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Saved wallet settings are unreadable"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WalletStore::default()),
        Err(error) => Err(error).context("Could not read wallet settings"),
    }
}

pub fn save_store(store: &WalletStore) -> Result<()> {
    let path = data_file()?;
    let bytes = serde_json::to_vec_pretty(store)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, bytes).context("Could not write wallet settings")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&temp, &path).context("Could not save wallet settings")
}

pub fn load_rpc_password() -> Option<String> {
    Entry::new(RPC_SECRET_SERVICE, RPC_SECRET_ACCOUNT)
        .ok()?
        .get_password()
        .ok()
}

pub fn save_rpc_password(password: &str) -> Result<()> {
    Entry::new(RPC_SECRET_SERVICE, RPC_SECRET_ACCOUNT)
        .context("The operating system credential store is unavailable")?
        .set_password(password)
        .context("Could not store the node password in the operating system credential store")
}

pub fn remove_rpc_password() -> Result<()> {
    let entry = Entry::new(RPC_SECRET_SERVICE, RPC_SECRET_ACCOUNT)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("Could not remove the saved node password"),
    }
}
