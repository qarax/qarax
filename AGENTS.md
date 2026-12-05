# AGENTS.md

Qarax manages VMs on Cloud Hypervisor and Firecracker: a control plane (`qarax/`, Axum and PostgreSQL) and an agent on each host (`qarax-node/`, gRPC). Also `cli/`, `qarax-init/`, `guest-protocol/`, `common/`, `webui/`, `python-sdk/` (generated) and `e2e/`.

`make help` lists the build, test and code generation targets; `make ci-checks` runs every CI check.
