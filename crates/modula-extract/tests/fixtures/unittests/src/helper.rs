pub(crate) struct Shared;

impl Shared {
    pub(crate) fn method(&self) -> u32 {
        1
    }
}

pub(crate) fn in_macro() -> u32 {
    1
}

pub(crate) fn in_file() {}

pub(crate) fn in_impl() {}

pub(crate) fn in_function() {}

pub(crate) fn imported() {}

pub(crate) fn in_code() {}

pub(crate) fn unused() {}
