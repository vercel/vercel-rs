//! The evaluation engine: the compiled datafile model and a port of
//! `evaluate.ts` with the JavaScript semantics it relies on.

pub(crate) mod eval;
pub(crate) mod js;
pub(crate) mod model;

#[cfg(test)]
mod tests;
