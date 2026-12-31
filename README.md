# shiprust

[![CI](https://github.com/KarpelesLab/shiprust/actions/workflows/ci.yml/badge.svg)](https://github.com/KarpelesLab/shiprust/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/shiprust.svg)](https://crates.io/crates/shiprust)
[![docs.rs](https://img.shields.io/docsrs/shiprust)](https://docs.rs/shiprust)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

`ship` is a replacement for `cargo`. It takes cargo's commands and
arguments (`ship build`, `ship test -p foo`, ...), reads the same
`Cargo.toml`, `Cargo.lock` and `.cargo/config.toml`, and does the work
itself: it resolves the dependencies, downloads them, and runs `rustc`. It
does not run cargo, and does not need one installed.

It is not complete. What works and what does not is listed below; what is not
supported is refused with a message, not ignored.

What it does differently from cargo:

- **Target directory outside the source tree.** Each project builds into its
  own directory under `/tmp/ship`, such as
  `/tmp/ship/home-me-projects-myapp`, instead of `./target`.
- **Old build artifacts are removed.** Whatever has not been used for a week
  is deleted, in the background, once a day.
- **`+toolchain` without rustup.** `ship +1.95 test` and `ship +nightly build`
  work on their own, and a toolchain that is missing is downloaded from the
  Rust distribution server.
- **Builds run at low priority.** CPU niceness and I/O priority are lowered.
- **Builds are sized to the available memory.** A compilation is not started
  while the machine is short of memory.

## Install

```sh
cargo install shiprust
```

This installs the `ship` binary. It needs a Rust toolchain to compile with:
one under `~/.rustup/toolchains`, a `rustc` on `PATH`, or one it downloads
itself.

## What works

- `ship build`, `ship check`, `ship run`, `ship test`, `ship bench`,
  `ship doc`, `ship clippy`, `ship fmt`, `ship clean`, `ship update`, with
  cargo's output and exit statuses.
- Package selection: `-p`, `--workspace`, `--exclude`, default members,
  `--manifest-path`. `-p` takes cargo's package ID specs (`name`,
  `name@1.2`, a URL) and may name a dependency; `*` and `?` match workspace
  members.
- Target selection: `--lib`, `--bin`, `--bins`, `--example`, `--examples`,
  `--test`, `--tests`, `--bench`, `--benches`, `--all-targets`, and
  `required-features`.
- Features: `-F`/`--features`, `--all-features`, `--no-default-features`.
- Profiles: `--release`, `--profile`, the `[profile]` tables of the
  manifest, those of `.cargo/config.toml` and `--config`, and the
  `CARGO_PROFILE_<NAME>_<KEY>` variables, layered as cargo layers them.
- `--target <triple>` and `build.target` (one target per build).
- `-j`, `--keep-going`, `--locked`, `--offline`, `--frozen`, `--target-dir`,
  `-v`, `-q`, `--color`, `--message-format short`, `-C`, `--config`.
- `--message-format json` (and `json-diagnostic-short`,
  `json-diagnostic-rendered-ansi`, `json-render-diagnostics`): cargo's
  messages on standard output, for `build`, `check`, `test`, `bench`,
  `clippy` and `doc`.
- Dependencies from crates.io (sparse index, no credentials), from a path,
  and from git (HTTPS and SSH, shallow fetch, submodules). Over HTTPS the
  user name and password are those of the URL or of git's credential
  helpers, when the server asks. `ssh://` runs your `ssh`, with its
  configuration, agent and known hosts, or what `GIT_SSH_COMMAND`,
  `core.sshCommand` or `GIT_SSH` names, as git does. `Cargo.lock` is read, and written when it changes. Two
  spellings of one git URL (`.git` at the end or not, another case of the
  host) are one repository, fetched once.
- `[patch]` tables, of the root manifest and of the configuration: a path,
  a git repository or a registry in place of a package of crates.io, of
  another registry or of a git repository, with cargo's rules, lock file
  (`[[patch.unused]]`) and warnings.
- Other registries with a sparse index (`[registries.<name>] index =
  "sparse+https://..."`, `registry = "<name>"` on a dependency), without
  credentials, and crates.io replaced (`[source.crates-io] replace-with`)
  by a sparse mirror, a `directory` (what `cargo vendor` makes) or a
  `local-registry`. The status lines name the registry as cargo's do.
- `ship tree` (`-e`, `-i`, `--prune`, `--depth`, `--prefix`, `--no-dedupe`,
  `-d`, `--charset`, `-f`, `--target`, package and feature selection),
  `ship metadata --format-version 1` (`--no-deps`, `--filter-platform`,
  features), `ship generate-lockfile`, `ship fetch`, `ship pkgid` and
  `ship locate-project`, with cargo's output.
- `ship add` and `ship remove`: cargo's forms (`name@req`, `--path`,
  `--git`, `--dev`, `--build`, `--target`, `--features`, `--optional`,
  `--rename`, ...). `Cargo.toml` is edited in place and comes out as cargo
  writes it: comments, layout and line endings stay. `ship remove` also
  takes the package out of the features and of the `[profile]` package
  overrides that name it.
- The `[alias]` table of the configuration and `CARGO_ALIAS_<NAME>`. The
  configuration is the one the command runs with: `-C` and `--config`
  count.
- Build scripts, procedural macros, workspaces, incremental compilation.
- `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `build.rustflags`,
  `target.<triple>.rustflags`, `target.<triple>.linker`, `build.jobs`,
  `build.target-dir`, `RUSTC_WRAPPER`.
- `build.build-dir` (`CARGO_BUILD_BUILD_DIR`): the intermediate files (what
  each unit compiles to, fingerprints, incremental state, build script
  output) go there and the final ones stay in the target directory, as in
  cargo. `ship clean` cleans both; `ship gc` and the automatic cleanup
  only know the target directory.
- `ship run`: cargo's choice of the binary (`--bin`, `--example`,
  `default-run`), arguments after `--`, through `target.<triple>.runner`
  (or `target.'cfg(..)'.runner`) when there is one.
- `ship test`: unit and integration tests, then the documentation tests
  (`--doc` for those alone), a test name filter, arguments after `--`,
  `--no-run`, `--no-fail-fast`. Tests and benchmarks run through
  `target.<triple>.runner` when there is one.
- `ship doc`: the selected packages and their dependencies, `--no-deps`,
  `--document-private-items`, `--open`, `RUSTDOCFLAGS` and
  `build.rustdocflags`. Documentation that is up to date is not made again.
- `ship bench`: the `bench` profile, `--bench` passed to the benchmarks, a
  name filter, arguments after `--`, `--no-run`, `--no-fail-fast`.
- `ship clippy`: `ship check` through the toolchain's `clippy-driver`, lint
  arguments after `--`, `--no-deps`. What is not a workspace member is
  checked once for `ship check` and `ship clippy`.
- `ship fix` and `ship clippy --fix`: the suggestions the compiler (or
  clippy) marks as safe to apply are written into the sources, as `cargo
  fix` does (`Fixed src/lib.rs (2 fixes)`), with `--allow-dirty`,
  `--allow-staged`, `--allow-no-vcs`, `--broken-code`, `--edition` and
  `--edition-idioms`. Files are only touched in a clean git repository
  unless told otherwise. `--edition` takes each selected package to the
  edition after its own, and renames the keys of `Cargo.toml` that the 2024
  edition no longer reads (`dev_dependencies`, `crate_type`,
  `default_features`, `[project]`), leaving the rest of the file as it is;
  `edition` itself is changed by hand afterwards, as with cargo.
- `ship rustc` and `ship rustdoc`: arguments after `--` for the compiler
  or `rustdoc` of the one target built, `ship rustc --crate-type` and
  `--profile check|test|bench`.
- `--timings`: `<target-dir>/cargo-timings/ship-timing.html`, one page
  showing when each unit was compiled, how many at once, and when the
  memory gate held jobs back.
- `ship fmt`: the toolchain's `rustfmt` on the targets of the workspace
  members, `--check`, `-p`, arguments after `--`. `--all` adds the
  packages the members depend on by path, as cargo-fmt does. Nothing is
  compiled.
- `ship clean`: `-p`, `--release`, `--profile`, `--target`, `--doc`,
  `-n`/`--dry-run`. A directory that does not look like a target directory
  is not touched.
- `ship update`: everything, or the packages named; `--recursive`,
  `--precise` (a version, or for a git dependency a commit id, short or
  full), `--workspace`, `--dry-run`. The `Cargo.lock` written is the one
  cargo writes.
- `ship install` and `ship uninstall`: a package of crates.io
  (`name[@version]`, `--version`), of a directory (`--path`) or of a git
  repository (`--git`, `--branch`, `--tag`, `--rev`); `--bin`, `--bins`,
  `--example`, `--examples`, features, `--locked`, `--profile`, `--debug`,
  `--target`, `--root`, `--force`, `--no-track`, `--list`. What is
  installed is recorded in cargo's `.crates.toml` and `.crates2.json`, so
  cargo and `ship` see each other's installs. A package of crates.io or
  of git is built from the cache, which is not written to, and is
  installed again only when the version, source, features, profile, target
  or binaries differ from what is recorded.
- `ship new` and `ship init`: `--bin`, `--lib`, `--name`, `--edition`,
  `--vcs git|none`; cargo's files, its checks of the name, and the new
  member added to the workspace above. The git repository is made without
  `git`, on the branch your git configuration names (`init.defaultBranch`),
  `master` without one.
- `ship package`: `--list`, `--no-verify`, `--no-metadata`,
  `--allow-dirty`, `--exclude-lockfile`, `-p`, `--workspace`, `--exclude`,
  features, `--target-dir`. The archive inside the `.crate` file is byte
  for byte cargo's (file list, rewritten `Cargo.toml`, `Cargo.lock`,
  `.cargo_vcs_info.json`); only its gzip compression differs. It is then
  unpacked and built by `ship`.
- `ship publish`: `--dry-run`, `--registry`, `--index`, `--no-verify`,
  `--allow-dirty`, `-p`, `--workspace` (in dependency order). cargo's
  upload, then the wait for the index (`publish.timeout`).
- `ship login` and `ship logout`: the token of `$CARGO_HOME/
  credentials.toml`, read from standard input. Tokens also come from
  `CARGO_REGISTRY_TOKEN`, `CARGO_REGISTRIES_<NAME>_TOKEN` and the
  configuration, and are sent to a registry that says `auth-required`.
- `ship yank` (`--version`, `--undo`), `ship owner` (`--add`, `--remove`,
  `--list`) and `ship search` (`--limit`).
- `ship info <name>[@<version>]` (`--registry`, `--index`): the manifest
  of a package of the workspace, of its lock file or of the registry, as
  `cargo info` prints it.
- `ship config get [KEY]` (`--format toml|json|json-value`,
  `--show-origin`, `--merged yes|no`): the configuration as `ship` reads
  it, in the output of `cargo config get`, which cargo has on its nightly
  channel only.
- `ship vendor`: `[path]`, `--sync`, `--no-delete`, `--versioned-dirs`,
  `--respect-source-config`, for packages of registries and of git
  repositories, with cargo's files and configuration. Building from the
  vendored directory works for both (a vendored git repository needs the
  `Cargo.lock`, as with cargo).
- `ship toolchain`, `ship component` and `ship target`: see
  [Toolchains](#toolchains).
- `ship gc`: see [Cleanup](#cleanup).
- `ship version` (`--version`), `ship --list`, `ship help`,
  `ship --explain`.

`ship` builds and tests itself this way.

## Not supported yet

- `ship report` is refused: ``ship: `report` is not supported yet``.
- Not planned: `ship miri` (Miri stands in for the compiler and builds its
  own standard library), and `read-manifest` and `verify-project`, which
  cargo deprecated (`ship metadata --no-deps` does both). Each is an error
  that says so.
- Credential providers other than cargo's `cargo:token`, and asymmetric
  tokens.
- `-p` naming a dependency that is in the graph but that the selected
  features and platform do not build (one for another platform).
- `ship rustc --print`, `ship fmt --message-format`, `ship update
  --breaking`.
- Registries with a git index, and the replacement of a source by a git
  repository, or of a source other than crates.io by anything but a
  directory.
- `ship tree` with several `--target` or `-e public`; `ship add
  --registry`, `--public` and `--base`.
- `[replace]`.
- `--unit-graph`, `--artifact-dir`, `--future-incompat-report`,
  `-Z` flags and `cargo-features`.
- Profile `rustflags` (unstable in cargo, which refuses it on stable too).
- Artifact dependencies, several build scripts in one package, per-package
  targets, `metabuild`, path bases.
- `ship install --registry` and `--index`, and installing a package of
  the current workspace by its name alone (use `--path`).
- `ship new --vcs hg|pijul|fossil` and `--registry`.

## Differences from cargo

Besides what the top of this page lists, in small things:

- An alias given with `--config 'alias.x = "..."'` works. cargo reads its
  aliases before `--config`.
- `ship add` and `ship remove` refuse the few manifest shapes they cannot
  edit faithfully: an inline table with dotted keys, adding to an inline
  table that ends with a comma, removing an entry that shares its line.
- `ship update --precise` takes one package at a time.
- Unused dependencies are warned about by default, as in cargo 1.101, with
  its wording and under its lint (`unused_dependencies` in `[lints.cargo]`
  or `[workspace.lints.cargo]`; `deny` fails the command). `ship test` says
  what `ship build` would whenever it compiles every library and binary of
  the package, and never calls a dev-dependency unused; `cargo test` counts
  differently, so it can miss an unused dependency or name one that is used.
  A compiler older than 1.81 is not asked. `ship fetch` does not look for
  build-dependencies without a build script. The other lints of
  `[lints.cargo]` are not implemented.
- `ship` warns about the unknown and deprecated keys of a manifest in
  cargo's words; the errors of a manifest are in `ship`'s own form.
- `ship config get` shows what `ship` uses: an array that several
  configuration files set is the nearest file's (cargo joins them), and
  the paths of the `[source]` and `[patch]` tables are absolute.
- `ship info` writes no `Cargo.lock` where there is none.
- `ship new` writes no sample hooks. A package
  name outside ASCII is checked with a shorter rule than cargo's Unicode
  table: a few rare characters are judged differently.
- `ship metadata`: `target_directory` is where `ship` builds;
  `{workspace-path-hash}` in `build.build-dir` is refused.
- `ship package` never takes files of `.git`; cargo does with `include =
  ["*"]`.
- A git repository that cannot be fetched is reported in cargo's words, but
  the last line, the cause, is `ship`'s own. `net.git-fetch-with-cli` is
  not used.
- `ship vendor --respect-source-config`, when the configuration already
  names the directory being written, leaves the packages that are there;
  cargo removes them and then fails to copy them.
- The caches are `ship`'s own (see [Caches](#caches)).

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
| `target-dir` | `true` | `false` builds into `./target` at the workspace root, as cargo does. |
| `target-root` | `<temp dir>/ship` | Directory holding the per-project target directories. |
| `gc` | `true` | Automatic background cleanup. |
| `gc-interval` | `"1d"` | At most one automatic cleanup per interval. |
| `gc-max-age` | `"7d"` | Remove artifacts not used for this long. |
| `gc-max-size` | unset | Then remove the least recently used artifacts until under this size. |
| `gc-cache-src-max-age` | `"30d"` | Remove unpacked crate sources and git checkouts not used for this long. |
| `gc-cache-max-age` | `"90d"` | Remove downloads (crate files, index files, git repositories) not used for this long. |
| `gc-cache-max-size` | unset | Then remove the least recently used cache entries until under this size. |
| `rustc` | unset | Path of the compiler to use, instead of selecting a toolchain. |
| `auto-install` | `true` | Download a toolchain that is asked for and is not installed. |
| `toolchain-profile` | `"default"` | What to install: `minimal` is rustc and rust-std; `default` adds clippy and rustfmt. |
| `toolchain-components` | unset | The components to install instead of the profile's, such as `["rustc", "rust-std", "clippy", "rustfmt", "cargo"]` to have cargo too. Must name `rustc` and `rust-std`. |
| `registry-connections` | `16` | How many requests to crates.io run at once (1 to 256). |
| `nice` | `10` | CPU niceness (0 to 19); `false` leaves it alone. |
| `ionice` | `"idle"` | I/O priority: `"idle"`, `"best-effort"` or `"best-effort:N"` (0 to 7); `false` leaves it alone. |
| `nice-run` | `false` | Whether the program `ship run` starts is lowered too. |
| `pipelining` | `true` | Start the crates that depend on a library as soon as its metadata is written, before its code is generated. |
| `mem-per-job` | `"1.5G"` | Memory to count for each parallel job; `false` or `0` turns the memory gate off. |
| `oom-score-adj` | `500` | Make the compilers and build scripts the first to go if memory runs out (0 to 1000); `false` leaves it alone. |

Durations take `s`, `m`, `h`, `d` or `w` (a bare number is days); sizes take
`K`, `M`, `G` or `T`.

A configuration file that does not parse is an error.

## Target directory

The directory is named after the workspace root: `/home/me/projects/myapp`
builds into `/tmp/ship/home-me-projects-myapp`. A target directory chosen
explicitly wins, in this order: `--target-dir`, `CARGO_TARGET_DIR` (or
`CARGO_BUILD_TARGET_DIR`), `build.target-dir` in cargo's configuration.

The root is created private to you (mode 0700). If `/tmp/ship` already exists
and belongs to someone else, is a symbolic link, or is writable by others,
`ship` uses `/tmp/ship-<uid>` instead, and refuses to build if that is not
safe either.

Each target directory holds a `.ship-project` file naming the project it
belongs to. The layout inside is `ship`'s own, not cargo's; the final
binaries are where cargo puts them (`debug/`, `release/`,
`<triple>/debug/`).

## Caches

Downloads are kept under `$CARGO_HOME/ship/` (`~/.cargo/ship/` by default):
the crates.io index and crates in `registry/crates.io/`, git repositories in
`git/`. They are not shared with cargo's own caches.

## Cleanup

Once per `gc-interval`, a build starts a detached, lowest-priority helper
that goes through every project under the root and removes:

- artifacts not used (read or written) for `gc-max-age`;
- then, if `gc-max-size` is set, the least recently used artifacts until the
  total is under it (nothing used in the last hour);
- the whole directory of a project whose source no longer exists;
- from the caches of what `ship` downloaded (`$CARGO_HOME/ship`), unpacked
  sources not used for `gc-cache-src-max-age` and downloads not used for
  `gc-cache-max-age`, then the least recently used until under
  `gc-cache-max-size` if it is set. What another `ship` is downloading or
  unpacking is left alone. `ship gc --cache` does this alone.

Artifacts that only make sense together, such as a build script's output and
the record that it ran, are removed together, so a cleanup only ever causes a
rebuild.

Only directories under the root are cleaned automatically. To clean by hand:

```
ship gc [--all | --cache] [--max-age <duration>] [--max-size <size>]
        [--target-dir <dir>] [-n|--dry-run] [-q|--quiet]
```

| Command | Cleans |
|---|---|
| `ship gc` | The current project's target directory, wherever it is, and its `build.build-dir` if that is another. |
| `ship gc --all` | Every project under the root, and the caches. |
| `ship gc --cache` | The caches. |

`--max-age` and `--max-size` are for everything the command cleans. With
`--all`, `--max-size` is one limit for the projects and the caches together,
and what was used least recently goes first, whichever it is in. Without them
the `gc-max-*` settings are for the projects and the `gc-cache-*` settings for
the caches.

`ship clean` is cargo's: it removes the target directory of the current
project, or with `-p` what was built of the packages named.

"Last used" relies on file access times. On a filesystem mounted `noatime`
artifacts look unused from the moment they were built, which costs extra
rebuilds but breaks nothing.

## Toolchains

`ship` picks the compiler itself. The first of these that applies wins:

1. `ship +<spec> ...`;
2. `[ship] rustc` (or `SHIP_RUSTC`);
3. `RUSTUP_TOOLCHAIN`;
4. a `rustup override`, a `rust-toolchain` or a `rust-toolchain.toml` file,
   in the current directory or one above it;
5. rustup's default toolchain;
6. the first `rustc` on `PATH` that is not a rustup proxy;
7. `stable` for the host.

`<spec>` is what rustup accepts: `stable`, `beta`, `nightly`, a version
(`1.95`, `1.95.0`), a dated channel (`nightly-2026-01-01`), each optionally
followed by a target triple, or the name of a custom toolchain.

Toolchains live where rustup keeps them, `~/.rustup/toolchains` (or
`$RUSTUP_HOME/toolchains`), under the same names, so the two can share them.
rustup itself is not needed, and its proxies are never run. `+1.95` uses the
toolchain installed as `1.95` if there is one, otherwise the highest
installed `1.95.x`.

A toolchain that is not installed is downloaded from
`https://static.rust-lang.org` (or `$RUSTUP_DIST_SERVER`), checked against
the SHA-256 published in the channel manifest, and installed. An installed
`stable`, `beta` or `nightly` is used as it is: `ship` does not update it.

`ship clippy` and `ship fmt` use the `clippy-driver` and the `rustfmt` of
the selected toolchain, and `--target <triple>` its standard library for
that target. When the toolchain lacks one of them, `ship` adds the
component to it first (`clippy`, `rustfmt`, `rust-std` for the target),
unless `auto-install` is `false` or the toolchain is not one it can change
(a custom or linked toolchain, a distribution's compiler): then it says
what is missing and how to get it.

What rustup's commands of the same names do, without rustup:

```sh
ship toolchain list
ship toolchain install 1.95 nightly-2026-01-01 --profile minimal -c rust-src -t wasm32-unknown-unknown
ship toolchain uninstall 1.95
ship component list [--installed]            # of the toolchain selected here
ship component add rust-src rust-docs [--toolchain 1.95]
ship component remove clippy
ship target list [--installed]
ship target add wasm32-unknown-unknown [--toolchain nightly]
ship target remove wasm32-unknown-unknown
```

Components are recorded the way rustup records them, so a toolchain stays
one rustup can use and change. The toolchains `ship` installs do not include
the `cargo` component, which `ship` never runs: rustup's `cargo` needs `ship
component add cargo` first, or `cargo` in `toolchain-components`. There is no
`toolchain update`, `link`, `default` or `override` yet.

`ship -vV` shows the compiler that was selected and why.

## Priority and memory

`nice` and `ionice` apply to the build: the compiler, the linker and the
build scripts. Tests run at low priority too. The program `ship run` starts
is left alone unless `nice-run` is set; its build is still lowered.

What the settings become on each system:

| Setting | Linux | macOS | Windows |
|---|---|---|---|
| `nice` | niceness | niceness | priority class: `1` to `18` is below normal, `19` is idle, `0` is no change |
| `ionice = "idle"` | idle class | disk policy `IOPOL_THROTTLE` | very low I/O priority |
| `ionice = "best-effort:N"` | best-effort class, level `N` | `IOPOL_UTILITY`, for any `N` | low I/O priority, for any `N` |

`ship` only lowers priorities: one that is as low already is kept. On Linux
the I/O priority has an effect only with a disk scheduler that honours it
(BFQ, mq-deadline). On Windows `ship run` lowers its own I/O priority during
the build, for the compilers to inherit, and restores it before it starts the
program.

A compilation, a link or a build script is a job. At most `-j` of them run at
once (by default the number of logical CPUs). Before each job after the
first, `ship` reads the available memory. If it does not hold one
`mem-per-job` on top of what is reserved for the jobs started in the last
seconds, the job is not started: `ship` waits for a running job to finish or
for a quarter of a second, and looks again. One job always runs, so a build
makes progress however short of memory the machine is. The available memory
is `MemAvailable` and the limits of the cgroup on Linux, the free, inactive
and purgeable pages on macOS, and the available physical memory on Windows.

The compilers and the build scripts share the `-j` with `ship` through a
jobserver, the protocol of GNU make, so that their threads and the compilers
they start count too. It is a pipe on Linux and macOS and a named semaphore on
Windows. Started by a make that has one, `ship` uses make's.

`oom-score-adj` is set on the compilers and the build scripts only. `ship`
itself and the programs `ship run`, `ship test` and `ship bench` start keep
their score.

Among the jobs that are ready, the one started first is the one with the
longest chain of jobs depending on it.

## Platforms

Linux is where `ship` is developed and where everything above was verified.
macOS and Windows are built and tested in CI. What differs between them is
said where it matters: [priority and memory](#priority-and-memory) above.

## License

MIT, see [LICENSE](LICENSE).
