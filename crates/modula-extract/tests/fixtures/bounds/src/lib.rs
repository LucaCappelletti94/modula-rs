//! Fixture exercising trait-bound edges.

/// A trait used as a bound.
pub trait LocalTrait {}

/// A supertrait.
pub trait Super {}

/// A trait with a supertrait (`Sub -> Super` bound edge).
pub trait Sub: Super {}

/// Reaches `Super` only through `Sub`.
pub trait SubSub: Sub {}

/// Generic function bounded by `LocalTrait` (`f -> LocalTrait` bound edge).
pub fn f<T: LocalTrait>(_t: T) {}

/// Generic struct bounded by `LocalTrait` (`S -> LocalTrait` bound edge), with a
/// generic field so there is no concrete signature edge.
pub struct S<T: LocalTrait> {
    _t: T,
}

/// A trait whose associated type carries a bound.
pub trait Holder {
    /// Bounded by `LocalTrait` (`Held -> LocalTrait` bound edge).
    type Held: LocalTrait;
}

/// Bounds a projection (`projected -> Super` bound edge).
pub fn projected<H: Holder>(_holder: H)
where
    H::Held: Super,
{
}

/// Names a trait only to reach its associated type.
pub type Qualified<H> = <H as Holder>::Held;

/// Names its field's type through an alias (`Aliased -> Name` signature edge).
pub struct Aliased {
    _name: names::Name,
}

/// Holds an alias.
pub mod names {
    /// An alias of a foreign type.
    pub type Name = u32;
}

/// A trait with a parameter.
pub trait Convert<T> {}

/// Named only as a trait argument of an impl.
pub struct Input;

/// Named only in a `where` clause of an inherent impl.
pub struct Output;

/// Everything it depends on is written in its impls.
pub struct Wrapper<H> {
    _holder: H,
}

impl<H: Holder> Convert<Input> for Wrapper<H> where H::Held: Super {}

impl<H> Wrapper<H> where H: Convert<Output> {}

/// Implements a trait away from the type and the trait.
pub mod elsewhere {
    impl super::Convert<super::Input> for super::Aliased {}

    impl<T: super::Super> super::Convert<super::Output> for Option<T> {}
}
