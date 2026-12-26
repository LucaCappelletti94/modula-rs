//! Methods calling into another module on the same type.

use crate::Db;

impl Db {
    pub fn used(&self) {
        self.kept()
    }
}

impl Clone for Db {
    fn clone(&self) -> Self {
        self.kept();
        Db
    }
}
