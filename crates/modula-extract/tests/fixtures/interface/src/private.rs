pub struct Aliased<T>(pub(crate) T);

impl<T> Aliased<T> {
    pub fn exposed(&self) -> Chained {
        Chained
    }

    pub(crate) fn internal(&self) -> Unexposed {
        Unexposed
    }
}

pub struct Chained;

impl Chained {
    pub fn chained(&self) {}
}

pub struct Unexposed;

impl Unexposed {
    pub fn unexposed(&self) {}
}

pub struct Returned(pub(crate) Field);

impl Returned {
    pub fn called(&self) {}
}

pub struct Field;

impl Field {
    pub fn hidden(&self) {}
}

pub(super) trait Profile {
    type Checkpoint;
}

struct Local;

impl Profile for Returned {
    type Checkpoint = Field;
}

impl Profile for Local {
    type Checkpoint = Field;
}

impl Iterator for Returned {
    type Item = Aliased<u8>;

    fn next(&mut self) -> Option<Self::Item> {
        None
    }
}
