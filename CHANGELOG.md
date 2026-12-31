# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.1](https://github.com/KarpelesLab/shiprust/compare/v0.0.0...v0.0.1) - 2026-12-31

### Added

- *(git)* git dependencies over SSH, by the user's ssh
- *(prio)* I/O priority on Windows, and oscall in place of libc
- *(sched)* the jobserver on Windows, a named semaphore
- *(registry)* check the [source] tables as cargo does
- *(fix)* migrate the manifests with --edition, each package from its edition
- *(manifest)* warn about target editions, cfgs without effect and build metadata
- *(manifest)* warn about manifests as cargo 1.101 does
- *(info)* the dependencies with -v, and path and git dependencies
- *(build)* warn about unused dependencies, as cargo 1.101
- *(git)* user names and passwords for repositories over HTTPS
- *(package)* git's ignore rules in full, and include lists as cargo reads them
- *(registry)* 16 requests at a time through a proxy too
- *(gc)* [**breaking**] --all shares its limits between projects and caches
- *(install)* [**breaking**] toolchains are installed without cargo
- *(fmt)* -p takes several packages, as cargo-fmt's -p a b
- *(cli)* ship info and ship config get; deprecated cargo commands say what to use
- *(vendor)* git dependencies, the original sources, and building from them
- *(build)* build.build-dir holds the intermediate files
- *(vendor)* ship vendor for registry packages
- *(publish)* package, publish, login, logout, yank, owner and search
- *(prio)* on macOS and the BSDs the build of ship run is lowered too
- *(gc)* --cache-max-age and --cache-max-size, the caches' own limits
- *(install)* registry and git packages are built from the cache, unwritten; cargo's test of what is installed already
- *(cmd)* ship rustc, ship rustdoc, ship fix, ship clippy --fix and --timings
- *(cli)* the [alias] table of the configuration
- *(cmd)* -p for a package outside the workspace follows cargo's rules
- *(registry)* using an unpacked source refreshes its marker once a day
- *(resolve)* other sparse registries, and crates.io replaced by a mirror, a directory or a local registry
- *(cmd)* ship add and ship remove, editing Cargo.toml in place
- *(cmd)* ship tree, metadata, generate-lockfile, fetch, pkgid and locate-project
- *(resolve)* [patch] tables of the root manifest and of the configuration
- *(gc)* ship gc cleans the registry and git caches
- *(cmd)* ship new and ship init
- *(run)* ship run goes through the target's runner, relative to where it is configured
- *(cmd)* ship install and ship uninstall
- *(toolchain)* components on demand, and ship toolchain/component/target
- *(net)* toolchain and git downloads give up a silent server, and go on from where they stopped
- *(cmd)* ship doc, documentation tests, JSON messages, and clippy sharing dependencies with check
- *(cmd)* a runner for tests and benchmarks, and the engine follow-ups
- *(cmd)* git fetches are said as cargo says them, and git packages shown with their commit
- *(cmd)* ship clippy and ship fmt, and end-to-end tests of the new commands
- *(cmd)* ship bench
- *(cmd)* ship update
- *(resolve)* selective unlocking of the lock file, and the newest versions
- *(cmd)* ship clean, and -p takes package ID specs of any package
- *(manifest)* profiles from configuration
- *(sched,build)* pipelining, the dependents of a library start when its metadata is written
- *(cmd)* ship builds, checks, runs and tests by itself; no cargo is run
- *(resolve)* git dependencies
- *(resolve)* version resolver, lock output and feature resolver
- *(build)* unit graph, compiler invocations, build scripts, freshness and execution
- *(git)* git dependencies through puregit
- *(toolchain)* select the compiler to build with, without cargo
- *(ui)* keep the status line test the same on every platform
- *(ui)* cargo's status lines and progress bar
- *(cli)* cargo's command line for build, check, run and test
- *(sched)* the job executor
- *(sched)* one listener for SIGINT, SIGTERM and SIGHUP
- *(sched)* a GNU make jobserver for the processes of a build
- *(sched)* the memory gate rule as a pure function
- *(manifest)* read Cargo.toml packages, workspaces, targets and profiles
- *(registry)* crates.io sparse index client and crate downloads
- *(lock)* read and write Cargo.lock exactly as cargo does
- *(cfgexpr)* target platforms and cfg expressions as cargo reads them
- *(semver)* versions and requirements with cargo's semantics
- *(rustc)* dep-info files and RUSTFLAGS from the environment
- *(rustc)* JSON diagnostics, summaries, replay, and colour decisions
- *(rustc)* target information in one compiler run, and output file names
- *(rustc)* compiler identity from -vV and a cache of its answers
- JSON reader and module stubs for ship's own build engine
- *(toolchain)* install a missing +toolchain with ship's own downloader
- *(install)* install a missing toolchain from the distribution server
- *(gc)* remove old build artifacts with ship gc and in the background
- *(mem)* memory-based job limit, oom_score_adj and no-swap cgroup
- *(prio)* nice and ionice the build by default
- *(toolchain)* resolve +toolchain against installed rustup toolchains
- *(target)* per-project target directory under a temp root
- wrapper skeleton, cargo config loader and feature module stubs

