//! C3 budget hot-path (P5, DECISIONS §2 W2): resolve the caller's budget node and
//! run a concurrency-safe hard **reserve → commit** around the inference call.
//!
//! Budgets bind to the identity/node, never to a key. At execution C1 resolves the
//! authenticated caller → their personal unit's node (via `core.unit_members`, §D Phase 5),
//! reserves a worst-case estimate (PR-4), runs inference, then commits the actual spend
//! (releasing the surplus). Enforcement is server-side + serialized in the DB
//! (`budget_reserve` locks the ancestor path FOR UPDATE) — a `hard` cap cannot be
//! exceeded even under concurrency. **Fail-closed**: no resolvable node ⇒ deny.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use crate::state::SharedState;

/// How often the background sweep rolls over budget periods that have ended and expires lapsed holds.
const PERIOD_SWEEP_TICK: Duration = Duration::from_secs(60);

/// Conservative worst-case USD per output token for the pre-call reserve. Set above
/// the priciest routed model so a `hard` cap can never be exceeded by
/// under-estimation; the surplus hold is released at commit (PR-4). Operator-tunable
/// later — a fallback constant, not a baked provider price.
const WORST_CASE_USD_PER_TOKEN: f64 = 0.00006;

#[derive(Debug)]
pub enum BudgetError {
    /// The caller resolves to no budget node — deny (fail-closed).
    NoNode,
    /// A `hard` cap in the node's ancestor path has no headroom for the reserve.
    Exceeded,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for BudgetError {
    fn from(e: sqlx::Error) -> Self {
        BudgetError::Db(e)
    }
}

/// Worst-case reserve amount (PR-4). A true upper bound on the call's cost: charges
/// BOTH the estimated INPUT tokens and the requested `max_output` tokens at the
/// worst-case rate. Billing input at the same conservative output rate over-reserves
/// (safe for a `hard` cap — a tiny `max_output` with a huge prompt can no longer slip
/// past the headroom check); the surplus is released at commit.
pub fn estimate(input_est: u32, max_output: u32) -> f64 {
    ((input_est as u64 + max_output as u64) as f64) * WORST_CASE_USD_PER_TOKEN
}

/// Resolve the caller's budget node id (§D Phase 5: over the split org tree). Their PERSONAL unit's
/// node (`core.unit_members` → `core.org_units.is_personal` → `governance.nodes`) first, else the
/// tenant's org-root node (`core.org_units.parent_id is null`). The returned id is a
/// `governance.nodes.id` which == its `org_unit_id` (DC-1), so `budget_reserve` walks the org tree from
/// it. Fail-closed (`NoNode`) when neither exists — every ancestor unit with a hard cap is enforced.
pub async fn resolve_node(pool: &PgPool, tenant: Uuid, subject: Uuid) -> Result<Uuid, BudgetError> {
    let leaf: Option<Uuid> = sqlx::query_scalar(
        "select n.id from governance.nodes n \
           join core.org_units ou on ou.tenant_id = n.tenant_id and ou.id = n.org_unit_id \
           join core.unit_members um on um.tenant_id = ou.tenant_id and um.unit_id = ou.id \
          where n.tenant_id = $1 and um.profile_id = $2 \
          order by ou.is_personal desc limit 1",
    )
    .bind(tenant)
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    if let Some(id) = leaf {
        return Ok(id);
    }

    let root: Option<Uuid> = sqlx::query_scalar(
        "select n.id from governance.nodes n \
           join core.org_units ou on ou.tenant_id = n.tenant_id and ou.id = n.org_unit_id \
          where n.tenant_id = $1 and ou.parent_id is null \
          order by ou.level asc limit 1",
    )
    .bind(tenant)
    .fetch_optional(pool)
    .await?;
    root.ok_or(BudgetError::NoNode)
}

/// A reserved budget hold. Settle it exactly once: [`Hold::commit`] with the actual spend, or
/// [`Hold::release`] when the call failed.
///
/// Settling does not depend on the request that took the hold running to the end: a settle runs on
/// a task of its own (it completes even if the awaiting handler is cancelled), and a hold dropped
/// unsettled — the client went away, an early return, a panic — is released from `Drop`. A hold
/// that still never settles (the process stopped) lapses at its expiry and is freed by the next
/// reserve on its path or the background sweep.
#[must_use = "a hold must be committed or released"]
pub struct Hold {
    pool: PgPool,
    tenant: Uuid,
    id: Uuid,
    settled: bool,
}

impl Hold {
    /// Commit the hold and record the actual spend on the node path (releases the surplus).
    /// Transient database failures are retried; `budget_commit` acts at most once per hold, so a
    /// retry after an attempt whose reply was lost never charges twice.
    pub async fn commit(mut self, actual: f64) -> Result<(), sqlx::Error> {
        self.settled = true;
        let (pool, tenant, id) = (self.pool.clone(), self.tenant, self.id);
        let res =
            settle(async move { with_retry(|| commit(&pool, tenant, id, actual)).await }).await;
        if let Err(e) = &res {
            // The hold stays active and lapses at its expiry, which frees its reserve.
            tracing::error!(hold = %id, "budgets: commit failed after retries, spend not recorded: {e}");
        }
        res
    }

