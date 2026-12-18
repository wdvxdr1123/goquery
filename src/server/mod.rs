//! Protocol lifecycle, capabilities and routing; semantic algorithms live below this boundary.
mod backend;
mod capabilities;
mod remote;
mod scheduling;
mod session;
mod transport;
mod worker;
pub(crate) use remote::{CliMode, parse_cli, run_daemon, run_forward, run_shutdown};
pub(crate) use session::serve;
