# Contributing

Thank you for your interest in StarDeck.

## Contributor Agreement

You must sign the Contributor Agreement before you submit a pull
request. Read it in [CLA.md](CLA.md). You sign it privately, not on the
pull request. To get the signing form, email
legal@cloudimperiumgames.com.

You don't need to sign to download or fork StarDeck, or to open an
issue.

## License of contributions

You keep ownership of your contribution. The Contributor Agreement
grants Roberts Space Industries (RSI) and its group a license to use it.
RSI distributes StarDeck, with your contribution, under the license in
[LICENSE](LICENSE).

## Assets

Do not submit:

- CIG art, icons, UI elements, fonts or logos that you did not get
  from this repository.
- Third-party art, icons, fonts or other assets that you do not have
  the rights to contribute. For other third-party material, get RSI's
  written approval first.
- Secrets, credentials or private player data.

## Pull requests

- Keep each pull request to one change.
- Describe what the change does and how you tested it.
- On a fresh clone, generate the bundle first: `cargo xtask generate || true`, then
  `placeholder-art`, `brand-art`, `ann-art`, `asset-art`, and `cargo xtask generate` again.
  See the README.
- Run `cargo xtask generate`, `cargo test --workspace`, `cargo fmt --check` and
  `cargo clippy --workspace --all-targets` before you submit. See the README.
- Do not edit generated files. Change the source tables and run `cargo xtask generate`.
