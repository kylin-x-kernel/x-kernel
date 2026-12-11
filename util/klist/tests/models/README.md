# Published Chain Memory Models

Standalone Loom models for `klist`'s published chain. Purpose, model-to-production
mapping and methodology: [docs/design.md](docs/design.md). What a green run proves
and what it does not: [docs/security.md](docs/security.md).

## Run

```sh
RUSTFLAGS='' cargo +1.95.0 test --locked \
  --manifest-path util/klist/tests/models/Cargo.toml \
  --target x86_64-unknown-linux-gnu --release
```

`scripts/ci/run_host_tests.sh` discovers this manifest automatically (it walks
`*/tests/*/Cargo.toml`), so `make host-tests` covers it.
