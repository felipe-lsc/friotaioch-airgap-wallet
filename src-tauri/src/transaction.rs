use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bitcoin::bip32::{DerivationPath, Fingerprint, Xpub};
use bitcoin::hashes::Hash;
use bitcoin::psbt::{Input as PsbtInput, PsbtSighashType};
use bitcoin::secp256k1::{Message, Secp256k1};
use bitcoin::sighash::EcdsaSighashType;
use bitcoin::{Psbt, PublicKey, ScriptBuf};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::str::FromStr;

use crate::{
    model::{Account, TransferReview},
    rpc::RpcClient,
    wallet::{address_witness_script, bitcoin_to_frio},
};

const MAX_PSBT_BYTES: usize = 2_000_000;

#[derive(Clone, Debug)]
pub struct PreparedTransfer {
    pub review: TransferReview,
    pub unsigned: Psbt,
}

pub fn decode_psbt_base64(value: &str) -> Result<Psbt> {
    if value.len() < 8 || value.len() > (MAX_PSBT_BYTES * 4 / 3 + 8) || value.len() % 4 != 0 {
        bail!("The PSBT payload is invalid or too large.");
    }
    let bytes = STANDARD
        .decode(value)
        .context("The PSBT was not valid base64")?;
    if bytes.len() < 6 || bytes.len() > MAX_PSBT_BYTES || &bytes[..5] != b"psbt\xff" {
        bail!("The node did not provide a valid PSBT.");
    }
    Psbt::deserialize(&bytes).context("The PSBT could not be parsed safely")
}

pub fn encode_psbt(psbt: &Psbt) -> String {
    STANDARD.encode(psbt.serialize())
}