### Fixed

- *(clippy)* --fix lints the selected packages only
- *(info)* a partial version names that minor version only
- *(git)* no line break of a URL reaches a credential helper
- *(publish)* say what replaces crates.io as cargo does
- *(rustc)* rustc and rustdoc at the root of a virtual workspace want a package
- *(registry)* Updating and Downloaded name the registry that stands for crates.io
- *(build)* Compiling lines name the registry of a package not from crates.io
- *(gc)* the cache cleanup run for real; a crate unpacked again is not Downloaded
- *(doc)* --open falls back to gio open, and never fails for want of an opener
- *(timings)* a page checked as well-formed, readable without colour
- *(fix)* cargo 1.101's message when fixes break a crate, run for real
- *(cli)* one --allow-dirty option for fix and for package
- *(fmt)* --all formats the path dependencies too, as cargo-fmt does
- *(new)* the branch of git's configuration, what git init leaves, cargo's names
- *(metadata)* metadata tables keep the manifest's order, build_directory follows build.build-dir
- *(cli)* aliases are read from the configuration the command runs with
- *(add)* add and remove write the manifest as cargo does
- *(cmd)* status lines name the registry and say what cargo says of the lock
- *(git)* one source per repository, --precise with a short id, cargo's errors
- *(profile)* PROFILE follows the root of the inherits chain; trim-paths is read and ignored as in stable cargo
- *(build)* checking an integration test has CARGO_BIN_EXE; private items only for the packages asked for
- *(build)* ship clippy no longer makes the next build compile build scripts again
- *(cmd)* the unused-patch warning comes before the lock is reported
- *(cmd)* -p naming members only matches among the members
- *(cmd)* a file:// specification matches a path package on Windows
- *(cmd)* ship add names a missing path as cargo does
- *(mem)* the raised oom_score_adj is for compilers and build scripts only
- *(target)* one target directory per project, however its path is spelt
- *(install,git)* share connections when no proxy is in use
- *(registry)* after a silence, rest from the start of the attempt and do not wait longer than answers needed
- *(registry)* requests that stall are given up in seconds, and connections are shared again
- *(cmd)* a configured runner is refused, not skipped
- *(config)* a configuration file that does not parse is an error
- *(build)* a profile's name is not part of a unit's hash
- *(git)* file URLs and hostile names on Windows
- *(resolve)* dev-dependencies count for the requested members only; cargo's wording for feature errors
- *(build)* clippy findings, a test input that changes size
- *(toolchain)* say what is missing when nothing selects a toolchain

### Other

- expect paths as ship prints them on Windows; CI runs every test file
- compare paths with one separator on both sides
- *(deps)* rsurl 0.1.26, compcol 0.8.4, oscall 0.1.16, puregit 0.0.4
- two tests that failed in CI
- cargo 1.101 warns about unused dependencies, ship does not
- *(package)* the lock text of the archive comes from the resolution
- *(install)* the recorded compiler does not decide what is installed
- *(readme)* package, publish, login, yank, owner, search and vendor
- *(polish)* compare paths as ship shows them on Windows
- *(readme)* every command once, what changed in this round, differences from cargo
- the unsupported-command check names a command that is still unsupported; Fixed lines with the platform's separator
- *(deps)* compare paths as ship shows them on Windows
- *(readme)* patches, registries, the graph commands, add and remove, aliases
- *(readme)* ship gc --cache in the synopsis
- links that rustdoc could not resolve in git and install
- *(readme)* ship doc, documentation tests, JSON messages and runners
- ship doc, documentation tests and JSON messages from end to end
- *(readme)* the new commands, config profiles, pipelining and the OOM scope
- no dead code allowed in git, registry and resolve
- *(registry)* a refused connection takes longer to report on Windows
- *(build)* what cargo does with unused-externs, and a test that reads quoted arguments
- the README describes ship as its own build tool
- end-to-end tests of ship building scratch workspaces itself
- *(resolve)* offline tests for every rule, a randomized check against a brute-force solver, a loopback registry
- *(build)* plans against a canned compiler, real builds of scratch workspaces
- cancel superseded release-PR runs; fix tests that failed in CI
- *(ui)* take the stderr handle from oscall
- module stubs for the resolver, build planner, git sources and front end
- *(mem)* drop the swap-limit code, expose what the scheduler needs
- *(gc)* measure a file's size instead of assuming all are equal
- describe what ship does and how to configure it
- keep the automatic gc out of the target and toolchain tests
- *(gc)* rebuild after gc with the real cargo, and the automatic cleanup
- *(prio,mem)* use oscall for OS-level calls
- *(toolchain)* run ship against fake toolchains
- add toctou for race-free filesystem access
- add oscall for OS-level calls
- *(target)* check the chosen project against cargo locate-project
