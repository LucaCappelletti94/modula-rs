use super::*;

mod nested;

struct Local;

#[test]
fn uses_the_crate() {
    assert_eq!(crate::helper::in_macro(), 1);
    assert_eq!(Shared.method(), 1);
    code();
}
