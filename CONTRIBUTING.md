# Contributing

Thank you for contributing. Please follow the
[code of conduct](https://github.com/github/.github/blob/main/CODE_OF_CONDUCT.md).
Contributions are subject to the [MIT license](LICENSE).

Open an issue to discuss a change, or submit a pull request. Keep changes
focused and add tests for behavior changes.

Pull requests are squash-merged, and the pull request title becomes the
commit subject. Write the title in the
[Conventional Commits](https://www.conventionalcommits.org/) format, for
example `fix(x11): read images when TARGETS fails`. Mark a breaking change
with `!`, for example `feat!: replace get_png with get_image`.

## Tests

Run formatting, lint, cross-target checks, and unit tests before you submit a
pull request:

```sh
ci/check-all.sh
```

Run tests against the real clipboard with:

```sh
RCLIPBOARD_LIVE=1 cargo test --test live
```

On Linux and BSDs, set `RCLIPBOARD_LIVE_BACKEND` to `x11` or `wayland`.
CI tests the live clipboard on macOS, Windows, X11, and Wayland in Linux
containers. iOS and Android have cross-target checks but no live clipboard tests.
