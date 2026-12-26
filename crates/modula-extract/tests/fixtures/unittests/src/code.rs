#[cfg(test)]
use crate::helper::imported;
use crate::helper::Shared;

pub(crate) fn code() {
    crate::helper::in_code();
}

#[cfg(not(feature = "missing"))]
pub(crate) fn compiled_without_tests() {}

#[cfg(all(test, not(feature = "missing")))]
fn test_helper() {
    crate::helper::in_function();
}

#[cfg(test)]
impl Shared {
    fn for_tests(&self) {
        crate::helper::in_impl();
    }
}

#[cfg(test)]
mod tests;