    /// Release the hold without spending — frees the reserved headroom.
    pub async fn release(mut self) {
        self.settled = true;
        let (pool, tenant, id) = (self.pool.clone(), self.tenant, self.id);
        if let Err(e) = settle(async move { with_retry(|| release(&pool, tenant, id)).await }).await
        {
            tracing::warn!(hold = %id, "budgets: release failed (the hold lapses at its expiry): {e}");
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // Dropped unsettled: release on a task of its own. With no runtime left (shutdown) the
        // hold lapses at its expiry instead.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (pool, tenant, id) = (self.pool.clone(), self.tenant, self.id);
        rt.spawn(async move {
            if let Err(e) = with_retry(|| release(&pool, tenant, id)).await {
                tracing::warn!(hold = %id, "budgets: release of an unsettled hold failed (it lapses at its expiry): {e}");
            }
        });
    }
}

/// Run a settle on a task of its own and wait for it, so cancelling the waiter cannot cut it short.
async fn settle<F>(fut: F) -> Result<(), sqlx::Error>
where
    F: std::future::Future<Output = Result<(), sqlx::Error>> + Send + 'static,
{
    tokio::spawn(fut)
        .await
        .unwrap_or_else(|e| Err(sqlx::Error::Protocol(format!("budget settle task: {e}"))))
}

/// Hard reserve `amount` against `node`'s ancestor path. Maps the DB
/// `check_violation` (over a hard cap) → [`BudgetError::Exceeded`].
pub async fn reserve(
    pool: &PgPool,
    tenant: Uuid,
    node: Uuid,
    amount: f64,
    idem: Option<&str>,
) -> Result<Hold, BudgetError> {
    let res =
        sqlx::query_scalar::<_, Uuid>("select public.budget_reserve($1, $2, $3::numeric, $4)")
            .bind(tenant)
            .bind(node)
            .bind(amount)
            .bind(idem)
            .fetch_one(pool)
            .await;
    match res {
        Ok(id) => Ok(Hold {
            pool: pool.clone(),
            tenant,
            id,
            settled: false,
        }),
        Err(e) => {
            // 23514 = check_violation — raised by budget_reserve over a hard cap.
            if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23514") {
                Err(BudgetError::Exceeded)
            } else {
                Err(BudgetError::Db(e))
            }
        }
    }
}

/// How many times a settle is attempted (with a doubling backoff from [`SETTLE_BACKOFF`]).
const SETTLE_ATTEMPTS: u32 = 4;
const SETTLE_BACKOFF: Duration = Duration::from_millis(100);

/// Whether a failed settle may succeed if tried again: a dropped connection, an exhausted pool, or a
/// database error that names a transient condition (serialization failure, deadlock, lock timeout,
/// connection loss, shutdown/failover, too many connections). Logic errors are final.
fn is_transient(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(d) => d.code().is_some_and(|c| {
            c.starts_with("08")
                || matches!(
                    c.as_ref(),
                    "40001" | "40P01" | "55P03" | "57P01" | "57P02" | "57P03" | "53300"
                )
        }),
        _ => false,
    }
}

