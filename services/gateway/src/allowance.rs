//! What a self-serve org starts with (DECISIONS §12 (c)).
//!
//! `POST /rpc/orgs/create` seeds the new org with two amounts, both operator settings that
//! default to $0:
//!
//! - its root budget's **finite** hard cap ([`NEW_ORG_ROOT_CAP_VAR`]), never an uncapped one. This
//!   is the org's own budget: its owner raises it in Budgets to the spend they intend.
//! - its **platform allowance** ([`TRIAL_ALLOWANCE_VAR`], `governance.platform_allowances`): what
//!   it may spend on the operator's provider keys. Only the operator changes it.
//!
//! A call that may be served on an operator key reserves its worst-case estimate against the
//! allowance first ([`Hold::reserve`]); when the allowance cannot cover it, those routers are
//! excluded from the call. After the call the [`Hold`] is settled with what the operator key
//! actually served; a call abandoned before then (the client went away) settles on drop.

use std::fmt;

use sqlx::PgPool;
use uuid::Uuid;

/// Operator setting: the hard cap, in USD, on a new self-serve org's root budget. Unset: 0.
pub const NEW_ORG_ROOT_CAP_VAR: &str = "TORII_NEW_ORG_ROOT_CAP_USD";

/// Operator setting: the platform allowance, in USD, a new self-serve org may spend on the
/// operator's provider keys — the trial amount. Unset: 0.
pub const TRIAL_ALLOWANCE_VAR: &str = "TORII_TRIAL_ALLOWANCE_USD";

/// The budget a new self-serve org is created with.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NewOrgDefaults {
    /// The hard cap on the org's root budget node, in USD. Always finite and non-negative.
    pub root_cap_usd: f64,
    /// The org's platform allowance, in USD. Always finite and non-negative.
    pub platform_allowance_usd: f64,
}

impl NewOrgDefaults {
    /// Read the settings from the process environment (see [`NewOrgDefaults::read`]).
    pub fn from_env() -> Self {
        Self::read(
            std::env::var(NEW_ORG_ROOT_CAP_VAR).ok().as_deref(),
            std::env::var(TRIAL_ALLOWANCE_VAR).ok().as_deref(),
        )
    }

    /// The settings from their raw values. Absent or blank is $0. A value that is not a finite,
    /// non-negative number is logged and read as $0, rather than start an org on an amount the
    /// operator did not mean.
    fn read(root_cap: Option<&str>, trial_allowance: Option<&str>) -> Self {
        Self {
            root_cap_usd: parse_usd(NEW_ORG_ROOT_CAP_VAR, root_cap).unwrap_or_else(|e| {
                tracing::error!("{e}; new orgs start with a $0 root budget");
                0.0
            }),
            platform_allowance_usd: parse_usd(TRIAL_ALLOWANCE_VAR, trial_allowance).unwrap_or_else(
                |e| {
                    tracing::error!("{e}; new orgs start with a $0 platform allowance");
                    0.0
                },
            ),
        }
    }
}

impl fmt::Display for NewOrgDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "new orgs: root budget ${}, platform allowance ${}",
            self.root_cap_usd, self.platform_allowance_usd
        )
    }
}

/// A finite, non-negative USD amount from an operator setting; absent or blank is 0.
fn parse_usd(var: &str, raw: Option<&str>) -> Result<f64, String> {
    let raw = raw.unwrap_or_default().trim();
    if raw.is_empty() {
        return Ok(0.0);
    }
    match raw.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(format!(
            "{var}={raw:?} is not a finite, non-negative USD amount"
        )),
    }
}

/// Reserve `amount` of `tenant`'s platform allowance for one call that may be served on an
/// operator key. One conditional UPDATE, so concurrent calls cannot reserve past the allowance.
/// `false` when the remaining allowance does not cover it — or the tenant has no allowance row,
/// which reads as $0.
pub async fn reserve(pool: &PgPool, tenant: Uuid, amount: f64) -> Result<bool, sqlx::Error> {
    let reserved = sqlx::query(
        "update governance.platform_allowances \
            set reserved_amount = reserved_amount + $2::numeric \
          where tenant_id = $1 and amount - spent_amount - reserved_amount >= $2::numeric",
    )
    .bind(tenant)
    .bind(amount)
    .execute(pool)
    .await?;
    Ok(reserved.rows_affected() == 1)
}

