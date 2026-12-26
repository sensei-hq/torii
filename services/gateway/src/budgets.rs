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

/// The expiry `budget_reserve` gives a new hold before its holder first renews it — the database's
/// fallback for a holder that never renews.
const RESERVE_TTL: Duration = Duration::from_secs(300);
/// Default hold ttl past its last renewal (`TORII_BUDGET_HOLD_TTL_SECS` overrides).
const DEFAULT_HOLD_TTL: Duration = Duration::from_secs(300);
/// Default window a commit is retried through transient failures before it is parked
/// (`TORII_BUDGET_COMMIT_RETRY_SECS` overrides). Long enough to ride out a database restart or
/// failover; the hold keeps being renewed meanwhile, so it does not lapse.
const DEFAULT_COMMIT_RETRY: Duration = Duration::from_secs(120);
/// First backoff between settle attempts, doubling up to [`MAX_SETTLE_BACKOFF`] (jittered).
const SETTLE_BACKOFF: Duration = Duration::from_millis(100);
const MAX_SETTLE_BACKOFF: Duration = Duration::from_secs(5);

/// How budget holds are kept alive and settled — operator config, read once from the environment
/// ([`HoldPolicy::from_env`]); the defaults apply to anything unset or invalid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoldPolicy {
    /// How long a hold lives past its last renewal. A live hold is renewed every third of this (or
    /// of [`RESERVE_TTL`], when shorter), so it never lapses while its call runs; a hold whose
    /// holder stopped lapses within one ttl of its last renewal.
    pub ttl: Duration,
    /// How a commit is retried through transient failures before it is parked.
    pub commit_retry: RetryPolicy,
}

/// How long, and how often, a settle is retried through transient failures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    /// Retries stop once this much time has passed since the first attempt.
    pub window: Duration,
    /// Backoff after the first failure; it doubles after each further one, up to `max_backoff`.
    pub first_backoff: Duration,
    pub max_backoff: Duration,
}

impl HoldPolicy {
    /// The policy from `TORII_BUDGET_HOLD_TTL_SECS` and `TORII_BUDGET_COMMIT_RETRY_SECS`.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// The policy from a key lookup; an unset, unparsable or zero value takes its default.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let secs = |key: &str| {
            get(key)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|s| *s > 0)
                .map(Duration::from_secs)
        };
        let d = Self::default();
        Self {
            ttl: secs("TORII_BUDGET_HOLD_TTL_SECS").unwrap_or(d.ttl),
            commit_retry: RetryPolicy {
                window: secs("TORII_BUDGET_COMMIT_RETRY_SECS").unwrap_or(d.commit_retry.window),
                ..d.commit_retry
            },
        }
    }

    /// How often a live hold is renewed: a third of the shortest expiry it can have.
    fn renew_every(&self) -> Duration {
        (self.ttl.min(RESERVE_TTL) / 3).max(Duration::from_millis(100))
    }
}

impl Default for HoldPolicy {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_HOLD_TTL,
            commit_retry: RetryPolicy {
                window: DEFAULT_COMMIT_RETRY,
                first_backoff: SETTLE_BACKOFF,
                max_backoff: MAX_SETTLE_BACKOFF,
            },
        }
    }
}

/// The process's hold policy, read from the environment on first use.
fn policy() -> HoldPolicy {
    static POLICY: std::sync::OnceLock<HoldPolicy> = std::sync::OnceLock::new();
    *POLICY.get_or_init(HoldPolicy::from_env)
}

/// A reserved budget hold. Settle it exactly once: [`Hold::run`] around the metered call (commits
/// its cost, or releases on failure), or [`Hold::commit`] / [`Hold::release`] directly.
///
/// While it is unsettled the hold is renewed on the policy's ttl, so a long call keeps its reserve.
/// Settling does not depend on the request that took the hold running to the end: the metered call
/// in [`Hold::run`] and every settle run on a task of their own (they complete even if the
/// awaiting handler is cancelled), and a hold dropped unsettled before its call started — an early
/// return, a panic — is released from `Drop`. A hold that still never settles (the process
/// stopped) is no longer renewed, lapses at its expiry and is freed by the next reserve on its path
/// or the background sweep.
#[must_use = "a hold must be committed or released"]
pub struct Hold {
    pool: PgPool,
    tenant: Uuid,
    id: Uuid,
    /// The USD amount reserved — the call's worst case.
    amount: f64,
    policy: HoldPolicy,
    renewal: Option<tokio::task::AbortHandle>,
    settled: bool,
}

impl Hold {
    fn new(pool: PgPool, tenant: Uuid, id: Uuid, amount: f64, policy: HoldPolicy) -> Self {
        let renewal = Some(spawn_renewal(pool.clone(), tenant, id, policy));
        Hold {
            pool,
            tenant,
            id,
            amount,
            policy,
            renewal,
            settled: false,
        }
    }

