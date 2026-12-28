# shiprust

[![CI](https://github.com/KarpelesLab/shiprust/actions/workflows/ci.yml/badge.svg)](https://github.com/KarpelesLab/shiprust/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/shiprust.svg)](https://crates.io/crates/shiprust)
[![docs.rs](https://img.shields.io/docsrs/shiprust)](https://docs.rs/shiprust)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

`ship` is a replacement for `cargo`, with improvements. It takes the same
commands and arguments (`ship build`, `ship test -p foo`, ...), sets up a few
things cargo leaves to you, and then runs the real cargo:

- **Target directory outside the source tree.** Each project builds into its
  own directory under `/tmp/ship`, such as
  `/tmp/ship/home-me-projects-myapp`, instead of `./target`.
- **Old build artifacts are removed.** Whatever has not been used for a week
  is deleted, in the background, once a day. A debug target directory no
  longer grows without bound.
- **`+toolchain` without rustup.** `ship +1.95 test` and `ship +nightly build`
  work on their own, and a toolchain that is missing is downloaded from the
  Rust distribution server.
- **Builds run at low priority.** CPU niceness and I/O priority are lowered,
  so a build does not make the machine sluggish.
- **Builds are sized to the available memory.** The number of parallel jobs
  is capped by the free RAM, and where the system allows it the build is kept
  out of swap.

## Install

```sh
cargo install shiprust
```

This installs the `ship` binary. It needs a `cargo` to run: one on `PATH`, or
a toolchain under `~/.rustup/toolchains`.

## Configuration

Settings go in a `[ship]` table of cargo's own configuration files
(`~/.cargo/config.toml`, or `.cargo/config.toml` in a project or one of its
parent directories). Each one can also be set in the environment, which wins:
`gc-max-age` is `SHIP_GC_MAX_AGE`.

```toml
[ship]
nice = 15
gc-max-age = "14d"
gc-max-size = "200G"
```

| Key | Default | Meaning |
|---|---|---|
| `target-dir` | `true` | `false` leaves the target directory to cargo (`./target`). |
| `target-root` | `<temp dir>/ship` | Directory holding the per-project target directories. |
| `gc` | `true` | Automatic background cleanup. |
| `gc-interval` | `"1d"` | At most one automatic cleanup per interval. |
| `gc-max-age` | `"7d"` | Remove artifacts not used for this long. |
| `gc-max-size` | unset | Then remove the least recently used artifacts until under this size. |
| `auto-install` | `true` | Download a toolchain that `+toolchain` asks for and is not installed. |
| `toolchain-profile` | `"default"` | What to install: `minimal` is rustc, cargo and rust-std; `default` adds clippy and rustfmt. |
| `cargo` | first on `PATH` | The cargo to run when no toolchain is asked for. |
| `nice` | `10` | CPU niceness (0 to 19); `false` leaves it alone. |
| `ionice` | `"idle"` | I/O priority: `"idle"`, `"best-effort"` or `"best-effort:N"` (0 to 7); `false` leaves it alone. |
| `nice-run` | `false` | Whether `ship run` and `ship bench` are lowered too. |
| `mem-per-job` | `"1.5G"` | Memory to allow for each parallel job; `false` removes the cap. |
| `no-swap` | `true` | Keep the build out of swap where an unprivileged way exists. |
| `oom-score-adj` | `500` | Make the build the first to go if memory runs out (0 to 1000); `false` leaves it alone. |

Durations take `s`, `m`, `h`, `d` or `w` (a bare number is days); sizes take
`K`, `M`, `G` or `T`.

## Target directory

The directory is named after the workspace root: `/home/me/projects/myapp`
builds into `/tmp/ship/home-me-projects-myapp`. `ship` stays out of the way
when a target directory is chosen explicitly, with `--target-dir`,
`CARGO_TARGET_DIR` or `build.target-dir` in cargo's configuration.

The root is created private to you (mode 0700). If `/tmp/ship` already exists
and belongs to someone else, is a symbolic link, or is writable by others,
`ship` uses `/tmp/ship-<uid>` instead, and refuses to build if that is not
safe either.

Each target directory holds a `.ship-project` file naming the project it
belongs to.

## Cleanup

Once per `gc-interval`, `ship` starts a detached, lowest-priority helper that
goes through every project under the root and removes:

- artifacts not used (read or written) for `gc-max-age`;
- then, if `gc-max-size` is set, the least recently used artifacts until the
  total is under it (nothing used in the last hour);
- the whole directory of a project whose source no longer exists.

Artifacts that only make sense together, such as a build script's output and
the record that it ran, are removed together, so a cleanup only ever causes a
rebuild.

Only directories under the root are cleaned automatically. To clean by hand:

```
ship gc [--all] [--max-age <duration>] [--max-size <size>]
        [--target-dir <dir>] [-n|--dry-run] [-q|--quiet]
```

Without `--all`, `ship gc` cleans the current project's target directory,
wherever it is.

"Last used" relies on file access times. On a filesystem mounted `noatime`
artifacts look unused from the moment they were built, which costs extra
rebuilds but breaks nothing.

## Toolchains

`ship +<spec> ...` runs the cargo of that toolchain, with the rest of the
toolchain (rustc, rustdoc, clippy, ...) to match. `<spec>` is what rustup
accepts: `stable`, `beta`, `nightly`, a version (`1.95`, `1.95.0`), a dated
channel (`nightly-2026-01-01`), each optionally followed by a target triple,
or the name of a custom toolchain.

Toolchains live where rustup keeps them, `~/.rustup/toolchains` (or
`$RUSTUP_HOME/toolchains`), under the same names, so the two can share them.
rustup itself is not needed. `+1.95` uses the toolchain installed as `1.95`
if there is one, otherwise the highest installed `1.95.x`.

A toolchain that is not installed is downloaded from
`https://static.rust-lang.org` (or `$RUSTUP_DIST_SERVER`), checked against
the SHA-256 published in the channel manifest, and installed. An installed
`stable`, `beta` or `nightly` is used as it is: `ship` does not update it.

Without `+<spec>`, `ship` runs the first `cargo` on `PATH`. If that is a plain
cargo rather than rustup's, `ship` also honours `RUSTUP_TOOLCHAIN` and
`rust-toolchain.toml` when the toolchain they name is installed.

## Priority and memory

`nice` and `ionice` are applied to `ship` itself before it becomes cargo, so
the compiler, linker and build scripts all inherit them. `ship run` and
`ship bench` are left alone by default, because the program they start would
run at low priority too; tests do run at low priority.

Unless a job count is given (`-j`, `CARGO_BUILD_JOBS` or `build.jobs`), the
number of parallel jobs is limited to the available memory divided by
`mem-per-job`.

Keeping a build out of swap needs a memory cgroup the user may manage: a
systemd user session, or a cgroup delegated to the user. Where there is
neither, the job limit is the only protection.

## Platforms

Linux is where everything applies. On macOS the I/O priority uses the
system's throttling policy and there is no swap control; on Windows cargo is
started at below-normal priority and there is no I/O priority, job limit or
swap control.

## License

MIT, see [LICENSE](LICENSE).
