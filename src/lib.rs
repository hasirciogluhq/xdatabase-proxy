//! XDatabase Proxy: routes database connections to a backend chosen from the
//! login (`user.deployment[.pool]`) or the TLS server name.

pub mod config;
pub mod protocol;
pub mod route;