    /// The USD amount this hold reserved: the call's worst case, and what a call whose cost is
    /// unknown is charged.
    pub fn amount(&self) -> f64 {
        self.amount
    }

    /// The hold's reservation id (for ledger attribution).
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Run the metered provider call and settle the hold with its outcome — commit `cost` of a
    /// success, release on a failure. The call and its settle run on a task of their own, so once
    /// the call has started, cancelling the caller (the client went away) neither drops the call
    /// nor skips its commit: what the provider served is charged. Returns the call's outcome as
    /// soon as it is known; the commit carries on behind it.
    pub async fn run<T, E, F, C>(self, call: F, cost: C) -> Result<T, E>
    where
        F: std::future::Future<Output = Result<T, E>> + Send + 'static,
        C: FnOnce(&T) -> f64 + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let out = call.await;
            let spent = out.as_ref().ok().map(cost);
            let _ = tx.send(out);
            match spent {
                Some(actual) => {
                    let _ = self.commit(actual).await;
                }
                None => self.release().await,
            }
        });
        match rx.await {
            Ok(out) => out,
            // The task ended without an outcome: the call panicked (the hold was released on drop).
            Err(_) => panic!("budgets: the metered call panicked"),
        }
    }

    /// Commit the hold and record the actual spend on the node path (releases the surplus).
    /// Transient database failures are retried for the policy's window; `budget_commit` acts at
    /// most once per hold, so a retry after an attempt whose reply was lost never charges twice.
    /// A commit still failing when the window ends returns the error but is not dropped: it keeps
    /// being retried on its own task, with the hold renewed meanwhile, until it lands.
    pub async fn commit(mut self, actual: f64) -> Result<(), sqlx::Error> {
        self.settled = true;
        let (pool, tenant, id) = (self.pool.clone(), self.tenant, self.id);
        let renewal = self.renewal.take();
        let res = commit_or_park(
            self.policy.commit_retry,
            self.policy.renew_every(),
            move || {
                let pool = pool.clone();
                async move { commit(&pool, tenant, id, actual).await }
            },
            move || stop_renewal(renewal),
        )
        .await;
        if let Err(e) = &res {
            tracing::error!(hold = %id, "budgets: commit not recorded yet, still retrying: {e}");
        }
        res
    }

    /// Release the hold without spending — frees the reserved headroom.
    pub async fn release(mut self) {
        self.settled = true;
        let (pool, tenant, id) = (self.pool.clone(), self.tenant, self.id);
        let (retry, renewal) = (self.policy.commit_retry, self.renewal.take());
        if let Err(e) = settle(async move {
            let res = retry_for(retry, || release(&pool, tenant, id)).await;
            stop_renewal(renewal);
            res
        })
        .await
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
        let renewal = self.renewal.take();
        // Dropped unsettled: release on a task of its own. With no runtime left (shutdown) the
        // hold is not renewed any more and lapses at its expiry instead.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            stop_renewal(renewal);
            return;
        };
        let (pool, tenant, id, retry) = (
            self.pool.clone(),
            self.tenant,
            self.id,
            self.policy.commit_retry,
        );
        rt.spawn(async move {
            if let Err(e) = retry_for(retry, || release(&pool, tenant, id)).await {
                tracing::warn!(hold = %id, "budgets: release of an unsettled hold failed (it lapses at its expiry): {e}");
            }
            stop_renewal(renewal);
        });
    }
}

/// Renew a live hold on the policy's ttl — at once (so the configured ttl replaces the reserve's
/// fallback), then every [`HoldPolicy::renew_every`] — until it is no longer active or the task is
/// stopped when the hold settles.
fn spawn_renewal(
    pool: PgPool,
    tenant: Uuid,
    id: Uuid,
    policy: HoldPolicy,
) -> tokio::task::AbortHandle {
    let ttl = i32::try_from(policy.ttl.as_secs().max(1)).unwrap_or(i32::MAX);
    tokio::spawn(async move {
        loop {
            match extend(&pool, tenant, id, ttl).await {
                Ok(true) => {}
                // settled or expired: nothing left to keep alive.
                Ok(false) => return,
                Err(e) => tracing::warn!(hold = %id, "budgets: hold renewal failed, retrying: {e}"),
            }
            tokio::time::sleep(policy.renew_every()).await;
        }
    })
    .abort_handle()
}

