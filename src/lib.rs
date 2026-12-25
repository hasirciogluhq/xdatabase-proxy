//! XDatabase Proxy: routes database connections to a backend chosen from the
//! login (`user.deployment[.pool]`) or the TLS server name.

pub mod bolt;
pub mod certstore;
pub mod config;
pub mod discovery;
pub mod gateway;
pub mod health;
pub mod logging;
pub mod mysql;
pub mod postgres;
pub mod protocol;
pub mod route;
pub mod server;
pub mod sqlserver;
pub mod stream;
pub mod tls;
