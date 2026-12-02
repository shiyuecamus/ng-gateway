//! Local imports and items defined in their public module.

pub mod owner {
    pub struct Token;
}

use owner::Token;

pub fn token() -> Token {
    Token
}

pub const DESCRIPTION: &str = "pub use is a Rust declaration";
