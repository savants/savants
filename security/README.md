# Savants release signing key

This directory publishes the **public** OpenPGP key used to sign Savants release checksums.
The private key is never published. It is held in an access-controlled secret store and used only
by the release pipeline.

- **Key ID:** `AFF0 363F A628 45D6`
- **Fingerprint:** `0429 1EAE 24AB B86B 049E 2FF5 AFF0 363F A628 45D6`
- **Algorithm:** Ed25519
- **Expires:** 29 November 2028
- **Public key:** [`savants-release-key.asc`](./savants-release-key.asc)
- **Website mirror:** <https://savants.dev/releases/savants-release-key.asc>

## Verify a release

```bash
curl -fsSLO https://releases.savants.dev/latest/SHA256SUMS
curl -fsSLO https://releases.savants.dev/latest/SHA256SUMS.asc
curl -fsSLO https://savants.dev/releases/savants-release-key.asc

gpg --import savants-release-key.asc
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
```

A valid release prints:

```text
Good signature from "Savants Releases <releases@savants.dev>"
```

Check that the fingerprint printed by `gpg --verify` matches the fingerprint above. Do not trust a
manifest that is signed by a different key.

The key file's SHA-256 is in [`savants-release-key.asc.sha256`](./savants-release-key.asc.sha256).

## Maintainer commit key

- **Fingerprint:** `C4DF D646 B45D 65F8 E82D E4B8 0406 6CAB 9065 1E9F`
- **Public key:** [`savants-commit-key.asc`](./savants-commit-key.asc)
- **SHA-256:** [`savants-commit-key.asc.sha256`](./savants-commit-key.asc.sha256)


## CI/public-sync signing key

This key has no passphrase and is scoped to public-sync commits only. It is not the release
checksum key.

- **Fingerprint:** `3B40276DAE111D890FB11DCE793704479036B369`
- **UIDs:** `Savants CI <ci@savants.dev>` is the project identity; the key also carries the
  maintainer's verified GitHub address used for public-sync commits.
- **Public key:** [`savants-ci-key.asc`](./savants-ci-key.asc)
- **SHA-256:** [`savants-ci-key.asc.sha256`](./savants-ci-key.asc.sha256)
- **Private key:** Proton Pass item `Savants CI GPG signing key` (Work vault)
