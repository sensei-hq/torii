-- database/ddl/table/core/member_invites.ddl
set search_path to core, extensions;

-- #69: pending member invitations. An owner/admin with member.manage invites by
-- email + role; the gateway stores only the SHA-256 hash of the one-time token.
-- Redemption happens in core.assign_tenant_by_domain(): when the invited user
-- first signs in (auth.users insert), a pending, unexpired invite for their
-- email converts to a membership + profile_roles row in the inviting tenant
-- with the invited role — instead of landing on /onboarding or a domain guess.
create table if not exists member_invites (
  id                    uuid        primary key default extensions.gen_random_uuid()
, tenant_id             uuid        not null references tenants(id) on delete cascade
, email                 text        not null
, role_id               uuid        not null references roles(id) on delete restrict
, token_hash            text        not null
, status                text        not null default 'pending'
  check (status in ('pending', 'accepted', 'revoked'))
, expires_at            timestamptz not null
, invited_by            uuid        not null references profiles(id) on delete cascade
, accepted_profile_id   uuid        references profiles(id) on delete set null
, created_at            timestamptz not null default now()
, accepted_at           timestamptz
);

-- One live invite per (tenant, email): re-inviting replaces the token in place
-- (the handler rotates token_hash/status on conflict), never duplicates.
create unique index if not exists uq_member_invites_pending
  on member_invites(tenant_id, lower(email))
  where status = 'pending';

create index if not exists idx_member_invites_email_pending
  on member_invites(lower(email))
  where status = 'pending';

comment on table member_invites is
'#69: pending member invites (POST /rpc/members/invite). token_hash is SHA-256 of the one-time token; the token itself only ever travels in the invite link/email. Redeemed by assign_tenant_by_domain on first sign-in.';