/// Run a settle, trying again while it fails transiently.
async fn with_retry<F, Fut>(mut op: F) -> Result<(), sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), sqlx::Error>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Err(e) if attempt < SETTLE_ATTEMPTS && is_transient(&e) => {
                tracing::warn!("budgets: settle attempt {attempt} failed, retrying: {e}");
                tokio::time::sleep(SETTLE_BACKOFF * 2u32.pow(attempt - 1)).await;
                attempt += 1;
            }
            r => return r,
        }
    }
}

async fn commit(pool: &PgPool, tenant: Uuid, hold: Uuid, actual: f64) -> Result<(), sqlx::Error> {
    sqlx::query("select public.budget_commit($1, $2, $3::numeric)")
        .bind(tenant)
        .bind(hold)
        .bind(actual)
        .execute(pool)
        .await?;
    Ok(())
}

async fn release(pool: &PgPool, tenant: Uuid, hold: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("select public.budget_release($1, $2)")
        .bind(tenant)
        .bind(hold)
        .execute(pool)
        .await?;
    Ok(())
}

/// Expire every lapsed hold across tenants, freeing its reserve (`public.budget_expire_holds`).
/// Returns how many were expired.
pub async fn expire_lapsed_holds(pool: &PgPool) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("select public.budget_expire_holds(null)")
        .fetch_one(pool)
        .await
}

/// Roll over every budget node, across tenants, whose daily/weekly/monthly period has ended
/// (`public.budget_roll_due`). Returns how many nodes started a new period.
pub async fn roll_due_periods(pool: &PgPool) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("select public.budget_roll_due(null)")
        .fetch_one(pool)
        .await
}

