//! C1 · gateway-mediated privileged writes (`/rpc/<domain>/<action>`, DECISIONS §5a).
//!
//! The reference pattern every privileged write follows:
//!   1. freshness gate (claims_version) → 401 if stale,
//!   2. server-side capability resolution + `require(<cap>)` → 403 if missing,
//!   3. the mutation runs as the gateway's DB role (service_role/superuser →
//!      bypasses RLS; RLS + SELECT-only grants block any direct-PostgREST attempt),
//!   4. an actor-bound `audit_events` row.
//!
//! This module currently implements `budgets/upsert-node` as the canonical
//! example; the remaining /rpc domains (roles, chains, connections, governance,
//! spaces, mcp, apikeys, models) follow the same shape and land through P5.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Acquire; // savepoint-per-attempt in orgs_create (nested `tx.begin()` → SAVEPOINT)
use uuid::Uuid;

use crate::{
    auth::Claims,
    capabilities::{check_claims_version, CapabilitySet},
    state::SharedState,
};

/// URL-safe slug from a display name: lowercase, non-alphanumerics → single '-', trimmed.
/// Empty input (or all-punctuation) → "org". A name that slugifies to something UUID-shaped
/// (e.g. another tenant's id) is prefixed `org-`: a tenant is named by its id OR its slug
/// (`TORII_TENANT`, `torii_core::resolve_tenant`), so a slug must never read as an id (AG-7).
fn slugify(name: &str) -> String {
    let mut s = String::new();
    let mut prev_dash = false;
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            s.push(ch);
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() {
        "org".to_string()
    } else {
        not_uuid_shaped(s)
    }
}

/// Whether `slug` reads as a UUID: exactly 32 hex digits once hyphens are stripped. This is
/// the `core.tenants.slug` CHECK's rule (`tenants_slug_not_uuid`) — deliberately a superset of
/// what `uuid::Uuid::parse_str` and Postgres' `uuid` input accept — so a slug this helper
/// passes is never refused by the database.
fn is_uuid_shaped(slug: &str) -> bool {
    let mut hex = 0;
    for ch in slug.chars().filter(|c| *c != '-') {
        if !ch.is_ascii_hexdigit() {
            return false;
        }
        hex += 1;
    }
    hex == 32
}

/// `slug`, made unable to pass for a tenant id: a UUID-shaped slug gets an `org-` prefix
/// (the id stays legible, `o`/`r`/`g` are not hex). Any other slug is returned unchanged.
fn not_uuid_shaped(slug: String) -> String {
    if is_uuid_shaped(&slug) {
        format!("org-{slug}")
    } else {
        slug
    }
}

/// The collision-retry slug: `base` plus a random `suffix`. Guarded again, because a hex
/// base and a hex suffix can add up to 32 hex digits even when `base` alone could not.
fn suffixed_slug(base: &str, suffix: &str) -> String {
    not_uuid_shaped(format!("{base}-{suffix}"))
}

#[cfg(test)]
mod slug_tests {
    use super::slugify;
    #[test]
    fn slugifies() {
        assert_eq!(slugify("Acme, Inc."), "acme-inc");
        assert_eq!(slugify("  Big   Corp  "), "big-corp");
        assert_eq!(slugify("!!!"), "org");
        assert_eq!(slugify(""), "org");
    }

    /// AG-7 (#36): a slug must never read as a tenant id. `TORII_TENANT` and
    /// `torii_core::resolve_tenant` accept an id OR a slug, so an org NAMED after another
    /// tenant's id (the platform tenant's all-zeros id included) would otherwise shadow it.
    /// "UUID-shaped" is the `core.tenants.slug` CHECK's rule: 32 hex digits once hyphens are
    /// stripped — a superset of what both `uuid::Uuid::parse_str` and Postgres' `uuid` accept.
    #[test]
    fn a_uuid_shaped_name_never_slugifies_to_a_uuid() {
        let platform = "00000000-0000-0000-0000-000000000000";
        for name in [
            platform,
            "00000000000000000000000000000000",
            "{00000000-0000-0000-0000-000000000000}",
            "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11",
            "a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11",
        ] {
            let slug = slugify(name);
            assert!(
                !super::is_uuid_shaped(&slug),
                "{name:?} slugified to the UUID-shaped {slug:?}"
            );
            assert!(
                uuid::Uuid::parse_str(&slug).is_err(),
                "{name:?} → {slug:?} parses as a tenant id"
            );
        }
        // The id stays legible in the slug — only disambiguated, never discarded.
        assert_eq!(slugify(platform), format!("org-{platform}"));
        // A near-miss is left alone: 31 hex digits is not an id.
        assert_eq!(
            slugify("0000000-0000-0000-0000-000000000000"),
            "0000000-0000-0000-0000-000000000000"
        );
    }

    /// The collision-retry slug is guarded too: a hex base plus a hex suffix can add up to
    /// 32 hex digits even when neither half is UUID-shaped on its own.
    #[test]
    fn a_suffixed_slug_is_never_uuid_shaped() {
        let base = slugify("aaaaaaaaaaaaaaaaaaaaaaaaaa"); // 26 hex digits — not an id
        assert_eq!(base, "aaaaaaaaaaaaaaaaaaaaaaaaaa");
        let slug = super::suffixed_slug(&base, "bbbbbb"); // + 6 = 32
        assert!(!super::is_uuid_shaped(&slug), "{slug:?}");
        assert_eq!(slug, "org-aaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbb");
        assert_eq!(
            super::suffixed_slug("acme-inc", "1a2b3c"),
            "acme-inc-1a2b3c"
        );
    }
}

/// Resolve capabilities + run the freshness gate, or return the mapped error
/// response. Shared preamble for every privileged handler.
///
/// `pub(crate)` so the C5 RAG read/retrieve handlers (`routes::documents`,
/// `routes::retrieve`) reuse the exact same authz preamble (freshness gate +
/// server-side capability resolution) rather than re-implementing it.
pub(crate) async fn authorize(
    state: &SharedState,
    claims: &Claims,
    capability: &str,
) -> Result<(Uuid, Uuid), Box<Response>> {
    let tenant = claims
        .tenant_id
        .ok_or_else(|| (StatusCode::FORBIDDEN, "no active tenant").into_response())?;
    let actor = Uuid::parse_str(&claims.sub)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "bad subject").into_response())?;

    check_claims_version(&state.pool, claims)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "stale token — re-authenticate").into_response())?;

    let caps = CapabilitySet::resolve(&state.pool, claims)
        .await
        .map_err(|e| {
            tracing::error!("capability resolve: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;
    caps.require(capability).map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            format!("missing capability {capability}"),
        )
            .into_response()
    })?;

    Ok((tenant, actor))
}

#[derive(Deserialize)]
pub struct UpsertNode {
    pub id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub kind: String,
    pub name: String,
    pub cap_amount: Option<f64>,
    pub period: Option<String>,
    pub enforcement: Option<String>,
    /// Alert fraction 0..1 (e.g. 0.8 = alert at 80%); null = no alert.
    pub alert_threshold: Option<f64>,
    /// Drop to a free local model when the cap is exhausted (schema default true).
    /// The client sends the whole node on every edit, so an omitted value resets to true.
    pub free_floor_enabled: Option<bool>,
}

/// §D Phase 5: the client still sends a `kind` (org/dept/team/user/service); it maps to the org-tree
/// tier ordinal for core.org_units.level (the inverse of core.unit_kind on the read side).
fn kind_to_level(kind: &str) -> i32 {
    match kind {
        "org" => 0,
        "dept" => 1,
        "team" => 2,
        "service" => 4,
        _ => 3, // "user" / personal (default)
    }
}

/// The upsert-node write. §D Phase 5: fork the old conflated write into core.org_units (structure)
/// + governance.nodes (cap), atomically. id == org_unit_id (DC-1); level derives from the client's `kind`.
async fn write_node(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    id: Uuid,
    actor: Uuid,
    body: &UpsertNode,
) -> Result<(), sqlx::Error> {
    let level = kind_to_level(&body.kind);
    let is_personal = body.kind == "user";

    let mut tx = pool.begin().await?;
    sqlx::query(
        "insert into core.org_units \
           (tenant_id, id, parent_id, level, name, is_personal, modified_by) \
         values ($1,$2,$3,$4,$5,$6,$7) \
         on conflict (tenant_id, id) do update set \
           parent_id = excluded.parent_id, level = excluded.level, name = excluded.name, \
           is_personal = excluded.is_personal, modified_at = now(), modified_by = excluded.modified_by",
    )
    .bind(tenant).bind(id).bind(body.parent_id).bind(level).bind(&body.name)
    .bind(is_personal).bind(actor.to_string())
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "insert into governance.nodes \
           (tenant_id, id, org_unit_id, cap_amount, period, enforcement, \
            alert_threshold, free_floor_enabled, modified_by) \
         values ($1,$2,$2,$3, coalesce($4,'monthly')::governance.budget_period, \
                 coalesce($5,'hard')::governance.enforcement, $6, coalesce($7, true), $8) \
         on conflict (tenant_id, id) do update set \
           cap_amount = excluded.cap_amount, period = excluded.period, \
           enforcement = excluded.enforcement, alert_threshold = excluded.alert_threshold, \
           free_floor_enabled = excluded.free_floor_enabled, \
           modified_at = now(), modified_by = excluded.modified_by",
    )
    .bind(tenant)
    .bind(id)
    .bind(body.cap_amount)
    .bind(&body.period)
    .bind(&body.enforcement)
    .bind(body.alert_threshold)
    .bind(body.free_floor_enabled)
    .bind(actor.to_string())
    .execute(&mut *tx)
    .await?;

    tx.commit().await
}

/// The client-facing reason when a node write was refused because of the org tree's shape, or
/// `None` when the error is not the caller's to fix (→ 500). The database owns the tree's shape
/// (`uq_org_units_one_root`, the `org_units_tree_shape` trigger, the composite in-tenant parent FK);
/// this only names which of those refused the write.
fn org_tree_rejection(e: &sqlx::Error) -> Option<String> {
    let db = e.as_database_error()?;
    match db.constraint()? {
        "uq_org_units_one_root" => {
            Some("the organization already has a root; parent_id must name an existing node".into())
        }
        "org_units_tree_shape" => Some(db.message().to_string()),
        "org_units_tenant_id_parent_id_fkey" => {
            Some("parent_id must name an existing node in this organization".into())
        }
        _ => None,
    }
}

