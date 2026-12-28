//! Exports the target triple `ship` is built for as `SHIP_HOST`, which
//! `src/toolchain.rs` uses as the host triple of installed toolchains.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=SHIP_HOST={target}");
}
