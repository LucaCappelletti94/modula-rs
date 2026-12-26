//! Methods called from another module.

use crate::{Db, Hidden};

/// Re-exported from this private module.
pub struct Exported;

impl Exported {
    pub fn exported(&self) {}
}

impl Db {
    pub(crate) fn kept(&self) {}
}

impl Hidden {
    pub fn hidden(&self) {}
}
