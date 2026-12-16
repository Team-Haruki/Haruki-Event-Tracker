mod adapters;
pub mod base;
pub mod cache;
pub mod daemon;
pub(crate) mod deps;
pub mod diff;
pub mod invalidation;
pub use crate::masterdata as parser;
pub mod pending;
pub mod state;

#[cfg(test)]
mod testing;
