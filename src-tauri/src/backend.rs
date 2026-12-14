use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tauri::State;
use bitcoin::Psbt;
use zeroize::Zeroizing;

use crate::{
    model::TransferReview,
    transaction::{self, PreparedTransfer},
    rpc::RpcClient,
    security,
    wallet::{normalize_extended_pubkey, parse_account_descriptor},
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RpcRequest {
    method: String,
    #[serde(default = "empty_params")]
    params: Value,
    wallet_name: Option<String>,
}

fn empty_params() -> Value {
    Value::Array(Vec::new())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveConnectionSettings {
    rpc_url: String,
    username: String,
    password: String,
    auto_connect: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSettings {
    rpc_url: String,
    username: String,
    has_saved_password: bool,
    auto_connect: bool,
}

#[derive(Default, Clone)]
pub struct DesktopState(Arc<Mutex<Session>>);

#[derive(Default)]
struct Session {
    connection: Option<Connection>,
    transfer: Option<Transfer>,
    next_id: u64,
}

struct Connection {
    rpc: RpcClient,
    url: String,
    username: String,
    password: Zeroizing<String>,
}

struct Transfer {
    id: u64,
    prepared: PreparedTransfer,
    fingerprint: String,
    signed: Option<Psbt>,
}

#[derive(Serialize)]
pub struct PreparedReview {
    id: u64,
    #[serde(flatten)]
    review: TransferReview,
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(operation).await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn rpc(request: RpcRequest, state: State<'_, DesktopState>) -> Result<Value, String> {
    if matches!(request.method.as_str(), "sendrawtransaction" | "finalizepsbt" | "walletcreatefundedpsbt") {
        return Err("Use the verified transfer flow for this operation.".into());
    }
    if serde_json::to_vec(&request.params).map_or(true, |params| params.len() > 5_000_000) {
        return Err("The local node request is too large.".into());
    }
    let state = state.inner().clone();
    blocking(move || {
        let session = state.0.lock().map_err(|_| anyhow::anyhow!("Node session unavailable"))?;
        let client = session.connection.as_ref().ok_or_else(|| anyhow::anyhow!("Connect to Friotaíoch Core first."))?.rpc.clone();
        drop(session);
        client.call(&request.method, request.params, request.wallet_name.as_deref())
    }).await
}

#[tauri::command]
pub async fn connect_rpc(mut settings: SaveConnectionSettings, state: State<'_, DesktopState>) -> Result<bool, String> {
    let state = state.inner().clone();
    let mut password = Zeroizing::new(std::mem::take(&mut settings.password));
    blocking(move || {
        let mut session = state.0.lock().map_err(|_| anyhow::anyhow!("Node session unavailable"))?;
        session.transfer = None;
        let mut store = security::load_store()?;
        let url = settings.rpc_url.trim().to_owned();
        let username = settings.username.trim().to_owned();
        if password.is_empty() {
            if let Some(active) = &session.connection {
                if active.url == url && active.username == username {
                    password = active.password.clone();
                }
            }
            if password.is_empty() && store.settings.rpc_url == url && store.settings.rpc_username == username {
                password = Zeroizing::new(security::load_rpc_password().unwrap_or_default());
            }
        }
        session.connection = None;
        let client = RpcClient::new(&url, &username, &password)?;
        client.connect_and_verify()?;
        session.connection = Some(Connection { rpc: client, url: url.clone(), username: username.clone(), password });
        store.settings.rpc_url = url;
        store.settings.rpc_username = username;
        store.settings.auto_connect = settings.auto_connect;
        let preferences = (|| -> anyhow::Result<()> {
            let active = session.connection.as_ref().expect("connection established");
            if settings.auto_connect {
                security::save_rpc_password(&active.password)?;
            } else {
                security::remove_rpc_password()?;
            }
            security::save_store(&store)
        })();
        Ok(preferences.is_ok())
    }).await
}

#[tauri::command]
pub async fn set_auto_connect(enabled: bool, state: State<'_, DesktopState>) -> Result<(), String> {
    let state = state.inner().clone();
    blocking(move || {
        let session = state.0.lock().map_err(|_| anyhow::anyhow!("Node session unavailable"))?;
        let mut store = security::load_store()?;
        if enabled {
            let active = session.connection.as_ref().ok_or_else(|| anyhow::anyhow!("Connect first to save the node password."))?;
            security::save_rpc_password(&active.password)?;
            store.settings.rpc_url = active.url.clone();
            store.settings.rpc_username = active.username.clone();
        } else {
            security::remove_rpc_password()?;
        }
        store.settings.auto_connect = enabled;
        security::save_store(&store)
    }).await
}

#[tauri::command]
pub async fn derive_receive(descriptor: String, start: u32, count: u32) -> Result<Vec<String>, String> {
    blocking(move || crate::wallet::receive_addresses(&descriptor, start, count)).await
}

fn transfer_session(state: &DesktopState) -> anyhow::Result<std::sync::MutexGuard<'_, Session>> {
    state.0.lock().map_err(|_| anyhow::anyhow!("Transfer session unavailable"))
}

#[tauri::command]
pub async fn prepare_payment(
    descriptor: String, wallet_name: String, recipient: String, amount: String, fee_rate: f64,
    state: State<'_, DesktopState>,
) -> Result<PreparedReview, String> {
    let state = state.inner().clone();
    blocking(move || {
        let mut session = transfer_session(&state)?;
        session.transfer = None;
        let rpc = &session.connection.as_ref().ok_or_else(|| anyhow::anyhow!("Connect to Friotaíoch Core first."))?.rpc;
        let mut account = parse_account_descriptor(&descriptor)?;
        account.wallet_name = wallet_name;
        rpc.connect_and_verify()?;
        let info = rpc.call("getwalletinfo", json!([]), Some(&account.wallet_name))?;
        if info["private_keys_enabled"] != false {
            anyhow::bail!("The selected FRIO wallet does not have private keys disabled.");
        }
        let prepared = transaction::prepare_transfer(rpc, &account, &recipient, &amount, fee_rate)?;
        session.next_id = session.next_id.checked_add(1).ok_or_else(|| anyhow::anyhow!("Transfer session exhausted"))?;
        let id = session.next_id;
        let review = prepared.review.clone();
        session.transfer = Some(Transfer { id, prepared, fingerprint: account.fingerprint, signed: None });
        Ok(PreparedReview { id, review })
    }).await
}

#[tauri::command]
pub async fn verify_payment(id: u64, psbt: String, state: State<'_, DesktopState>) -> Result<(), String> {
    let state = state.inner().clone();
    blocking(move || {
        let mut session = transfer_session(&state)?;
        let transfer = session.transfer.as_mut().filter(|transfer| transfer.id == id)
            .ok_or_else(|| anyhow::anyhow!("The prepared transfer expired."))?;
        transfer.signed = None;
        transfer.signed = Some(transaction::verify_signed_psbt(&transfer.prepared.unsigned, &psbt, &transfer.fingerprint)?);
        Ok(())
    }).await
}

#[tauri::command]
pub async fn cancel_payment(id: u64, state: State<'_, DesktopState>) -> Result<(), String> {
    let state = state.inner().clone();
    blocking(move || {
        let mut session = transfer_session(&state)?;
        if session.transfer.as_ref().is_some_and(|transfer| transfer.id == id) {
            session.transfer = None;
        }
        Ok(())
    }).await
}

#[tauri::command]
pub async fn broadcast_payment(id: u64, state: State<'_, DesktopState>) -> Result<String, String> {
    let state = state.inner().clone();
    blocking(move || {
        let mut session = transfer_session(&state)?;
        let signed = session.transfer.as_ref().filter(|transfer| transfer.id == id)
            .and_then(|transfer| transfer.signed.as_ref())
            .ok_or_else(|| anyhow::anyhow!("No verified signature for this transfer."))?;
        let rpc = &session.connection.as_ref().ok_or_else(|| anyhow::anyhow!("The node connection expired."))?.rpc;
        rpc.connect_and_verify()?;
        let txid = transaction::finalize_and_broadcast(rpc, signed)?;
        session.transfer = None;
        Ok(txid)
    }).await
}

#[tauri::command]
pub async fn wallet_name_for_account(descriptor: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if descriptor.len() > 2_000 {
            return Err("The public account descriptor is too large.".to_owned());
        }
        parse_account_descriptor(&descriptor)
            .map(|account| account.wallet_name)
            .map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| format!("The account descriptor could not be processed: {error}"))?
}

#[tauri::command]
pub async fn normalize_account_key(key: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if key.len() > 120 {
            return Err("The extended public key is too large.".to_owned());
        }
        normalize_extended_pubkey(&key).map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| format!("The public key could not be processed: {error}"))?
}

#[tauri::command]
pub async fn load_connection_settings() -> Result<ConnectionSettings, String> {
    blocking(|| {
        let store = security::load_store()?;
        let has_saved_password = security::load_rpc_password().is_some();
        Ok(ConnectionSettings {
            rpc_url: store.settings.rpc_url,
            username: store.settings.rpc_username,
            auto_connect: store.settings.auto_connect && has_saved_password,
            has_saved_password,
        })
    }).await
}

#[tauri::command]
pub async fn open_external(url: String) -> Result<(), String> {
    let allowed = url == "https://www.friotaioch.com/"
        || url == "https://support.airgap.it/"
        || url
            .strip_prefix("https://explorer.friotaioch.com/tx/")
            .is_some_and(|txid| {
                txid.len() == 64 && txid.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
    if !allowed {
        return Err("This external link is not on the wallet's trusted list.".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        open::that(url).map_err(|error| format!("Could not open the trusted link: {error}"))
    })
    .await
    .map_err(|error| format!("The trusted link could not be opened: {error}"))?
}
