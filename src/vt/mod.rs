//! Layer 1: terminal escape sequences. Pure logic, no I/O.

#![forbid(unsafe_code)]

pub mod filter;
pub mod input;
pub mod modes;
pub mod parser;
pub mod repaint;

pub use filter::Filter;
pub use modes::Modes;
pub use parser::{Csi, Parser, StrKind, Token};
