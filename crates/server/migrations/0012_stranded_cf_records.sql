-- Cloudflare DNS records a service left in a zone the server no longer
-- manages, when the server gave the service a record in a managed zone
-- instead. The server never writes to an unmanaged zone, so a row waits until
-- its zone is managed again; the pending-removal sweep then deletes the record
-- and the row. Kept apart from pending_cf_removals, whose one row per service
-- restores a service that comes back. No foreign key to services: a stranded
-- record outlives its service.
CREATE TABLE IF NOT EXISTS stranded_cf_records (
    zone_id    TEXT NOT NULL,
    record_id  TEXT NOT NULL,
    service_id TEXT NOT NULL,
    PRIMARY KEY (zone_id, record_id)
);
