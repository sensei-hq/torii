//! torii#47 (AG-10): who may answer a gate — the torii side of the gateway engine's
//! `Principal`/`Authorizer` vocabulary.
//!
//! The engine is opaque about identities: a [`Principal`] is an id plus an optional
//! role, and an [`Authorizer`] only says whether that principal IS a known,
//! authenticated identity. Torii resolves both against `core`: [`CoreAuthorizer`]
//! accepts a principal iff its id is a `core.profiles` or `core.service_accounts`
//! id, and [`resolve_operator_principal`] builds the CLI operator's principal
//! (`TORII_USER`, a profiles id) with its single role in the tenant, if it has
//! exactly one.

use std::fmt;

use orchestrator_core::{Authorizer, OrchestratorError, Principal};
use sqlx::PgPool;
use uuid::Uuid;

/// Why an operator principal could not be resolved.
#[derive(Debug)]
pub enum IdentityError {
    /// The supplied id is not a `core.profiles` id of a member of the tenant.
    UnknownUser(String),
    /// The identity store could not be read (fail closed, like every refusal here).
    Db(sqlx::Error),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityError::UnknownUser(who) => {
                write!(
                    f,
                    "{who:?} is not a user of this tenant (expected a core.profiles id)"
                )
            }
            IdentityError::Db(e) => write!(f, "identity lookup failed: {e}"),
        }
    }
}

impl std::error::Error for IdentityError {}

impl From<sqlx::Error> for IdentityError {
    fn from(e: sqlx::Error) -> Self {
        IdentityError::Db(e)
    }
}

/// Validates answerers against torii's identity store: a principal is known iff
/// its id is a `core.profiles` or `core.service_accounts` id. Role is NOT checked
/// here — the executor exact-matches `(id, role)` against approver lists and the
/// run's issuer; this only answers "who IS this".
pub struct CoreAuthorizer {
    pool: PgPool,
}

impl CoreAuthorizer {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl Authorizer for CoreAuthorizer {
    async fn authorize(&self, principal: &Principal) -> Result<(), OrchestratorError> {
        // The executor maps ANY authorizer error to `NotAuthorized { principal, node }`
        // before anything is journaled, so the variant here only carries the reason
        // for direct callers/logs.
        let refusal = || {
            OrchestratorError::InvalidGraph(format!(
                "principal {} is not a known torii identity",
                principal.id
            ))
        };
        let Ok(id) = Uuid::parse_str(principal.id.trim()) else {
            return Err(refusal());
        };
        let known: bool = sqlx::query_scalar(
            "select exists (select 1 from core.profiles where id = $1) \
             or exists (select 1 from core.service_accounts where id = $1)",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .map_err(|_| refusal())?;
        if known {
            Ok(())
        } else {
            Err(refusal())
        }
    }
}

/// The CLI operator's principal in `tenant`: `user` (the `TORII_USER` profiles id)
/// plus its role key there when it holds exactly one distinct role (approver lists
/// match `(id, role)` exactly, so an ambiguous multi-role user answers id-only
/// rather than guessing).
pub async fn resolve_operator_principal(
    pool: &PgPool,
    tenant: Uuid,
    user: &str,
) -> Result<Principal, IdentityError> {
    let user = user.trim();
    let Ok(id) = Uuid::parse_str(user) else {
        return Err(IdentityError::UnknownUser(user.to_string()));
    };
    let member: bool = sqlx::query_scalar(
        "select exists (select 1 from core.memberships \
         where profile_id = $2 and tenant_id = $1)",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(pool)
    .await?;
    if !member {
        return Err(IdentityError::UnknownUser(user.to_string()));
    }
    let roles: Vec<String> = sqlx::query_scalar(
        "select distinct r.key from core.profile_roles pr \
         join core.roles r on r.id = pr.role_id \
         where pr.tenant_id = $1 and pr.profile_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_all(pool)
    .await?;
    let role = if roles.len() == 1 {
        roles.into_iter().next()
    } else {
        None
    };
    Ok(Principal {
        id: user.to_string(),
        role,
    })
}
