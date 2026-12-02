pub mod agent;
pub mod docs;
pub mod doctor;
pub mod guard;
pub mod isp_monitor;
pub mod stats;
pub mod connect;
pub mod daemon;
pub mod dashboard;
pub mod down;
pub mod hooks;
pub mod mcp;
pub mod models;
pub mod plan;
pub mod project;
pub mod proxy;
// The T3 router engine CLI. Gated so a pruned public tree compiles: the
// module is absent there, and the only ungated dispatch into it (the six
// verbs) now lives in router_cli.rs. The remaining caller — `statusline()`
// in main.rs — is itself behind the same gate.
#[cfg(feature = "router-ee")]
pub mod router;
// Public entry point for the router verbs. See router_cli.rs.
pub mod router_cli;
pub mod status;
pub mod story;
pub mod tools;
pub mod reindex;
pub mod scip;
pub mod up;
pub mod up_state;
pub mod usage;
pub mod watch_repo;
