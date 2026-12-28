# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.1](https://github.com/KarpelesLab/shiprust/compare/v0.0.0...v0.0.1) - 2026-12-28

### Added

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

### Other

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
