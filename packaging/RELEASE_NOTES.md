QORel is an IBC relayer for QoreChain and any Cosmos SDK chain, based on Hermes 1.13.3 by Informal Systems.

## What's new in 0.1.2

- **Client refresh survives a failed misbehaviour check.** In 0.1.0, one failed check after a client update (for example a public RPC node that lags behind its load balancer) stopped the refresh of that client, which then expired after its trusting period. The refresh now keeps running and the next update is checked again. Operators on 0.1.0 should upgrade.
- **Wrapped client updates.** Misbehaviour detection now reads `MsgUpdateClient` inside an authz `MsgExec`, a group proposal executed at once, or an accounts `MsgExecute` / `MsgExecuteBundle` (up to 4 levels). An update it cannot read is logged and skipped; the worker keeps watching the client.
- **Any spelling of the recovery phrase restores the same keys.** `keys add` folds the phrase to its canonical form (lower case, single spaces, full-width characters folded), the way the QoreChain wallets and SDKs do, so the account and its post-quantum key match theirs.
- **Clearer registration errors.** A refused proof of possession says that no fee was charged and what to change, instead of a raw chain error; a different key already on chain points to `rotate-key`.
- **Post-quantum library update.** The ML-DSA-87 library moves to fips204 0.5.1, which fixes an integer overflow in signature verification on 32-bit targets. Keys derived from a recovery phrase and deterministic signatures are byte for byte the same as before, and every signature is accepted or refused exactly as before.
- **Dependency updates,** including openssl, rustls, rustls-webpki, h2 and tokio.

## Highlights

- **Post-quantum hybrid signing for QoreChain.** With `signing = "qorechain-hybrid"`, QORel adds the ML-DSA-87 (FIPS 204) signature QoreChain verifies on every transaction. Every other chain uses the standard Hermes transaction format, byte for byte.
- **Key commands:**
  - `keys add` derives the post-quantum key from the same mnemonic;
  - `keys register-pqc` registers it once, with proof of possession;
  - `keys pqc-status` checks that it is ready.
- **Pre-send check.** Before each transaction QORel confirms the post-quantum key is registered and resolves the sign-bytes version from the chain.
- **Fee market gas price** for QoreChain (`dynamic_gas_price.backend = 'cosmos-evm-feemarket'`).
- **Misbehaviour detection on ibc-go v10 chains.** QORel recovers the header from the `MsgUpdateClient` transaction; upstream Hermes 1.13 disables detection there.
- **Rate-limited endpoints.** Packet workers stay up and keep retrying while a relay or clearing attempt has failed.
- **Key files** are written owner-only (0600).

## Install

See [docs/qorel/INSTALL.md](https://github.com/qorechain/QORel/blob/main/docs/qorel/INSTALL.md).

| Format | Targets |
|---|---|
| Tarballs | Linux x86_64 / arm64 (glibc 2.28+), macOS arm64 / x86_64 |
| Packages | `.deb` and `.rpm` (amd64 / arm64) |
| Container | `ghcr.io/qorechain/qorel` |

Verify the files with `SHA256SUMS` and `gh attestation verify <file> --repo qorechain/QORel`.

## Status

- Tested on the QoreChain testnet <-> Cosmos Hub public testnet. This is a 0.x pre-release.
- IBC v2 support comes in a later release.
