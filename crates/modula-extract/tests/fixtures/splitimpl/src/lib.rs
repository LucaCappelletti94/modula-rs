//! Fixture exercising types whose impl blocks live in other modules.

mod kept;
mod users;

/// A public type.
pub struct Db;

/// A private type.
struct Hidden;

pub use kept::Exported;
