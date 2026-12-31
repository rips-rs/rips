# Changelog

All notable public changes to `rips-rs/rips` are documented in this file.

## [Unreleased]

### Added

- Initial public release under dual `MIT OR Apache-2.0` licensing (`LICENSE-MIT`, `LICENSE-APACHE`, `THIRD_PARTY_NOTICES`).
- Clean-room synthetic starter kit (`starter/`) and generator (`scripts/generate_starter_kit.py`) runnable out of the box with `RIPS_DATA_DIR=starter/data`.
- Portable `--data-dir` / `RIPS_DATA_DIR` parameter separating the engine from external run roots (`data/` + sibling `config/product_mappings.toml`).
- Standard GitHub-hosted CI workflow (`.github/workflows/ci.yml`) running `make fmt`, `make lint`, `make test`, and Go binary builds with zero external services required.
