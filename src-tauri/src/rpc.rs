use anyhow::{Context, Result, anyhow, bail};
use reqwest::blocking::{Client, Response};
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use std::{
    io::Read,
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::model::{GENESIS_HASH, WALLET_PREFIX};

const GLOBAL_METHODS: &[&str] = &[
    "getblockchaininfo",
    "getblockhash",
    "getblock",
    "getnetworkinfo",
    "deriveaddresses",
    "listwallets",
    "listwalletdir",
    "loadwallet",
    "createwallet",
    "getdescriptorinfo",
    "validateaddress",
    "decodepsbt",
    "decoderawtransaction",
    "decodescript",
    "getrawtransaction",
    "finalizepsbt",
    "sendrawtransaction",
];
const WALLET_METHODS: &[&str] = &[
    "getwalletinfo",
    "getbalance",
    "getbalances",
    "gettransaction",
    "listtransactions",
    "listunspent",
    "importdescriptors",
    "listdescriptors",
    "walletcreatefundedpsbt",
];
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct RpcClient {
    client: Client,
    base_url: Url,
    username: String,
    password: Zeroizing<String>,
}

impl RpcClient {
    pub fn new(url: &str, username: &str, password: &str) -> Result<Self> {
        let base_url = validate_local_url(url)?;
        if username.trim().is_empty()
            || username.len() > 256
            || password.is_empty()
            || password.len() > 4096
        {
            bail!("Enter valid local node RPC credentials.");
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .context("Could not initialize the local node connection")?;
        Ok(Self {
            client,
            base_url,
            username: username.trim().to_owned(),
            password: Zeroizing::new(password.to_owned()),
        })
    }

    pub fn call(&self, method: &str, params: Value, wallet: Option<&str>) -> Result<Value> {
        if !GLOBAL_METHODS.contains(&method) && !WALLET_METHODS.contains(&method) {
            bail!("This node RPC method is not enabled by the desktop wallet.");
        }
        if !params.is_array() || params.as_array().is_some_and(|p| p.len() > 100) {
            bail!("The local node request parameters are invalid.");
        }
        if WALLET_METHODS.contains(&method) {
            let name = wallet.ok_or_else(|| anyhow!("Select a watch-only wallet first."))?;
            if !valid_wallet_name(name) {
                bail!("Unexpected watch-only wallet name.");
            }
        }
        validate_method_params(method, &params)?;
        let mut endpoint = self.base_url.clone();
        if WALLET_METHODS.contains(&method) {
            let name = wallet.expect("wallet-required methods checked");
            endpoint.set_path(&format!("/wallet/{name}"));
        }
        let timeout = if method == "importdescriptors" {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(60)
        };
        let response = self.client
            .post(endpoint)
            .basic_auth(&self.username, Some(self.password.as_str()))
            .header(CONTENT_TYPE, "application/json")
            .timeout(timeout)
            .json(&json!({ "jsonrpc": "1.0", "id": "frio-rust-wallet", "method": method, "params": params }))
            .send()
            .context("Could not reach Friotaíoch Core. Check that it is running and RPC is enabled.")?;
        parse_response(response)
    }

    pub fn connect_and_verify(&self) -> Result<Value> {
        let genesis = self.call("getblockhash", json!([0]), None)?;
        if genesis.as_str().unwrap_or_default().to_ascii_lowercase() != GENESIS_HASH {
            bail!("This node is not Friotaíoch mainnet. No account data was imported.");
        }
        let chain = self.call("getblockchaininfo", json!([]), None)?;
        if chain.get("chain").and_then(Value::as_str) != Some("main") {
            bail!("The node is on a non-mainnet chain. Switch it to FRIO mainnet first.");
        }
        Ok(chain)
    }

    pub fn ensure_wallet(&self, name: &str) -> Result<()> {
        if !valid_wallet_name(name) {
            bail!("Unexpected watch-only wallet name.");
        }
        let loaded = self.call("listwallets", json!([]), None)?;
        let loaded = loaded
            .as_array()
            .ok_or_else(|| anyhow!("The node returned an invalid loaded-wallet list"))?;
        if loaded.iter().any(|w| w.as_str() == Some(name)) {
            self.check_private_keys_disabled(name)?;
            return Ok(());
        }
        let existing = self.call("listwalletdir", json!([]), None)?;
        let exists = existing
            .get("wallets")
            .and_then(Value::as_array)
            .is_some_and(|wallets| {
                wallets.iter().any(|w| {
                    w.as_str() == Some(name) || w.get("name").and_then(Value::as_str) == Some(name)
                })
            });
        if exists {
            let _ = self.call("loadwallet", json!([name]), None)?;
        } else {
            // disable_private_keys=true, blank=true, no passphrase, no avoid_reuse, descriptors=true.
            self.call(
                "createwallet",
                json!([name, true, true, "", false, true]),
                None,
            )?;
        }
        self.check_private_keys_disabled(name)
    }

    fn check_private_keys_disabled(&self, name: &str) -> Result<()> {
        let info = self.call("getwalletinfo", json!([]), Some(name))?;
        if info.get("private_keys_enabled").and_then(Value::as_bool) != Some(false) {
            bail!(
                "The selected node wallet has private keys enabled. This app requires a dedicated watch-only wallet."
            );
        }
        Ok(())
    }

    pub fn import_account_descriptors(
        &self,
        wallet: &str,
        external: &str,
        internal: &str,
    ) -> Result<()> {
        self.ensure_wallet(wallet)?;
        let wallet_info = self.call("getwalletinfo", json!([]), Some(wallet))?;
        if wallet_info
            .get("private_keys_enabled")
            .and_then(Value::as_bool)
            != Some(false)
        {
            bail!(
                "The node wallet is not descriptor-only. Refusing to import this public account."
            );
        }
        let existing = self.call("listdescriptors", json!([false]), Some(wallet))?;
        let rows = existing
            .get("descriptors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut imports = Vec::new();
        for (desc, is_internal) in [(external, false), (internal, true)] {
            let info = self.call("getdescriptorinfo", json!([desc]), None)?;
            let checksummed = info
                .get("descriptor")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow!("The node did not return a checksummed public descriptor")
                })?;
            let match_row = rows.iter().find(|row| {
                row.get("internal").and_then(Value::as_bool) == Some(is_internal)
                    && descriptor_identity(row.get("desc").and_then(Value::as_str).unwrap_or(""))
                        == descriptor_identity(checksummed)
            });
            let old_range = match_row
                .and_then(|r| r.get("range"))
                .and_then(Value::as_array);
            let start = old_range
                .and_then(|r| r.first())
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(0);
            let end = old_range
                .and_then(|r| r.get(1))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .max(999);
            let active = match_row
                .and_then(|r| r.get("active"))
                .and_then(Value::as_bool)
                == Some(true);
            if active && end >= 999 {
                continue;
            }
            imports.push(json!({"desc":checksummed,"timestamp":0,"active":true,"internal":is_internal,"range":[start,end]}));
        }
        if !imports.is_empty() {
            let result = self.call("importdescriptors", json!([imports]), Some(wallet))?;
            let rows = result
                .as_array()
                .ok_or_else(|| anyhow!("The node returned an invalid descriptor import result"))?;
            if let Some(error) = rows
                .iter()
                .find(|r| r.get("success").and_then(Value::as_bool) != Some(true))
            {
                bail!(
                    "{}",
                    error
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("The node could not import the BIP84 public account.")
                );
            }
        }
        Ok(())
    }
}

fn validate_local_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).context("Enter a valid local RPC URL")?;
    let loopback_host = match url.host() {
        Some(Host::Ipv4(host)) => host == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(host)) => host == Ipv6Addr::LOCALHOST,
        _ => false,
    };
    if url.scheme() != "http"
        || !loopback_host
        || url.port() != Some(51777)
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!(
            "For safety, this app only connects to the local Friotaíoch node at 127.0.0.1:51777."
        );
    }
    Ok(url)
}

