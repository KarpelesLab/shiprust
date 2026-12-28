//! Tests of the resolver. All offline: registries are synthetic, fed to
//! the resolver as index lines. The tests that talk to crates.io are
//! `#[ignore]`d.

use super::*;
use crate::registry;
use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::time::Instant;

mod real;
