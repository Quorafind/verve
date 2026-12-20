//! ECMAScript `%Iterator%` constructor, `%IteratorPrototype%` helpers, and `WrapForValidIterator`.

pub(crate) mod iterator_constructor;
pub(crate) mod iterator_helper;
pub(crate) mod iterator_prototype;
pub(crate) mod wrap_for_valid_iterator;

#[cfg(test)]
mod tests;

pub(crate) use iterator_constructor::IteratorConstructor;
pub(crate) use iterator_helper::IteratorHelper;
pub(crate) use iterator_prototype::Iterator;
pub(crate) use wrap_for_valid_iterator::WrapForValidIterator;
