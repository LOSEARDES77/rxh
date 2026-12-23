//! Runtime of RXH: listeners, the HTTP reverse proxy, layer 4 (TCP and UDP)
//! load balancing, active health checks, the admin API and the daemon loop.
//!
//! The configuration model and the load balancing engine live in
//! [`rxh_core`]. This crate puts them on the network with [`tokio`] and
//! [`hyper`].

#![cfg_attr(not(test), warn(clippy::print_stdout, clippy::print_stderr))]

// First, for its macros `info!`, `warn!` and `error!`.
#[macro_use]
mod log;

pub mod access;
mod acme;
mod admin;
mod admin_connections;
mod admin_guard;
mod auth_api;
mod catalog;
mod change;
mod cluster;
mod config_api;
mod daemon;
mod descriptors;
mod dns01;
mod docker;
mod dynamic;
pub mod edit;
mod entity;
mod error;
mod files;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
mod geoip;
mod health;
mod history;
mod hooks;
mod host_claims;
mod host_keys;
mod http;
mod http3;
mod idle;
mod include;
mod kubernetes;
mod l4match;
mod master;
mod metrics;
mod ocsp;
mod oidc;
mod packet_info;
mod per_core;
mod proxy_protocol;
mod registry;
mod secret;
mod server;
mod session;
#[cfg(target_os = "linux")]
mod splice;
mod stream;
mod systemd;
mod tcp;
mod timeout;
mod tls;
mod tracer;
mod tunnels;
mod udp;
mod upgrade;
mod upstream;

#[doc(hidden)]
pub use admin::{Audience, ROUTES as ADMIN_ROUTES};
pub use daemon::{Daemon, config_files, load_config};
pub use error::Error;
pub use include::covers as include_covers;
pub use log::{LogLevel, log_line, use_log_format};
pub use master::{Master, ServerInfo};
pub use registry::{Group, Registry};
pub use rxh_core::{VERSION, config, pool};
pub use secret::masked_config;
pub use server::{Replica, Server, ShutdownState, State};
pub use tls::CertResolver;
pub use upgrade::{handed_over, is_upgrade};