/// Spawn the background budget sweep: roll over ended periods and expire lapsed holds. Caps never
/// depend on it — reserve and commit roll a node over themselves before they touch it, and reserve
/// frees lapsed holds on its own path — it only keeps idle nodes, and what the budget tree and
/// analytics read from them, current.
pub fn spawn_period_sweep(state: SharedState) {
    tokio::spawn(async move {
        tracing::info!(
            "budgets: period sweep started (tick {}s)",
            PERIOD_SWEEP_TICK.as_secs()
        );
        loop {
            tokio::time::sleep(PERIOD_SWEEP_TICK).await;
            match roll_due_periods(&state.pool).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("budgets: started a new period on {n} node(s)"),
                Err(e) => tracing::warn!("budgets: period sweep error: {e}"),
            }
            match expire_lapsed_holds(&state.pool).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("budgets: expired {n} lapsed hold(s)"),
                Err(e) => tracing::warn!("budgets: hold expiry sweep error: {e}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn io_error() -> sqlx::Error {
        sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))
    }

    #[test]
    fn connection_and_pool_failures_are_transient_and_logic_errors_are_not() {
        assert!(is_transient(&io_error()));
        assert!(is_transient(&sqlx::Error::PoolTimedOut));
        assert!(!is_transient(&sqlx::Error::RowNotFound));
        assert!(!is_transient(&sqlx::Error::PoolClosed));
    }

    #[tokio::test]
    async fn a_settle_is_retried_through_transient_failures() {
        let calls = AtomicU32::new(0);
        let res = with_retry(|| async {
            if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(io_error())
            } else {
                Ok(())
            }
        })
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_settle_is_not_retried_on_a_permanent_error_and_gives_up_eventually() {
        let calls = AtomicU32::new(0);
        let res = with_retry(|| async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(sqlx::Error::RowNotFound)
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = AtomicU32::new(0);
        let res = with_retry(|| async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(io_error())
        })
        .await;
        assert!(res.is_err());
        assert!(
            calls.load(Ordering::SeqCst) > 1,
            "a transient failure was not retried"
        );
        assert_eq!(calls.load(Ordering::SeqCst), SETTLE_ATTEMPTS);
    }

    // ── live-DB holds. Ignored by default:
    //    `cargo test -p torii-gateway budgets:: -- --include-ignored` ──
    async fn pool() -> PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect local Supabase (55322)")
    }

    /// A fresh tenant with one capped org-root node; returns (tenant, node).
    async fn tenant_with_node(pool: &PgPool, cap: f64) -> (Uuid, Uuid) {
        let t = Uuid::new_v4();
        sqlx::query(
            "insert into core.tenants (id, name, slug, modified_by) \
             values ($1, 'hold-test', $2, 'hold-test')",
        )
        .bind(t)
        .bind(format!("hold-test-{t}"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into core.unit_levels (tenant_id, level, label) values ($1, 0, 'Organization') \
             on conflict do nothing",
        )
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
        let node: Uuid = sqlx::query_scalar(
            "insert into core.org_units (tenant_id, parent_id, level, name, is_personal, modified_by) \
             values ($1, null, 0, 'Organization', false, 'hold-test') returning id",
        )
        .bind(t)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into governance.nodes (tenant_id, id, org_unit_id, cap_amount, enforcement, modified_by) \
             values ($1, $2, $2, $3::numeric, 'hard', 'hold-test')",
        )
        .bind(t)
        .bind(node)
        .bind(cap)
        .execute(pool)
        .await
        .unwrap();
        (t, node)
    }

    async fn hold_status(pool: &PgPool, tenant: Uuid, hold: Uuid) -> String {
        sqlx::query_scalar(
            "select status::text from public.budget_holds where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(hold)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// (reserved, spent) on a node.
    async fn amounts(pool: &PgPool, tenant: Uuid, node: Uuid) -> (f64, f64) {
        sqlx::query_as(
            "select reserved_amount::float8, spent_amount::float8 from governance.nodes \
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(node)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Wait (bounded) for a hold to reach `want` — settles may finish on a task of their own.
    async fn await_status(pool: &PgPool, tenant: Uuid, hold: Uuid, want: &str) {
        for _ in 0..100 {
            if hold_status(pool, tenant, hold).await == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "hold {hold} never reached {want} (is {})",
            hold_status(pool, tenant, hold).await
        );
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_hold_dropped_without_settling_is_released() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 10.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;
        assert_eq!(amounts(&pool, t, node).await.0, 1.5);

        // the request future holding it goes away (client disconnect, error path, panic).
        drop(hold);

        await_status(&pool, t, id, "released").await;
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.0));
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_commit_completes_even_when_its_caller_goes_away() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 10.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;

        // poll the commit once, then drop it — as a cancelled request handler would.
        let _ = tokio::time::timeout(Duration::ZERO, hold.commit(0.25)).await;

        await_status(&pool, t, id, "committed").await;
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.25));
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_settled_hold_is_not_settled_again_on_drop() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 10.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;
        hold.commit(0.5).await.expect("commit");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(hold_status(&pool, t, id).await, "committed");
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.5));

        let hold = reserve(&pool, t, node, 1.0, None).await.expect("reserve");
        let id = hold.id;
        hold.release().await;
        assert_eq!(hold_status(&pool, t, id).await, "released");
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.5));
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn the_sweep_expires_lapsed_holds_and_restores_headroom() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 2.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;
        // the guard never settles: this models a process that stopped mid-call.
        std::mem::forget(hold);
        sqlx::query(
            "update public.budget_holds set expires_at = now() - interval '1 second' \
              where tenant_id = $1 and id = $2",
        )
        .bind(t)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let n = expire_lapsed_holds(&pool).await.expect("sweep");
        assert!(n >= 1, "sweep expired {n} holds");
        assert_eq!(hold_status(&pool, t, id).await, "expired");
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.0));
        // the full cap is available again.
        let again = reserve(&pool, t, node, 2.0, None)
            .await
            .expect("headroom restored");
        again.release().await;
    }
}
