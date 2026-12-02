# Savants Feature Tiers — OSS vs Pro vs Team

## The Rule

**Local = Free. Cloud = Paid. Team = Enterprise.**

If it runs on the developer's machine with zero network calls → OSS.
If it requires savants.cloud → Pro or Team.
If it serves multiple developers in an org → Team.

## Guard

| Feature | Free | Pro | Team |
|---------|------|-----|------|
| Guard CLI (all 25 commands) | ✓ | ✓ | ✓ |
| 218 built-in rules from real incidents | ✓ | ✓ | ✓ |
| Hook intercept (block/suggest/rewrite/ask) | ✓ | ✓ | ✓ |
| Custom rules (add/remove/disable) | ✓ | ✓ | ✓ |
| Guard on/off/pause with duration | ✓ | ✓ | ✓ |
| Community profiles (install/publish) | ✓ | ✓ | ✓ |
| Profile semver (pin/rollback/versions) | ✓ | ✓ | ✓ |
| Cross-machine config sync | | ✓ | ✓ |
| Telemetry dashboard (incidents prevented) | | ✓ | ✓ |
| Guard block tracking with severity | | ✓ | ✓ |
| Weekly digest emails | | ✓ | ✓ |
| Admin policy enforcement (can't bypass) | | | ✓ |
| Compliance audit trail (CSV/JSON export) | | | ✓ |
| Policy compliance dashboard | | | ✓ |
| Team invite + role management | | | ✓ |

## Intelligence

| Feature | Free | Pro | Team |
|---------|------|-----|------|
| Local semantic search | ✓ | ✓ | ✓ |
| Local code graph (callers/xray/blast) | ✓ | ✓ | ✓ |
| Local doc indexing (markdown) | ✓ | ✓ | ✓ |
| Differential index (savants up --watch) | ✓ | ✓ | ✓ |
| Community summaries (local) | ✓ | ✓ | ✓ |
| Fusion query (vector + graph + temporal) | ✓ | ✓ | ✓ |
| Predictive pre-fetch cache | ✓ | ✓ | ✓ |
| savants search / savants ask (local) | ✓ | ✓ | ✓ |
| Cloud semantic search (inline in hooks) | | ✓ | ✓ |
| savants ask via cloud API | | ✓ | ✓ |
| Cloud doc search (team-wide) | | | ✓ |
| Cross-repo knowledge graph | | | ✓ |
| Shared community summaries (cloud) | | | ✓ |

## Platform

| Feature | Free | Pro | Team |
|---------|------|-----|------|
| Install CLI (all platforms) | ✓ | ✓ | ✓ |
| Uninstall (clean removal) | ✓ | ✓ | ✓ |
| MCP server (local) | ✓ | ✓ | ✓ |
| savants connect (cloud auth) | | ✓ | ✓ |
| Telemetry (opt-in) | | ✓ | ✓ |
| Billing dashboard | | ✓ | ✓ |
| API keys | | ✓ | ✓ |
| SSO (Google/GitHub OAuth) | | | ✓ |
| Team invite + roles | | | ✓ |
| Transactional emails | | ✓ | ✓ |
| Priority support | | | ✓ |
| SLA guarantee | | | Enterprise |
| On-prem deployment | | | Enterprise |

## Why This Split Works

**Free tier is genuinely useful.** A developer installs Savants, gets guard
protection + semantic search + code graph for free. No cloud needed. This
drives adoption — every developer who installs becomes a potential Pro upgrade.

**Pro is for individuals who want cloud features.** Cross-machine sync,
telemetry dashboard, cloud search. The Pro plan is priced to pay for itself in token savings.

**Team is for organizations.** Admin policies, compliance, cross-repo graph,
team management. The Team plan is priced for organizations; one prevented incident can exceed the annual team cost.

**The cloud is the paid surface.** The public client can be forked, but the cloud
infrastructure (D1, Vectorize, profile registry, telemetry pipeline,
team management) cannot. The FSL license prevents competing products
for 2 years per version, and by then the cloud service is established.

## Implementation Notes

- Free features: implemented entirely in savants-cli (Rust binary)
- Pro features: require cloud_token from savants connect
- Team features: require org with team plan + admin role
- Feature gating: check plan in JWT token claims (sub, org, plan)
- No feature flags in the binary — just API responses that return
  "upgrade required" for gated endpoints
