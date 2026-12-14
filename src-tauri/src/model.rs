use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "Friotaíoch AirGap Wallet";
pub const WALLET_PREFIX: &str = "FRIO-AirGap-Watch";
pub const GENESIS_HASH: &str = "00000000908e647ce8296582a2d24023ef96a5e7d2320a5815b603463993676d";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub fingerprint: String,
    pub external: String,
    pub internal: String,
    pub wallet_name: String,
    pub label: String,
    pub receive_index: u32,
}

impl Account {
    pub fn display_name(&self) -> String {
        if self.label.trim().is_empty() {
            format!("AirGap · {}", self.fingerprint.to_uppercase())
        } else {
            self.label.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub rpc_url: String,
    pub rpc_username: String,
    pub auto_connect: bool,
    pub fee_rate: f64,
    pub qr_size: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rpc_url: "http://127.0.0.1:51777".into(),
            rpc_username: String::new(),
            auto_connect: true,
            fee_rate: 1.0,
            qr_size: 360,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WalletStore {
    pub accounts: Vec<Account>,
    pub selected_wallet: Option<String>,
    pub settings: Settings,
}

#[derive(Clone, Debug, Default)]
pub struct Activity {
    pub txid: String,
    pub address: String,
    pub amount: f64,
    pub confirmations: i64,
    pub timestamp: i64,
    pub category: String,
}

#[derive(Clone, Debug, Default)]
pub struct ActivityDetails {
    pub counterparty_addresses: Vec<String>,
    pub explanation: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferReview {
    pub psbt_base64: String,
    pub recipient: String,
    pub amount_sats: u64,
    pub fee_sats: u64,
    pub fee_rate: f64,
    pub outputs: Vec<(String, u64)>,
    pub total_input_sats: u64,
    pub source_details: Vec<(String, u64, String)>,
    pub change_path: Option<String>,
    pub change_address: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Overview,
    Activity,
    Receive,
    Send,
    Settings,
}