/// One call's reservation against a tenant's platform allowance, settled exactly once: by
/// [`Hold::settle`], or — when the call is abandoned first (its future dropped, as when the
/// client disconnects mid-call) — on drop, charged the whole hold, since the provider may
/// already have served it.
pub struct Hold {
    pool: PgPool,
    tenant: Uuid,
    amount: f64,
    settled: bool,
}

impl Hold {
    /// [`reserve`] `amount` of `tenant`'s allowance; `None` when the allowance cannot cover it.
    pub async fn reserve(
        pool: &PgPool,
        tenant: Uuid,
        amount: f64,
    ) -> Result<Option<Self>, sqlx::Error> {
        Ok(reserve(pool, tenant, amount).await?.then(|| Self {
            pool: pool.clone(),
            tenant,
            amount,
            settled: false,
        }))
    }

    /// The amount reserved.
    pub fn amount(&self) -> f64 {
        self.amount
    }

    /// Release the hold and record `spent`. The write runs in its own task, so it completes
    /// even if the caller is dropped while waiting for it.
    pub async fn settle(mut self, spent: f64) -> Result<(), sqlx::Error> {
        self.settled = true;
        let (pool, tenant, amount) = (self.pool.clone(), self.tenant, self.amount);
        match tokio::spawn(async move { settle(&pool, tenant, amount, spent).await }).await {
            Ok(result) => result,
            Err(e) => {
                tracing::error!(?e, "allowance: settle task failed");
                Ok(())
            }
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let (pool, tenant, amount) = (self.pool.clone(), self.tenant, self.amount);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(e) = settle(&pool, tenant, amount, amount).await {
                        tracing::error!(?e, %tenant, "allowance: abandoned hold not settled");
                    }
                });
            }
            Err(_) => {
                tracing::error!(%tenant, amount, "allowance: abandoned hold outside a runtime")
            }
        }
    }
}

/// Settle a [`reserve`]d hold: release `reserved` and record `spent`, the cost the operator's key
/// actually served (0 when the call was served on the tenant's own credential, a keyless
/// router, or failed).
async fn settle(pool: &PgPool, tenant: Uuid, reserved: f64, spent: f64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update governance.platform_allowances \
            set reserved_amount = greatest(reserved_amount - $2::numeric, 0), \
                spent_amount = spent_amount + $3::numeric \
          where tenant_id = $1",
    )
    .bind(tenant)
    .bind(reserved)
    .bind(spent)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_org_root_cap_is_zero_unless_the_operator_sets_one() {
        assert_eq!(NewOrgDefaults::read(None, None).root_cap_usd, 0.0);
        assert_eq!(NewOrgDefaults::read(Some("  "), None).root_cap_usd, 0.0);
        assert_eq!(NewOrgDefaults::read(Some("25"), None).root_cap_usd, 25.0);
        assert_eq!(NewOrgDefaults::read(Some(" 2.5 "), None).root_cap_usd, 2.5);
    }

    #[test]
    fn a_new_org_platform_allowance_is_zero_unless_the_operator_sets_a_trial_amount() {
        let d = NewOrgDefaults::read(None, None);
        assert_eq!(d.platform_allowance_usd, 0.0);
        let d = NewOrgDefaults::read(None, Some("5"));
        assert_eq!(d.platform_allowance_usd, 5.0);
        assert_eq!(d.root_cap_usd, 0.0);
    }

    #[test]
    fn an_unreadable_amount_is_refused_and_read_as_zero() {
        for raw in ["inf", "-1", "NaN", "ten", "1e999"] {
            assert!(
                parse_usd("X", Some(raw)).is_err(),
                "{raw:?} must be refused"
            );
            let d = NewOrgDefaults::read(Some(raw), Some(raw));
            assert_eq!(d.root_cap_usd, 0.0, "{raw:?}");
            assert_eq!(d.platform_allowance_usd, 0.0, "{raw:?}");
        }
    }
}
