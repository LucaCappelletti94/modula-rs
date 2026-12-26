//! Fixture exercising types that a wider interface names.

mod private;

/// Exposes a type of a private module under another name.
pub type Alias = private::Aliased<u8>;

/// Returns a type that callers cannot name but whose methods they can call.
pub fn returned() -> private::Returned {
    private::Returned(private::Field)
}
