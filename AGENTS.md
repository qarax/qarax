# AGENTS.md

Qarax manages VMs on Cloud Hypervisor and Firecracker: a control plane (`qarax/`, Axum and PostgreSQL) and an agent on each host (`qarax-node/`, gRPC). Also `cli/`, `qarax-init/`, `guest-protocol/`, `common/`, `webui/`, `e2e/` and `xtask/`.

`make help` lists the build, test and code generation targets. `cargo xtask verify` runs the checks, locally as in CI (`.github/workflows/rust-ci.yml`, `.github/workflows/e2e.yml`); on macOS use the `make verify-*` targets, which build for the host instead of musl.

| Tier | Command | Needs | Runs |
|---|---|---|---|
| Fast | `cargo xtask verify --tier fast` (`make verify-fast`) | `mkfs.erofs` >= 1.9.4, `shellcheck`, `shfmt`, `uv`, `pnpm`, `cargo-nextest`, `cargo-audit` | `conventions`, `fmt`, `clippy`, `openapi` drift, `unit` (tests without Postgres), `e2e-lint`, `shell`, `audit`, `webui` |
| Integration | `cargo xtask verify --tier integration` (`make verify-integration`) | Docker or Podman (or `--use-existing-db`), `cargo-sqlx` | `db-tests` (`mod db_tests` and `qarax/tests/api/`) and `sqlx` (`.sqlx` matches the queries), against a throwaway Postgres |
| KVM | `cargo xtask verify --tier kvm` (`make verify-kvm`) | `/dev/kvm`, Docker Compose | `e2e` (`e2e/run_e2e_tests.sh`), then `hygiene`: no e2e Compose containers, volumes or networks left |

`--only` and `--skip` pick checks within a tier; `--changed [base-ref]` (`make verify-changed`) runs the ones the files changed since `origin/master` affect.

## Rules

1. Before finishing a change, run `cargo xtask verify --tier fast` (`--changed` is fine while iterating).
2. After changing `qarax/`, `qarax-api/`, `common/`, `guest-protocol/`, `migrations/`, `.sqlx/`, `configuration/` or `proto/node.proto`, also run `cargo xtask verify --tier integration`.
3. A test in `qarax/src/` that uses `TestDatabase` goes in `mod db_tests`, so the fast tier needs no Postgres (`scripts/check-conventions.py` checks this).
4. Keep generated files in sync: `make openapi` after changing REST routes or schemas, `make sqlx-prepare` after changing queries, `make fmt` for Rust, Python and shell.
5. Follow `.claude/skills/test-audit/SKILL.md` when adding, changing or auditing tests.
