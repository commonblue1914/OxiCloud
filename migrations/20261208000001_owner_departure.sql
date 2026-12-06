-- Owner departure (multi-tenant fork, M2 phase B).
--
-- When an admin DEACTIVATES a user, a successor is given owner-level
-- access to the user's personal files and becomes an owner of every
-- shared drive the user leaves without an active owner. Reactivation
-- must take back exactly that access and nothing else, so each grant the
-- custody created or upgraded is recorded here.
--
-- Deleting a user, or the admin "transfer now" action, hands the
-- personal drives themselves over (docs/architecture/owner-departure.md);
-- that needs no record, because it is not undone.

CREATE TABLE storage.owner_departure_grants (
    id               uuid        NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id        uuid        NOT NULL DEFAULT auth.current_tenant_id()
                     REFERENCES auth.tenants(id),
    -- The deactivated user, and the successor holding custody.
    departed_user_id uuid        NOT NULL,
    successor_id     uuid        NOT NULL,
    -- The `storage.role_grants` row this custody created or upgraded.
    -- A record, not a relationship (role_grants has no (id, tenant_id)
    -- key, and adding one to that table for this is not worth it): if
    -- someone removes or replaces the grant in the meantime, reactivation
    -- finds nothing to take back and leaves their decision alone.
    grant_id         uuid        NOT NULL,
    resource_type    text        NOT NULL CHECK (resource_type IN ('folder', 'drive')),
    resource_id      uuid        NOT NULL,
    -- NULL: the custody created the grant, and reactivation deletes it.
    -- Otherwise the successor already held this lesser role on the
    -- resource; reactivation puts it back, with the expiry it had
    -- (custody itself never expires).
    previous_role       storage.grant_role,
    previous_expires_at timestamptz,
    -- The admin who deactivated. A record, not a relationship.
    created_by       uuid        NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    -- Either party gone = nothing left to restore: the departed user's
    -- delete hands the drive over for good, and a deleted successor's
    -- grants are removed with them (trg_cleanup_role_grants_user).
    CONSTRAINT owner_departure_grants_departed_fkey
        FOREIGN KEY (departed_user_id, tenant_id)
        REFERENCES auth.users (id, tenant_id) ON DELETE CASCADE,
    CONSTRAINT owner_departure_grants_successor_fkey
        FOREIGN KEY (successor_id, tenant_id)
        REFERENCES auth.users (id, tenant_id) ON DELETE CASCADE,
    CONSTRAINT owner_departure_grants_once UNIQUE (departed_user_id, grant_id)
);

CREATE INDEX idx_owner_departure_grants_successor
    ON storage.owner_departure_grants (successor_id);

COMMENT ON TABLE storage.owner_departure_grants IS
    'Grants a successor received when a user was deactivated; reactivation '
    'takes back exactly these. See docs/architecture/owner-departure.md.';

-- Row-level security, identical to every other tenant-owned table
-- (20261206000000_tenants.sql § 8).
ALTER TABLE storage.owner_departure_grants ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.owner_departure_grants
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());