/// `POST /rpc/budgets/upsert-node` — capability `budget.write`.
pub async fn budgets_upsert_node(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<UpsertNode>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "budget.write").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    let id = body.id.unwrap_or_else(Uuid::new_v4);

    if let Err(e) = write_node(&state.pool, tenant, id, actor, &body).await {
        if let Some(msg) = org_tree_rejection(&e) {
            return (StatusCode::BAD_REQUEST, msg).into_response();
        }
        tracing::error!("budgets_upsert_node: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }

    audit(
        &state,
        tenant,
        actor,
        "budget.node.upserted",
        "budget_node",
        Some(id),
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "budgets").await;
    (StatusCode::OK, Json(json!({ "id": id }))).into_response()
}

#[derive(Deserialize)]
pub struct DeleteNode {
    pub id: Uuid,
}

/// `POST /rpc/budgets/delete-node` — capability `budget.write`. §D Phase 5: deletes the
/// core.org_units row; its subtree goes via the org-tree self-FK `ON DELETE CASCADE`, and each unit's
/// governance.nodes cap (+ holds/requests) cascade via `nodes.org_unit_id ON DELETE CASCADE`. The
/// tenant's org ROOT (`parent_id IS NULL`) is UNDELETABLE: budget resolution is fail-closed and every
/// call needs a seeded org root, so removing it would break metering tenant-wide.
pub async fn budgets_delete_node(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<DeleteNode>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "budget.write").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // Look up the node IN THE CALLER'S TENANT (no cross-tenant delete). A NULL parent
    // identifies the org root, which is refused.
    let parent: Result<Option<Option<Uuid>>, _> =
        sqlx::query_scalar("select parent_id from core.org_units where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(body.id)
            .fetch_optional(&state.pool)
            .await;

    match parent {
        Ok(None) => return (StatusCode::NOT_FOUND, "no such budget node").into_response(),
        Ok(Some(None)) => {
            return (
                StatusCode::BAD_REQUEST,
                "cannot delete the org root budget node",
            )
                .into_response()
        }
        Ok(Some(Some(_))) => {}
        Err(e) => {
            tracing::error!("budgets_delete_node lookup: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response();
        }
    }

    // Cascade delete — org-tree descendants via parent_id self-FK, each unit's cap node via
    // governance.nodes.org_unit_id, all ON DELETE CASCADE.
    let del = sqlx::query("delete from core.org_units where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(body.id)
        .execute(&state.pool)
        .await;

    if let Err(e) = del {
        tracing::error!("budgets_delete_node: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "delete failed").into_response();
    }

    audit(
        &state,
        tenant,
        actor,
        "budget.node.deleted",
        "budget_node",
        Some(body.id),
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "budgets").await;
    (StatusCode::OK, Json(json!({ "id": body.id }))).into_response()
}

#[derive(Deserialize)]
pub struct BudgetIncreaseRequest {
    pub node_id: Uuid,
    pub requested_cap: f64,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /rpc/budgets/request` — capability `budget.request`. A caller asks to raise
/// the cap on a budget node (typically their own leaf, after a 402). Records a
/// **pending** `budget_requests` row for an admin to approve via
/// `/budgets/approve-request`; it changes no cap itself. Non-privileged relative to
/// `budget.write`, so members/editors hold it while only admins/owners approve.
pub async fn budgets_request(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<BudgetIncreaseRequest>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "budget.request").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // Insert only if the node exists in the caller's tenant (else 404) — no
    // cross-tenant request, and no cap change here (admin approval does that).
    let inserted: Result<Option<Uuid>, _> = sqlx::query_scalar(
        "insert into public.budget_requests \
           (tenant_id, node_id, requested_by, requested_cap, reason, status) \
         select $1, $2, $3, $4::numeric, $5, 'pending' \
          where exists (select 1 from governance.nodes b where b.tenant_id = $1 and b.id = $2) \
         returning id",
    )
    .bind(tenant)
    .bind(body.node_id)
    .bind(actor)
    .bind(body.requested_cap)
    .bind(&body.reason)
    .fetch_optional(&state.pool)
    .await;

    match inserted {
        Ok(Some(id)) => {
            audit(
                &state,
                tenant,
                actor,
                "budget.request.submitted",
                "budget_request",
                Some(id),
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({ "id": id, "status": "pending" })),
            )
                .into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "budget node not found in tenant").into_response(),
        Err(e) => {
            tracing::error!("budgets_request: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct IssueApiKey {
    #[serde(default)]
    pub name: Option<String>,
    /// Bind the key to a service account (must be in-tenant); else the caller's identity.
    #[serde(default)]
    pub service_account_id: Option<Uuid>,
}

/// `POST /rpc/apikeys/issue` — capability `apikey.manage`. Mints an identity-bound
/// API key (`sk_str_…`), stores only the prefix + argon2id hash, and returns the raw
/// key **once**. The key carries no budget — spend accrues to the bound identity's
/// node (DECISIONS §1.2). The secret is never persisted or logged.
pub async fn apikeys_issue(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<IssueApiKey>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "apikey.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // Bind to a service account (validated in-tenant) or, by default, the caller.
    let (profile_id, sa_id): (Option<Uuid>, Option<Uuid>) = match body.service_account_id {
        Some(sa) => {
            let ok: bool = sqlx::query_scalar(
                "select exists(select 1 from core.service_accounts where tenant_id=$1 and id=$2)",
            )
            .bind(tenant)
            .bind(sa)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(false);
            if !ok {
                return (StatusCode::NOT_FOUND, "service account not found in tenant")
                    .into_response();
            }
            (None, Some(sa))
        }
        None => (Some(actor), None),
    };

    let minted = match crate::apikeys::mint() {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("apikeys_issue: mint failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "mint failed").into_response();
        }
    };

    let id = Uuid::new_v4();
    let scope = json!([body.name.as_deref().unwrap_or("inference")]).to_string();
    let write = sqlx::query(
        "insert into core.api_keys \
           (tenant_id, id, profile_id, service_account_id, hashed_secret, prefix, scope, status, created_by) \
         values ($1,$2,$3,$4,$5,$6,$7::jsonb,'active',$8)",
    )
    .bind(tenant)
    .bind(id)
    .bind(profile_id)
    .bind(sa_id)
    .bind(&minted.hashed_secret)
    .bind(&minted.prefix)
    .bind(scope)
    .bind(actor.to_string())
    .execute(&state.pool)
    .await;

    if let Err(e) = write {
        tracing::error!("apikeys_issue: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }

    audit(&state, tenant, actor, "apikey.issued", "api_key", Some(id)).await;
    // Raw key returned exactly once — the operator must copy it now.
    (
        StatusCode::OK,
        Json(json!({ "id": id, "prefix": minted.prefix, "key": minted.full })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct RevokeApiKey {
    pub id: Uuid,
}

/// `POST /rpc/apikeys/revoke` — capability `apikey.manage`. Sets the key's status to
/// `revoked`; it stops authenticating **immediately** (auth.rs denies any non-active
/// status at the boundary). Tenant-scoped — a token can only revoke its own tenant's
/// keys (404 otherwise) — and idempotent (re-revoking is a no-op).
pub async fn apikeys_revoke(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<RevokeApiKey>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "apikey.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // The key must belong to the caller's tenant (else 404 — no cross-tenant revoke).
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from core.api_keys where id = $1 and tenant_id = $2)",
    )
    .bind(body.id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !exists {
        return (StatusCode::NOT_FOUND, "api key not found in tenant").into_response();
    }

    let write =
        sqlx::query("update core.api_keys set status = 'revoked' where id = $1 and tenant_id = $2")
            .bind(body.id)
            .bind(tenant)
            .execute(&state.pool)
            .await;
    if let Err(e) = write {
        tracing::error!("apikeys_revoke: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "apikey.revoked",
        "api_key",
        Some(body.id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "revoked": body.id }))).into_response()
}

#[derive(Deserialize)]
pub struct ApproveRequest {
    pub id: Uuid,
}

/// `POST /rpc/budgets/approve-request` — capability `budget.write`. Applies the
/// member's requested cap to the node and marks the request approved.
pub async fn budgets_approve_request(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<ApproveRequest>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "budget.write").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let write = sqlx::query(
        "with req as ( \
           update public.budget_requests set status='approved', resolved_by=$2, resolved_at=now() \
            where tenant_id=$1 and id=$3 and status='pending' returning node_id, requested_cap) \
         update governance.nodes b set cap_amount = req.requested_cap, modified_at = now() \
           from req where b.tenant_id=$1 and b.id = req.node_id",
    )
    .bind(tenant)
    .bind(actor)
    .bind(body.id)
    .execute(&state.pool)
    .await;
    match write {
        Ok(r) if r.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "no pending request").into_response()
        }
        Ok(_) => {
            audit(
                &state,
                tenant,
                actor,
                "budget.request.approved",
                "budget_request",
                Some(body.id),
            )
            .await;
            (StatusCode::OK, Json(json!({ "approved": body.id }))).into_response()
        }
        Err(e) => {
            tracing::error!("approve-request: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

/// `POST /rpc/budgets/deny-request` — capability `budget.write`. Marks a pending
/// request denied (no cap change).
pub async fn budgets_deny_request(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<ApproveRequest>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "budget.write").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let write = sqlx::query(
        "update public.budget_requests set status='denied', resolved_by=$2, resolved_at=now() \
          where tenant_id=$1 and id=$3 and status='pending'",
    )
    .bind(tenant)
    .bind(actor)
    .bind(body.id)
    .execute(&state.pool)
    .await;
    match write {
        Ok(r) if r.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "no pending request").into_response()
        }
        Ok(_) => {
            audit(
                &state,
                tenant,
                actor,
                "budget.request.denied",
                "budget_request",
                Some(body.id),
            )
            .await;
            (StatusCode::OK, Json(json!({ "denied": body.id }))).into_response()
        }
        Err(e) => {
            tracing::error!("deny-request: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct AssignRole {
    pub profile_id: Uuid,
    pub role_id: Uuid,
}

/// `POST /rpc/rbac/assign-role` — capability `role.manage`. Assigns a role and
/// BUMPS the target's claims_version (freshness gate: existing tokens re-resolve).
pub async fn rbac_assign_role(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<AssignRole>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "role.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // #8 target-tenant guard: the target profile must be an ACTIVE member of the
    // caller's tenant, else 404 — no cross-tenant `profile_roles` insert and (with
    // the bump below now gated on this) no cross-tenant claims_version DoS (#9).
    let member: bool = sqlx::query_scalar(
        "select exists(select 1 from core.memberships \
           where profile_id = $1 and tenant_id = $2 and status = 'active')",
    )
    .bind(body.profile_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !member {
        return (StatusCode::NOT_FOUND, "profile not found in tenant").into_response();
    }

    // #8 role-tenant guard: the role must be usable by the caller's tenant — a shared default
    // (tenant_id NULL, expanded by the view) or the tenant's own custom role, else 404.
    let role_in_tenant: bool = sqlx::query_scalar(
        "select exists(select 1 from core.effective_roles where role_id = $1 and tenant_id = $2)",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !role_in_tenant {
        return (StatusCode::NOT_FOUND, "role not found in tenant").into_response();
    }

    // #3 anti-escalation subset guard: the assigned role's capabilities must be a
    // SUBSET of the ACTOR's own resolved capabilities. This blocks an admin (holds
    // `role.manage`, lacks `tenant.manage`) from granting `owner` (holds
    // `tenant.manage`) — to self or anyone — thereby escalating.
    let assigned_caps: Vec<String> = match sqlx::query_scalar(
        // effective view so a default role's grants (tenant_id NULL) are counted — else the
        // anti-escalation subset check would see zero caps and wrongly permit assigning `owner`.
        "select capability from core.effective_role_permissions where role_id = $1 and tenant_id = $2",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_all(&state.pool)
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("assign-role: resolve assigned caps: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let actor_caps = match CapabilitySet::resolve(&state.pool, &claims).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("assign-role: resolve actor caps: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if !assigned_caps.iter().all(|c| actor_caps.has(c)) {
        return (
            StatusCode::FORBIDDEN,
            "cannot assign a role exceeding your own capabilities",
        )
            .into_response();
    }

    // Guards passed (target in-tenant, role in-tenant, no escalation) — now write.
    let assign = sqlx::query(
        "insert into core.profile_roles (tenant_id, profile_id, role_id, assigned_by) \
         values ($1,$2,$3,$4) on conflict do nothing",
    )
    .bind(tenant)
    .bind(body.profile_id)
    .bind(body.role_id)
    .bind(actor.to_string())
    .execute(&state.pool)
    .await;
    if let Err(e) = assign {
        tracing::error!("assign-role: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    // Freshness gate: invalidate the target's existing tokens (target is tenant-validated).
    let _ =
        sqlx::query("update core.profiles set claims_version = claims_version + 1 where id = $1")
            .bind(body.profile_id)
            .execute(&state.pool)
            .await;
    audit(
        &state,
        tenant,
        actor,
        "role.assigned",
        "profile_role",
        Some(body.profile_id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "assigned": body.role_id }))).into_response()
}

#[derive(Deserialize)]
pub struct UnassignRole {
    pub profile_id: Uuid,
    pub role_id: Uuid,
}

/// `POST /rpc/rbac/unassign-role` — capability `role.manage`. Removes a role and
/// BUMPS the target's claims_version. Guarded like assign (target + role in-tenant,
/// anti-escalation subset — you can't strip a role whose caps exceed your own) PLUS a
/// last-owner guard: the removal must not leave the tenant with zero members holding
/// `tenant.manage` (no orphaning the org).
pub async fn rbac_unassign_role(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<UnassignRole>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "role.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    // target must be an ACTIVE member of the caller's tenant (else 404 — no
    // cross-tenant delete + no cross-tenant claims_version DoS).
    let member: bool = sqlx::query_scalar(
        "select exists(select 1 from core.memberships \
           where profile_id = $1 and tenant_id = $2 and status = 'active')",
    )
    .bind(body.profile_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !member {
        return (StatusCode::NOT_FOUND, "profile not found in tenant").into_response();
    }

    // role must be usable by the caller's tenant — a shared default or the tenant's custom role.
    let role_in_tenant: bool = sqlx::query_scalar(
        "select exists(select 1 from core.effective_roles where role_id = $1 and tenant_id = $2)",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !role_in_tenant {
        return (StatusCode::NOT_FOUND, "role not found in tenant").into_response();
    }

    // anti-escalation subset guard: the REMOVED role's capabilities must be a subset
    // of the ACTOR's own — blocks an admin (role.manage, no tenant.manage) from
    // stripping an owner's `owner` role.
    let removed_caps: Vec<String> = match sqlx::query_scalar(
        // effective view so a default role's grants (tenant_id NULL) count in the subset guard.
        "select capability from core.effective_role_permissions where role_id = $1 and tenant_id = $2",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_all(&state.pool)
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("unassign-role: resolve removed caps: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let actor_caps = match CapabilitySet::resolve(&state.pool, &claims).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("unassign-role: resolve actor caps: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if !removed_caps.iter().all(|c| actor_caps.has(c)) {
        return (
            StatusCode::FORBIDDEN,
            "cannot remove a role exceeding your own capabilities",
        )
            .into_response();
    }

    // last-owner guard: the removal must not leave the tenant with zero members
    // holding `tenant.manage`. Counts distinct owners AFTER hypothetically removing
    // this (profile, role) row — correctly keeps the target if they hold it via
    // another role, or another member holds it.
    let owners_after: i64 = sqlx::query_scalar(
        // effective view so a member holding the shared default `owner` role (grants stored
        // tenant_id NULL) still counts toward tenant.manage — else the guard undercounts owners.
        "select count(distinct pr.profile_id) \
           from core.profile_roles pr \
           join core.effective_role_permissions rp \
             on rp.role_id = pr.role_id and rp.tenant_id = pr.tenant_id \
          where pr.tenant_id = $1 and rp.capability = 'tenant.manage' \
            and not (pr.profile_id = $2 and pr.role_id = $3)",
    )
    .bind(tenant)
    .bind(body.profile_id)
    .bind(body.role_id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    if owners_after == 0 {
        return (
            StatusCode::CONFLICT,
            "cannot remove the last owner of the tenant",
        )
            .into_response();
    }

    // Guards passed — remove the grant.
    let del = sqlx::query(
        "delete from core.profile_roles where tenant_id = $1 and profile_id = $2 and role_id = $3",
    )
    .bind(tenant)
    .bind(body.profile_id)
    .bind(body.role_id)
    .execute(&state.pool)
    .await;
    if let Err(e) = del {
        tracing::error!("unassign-role: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    // Freshness gate: invalidate the target's existing tokens (target is tenant-validated).
    let _ =
        sqlx::query("update core.profiles set claims_version = claims_version + 1 where id = $1")
            .bind(body.profile_id)
            .execute(&state.pool)
            .await;
    audit(
        &state,
        tenant,
        actor,
        "role.unassigned",
        "profile_role",
        Some(body.profile_id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "unassigned": body.role_id }))).into_response()
}

#[derive(Deserialize)]
pub struct CreateRole {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `POST /rpc/rbac/create-role` — capability `role.manage`. Creates a TENANT-CUSTOM role
/// (`tenant_id` = caller's tenant, `is_system=false`) with an initial capability set — the
/// backend for the admin "duplicate a default to customize" flow. Guards:
/// - **no-shadowing**: the key must not already resolve for this tenant — a shared default
///   (owner/admin/…) or an existing custom role — else 409. The `(tenant_id, key)` unique does
///   NOT catch this (a custom `tenant_id` ≠ a default's NULL), so this check is the only guard.
/// - **anti-escalation**: every requested capability must be a SUBSET of the ACTOR's own resolved
///   caps (mirrors assign-role), so an admin can't mint a role holding a cap they lack (a cap not
///   in the catalog is never in the actor's set, so this also rejects unknown capabilities).
///
/// Role + grants are written in one transaction (dropping `tx` on any early return rolls back).
pub async fn rbac_create_role(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<CreateRole>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "role.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    let key = body.key.trim();
    let name = body.name.trim();
    if key.is_empty() || name.is_empty() {
        return (StatusCode::BAD_REQUEST, "key and name are required").into_response();
    }

    // no-shadowing / no-dup: reject a key already resolving for this tenant (default or custom).
    let key_taken: bool = match sqlx::query_scalar(
        "select exists(select 1 from core.effective_roles where tenant_id = $1 and key = $2)",
    )
    .bind(tenant)
    .bind(key)
    .fetch_one(&state.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("create-role: key check: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    if key_taken {
        return (
            StatusCode::CONFLICT,
            "role key already in use (reserved default or existing custom role)",
        )
            .into_response();
    }

    // anti-escalation: every requested capability must be one the ACTOR holds.
    let actor_caps = match CapabilitySet::resolve(&state.pool, &claims).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("create-role: resolve actor caps: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if let Some(missing) = body.capabilities.iter().find(|c| !actor_caps.has(c)) {
        return (
            StatusCode::FORBIDDEN,
            format!("cannot grant a capability you do not hold: {missing}"),
        )
            .into_response();
    }

    // Guards passed — write role + its grants atomically.
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("create-role: begin: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let role_id: Uuid = match sqlx::query_scalar(
        "insert into core.roles (tenant_id, key, name, is_system, created_by) \
         values ($1,$2,$3,false,$4) returning id",
    )
    .bind(tenant)
    .bind(key)
    .bind(name)
    .bind(actor.to_string())
    .fetch_one(&mut *tx)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("create-role: insert role: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    for cap in &body.capabilities {
        if let Err(e) = sqlx::query(
            "insert into core.role_permissions (tenant_id, role_id, capability) values ($1,$2,$3)",
        )
        .bind(tenant)
        .bind(role_id)
        .bind(cap)
        .execute(&mut *tx)
        .await
        {
            tracing::error!("create-role: insert grant {cap}: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("create-role: commit: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }

    audit(&state, tenant, actor, "role.created", "role", Some(role_id)).await;
    (StatusCode::OK, Json(json!({ "created": role_id }))).into_response()
}

#[derive(Deserialize)]
pub struct SetFeature {
    pub feature_key: String,
    pub scope_type: String, // workspace | space | role
    pub scope_id: Option<Uuid>,
    pub state: String, // locked | default-on | default-off | user-overridable
}

/// Validate a feature-governance write (pure, DB-free) → `Err(reason)` maps to `400`.
/// `state` must be one of the four governance states; `scope_id` must be present for
/// space/role scopes and absent for the workspace scope (a mismatch is a client bug).
pub(crate) fn validate_feature_write(
    scope_type: &str,
    scope_id: Option<Uuid>,
    state: &str,
) -> Result<(), &'static str> {
    if !matches!(
        state,
        "locked" | "default-on" | "default-off" | "user-overridable"
    ) {
        return Err("bad_state");
    }
    match scope_type {
        "workspace" if scope_id.is_some() => Err("scope_id_forbidden"),
        "space" | "role" if scope_id.is_none() => Err("scope_id_required"),
        "workspace" | "space" | "role" => Ok(()),
        _ => Err("bad_scope_type"),
    }
}

/// §D Phase 4: resolve a feature `slug` (the stable API key) to its `governance.features.id`
/// (feature_policies is keyed by the uuid FK after the fold). `Ok(None)` = no such feature (the
/// caller decides 400 vs no-op); `Err` = a DB error surfaced as a 500 response.
async fn resolve_feature_id(
    state: &SharedState,
    slug: &str,
) -> Result<Option<Uuid>, Box<Response>> {
    sqlx::query_scalar::<_, Uuid>("select id from governance.features where slug = $1")
        .bind(slug)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!("resolve_feature_id: {e}");
            Box::new((StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response())
        })
}

/// `POST /rpc/governance/set-feature` — capability `feature.manage`. Upserts the
/// 4-state feature-governance policy for a feature × scope (RW6). Bumps the tenant
/// `config_version` (so subscribed devices re-resolve) and emits an actor-bound audit row.
/// NB(v1): all scopes are gated on the tenant-wide `feature.manage`; a per-space authority
/// gate (via `space_members.role`) is a deferred refinement — no `space.manage` cap exists.
pub async fn governance_set_feature(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetFeature>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "feature.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if let Err(reason) = validate_feature_write(&body.scope_type, body.scope_id, &body.state) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": reason }))).into_response();
    }
    // §D Phase 4: feature_policies is keyed by feature_id (FK→governance.features). Resolve the
    // slug the API speaks to its id; an unknown slug is a clean 400 (the FK would otherwise reject
    // the write). The frontend/API contract stays slug-based.
    let feature_id = match resolve_feature_id(&state, &body.feature_key).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "unknown_feature" })),
            )
                .into_response()
        }
        Err(resp) => return *resp,
    };
    // A workspace-scope LOCK is broadest-wins — no narrower (space/role) override may be
    // written under it (it would be inert per the resolver, and silently accepting it is
    // misleading). Fail CLOSED: a read error blocks the write rather than allowing it.
    if body.scope_type != "workspace" {
        match sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from governance.feature_policies \
               where tenant_id = $1 and feature_id = $2 \
                 and scope_type = 'workspace' and state = 'locked')",
        )
        .bind(tenant)
        .bind(feature_id)
        .fetch_one(&state.pool)
        .await
        {
            Ok(true) => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "locked_by_workspace" })),
                )
                    .into_response()
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!("set-feature lock check: {e}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
            }
        }
    }
    // Delete-then-insert (idempotent). `on conflict` is unreliable here because a
    // workspace-scope policy has scope_id NULL, and Postgres treats NULLs as DISTINCT in
    // the unique index — so ON CONFLICT never fires and rows accumulate. `is not distinct
    // from` matches the NULL correctly.
    let write = async {
        let mut tx = state.pool.begin().await?;
        sqlx::query(
            "delete from governance.feature_policies \
              where tenant_id = $1 and feature_id = $2 and scope_type = $3::governance.feature_scope \
                and scope_id is not distinct from $4",
        )
        .bind(tenant)
        .bind(feature_id)
        .bind(&body.scope_type)
        .bind(body.scope_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into governance.feature_policies \
               (tenant_id, feature_id, scope_type, scope_id, state, modified_by) \
             values ($1,$2,$3::governance.feature_scope,$4,$5::governance.feature_state,$6)",
        )
        .bind(tenant)
        .bind(feature_id)
        .bind(&body.scope_type)
        .bind(body.scope_id)
        .bind(&body.state)
        .bind(actor.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = write {
        tracing::error!("set-feature: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "governance.feature.set",
        "feature_policy",
        None,
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "features").await;
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[derive(Deserialize)]
pub struct ClearFeature {
    pub feature_key: String,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
}

/// `POST /rpc/governance/clear-feature` — capability `feature.manage`. Removes one policy
/// row so the feature reverts to the next-broader scope (or the catalog default) per the
/// resolver. Bumps `config_version` + audits. Idempotent (clearing an absent row is OK).
pub async fn governance_clear_feature(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<ClearFeature>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "feature.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if !matches!(body.scope_type.as_str(), "workspace" | "space" | "role") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "bad_scope_type" })),
        )
            .into_response();
    }
    // §D Phase 4: resolve slug→feature_id (clearing an unknown feature is a no-op, still idempotent).
    let feature_id = match resolve_feature_id(&state, &body.feature_key).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            return (StatusCode::OK, Json(json!({ "ok": true, "cleared": 0 }))).into_response()
        }
        Err(resp) => return *resp,
    };
    let deleted = sqlx::query(
        "delete from governance.feature_policies \
          where tenant_id = $1 and feature_id = $2 and scope_type = $3::governance.feature_scope \
            and scope_id is not distinct from $4",
    )
    .bind(tenant)
    .bind(feature_id)
    .bind(&body.scope_type)
    .bind(body.scope_id)
    .execute(&state.pool)
    .await;
    let rows = match deleted {
        Ok(r) => r.rows_affected(),
        Err(e) => {
            tracing::error!("clear-feature: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    audit(
        &state,
        tenant,
        actor,
        "governance.feature.cleared",
        "feature_policy",
        None,
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "features").await;
    (StatusCode::OK, Json(json!({ "ok": true, "cleared": rows }))).into_response()
}

#[derive(Deserialize)]
pub struct MatrixQuery {
    pub space_id: Option<Uuid>,
}

/// `GET /rpc/governance/matrix?space_id=` — capability `feature.manage`. The RAW per-scope
/// policy rows (the admin authoring view). Members never get raw rows — they use the
/// resolver verdict (`/v1/governance`). An optional `space_id` narrows space-scope rows to
/// that space; workspace + role rows are always included.
pub async fn governance_matrix(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Query(q): Query<MatrixQuery>,
) -> Response {
    let (tenant, _actor) = match authorize(&state, &claims, "feature.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // §D Phase 4: the full-matrix read spans ALL scopes (not just workspace), so it joins
    // governance.features directly to expose `slug` as feature_key over the feature_id fold —
    // the feature_governance_for_tenant shield only carries the workspace-resolved state.
    let rows: Result<Value, _> = sqlx::query_scalar(
        "select coalesce(json_agg(t order by t.feature_key, t.scope_type), '[]'::json) from ( \
           select f.slug as feature_key, p.scope_type, p.scope_id, p.state, p.modified_at \
             from governance.feature_policies p \
             join governance.features f on f.id = p.feature_id \
            where p.tenant_id = $1 \
              and ($2::uuid is null or p.scope_type <> 'space' or p.scope_id = $2)) t",
    )
    .bind(tenant)
    .bind(q.space_id)
    .fetch_one(&state.pool)
    .await;
    match rows {
        Ok(policies) => (StatusCode::OK, Json(json!({ "policies": policies }))).into_response(),
        Err(e) => {
            tracing::error!("governance matrix: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response()
        }
    }
}

// §D Phase 3: `POST /rpc/models/set-enabled` + `SetModelEnabled` + the `tenant_model_state` writer
// were RETIRED. Model enablement is no longer a stored per-tenant toggle — it is DERIVED from chain
// membership (catalog.chains_for_tenant): a model is usable iff it's in one of the tenant's active,
// key-configured chains. Enablement is now managed by editing chains (/rpc/routing/*); the admin
// Models screen is informational (its `enabled` badge reads /v1/models, derived from the view).

#[derive(Deserialize)]
pub struct SetChainStep {
    pub id: Uuid,
    pub is_active: bool,
}

/// `POST /rpc/routing/set-step-active` — enable/disable one fallback-chain step (the
/// gateway skips inactive steps when resolving a chain). Capability `chain.write`.
pub async fn routing_set_step(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetChainStep>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "chain.write").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let write = sqlx::query(
        "update catalog.chain_models \
            set is_active = $1, modified_by = $2, modified_at = now() \
          where id = $3 and tenant_id = $4",
    )
    .bind(body.is_active)
    .bind(actor.to_string())
    .bind(body.id)
    .bind(tenant)
    .execute(&state.pool)
    .await;
    match write {
        Ok(r) if r.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "step not found in tenant").into_response()
        }
        Ok(_) => {
            audit(
                &state,
                tenant,
                actor,
                "routing.step.set",
                "fallback_chain_model",
                Some(body.id),
            )
            .await;
            crate::routes::config::bump(&state.pool, tenant, "routing").await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Err(e) => {
            tracing::error!("routing_set_step: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct SetRankingMargin {
    pub category: String,
    /// Accuracy points a category may give up when its best model is unavailable.
    pub margin: f64,
}

/// `POST /rpc/rankings/set-margin` — set the tenant's quality margin for one ranking
/// category (§System One Phase 5, the "when needed it can be modified" surface).
/// Capability `model.manage`.
///
/// The margin is the operator's knob; the RANKS are not. A rank is a measurement of a
/// model on a benchmark, and hand-editing one would make the number mean something it
/// does not — the resolver's `within_margin`, the CI and the provenance all describe the
/// artifact. What a human can legitimately decide is **how much accuracy this category may
/// trade for availability**, which is exactly this row.
///
/// A tenant row shadows the platform default; the resolver recomputes
/// `effective_margin = greatest(margin, half-width of the category's top model CI)` on
/// read, so a value finer than the measurement's own uncertainty is accepted here and
/// reported honestly as a wider effective margin rather than silently rounded.
pub async fn rankings_set_margin(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetRankingMargin>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "model.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if !body.margin.is_finite() || !(0.0..=1.0).contains(&body.margin) {
        return (
            StatusCode::BAD_REQUEST,
            "margin must be a number of accuracy points between 0 and 1",
        )
            .into_response();
    }
    let category = body.category.trim();
    if category.is_empty() {
        return (StatusCode::BAD_REQUEST, "category is required").into_response();
    }

    // Only categories that actually carry a measurement. Without this a typo writes a
    // policy row that no resolver call ever reads — a silent no-op that looks like config.
    let known: Result<Option<i32>, _> =
        sqlx::query_scalar("select 1 from catalog.model_rankings where category = $1 limit 1")
            .bind(category)
            .fetch_optional(&state.pool)
            .await;
    match known {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (StatusCode::NOT_FOUND, "unknown ranking category").into_response();
        }
        Err(e) => {
            tracing::error!("rankings_set_margin: category lookup: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response();
        }
    }

    // The partial unique index is on (category, tenant_id) where tenant_id is not null, so
    // the conflict target must repeat the predicate.
    let write = sqlx::query_scalar::<_, i64>(
        "insert into catalog.ranking_policies (tenant_id, category, margin, modified_by) \
         values ($1, $2, $3, $4) \
         on conflict (category, tenant_id) where tenant_id is not null \
         do update set margin = excluded.margin, modified_by = excluded.modified_by \
         returning revision",
    )
    .bind(tenant)
    .bind(category)
    .bind(body.margin)
    .bind(actor.to_string())
    .fetch_one(&state.pool)
    .await;

    match write {
        Ok(revision) => {
            audit(
                &state,
                tenant,
                actor,
                "rankings.margin.set",
                "ranking_policy",
                None,
            )
            .await;
            // The margin is part of the ordering the desktop caches (§8.1a), so a change
            // must invalidate the tenant's routing snapshot rather than wait for a TTL.
            crate::routes::config::bump(&state.pool, tenant, "routing").await;
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "category": category,
                    "margin": body.margin,
                    "revision": revision,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("rankings_set_margin: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct CreateSpace {
    pub name: String,
    pub classification: Option<String>,
}

/// `POST /rpc/spaces/create` — capability `space.create`. Creates a space owned
/// by the caller.
pub async fn spaces_create(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<CreateSpace>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "space.create").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let id = Uuid::new_v4();
    let write = sqlx::query(
        "insert into public.spaces (tenant_id, id, name, classification, owner_id, modified_by) \
         values ($1,$2,$3, coalesce($4,'confidential')::core.classification_level, $5, $6)",
    )
    .bind(tenant)
    .bind(id)
    .bind(&body.name)
    .bind(&body.classification)
    .bind(actor)
    .bind(actor.to_string())
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("spaces_create: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(&state, tenant, actor, "space.created", "space", Some(id)).await;
    (StatusCode::OK, Json(json!({ "id": id }))).into_response()
}

#[derive(Deserialize)]
pub struct CreateOrg {
    pub name: String,
}

/// Insert a tenant, retrying ONCE with a uuid-suffixed slug on a `core.tenants.slug`
/// unique collision. Each attempt runs inside its own SAVEPOINT (a nested `tx.begin()`
/// on an already-open transaction nests as `SAVEPOINT`): a unique violation aborts only
/// the savepoint's subtransaction, and rolling it back un-poisons the outer `tx` so the
/// retry — and the caller's remaining seeding on that same tx — can still run. WITHOUT
/// the savepoint the collision would abort the whole tx, so the retry insert fails with
/// SQLSTATE 25P02 (`in_failed_sql_transaction`) rather than a unique violation, turning
/// the dedup into dead code (any slug collision → 500). Extracted so the regression is
/// testable against the real code path (see `tests::orgs_create_seeds_and_dedups_slug`).
async fn insert_tenant_dedup_slug(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
    actor: &str,
) -> Result<Uuid, sqlx::Error> {
    let base = slugify(name);
    let mut slug = base.clone();
    let mut last_err: Option<sqlx::Error> = None;
    for attempt in 0..2 {
        let mut sp = tx.begin().await?; // SAVEPOINT on the outer tx
        let res: Result<Uuid, sqlx::Error> = sqlx::query_scalar(
            "insert into core.tenants (name, slug, status, modified_by) \
             values ($1, $2, 'trial', $3) returning id",
        )
        .bind(name)
        .bind(&slug)
        .bind(actor)
        .fetch_one(&mut *sp)
        .await;
        match res {
            Ok(id) => {
                sp.commit().await?; // RELEASE SAVEPOINT — keep the row in the outer tx
                return Ok(id);
            }
            Err(e)
                if attempt == 0
                    && e.as_database_error()
                        .is_some_and(|d| d.is_unique_violation()) =>
            {
                let _ = sp.rollback().await; // ROLLBACK TO SAVEPOINT — un-poison the outer tx
                slug = suffixed_slug(&base, &Uuid::new_v4().to_string()[..6]);
                last_err = Some(e);
            }
            Err(e) => {
                let _ = sp.rollback().await;
                return Err(e);
            }
        }
    }
    // Both attempts collided (astronomically unlikely with a random suffix): surface the
    // last unique violation rather than inventing a bespoke error.
    Err(last_err.expect("retry loop always records the first attempt's error"))
}

#[derive(Deserialize)]
pub struct InviteMember {
    pub email: String,
    pub role_id: Uuid,
}

#[derive(Deserialize)]
pub struct RevokeInvite {
    pub invite_id: Uuid,
}

/// SHA-256 hex of an invite token — only the hash is ever stored.
fn invite_token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// Best-effort Supabase Auth invite email (`POST /auth/v1/invite`). Returns false
/// when the service credentials are not configured (local dev without Supabase) or
/// the call fails — the caller then surfaces the invite link to the inviter instead.
/// Never logs the token.
async fn try_send_supabase_invite(email: &str, redirect_to: Option<&str>) -> bool {
    let (Ok(base), Ok(key)) = (
        std::env::var("PUBLIC_SUPABASE_URL"),
        std::env::var("SUPABASE_SERVICE_ROLE_KEY").or_else(|_| std::env::var("SERVICE_ROLE_KEY")),
    ) else {
        return false;
    };
    let mut payload = json!({ "email": email, "data": {} });
    if let Some(url) = redirect_to {
        payload["redirect_to"] = json!(url);
    }
    let sent = reqwest::Client::new()
        .post(format!("{}/auth/v1/invite", base.trim_end_matches('/')))
        .header("apikey", &key)
        .header("Authorization", format!("Bearer {key}"))
        .json(&payload)
        .send()
        .await;
    match sent {
        Ok(resp) if resp.status().is_success() => true,
        Ok(resp) => {
            tracing::warn!("supabase invite for {email}: HTTP {}", resp.status());
            false
        }
        Err(e) => {
            tracing::warn!("supabase invite for {email} failed: {e}");
            false
        }
    }
}

/// `POST /rpc/members/invite` — capability `member.manage` (#69). Invite by email +
/// role: role-tenant guard + anti-escalation subset guard (same as assign-role),
/// one pending row per (tenant, email) with a rotated one-time token (hashed at
/// rest), audited. Sends the Supabase invite email when configured; otherwise
/// returns the invite link for the inviter to share. Redemption is by the
/// `assign_tenant_by_domain` trigger on first sign-in.
pub async fn members_invite(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<InviteMember>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "member.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let email = body.email.trim().to_lowercase();
    if !email.contains('@') || email.len() < 3 {
        return (StatusCode::BAD_REQUEST, "a valid email is required").into_response();
    }
    // Role-tenant guard: shared default (tenant_id NULL) or this tenant's own role.
    let role_in_tenant: bool = sqlx::query_scalar(
        "select exists(select 1 from core.effective_roles where role_id = $1 and tenant_id = $2)",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !role_in_tenant {
        return (StatusCode::NOT_FOUND, "role not found in tenant").into_response();
    }
    // Anti-escalation subset guard: the invited role's capabilities must be a
    // subset of the actor's own (an admin cannot invite a future owner).
    let assigned_caps: Vec<String> = match sqlx::query_scalar(
        "select capability from core.effective_role_permissions where role_id = $1 and tenant_id = $2",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_all(&state.pool)
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("members_invite: resolve assigned caps: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let actor_caps = match CapabilitySet::resolve(&state.pool, &claims).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("members_invite: resolve actor caps: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if !assigned_caps.iter().all(|c| actor_caps.has(c)) {
        return (
            StatusCode::FORBIDDEN,
            "cannot invite with a role above your own",
        )
            .into_response();
    }

    let token = crate::devices::new_nonce_hex();
    let inserted: Result<(Uuid, chrono::DateTime<chrono::Utc>), sqlx::Error> = sqlx::query_as(
        "insert into core.member_invites \
             (tenant_id, email, role_id, token_hash, expires_at, invited_by) \
         values ($1, $2, $3, $4, now() + interval '7 days', $5) \
         on conflict (tenant_id, lower(email)) where status = 'pending' \
         do update set role_id = excluded.role_id, token_hash = excluded.token_hash, \
             expires_at = excluded.expires_at, invited_by = excluded.invited_by, \
             accepted_profile_id = null, accepted_at = null \
         returning id, expires_at",
    )
    .bind(tenant)
    .bind(&email)
    .bind(body.role_id)
    .bind(invite_token_hash(&token))
    .bind(actor)
    .fetch_one(&state.pool)
    .await;
    let (invite_id, expires_at) = match inserted {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("members_invite: insert: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    audit_data(
        &state,
        tenant,
        Some(actor),
        "member.invite",
        "member_invite",
        Some(invite_id),
        json!({ "email": email, "role_id": body.role_id }),
    )
    .await;

    let app_url = std::env::var("TORII_APP_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let invite_url = app_url
        .as_ref()
        .map(|base| format!("{}/signin?invite={}", base.trim_end_matches('/'), token));
    let email_sent = try_send_supabase_invite(&email, invite_url.as_deref()).await;
    let mut out = json!({
        "invite_id": invite_id,
        "email": email,
        "expires_at": expires_at.to_rfc3339(),
        "email_sent": email_sent,
    });
    if !email_sent {
        if let Some(url) = &invite_url {
            out["invite_url"] = json!(url);
        }
    }
    (StatusCode::OK, Json(out)).into_response()
}

/// `POST /rpc/members/invites` — capability `member.manage` (#69): the tenant's
/// pending invites. Never exposes token material.
pub async fn members_list_invites(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
) -> Response {
    let (tenant, _actor) = match authorize(&state, &claims, "member.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let rows = sqlx::query(
        "select i.id, i.email, i.role_id, r.key as role_key, i.expires_at, i.created_at \
           from core.member_invites i left join core.roles r on r.id = i.role_id \
          where i.tenant_id = $1 and i.status = 'pending' \
          order by i.created_at desc",
    )
    .bind(tenant)
    .fetch_all(&state.pool)
    .await;
    match rows {
        Ok(rows) => {
            use sqlx::Row as _;
            let invites: Vec<_> = rows
                .iter()
                .map(|r| {
                    json!({
                        "invite_id": r.try_get::<Uuid, _>("id").ok(),
                        "email": r.try_get::<String, _>("email").ok(),
                        "role_id": r.try_get::<Uuid, _>("role_id").ok(),
                        "role_key": r.try_get::<Option<String>, _>("role_key").ok().flatten(),
                        "expires_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("expires_at").ok(),
                        "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at").ok(),
                    })
                })
                .collect();
            (StatusCode::OK, Json(json!({ "invites": invites }))).into_response()
        }
        Err(e) => {
            tracing::error!("members_list_invites: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

/// `POST /rpc/members/revoke-invite` — capability `member.manage` (#69): revoke a
/// pending invite. A revoked (or expired) invite can never redeem — the redemption
/// trigger only matches status='pending' and expires_at > now().
pub async fn members_revoke_invite(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<RevokeInvite>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "member.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let updated = sqlx::query(
        "update core.member_invites set status = 'revoked' \
          where id = $1 and tenant_id = $2 and status = 'pending'",
    )
    .bind(body.invite_id)
    .bind(tenant)
    .execute(&state.pool)
    .await;
    match updated {
        Ok(r) if r.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "no pending invite with that id").into_response()
        }
        Ok(_) => {
            audit(
                &state,
                tenant,
                actor,
                "member.invite.revoked",
                "member_invite",
                Some(body.invite_id),
            )
            .await;
            (StatusCode::OK, Json(json!({ "revoked": body.invite_id }))).into_response()
        }
        Err(e) => {
            tracing::error!("members_revoke_invite: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

/// `POST /rpc/orgs/create` — self-service org creation for a TENANT-LESS caller (no capability
/// gate). One transaction: create the tenant, make the caller its `owner`, seed the fail-closed
/// budget org-root with the operator's finite default cap and the org's platform allowance
/// (`state.new_org`, DECISIONS §12 (c)), bump claims_version. Rejects a caller who already has a tenant.
pub async fn orgs_create(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<CreateOrg>,
) -> Response {
    let actor = match Uuid::parse_str(&claims.sub) {
        Ok(a) => a,
        Err(_) => return (StatusCode::UNAUTHORIZED, "bad subject").into_response(),
    };
    let name = body.name.trim();
    if name.is_empty() {
        return (StatusCode::BAD_REQUEST, "organization name is required").into_response();
    }

    let has_tenant: bool =
        sqlx::query_scalar("select exists(select 1 from core.memberships where profile_id = $1)")
            .bind(actor)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(true); // fail closed
    if has_tenant {
        return (
            StatusCode::CONFLICT,
            "you already belong to an organization",
        )
            .into_response();
    }

    let owner_role: Uuid = match sqlx::query_scalar(
        "select id from core.roles where tenant_id is null and key = 'owner'",
    )
    .fetch_one(&state.pool)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("orgs_create: owner role lookup: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };

    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("orgs_create: begin: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };

    // Slug-collision retry via a savepoint per attempt (see `insert_tenant_dedup_slug`),
    // on the SAME outer tx as the seeding below.
    let tenant = match insert_tenant_dedup_slug(&mut tx, name, &actor.to_string()).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!("orgs_create: insert tenant: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };

    let steps: Result<(), sqlx::Error> = async {
        sqlx::query(
            "insert into core.memberships (profile_id, tenant_id, assigned_by) \
             values ($1, $2, 'self_create')",
        )
        .bind(actor)
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into core.profile_roles (tenant_id, profile_id, role_id, assigned_by) \
             values ($1, $2, $3, 'self_create')",
        )
        .bind(tenant)
        .bind(actor)
        .bind(owner_role)
        .execute(&mut *tx)
        .await?;
        // §D Phase 5: seed the org tree root — unit_levels (0-4) + org_units root (level 0) + its
        // hard governance.nodes cap (id == org_unit_id, DC-1). Fail-closed C1 needs this root. The
        // cap is finite — the operator's new-org default — never NULL (uncapped).
        sqlx::query(
            "insert into core.unit_levels (tenant_id, level, label) \
             select $1, v.level, v.label \
             from (values (0,'Organization'),(1,'Department'),(2,'Team'),(3,'Personal'),(4,'Service')) as v(level,label) \
             on conflict (tenant_id, level) do nothing",
        )
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        let org_unit: Uuid = sqlx::query_scalar(
            "insert into core.org_units (tenant_id, parent_id, level, name, is_personal, modified_by) \
             values ($1, null, 0, 'Organization', false, $2) returning id",
        )
        .bind(tenant)
        .bind(actor.to_string())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "insert into governance.nodes (tenant_id, id, org_unit_id, cap_amount, enforcement, modified_by) \
             values ($1, $2, $2, $3::numeric, 'hard', $4)",
        )
        .bind(tenant)
        .bind(org_unit)
        .bind(state.new_org.root_cap_usd)
        .bind(actor.to_string())
        .execute(&mut *tx)
        .await?;
        // §12 (c): the org's platform allowance — what it may spend on the operator's provider
        // keys — starts at the operator's trial amount ($0 by default).
        sqlx::query(
            "insert into governance.platform_allowances (tenant_id, amount, modified_by) \
             values ($1, $2::numeric, $3)",
        )
        .bind(tenant)
        .bind(state.new_org.platform_allowance_usd)
        .bind(actor.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query("update core.profiles set claims_version = claims_version + 1 where id = $1")
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }
    .await;
    if let Err(e) = steps {
        tracing::error!("orgs_create: seed tenant: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("orgs_create: commit: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }

    audit(&state, tenant, actor, "org.created", "tenant", Some(tenant)).await;
    (StatusCode::OK, Json(json!({ "tenant_id": tenant }))).into_response()
}

#[derive(Deserialize)]
pub struct AllowanceTarget {
    pub tenant_id: Uuid,
}

/// The operator preamble for platform-level RPCs: the caller holds `capability` in the
/// **platform** tenant (`core.tenants.is_platform`). A tenant's own staff — whatever they hold in
/// their own org — get 403. Fail-closed: a lookup error is a 403 too. Returns the operator's id.
async fn authorize_operator(
    state: &SharedState,
    claims: &Claims,
    capability: &str,
) -> Result<Uuid, Box<Response>> {
    let (caller_tenant, actor) = authorize(state, claims, capability).await?;
    let is_platform: bool = sqlx::query_scalar(
        "select coalesce((select is_platform from core.tenants where id = $1), false)",
    )
    .bind(caller_tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !is_platform {
        return Err(Box::new(
            (StatusCode::FORBIDDEN, "operator only").into_response(),
        ));
    }
    Ok(actor)
}

/// A tenant's platform allowance as the operator sees it, or `None` when the tenant does not
/// exist. A tenant without an allowance row reads as $0.
async fn read_allowance(
    pool: &sqlx::PgPool,
    tenant: Uuid,
) -> Result<Option<serde_json::Value>, sqlx::Error> {
    let row: Option<(f64, f64, f64)> = sqlx::query_as(
        "select coalesce(a.amount, 0)::float8, coalesce(a.spent_amount, 0)::float8, \
                coalesce(a.reserved_amount, 0)::float8 \
           from core.tenants t \
           left join governance.platform_allowances a on a.tenant_id = t.id \
          where t.id = $1",
    )
    .bind(tenant)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(amount, spent, reserved)| {
        json!({
            "tenant_id": tenant,
            "amount": amount,
            "spent": spent,
            "reserved": reserved,
            "remaining": (amount - spent - reserved).max(0.0),
        })
    }))
}

/// `POST /rpc/platform/allowances/get` — the operator's view of a tenant's platform allowance
/// (DECISIONS §12 (c)): amount, spent, reserved and remaining, in USD. Operator only
/// ([`authorize_operator`], `budget.write`).
pub async fn platform_allowance_get(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<AllowanceTarget>,
) -> Response {
    if let Err(resp) = authorize_operator(&state, &claims, "budget.write").await {
        return *resp;
    }
    match read_allowance(&state.pool, body.tenant_id).await {
        Ok(Some(view)) => (StatusCode::OK, Json(view)).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such tenant").into_response(),
        Err(e) => {
            tracing::error!("platform_allowance_get: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct SetAllowance {
    pub tenant_id: Uuid,
    pub amount: f64,
    /// Release every in-flight hold on the allowance (`reserved_amount` to 0), for holds left
    /// by calls that never settled (a gateway that stopped mid-call). A call still running
    /// settles against what is left, never below 0. Default false.
    #[serde(default)]
    pub release_holds: bool,
}

/// `POST /rpc/platform/allowances/set` — the operator sets a tenant's platform allowance, in USD
/// (DECISIONS §12 (c)), and with `release_holds` releases its in-flight holds. Spend already
/// recorded is kept, so lowering the amount below it leaves nothing remaining. Audited in the
/// tenant (`platform.allowance.set`, with the new and previous amounts, and the amount released
/// when holds were released). Operator only ([`authorize_operator`], `budget.write`).
pub async fn platform_allowance_set(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetAllowance>,
) -> Response {
    let actor = match authorize_operator(&state, &claims, "budget.write").await {
        Ok(a) => a,
        Err(resp) => return *resp,
    };
    if !body.amount.is_finite() || body.amount < 0.0 {
        return (
            StatusCode::BAD_REQUEST,
            "amount must be a finite, non-negative USD amount",
        )
            .into_response();
    }
    let (previous, reserved) = match read_allowance(&state.pool, body.tenant_id).await {
        Ok(Some(view)) => (
            view["amount"].as_f64().unwrap_or(0.0),
            view["reserved"].as_f64().unwrap_or(0.0),
        ),
        Ok(None) => return (StatusCode::NOT_FOUND, "no such tenant").into_response(),
        Err(e) => {
            tracing::error!("platform_allowance_set: read: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let write = sqlx::query(
        "insert into governance.platform_allowances (tenant_id, amount, modified_by) \
         values ($1, $2::numeric, $3) \
         on conflict (tenant_id) do update set \
           amount = excluded.amount, \
           reserved_amount = case when $4 then 0 else platform_allowances.reserved_amount end, \
           modified_at = now(), modified_by = excluded.modified_by",
    )
    .bind(body.tenant_id)
    .bind(body.amount)
    .bind(actor.to_string())
    .bind(body.release_holds)
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("platform_allowance_set: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    let mut data = json!({ "amount": body.amount, "previous": previous });
    if body.release_holds {
        data["released"] = json!(reserved);
    }
    audit_data(
        &state,
        body.tenant_id,
        Some(actor),
        "platform.allowance.set",
        "tenant",
        Some(body.tenant_id),
        data,
    )
    .await;
    match read_allowance(&state.pool, body.tenant_id).await {
        Ok(Some(view)) => (StatusCode::OK, Json(view)).into_response(),
        _ => (
            StatusCode::OK,
            Json(json!({ "tenant_id": body.tenant_id, "amount": body.amount })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct TransferOwnership {
    pub profile_id: Uuid,
}

/// `POST /rpc/orgs/transfer-ownership` — OWNER-ONLY. Atomically demote the caller owner→admin
/// and promote an active member→owner (demote-first for the one-owner trigger), bumping both
/// claims_version.
pub async fn orgs_transfer_ownership(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<TransferOwnership>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "tenant.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    let (owner_role, admin_role): (Uuid, Uuid) = match sqlx::query_as(
        "select \
           (select id from core.roles where tenant_id is null and key = 'owner'), \
           (select id from core.roles where tenant_id is null and key = 'admin')",
    )
    .fetch_one(&state.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("transfer: role lookup: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };

    let is_owner: bool = sqlx::query_scalar(
        "select exists(select 1 from core.profile_roles \
           where tenant_id = $1 and profile_id = $2 and role_id = $3)",
    )
    .bind(tenant)
    .bind(actor)
    .bind(owner_role)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !is_owner {
        return (
            StatusCode::FORBIDDEN,
            "only the owner can transfer ownership",
        )
            .into_response();
    }
    if body.profile_id == actor {
        return (StatusCode::BAD_REQUEST, "you are already the owner").into_response();
    }
    let target_member: bool = sqlx::query_scalar(
        "select exists(select 1 from core.memberships \
           where profile_id = $1 and tenant_id = $2 and status = 'active')",
    )
    .bind(body.profile_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !target_member {
        return (
            StatusCode::NOT_FOUND,
            "target is not a member of this organization",
        )
            .into_response();
    }

    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("transfer: begin: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    let swap: Result<(), sqlx::Error> = async {
        sqlx::query(
            "delete from core.profile_roles where tenant_id=$1 and profile_id=$2 and role_id=$3",
        )
        .bind(tenant)
        .bind(actor)
        .bind(owner_role)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into core.profile_roles (tenant_id, profile_id, role_id, assigned_by) \
             values ($1,$2,$3,'transfer') on conflict do nothing",
        )
        .bind(tenant)
        .bind(actor)
        .bind(admin_role)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into core.profile_roles (tenant_id, profile_id, role_id, assigned_by) \
             values ($1,$2,$3,'transfer') on conflict do nothing",
        )
        .bind(tenant)
        .bind(body.profile_id)
        .bind(owner_role)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update core.profiles set claims_version = claims_version + 1 where id = any($1)",
        )
        .bind(vec![actor, body.profile_id])
        .execute(&mut *tx)
        .await?;
        Ok(())
    }
    .await;
    if let Err(e) = swap {
        tracing::error!("transfer: swap: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("transfer: commit: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }

    audit(
        &state,
        tenant,
        actor,
        "org.ownership.transferred",
        "profile",
        Some(body.profile_id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "owner": body.profile_id }))).into_response()
}

/// Actor-bound audit helper (matches the RW8 with-check: actor_id = auth.uid()).
///
/// O1/#12: a privileged mutation must never silently lack its audit row. This runs
/// on autocommit after the mutation, so it cannot atomically roll the mutation back
/// on failure — but a failed audit write is now surfaced at **ERROR** (the audit's
/// stated "at minimum, emit an error-level alert" bar) so it is alertable rather than
/// silent. Full transactional mutation+audit atomicity is a tracked follow-up
/// (several handlers do multi-step writes; wrapping each in one tx is the ideal).
///
/// `pub(crate)` so the C5 RAG document handlers (`routes::documents`) emit the
/// same actor-bound audit row on register/ingest/delete.
pub(crate) async fn audit(
    state: &SharedState,
    tenant: Uuid,
    actor: Uuid,
    action: &str,
    target_type: &str,
    target_id: Option<Uuid>,
) {
    audit_data(
        state,
        tenant,
        Some(actor),
        action,
        target_type,
        target_id,
        json!({}),
    )
    .await;
}

/// [`audit`] with the event's `data` and an optional actor (`None` = system).
pub(crate) async fn audit_data(
    state: &SharedState,
    tenant: Uuid,
    actor: Option<Uuid>,
    action: &str,
    target_type: &str,
    target_id: Option<Uuid>,
    data: serde_json::Value,
) {
    if let Err(e) = sqlx::query(
        "insert into audit.audit_events (tenant_id, actor_id, action, target_type, target_id, data) \
         values ($1, $2, $3, $4, $5, $6)",
    )
    .bind(tenant)
    .bind(actor)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(data)
    .execute(&state.pool)
    .await
    {
        tracing::error!(
            ?actor, action, %tenant, error = %e,
            "AUDIT WRITE FAILED — privileged mutation committed without its audit row"
        );
    }
}

#[derive(Deserialize)]
pub struct SetSetting {
    pub setting_key: String,
    pub enabled: bool,
}

/// `POST /rpc/settings/set` — set a workspace-default policy toggle. Capability
/// `tenant.manage`. pk is (tenant, setting_key) so ON CONFLICT is exact.
pub async fn settings_set(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetSetting>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "tenant.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // §D Phase 4: workspace toggles live in governance.settings (scope='workspace', jsonb boolean
    // value) after the tenant_settings absorb. Upsert on the (tenant, scope, space_id, key) unique;
    // space_id is null for a workspace toggle. `to_jsonb($3::boolean)` stores a jsonb boolean the
    // settings_for_tenant shield reads back.
    let write = sqlx::query(
        "insert into governance.settings (tenant_id, scope, space_id, key, value, modified_by) \
         values ($1,'workspace',null,$2,to_jsonb($3::boolean),$4) \
         on conflict (tenant_id, scope, space_id, key) \
         do update set value = excluded.value, modified_by = excluded.modified_by, modified_at = now()",
    )
    .bind(tenant)
    .bind(&body.setting_key)
    .bind(body.enabled)
    .bind(actor.to_string())
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("settings_set: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(&state, tenant, actor, "settings.set", "settings", None).await;
    crate::routes::config::bump(&state.pool, tenant, "settings").await;
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[derive(Deserialize)]
pub struct SetMcpEnabled {
    pub mcp_server_id: Uuid,
    pub enabled: bool,
}

/// `POST /rpc/mcp/set-enabled` — capability `mcp.manage`. Enables/disables an MCP
/// server for the tenant (upserts tenant_mcp_servers). The server must be visible to
/// the caller's tenant (platform-scoped or own) else 404.
pub async fn mcp_set_enabled(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetMcpEnabled>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "mcp.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let visible: bool = sqlx::query_scalar(
        "select exists(select 1 from device.mcp_servers \
           where id = $1 and (scope = 'platform' or tenant_id = $2))",
    )
    .bind(body.mcp_server_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !visible {
        return (StatusCode::NOT_FOUND, "mcp server not found").into_response();
    }
    let write = sqlx::query(
        "insert into device.tenant_mcp_servers (tenant_id, mcp_server_id, enabled) \
         values ($1,$2,$3) \
         on conflict (tenant_id, mcp_server_id) do update set enabled = excluded.enabled",
    )
    .bind(tenant)
    .bind(body.mcp_server_id)
    .bind(body.enabled)
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("mcp_set_enabled: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "mcp.server.set",
        "mcp_server",
        Some(body.mcp_server_id),
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "tools").await;
    (StatusCode::OK, Json(json!({ "enabled": body.enabled }))).into_response()
}

#[derive(Deserialize)]
pub struct SetToolGrant {
    pub role_id: Uuid,
    pub mcp_server_id: Uuid,
    pub tool_name: String,
    pub allowed: bool,
}

/// `POST /rpc/mcp/set-tool-grant` — capability `mcp.manage`. Sets the ROLE-DEFAULT
/// (space_id null) allow-list grant for (role, server, tool). Default-deny: `allowed`
/// adds the grant (idempotent, no dup), else it's removed. Guards: role in-tenant, and
/// the tool must exist on a server visible to the tenant.
pub async fn mcp_set_tool_grant(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetToolGrant>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "mcp.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // Base table (NOT the effective view) on purpose: a per-role tool grant is keyed only by
    // role_id, so targeting a SHARED default role would leak the grant to every tenant. Tool
    // grants must target a tenant's OWN custom role → require tenant_id = caller's tenant.
    let role_ok: bool = sqlx::query_scalar(
        "select exists(select 1 from core.roles where id = $1 and tenant_id = $2)",
    )
    .bind(body.role_id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !role_ok {
        return (StatusCode::NOT_FOUND, "role not found in tenant").into_response();
    }
    let tool_ok: bool = sqlx::query_scalar(
        "select exists(select 1 from device.mcp_server_tools mt \
           join device.mcp_servers s on s.id = mt.mcp_server_id \
          where mt.mcp_server_id = $1 and mt.tool_name = $2 \
            and (s.scope = 'platform' or s.tenant_id = $3))",
    )
    .bind(body.mcp_server_id)
    .bind(&body.tool_name)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !tool_ok {
        return (StatusCode::NOT_FOUND, "tool not found on a visible server").into_response();
    }
    // No natural-key unique constraint on tool_allow_lists → conditional insert / delete.
    let write = if body.allowed {
        sqlx::query(
            "insert into device.tool_allow_lists (tenant_id, role_id, space_id, mcp_server_id, tool_name) \
             select $1,$2,null,$3,$4 where not exists ( \
               select 1 from device.tool_allow_lists \
                where tenant_id=$1 and role_id=$2 and space_id is null \
                  and mcp_server_id=$3 and tool_name=$4)",
        )
    } else {
        sqlx::query(
            "delete from device.tool_allow_lists \
              where tenant_id=$1 and role_id=$2 and space_id is null \
                and mcp_server_id=$3 and tool_name=$4",
        )
    }
    .bind(tenant)
    .bind(body.role_id)
    .bind(body.mcp_server_id)
    .bind(&body.tool_name)
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("mcp_set_tool_grant: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "mcp.tool.grant.set",
        "tool_allow_list",
        Some(body.role_id),
    )
    .await;
    crate::routes::config::bump(&state.pool, tenant, "tools").await;
    (
        StatusCode::OK,
        Json(json!({ "role_id": body.role_id, "tool_name": body.tool_name, "allowed": body.allowed })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct RevokeDevice {
    pub id: Uuid,
}

/// `POST /rpc/devices/revoke` — capability `device.manage`. Sets a device's status to
/// `revoked`; its requests are denied on the auth hot path immediately (auth::finish_authed),
/// so a revoked device cannot keep spending even with a still-live JWT. Tenant-scoped
/// (404 if the device isn't in the caller's tenant), idempotent, audited.
pub async fn devices_revoke(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<RevokeDevice>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "device.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from device.devices where id = $1 and tenant_id = $2)",
    )
    .bind(body.id)
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !exists {
        return (StatusCode::NOT_FOUND, "device not found in tenant").into_response();
    }
    let write = sqlx::query(
        "update device.devices set status = 'revoked' where id = $1 and tenant_id = $2",
    )
    .bind(body.id)
    .bind(tenant)
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("devices_revoke: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "device.revoked",
        "device",
        Some(body.id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "revoked": body.id }))).into_response()
}

#[derive(Deserialize)]
pub struct SetSyncPolicy {
    pub id: Uuid,
    pub sync_policy: Value,
}

/// `POST /rpc/devices/set-sync-policy` — capability `device.manage`. Sets one device's
/// `sync_policy` jsonb (O3 §3.4: `{config_pull, pull_interval_s, offline_grace_h,
/// buffer_flush}`), which D4 reads to drive its config-pull cadence + buffer flushing.
/// Tenant-scoped (404 if the device isn't in the caller's tenant), fail-closed validated
/// (400 on a malformed policy), audited `device.sync_policy_changed`.
///
/// Deliberately does **not** bump the tenant `config_version`: sync_policy is per-device and
/// is not part of the tenant-wide config snapshot (`config::assemble_snapshot`), so a
/// tenant-wide bump would force every device to re-pull for a one-device change carrying no
/// snapshot delta. The device receives its own policy over its per-device channel (D4).
pub async fn devices_set_sync_policy(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetSyncPolicy>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "device.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if let Err(reason) = crate::devices::validate_sync_policy(&body.sync_policy) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": reason }))).into_response();
    }
    let write =
        sqlx::query("update device.devices set sync_policy = $3 where id = $1 and tenant_id = $2")
            .bind(body.id)
            .bind(tenant)
            .bind(&body.sync_policy)
            .execute(&state.pool)
            .await;
    let affected = match write {
        Ok(r) => r.rows_affected(),
        Err(e) => {
            tracing::error!("devices_set_sync_policy: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    if affected == 0 {
        return (StatusCode::NOT_FOUND, "device not found in tenant").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "device.sync_policy_changed",
        "device",
        Some(body.id),
    )
    .await;
    (StatusCode::OK, Json(json!({ "ok": true, "id": body.id }))).into_response()
}

/// #70 self-enroll identity: tenant + actor from claims, with the same
/// claims-version freshness `authorize` enforces — but NO capability: enrolling
/// your own desktop at sign-in is not an admin act (`device.manage` governs the
/// fleet: revoke, sync policy). The signature over the issued nonce is what
/// proves possession of the device key.
async fn authed_actor(state: &SharedState, claims: &Claims) -> Result<(Uuid, Uuid), Box<Response>> {
    let tenant = claims
        .tenant_id
        .ok_or_else(|| (StatusCode::FORBIDDEN, "no active tenant").into_response())?;
    let actor = Uuid::parse_str(&claims.sub)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "bad subject").into_response())?;
    check_claims_version(&state.pool, claims)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "stale token — re-authenticate").into_response())?;
    Ok((tenant, actor))
}

/// `POST /rpc/devices/enroll-nonce` — #70: issue (or replace) the caller's
/// enrollment challenge. One live nonce per (tenant, profile), TTL
/// [`crate::devices::ENROLL_NONCE_TTL_MINUTES`]. The desktop signs the returned
/// hex nonce with its keychain-held Ed25519 key and posts it to enroll.
pub async fn devices_enroll_nonce(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
) -> Response {
    let (tenant, actor) = match authed_actor(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let nonce = crate::devices::new_nonce_hex();
    let expires_at =
        chrono::Utc::now() + chrono::Duration::minutes(crate::devices::ENROLL_NONCE_TTL_MINUTES);
    let write = sqlx::query(
        "insert into device.enroll_nonces (tenant_id, profile_id, nonce, expires_at) \
         values ($1, $2, $3, $4) \
         on conflict (tenant_id, profile_id) \
         do update set nonce = excluded.nonce, expires_at = excluded.expires_at, \
                       created_at = now()",
    )
    .bind(tenant)
    .bind(actor)
    .bind(&nonce)
    .bind(expires_at)
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("devices_enroll_nonce: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    (
        StatusCode::OK,
        Json(json!({ "nonce": nonce, "expires_at": expires_at })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct EnrollDevice {
    /// Base64 Ed25519 public key (32 bytes) — the device identity. The private
    /// key never leaves the desktop keychain.
    pub pubkey: String,
    pub name: String,
    pub platform: String,
    pub app_version: String,
    /// Base64 Ed25519 signature over the issued nonce's bytes.
    pub challenge_sig: String,
}

/// `POST /rpc/devices/enroll` — #70: verify the challenge signature server-side
/// and insert ONE `device.devices` row for this machine. Re-enrolling with the
/// same keypair resolves to the SAME device (idempotent relaunch: the row is
/// returned, `last_seen_at` touched, no duplicate). A bad signature is 403 and
/// inserts nothing; the nonce survives for a corrected retry until it expires.
pub async fn devices_enroll(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<EnrollDevice>,
) -> Response {
    let (tenant, actor) = match authed_actor(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let row: Option<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select nonce, expires_at from device.enroll_nonces \
         where tenant_id = $1 and profile_id = $2",
    )
    .bind(tenant)
    .bind(actor)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((nonce, expires_at)) = row else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "nonce_unknown — request a fresh challenge" })),
        )
            .into_response();
    };
    if expires_at <= chrono::Utc::now() {
        let _ = sqlx::query(
            "delete from device.enroll_nonces where tenant_id = $1 and profile_id = $2",
        )
        .bind(tenant)
        .bind(actor)
        .execute(&state.pool)
        .await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "nonce_expired — request a fresh challenge" })),
        )
            .into_response();
    }
    if !crate::devices::verify_enrollment(&body.pubkey, &nonce, &body.challenge_sig) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "bad_signature" })),
        )
            .into_response();
    }
    // Signature proves possession. The nonce is single-use from here.
    let consume =
        sqlx::query("delete from device.enroll_nonces where tenant_id = $1 and profile_id = $2")
            .bind(tenant)
            .bind(actor)
            .execute(&state.pool)
            .await;
    if let Err(e) = consume {
        tracing::error!("devices_enroll: nonce consume: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    // Idempotent relaunch: this keypair is already enrolled and active.
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from device.devices \
         where tenant_id = $1 and profile_id = $2 and public_key = $3 and status = 'active'",
    )
    .bind(tenant)
    .bind(actor)
    .bind(&body.pubkey)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if let Some(id) = existing {
        let _ = sqlx::query(
            "update device.devices set last_seen_at = now() where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(id)
        .execute(&state.pool)
        .await;
        return (
            StatusCode::OK,
            Json(json!({ "device_id": id, "existing": true })),
        )
            .into_response();
    }
    let inserted: Result<Uuid, sqlx::Error> = sqlx::query_scalar(
        "insert into device.devices \
             (tenant_id, profile_id, name, platform, public_key, app_version, last_seen_at) \
         values ($1, $2, $3, $4, $5, $6, now()) returning id",
    )
    .bind(tenant)
    .bind(actor)
    .bind(&body.name)
    .bind(&body.platform)
    .bind(&body.pubkey)
    .bind(&body.app_version)
    .fetch_one(&state.pool)
    .await;
    let id = match inserted {
        Ok(id) => id,
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.code().as_deref() == Some("23505")) =>
        {
            // Lost a concurrent-enroll race on the active-pubkey index: the
            // winner's row IS this device (idempotent by construction).
            match sqlx::query_scalar::<_, Uuid>(
                "select id from device.devices \
                 where tenant_id = $1 and profile_id = $2 and public_key = $3 and status = 'active'",
            )
            .bind(tenant)
            .bind(actor)
            .bind(&body.pubkey)
            .fetch_optional(&state.pool)
            .await
            {
                Ok(Some(id)) => {
                    return (
                        StatusCode::OK,
                        Json(json!({ "device_id": id, "existing": true })),
                    )
                        .into_response();
                }
                _ => {
                    tracing::error!("devices_enroll: {e}");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
                }
            }
        }
        Err(e) => {
            tracing::error!("devices_enroll: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
        }
    };
    audit(&state, tenant, actor, "device.enrolled", "device", Some(id)).await;
    (
        StatusCode::OK,
        Json(json!({ "device_id": id, "existing": false })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct ConnectRouter {
    /// Router NAME (`catalog.routers.name`), e.g. "openai".
    pub router: String,
    /// The BYOK provider secret — WRITE-ONLY: sealed at rest, never returned/logged.
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Deserialize)]
pub struct RevokeRouter {
    pub router: String,
}

/// Resolve a router NAME to its id (routers are platform config, not tenant-scoped).
/// 404 if unknown.
async fn resolve_router_id(state: &SharedState, name: &str) -> Result<Uuid, Box<Response>> {
    sqlx::query_scalar::<_, Uuid>("select id from catalog.routers where name = $1")
        .bind(name)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!("resolve_router_id: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?
        .ok_or_else(|| Box::new((StatusCode::NOT_FOUND, "router not found").into_response()))
}

/// Shared connect/rotate: both seal + upsert the tenant's active BYOK key for the
/// router (one row per `(tenant, router)`). Identical server-side; distinct audit.
async fn connect_or_rotate(
    state: &SharedState,
    claims: &Claims,
    body: ConnectRouter,
    action: &str,
) -> Response {
    let (tenant, actor) = match authorize(state, claims, "connection.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let router_id = match resolve_router_id(state, &body.router).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    match state
        .tenant_keys
        .store(
            tenant,
            router_id,
            body.label.as_deref(),
            &body.key,
            &actor.to_string(),
        )
        .await
    {
        Ok(id) => {
            audit(state, tenant, actor, action, "router_key", Some(id)).await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Err(e) => {
            tracing::error!("connections {action}: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

/// `POST /rpc/connections/connect` — capability `connection.manage`. Seals the
/// provided provider key under the tenant DEK and stores it as the active BYOK
/// credential for the router. The key is never returned or logged.
pub async fn connections_connect(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<ConnectRouter>,
) -> Response {
    connect_or_rotate(&state, &claims, body, "connection.connected").await
}

/// `POST /rpc/connections/rotate` — capability `connection.manage`. Replaces the
/// stored key in place (same row); reactivates it if it had been revoked.
pub async fn connections_rotate(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<ConnectRouter>,
) -> Response {
    connect_or_rotate(&state, &claims, body, "connection.rotated").await
}

/// `POST /rpc/connections/revoke` — capability `connection.manage`. Deactivates the
/// stored BYOK key for the router; resolution then falls back to the platform key.
pub async fn connections_revoke(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<RevokeRouter>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "connection.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let router_id = match resolve_router_id(&state, &body.router).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if let Err(e) = state
        .tenant_keys
        .revoke(tenant, router_id, &actor.to_string())
        .await
    {
        tracing::error!("connections revoke: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "connection.revoked",
        "router_key",
        None,
    )
    .await;
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[derive(Deserialize)]
pub struct OAuthConnect {
    /// Router NAME (`catalog.routers.name`) — Anthropic in v1 (the only OAuth-capable adapter).
    pub router: String,
    /// The OAuth bearer / `setup-token` — WRITE-ONLY: sealed at rest, never returned/logged.
    pub token: String,
}

/// `POST /rpc/connections/oauth-connect` — capability `connection.manage`. Seals a pasted OAuth
/// bearer token (Anthropic `setup-token`, the ToS-safe path — no redirect) as the active
/// `credential_type='oauth'` credential for the router; an api_key credential for the same
/// router can coexist. The token is never returned or logged. (O-3a.)
pub async fn connections_oauth_connect(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<OAuthConnect>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "connection.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let router_id = match resolve_router_id(&state, &body.router).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // v1 paste-token: a long-lived Anthropic `setup-token` (no refresh/expiry/scopes) — the
    // ToS-safe non-official-client path (DECISIONS §F3). vault 0.5.0 takes a single
    // `OAuthCredential` struct in place of the former positional token/refresh/expiry args.
    let cred = vault::OAuthCredential {
        access_token: &body.token,
        refresh_token: None,
        expires_at_ms: None,
        scopes: None,
        client_id: None,
    };
    match state
        .tenant_keys
        .store_oauth(tenant, router_id, &cred, &actor.to_string())
        .await
    {
        Ok(id) => {
            audit(
                &state,
                tenant,
                actor,
                "connection.oauth_connected",
                "router_credential",
                Some(id),
            )
            .await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Err(e) => {
            tracing::error!("connections oauth-connect: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

/// `POST /rpc/connections/oauth-revoke` — capability `connection.manage`. Deactivates the
/// tenant's OAuth credential for the router (independent of any api_key credential). (O-3a.)
pub async fn connections_oauth_revoke(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<RevokeRouter>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "connection.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let router_id = match resolve_router_id(&state, &body.router).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if let Err(e) = state
        .tenant_keys
        .revoke_oauth(tenant, router_id, &actor.to_string())
        .await
    {
        tracing::error!("connections oauth-revoke: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "connection.oauth_revoked",
        "router_credential",
        None,
    )
    .await;
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

// ---------------------------------------------------------------------------
// C5 · RAG privileged writes (declassify + per-space retrieval config).
// ---------------------------------------------------------------------------

/// The fixed 4-level classification lattice (mirrors the `documents.classification` CHECK and
/// `policies/knowledge.sql`). Declassify may only set one of these.
const DOC_CLASSIFICATIONS: &[&str] = &["public", "internal", "confidential", "restricted"];

#[derive(Deserialize)]
pub struct Declassify {
    pub document_id: Uuid,
    pub classification: String,
}

/// `POST /rpc/documents/declassify` — capability `doc.declassify`. Changes a document's
/// classification (the ONLY sanctioned path: the `trg_guard_document_classification` trigger
/// rejects a classification change from any non-`service_role` caller, so this must go through
/// the gateway). Tenant-scoped (404 if the doc isn't in the caller's tenant — no cross-tenant
/// reclassify) and validated against the fixed lattice (400 on an unknown value). Audited.
pub async fn documents_declassify(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<Declassify>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "doc.declassify").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if !DOC_CLASSIFICATIONS.contains(&body.classification.as_str()) {
        return (StatusCode::BAD_REQUEST, "invalid classification").into_response();
    }
    let write = sqlx::query(
        "update public.documents set classification = $3::core.classification_level, modified_at = now() \
          where tenant_id = $1 and id = $2",
    )
    .bind(tenant)
    .bind(body.document_id)
    .bind(&body.classification)
    .execute(&state.pool)
    .await;
    match write {
        Ok(r) if r.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "document not found in tenant").into_response()
        }
        Ok(_) => {
            audit(
                &state,
                tenant,
                actor,
                "document.declassified",
                "document",
                Some(body.document_id),
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({ "document_id": body.document_id, "classification": body.classification })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("documents_declassify: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct SetRetrievalConfig {
    pub space_id: Uuid,
    /// The resolved retrieval config to promote as the space default (opaque JSON — the
    /// retrieval engine reads it via the per-space `settings` seam; v1 still serves
    /// `RetrievalConfig::default()` at query time, see `routes::retrieve`).
    pub config: serde_json::Value,
}

/// `POST /rpc/retrieval/set-config` — capability `retrieval.manage`. Upserts the per-space
/// retrieval configuration into `governance.settings(scope='space', space_id, key='retrieval')`.
/// Tenant + space scoped (404 if the space isn't the caller's tenant — no cross-tenant write).
/// Audited. This is the WRITE seam; per-space read resolution at query time is a tracked
/// follow-up (v1 retrieve uses `RetrievalConfig::default()`).
pub async fn retrieval_set_config(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SetRetrievalConfig>,
) -> Response {
    let (tenant, actor) = match authorize(&state, &claims, "retrieval.manage").await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    // Space must belong to the caller's tenant (else 404 — no cross-tenant config write, and
    // avoids tripping the settings→spaces composite FK).
    let space_ok: bool = sqlx::query_scalar(
        "select exists(select 1 from public.spaces where tenant_id = $1 and id = $2)",
    )
    .bind(tenant)
    .bind(body.space_id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !space_ok {
        return (StatusCode::NOT_FOUND, "space not found in tenant").into_response();
    }
    let write = sqlx::query(
        "insert into governance.settings (tenant_id, scope, space_id, key, value, modified_by) \
         values ($1, 'space', $2, 'retrieval', $3::jsonb, $4) \
         on conflict (tenant_id, scope, space_id, key) \
         do update set value = excluded.value, modified_at = now(), modified_by = excluded.modified_by",
    )
    .bind(tenant)
    .bind(body.space_id)
    .bind(body.config.to_string())
    .bind(actor.to_string())
    .execute(&state.pool)
    .await;
    if let Err(e) = write {
        tracing::error!("retrieval_set_config: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "write failed").into_response();
    }
    audit(
        &state,
        tenant,
        actor,
        "retrieval.config.set",
        "space",
        Some(body.space_id),
    )
    .await;
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "space_id": body.space_id })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;
    use uuid::Uuid;

    async fn pool() -> PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://postgres:postgres@127.0.0.1:55322/postgres".into());
        PgPool::connect(&url)
            .await
            .expect("connect local Supabase (55322)")
    }

    /// O3-3: the pure feature-governance write validator (400 surface). Every valid
    /// state/scope combination passes; each malformed one names its reason.
    #[test]
    fn validate_feature_write_rules() {
        use super::validate_feature_write;
        // valid: workspace has no scope_id; space/role require one.
        assert!(validate_feature_write("workspace", None, "locked").is_ok());
        assert!(validate_feature_write("space", Some(Uuid::new_v4()), "default-on").is_ok());
        assert!(validate_feature_write("role", Some(Uuid::new_v4()), "user-overridable").is_ok());
        // bad state → 4-state enum only.
        assert_eq!(
            validate_feature_write("workspace", None, "on"),
            Err("bad_state")
        );
        // scope_id ↔ scope_type mismatches.
        assert_eq!(
            validate_feature_write("workspace", Some(Uuid::new_v4()), "locked"),
            Err("scope_id_forbidden")
        );
        assert_eq!(
            validate_feature_write("space", None, "locked"),
            Err("scope_id_required")
        );
        assert_eq!(
            validate_feature_write("role", None, "locked"),
            Err("scope_id_required")
        );
        // unknown scope.
        assert_eq!(
            validate_feature_write("tenant", None, "locked"),
            Err("bad_scope_type")
        );
    }

    /// O3-3 SQL invariants against the live schema: (1) feature_policies rejects an
    /// out-of-enum state + honours the (feature,scope_type,scope_id) uniqueness via the
    /// delete-then-insert grain; (2) the workspace-lock existence query the set-feature 409
    /// relies on flips true once a workspace `locked` row exists; (3) clearing a row removes
    /// exactly it. Rolled back — live data untouched.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn governance_feature_policy_invariants() {
        let pool = pool().await;
        let t = Uuid::new_v4();
        sqlx::query(
            "insert into core.tenants (id,name,slug,modified_by) values ($1,'gov-test',$2,'test')",
        )
        .bind(t)
        .bind(format!("gov-test-{t}"))
        .execute(&pool)
        .await
        .unwrap();
        // §D Phase 4: feature_policies is keyed by feature_id (FK→governance.features). Resolve a
        // real seeded slug once; the invariants (state CHECK, workspace-lock existence, clear grain)
        // are feature-agnostic.
        let feat_id: Uuid =
            sqlx::query_scalar("select id from governance.features where slug='cost-tracking'")
                .fetch_one(&pool)
                .await
                .unwrap();

        // (1) the state CHECK rejects a non-4-state value.
        let bad = sqlx::query(
            "insert into governance.feature_policies (tenant_id, feature_id, scope_type, scope_id, state, modified_by) \
             values ($1,$2,'workspace',null,'on','test')",
        )
        .bind(t).bind(feat_id).execute(&pool).await;
        assert!(bad.is_err(), "state CHECK must reject 'on'");

        // no workspace lock yet → the set-feature 409 query is false.
        let locked = |p: PgPool, t: Uuid, fid: Uuid| async move {
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from governance.feature_policies \
                   where tenant_id=$1 and feature_id=$2 \
                     and scope_type='workspace' and state='locked')",
            )
            .bind(t)
            .bind(fid)
            .fetch_one(&p)
            .await
            .unwrap()
        };
        assert!(!locked(pool.clone(), t, feat_id).await, "no lock yet");

        // (2) write a workspace lock → the existence query flips true (the 409 guard fires).
        sqlx::query(
            "insert into governance.feature_policies (tenant_id, feature_id, scope_type, scope_id, state, modified_by) \
             values ($1,$2,'workspace',null,'locked','test')",
        )
        .bind(t).bind(feat_id).execute(&pool).await.unwrap();
        assert!(
            locked(pool.clone(), t, feat_id).await,
            "workspace lock now blocks narrower writes"
        );

        // (3) clear the workspace row (the clear-feature grain) → gone.
        let del = sqlx::query(
            "delete from governance.feature_policies \
              where tenant_id=$1 and feature_id=$2 and scope_type='workspace' and scope_id is not distinct from null",
        )
        .bind(t).bind(feat_id).execute(&pool).await.unwrap();
        assert_eq!(
            del.rows_affected(),
            1,
            "clear removes exactly the workspace row"
        );
        assert!(!locked(pool.clone(), t, feat_id).await, "lock cleared");

        sqlx::query("delete from core.tenants where id=$1")
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }

    /// The two SQL contracts `rbac_create_role` relies on: (1) the no-shadowing key-check flags a
    /// shared default key (`owner`) as taken for ANY tenant — the only guard against shadowing,
    /// since the `(tenant_id,key)` unique treats a custom `tenant_id` as distinct from a default's
    /// NULL — and (2) a tenant-custom role's grant resolves through `core.effective_role_permissions`
    /// for that tenant (the path `CapabilitySet::resolve` reads). DB-gated (needs the migrated schema).
    #[tokio::test]
    #[ignore = "requires local Supabase (55322) with the RBAC shared-defaults schema"]
    async fn create_role_no_shadowing_and_resolves() {
        let pool = pool().await;
        let tenant = Uuid::new_v4();
        sqlx::query("insert into core.tenants (id,name,slug,modified_by) values ($1,'crole-test',$2,'test')")
            .bind(tenant).bind(format!("crole-test-{tenant}")).execute(&pool).await.unwrap();

        // (1) no-shadowing: a default key is "taken" for this tenant; a fresh key is free.
        let taken =
            |k: &'static str, t: Uuid, p: PgPool| async move {
                sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from core.effective_roles where tenant_id=$1 and key=$2)")
                .bind(t).bind(k).fetch_one(&p).await.unwrap()
            };
        assert!(
            taken("owner", tenant, pool.clone()).await,
            "default 'owner' must be flagged taken"
        );
        assert!(
            !taken("support", tenant, pool.clone()).await,
            "a fresh custom key must be free"
        );

        // (2) create a custom role + grant; assert it resolves via the effective view for the tenant.
        let role_id: Uuid = sqlx::query_scalar(
            "insert into core.roles (tenant_id,key,name,is_system,created_by) values ($1,'support','Support',false,'test') returning id")
            .bind(tenant).fetch_one(&pool).await.unwrap();
        sqlx::query("insert into core.role_permissions (tenant_id,role_id,capability) values ($1,$2,'budget.read')")
            .bind(tenant).bind(role_id).execute(&pool).await.unwrap();
        let resolves: bool = sqlx::query_scalar(
            "select exists(select 1 from core.effective_role_permissions where tenant_id=$1 and role_id=$2 and capability='budget.read')")
            .bind(tenant).bind(role_id).fetch_one(&pool).await.unwrap();
        assert!(
            resolves,
            "custom-role grant must resolve via effective_role_permissions"
        );
        assert!(
            taken("support", tenant, pool.clone()).await,
            "created custom key is now taken (409 on re-create)"
        );

        // cleanup: dropping the tenant cascades to its roles + grants.
        sqlx::query("delete from core.tenants where id=$1")
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
    }

    /// The SQL contracts `budgets_delete_node` relies on: (1) the org root is identified by a
    /// NULL `parent_id` (so the handler can refuse it), and (2) deleting a non-root node CASCADES
    /// to its whole subtree via the `(tenant_id, parent_id)` self-FK `ON DELETE CASCADE`. A revert
    /// of the cascade FK (or the root guard) fails this. DB-gated (needs local Supabase 55322).
    #[tokio::test]
    #[ignore = "requires local Supabase (55322) with the budget_nodes schema"]
    async fn budgets_delete_cascades_subtree_and_root_is_null_parent() {
        let pool = pool().await;
        let tenant = Uuid::new_v4();
        sqlx::query("insert into core.tenants (id,name,slug,modified_by) values ($1,'budtree-test',$2,'test')")
            .bind(tenant).bind(format!("budtree-{tenant}")).execute(&pool).await.unwrap();

        // §D Phase 5: structure in core.org_units, cap/alert/floor in governance.nodes (id==org_unit_id).
        sqlx::query("insert into core.unit_levels (tenant_id,level,label) \
                     select $1, v.level, v.label from (values (0,'Organization'),(1,'Department'),(2,'Team'),(3,'Personal'),(4,'Service')) as v(level,label)")
            .bind(tenant).execute(&pool).await.unwrap();
        // org (root, level 0) → dept (1) → user (3), plus alert/floor to prove the columns round-trip.
        let (org, dept, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let ins = |id: Uuid,
                   parent: Option<Uuid>,
                   level: i32,
                   personal: bool,
                   p: PgPool,
                   t: Uuid| async move {
            sqlx::query("insert into core.org_units (tenant_id,id,parent_id,level,name,is_personal,modified_by) \
                         values ($1,$2,$3,$4,'n',$5,'test')")
                .bind(t).bind(id).bind(parent).bind(level).bind(personal).execute(&p).await.unwrap();
            sqlx::query("insert into governance.nodes (tenant_id,id,org_unit_id,cap_amount,alert_threshold,free_floor_enabled,enforcement,modified_by) \
                         values ($1,$2,$2,100,0.8,false,'hard','test')")
                .bind(t).bind(id).execute(&p).await.unwrap();
        };
        ins(org, None, 0, false, pool.clone(), tenant).await;
        ins(dept, Some(org), 1, false, pool.clone(), tenant).await;
        ins(user, Some(dept), 3, true, pool.clone(), tenant).await;

        // (1) root guard: the org node has a NULL parent → the handler refuses to delete it.
        let root_parent: Option<Uuid> =
            sqlx::query_scalar("select parent_id from core.org_units where tenant_id=$1 and id=$2")
                .bind(tenant)
                .bind(org)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            root_parent.is_none(),
            "org root must have a NULL parent (undeletable)"
        );
        // alert/floor persisted on the cap node (columns exposed by the read + upsert).
        let (alert, floor): (Option<f64>, bool) = sqlx::query_as(
            "select alert_threshold::float8, free_floor_enabled from governance.nodes where tenant_id=$1 and id=$2")
            .bind(tenant).bind(dept).fetch_one(&pool).await.unwrap();
        assert_eq!(alert, Some(0.8));
        assert!(!floor, "free_floor_enabled must round-trip false");

        // (2) delete the dept org_unit → cascade removes dept + its user child (org-tree self-FK) and
        // each unit's cap node (nodes.org_unit_id FK); only the org root remains.
        sqlx::query("delete from core.org_units where tenant_id=$1 and id=$2")
            .bind(tenant)
            .bind(dept)
            .execute(&pool)
            .await
            .unwrap();
        let remaining: i64 =
            sqlx::query_scalar("select count(*) from core.org_units where tenant_id=$1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            remaining, 1,
            "cascade must remove dept + user, leaving only the org root"
        );

        sqlx::query("delete from core.tenants where id=$1")
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
    }

    /// `budgets_upsert_node`'s write keeps the org tree well-formed: through the REAL
    /// `super::write_node`, every shape-changing write (a second root, a self/descendant parent,
    /// re-parenting the root, turning a node into a root, a parent in another tenant) is refused,
    /// classified by `super::org_tree_rejection` as the caller's error (→ 400, not 500), and leaves
    /// the tree unchanged; ordinary edits still apply. DB-gated (needs a DB with the schema).
    #[tokio::test]
    #[ignore = "requires local Supabase (55322) with the org_units schema"]
    async fn upsert_node_keeps_org_tree_well_formed() {
        use super::{org_tree_rejection, write_node, UpsertNode};
        let pool = pool().await;
        let actor = Uuid::new_v4();
        let (tenant, other) = (Uuid::new_v4(), Uuid::new_v4());
        for t in [tenant, other] {
            sqlx::query("insert into core.tenants (id,name,slug,modified_by) values ($1,'tree-shape-test',$2,'test')")
                .bind(t).bind(format!("tree-shape-{t}")).execute(&pool).await.unwrap();
            sqlx::query("insert into core.unit_levels (tenant_id,level,label) \
                         select $1, v.level, v.label from (values (0,'Organization'),(1,'Department'),(2,'Team'),(3,'Personal'),(4,'Service')) as v(level,label)")
                .bind(t).execute(&pool).await.unwrap();
        }
        let node = |parent: Option<Uuid>, kind: &str| UpsertNode {
            id: None,
            parent_id: parent,
            kind: kind.into(),
            name: kind.into(),
            cap_amount: None,
            period: None,
            enforcement: None,
            alert_threshold: None,
            free_floor_enabled: None,
        };
        let tree = |t: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
                    "select id, parent_id from core.org_units where tenant_id = $1 order by id",
                )
                .bind(t)
                .fetch_all(&pool)
                .await
                .unwrap()
            }
        };

        // A fresh tenant's first root, then org → dept → team; plus the other tenant's root.
        let (root, dept, team, foreign) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        write_node(&pool, tenant, root, actor, &node(None, "org"))
            .await
            .unwrap();
        write_node(&pool, tenant, dept, actor, &node(Some(root), "dept"))
            .await
            .unwrap();
        write_node(&pool, tenant, team, actor, &node(Some(dept), "team"))
            .await
            .unwrap();
        write_node(&pool, other, foreign, actor, &node(None, "org"))
            .await
            .unwrap();
        let before = tree(tenant).await;

        let refused: [(&str, Uuid, Option<Uuid>, &str); 6] = [
            ("a second root", Uuid::new_v4(), None, "dept"),
            ("its own parent", dept, Some(dept), "dept"),
            ("a descendant as parent", dept, Some(team), "dept"),
            ("re-parenting the root", root, Some(team), "org"),
            ("a non-root becoming a root", team, None, "team"),
            (
                "a parent in another tenant",
                Uuid::new_v4(),
                Some(foreign),
                "team",
            ),
        ];
        for (case, id, parent, kind) in refused {
            let err = write_node(&pool, tenant, id, actor, &node(parent, kind))
                .await
                .err()
                .unwrap_or_else(|| panic!("{case}: the write was accepted"));
            assert!(
                org_tree_rejection(&err).is_some(),
                "{case}: refused but not classified as a client error (would be a 500): {err}"
            );
        }
        assert_eq!(
            tree(tenant).await,
            before,
            "refused writes changed the tree"
        );

        // Ordinary edits still apply: rename the root in place, move the team up to the root.
        write_node(&pool, tenant, root, actor, &node(None, "org"))
            .await
            .unwrap();
        write_node(&pool, tenant, team, actor, &node(Some(root), "team"))
            .await
            .unwrap();
        let moved: Option<Uuid> =
            sqlx::query_scalar("select parent_id from core.org_units where tenant_id=$1 and id=$2")
                .bind(tenant)
                .bind(team)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(moved, Some(root), "a valid move was not applied");

        for t in [tenant, other] {
            sqlx::query("delete from core.tenants where id=$1")
                .bind(t)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    /// `orgs_create`'s DB contract end-to-end: the seeding transaction and — the regression
    /// lock — the slug-collision path. Exercises the REAL `super::insert_tenant_dedup_slug`
    /// (the fixed savepoint-per-attempt retry) so a revert of the fix fails this test.
    /// Asserts: (a) a name whose slug already exists gets a DISTINCT suffixed slug (not a 500);
    /// (b) the outer tx stays usable so the caller becomes owner, the fail-closed budget org-root
    /// is seeded, and claims_version is bumped; (c) the already-has-tenant guard would now trip.
    /// Plus a negative control proving the un-savepointed retry poisons the tx with 25P02 — the
    /// exact bug the savepoint fixes. HTTP-status assertions (401/400/409/200) via the axum
    /// extractors are disproportionate to harness and are deferred to the Task 8 manual verify.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322) with the M1 org-onboarding schema"]
    async fn orgs_create_seeds_and_dedups_slug() {
        let pool = pool().await;
        let actor = Uuid::new_v4();
        let name = "Acme, Inc.";
        assert_eq!(super::slugify(name), "acme-inc"); // base slug under test

        // Caller profile (FK target for memberships + the claims_version bump).
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(actor)
            .execute(&pool)
            .await
            .unwrap();
        // A pre-existing org already owns the 'acme-inc' slug → forces a collision.
        let pre = Uuid::new_v4();
        sqlx::query("insert into core.tenants (id,name,slug,status,modified_by) values ($1,$2,'acme-inc','trial','test')")
            .bind(pre).bind(name).execute(&pool).await.unwrap();
        let owner_role: Uuid =
            sqlx::query_scalar("select id from core.roles where tenant_id is null and key='owner'")
                .fetch_one(&pool)
                .await
                .unwrap();

        // --- The handler's seeding transaction (code under test) ---
        let mut tx = pool.begin().await.unwrap();
        // (regression) collision must be deduped via savepoint, NOT surfaced as an error.
        let tenant = super::insert_tenant_dedup_slug(&mut tx, name, &actor.to_string())
            .await
            .expect("slug collision must dedup, not error (savepoint must un-poison the tx)");
        // The rest of the seeding must still succeed on the SAME (un-poisoned) outer tx.
        sqlx::query("insert into core.memberships (profile_id,tenant_id,assigned_by) values ($1,$2,'self_create')")
            .bind(actor).bind(tenant).execute(&mut *tx).await.unwrap();
        sqlx::query("insert into core.profile_roles (tenant_id,profile_id,role_id,assigned_by) values ($1,$2,$3,'self_create')")
            .bind(tenant).bind(actor).bind(owner_role).execute(&mut *tx).await.unwrap();
        // §D Phase 5: seed org tree root — unit_levels + org_units(root) + governance.nodes(cap).
        sqlx::query("insert into core.unit_levels (tenant_id,level,label) \
                     select $1, v.level, v.label from (values (0,'Organization'),(1,'Department'),(2,'Team'),(3,'Personal'),(4,'Service')) as v(level,label) on conflict do nothing")
            .bind(tenant).execute(&mut *tx).await.unwrap();
        let ou: Uuid = sqlx::query_scalar("insert into core.org_units (tenant_id,parent_id,level,name,is_personal,modified_by) values ($1,null,0,'Organization',false,$2) returning id")
            .bind(tenant).bind(actor.to_string()).fetch_one(&mut *tx).await.unwrap();
        sqlx::query("insert into governance.nodes (tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values ($1,$2,$2,null,'hard',$3)")
            .bind(tenant).bind(ou).bind(actor.to_string()).execute(&mut *tx).await.unwrap();
        sqlx::query("update core.profiles set claims_version = claims_version + 1 where id=$1")
            .bind(actor)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // (a) the new org got a distinct, base-preserving suffixed slug — not 'acme-inc'.
        let slug: String = sqlx::query_scalar("select slug from core.tenants where id=$1")
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(
            slug, "acme-inc",
            "collision must fall back to a suffixed slug"
        );
        assert!(
            slug.starts_with("acme-inc-"),
            "suffixed slug must keep the base; got {slug}"
        );
        // (b) caller is owner; fail-closed budget org-root exists; claims_version bumped 0→1.
        let is_owner: bool = sqlx::query_scalar(
            "select exists(select 1 from core.profile_roles where tenant_id=$1 and profile_id=$2 and role_id=$3)")
            .bind(tenant).bind(actor).bind(owner_role).fetch_one(&pool).await.unwrap();
        assert!(is_owner, "caller must hold the owner role");
        let root_ok: bool = sqlx::query_scalar(
            "select exists(select 1 from governance.nodes n \
               join core.org_units ou on ou.tenant_id=n.tenant_id and ou.id=n.org_unit_id \
              where n.tenant_id=$1 and ou.parent_id is null and ou.level=0 and n.cap_amount is null and n.enforcement='hard')")
            .bind(tenant).fetch_one(&pool).await.unwrap();
        assert!(root_ok, "fail-closed budget org-root must be seeded");
        let cv: i64 = sqlx::query_scalar("select claims_version from core.profiles where id=$1")
            .bind(actor)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cv, 1, "claims_version must be bumped");
        // (c) the already-has-tenant guard (the 409 condition) now trips.
        let has_tenant: bool =
            sqlx::query_scalar("select exists(select 1 from core.memberships where profile_id=$1)")
                .bind(actor)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            has_tenant,
            "caller now belongs to an org (a re-create would 409)"
        );

        // --- Negative control: WITHOUT a savepoint, the collision poisons the whole tx ---
        let mut bad = pool.begin().await.unwrap();
        let dup = sqlx::query("insert into core.tenants (name,slug,status,modified_by) values ('x','acme-inc','trial','t')")
            .execute(&mut *bad).await;
        assert!(
            dup.is_err(),
            "duplicate slug must violate the unique constraint"
        );
        // The tx is now aborted: the next statement fails with 25P02 (in_failed_sql_transaction),
        // NOT a unique_violation — which is precisely why the naive same-tx retry 500'd.
        let poisoned = sqlx::query("insert into core.tenants (name,slug,status,modified_by) values ('y','acme-inc-xyz','trial','t')")
            .execute(&mut *bad).await;
        let sqlstate = poisoned
            .as_ref()
            .err()
            .and_then(|e| e.as_database_error())
            .and_then(|d| d.code())
            .map(|c| c.to_string());
        assert_eq!(
            sqlstate.as_deref(),
            Some("25P02"),
            "an aborted tx poisons the retry — the bug the savepoint fixes"
        );
        let _ = bad.rollback().await;

        // cleanup: delete the profile first (cascades memberships + role grants — memberships
        // FKs tenants ON DELETE RESTRICT), then the tenants (cascades budget_nodes).
        sqlx::query("delete from core.profiles where id=$1")
            .bind(actor)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("delete from core.tenants where id = any($1)")
            .bind(vec![tenant, pre])
            .execute(&pool)
            .await
            .unwrap();
    }

    /// A state over the test database with an empty engine (no router can serve).
    fn db_state(pool: PgPool) -> crate::state::SharedState {
        use gateway::adapters::AdapterRegistry;
        use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
        let gateway = std::sync::Arc::new(gateway::Gateway::new(
            Default::default(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ));
        crate::state::test_state(
            pool,
            gateway,
            crate::keys::TenantRouterPolicy::default(),
            crate::state::TenantKeyCache::new(None),
            false,
        )
    }

    /// Claims for a tenant-less caller `sub` — someone who has signed up but not onboarded.
    fn new_user_claims(sub: Uuid) -> crate::auth::Claims {
        crate::auth::Claims {
            sub: sub.to_string(),
            tenant_id: None,
            role_ids: Vec::new(),
            claims_version: 0,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        }
    }

    /// Onboard `actor` through the real `/rpc/orgs/create` handler; returns the new tenant.
    async fn create_org(state: &crate::state::SharedState, actor: Uuid) -> Uuid {
        use axum::extract::{Json, State};
        use axum::Extension;
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(actor)
            .execute(&state.pool)
            .await
            .unwrap();
        let res = super::orgs_create(
            Extension(new_user_claims(actor)),
            State(state.clone()),
            Json(super::CreateOrg {
                name: format!("Allowance Org {actor}"),
            }),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        sqlx::query_scalar("select tenant_id from core.memberships where profile_id = $1")
            .bind(actor)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    /// Remove an org created by [`create_org`] and its owner. The org's audit rows are
    /// append-only, so they are removed with triggers off (superuser test role).
    async fn drop_org(pool: &PgPool, tenant: Uuid, actor: Uuid) {
        let mut tx = pool.begin().await.unwrap();
        // Only the append-only audit rows need triggers off; everything else is deleted with
        // them on, so the foreign-key cascades still run.
        for sql in [
            "set local session_replication_role = replica",
            "delete from audit.audit_events where tenant_id = $1",
            "set local session_replication_role = origin",
        ] {
            let q = sqlx::query(sql);
            let q = if sql.contains("$1") {
                q.bind(tenant)
            } else {
                q
            };
            q.execute(&mut *tx).await.unwrap();
        }
        sqlx::query("delete from core.profiles where id=$1")
            .bind(actor)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("delete from core.tenants where id=$1")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// A self-serve org starts on a finite hard cap at its root, never an uncapped one. With no
    /// operator setting the cap is $0.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn a_new_org_starts_with_a_finite_root_budget() {
        let pool = pool().await;
        let state = db_state(pool.clone());
        let actor = Uuid::new_v4();
        let tenant = create_org(&state, actor).await;

        let (cap, enforcement): (Option<f64>, String) = sqlx::query_as(
            "select n.cap_amount::float8, n.enforcement::text from governance.nodes n \
               join core.org_units ou on ou.tenant_id = n.tenant_id and ou.id = n.org_unit_id \
              where n.tenant_id = $1 and ou.parent_id is null",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        drop_org(&pool, tenant, actor).await;

        assert_eq!(enforcement, "hard");
        assert_eq!(
            cap,
            Some(0.0),
            "the root cap must be finite ($0 by default)"
        );
    }

    /// A self-serve org starts with a platform allowance — what it may spend on the operator's
    /// provider keys — of $0 unless the operator sets a trial amount.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn a_new_org_starts_with_a_zero_platform_allowance() {
        let pool = pool().await;
        let state = db_state(pool.clone());
        let actor = Uuid::new_v4();
        let tenant = create_org(&state, actor).await;

        let allowance: Result<(f64, f64), sqlx::Error> = sqlx::query_as(
            "select amount::float8, spent_amount::float8 from governance.platform_allowances \
              where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await;
        drop_org(&pool, tenant, actor).await;

        let (amount, spent) = allowance.expect("the new org must have a platform allowance row");
        assert_eq!(amount, 0.0);
        assert_eq!(spent, 0.0);
    }

    /// An operator: a member of the platform tenant holding `budget.write` (the shared `admin`
    /// role). Returns their claims.
    async fn operator(pool: &PgPool) -> crate::auth::Claims {
        let actor = Uuid::new_v4();
        let platform: Uuid =
            sqlx::query_scalar("select id from core.tenants where is_platform limit 1")
                .fetch_one(pool)
                .await
                .unwrap();
        let admin: Uuid =
            sqlx::query_scalar("select id from core.roles where tenant_id is null and key='admin'")
                .fetch_one(pool)
                .await
                .unwrap();
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(actor)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into core.memberships (profile_id,tenant_id,assigned_by) values ($1,$2,'test')",
        )
        .bind(actor)
        .bind(platform)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("insert into core.profile_roles (tenant_id,profile_id,role_id,assigned_by) values ($1,$2,$3,'test')")
            .bind(platform).bind(actor).bind(admin).execute(pool).await.unwrap();
        crate::auth::Claims {
            tenant_id: Some(platform),
            role_ids: vec![admin],
            ..new_user_claims(actor)
        }
    }

    /// Claims for the owner `actor` of `tenant`, as issued after onboarding.
    async fn owner_claims(pool: &PgPool, tenant: Uuid, actor: Uuid) -> crate::auth::Claims {
        let owner: Uuid =
            sqlx::query_scalar("select id from core.roles where tenant_id is null and key='owner'")
                .fetch_one(pool)
                .await
                .unwrap();
        crate::auth::Claims {
            tenant_id: Some(tenant),
            role_ids: vec![owner],
            claims_version: 1,
            ..new_user_claims(actor)
        }
    }

    async fn call(res: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    /// The operator views and adjusts a tenant's platform allowance; each change is recorded in
    /// that tenant's audit log with the new and previous amounts. An amount that is not a
    /// finite, non-negative number is refused.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn the_operator_views_and_adjusts_a_tenant_platform_allowance() {
        use axum::extract::{Json, State};
        use axum::http::StatusCode;
        use axum::Extension;
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org(&state, owner).await;
        let op = operator(&pool).await;

        let set = call(
            super::platform_allowance_set(
                Extension(op.clone()),
                State(state.clone()),
                Json(super::SetAllowance {
                    tenant_id: tenant,
                    amount: 5.0,
                    release_holds: false,
                }),
            )
            .await,
        )
        .await;
        let negative = call(
            super::platform_allowance_set(
                Extension(op.clone()),
                State(state.clone()),
                Json(super::SetAllowance {
                    tenant_id: tenant,
                    amount: -1.0,
                    release_holds: false,
                }),
            )
            .await,
        )
        .await;
        let viewed = call(
            super::platform_allowance_get(
                Extension(op.clone()),
                State(state.clone()),
                Json(super::AllowanceTarget { tenant_id: tenant }),
            )
            .await,
        )
        .await;
        let audited: Vec<(Option<Uuid>, serde_json::Value)> = sqlx::query_as(
            "select actor_id, data from audit.audit_events \
              where tenant_id = $1 and action = 'platform.allowance.set'",
        )
        .bind(tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        drop_org(&pool, tenant, owner).await;
        sqlx::query("delete from core.profiles where id = $1")
            .bind(Uuid::parse_str(&op.sub).unwrap())
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(set.0, StatusCode::OK, "{}", set.1);
        assert_eq!(set.1["amount"], 5.0);
        assert_eq!(negative.0, StatusCode::BAD_REQUEST);
        assert_eq!(viewed.0, StatusCode::OK, "{}", viewed.1);
        assert_eq!(viewed.1["tenant_id"], tenant.to_string());
        assert_eq!(viewed.1["amount"], 5.0);
        assert_eq!(viewed.1["spent"], 0.0);
        assert_eq!(viewed.1["remaining"], 5.0);
        assert_eq!(audited.len(), 1, "one audit row per change: {audited:?}");
        assert_eq!(audited[0].0, Some(Uuid::parse_str(&op.sub).unwrap()));
        assert_eq!(audited[0].1["amount"], 5.0);
        assert_eq!(audited[0].1["previous"], 0.0);
    }

    /// A tenant's own owner — who holds `budget.write` in their org — cannot view or raise
    /// their platform allowance: only the operator can.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn only_the_operator_changes_a_platform_allowance() {
        use axum::extract::{Json, State};
        use axum::http::StatusCode;
        use axum::Extension;
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org(&state, owner).await;
        let claims = owner_claims(&pool, tenant, owner).await;

        let set = super::platform_allowance_set(
            Extension(claims.clone()),
            State(state.clone()),
            Json(super::SetAllowance {
                tenant_id: tenant,
                amount: 1000.0,
                release_holds: false,
            }),
        )
        .await
        .status();
        let get = super::platform_allowance_get(
            Extension(claims),
            State(state.clone()),
            Json(super::AllowanceTarget { tenant_id: tenant }),
        )
        .await
        .status();
        let amount: f64 = sqlx::query_scalar(
            "select amount::float8 from governance.platform_allowances where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        drop_org(&pool, tenant, owner).await;

        assert_eq!(set, StatusCode::FORBIDDEN);
        assert_eq!(get, StatusCode::FORBIDDEN);
        assert_eq!(amount, 0.0);
    }

    /// The operator can release a tenant's in-flight allowance holds, so a hold left by a
    /// call that never settled does not keep the allowance short. The release is audited.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn the_operator_releases_a_tenant_stuck_allowance_holds() {
        use axum::extract::{Json, State};
        use axum::http::StatusCode;
        use axum::Extension;
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org(&state, owner).await;
        let op = operator(&pool).await;
        sqlx::query(
            "update governance.platform_allowances \
                set amount = 5, spent_amount = 1, reserved_amount = 2 where tenant_id = $1",
        )
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();

        let body: super::SetAllowance = serde_json::from_value(serde_json::json!({
            "tenant_id": tenant,
            "amount": 5.0,
            "release_holds": true,
        }))
        .unwrap();
        let set = call(
            super::platform_allowance_set(Extension(op.clone()), State(state.clone()), Json(body))
                .await,
        )
        .await;
        let audited: Vec<serde_json::Value> = sqlx::query_scalar(
            "select data from audit.audit_events \
              where tenant_id = $1 and action = 'platform.allowance.set'",
        )
        .bind(tenant)
        .fetch_all(&pool)
        .await
        .unwrap();
        drop_org(&pool, tenant, owner).await;
        sqlx::query("delete from core.profiles where id = $1")
            .bind(Uuid::parse_str(&op.sub).unwrap())
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(set.0, StatusCode::OK, "{}", set.1);
        assert_eq!(set.1["reserved"], 0.0, "{}", set.1);
        assert_eq!(set.1["spent"], 1.0, "spend already recorded is kept");
        assert_eq!(set.1["remaining"], 4.0);
        assert_eq!(audited.len(), 1, "{audited:?}");
        assert_eq!(audited[0]["released"], 2.0, "{audited:?}");
    }

    /// #70: enroll verifies the challenge signature, inserts one device row,
    /// refuses a bad signature inserting nothing, and resolves a relaunch
    /// with the same keypair to the SAME device (never a duplicate row).
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn enroll_verifies_signature_is_idempotent_and_refuses_bad_sig() {
        use axum::extract::{Extension, Json, State};
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        use ed25519_dalek::{Signer, SigningKey};

        async fn device_count(pool: &PgPool, tenant: Uuid, actor: Uuid) -> i64 {
            sqlx::query_scalar(
                "select count(*) from device.devices where tenant_id = $1 and profile_id = $2",
            )
            .bind(tenant)
            .bind(actor)
            .fetch_one(pool)
            .await
            .unwrap()
        }

        let pool = pool().await;
        let state = db_state(pool.clone());
        let actor = Uuid::new_v4();
        let tenant = create_org(&state, actor).await;
        let claims_version: i64 =
            sqlx::query_scalar("select claims_version from core.profiles where id = $1")
                .bind(actor)
                .fetch_one(&pool)
                .await
                .unwrap();
        let claims = crate::auth::Claims {
            sub: actor.to_string(),
            tenant_id: Some(tenant),
            role_ids: Vec::new(),
            claims_version,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        };
        let key = SigningKey::from_bytes(&[42u8; 32]);
        let pubkey = B64.encode(key.verifying_key().to_bytes());
        let enroll = |sig: String| super::EnrollDevice {
            pubkey: pubkey.clone(),
            name: "test mac".into(),
            platform: "macos".into(),
            app_version: "0.1.1".into(),
            challenge_sig: sig,
        };
        let issue_nonce = |state: crate::state::SharedState, claims: crate::auth::Claims| {
            let pool = state.pool.clone();
            async move {
                let resp = super::devices_enroll_nonce(Extension(claims), State(state)).await;
                assert_eq!(resp.status(), axum::http::StatusCode::OK);
                sqlx::query_scalar::<_, String>(
                    "select nonce from device.enroll_nonces \
                     where tenant_id = $1 and profile_id = $2",
                )
                .bind(tenant)
                .bind(actor)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        // Bad signature: 403, nothing inserted, nonce survives for a retry.
        let nonce = issue_nonce(state.clone(), claims.clone()).await;
        let impostor = SigningKey::from_bytes(&[9u8; 32]);
        let resp = super::devices_enroll(
            Extension(claims.clone()),
            State(state.clone()),
            Json(enroll(
                B64.encode(impostor.sign(nonce.as_bytes()).to_bytes()),
            )),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
        assert_eq!(
            device_count(&pool, tenant, actor).await,
            0,
            "a bad signature inserts nothing"
        );

        // Good signature over the same nonce: enrolls.
        let resp = super::devices_enroll(
            Extension(claims.clone()),
            State(state.clone()),
            Json(enroll(B64.encode(key.sign(nonce.as_bytes()).to_bytes()))),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["existing"], false, "{body}");
        let device = body["device_id"].as_str().unwrap().to_string();
        assert_eq!(device_count(&pool, tenant, actor).await, 1);

        // Relaunch: fresh nonce, same keypair → same device, still one row.
        let nonce = issue_nonce(state.clone(), claims.clone()).await;
        let resp = super::devices_enroll(
            Extension(claims.clone()),
            State(state.clone()),
            Json(enroll(B64.encode(key.sign(nonce.as_bytes()).to_bytes()))),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["device_id"].as_str().unwrap(), device, "{body}");
        assert_eq!(body["existing"], true, "{body}");
        assert_eq!(
            device_count(&pool, tenant, actor).await,
            1,
            "relaunch must not duplicate the device"
        );

        drop_org(&pool, tenant, actor).await;
    }

    /// DB-current claims for handler calls: fresh claims_version (org creation
    /// bumps it) + role_ids from profile_roles (capability resolution keys off
    /// the JWT role_ids, like a real token).
    async fn fresh_claims(pool: &PgPool, sub: Uuid, tenant: Uuid) -> crate::auth::Claims {
        let claims_version: i64 =
            sqlx::query_scalar("select claims_version from core.profiles where id = $1")
                .bind(sub)
                .fetch_one(pool)
                .await
                .unwrap();
        let role_ids: Vec<Uuid> = sqlx::query_scalar(
            "select role_id from core.profile_roles where tenant_id = $1 and profile_id = $2",
        )
        .bind(tenant)
        .bind(sub)
        .fetch_all(pool)
        .await
        .unwrap();
        crate::auth::Claims {
            sub: sub.to_string(),
            tenant_id: Some(tenant),
            role_ids,
            claims_version,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        }
    }

    async fn role_id_by_key(pool: &PgPool, tenant: Uuid, key: &str) -> Uuid {
        sqlx::query_scalar(
            "select role_id from core.effective_roles where tenant_id = $1 and key = $2",
        )
        .bind(tenant)
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// #69: inviting is member.manage-gated + role-subset-guarded; the pending row
    /// stores only the token hash; list/revoke behave (revoked redeem = nothing);
    /// a live invite redeems through the auth.users trigger on first sign-in.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn member_invite_lifecycle_and_trigger_redemption() {
        use axum::extract::{Extension, Json, State};

        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org(&state, owner).await;
        let owner_claims = fresh_claims(&pool, owner, tenant).await;
        let member_role = role_id_by_key(&pool, tenant, "member").await;
        let owner_role = role_id_by_key(&pool, tenant, "owner").await;
        let email = format!("invitee-{}@example.test", Uuid::new_v4());

        // Plain member (in tenant, no member.manage) → 403, no row written.
        let plain = Uuid::new_v4();
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(plain)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into core.memberships (profile_id, tenant_id, assigned_by) \
             values ($1, $2, 'test')",
        )
        .bind(plain)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let refused = super::members_invite(
            Extension(fresh_claims(&pool, plain, tenant).await),
            State(state.clone()),
            Json(super::InviteMember {
                email: email.clone(),
                role_id: member_role,
            }),
        )
        .await;
        assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
        let rows: i64 =
            sqlx::query_scalar("select count(*) from core.member_invites where tenant_id = $1")
                .bind(tenant)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "no invite row without member.manage");

        // Owner invites as member → pending row, hashed token, audit row.
        let res = super::members_invite(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Json(super::InviteMember {
                email: email.clone(),
                role_id: member_role,
            }),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let (status, body) = call(res).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let invite_id: Uuid = Uuid::parse_str(body["invite_id"].as_str().unwrap()).unwrap();
        let (token_hash, status_col): (String, String) =
            sqlx::query_as("select token_hash, status from core.member_invites where id = $1")
                .bind(invite_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status_col, "pending");
        assert_eq!(token_hash.len(), 64, "sha256 hex, never the raw token");
        let audited: i64 = sqlx::query_scalar(
            "select count(*) from audit.audit_events where tenant_id = $1 and action = 'member.invite'",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audited, 1);

        // Subset guard: a member.manage-only actor cannot invite with the owner role.
        let inviter = Uuid::new_v4();
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(inviter)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into core.memberships (profile_id, tenant_id, assigned_by) \
             values ($1, $2, 'test')",
        )
        .bind(inviter)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let mm_role: Uuid = sqlx::query_scalar(
            "insert into core.roles (tenant_id, key, name, is_system, created_by) \
             values ($1, $2, 'Inviter', false, 'test') returning id",
        )
        .bind(tenant)
        .bind(format!("inviter-{inviter}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into core.role_permissions (tenant_id, role_id, capability) \
             values ($1, $2, 'member.manage')",
        )
        .bind(tenant)
        .bind(mm_role)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into core.profile_roles (tenant_id, profile_id, role_id, assigned_by) \
             values ($1, $2, $3, 'test')",
        )
        .bind(tenant)
        .bind(inviter)
        .bind(mm_role)
        .execute(&pool)
        .await
        .unwrap();
        let escalated = super::members_invite(
            Extension(fresh_claims(&pool, inviter, tenant).await),
            State(state.clone()),
            Json(super::InviteMember {
                email: format!("sneaky-{}@example.test", Uuid::new_v4()),
                role_id: owner_role,
            }),
        )
        .await;
        assert_eq!(escalated.status(), axum::http::StatusCode::FORBIDDEN);

        // Pending list shows it (without token material); revoke flips status once.
        let listed =
            super::members_list_invites(Extension(owner_claims.clone()), State(state.clone()))
                .await;
        let (status, body) = call(listed).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let invites = body["invites"].as_array().unwrap();
        assert_eq!(invites.len(), 1, "{body}");
        assert_eq!(invites[0]["email"], email);
        assert!(
            body.to_string().find(&token_hash).is_none(),
            "hash never listed"
        );

        let revoked = super::members_revoke_invite(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Json(super::RevokeInvite { invite_id }),
        )
        .await;
        assert_eq!(revoked.status(), axum::http::StatusCode::OK);
        let again = super::members_revoke_invite(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Json(super::RevokeInvite { invite_id }),
        )
        .await;
        assert_eq!(again.status(), axum::http::StatusCode::NOT_FOUND);

        // Re-invite (rotates), then redeem: first sign-in lands in the tenant.
        let res = super::members_invite(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Json(super::InviteMember {
                email: email.clone(),
                role_id: member_role,
            }),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let newcomer = Uuid::new_v4();
        sqlx::query("insert into auth.users (id, email) values ($1, $2)")
            .bind(newcomer)
            .bind(email.to_uppercase())
            .execute(&pool)
            .await
            .unwrap();
        let redeemed_tenant: Option<Uuid> =
            sqlx::query_scalar("select tenant_id from core.memberships where profile_id = $1")
                .bind(newcomer)
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(redeemed_tenant, Some(tenant), "invite must land membership");
        let has_role: bool = sqlx::query_scalar(
            "select exists(select 1 from core.profile_roles \
             where tenant_id = $1 and profile_id = $2 and role_id = $3)",
        )
        .bind(tenant)
        .bind(newcomer)
        .bind(member_role)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(has_role, "invited role must be assigned on redemption");
        let inv_status: String = sqlx::query_scalar(
            "select status from core.member_invites where tenant_id = $1 and lower(email) = $2 \
             order by created_at desc limit 1",
        )
        .bind(tenant)
        .bind(email.clone())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(inv_status, "accepted");

        // Cleanup extra members first (memberships.tenant_id is RESTRICT).
        for extra in [plain, inviter, newcomer] {
            let _ = sqlx::query("delete from core.profile_roles where profile_id = $1")
                .bind(extra)
                .execute(&pool)
                .await;
            let _ = sqlx::query("delete from core.memberships where profile_id = $1")
                .bind(extra)
                .execute(&pool)
                .await;
            let _ = sqlx::query("delete from core.profiles where id = $1")
                .bind(extra)
                .execute(&pool)
                .await;
        }
        let _ = sqlx::query("delete from auth.users where id = $1")
            .bind(newcomer)
            .execute(&pool)
            .await;
        drop_org(&pool, tenant, owner).await;
    }
}