fn stop_renewal(renewal: Option<tokio::task::AbortHandle>) {
    if let Some(r) = renewal {
        r.abort();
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

/// Hard reserve `amount` against `node`'s ancestor path under the process's [`HoldPolicy`]. Maps
/// the DB `check_violation` (over a hard cap) → [`BudgetError::Exceeded`].
pub async fn reserve(
    pool: &PgPool,
    tenant: Uuid,
    node: Uuid,
    amount: f64,
    idem: Option<&str>,
) -> Result<Hold, BudgetError> {
    reserve_with(pool, tenant, node, amount, idem, policy()).await
}

/// [`reserve`] under an explicit hold policy.
pub async fn reserve_with(
    pool: &PgPool,
    tenant: Uuid,
    node: Uuid,
    amount: f64,
    idem: Option<&str>,
    policy: HoldPolicy,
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
        Ok(id) => Ok(Hold::new(pool.clone(), tenant, id, amount, policy)),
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

/// The backoff after the `n`th failed attempt (1-based): doubling from `first_backoff`, capped at
/// `max_backoff`, with up to a quarter of it added at random so many retrying holds spread out.
fn backoff(policy: &RetryPolicy, n: u32) -> Duration {
    let base = policy
        .first_backoff
        .saturating_mul(2u32.saturating_pow(n.saturating_sub(1)))
        .min(policy.max_backoff);
    let quarter = base.as_micros() as u64 / 4;
    let jitter = if quarter == 0 {
        0
    } else {
        (Uuid::new_v4().as_u128() % u128::from(quarter)) as u64
    };
    base + Duration::from_micros(jitter)
}

/// Run a settle, trying again while it fails transiently and the policy's window has not ended.
async fn retry_for<F, Fut>(policy: RetryPolicy, mut op: F) -> Result<(), sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), sqlx::Error>>,
{
    let started = tokio::time::Instant::now();
    let mut failures = 0;
    loop {
        match op().await {
            Err(e) if is_transient(&e) && started.elapsed() < policy.window => {
                failures += 1;
                tracing::warn!("budgets: settle attempt {failures} failed, retrying: {e}");
                let left = policy.window.saturating_sub(started.elapsed());
                tokio::time::sleep(backoff(&policy, failures).min(left)).await;
            }
            r => return r,
        }
    }
}

/// Commit on a task of its own: retry it through transient failures for the policy's window and
/// return how that went. A commit still failing transiently when the window ends is parked rather
/// than dropped — the task keeps trying it every `park_every` until it lands or fails for good —
/// and `done` runs once the commit is settled either way.
async fn commit_or_park<F, Fut>(
    policy: RetryPolicy,
    park_every: Duration,
    mut op: F,
    done: impl FnOnce() + Send + 'static,
) -> Result<(), sqlx::Error>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), sqlx::Error>> + Send,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let first = retry_for(policy, &mut op).await;
        let parked = matches!(&first, Err(e) if is_transient(e));
        let _ = tx.send(first);
        if parked {
            let mut tries = 0u32;
            loop {
                tokio::time::sleep(park_every).await;
                tries += 1;
                match op().await {
                    Ok(()) => {
                        tracing::info!("budgets: a parked commit landed after {tries} more tries");
                        break;
                    }
                    Err(e) if is_transient(&e) => {
                        if tries.is_multiple_of(10) {
                            tracing::warn!(
                                "budgets: a parked commit still fails ({tries} tries): {e}"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!("budgets: a parked commit failed for good: {e}");
                        break;
                    }
                }
            }
        }
        done();
    });
    rx.await
        .unwrap_or_else(|e| Err(sqlx::Error::Protocol(format!("budget commit task: {e}"))))
}

