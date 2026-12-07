# Kythera V2

Kythera built new in Rust. This branch holds no Python code. The old system is on `main`.

## Rules

- This repository is public. Never commit a password, a token, a channel ID or a local user path.
- Code, comments, commit messages, PR texts and documents are in English.
- New work: a branch from `v2`, then a PR into `v2`. Never merge `v2` into `main`: the two have no common history.
- Prices and quantities are `Decimal` and `numeric`, never floats. Times are UTC.
- Exception: research code (`kythera-backtest`, `kythera-history`, strategy tests) uses `f64` for statistics. Order code converts to `Decimal` first.
- Market history data stays outside of the repository.
- No `unsafe`, no `unwrap`, `expect` or `panic` outside of tests.
- Do not start the collector on the production machine before the owner agrees.

## Gates

```text
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny --locked check
```
