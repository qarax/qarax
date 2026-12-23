# AGENTS.md

Qarax manages VMs on Cloud Hypervisor and Firecracker: a control plane (`qarax/`, Axum and PostgreSQL) and an agent on each host (`qarax-node/`, gRPC). Also `cli/`, `qarax-init/`, `guest-protocol/`, `common/`, `e2e/` and `xtask/`. `ui/` (the UI, a GPUI app for the desktop and the browser) is a Cargo workspace of its own, built for the host, and for wasm32 by `make ui-web`: run its cargo commands from inside it.

`make help` lists the build, test and code generation targets. `cargo xtask verify` runs the checks, locally as in CI (`.github/workflows/rust-ci.yml`, `.github/workflows/e2e.yml`); on macOS use the `make verify-*` targets, which build for the host instead of musl.

| Tier | Command | Needs | Runs |
|---|---|---|---|
| Fast | `cargo xtask verify --tier fast` (`make verify-fast`) | `mkfs.erofs` >= 1.9.4, `shellcheck`, `shfmt`, `uv`, `cargo-nextest`, `cargo-audit` | `conventions`, `fmt`, `clippy`, `openapi` drift, `unit` (tests without Postgres), `e2e-lint`, `shell`, `audit` |
| Integration | `cargo xtask verify --tier integration` (`make verify-integration`) | Docker or Podman, `cargo-sqlx` | `db-tests` (`mod db_tests` and `qarax/tests/api/`) and `sqlx` (`.sqlx` matches the queries), against a throwaway Postgres |
| KVM | `cargo xtask verify --tier kvm` (`make verify-kvm`) | `/dev/kvm`, Docker Compose | `e2e` (`e2e/run_e2e_tests.sh`) |
| UI | `cargo xtask verify --tier ui` (`make verify-ui`) | GPUI's display libraries and a Vulkan driver ([ui/README.md](ui/README.md)) | `ui-fmt`, `ui-clippy`, `ui-test`, `ui-snapshot` (every page renders) |

`--only` and `--skip` pick checks within a tier.

## Rules

1. Before finishing a change, run `cargo xtask verify --tier fast` (`--only` the checks your change touches is fine while iterating).
2. After changing `qarax/`, `qarax-api/`, `common/`, `guest-protocol/`, `migrations/`, `.sqlx/`, `configuration/` or `proto/node.proto`, also run `cargo xtask verify --tier integration`.
3. After changing `ui/` or `qarax-api/`, also run `cargo xtask verify --tier ui`.
4. A test in `qarax/src/` that uses `TestDatabase` goes in `mod db_tests`, so the fast tier needs no Postgres (`scripts/check-conventions.py` checks this).
5. Keep generated files in sync: `make openapi` after changing REST routes or schemas, `make sqlx-prepare` after changing queries, `make fmt` for Rust, Python and shell.
6. Follow `.claude/skills/test-audit/SKILL.md` when adding, changing or auditing tests.
