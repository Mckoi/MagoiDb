# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

## Tech stack

- Rust, built and tested with Cargo

## Status

The project directory was empty when this file was written (no `Cargo.toml`, source, or README yet). Re-run `/init` or update this file once code exists.

## Commands

Assumes a standard Cargo project; adjust once the project layout (workspace, features, test harness) is settled.

```bash
cargo build                         # debug build
cargo build --release               # release build
cargo test                          # all tests
cargo test <name_substring>         # tests whose name contains the substring
cargo test --test <file> <name>     # one test in tests/<file>.rs
cargo test -- --nocapture           # show println! output
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Architecture

_TODO: describe the major components and how data flows between them once they exist._
