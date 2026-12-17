# Friotaíoch AirGap Wallet

A watch-only desktop app built with Tauri and Rust. It connects a local Friotaíoch Core watch-only wallet to AirGap Vault. AirGap keeps the private keys and signs transactions offline; this desktop app stores only public account details and passes PSBTs between AirGap and the local node with QR codes.

The app never asks for a recovery phrase or private key. It does not read or store `wallet.dat`. Node RPC credentials can be saved in the operating system credential store and are sent only to the loopback node at `127.0.0.1:51777`.

## Downloads

| Platform | Download |
| --- | --- |
| Windows x64 | [v0.3.14 Tauri wallet](https://github.com/felipe-lsc/friotaioch-airgap-wallet/releases/tag/v0.3.14) |
| Linux x64 | [v0.3.14 Tauri AppImage](https://github.com/felipe-lsc/friotaioch-airgap-wallet/releases/download/v0.3.14/Friotaioch-AirGap-Wallet-0.3.14-linux-x86_64.AppImage) |

The release includes SHA-256 checksums for both platforms and source archives.

## Status

This is experimental wallet software and has not had an independent security audit. The Windows executable was built locally and the Linux AppImage was built on GitHub Actions. A physical AirGap signing round trip has not been verified for v0.3.14. Verify the destination and amount on both screens and test with a small amount first.

## Requirements

- A synced Friotaíoch Core mainnet node with local RPC enabled.
- AirGap Vault on a separate phone, paired to a Bitcoin SegWit account at `m/84'/0'/0'`.
- Node.js 22.12 or newer and pnpm 11 to build the web frontend.
- Rust 1.99.1 to build the Tauri desktop app (the version is pinned in `rust-toolchain.toml`).
- A camera to scan the signed transaction QR from AirGap Vault.

The app checks the FRIO mainnet genesis block before importing public descriptors. It creates or loads only named descriptor wallets with private keys disabled. Each AirGap account has its own watch-only node wallet and can be saved in the desktop app for later switching.

## Enable local RPC

In `friotaioch.conf`, configure RPC on the local loopback interface:

```ini
server=1
rpcuser=frio-desktop
rpcpassword=replace-this-with-a-long-random-value
rpcbind=127.0.0.1
rpcallowip=127.0.0.1
```

Restart Friotaíoch Core and enter the same credentials in the app Settings. The app accepts only HTTP RPC on `127.0.0.1:51777` or `[::1]:51777` and checks the mainnet genesis hash.

## Run or build

From the project root, install the frontend dependencies and start the Tauri preview:

```sh
pnpm install
pnpm dev
```

To build the desktop bundles, use `pnpm build`, `pnpm pack:win`, or `pnpm pack:linux`. The frontend is compiled from the shared `index.html` and `src/` files by Vite. Tauri loads those files locally in its webview; wallet RPC, key normalization, and operating-system credential-store access run in Rust.

On Linux, install the [Tauri system prerequisites](https://v2.tauri.app/start/prerequisites/) before building. The normal `start`, `build`, and `pack:*` commands use Tauri.

## Pair an AirGap account

1. Connect to the local FRIO node.
2. In AirGap Vault, open the Bitcoin **SegWit** account, choose **Sparrow Wallet**, and show its output descriptor QR.
3. Scan the QR or paste the public descriptor. AirGap may export a `zpub`; the app converts its extended-key version to descriptor-standard `xpub` form without changing the public key or chain code.
4. Wait for the node to scan the account.

The app derives receive addresses locally from the paired public descriptor. The Receive page shows numbered BIP84 addresses, including address `#0`, and each FRIO address's Bitcoin `bc1…` equivalent. The distinctive FRIO prefix/checksum are green, the Bitcoin prefix/checksum are orange, and the shared address data is neutral. This helps compare the address with the one displayed by AirGap.

## Send flow

The node prepares a watch-only PSBT. Before showing a signing QR, the app checks the destination script and exact amount, the selected inputs and their BIP84 derivations, the fee, and any change output. Change goes to the first selected input’s source address. Address reuse makes transactions easier to link publicly. Amounts can be entered in increments of one satoshi (0.00000001 FRIO). Friotaíoch Core may require a larger output under its dust policy.

The app displays a transaction review and an AirGap-style summary, then sends an animated or (for small payloads) one-frame `crypto-psbt` QR. After AirGap returns a signed PSBT, the app checks that the unsigned transaction is unchanged and independently verifies each P2WPKH ECDSA signature against the paired public key and `SIGHASH_ALL`. After you confirm broadcast, Rust constructs the final transaction locally from the reviewed inputs, outputs, and verified signatures and sends it through your node.

Send destinations may be FRIO SegWit addresses or Bitcoin `bc1…` witness addresses, including Taproot destinations. Spending inputs are limited to the paired single-signature BIP84 P2WPKH account. Taproot inputs, multisig, P2QR, custom derivation paths, and testnet are not supported.

## Security scope

- Private keys and recovery phrases remain in AirGap Vault. The desktop app never imports them.
- The app's node RPC client is restricted to loopback, checks FRIO mainnet, and uses a method allowlist.
- RPC passwords are stored only in the operating system credential store when automatic reconnect is enabled; otherwise they remain in memory for the session.
- Activity details and broadcast use the configured local node. Choosing **Open in FRIO explorer** opens that transaction in your browser.
- This software is experimental and is not an audited hardware wallet. Human checks still matter: verify the account, recipient, amount, change, and fee on both devices before signing or broadcasting.

## License

MIT. See [LICENSE](LICENSE).
