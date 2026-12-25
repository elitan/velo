//! Single-port PostgreSQL wire-protocol proxy with branch routing,
//! coalesced wake-on-connect, zero-downtime route swapping, and two-tier scale-to-zero.

pub mod protocol;
pub mod router;
pub mod server;
pub mod sni;

pub use protocol::{ParsedStartup, RouteResolution, encode_pg_error, read_startup_message};
pub use router::{BranchRoute, BranchRouteTable, ProxyStats};
pub use server::{BranchLifecycleController, ProxyConfig, ProxyServer, WakeOutcome};
pub use sni::{extract_tls_sni, route_key_from_sni};
