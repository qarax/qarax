use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::changed::{collect_changed_files, select_checks};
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

    /// Route only the checks required for files changed since BASE_REF (defaults to origin/master).
    #[arg(long, value_name = "BASE_REF", num_args = 0..=1, default_missing_value = "")]
    pub changed: Option<String>,

    /// Reuse an already-running Postgres instead of starting an ephemeral container (integration tier).
    #[arg(long)]
    pub use_existing_db: bool,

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

    let checks = resolve_checks(&root, &args)?;
    if checks.is_empty() {
        eprintln!("No checks selected for tier={}; nothing to do.", args.tier);
        return Ok(());
    }

    eprintln!(
        "=== qarax verify (tier={}, checks=[{}]) ===",
        args.tier,
        checks
            .iter()
            .map(|c| c.slug())
            .collect::<Vec<_>>()
            .join(", ")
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
            &args,
            &checks,
            &mut outcomes,
        ),
        Tier::Kvm => run_kvm(&root, &args, &checks, &mut outcomes),
    };

    print_summary(args.tier, &outcomes);
    result
}

fn resolve_checks(root: &Path, args: &VerifyArgs) -> Result<Vec<Check>> {
    for &check in &args.only {
        if check.tier() != args.tier {
            bail!(
                "check `{}` belongs to tier `{}`, not `{}`",
                check,
                check.tier(),
                args.tier
            );
        }
    }
    for &check in &args.skip {
        if check.tier() != args.tier {
            bail!(
                "skipped check `{}` belongs to tier `{}`, not `{}`",
                check,
                check.tier(),
                args.tier
            );
        }
    }

    let mut selected: Vec<Check> = if let Some(base_ref) = &args.changed {
        let (resolved_base, files) = collect_changed_files(root, Some(base_ref.as_str()))?;
        let routed = select_checks(args.tier, &files);
        eprintln!(
            "Changed-file routing (base={resolved_base}, {} file(s)) -> [{}]",
            files.len(),
            routed
                .iter()
                .map(|c| c.slug())
                .collect::<Vec<_>>()
                .join(", ")
        );
        routed
    } else {
        Check::for_tier(args.tier).to_vec()
    };

    if !args.only.is_empty() {
        let only_set: HashSet<Check> = args.only.iter().copied().collect();
        selected.retain(|c| only_set.contains(c));
    }

    if !args.skip.is_empty() {
        let skip_set: HashSet<Check> = args.skip.iter().copied().collect();
        selected.retain(|c| !skip_set.contains(c));
    }

    Ok(selected)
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
            outcome.check.slug(),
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
            Check::Webui => check_webui(root),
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

fn check_webui(root: &Path) -> Result<()> {
    require_tool(
        "pnpm",
        "install pnpm matching webui/package.json packageManager",
    )?;
    let webui = root.join("webui");
    run(command_in("pnpm", &webui).args(["install", "--frozen-lockfile"]))?;
    run(command_in("pnpm", &webui).arg("lint"))?;
    run(command_in("pnpm", &webui).arg("check"))?;
    run(command_in("pnpm", &webui).arg("build"))
}

// ---------------------------------------------------------------------------
// Tier::Integration (ephemeral Postgres + migrations/sqlx + DB/HTTP tests)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct DbConnection {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
}

impl DbConnection {
    fn from_env() -> Self {
        Self {
            host: env::var("DATABASE_HOST").unwrap_or_else(|_| "localhost".to_string()),
            port: env::var("DATABASE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5432),
            user: env::var("DATABASE_USERNAME").unwrap_or_else(|_| "qarax".to_string()),
            password: env::var("DATABASE_PASSWORD").unwrap_or_else(|_| "qarax".to_string()),
            database: env::var("DATABASE_NAME").unwrap_or_else(|_| "qarax".to_string()),
        }
    }

    fn url_for_db(&self, db_name: &str) -> String {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            self.user, self.password, self.host, self.port, db_name
        )
    }

    fn apply_env(&self, cmd: &mut Command) {
        cmd.env("DATABASE_HOST", &self.host)
            .env("DATABASE_PORT", self.port.to_string())
            .env("DATABASE_USERNAME", &self.user)
            .env("DATABASE_PASSWORD", &self.password)
            .env("DATABASE_NAME", &self.database);
    }
}