fn valid_wallet_name(name: &str) -> bool {
    if name == WALLET_PREFIX {
        return true;
    }
    name.strip_prefix(&format!("{WALLET_PREFIX}-"))
        .is_some_and(|suffix| suffix.len() == 16 && suffix.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn descriptor_identity(value: &str) -> String {
    value
        .split('#')
        .next()
        .unwrap_or(value)
        .replace("84h", "84'")
        .replace("0h", "0'")
}

fn validate_method_params(method: &str, params: &Value) -> Result<()> {
    let p = params.as_array().expect("array checked");
    match method {
        "createwallet"
            if p.len() != 6
                || p[1] != true
                || p[2] != true
                || p[3] != ""
                || p[4] != false
                || p[5] != true
                || !p[0].as_str().is_some_and(valid_wallet_name) =>
        {
            bail!(
                "Only a blank, descriptor-based wallet with private keys disabled can be created."
            )
        }
        "loadwallet" if p.len() != 1 || !p[0].as_str().is_some_and(valid_wallet_name) => {
            bail!("Only the named watch-only wallet may be loaded.")
        }
        "getblockhash" if p.len() != 1 || p[0] != 0 => {
            bail!("Only the genesis block hash may be checked.")
        }
        "decodepsbt" if p.len() != 1 || !p[0].as_str().is_some_and(|s| s.len() <= 2_000_000) => {
            bail!("Only one bounded PSBT can be inspected at a time.")
        }
        "gettransaction"
            if ![2, 3].contains(&p.len())
                || !p[0].as_str().is_some_and(valid_txid)
                || !p[1].is_boolean()
                || p.get(2).is_some_and(|value| !value.is_boolean()) =>
        {
            bail!("Only valid transaction IDs may be inspected in the selected watch-only wallet.")
        }
        "getrawtransaction"
            if p.len() != 2 || !p[0].as_str().is_some_and(valid_txid) || p[1] != true =>
        {
            bail!("Only bounded verbose transaction lookups are enabled.")
        }
        "getblock" if p.len() != 2 || !p[0].as_str().is_some_and(valid_txid) || p[1] != 3 => {
            bail!("Only verbose block transaction details are enabled for address inspection.")
        }
        "decoderawtransaction"
            if p.len() != 1
                || !p[0].as_str().is_some_and(|hex| {
                    !hex.is_empty()
                        && hex.len() <= 2_000_000
                        && hex.len() % 2 == 0
                        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                }) =>
        {
            bail!("Only a bounded raw transaction can be decoded.")
        }
        "finalizepsbt" if p.len() != 2 || p[0].as_str().is_none() || p[1] != true => {
            bail!("Only the explicit signed-transaction finalization flow is enabled.")
        }
        "sendrawtransaction"
            if p.len() != 1
                || !p[0].as_str().is_some_and(|s| {
                    s.len() <= 2_000_000
                        && s.len() % 2 == 0
                        && s.bytes().all(|c| c.is_ascii_hexdigit())
                }) =>
        {
            bail!("The finalized transaction payload is invalid.")
        }
        "importdescriptors" => validate_import_params(p)?,
        "walletcreatefundedpsbt" => validate_funded_psbt_params(p)?,
        _ => {}
    }
    Ok(())
}

fn validate_import_params(params: &[Value]) -> Result<()> {
    if params.len() != 1 || !params[0].is_array() || params[0].as_array().unwrap().len() > 2 {
        bail!("Only the paired public BIP84 descriptors may be imported.");
    }
    for item in params[0].as_array().unwrap() {
        let desc = item.get("desc").and_then(Value::as_str).unwrap_or_default();
        let internal = item.get("internal").and_then(Value::as_bool);
        let range = item.get("range").and_then(Value::as_array);
        let parsed = crate::wallet::parse_account_descriptor(desc);
        let valid_branch = parsed.as_ref().is_ok_and(|account| {
            let identity = descriptor_identity(desc);
            if internal == Some(false) {
                identity == descriptor_identity(&account.external)
            } else if internal == Some(true) {
                identity == descriptor_identity(&account.internal)
            } else {
                false
            }
        });
        if !valid_branch
            || item.get("timestamp").and_then(Value::as_i64) != Some(0)
            || item.get("active").and_then(Value::as_bool) != Some(true)
            || internal.is_none()
            || range.is_none_or(|r| {
                r.len() != 2 || r[0] != 0 || r[1].as_u64().is_none_or(|n| n > 1_000_000)
            })
        {
            bail!("The public BIP84 descriptor import request is invalid.");
        }
    }
    Ok(())
}

fn validate_funded_psbt_params(params: &[Value]) -> Result<()> {
    if ![5, 7].contains(&params.len())
        || !params[0].is_array()
        || !params[1].is_object()
        || params[1].as_object().is_some_and(|o| o.len() != 1)
        || params[2] != 0
        || !params[3].is_object()
        || params[4] != true
    {
        bail!("Only the watch-only wallet transfer PSBT request format is enabled.");
    }
    if (params.len() == 7 && (params[5] != 2 || params[6] != 0))
        || params[0]
            .as_array()
            .is_some_and(|inputs| inputs.len() > 1_000)
        || params[2] != 0
        || params[4] != true
    {
        bail!("The transfer request has unsupported transaction settings.");
    }
    let inputs = params[0].as_array().unwrap();
    let mut unique_inputs = std::collections::HashSet::new();
    for input in inputs {
        let txid = input
            .get("txid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let vout = input.get("vout").and_then(Value::as_u64);
        if input.as_object().is_none_or(|o| {
            o.keys()
                .any(|k| !["txid", "vout", "sequence"].contains(&k.as_str()))
        }) || txid.len() != 64
            || !txid.bytes().all(|b| b.is_ascii_hexdigit())
            || vout.is_none()
            || input
                .get("sequence")
                .is_some_and(|s| s.as_u64().is_none_or(|v| v > u32::MAX as u64))
            || !unique_inputs.insert((txid.to_ascii_lowercase(), vout.unwrap_or_default()))
        {
            bail!("The selected transaction input list is invalid.");
        }
    }
    let output = params[1]
        .as_object()
        .and_then(|outputs| outputs.iter().next());
    let Some((address, amount)) = output else {
        bail!("The transfer must contain one recipient output.");
    };
    let amount = amount.as_f64();
    if !address.starts_with("frio1")
        || address.len() > 90
        || amount.is_none_or(|value| {
            !value.is_finite()
                || value <= 0.0
                || ((value * 100_000_000.0) - (value * 100_000_000.0).round()).abs() > 0.0001
        })
    {
        bail!("The recipient output is invalid.");
    }
    let options = &params[3];
    let allowed = [
        "includeWatching",
        "add_inputs",
        "changePosition",
        "fee_rate",
        "feeRate",
        "changeAddress",
    ];
    if options
        .as_object()
        .is_some_and(|o| o.keys().any(|key| !allowed.contains(&key.as_str())))
        || options.get("fee_rate").is_some() && options.get("feeRate").is_some()
    {
        bail!("The transfer options contain an unsupported setting.");
    }
    let fee_ok = options
        .get("fee_rate")
        .and_then(Value::as_f64)
        .is_some_and(|fee| (0.1..=1000.0).contains(&fee))
        || options
            .get("feeRate")
            .and_then(Value::as_f64)
            .is_some_and(|fee| (0.000001..=0.01).contains(&fee));
    if options.get("includeWatching").and_then(Value::as_bool) != Some(true)
        || options.get("changePosition").and_then(Value::as_u64) != Some(1)
        || options.get("add_inputs").and_then(Value::as_bool).is_none()
        || !fee_ok
        || options.get("changeAddress").is_some_and(|v| {
            !v.as_str()
                .is_some_and(|s| s.starts_with("frio1q") && s.len() <= 90)
        })
    {
        bail!("The fee and change options are invalid.");
    }
    Ok(())
}

fn parse_response(response: Response) -> Result<Value> {
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("RPC login failed. Check the username and password in Friotaíoch Core.");
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES)
    {
        bail!("The node response exceeded the safety size limit.");
    }
    let status = response.status();
    let mut body = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut body)
        .context("The node response could not be read")?;
    if body.len() as u64 > MAX_RESPONSE_BYTES {
        bail!("The node response exceeded the safety size limit.");
    }
    let packet: Value =
        serde_json::from_slice(&body).context("The node returned an unreadable response")?;
    if let Some(error) = packet.get("error").filter(|v| !v.is_null()) {
        bail!(
            "{}",
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Friotaíoch Core returned an RPC error.")
        );
    }
    if !status.is_success() {
        bail!("The node returned HTTP {status}.");
    }
    packet
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("The node response did not contain a result"))
}

fn valid_txid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
