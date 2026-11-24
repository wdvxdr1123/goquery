//! On-demand type syntax and aggregate members.
mod members;
mod signature;
mod syntax;
mod tree;

pub use syntax::{parse_constraint, parse_type, parse_type_prefix};
pub(in crate::syntax::parser) use tree::TypeTreeBuilder;
