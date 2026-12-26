set search_path to device, core, extensions;

-- #70: single-use device-enrollment challenges. One live nonce per
-- (tenant, profile): issuing a new challenge replaces the old one, and a
-- successful enroll consumes (deletes) it. The desktop signs the nonce hex
-- with its keychain-held Ed25519 key; the gateway verifies server-side.
create table if not exists enroll_nonces (
  tenant_id   uuid not null
    references core.tenants(id) on delete cascade
, profile_id  uuid not null
, nonce       text not null
, expires_at  timestamptz not null
, created_at  timestamptz not null default now()
, primary key (tenant_id, profile_id)
);

comment on table enroll_nonces is
'#70: device enrollment challenges (POST /rpc/devices/enroll-nonce issues, /rpc/devices/enroll consumes). One live nonce per (tenant, profile).';

-- One ACTIVE row per (tenant, profile, public_key): re-enrolling with the
-- same keypair resolves to the same device (idempotent relaunch), so the
-- fleet never gains a duplicate row per sign-in. Revoked rows keep history.
create unique index if not exists uq_devices_active_pubkey
  on devices (tenant_id, profile_id, public_key)
  where status = 'active' and public_key is not null;