struct EphemeralPostgres {
    engine: String,
    name: String,
    /// `<engine> start --attach`, in our process group: a Ctrl-C reaches it,
    /// and it hands the signal on to Postgres, whose container `--rm` then
    /// removes. Drop covers a normal exit, and `remove_orphans` the rest.
    attached: Child,
    conn: DbConnection,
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
            conn: DbConnection {
                host: "127.0.0.1".to_string(),
                port,
                user: "qarax".to_string(),
                password: "qarax".to_string(),
                database: "qarax".to_string(),
            },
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
        let addr = SocketAddr::from(([127, 0, 0, 1], self.conn.port));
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

struct ThrowawayDbGuard {
    root: PathBuf,
    url: String,
}

impl Drop for ThrowawayDbGuard {
    fn drop(&mut self) {
        let _ = command_in("cargo", &self.root)
            .args(["sqlx", "database", "drop", "-y", "-f", "-D", &self.url])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn run_integration(
    root: &Path,
    manifest: &ArtifactManifest,
    cargo_target: Option<&str>,
    args: &VerifyArgs,
    checks: &[Check],
    outcomes: &mut Vec<CheckOutcome>,
) -> Result<()> {
    let use_existing = args.use_existing_db
        || env::var("QARAX_USE_EXISTING_DB")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);

    let ephemeral = if use_existing {
        None
    } else {
        Some(EphemeralPostgres::start(&manifest.postgres_image)?)
    };
    let db = match &ephemeral {
        Some(pg) => pg.conn.clone(),
        None => {
            let conn = DbConnection::from_env();
            eprintln!("Using existing Postgres at {}:{}", conn.host, conn.port);
            conn
        }
    };

    for &check in checks {
        run_step(outcomes, check, || match check {
            Check::DbTests => check_db_tests(root, cargo_target, &db),
            Check::Sqlx => check_sqlx(root, manifest, cargo_target, &db),
            _ => unreachable!("non-integration check routed to run_integration: {check}"),
        })?;
    }
    Ok(())
}

fn check_db_tests(root: &Path, cargo_target: Option<&str>, db: &DbConnection) -> Result<()> {
    require_tool(
        "cargo-nextest",
        "install via `cargo install cargo-nextest --locked`",
    )?;
    let mut cmd = command_in("cargo", root);
    cmd.env("SQLX_OFFLINE", "true");
    db.apply_env(&mut cmd);
    cmd.args(["nextest", "run", "--workspace", "--features", OTEL_FEATURES]);
    apply_cargo_target(&mut cmd, cargo_target);
    cmd.args(["-E", DB_TEST_FILTER]);
    run(&mut cmd)
}

fn check_sqlx(
    root: &Path,
    manifest: &ArtifactManifest,
    cargo_target: Option<&str>,
    db: &DbConnection,
) -> Result<()> {
    require_tool(
        "cargo-sqlx",
        &format!(
            "install via `cargo install sqlx-cli --version {} --locked --no-default-features --features postgres,rustls`",
            manifest.sqlx_cli_version
        ),
    )?;
    let throwaway_db = format!("{}_sqlx_{}", db.database, std::process::id());
    let url = db.url_for_db(&throwaway_db);
    let _guard = ThrowawayDbGuard {
        root: root.to_path_buf(),
        url: url.clone(),
    };

    run(command_in("cargo", root).args(["sqlx", "database", "create", "-D", &url]))?;
    run(command_in("cargo", root).args(["sqlx", "migrate", "run", "-D", &url]))?;

    let mut prepare = command_in("cargo", root);
    prepare.args(["sqlx", "prepare", "--workspace", "--check", "-D", &url]);
    if let Some(target) = cargo_target {
        prepare.args(["--", "--target", target]);
    }
    run(&mut prepare)
}

// ---------------------------------------------------------------------------
// Tier::Kvm (real Compose/VMM E2E suite + leftover Compose resources check)
// ---------------------------------------------------------------------------

fn run_kvm(
    root: &Path,
    args: &VerifyArgs,
    checks: &[Check],
    outcomes: &mut Vec<CheckOutcome>,
) -> Result<()> {
    // run_e2e_tests.sh creates this file when it leaves the stack running (KEEP,
    // or a stack that was up before it started), so whether the e2e project
    // should be gone is the script's call, not a second guess here.
    let kept_stack_file =
        env::temp_dir().join(format!("qarax-verify-kept-stack-{}", std::process::id()));
    remove_if_present(&kept_stack_file)?;

    let mut first_err: Option<anyhow::Error> = None;
    for &check in checks {
        let res = run_step(outcomes, check, || match check {
            Check::E2e => check_kvm_e2e(root, args, &kept_stack_file),
            Check::Hygiene if kept_stack_file.exists() => {
                eprintln!("Skipping: run_e2e_tests.sh left the stack running");
                Ok(())
            }
            Check::Hygiene => check_kvm_hygiene(),
            _ => unreachable!("non-kvm check routed to run_kvm: {check}"),
        });
        if let Err(err) = res
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }

    let removed = remove_if_present(&kept_stack_file);
    match first_err {
        Some(err) => Err(err),
        None => removed,
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn check_kvm_e2e(root: &Path, args: &VerifyArgs, kept_stack_file: &Path) -> Result<()> {
    if !Path::new("/dev/kvm").exists() {
        bail!("/dev/kvm not found: --tier kvm requires KVM hardware or nested virtualization");
    }
    if !Path::new("/dev/net/tun").exists() {
        eprintln!("WARNING: /dev/net/tun not found; VM networking tests may fail");
    }
    require_tool("docker", "install Docker with Compose v2 for the E2E stack")?;
    require_tool("uv", "install uv from https://docs.astral.sh/uv/")?;

    let mut cmd = command_in("bash", root);
    cmd.arg("e2e/run_e2e_tests.sh")
        .env("E2E_KEPT_STACK_FILE", kept_stack_file);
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

/// The e2e Compose project's containers, volumes and networks, which
/// run_e2e_tests.sh's teardown (`down -v`) removes.
fn check_kvm_hygiene() -> Result<()> {
    let filter = "label=com.docker.compose.project=e2e";
    let mut leftovers = Vec::new();
    for (kind, list) in [
        ("container", vec!["ps", "-aq", "--filter", filter]),
        ("volume", vec!["volume", "ls", "-q", "--filter", filter]),
        ("network", vec!["network", "ls", "-q", "--filter", filter]),
    ] {
        let ids = capture(Command::new("docker").args(&list))?;
        leftovers.extend(ids.split_whitespace().map(|id| format!("{kind} {id}")));
    }
    if !leftovers.is_empty() {
        bail!(
            "the e2e Compose project outlived its teardown:\n  - {}",
            leftovers.join("\n  - ")
        );
    }
    eprintln!("No e2e Compose containers, volumes or networks left.");
    Ok(())
}
