# Contributing

Issues and pull requests are welcome.

- **Bugs:** say which Lavalink client and version your bot uses, what you sent (source, filters)
  and the RezaletLink log around the problem (`RUST_LOG=debug`). Remove passwords, keys and
  tokens first.
- **Compatibility:** RezaletLink follows the Lavalink v4 API. A difference from Lavalink that is
  not listed in the [known differences](https://rezaletlink.com/docs/api/#known-differences-from-lavalink)
  is a bug.
- **Before a pull request:** run `./check.sh` (or `.\check.ps1` on Windows): formatting, Clippy
  with warnings as errors, and the tests. Code, comments and commit messages are in English.

By contributing you agree that your contribution is licensed under the AGPL-3.0, like the rest
of the project, and that the authors may also offer it under the commercial license described
in [NOTICE](NOTICE).