pub fn prepare_transfer(
    rpc: &RpcClient,
    account: &Account,
    entered_address: &str,
    amount_text: &str,
    fee_rate: f64,
) -> Result<PreparedTransfer> {
    if !fee_rate.is_finite() || !(0.1..=1000.0).contains(&fee_rate) {
        bail!("Set a manual network fee between 0.1 and 1000 sat/vB.");
    }
    let amount_sats = parse_coin_amount(amount_text)?;
    if amount_sats == 0 {
        bail!("Enter an amount greater than zero.");
    }
    let recipient = if entered_address.to_ascii_lowercase().starts_with("bc1") {
        bitcoin_to_frio(entered_address)?
    } else {
        entered_address.to_ascii_lowercase()
    };
    let requested_script = address_witness_script(&recipient, "frio")?;
    if requested_script.len() != 22 && requested_script.len() != 34 {
        bail!("Only native SegWit and Taproot destinations are supported.");
    }
    let validated = rpc.call("validateaddress", json!([recipient]), None)?;
    if validated.get("isvalid").and_then(Value::as_bool) != Some(true) {
        bail!("The recipient address is not valid on the FRIO network.");
    }
    let expected_script = validated
        .get("scriptPubKey")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("The node did not return the recipient output script."))?
        .to_ascii_lowercase();
    if hex::encode(&requested_script) != expected_script {
        bail!(
            "The converted destination does not match the script returned by the FRIO node. No signing QR was created."
        );
    }
    let amount_coin = amount_sats as f64 / 100_000_000.0;
    let mut payment = serde_json::Map::new();
    payment.insert(recipient.clone(), json!(amount_coin));
    let outputs = Value::Object(payment.clone());
    let selected = funded_psbt(
        rpc,
        account,
        json!([]),
        outputs.clone(),
        json!({"includeWatching":true,"add_inputs":true,"changePosition":1,"fee_rate":fee_rate}),
        true,
    )?;
    let selected_psbt = decode_psbt_base64(
        selected
            .get("psbt")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    if selected_psbt.version != 0 {
        bail!(
            "The node returned PSBT v{}; AirGap compatibility here requires classic PSBT v0.",
            selected_psbt.version
        );
    }
    if selected_psbt.unsigned_tx.input.is_empty() {
        bail!("The node selected no transaction inputs.");
    }
    let mut selected_psbt = selected_psbt;
    authenticate_prevouts(rpc, account, &mut selected_psbt)?;
    validate_derivations(&mut selected_psbt, account)?;
    let mut selected_inputs = Vec::new();
    let mut seen = HashSet::new();
    for (input, map) in selected_psbt.unsigned_tx.input.iter().zip(&selected_psbt.inputs) {
        let outpoint = input.previous_output;
        if !seen.insert(outpoint) {
            bail!("The node selected a duplicate input.");
        }
        let utxo = funding_utxo(map, outpoint.txid, outpoint.vout as usize)?;
        let address = crate::wallet::p2wpkh_address(utxo.script_pubkey.as_bytes())?;
        selected_inputs.push((outpoint, input.sequence, address, utxo.clone()));
    }
    let change_address = selected_inputs[0].2.clone();
    let change_script_hex = hex::encode(selected_inputs[0].3.script_pubkey.as_bytes());
    let inputs: Vec<Value> = selected_inputs.iter().map(|(outpoint, sequence, _, _)| json!({
        "txid":outpoint.txid.to_string(),"vout":outpoint.vout,"sequence":sequence.to_consensus_u32()
    })).collect();
    let rebuilt = funded_psbt(
        rpc,
        account,
        json!(inputs),
        outputs,
        json!({
            "includeWatching":true,"add_inputs":false,"changeAddress":change_address,
            "changePosition":1,"fee_rate":fee_rate
        }),
        false,
    )?;
    let mut psbt = decode_psbt_base64(
        rebuilt
            .get("psbt")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    if psbt.version != 0 {
        bail!(
            "The node returned PSBT v{}; no signing QR was created.",
            psbt.version
        );
    }
    if psbt.unsigned_tx.input.len() != selected_inputs.len()
        || psbt
            .unsigned_tx
            .input
            .iter()
            .zip(&selected_inputs)
            .any(|(a, b)| a.previous_output != b.0)
    {
        bail!("The rebuilt PSBT changed the selected inputs. No signing QR was created.");
    }
    // AirGap's classic Bitcoin signer handles explicit SIGHASH_ALL reliably.
    for input in &mut psbt.inputs {
        match input.sighash_type {
            Some(kind) if kind.to_string() != "SIGHASH_ALL" => {
                bail!("The node requested a non-default input sighash. No signing QR was created.")
            }
            Some(_) => {}
            None => input.sighash_type = Some(PsbtSighashType::from(EcdsaSighashType::All)),
        }
    }
    for (index, ((map, original), (outpoint, _, _, expected))) in psbt.inputs.iter_mut()
        .zip(&selected_psbt.inputs).zip(&selected_inputs).enumerate()
    {
        if map.non_witness_utxo.is_none() {
            map.non_witness_utxo = original.non_witness_utxo.clone();
        }
        if funding_utxo(map, outpoint.txid, outpoint.vout as usize)? != expected {
            bail!("The rebuilt PSBT changed the previous output for input #{index}.");
        }
    }
    validate_derivations(&mut psbt, account)?;
    if psbt.inputs.iter().any(|input| {
        !input.partial_sigs.is_empty() || input.final_script_sig.is_some()
            || input.final_script_witness.is_some() || input.redeem_script.is_some()
            || input.witness_script.is_some()
    }) {
        bail!("The node returned pre-signed inputs or unexpected input scripts.");
    }
    let outputs = inspect_outputs(&psbt)?;
    let recipient_script_hex = hex::encode(requested_script);
    if outputs[0] != (recipient_script_hex.clone(), amount_sats) {
        bail!("The first output does not match the requested destination and amount.");
    }
    if outputs.get(1).is_some_and(|(script, value)| {
        script != &change_script_hex || *value == 0
            || (script == &recipient_script_hex && *value == amount_sats)
    }) {
        bail!("The second output is not unambiguous change to the verified first input.");
    }
    let sum = |values: &[u64]| -> Result<u64> {
        values.iter().try_fold(0u64, |total, value| {
            total.checked_add(*value).ok_or_else(|| anyhow!("Transaction value overflow"))
        })
    };
    let total_in = sum(&selected_inputs.iter().map(|input| input.3.value.to_sat()).collect::<Vec<_>>())?;
    let total_out = sum(&outputs.iter().map(|output| output.1).collect::<Vec<_>>())?;
    let fee_sats = total_in
        .checked_sub(total_out)
        .ok_or_else(|| anyhow!("The transaction outputs exceed the inspected inputs"))?;
    if fee_sats == 0 || fee_sats > total_in / 10 || fee_sats > max_review_fee(&psbt, fee_rate) {
        bail!(
            "The calculated transaction fee exceeds the limit for the requested rate or this input amount."
        );
    }
    let observed_fee = rebuilt
        .get("fee")
        .and_then(Value::as_f64)
        .map(|v| (v * 100_000_000.0).round() as u64);
    if observed_fee.is_some_and(|fee| fee != fee_sats) {
        bail!("The node's reported fee did not match the PSBT input and output amounts.");
    }
    let review_outputs = psbt
        .unsigned_tx
        .output
        .iter()
        .enumerate()
        .map(|(index, out)| {
            let address = if index == 0 { recipient.clone() } else { change_address.clone() };
            (address, out.value.to_sat())
        })
        .collect();
    let source_paths: Vec<String> = psbt.inputs.iter().map(|input| {
        input.bip32_derivation.values().next()
            .map(|(_, path)| format!("m/{path}"))
            .ok_or_else(|| anyhow!("The verified input path is missing"))
    }).collect::<Result<_>>()?;
    let change_path = if outputs.len() == 2 {
        let expected = psbt.inputs[0].bip32_derivation.clone();
        psbt.outputs[1].bip32_derivation = expected;
        Some(source_paths[0].clone())
    } else {
        None
    };
    psbt.outputs[0].bip32_derivation.clear();
    let review = TransferReview {
        psbt_base64: encode_psbt(&psbt),
        recipient,
        amount_sats,
        fee_sats,
        fee_rate,
        outputs: review_outputs,
        total_input_sats: total_in,
        source_details: selected_inputs
            .iter()
            .zip(source_paths)
            .map(|(input, path)| (input.2.clone(), input.3.value.to_sat(), path))

            .collect(),
        change_address: (outputs.len() == 2).then_some(change_address),
        change_path,
    };
    Ok(PreparedTransfer {
        review,
        unsigned: psbt,
    })
}

fn max_review_fee(psbt: &Psbt, fee_rate: f64) -> u64 {
    let mut estimated = psbt.unsigned_tx.clone();
    for input in &mut estimated.input {
        // Upper-bound a DER SIGHASH_ALL signature and a compressed public key.
        input.witness = bitcoin::Witness::from_slice(&[vec![0u8; 73], vec![0u8; 33]]);
    }
    // Allow a satoshi for rounding by Core.
    (estimated.vsize() as f64 * fee_rate).ceil() as u64 + 1
}

fn funded_psbt(
    rpc: &RpcClient,
    account: &Account,
    inputs: Value,
    outputs: Value,
    options: Value,
    add_inputs: bool,
) -> Result<Value> {
    let options = if options.get("add_inputs").and_then(Value::as_bool) == Some(add_inputs) {
        options
    } else {
        let mut v = options;
        v["add_inputs"] = json!(add_inputs);
        v
    };
    let mut fee_options = options;
    let mut include_version = true;
    let mut use_legacy_fee_name = false;
    for _ in 0..4 {
        let mut params = json!([
            inputs.clone(),
            outputs.clone(),
            0,
            fee_options.clone(),
            true
        ]);
        if include_version {
            params
                .as_array_mut()
                .expect("constructed as JSON array")
                .extend([json!(2), json!(0)]);
        }
        match rpc.call("walletcreatefundedpsbt", params, Some(&account.wallet_name)) {
            Ok(result) => return Ok(result),
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                if !use_legacy_fee_name && unknown_fee_rate_error(&message) {
                    let fee = fee_options
                        .get("fee_rate")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| anyhow!("Manual fee rate is missing"))?;
                    let opts = fee_options
                        .as_object_mut()
                        .ok_or_else(|| anyhow!("Manual fee settings are invalid"))?;
                    opts.remove("fee_rate");
                    opts.insert("feeRate".into(), json!(fee / 100_000.0));
                    use_legacy_fee_name = true;
                    continue;
                }
                if message.contains("dust") || message.contains("amount too small")
                    || message.contains("amount is too small")
                {
                    bail!("Friotaíoch Core rejected the output as too small. The wallet supports one-satoshi precision, but the node can enforce a higher minimum for this address type. Node response: {error}");
                }
                if include_version && parameter_count_error(&message) {
                    include_version = false;
                    continue;
                }
                return Err(error);
            }
        }
    }
    bail!("The node did not accept the manual fee settings for this transfer.")
}

