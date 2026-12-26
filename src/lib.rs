//! dualnet: use Ethernet and Wi-Fi (or any internet connections) at the same time.
//!
//! A local HTTP + SOCKS5 proxy spreads connections across every online link,
//! and Windows is pointed at it while it runs.

#![cfg(windows)]

pub mod app;
pub mod draw;
pub mod engine;
pub mod links;
pub mod proxy;
pub mod system;
pub mod view;
