//! Ferris Launcher domain and infrastructure primitives.
//!
//! This crate intentionally has no dependency on Slint. Desktop code adapts
//! the typed services here to view models and event-loop callbacks.

pub mod config;
pub mod downloader;
pub mod error;
pub mod ids;
pub mod instance_service;
pub mod java;
pub mod launch;
pub mod mojang;
pub mod network;
pub mod paths;
pub mod planner;
pub mod vanilla;

pub use error::{FlmError, Result};
