//! Flag declarations.

use std::fmt;
use std::marker::PhantomData;

use serde::Serialize;

use crate::source::{DefaultSource, FlagSource, Local};

/// A feature flag: key, default and optional metadata, declared once as a
/// `const`. `S` is its source; plain flags use the current project's Vercel
/// Flags.
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use vercel_flags::Flag;
///
/// pub const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
///
/// #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
/// #[serde(rename_all = "kebab-case")]
/// pub enum Checkout { Classic, OnePage }
///
/// pub const CHECKOUT: Flag<Checkout> = Flag::builder("checkout")
///     .description("Checkout flow")
///     .options(&[(Checkout::Classic, "Classic"), (Checkout::OnePage, "One page")])
///     .default_value(Checkout::Classic);
/// ```
///
/// A flag is plain data: it knows no client. Defaults that cannot be built in
/// a `const` (a `String`) use the same builder in a function or `LazyLock`.
pub struct Flag<T: 'static, S: FlagSource = DefaultSource> {
    key: &'static str,
    description: Option<&'static str>,
    options: &'static [(T, &'static str)],
    pub(crate) decide: Option<fn(&S::Context) -> T>,
    default: T,
    _source: PhantomData<fn() -> S>,
}

impl<T: 'static, S: FlagSource> Flag<T, S> {
    /// A flag with only a key and a default.
    pub const fn new(key: &'static str, default: T) -> Self {
        Self {
            key,
            description: None,
            options: &[],
            decide: None,
            default,
            _source: PhantomData,
        }
    }

    /// Starts a flag with metadata; the default comes last, which keeps the
    /// whole chain `const`.
    pub const fn builder(key: &'static str) -> FlagBuilder<T, S> {
        FlagBuilder {
            key,
            description: None,
            options: &[],
            decide: None,
        }
    }

    /// The flag's key, as named in the provider.
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The value served when the flag cannot be evaluated.
    pub const fn default_value(&self) -> &T {
        &self.default
    }

    /// The flag's metadata without its type, e.g. to list flags.
    pub fn definition(&self) -> FlagDefinition
    where
        T: Serialize,
    {
        FlagDefinition {
            key: self.key,
            description: self.description,
            default_value: serde_json::to_value(&self.default).ok(),
            options: self
                .options
                .iter()
                .filter_map(|(value, label)| Some((serde_json::to_value(value).ok()?, *label)))
                .collect(),
        }
    }
}

impl<T: Clone + 'static, S: FlagSource> Clone for Flag<T, S> {
    fn clone(&self) -> Self {
        Self {
            key: self.key,
            description: self.description,
            options: self.options,
            decide: self.decide,
            default: self.default.clone(),
            _source: PhantomData,
        }
    }
}

impl<T: fmt::Debug + 'static, S: FlagSource> fmt::Debug for Flag<T, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Flag")
            .field("key", &self.key)
            .field("default", &self.default)
            .field("source", &std::any::type_name::<S>())
            .finish_non_exhaustive()
    }
}

/// Builds a [`Flag`] with metadata. Created by [`Flag::builder`]; every
/// method is `const`.
#[must_use]
pub struct FlagBuilder<T: 'static, S: FlagSource> {
    key: &'static str,
    description: Option<&'static str>,
    options: &'static [(T, &'static str)],
    decide: Option<fn(&S::Context) -> T>,
}

impl<T: 'static, S: FlagSource> fmt::Debug for FlagBuilder<T, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagBuilder")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl<T: 'static, S: FlagSource> FlagBuilder<T, S> {
    /// A human-readable description.
    pub const fn description(self, description: &'static str) -> Self {
        Self {
            description: Some(description),
            ..self
        }
    }

    /// Labelled values the flag can take.
    pub const fn options(self, options: &'static [(T, &'static str)]) -> Self {
        Self { options, ..self }
    }

    /// Finishes the flag with its default.
    pub const fn default_value(self, default: T) -> Flag<T, S> {
        Flag {
            key: self.key,
            description: self.description,
            options: self.options,
            decide: self.decide,
            default,
            _source: PhantomData,
        }
    }
}

impl<T: 'static, C: 'static> FlagBuilder<T, Local<C>> {
    /// Decides the flag in code from the context `C` (the evaluator's
    /// entities). Only flags of a [`Local`] source take one. A plain function
    /// or a closure without captures keeps the flag `const`; name the
    /// closure's parameter type: `|user: &User| …`.
    ///
    /// A provider's flag cannot take one:
    ///
    /// ```compile_fail,E0599
    /// use vercel_flags::Flag;
    ///
    /// const SALE: Flag<bool> = Flag::<bool>::builder("sale").decide(|_: &()| true).default_value(false);
    /// ```
    pub const fn decide(self, decide: fn(&C) -> T) -> Self {
        Self {
            decide: Some(decide),
            ..self
        }
    }
}

/// A flag's metadata without its type: key, description, default and
/// options as JSON. Lists flags of different types, e.g. for discovery.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct FlagDefinition {
    /// The flag's key.
    pub key: &'static str,
    /// The description, if any.
    pub description: Option<&'static str>,
    /// The default as JSON (`None` if it does not serialize).
    pub default_value: Option<serde_json::Value>,
    /// Labelled options as JSON.
    pub options: Vec<(serde_json::Value, &'static str)>,
}