fn unknown_fee_rate_error(message: &str) -> bool {
    message.contains("fee_rate")
        && [
            "unknown",
            "unrecognized",
            "unexpected",
            "not recognized",
            "invalid parameter",
            "unsupported",
        ]
        .iter()
        .any(|needle| message.contains(needle))
}

fn parameter_count_error(message: &str) -> bool {
    [
        "too many",
        "wrong number",
        "expected",
        "arguments expected",
        "parameters expected",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn validate_derivations(psbt: &mut Psbt, account: &Account) -> Result<()> {
    if psbt.inputs.is_empty() || psbt.inputs.len() != psbt.unsigned_tx.input.len() {
        bail!("The PSBT input metadata does not match its transaction.");
    }
    let expected_fp = account.fingerprint.to_ascii_lowercase();
    let expected_fingerprint =
        Fingerprint::from_str(&expected_fp).context("The paired account fingerprint is invalid")?;
    let xpub = account_xpub(account)?;
    let secp = Secp256k1::verification_only();
    for (index, input) in psbt.inputs.iter_mut().enumerate() {
        let txin = &psbt.unsigned_tx.input[index];
        let candidates: Vec<_> = input
            .bip32_derivation
            .iter()
            .filter(|(_, (_, path))| {
                let path = format!("m/{path}");
                path.starts_with("m/84'/0'/0'/0/") || path.starts_with("m/84'/0'/0'/1/")
            })
            .collect();
        if candidates.is_empty() {
            bail!(
                "Input #{index} has no BIP84 account derivation metadata. No signing QR was created."
            );
        }
        let candidate_count = candidates.len();
        let mut paired_matches = Vec::new();
        for (public_key, (_, path)) in candidates {
            let path = format!("m/{path}");
            let relative = path
                .strip_prefix("m/84'/0'/0'/")
                .ok_or_else(|| anyhow!("Input #{index} has an unexpected BIP84 key path"))?;
            let relative_path = DerivationPath::from_str(&format!("m/{relative}"))
                .context("The PSBT has an invalid BIP84 child path")?;
            if relative_path.len() != 2 {
                continue;
            }
            let branch = u32::from(relative_path[0]);
            let child_index = u32::from(relative_path[1]);
            if branch > 1 || child_index >= 1_000_000 {
                continue;
            }
            let derived = xpub
                .derive_pub(&secp, &relative_path)
                .context("Could not derive the paired BIP84 input public key")?;
            if public_key == &derived.public_key {
                paired_matches.push((public_key, path));
            }
        }
        if paired_matches.len() != 1 {
            bail!(
                "Input #{index} has {} public keys matching the paired BIP84 account among {candidate_count} BIP84 derivation entries; exactly one is required. No signing QR was created.",
                paired_matches.len()
            );
        }
        let public_key = *paired_matches[0].0;
        let path = paired_matches[0].1.clone();
        drop(paired_matches);
        let relative = path
            .strip_prefix("m/84'/0'/0'/")
            .ok_or_else(|| anyhow!("Input #{index} has an unexpected BIP84 key path"))?;
        let relative_path = DerivationPath::from_str(&format!("m/{relative}"))
            .context("The PSBT has an invalid BIP84 child path")?;
        if relative_path.len() != 2 {
            bail!("Input #{index} has an invalid BIP84 branch or address index.");
        }
        let branch = u32::from(relative_path[0]);
        let child_index = u32::from(relative_path[1]);
        if branch > 1 || child_index >= 1_000_000 {
            bail!("Input #{index} has an unsupported BIP84 branch or address index.");
        }
        let expected_key = PublicKey::new(public_key);
        let expected_script = ScriptBuf::new_p2wpkh(&expected_key.wpubkey_hash()?);
        let utxo = funding_utxo(
            input,
            txin.previous_output.txid,
            txin.previous_output.vout as usize,
        )?;
        if utxo.script_pubkey != expected_script {
            bail!("Input #{index} is not a P2WPKH output for this supported BIP84 signer.");
        }
        // Some FRIO node builds retain the descriptor path and public key but
        // serialize a different origin fingerprint in the PSBT. The xpub
        // derivation and previous-output script above prove this is the paired
        // account's key, so normalize only that verified key's signer hint for
        // AirGap. Never use the fingerprint by itself to authorize a key.
        let verified_path = DerivationPath::from_str(&path)?;
        input.bip32_derivation.clear();
        input.bip32_derivation.insert(public_key, (expected_fingerprint, verified_path));
    }
    Ok(())
}

pub(crate) fn account_xpub(account: &Account) -> Result<Xpub> {
    let after_origin = account
        .external
        .strip_prefix("wpkh([")
        .and_then(|value| value.split_once(']').map(|(_, rest)| rest))
        .ok_or_else(|| anyhow!("The saved receive descriptor is not a BIP84 wpkh descriptor"))?;
    let key = after_origin
        .split('/')
        .next()
        .ok_or_else(|| anyhow!("The saved BIP84 account key is missing"))?;
    Xpub::from_str(key).context("The saved BIP84 account public key is invalid")
}

fn authenticate_prevouts(rpc: &RpcClient, account: &Account, psbt: &mut Psbt) -> Result<()> {
    for (txin, map) in psbt.unsigned_tx.input.iter().zip(&mut psbt.inputs) {
        let point = txin.previous_output;
        if map.non_witness_utxo.is_none() {
            let txid = point.txid.to_string();
            let previous = rpc.call("gettransaction", json!([txid, true]), Some(&account.wallet_name))
                .or_else(|_| rpc.call("getrawtransaction", json!([txid, true]), None))?;
            let hex = previous.get("hex").and_then(Value::as_str)
                .filter(|hex| hex.len() <= 8_000_000)
                .ok_or_else(|| anyhow!("The node did not supply the previous transaction for an input."))?;
            map.non_witness_utxo = Some(bitcoin::consensus::deserialize(&hex::decode(hex)?)?);
        }
        let utxo = funding_utxo(map, point.txid, point.vout as usize)?.clone();
        map.witness_utxo = Some(utxo);
    }
    Ok(())
}

fn funding_utxo<'a>(
    input: &'a PsbtInput,
    txid: bitcoin::Txid,
    vout: usize,
) -> Result<&'a bitcoin::TxOut> {
    if let Some(witness_utxo) = &input.witness_utxo {
        if let Some(non_witness) = &input.non_witness_utxo {
            if non_witness.compute_txid() != txid {
                bail!("A PSBT previous transaction does not match its selected outpoint.");
            }
            let previous_output = non_witness
                .output
                .get(vout)
                .ok_or_else(|| anyhow!("A PSBT previous output index is invalid"))?;
            if previous_output != witness_utxo {
                bail!("Witness and previous-transaction output data disagree in the PSBT.");
            }
        }
        return Ok(witness_utxo);
    }
    let non_witness = input
        .non_witness_utxo
        .as_ref()
        .ok_or_else(|| anyhow!("Input UTXO data is missing"))?;
    if non_witness.compute_txid() != txid {
        bail!("A PSBT previous transaction does not match its selected outpoint.");
    }
    non_witness
        .output
        .get(vout)
        .ok_or_else(|| anyhow!("A PSBT previous output index is invalid"))
}

