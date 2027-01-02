//! [`Secret`], the type the exporters take credentials as.

use std::fmt;

/// A secret text value, such as a token or a password, that formatting never reveals.
///
/// `Debug` prints `Secret(<redacted>)`, with neither the content nor the length. There is no
/// `Display`. The buffer is overwritten when the value is dropped; that is best effort and covers
/// neither clones nor copies made by the allocator or the caller.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Secret;
///
/// let secret = Secret::new("hunter2");
/// assert_eq!(secret.expose_secret(), "hunter2");
/// assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
/// ```
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value` as it is.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrows the secret content.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        // Reading the buffer keeps the optimiser from removing the fill before the free.
        std::hint::black_box(&bytes);
    }
}
