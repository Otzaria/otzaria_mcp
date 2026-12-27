//! otzaria-mcp library crate: read-only access to the Otzaria library
//! (SQLite `seforim.db` + Tantivy index) exposed as MCP tools. The `main.rs`
//! binary is a thin wrapper; these modules are also used by the integration tests.

pub mod admission;
pub mod db;
mod dictionaries;
pub mod idle;
mod inline_notes;
pub mod links;
pub mod paths;
pub mod refkey;
pub mod refs;
pub mod reload;
pub mod search;
mod seforim;
pub mod server;
pub mod text;
pub mod toc_search;

#[cfg(windows)]
mod windows_file;

#[cfg(test)]
mod fixture_tests;

#[cfg(test)]
mod schema7_tests;

#[cfg(test)]
mod schema8_tests;

#[cfg(test)]
mod protection_tests;

#[cfg(test)]
mod current_notes_tests;