fn inspect_outputs(psbt: &Psbt) -> Result<Vec<(String, u64)>> {
    if psbt.unsigned_tx.output.is_empty() || psbt.unsigned_tx.output.len() > 2 {
        bail!("The transaction has an unexpected output count. No signing QR was created.");
    }
    Ok(psbt
        .unsigned_tx
        .output
        .iter()
        .map(|output| {
            (
                hex::encode(output.script_pubkey.as_bytes()),
                output.value.to_sat(),
            )
        })
        .collect())
}

pub fn verify_signed_psbt(unsigned: &Psbt, signed_base64: &str, fingerprint: &str) -> Result<Psbt> {
    let signed = decode_psbt_base64(signed_base64)?;
    if signed.version != 0 || signed.unsigned_tx != unsigned.unsigned_tx {
        bail!(
            "The signed QR changed the prepared transaction inputs, outputs, locktime, or version. It was rejected."
        );
    }
    if signed.inputs.len() != unsigned.inputs.len()
        || signed.inputs.len() != signed.unsigned_tx.input.len()
    {
        bail!("The signed PSBT input map count does not match the prepared transaction.");
    }
    let expected_fp = fingerprint.to_ascii_lowercase();
    for (index, input) in signed.inputs.iter().enumerate() {
        let original = &unsigned.inputs[index];
        if input
            .sighash_type
            .is_some_and(|kind| kind.ecdsa_hash_ty().ok() != Some(EcdsaSighashType::All))
            || input
                .final_script_sig
                .as_ref()
                .is_some_and(|script| !script.is_empty())
        {
            bail!(
                "AirGap returned an input using a non-SIGHASH_ALL mode or unexpected scriptSig. The transaction was rejected."
            );
        }
        if input.witness_utxo.as_ref().is_some_and(|utxo| Some(utxo) != original.witness_utxo.as_ref())
            || input.non_witness_utxo.as_ref().is_some_and(|tx| Some(tx) != original.non_witness_utxo.as_ref())
        {
            bail!(
                "The signed QR changed the verified previous-output amount or script. It was rejected."
            );
        }
        if !input.bip32_derivation.is_empty() && input.bip32_derivation != original.bip32_derivation
        {
            bail!(
                "AirGap changed the input key derivation metadata. The transaction was rejected."
            );
        }
        let authorized_keys: Vec<PublicKey> = original
            .bip32_derivation
            .iter()
            .filter(|(_, (fp, path))| {
                fp.to_string().to_ascii_lowercase() == expected_fp
                    && path.to_string().starts_with("84'/0'/0'/")
            })
            .map(|(key, _)| PublicKey::new(*key))
            .collect();
        if authorized_keys.len() != 1 {
            bail!("The prepared input does not have one paired BIP84 signing key.");
        }
        let public_key = authorized_keys[0];
        let txin = &unsigned.unsigned_tx.input[index];
        let utxo = funding_utxo(
            original,
            txin.previous_output.txid,
            txin.previous_output.vout as usize,
        )?;
        if ScriptBuf::new_p2wpkh(&public_key.wpubkey_hash()?) != utxo.script_pubkey {
            bail!("The prepared input script does not match the paired signing key.");
        }
        if input
            .final_script_witness
            .as_ref()
            .is_some_and(|witness| !witness.is_empty())
        {
            if !input.partial_sigs.is_empty() {
                bail!("The signed PSBT contains both partial and finalized input signatures.");
            }
            let witness = input.final_script_witness.as_ref().expect("checked above");
            if witness.len() != 2 {
                bail!("Input #{index} does not contain the expected P2WPKH witness.");
            }
            let signature = bitcoin::ecdsa::Signature::from_slice(&witness[0])
                .context("AirGap returned a malformed ECDSA signature")?;
            let witness_key = PublicKey::from_slice(&witness[1])
                .context("AirGap returned a malformed witness public key")?;
            if signature.sighash_type != EcdsaSighashType::All || witness_key != public_key {
                bail!("The signed witness does not use the paired BIP84 key and SIGHASH_ALL.");
            }
            verify_p2wpkh_signature(unsigned, index, utxo, public_key, signature)?;
        } else {
            if input.partial_sigs.len() != 1 {
                bail!("AirGap returned no usable signature for input #{index}.");
            }
            let (signature_key, signature) = input
                .partial_sigs
                .iter()
                .next()
                .expect("one signature checked");
            if *signature_key != public_key || signature.sighash_type != EcdsaSighashType::All {
                bail!("The partial signature does not match the paired BIP84 key or SIGHASH_ALL.");
            }
            verify_p2wpkh_signature(unsigned, index, utxo, public_key, *signature)?;
        }
    }
    let mut verified = unsigned.clone();
    for (target, source) in verified.inputs.iter_mut().zip(signed.inputs) {
        target.partial_sigs = source.partial_sigs;
        target.final_script_witness = source.final_script_witness.filter(|witness| !witness.is_empty());
    }
    Ok(verified)
}

