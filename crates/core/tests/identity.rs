//! torii#47 slice 1: the operator identity the executor authorizes answers against.
//!
//! [`torii_core::identity::CoreAuthorizer`] says who an answerer IS (a known
//! `core.profiles` / `core.service_accounts` id); [`resolve_operator_principal`]
//! builds the CLI operator's [`Principal`] (`TORII_USER` + its role in the tenant).

use orchestrator_core::{Authorizer, Principal};
use sqlx::PgPool;
use torii_core::identity::{resolve_operator_principal, CoreAuthorizer};
use uuid::Uuid;

async fn pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(torii_core::connect(&url, 4).await.expect("connect"))
}

struct Fixture {
    pool: PgPool,
    tenant: Uuid,
    profile: Uuid,
    service_account: Uuid,
}

impl Fixture {
    async fn new(pool: PgPool) -> Fixture {
        let tenant = Uuid::new_v4();
        sqlx::query(
            "insert into core.tenants (id, name, slug, modified_by) values ($1, $2, $2, 'ag10-test')",
        )
        .bind(tenant)
        .bind(format!("ag10-{tenant}"))
        .execute(&pool)
        .await
        .unwrap();
        let profile = Uuid::new_v4();
        sqlx::query("insert into core.profiles (id, display_name) values ($1, 'ag10 user')")
            .bind(profile)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into core.memberships (profile_id, tenant_id, assigned_by) \
             values ($1, $2, 'ag10-test')",
        )
        .bind(profile)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let service_account = Uuid::new_v4();
        sqlx::query(
            "insert into core.service_accounts (tenant_id, id, name) values ($1, $2, 'ag10 svc')",
        )
        .bind(tenant)
        .bind(service_account)
        .execute(&pool)
        .await
        .unwrap();
        let role = Uuid::new_v4();
        sqlx::query(
            "insert into core.roles (id, tenant_id, key, name) values ($1, $2, 'ops', 'Ops')",
        )
        .bind(role)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into core.profile_roles (tenant_id, profile_id, role_id) \
             values ($1, $2, $3)",
        )
        .bind(tenant)
        .bind(profile)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
        Fixture {
            pool,
            tenant,
            profile,
            service_account,
        }
    }

    async fn drop_all(&self) {
        sqlx::query("delete from core.profiles where id = $1")
            .bind(self.profile)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("delete from core.tenants where id = $1")
            .bind(self.tenant)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_known_profile_and_service_account_are_authorized() {
    let Some(pool) = pool().await else { return };
    let fx = Fixture::new(pool).await;
    let auth = CoreAuthorizer::new(fx.pool.clone());
    assert!(
        auth.authorize(&Principal::new(fx.profile.to_string()))
            .await
            .is_ok(),
        "a core.profiles id is a known identity"
    );
    assert!(
        auth.authorize(&Principal::new(fx.service_account.to_string()))
            .await
            .is_ok(),
        "a core.service_accounts id is a known identity"
    );
    fx.drop_all().await;
}

#[tokio::test]
async fn an_unknown_or_malformed_principal_is_refused() {
    let Some(pool) = pool().await else { return };
    let fx = Fixture::new(pool).await;
    let auth = CoreAuthorizer::new(fx.pool.clone());
    assert!(
        auth.authorize(&Principal::new(Uuid::new_v4().to_string()))
            .await
            .is_err(),
        "an unknown uuid is not a known identity"
    );
    assert!(
        auth.authorize(&Principal::new("not-a-user".to_string()))
            .await
            .is_err(),
        "a non-uuid id can never be a torii identity"
    );
    fx.drop_all().await;
}

#[tokio::test]
async fn the_operator_principal_carries_id_and_single_role() {
    let Some(pool) = pool().await else { return };
    let fx = Fixture::new(pool).await;
    let p = resolve_operator_principal(&fx.pool, fx.tenant, &fx.profile.to_string())
        .await
        .expect("a member profile resolves");
    assert_eq!(p.id, fx.profile.to_string());
    assert_eq!(p.role.as_deref(), Some("ops"));
    fx.drop_all().await;
}

#[tokio::test]
async fn the_operator_principal_refuses_unknown_users() {
    let Some(pool) = pool().await else { return };
    let fx = Fixture::new(pool).await;
    assert!(
        resolve_operator_principal(&fx.pool, fx.tenant, &Uuid::new_v4().to_string())
            .await
            .is_err(),
        "a profile that does not exist cannot be the operator"
    );
    assert!(
        resolve_operator_principal(&fx.pool, fx.tenant, "someone")
            .await
            .is_err(),
        "a non-uuid operator id cannot resolve"
    );
    fx.drop_all().await;
}
