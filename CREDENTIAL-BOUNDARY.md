# Credential Boundary

Savants separates the local Anthropic credential from the Savants Cloud
gateway.

## Default path

```
Claude Code
  -> local Savants router (127.0.0.1)
  -> api.anthropic.com
```

The local router uses the customer's own Claude Code OAuth login or Anthropic
API key only for the direct Anthropic request. That credential is not sent to
`api.savants.cloud`.

## Cloud path

```
local Savants router
  -> api.savants.cloud/api/v1/router
  -> Savants model provider
```

Under the default config, the cloud is reached after a direct Anthropic
**limit**. A manually written cloud-only config can also call it directly; that
path serves Savants models and does not use the Anthropic credential at all.
The cloud authenticates the customer with a Savants-issued key and serves
Savants models only. It has no
Anthropic passthrough and rejects `x-upstream-authorization` and
`x-upstream-api-key` with HTTP 400.

## What this does and does not prove

This boundary means:
- Savants Cloud does not accept, forward, store, or log the customer's
  Anthropic subscription credential. A misconfigured old client could still
  transmit it to the edge; the Worker rejects `x-upstream-*` before any backend
  is contacted.
- The local CLI does read and forward that credential to Anthropic. It is not
  correct to claim “Savants never sees your key.”
- On a Savants-model fallback, prompt content transits Savants and its
  inference providers. Direct Anthropic traffic does not.

## Verification

The Rust tests in this repository and the private Worker suite enforce this
boundary. Representative tests:
- `a_direct_limit_falls_back_to_cloud_without_the_anthropic_credential`
- `a_direct_api_key_limit_does_not_send_the_key_to_cloud`
- `a_direct_auth_failure_with_an_intermediate_backend_never_reaches_cloud`
- `streaming_direct_auth_failure_with_an_intermediate_backend_never_reaches_cloud`
- the private Worker `/messages` tests rejecting `x-upstream-*`
- the private wallet tests proving rejected credential requests are not debited

Run the Rust and Worker suites before relying on a build. An independent
network capture should show direct traffic going only to `api.anthropic.com`
and cloud fallback traffic carrying only the Savants key.
