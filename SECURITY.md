# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Savants, please report it responsibly.

**Do NOT open a public GitHub issue for security vulnerabilities.**

Email: **hello@savants.dev**

Include:
- Description of the vulnerability
- Steps to reproduce
- Potential impact
- Suggested fix (if any)

We will acknowledge receipt within 48 hours and provide a timeline for resolution.

## Signed Commits and Releases

Savants signs release checksums with a dedicated OpenPGP release key. Maintainer commits use a separate commit key.

Release key:

- **Key ID:** `AFF0 363F A628 45D6`
- **Fingerprint:** `0429 1EAE 24AB B86B 049E 2FF5 AFF0 363F A628 45D6`
- **Public key (web):** https://savants.dev/releases/savants-release-key.asc
- **Public key (GitHub):** `security/savants-release-key.asc` in this repository
- **Algorithm:** Ed25519
- **Expires:** 29 November 2028

Commit key:

- **Key ID:** `0406 6CAB 9065 1E9F`
- **Fingerprint:** `C4DF D646 B45D 65F8 E82D E4B8 0406 6CAB 9065 1E9F`
- **Public key (GitHub):** `security/savants-commit-key.asc` in this repository

CI/public-sync signing key:

- **Fingerprint:** `3B40276DAE111D890FB11DCE793704479036B369`
- **Purpose:** public-sync commits only; no passphrase; not the release checksum key.
- **Public key (GitHub):** `security/savants-ci-key.asc` in this repository

Gitea web/merge signing key:

- **Signer:** `Savants Gitea <gitea@savants.dev>`
- **SSH fingerprint:** `SHA256:Cpk4dvtkVuOPtAweCGjbR9NdZLQb9ccbtk9TaXe7wPk`
- **Public key:** https://savants.dev/releases/savants-gitea-signing-key.pub

Verify the pinned release manifest before installing an artifact:

```bash
curl -fsSLO https://releases.savants.dev/latest/SHA256SUMS
curl -fsSLO https://releases.savants.dev/latest/SHA256SUMS.asc
curl -fsSLO https://savants.dev/releases/savants-release-key.asc
gpg --import savants-release-key.asc
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
```

Commit signing was enabled on 30 November 2026. Commits before that date are unsigned; do not treat a missing signature as verification.

## Supported Versions

| Version | Supported |
|---------|-----------|
| 0.4.x   | Yes       |
| 0.3.x   | Yes       |
| < 0.3   | No        |

## Security Design

Savants Guard is designed with security as a core principle:

- **Local-first**: Guard rules evaluate in-process with zero network calls. No data leaves your machine unless you opt into managed mode.
- **Deterministic**: Same input always produces the same output. No LLM in the evaluation path.
- **No secret storage**: Savants never stores or logs secret values. MCP call arguments are hashed before logging.
- **Minimal permissions**: The CLI runs as your user. No sudo, no root, no kernel access required for guard features.
- **Credential redaction**: `savants mcp audit` redacts credential values when displaying MCP server configurations.