fn verify_p2wpkh_signature(
    unsigned: &Psbt,
    index: usize,
    utxo: &bitcoin::TxOut,
    public_key: PublicKey,
    signature: bitcoin::ecdsa::Signature,
) -> Result<()> {
    let mut cache = bitcoin::sighash::SighashCache::new(&unsigned.unsigned_tx);
    let sighash = cache
        .p2wpkh_signature_hash(
            index,
            &utxo.script_pubkey,
            utxo.value,
            EcdsaSighashType::All,
        )
        .context("Could not calculate the P2WPKH signature hash")?;
    let message = Message::from_digest(sighash.to_byte_array());
    let secp = Secp256k1::verification_only();
    secp.verify_ecdsa(&message, &signature.signature, &public_key.inner)
        .context("AirGap signature verification failed")
}

pub fn finalize_and_broadcast(rpc: &RpcClient, signed_psbt: &Psbt) -> Result<String> {
    let mut finalized = signed_psbt.unsigned_tx.clone();
    for (txin, map) in finalized.input.iter_mut().zip(&signed_psbt.inputs) {
        txin.witness = if let Some(witness) = &map.final_script_witness {
            witness.clone()
        } else {
            let (key, signature) = map.partial_sigs.iter().next()
                .ok_or_else(|| anyhow!("A verified signature is missing."))?;
            bitcoin::Witness::from_slice(&[signature.to_vec(), key.to_bytes()])
        };
    }
    let expected_txid = finalized.compute_txid().to_string();
    let raw = hex::encode(bitcoin::consensus::serialize(&finalized));
    rpc.call("sendrawtransaction", json!([raw]), None)?
        .as_str()
        .filter(|txid| *txid == expected_txid)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Broadcast response did not confirm the expected transaction {expected_txid}. Check the node before retrying."))
}

fn parse_coin_amount(text: &str) -> Result<u64> {
    if text.is_empty() || text.len() > 24 || text.starts_with(['+', '-']) {
        bail!("Enter a positive amount with at most eight decimal places.");
    }
    let mut parts = text.split('.');
    let whole = parts.next().unwrap_or("");
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 8
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        bail!("Enter a positive amount with at most eight decimal places.");
    }
    let whole: u64 = whole.parse().context("Amount is too large")?;
    let mut fraction_text = fraction.to_owned();
    while fraction_text.len() < 8 {
        fraction_text.push('0');
    }
    let fractional: u64 = if fraction_text.is_empty() {
        0
    } else {
        fraction_text.parse().context("Invalid amount")?
    };
    whole
        .checked_mul(100_000_000)
        .and_then(|v| v.checked_add(fractional))
        .ok_or_else(|| anyhow!("Amount is too large"))
}

pub fn sats_to_frio(sats: u64) -> String {
    let whole = sats / 100_000_000;
    let fractional = sats % 100_000_000;
    format!("{whole}.{fractional:08}")
}
