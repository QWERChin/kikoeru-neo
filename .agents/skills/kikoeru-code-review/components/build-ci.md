Component: Nix packaging, NixOS module, Docker images, CI, and end-to-end tests

Lenses: correctness

Files in scope: flake.nix, flake.lock (only for pinned inputs), nix/,
Dockerfile, .dockerignore, .devcontainer/, packaging/systemd/kikoeru-neo.service,
.cargo/config.toml, .cargo/audit.toml, .github/workflows/, .github/actions/,
scripts/ (shell and Python scripts, scripts/tests/ including bats suites and
test_bug_properties.py, scripts/desktop/, scripts/ios/), web/e2e/,
web/e2e-mock/, web/playwright.config.ts, web/playwright.mock.config.ts,
web/vite.config.ts, web/vitest.bench.config.ts, web/package.json,
web/pnpm-workspace.yaml, web/src/lib/testing/e2e-route-invariant.test.ts,
crates/neo-server/examples/perf_bench.rs.

Book chapters: deployment.md, testing.md, allocator-sources.md, stack.md.

Look especially for: the NixOS module or packaging/systemd/kikoeru-neo.service
producing a service that cannot start, cannot write its data directory, or
restarts during a scan; option defaults and types that differ from
docs/en/configuration.md; a package that embeds a stale or missing frontend,
or the wrong ffmpeg; `flake.nix` source-set drift (`rustSrc` must stay
isolated from `desktop/src-tauri/`) or `nix flake check` claiming to run a
check that is not wired in; container `/etc/{passwd,group,nsswitch.conf}`
symlink materialization (`nix/docker-runtime.nix`), `Dockerfile` vs Nix
runtime drift (`nix/dockerfile-check.py`), or `.devcontainer/Dockerfile`
running recursive `chown` on `/nix` after the closure build; Docker migration, smoke
(`scripts/docker-smoke.sh` readiness before `user create`, failure state
diagnostics and cleanup), GHCR and GitHub release (`scripts/github-release.py`
draft pagination/duplicate refusal, `scripts/release-ci-gate.py` main ancestry
and `paths-ignore` with `--no-renames`) scripts that copy data or publish the
wrong artifact; audit rules (`scripts/pnpm-audit.py`,
`scripts/pnpm-audit-exceptions.json` scoped versions/paths/expiry, no global
`audit.ignore` in `web/pnpm-workspace.yaml`, `.cargo/audit.toml`); `soak.py`
child CPU accounting and durationless transcode pacing, and `bench.py`
`.m4a`-only eviction counts; CI workflows that skip jobs on branches that
matter, cache across incompatible inputs, or hide failures (pipes without
pipefail, `|| true`); end-to-end tests that pass while broken (assertions that
cannot fail, waits that hide races, one-shot login route handlers that drop
interception across navigation, mocks that diverge from the real API).
