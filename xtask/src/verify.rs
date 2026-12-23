use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::checks::{Check, Tier};
use crate::cmd::{
    apply_cargo_target, capture, cargo_target_override, check_mkfs_erofs, command_in,
    detect_container_engine, git_ls_shell_scripts, repo_root, require_tool, run,
};
use crate::manifest::ArtifactManifest;

const OTEL_FEATURES: &str = "qarax/otel,qarax-node/otel";
const PURE_UNIT_FILTER: &str = "not (package(qarax) and (test(::db_tests::) | kind(test)))";
const DB_TEST_FILTER: &str = "package(qarax) and (test(::db_tests::) | kind(test))";

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Verification tier to run.
    #[arg(long, value_enum)]
    pub tier: Tier,

    /// Run only the listed checks (comma-separated or repeated).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub only: Vec<Check>,

    /// Skip the listed checks (local debugging escape hatch; never use in CI).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub skip: Vec<Check>,

    /// E2E shard to run: `bootc`, `bench`, or `k/n` (kvm tier).
    #[arg(long)]
    pub shard: Option<String>,

    /// Skip rebuilding release binaries before E2E (kvm tier; sets SKIP_BUILD=1).
    #[arg(long)]
    pub skip_build: bool,

    /// Enable OpenTelemetry collection during E2E (kvm tier; sets ENABLE_OTEL=1).
    #[arg(long)]
    pub enable_otel: bool,

    /// Directory where E2E writes Compose logs on failure (kvm tier).
    #[arg(long)]
    pub log_dir: Option<PathBuf>,

    /// Additional arguments forwarded to pytest in `e2e/run_e2e_tests.sh` (kvm tier).
    #[arg(last = true)]
    pub pytest_args: Vec<String>,
}

struct CheckOutcome {
    check: Check,
    status: &'static str,
    elapsed: Duration,
}

pub fn execute(args: VerifyArgs) -> Result<()> {
    let root = repo_root();
    let manifest = ArtifactManifest::load(&root)?;
    let cargo_target = cargo_target_override()?;

    let checks = resolve_checks(&args)?;
    if checks.is_empty() {
        eprintln!("No checks selected for tier={}; nothing to do.", args.tier);
        return Ok(());
    }

    eprintln!(
        "=== qarax verify (tier={}, checks=[{}]) ===",
        args.tier,
        join(&checks)
    );

    let mut outcomes = Vec::new();
    let result = match args.tier {
        Tier::Fast => run_fast(
            &root,
            &manifest,
            cargo_target.as_deref(),
            &checks,
            &mut outcomes,
        ),
        Tier::Integration => run_integration(
            &root,
            &manifest,
            cargo_target.as_deref(),
            &checks,
            &mut outcomes,
        ),
        Tier::Kvm => run_kvm(&root, &args, &checks, &mut outcomes),
        Tier::Ui => run_ui(&root, &checks, &mut outcomes),
    };

    print_summary(args.tier, &outcomes);
    result
}

