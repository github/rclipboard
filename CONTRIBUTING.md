# Contributing

Thank you for contributing. Please follow the
[code of conduct](https://github.com/github/.github/blob/main/CODE_OF_CONDUCT.md).
Contributions are subject to the [MIT license](LICENSE).

Open an issue to discuss a change, or submit a pull request. Keep changes
focused and add tests for behavior changes.

Run these checks before you submit a pull request:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

See the [README](README.md#testing) for platform checks and live clipboard
tests.
