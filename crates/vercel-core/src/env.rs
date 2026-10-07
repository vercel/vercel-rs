//! Reading environment variables without leaving copies of secrets behind.
//!
//! `std::env::var` copies a value into a plain `String`, and on invalid UTF-8
//! returns the raw bytes inside the error; both are later freed unwiped. Use
//! these helpers for any variable that holds, or may hold, a secret.
//!
//! Copies made by the OS or by std while reading the environment (for example
//! UTF-16 buffers on Windows) are outside our control.

use secrecy::zeroize::Zeroize;

use crate::{Error, Result, Token};

/// `true` if `name` is set to a non-empty value.
///
/// The value is read only to check that it is non-empty, then wiped, so this is
/// safe for variables that hold credentials.
pub fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        let mut bytes = value.into_encoded_bytes();
        let set = !bytes.is_empty();
        bytes.zeroize();
        set
    })
}

/// Reads a secret into a [`Token`], wiping every intermediate copy we own.
///
/// Returns `Ok(None)` if the variable is unset or empty, and an error naming
/// the variable (never its value) if it is not valid UTF-8.
pub fn token(name: &str) -> Result<Option<Token>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    // Converts in place: the `OsString` buffer becomes the `String` buffer.
    match String::from_utf8(value.into_encoded_bytes()) {
        Ok(value) if value.is_empty() => Ok(None),
        // `Token::from(String)` zeroizes the source buffer.
        Ok(value) => Ok(Some(Token::from(value))),
        Err(invalid) => {
            let mut bytes = invalid.into_bytes();
            bytes.zeroize();
            Err(Error::config(format!(
                "environment variable {name} is not valid UTF-8"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSET: &str = "VERCEL_CORE_TEST_SURELY_UNSET_7F3A9C";

    #[test]
    fn unset_variables() {
        assert!(!is_set(UNSET));
        assert!(token(UNSET).unwrap().is_none());
    }
}
