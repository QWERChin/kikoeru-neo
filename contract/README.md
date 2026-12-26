# API contract samples

These synthetic JSON samples define concrete values for the [API contract](../book/src/contract.md), which is maintained in Chinese only. The frontend uses them as mock data. Backend contract tests serialize matching DTOs and compare complete JSON values, including field names, nulls and sample values, then verify deserialization.

For a wire-format change, update the chapter and samples in a separate `docs: update API contract for ...` commit before the implementation commits. The full workflow is in [CONTRIBUTING.md](../CONTRIBUTING.md).

## Sample groups

Directories group related samples. The existing `m1/`, `m2/`, `m3/`, `m4/`, `m6/` and `m7/` names are retained fixture paths, not the current roadmap structure (`m6/playlist.m3u8` is an HLS playlist fixture). Feature groups are named directly: `loudness/`, `reviews/`, `settings/`, `webdav/`, and `import/` (the CLI `import-legacy --dry-run --json` preflight and error shapes read by the desktop shell and scripts). Use synthetic values for every new sample.

## Type generation and verification

Rust DTOs in `crates/neo-core/src/dto/` export TypeScript types through `ts-rs` and `neo-typegen` into `web/src/lib/api/types/`. Regenerate them with `pnpm gen:types` in `web/` (or `cargo run --locked -p neo-typegen -- web/src/lib/api/types`). Do not hand-edit or commit generated files under `web/src/lib/api/types/`.

Verify contract changes with:

```sh
cargo test --locked -p neo-core --test contract
cargo test --locked -p neo-server --test contract_import
nix build .#neo-typegen --no-link
```

On `x86_64-linux`, `nix build .#neo-typegen --no-link` runs `crates/neo-typegen/tests/check-contract.mjs` and `tsc --strict --noEmit`, ensuring every JSON sample across the HTTP API groups satisfies its generated TypeScript type.