/// Renew a live hold: `expires_at = now() + ttl`. False when the hold is no longer active.
async fn extend(
    pool: &PgPool,
    tenant: Uuid,
    hold: Uuid,
    ttl_secs: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select public.budget_extend_hold($1, $2, $3)")
        .bind(tenant)
        .bind(hold)
        .bind(ttl_secs)
        .fetch_one(pool)
        .await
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

    /// A quick policy for tests: retry for `window`, backing off 5ms doubling to 20ms.
    fn quick(window: Duration) -> RetryPolicy {
        RetryPolicy {
            window,
            first_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(20),
        }
    }

    #[tokio::test]
    async fn a_settle_is_retried_through_transient_failures_for_the_whole_window() {
        let calls = AtomicU32::new(0);
        let res = retry_for(quick(Duration::from_secs(5)), || async {
            if calls.fetch_add(1, Ordering::SeqCst) < 8 {
                Err(io_error())
            } else {
                Ok(())
            }
        })
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 9);
    }

    #[tokio::test]
    async fn a_settle_is_not_retried_on_a_permanent_error_and_gives_up_when_the_window_ends() {
        let calls = AtomicU32::new(0);
        let res = retry_for(quick(Duration::from_secs(5)), || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(sqlx::Error::RowNotFound)
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let window = Duration::from_millis(150);
        let started = std::time::Instant::now();
        let res = retry_for(quick(window), || async { Err(io_error()) }).await;
        let took = started.elapsed();
        assert!(res.is_err());
        assert!(took >= window, "gave up after {took:?}, before the window");
        assert!(
            took < window + Duration::from_millis(500),
            "kept going {took:?}"
        );
    }

    #[tokio::test]
    async fn a_commit_still_failing_after_the_window_keeps_being_retried_until_it_lands() {
        let calls = std::sync::Arc::new(AtomicU32::new(0));
        let landed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (c, l) = (calls.clone(), landed.clone());
        let res = commit_or_park(
            quick(Duration::from_millis(50)),
            Duration::from_millis(20),
            move || {
                let c = c.clone();
                async move {
                    if c.fetch_add(1, Ordering::SeqCst) < 15 {
                        Err(io_error())
                    } else {
                        Ok(())
                    }
                }
            },
            move || l.store(true, Ordering::SeqCst),
        )
        .await;
        assert!(res.is_err(), "the caller hears the commit is not in yet");
        for _ in 0..100 {
            if landed.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            landed.load(Ordering::SeqCst),
            "the commit was given up on (tried {} times)",
            calls.load(Ordering::SeqCst)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 16);
    }

    #[test]
    fn the_hold_policy_is_operator_config_with_fallbacks() {
        let p = HoldPolicy::from_lookup(|k| match k {
            "TORII_BUDGET_HOLD_TTL_SECS" => Some("90".into()),
            "TORII_BUDGET_COMMIT_RETRY_SECS" => Some("600".into()),
            _ => None,
        });
        assert_eq!(p.ttl, Duration::from_secs(90));
        assert_eq!(p.commit_retry.window, Duration::from_secs(600));

        // unset, unparsable or zero values fall back to the defaults.
        let d = HoldPolicy::from_lookup(|k| match k {
            "TORII_BUDGET_HOLD_TTL_SECS" => Some("0".into()),
            "TORII_BUDGET_COMMIT_RETRY_SECS" => Some("soon".into()),
            _ => None,
        });
        assert_eq!(d, HoldPolicy::from_lookup(|_| None));
        assert_eq!(d.ttl, Duration::from_secs(300));
        assert!(
            d.commit_retry.window >= Duration::from_secs(60),
            "the default commit window rides out a database restart"
        );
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

    async fn expires_in(pool: &PgPool, tenant: Uuid, hold: Uuid) -> f64 {
        sqlx::query_scalar(
            "select extract(epoch from expires_at - now())::float8 from public.budget_holds \
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(hold)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_live_hold_is_renewed_on_its_ttl_and_outlives_it() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 1.0).await;
        let policy = HoldPolicy {
            ttl: Duration::from_secs(3),
            ..HoldPolicy::default()
        };
        let hold = reserve_with(&pool, t, node, 0.9, None, policy)
            .await
            .expect("reserve");
        let id = hold.id;

        // the configured ttl applies, not the database's fallback.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let left = expires_in(&pool, t, id).await;
        assert!(left <= 3.0, "hold expires in {left}s, not on its 3s ttl");

        // well past its ttl, the call is still running: the hold is renewed, so neither the sweep
        // nor another reserve frees its headroom.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _ = expire_lapsed_holds(&pool).await.expect("sweep");
        assert_eq!(hold_status(&pool, t, id).await, "active");
        assert!(
            matches!(
                reserve(&pool, t, node, 0.9, None).await,
                Err(BudgetError::Exceeded)
            ),
            "a reserve took the headroom of a live hold"
        );
        assert_eq!(amounts(&pool, t, node).await, (0.9, 0.0));

        hold.release().await;
        assert_eq!(hold_status(&pool, t, id).await, "released");
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_metered_call_is_charged_even_when_its_caller_goes_away() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 10.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;

        // the provider call is under way when the request is dropped.
        let call = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok::<f64, ()>(0.25)
        };
        let _ = tokio::time::timeout(Duration::from_millis(50), hold.run(call, |c| *c)).await;

        await_status(&pool, t, id, "committed").await;
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.25));
    }

    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_metered_call_that_fails_releases_its_hold() {
        let pool = pool().await;
        let (t, node) = tenant_with_node(&pool, 10.0).await;
        let hold = reserve(&pool, t, node, 1.5, None).await.expect("reserve");
        let id = hold.id;
        let out = hold
            .run(async { Err::<f64, &str>("upstream") }, |c| *c)
            .await;
        assert_eq!(out, Err("upstream"));
        await_status(&pool, t, id, "released").await;
        assert_eq!(amounts(&pool, t, node).await, (0.0, 0.0));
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
