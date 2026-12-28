//! A hash that is the same on every machine and with every compiler.
//!
//! The names of build directories and the records of what was built are
//! made of hashes that must not change when `ship` is rebuilt with another
//! Rust version, which rules out `std`'s `DefaultHasher`. This is SHA-256
//! over a stream of fields, each written with its length so that
//! `("ab", "c")` and `("a", "bc")` differ; the first 8 bytes are kept, as
//! 16 hexadecimal digits, which is the size cargo uses for the same purpose
//! and what [`crate::gc`] recognises as a unit hash.

use purecrypto::hash::sha256;
use std::ffi::OsStr;
use std::path::Path;

/// Collects the fields of one hash.
#[derive(Debug, Clone, Default)]
pub struct StableHasher {
    data: Vec<u8>,
}

impl StableHasher {
    /// A hasher with nothing in it.
    pub fn new() -> StableHasher {
        StableHasher::default()
    }

    /// Adds a field of raw bytes.
    pub fn bytes(&mut self, bytes: &[u8]) -> &mut StableHasher {
        self.data
            .extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.data.extend_from_slice(bytes);
        self
    }

    /// Adds a text field.
    pub fn str(&mut self, text: &str) -> &mut StableHasher {
        self.bytes(text.as_bytes())
    }

    /// Adds a field that is a path or another string of the system.
    pub fn os(&mut self, text: &OsStr) -> &mut StableHasher {
        self.bytes(text.as_encoded_bytes())
    }

    /// Adds a path.
    pub fn path(&mut self, path: &Path) -> &mut StableHasher {
        self.os(path.as_os_str())
    }

    /// Adds a number.
    pub fn u64(&mut self, value: u64) -> &mut StableHasher {
        self.data.push(0xff);
        self.data.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// Adds a flag.
    pub fn bool(&mut self, value: bool) -> &mut StableHasher {
        self.u64(u64::from(value))
    }

    /// Adds a list of text fields; the number of items is part of it.
    pub fn strs<S: AsRef<str>>(&mut self, items: &[S]) -> &mut StableHasher {
        self.u64(items.len() as u64);
        for item in items {
            self.str(item.as_ref());
        }
        self
    }

    /// The hash of everything added: 16 hexadecimal digits.
    pub fn finish(&self) -> String {
        let digest = sha256(&self.data);
        let mut out = String::with_capacity(16);
        for byte in &digest[..8] {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_value_and_field_boundaries() {
        // Fixed forever: build directories are named by this.
        let mut h = StableHasher::new();
        h.str("ship").u64(1).bool(true).strs(&["a", "b"]);
        assert_eq!(h.finish(), "83cbde761ff00f3a");
        let one = StableHasher::new().str("ab").str("c").finish();
        let two = StableHasher::new().str("a").str("bc").finish();
        assert_ne!(one, two);
        let list = StableHasher::new().strs(&["a", "b"]).finish();
        let flat = StableHasher::new().str("a").str("b").finish();
        assert_ne!(list, flat);
        assert_eq!(StableHasher::new().finish().len(), 16);
    }
}