fn join(checks: &[Check]) -> String {
    checks
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_checks(args: &VerifyArgs) -> Result<Vec<Check>> {
    let tier_checks = Check::for_tier(args.tier);
    if let Some(check) = args
        .only
        .iter()
        .chain(&args.skip)
        .find(|c| !tier_checks.contains(c))
    {
        bail!(
            "`{check}` is not a check of tier `{}` ({})",
            args.tier,
            join(tier_checks)
        );
    }
    Ok(tier_checks
        .iter()
        .copied()
        .filter(|c| (args.only.is_empty() || args.only.contains(c)) && !args.skip.contains(c))
        .collect())
}

fn run_step(
    outcomes: &mut Vec<CheckOutcome>,
    check: Check,
    f: impl FnOnce() -> Result<()>,
) -> Result<()> {
    eprintln!("\n--- [{check}] ---");
    let started = Instant::now();
    match f() {
        Ok(()) => {
            outcomes.push(CheckOutcome {
                check,
                status: "PASS",
                elapsed: started.elapsed(),
            });
            Ok(())
        }
        Err(err) => {
            outcomes.push(CheckOutcome {
                check,
                status: "FAIL",
                elapsed: started.elapsed(),
            });
            Err(err.context(format!("check `{check}` failed")))
        }
    }
}

fn print_summary(tier: Tier, outcomes: &[CheckOutcome]) {
    eprintln!("\n=== Verification summary (tier={tier}) ===");
    let mut total = Duration::ZERO;
    for outcome in outcomes {
        total += outcome.elapsed;
        eprintln!(
            "  {:4}  {:<14} ({:.1}s)",
            outcome.status,
            outcome.check,
            outcome.elapsed.as_secs_f64()
        );
    }
    eprintln!("  Total: {:.1}s", total.as_secs_f64());
}

// ---------------------------------------------------------------------------
// Tier::Fast (zero DB, zero /dev/kvm)
// ---------------------------------------------------------------------------

fn run_fast(
    root: &Path,
    manifest: &ArtifactManifest,
    cargo_target: Option<&str>,
    checks: &[Check],
    outcomes: &mut Vec<CheckOutcome>,
) -> Result<()> {
    for &check in checks {
        run_step(outcomes, check, || match check {
            Check::Conventions => check_conventions(root),
            Check::Fmt => check_fmt(root),
            Check::Clippy => check_clippy(root, cargo_target),
            Check::Openapi => check_openapi(root, cargo_target),
            Check::Unit => check_unit(root, manifest, cargo_target),
            Check::E2eLint => check_e2e_lint(root),
            Check::Shell => check_shell(root),
            Check::Audit => check_audit(root),
            _ => unreachable!("non-fast check routed to run_fast: {check}"),
        })?;
    }
    Ok(())
}

fn check_conventions(root: &Path) -> Result<()> {
    require_tool("python3", "install Python 3")?;
    run(command_in("python3", root).arg("scripts/check-conventions.py"))
}

fn check_fmt(root: &Path) -> Result<()> {
    run(command_in("cargo", root).args(["+nightly", "fmt", "--all", "--", "--check"]))
}

fn check_clippy(root: &Path, cargo_target: Option<&str>) -> Result<()> {
    let mut cmd = command_in("cargo", root);
    cmd.env("SQLX_OFFLINE", "true").args([
        "clippy",
        "--workspace",
        "--all-targets",
        "--features",
        OTEL_FEATURES,
    ]);
    apply_cargo_target(&mut cmd, cargo_target);
    cmd.args(["--", "-D", "warnings"]);
    run(&mut cmd)
}

fn check_openapi(root: &Path, cargo_target: Option<&str>) -> Result<()> {
    let spec_path = root.join("openapi.yaml");
    let before = fs::read(&spec_path).context("reading openapi.yaml")?;

    let mut cmd = command_in("cargo", root);
    cmd.env("SQLX_OFFLINE", "true").arg("run");
    apply_cargo_target(&mut cmd, cargo_target);
    cmd.args(["--features", OTEL_FEATURES, "--bin", "generate-openapi"]);
    run(&mut cmd)?;

    if fs::read(&spec_path).context("reading the regenerated openapi.yaml")? != before {
        run(command_in("git", root).args(["diff", "--", "openapi.yaml"]))?;
        bail!("openapi.yaml is out of date: run `make openapi` and commit it");
    }
    Ok(())
}

fn check_unit(root: &Path, manifest: &ArtifactManifest, cargo_target: Option<&str>) -> Result<()> {
    require_tool(
        "cargo-nextest",
        "install via `cargo install cargo-nextest --locked`",
    )?;
    check_mkfs_erofs(&manifest.erofs_utils_version)?;

    let mut cmd = command_in("cargo", root);
    cmd.env("SQLX_OFFLINE", "true").args([
        "nextest",
        "run",
        "--workspace",
        "--features",
        OTEL_FEATURES,
    ]);
    apply_cargo_target(&mut cmd, cargo_target);
    cmd.args(["-E", PURE_UNIT_FILTER]);
    run(&mut cmd)
}

fn check_e2e_lint(root: &Path) -> Result<()> {
    require_tool("uv", "install uv from https://docs.astral.sh/uv/")?;
    let e2e = root.join("e2e");
    run(command_in("uv", &e2e).args(["run", "ruff", "check", "."]))?;
    run(command_in("uv", &e2e).args(["run", "ruff", "format", "--check", "."]))
}

fn check_shell(root: &Path) -> Result<()> {
    let scripts = git_ls_shell_scripts(root)?;
    if scripts.is_empty() {
        eprintln!("No shell scripts found.");
        return Ok(());
    }
    require_tool("shellcheck", "install shellcheck via your package manager")?;
    require_tool(
        "shfmt",
        "install shfmt (e.g. `go install mvdan.cc/sh/v3/cmd/shfmt@latest`)",
    )?;

    let mut sc = command_in("shellcheck", root);
    sc.arg("--severity=warning");
    for s in &scripts {
        sc.arg(s);
    }
    run(&mut sc)?;

    let mut fmt = command_in("shfmt", root);
    fmt.args(["-d", "-i", "0"]);
    for s in &scripts {
        fmt.arg(s);
    }
    run(&mut fmt).context("shell scripts need formatting: run `make shfmt`")
}

fn check_audit(root: &Path) -> Result<()> {
    require_tool(
        "cargo-audit",
        "install via `cargo install cargo-audit --locked`",
    )?;
    run(command_in("cargo", root).arg("audit"))
}

// ---------------------------------------------------------------------------
// Tier::Integration (a throwaway Postgres container)
// ---------------------------------------------------------------------------

struct EphemeralPostgres {
    engine: String,
    name: String,
    /// `<engine> start --attach`, in our process group: a Ctrl-C reaches it,
    /// and it hands the signal on to Postgres, whose container `--rm` then
    /// removes. Drop covers a normal exit, and `remove_orphans` the rest.
    attached: Child,
    port: u16,
}

impl EphemeralPostgres {
    fn start(image: &str) -> Result<Self> {
        let engine = detect_container_engine()?;
        Self::remove_orphans(&engine)?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let name = format!("qarax-verify-pg-{}-{stamp}", std::process::id());
        // Free now; if something takes it before Postgres does, the container
        // exits and the wait below says so.
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .context("picking a free port for Postgres")?
            .port();
        let publish = format!("127.0.0.1:{port}:5432");

        eprintln!("Starting ephemeral Postgres ({image}) via `{engine}`...");
        // `create` pulls the image first, so the readiness wait doesn't time a pull.
        capture(Command::new(&engine).args([
            "create",
            "--rm",
            "--name",
            &name,
            "--label",
            "qarax.role=verify-postgres",
            "-e",
            "POSTGRES_USER=qarax",
            "-e",
            "POSTGRES_PASSWORD=qarax",
            "-e",
            "POSTGRES_DB=qarax",
            "-p",
            &publish,
            image,
        ]))?;
        let attached = Command::new(&engine)
            .args(["start", "--attach", &name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to spawn `{engine} start`"))?;

        let mut pg = Self {
            engine,
            name,
            attached,
            port,
        };
        pg.wait_until_ready()?;
        eprintln!("Ephemeral Postgres ready at 127.0.0.1:{port}");
        Ok(pg)
    }

    /// Removes the containers of runs that died without cleaning up: a SIGKILL,
    /// or a Ctrl-C in the second before Postgres is up, while the container's
    /// PID 1 is still the entrypoint script, which ignores the signal. A
    /// container's name carries its run's PID, so a live run's is left alone.
    fn remove_orphans(engine: &str) -> Result<()> {
        let names = capture(Command::new(engine).args([
            "ps",
            "-a",
            "--filter",
            "label=qarax.role=verify-postgres",
            "--format",
            "{{.Names}}",
        ]))?;
        for name in names.lines() {
            let Some((owner, _)) = name
                .strip_prefix("qarax-verify-pg-")
                .and_then(|rest| rest.split_once('-'))
            else {
                continue;
            };
            let alive = Command::new("kill")
                .args(["-0", owner])
                .stderr(Stdio::null())
                .status()
                .context("running `kill -0`")?
                .success();
            if !alive {
                eprintln!("Removing {name}, left behind by a run that is gone");
                capture(Command::new(engine).args(["rm", "-f", name]))?;
            }
        }
        Ok(())
    }

    /// Until Postgres accepts TCP connections on loopback (not just the
    /// temporary initdb Unix socket).
    fn wait_until_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        loop {
            if let Some(status) = self.attached.try_wait()? {
                bail!(
                    "Postgres container {} exited ({status}) before it was ready",
                    self.name
                );
            }
            let ready = Command::new(&self.engine)
                .args([
                    "exec",
                    &self.name,
                    "pg_isready",
                    "-h",
                    "127.0.0.1",
                    "-U",
                    "qarax",
                    "-d",
                    "qarax",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ready && TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "Postgres container {} did not become ready within 60s",
                    self.name
                );
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// The container's own database. `TestDatabase` makes a database per test,
    /// so nothing else uses this one.
    fn url(&self) -> String {
        format!("postgres://qarax:qarax@127.0.0.1:{}/qarax", self.port)
    }

    /// Points qarax's configuration, and so `TestDatabase`, at the container.
    fn apply_env(&self, cmd: &mut Command) {
        cmd.env("DATABASE_HOST", "127.0.0.1")
            .env("DATABASE_PORT", self.port.to_string())
            .env("DATABASE_USERNAME", "qarax")
            .env("DATABASE_PASSWORD", "qarax")
            .env("DATABASE_NAME", "qarax");
    }
}

impl Drop for EphemeralPostgres {
    fn drop(&mut self) {
        eprintln!("Removing ephemeral Postgres container {}...", self.name);
        let _ = Command::new(&self.engine)
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.attached.wait();
    }
}

fn run_integration(
    root: &Path,
    manifest: &ArtifactManifest,
    cargo_target: Option<&str>,
    checks: &[Check],
    outcomes: &mut Vec<CheckOutcome>,
) -> Result<()> {
    let pg = EphemeralPostgres::start(&manifest.postgres_image)?;
    for &check in checks {
        run_step(outcomes, check, || match check {
            Check::DbTests => check_db_tests(root, cargo_target, &pg),
            Check::Sqlx => check_sqlx(root, manifest, cargo_target, &pg),
            _ => unreachable!("non-integration check routed to run_integration: {check}"),
        })?;
    }
    Ok(())
}

fn check_db_tests(root: &Path, cargo_target: Option<&str>, pg: &EphemeralPostgres) -> Result<()> {
    require_tool(
        "cargo-nextest",
        "install via `cargo install cargo-nextest --locked`",
    )?;
    let mut cmd = command_in("cargo", root);
    cmd.env("SQLX_OFFLINE", "true");
    pg.apply_env(&mut cmd);
    cmd.args(["nextest", "run", "--workspace", "--features", OTEL_FEATURES]);
    apply_cargo_target(&mut cmd, cargo_target);
    cmd.args(["-E", DB_TEST_FILTER]);
    run(&mut cmd)
}

fn check_sqlx(
    root: &Path,
    manifest: &ArtifactManifest,
    cargo_target: Option<&str>,
    pg: &EphemeralPostgres,
) -> Result<()> {
    require_tool(
        "cargo-sqlx",
        &format!(
            "install via `cargo install sqlx-cli --version {} --locked --no-default-features --features postgres,rustls`",
            manifest.sqlx_cli_version
        ),
    )?;
    let url = pg.url();
    run(command_in("cargo", root).args(["sqlx", "migrate", "run", "-D", &url]))?;

    let mut prepare = command_in("cargo", root);
    prepare.args(["sqlx", "prepare", "--workspace", "--check", "-D", &url]);
    if let Some(target) = cargo_target {
        prepare.args(["--", "--target", target]);
    }
    run(&mut prepare)
}

// ---------------------------------------------------------------------------
// Tier::Kvm (the Compose/VMM E2E suite)
// ---------------------------------------------------------------------------

fn run_kvm(
    root: &Path,
    args: &VerifyArgs,
    checks: &[Check],
    outcomes: &mut Vec<CheckOutcome>,
) -> Result<()> {
    for &check in checks {
        run_step(outcomes, check, || match check {
            Check::E2e => check_kvm_e2e(root, args),
            _ => unreachable!("non-kvm check routed to run_kvm: {check}"),
        })?;
    }
    Ok(())
}

fn check_kvm_e2e(root: &Path, args: &VerifyArgs) -> Result<()> {
    if !Path::new("/dev/kvm").exists() {
        bail!("/dev/kvm not found: --tier kvm requires KVM hardware or nested virtualization");
    }
    if !Path::new("/dev/net/tun").exists() {
        eprintln!("WARNING: /dev/net/tun not found; VM networking tests may fail");
    }
    require_tool("docker", "install Docker with Compose v2 for the E2E stack")?;
    require_tool("uv", "install uv from https://docs.astral.sh/uv/")?;

    let mut cmd = command_in("bash", root);
    cmd.arg("e2e/run_e2e_tests.sh");
    if args.skip_build {
        cmd.env("SKIP_BUILD", "1");
    }
    if args.enable_otel {
        cmd.env("ENABLE_OTEL", "1");
    }
    if let Some(log_dir) = &args.log_dir {
        // From the repo root: the script runs in e2e/.
        cmd.env("E2E_LOG_DIR", root.join(log_dir));
    }

    match args.shard.as_deref() {
        Some("bench") => {
            cmd.env_remove("E2E_SHARD");
            if args.pytest_args.is_empty() {
                cmd.args(["bench_hypervisors.py", "-s"]);
            }
        }
        Some(shard) => {
            cmd.env("E2E_SHARD", shard);
        }
        None => {}
    }

    cmd.args(&args.pytest_args);
    run(&mut cmd)
}

// ---------------------------------------------------------------------------
// Tier::Ui (the desktop app, a Cargo workspace of its own)
// ---------------------------------------------------------------------------

fn run_ui(root: &Path, checks: &[Check], outcomes: &mut Vec<CheckOutcome>) -> Result<()> {
    // From inside it, so that its own .cargo/config.toml builds it for the host.
    let ui = root.join("ui");
    let cargo = |args: &[&str]| run(command_in("cargo", &ui).args(args));
    for &check in checks {
        run_step(outcomes, check, || match check {
            Check::UiFmt => cargo(&["+nightly", "fmt", "--all", "--", "--check"]),
            // --locked: a new dependency of qarax-api changes ui/Cargo.lock too.
            Check::UiClippy => {
                cargo(&[
                    "clippy",
                    "--locked",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ])?;
                // The build for the browser has code of its own.
                cargo(&[
                    "clippy",
                    "--locked",
                    "--target",
                    "wasm32-unknown-unknown",
                    "--",
                    "-D",
                    "warnings",
                ])
            }
            Check::UiTest => cargo(&["test", "--locked"]),
            // Every page, rendered offscreen: a page that panics fails it.
            Check::UiSnapshot => cargo(&[
                "run",
                "--locked",
                "--example",
                "snapshot",
                "--",
                "target/snapshots",
            ]),
            _ => unreachable!("non-ui check routed to run_ui: {check}"),
        })?;
    }
    Ok(())
}
