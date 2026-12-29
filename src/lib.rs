//! Thisbe shares what coding agents are working on between people who trust each other.
//!
//! [`status::prepare`] decides what may leave the machine; everything sent goes through it.

pub mod approval;
pub mod computers;
pub mod connect;
pub mod daemon;
pub mod inbox;
pub mod links;
pub mod mcp;
pub mod models;
pub mod network;
pub mod notes;
pub mod pairing;
pub mod passkeys;
pub mod projects;
pub mod repo;
pub mod runner;
pub mod scan;
pub mod service;
pub mod sessions;
pub mod settings;
pub mod status;
pub mod store;
pub mod tasks;
pub mod version;
pub mod waiting;
pub mod web;
mod words;
pub mod workers;
