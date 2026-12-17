use anyhow::{Context, Result, anyhow, bail};
use bech32::{Hrp, segwit};
use bitcoin::bip32::Xpub;
use sha2::{Digest, Sha256};
use std::str::FromStr;

use crate::model::{Account, WALLET_PREFIX};

const XPUB_VERSION: [u8; 4] = [0x04, 0x88, 0xb2, 0x1e];
const ZPUB_VERSION: [u8; 4] = [0x04, 0xb2, 0x47, 0x46];

pub fn normalize_extended_pubkey(value: &str) -> Result<String> {
    if value.len() > 120 || !(value.starts_with("xpub") || value.starts_with("zpub")) {
        bail!("AirGap must export a mainnet xpub or native SegWit zpub.");
    }
    let mut payload = bs58::decode(value)
        .with_check(None)
        .into_vec()
        .context("AirGap returned an invalid or checksum-failing extended public key")?;
    if payload.len() != 78 {
        bail!("AirGap returned an invalid extended public key length.");
    }
    let version: [u8; 4] = payload[..4].try_into().expect("length checked");
    match (value.starts_with("xpub"), version) {
        (true, XPUB_VERSION) => {}
        (false, ZPUB_VERSION) => payload[..4].copy_from_slice(&XPUB_VERSION),
        _ => bail!("AirGap key prefix and mainnet key version do not match."),
    }
    let normalized = bs58::encode(payload).with_check().into_string();
    let xpub = Xpub::from_str(&normalized)
        .context("AirGap returned an invalid BIP32 extended public key")?;
    if xpub.depth != 3 || u32::from(xpub.child_number) != 0x8000_0000 {
        bail!("The extended key is not a BIP84 account-level public key at account index 0.");
    }
    Ok(normalized)
}

pub fn parse_account_descriptor(input: &str) -> Result<Account> {
    let descriptor = input.trim();
    if descriptor.is_empty() || descriptor.len() > 2_000 {
        bail!("Scan or paste the public BIP84 output descriptor from AirGap Vault.");
    }
    if ["xprv", "zprv", "tprv", "seed", "mnemonic"]
        .iter()
        .any(|s| descriptor.to_ascii_lowercase().contains(s))
    {
        bail!(
            "Private keys and recovery phrases must never be imported. Export the public account from AirGap Vault."
        );
    }
    let no_checksum = descriptor.split('#').next().unwrap_or(descriptor).trim();
    let inner = no_checksum
        .strip_prefix("wpkh([")
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| {
            anyhow!("Use a single-signature native SegWit wpkh() BIP84 account descriptor.")
        })?;
    let (origin, expression) = inner
        .split_once(']')
        .ok_or_else(|| anyhow!("The descriptor is missing its public key origin."))?;
    let mut origin_parts = origin.split('/');
    let fingerprint = origin_parts.next().unwrap_or("").to_ascii_lowercase();
    let path: Vec<String> = origin_parts
        .map(|part| part.replace('h', "'").replace('H', "'"))
        .collect();
    if fingerprint.len() != 8
        || !fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        || path != ["84'", "0'", "0'"]
    {
        bail!("Only the standard mainnet BIP84 account path m/84'/0'/0' is supported.");
    }
    let expression = expression.trim();
    let key_end = expression.find('/').unwrap_or(expression.len());
    let xpub = normalize_extended_pubkey(&expression[..key_end])?;
    let suffix = &expression[key_end..];
    if !["", "/0/*", "/<0;1>/*"].contains(&suffix) {
        bail!(
            "The exported descriptor must refer to the BIP84 account key and wildcard receive branch."
        );
    }
    let key_origin = format!("[{fingerprint}/84'/0'/0']{xpub}");
    let external = format!("wpkh({key_origin}/0/*)");
    let internal = format!("wpkh({key_origin}/1/*)");
    let digest = Sha256::digest(external.as_bytes());
    let wallet_name = format!("{WALLET_PREFIX}-{}", hex::encode(&digest[..8]));
    Ok(Account {
        fingerprint,
        external,
        internal,
        wallet_name,
        label: String::new(),
        receive_index: 0,
    })
}

pub fn descriptor_identity(descriptor: &str) -> String {
    descriptor
        .split('#')
        .next()
        .unwrap_or(descriptor)
        .replace("84h", "84'")
        .replace("0h", "0'")
}

pub fn convert_bech32_address(address: &str, from: &str, to: &str) -> Result<String> {
    let (hrp, version, program) =
        segwit::decode(address).context("The address checksum or witness program is invalid")?;
    if hrp.as_str() != from {
        bail!("The address uses the wrong network prefix.");
    }
    let target = Hrp::parse(to).context("Could not construct the target network prefix")?;
    segwit::encode(target, version, &program).context("The network-converted address is invalid")
}

pub fn frio_to_bitcoin(address: &str) -> Result<String> {
    convert_bech32_address(address, "frio", "bc")
}

pub fn bitcoin_to_frio(address: &str) -> Result<String> {
    convert_bech32_address(address, "bc", "frio")
}

pub fn address_witness_script(address: &str, hrp: &str) -> Result<Vec<u8>> {
    let (actual_hrp, version, program) =
        segwit::decode(address).context("Invalid SegWit destination address")?;
    if actual_hrp.as_str() != hrp {
        bail!("The destination address is for another network.");
    }
    let version = u8::from(version);
    if !matches!(version, 0 | 1)
        || (version == 0 && !matches!(program.len(), 20 | 32))
        || (version == 1 && program.len() != 32)
    {
        bail!("Only SegWit v0 and Taproot v1 witness addresses are supported.");
    }
    let opcode = if version == 0 { 0 } else { 0x50 + version };
    if program.len() > 75 {
        bail!("The destination witness program is too long.");
    }
    let mut script = Vec::with_capacity(program.len() + 2);
    script.push(opcode);
    script.push(program.len() as u8);
    script.extend(program);
    Ok(script)
}

pub fn p2wpkh_address(script: &[u8]) -> Result<String> {
    if script.len() != 22 || script[..2] != [0, 20] {
        bail!("The source output is not native SegWit P2WPKH.");
    }
    segwit::encode(Hrp::parse("frio")?, segwit::VERSION_0, &script[2..])
        .context("Could not encode the FRIO receive address")
}

pub fn receive_addresses(descriptor: &str, start: u32, count: u32) -> Result<Vec<String>> {
    if count == 0 || count > 100 || start >= (1 << 31) || count > (1 << 31) - start {
        bail!("Invalid receive address page.");
    }
    let account = parse_account_descriptor(descriptor)?;
    let secp = bitcoin::secp256k1::Secp256k1::verification_only();
    let branch = crate::transaction::account_xpub(&account)?
        .derive_pub(&secp, &[bitcoin::bip32::ChildNumber::from_normal_idx(0)?])?;
    (start..start + count).map(|index| {
        let child = branch.derive_pub(&secp, &[bitcoin::bip32::ChildNumber::from_normal_idx(index)?])?;
        let key = bitcoin::PublicKey::new(child.public_key);
        p2wpkh_address(bitcoin::ScriptBuf::new_p2wpkh(&key.wpubkey_hash()?).as_bytes())
    }).collect()
}
