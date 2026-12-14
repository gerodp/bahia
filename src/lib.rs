//! bahia: a local desk for Claude Code agents. `cli::main` is the only entry point; every other module is
//! crate-private and mirrors the Python module of the same name.

pub(crate) mod agents;
pub(crate) mod artifacts;
pub(crate) mod assets;
pub(crate) mod bitbucket;
pub mod cli;
pub(crate) mod config;
pub(crate) mod desk;
pub(crate) mod folders;
pub(crate) mod github;
pub(crate) mod mcp;
pub(crate) mod memory;
pub(crate) mod platform;
pub(crate) mod poller;
pub(crate) mod proc;
pub(crate) mod projects;
pub(crate) mod pycompat;
pub(crate) mod remotes;
pub(crate) mod sessions;
pub(crate) mod skills;
pub(crate) mod slack;
pub(crate) mod store;
pub(crate) mod terminal;
pub(crate) mod usage;
pub(crate) mod web;
