//! The journal of a VM's guest: the calls that changed it, in order, and what
//! came of them. A call is recorded before it is made, so none that reached
//! the guest is missing.

use guest_protocol as proto;
use sqlx::{PgExecutor, PgPool, types::Json};
use uuid::Uuid;

use crate::pagination::PageRequest;
pub use qarax_api::journal::{JournalCall, JournalOutcome, JournalStep};

/// Record `call` as the next step of VM `vm_id`, pending, and return its
/// number.
pub async fn begin(pool: &PgPool, vm_id: Uuid, call: &JournalCall) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
WITH next AS (
    UPDATE vms SET journal_step = journal_step + 1 WHERE id = $1 RETURNING journal_step
)
INSERT INTO vm_journal (vm_id, step, call, outcome)
SELECT $1, journal_step, $2, $3 FROM next
RETURNING step
        "#,
        vm_id,
        Json(call) as Json<&JournalCall>,
        Json(JournalOutcome::Pending) as Json<JournalOutcome>,
    )
    .fetch_one(pool)
    .await
}

/// Record what came of a step.
///
/// Whoever reads the journal from now on sees it, but it isn't waited for to
/// reach the disk (`synchronous_commit`, for this statement's transaction): a
/// database that crashes within a second of it has the step pending, as if it
/// had crashed before the call returned. Anything committed after it that is
/// on disk, such as a snapshot of the VM, has it on disk too.
pub async fn finish(
    pool: &PgPool,
    vm_id: Uuid,
    step: i64,
    outcome: &JournalOutcome,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
UPDATE vm_journal SET outcome = $3
WHERE vm_id = $1 AND step = $2 AND set_config('synchronous_commit', 'off', TRUE) = 'off'
        "#,
        vm_id,
        step,
        Json(outcome) as Json<&JournalOutcome>,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the exit of `process`, if it has exited, on the step that started
/// it: the last with its ID, since a guest that boots again, or is restored,
/// gives the IDs out again.
pub async fn process_seen(
    pool: &PgPool,
    vm_id: Uuid,
    process: &proto::Process,
) -> Result<(), sqlx::Error> {
    let outcome = process_outcome(process);
    if !matches!(outcome, JournalOutcome::Exited { .. }) {
        return Ok(());
    }
    sqlx::query!(
        r#"
UPDATE vm_journal SET outcome = $3
WHERE vm_id = $1
  AND step = (
      SELECT MAX(step) FROM vm_journal
      WHERE vm_id = $1 AND (outcome->>'process_id')::bigint = $2
  )
  AND outcome->>'state' = 'running'
        "#,
        vm_id,
        process.id as i64,
        Json(&outcome) as Json<&JournalOutcome>,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The last step of `vm_id` that has returned, 0 when none has: what a
/// snapshot or a fork made now holds the effects of. A call still being made
/// may or may not have taken effect by then.
pub async fn last_returned(db: impl PgExecutor<'_>, vm_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT COALESCE(MAX(step), 0) AS "step!"
FROM vm_journal
WHERE vm_id = $1 AND outcome->>'state' <> 'pending'
        "#,
        vm_id
    )
    .fetch_one(db)
    .await
}

/// Start the journal of `fork_id` with its source's steps up to `step`.
pub async fn copy_for_fork(
    db: impl PgExecutor<'_>,
    source_id: Uuid,
    fork_id: Uuid,
    step: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO vm_journal (vm_id, step, call, outcome, started_at)
SELECT $2, step, call, outcome, started_at
FROM vm_journal
WHERE vm_id = $1 AND step <= $3
        "#,
        source_id,
        fork_id,
        step
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The steps of `vm_id` after `after_step`, oldest first.
pub async fn list(
    pool: &PgPool,
    vm_id: Uuid,
    after_step: i64,
    page: &PageRequest,
) -> Result<Vec<JournalStep>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"
SELECT step, call AS "call: Json<JournalCall>", outcome AS "outcome: Json<JournalOutcome>",
       started_at
FROM vm_journal
WHERE vm_id = $1 AND step > $2 AND ($3::text IS NULL OR step > $3::text::bigint)
ORDER BY step
LIMIT $4
        "#,
        vm_id,
        after_step,
        page.after_key(),
        page.fetch_limit()
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| JournalStep {
            step: row.step,
            call: row.call.0,
            outcome: row.outcome.0,
            started_at: row.started_at,
        })
        .collect())
}

/// `exec` as the journal keeps it: without what may be secret.
pub fn exec_call(exec: &proto::Exec) -> JournalCall {
    JournalCall::Exec {
        argv: exec.command.argv(),
        cwd: exec.cwd.clone(),
        user: exec.user.clone(),
        env: exec.env.keys().cloned().collect(),
        stdin_bytes: exec.stdin.as_ref().map(|stdin| stdin.len() as u64),
        kill_after_secs: exec.kill_after_secs,
    }
}

/// What came of the exec that started `process`, as far as it shows.
pub fn process_outcome(process: &proto::Process) -> JournalOutcome {
    match process.state {
        proto::State::Running => JournalOutcome::Running {
            process_id: process.id,
        },
        proto::State::Exited {
            exit_code,
            signal,
            timed_out,
        } => JournalOutcome::Exited {
            process_id: process.id,
            exit_code,
            signal: signal.map(proto::signal_name),
            timed_out,
        },
    }
}
