-- The zone each Cloudflare DNS record lives in, now that the server can manage
-- more than one.  Existing rows are left NULL here: the default zone's ID comes
-- from configuration, so the server fills them in at startup
-- (storage::fill_cf_zone_ids).  A row whose zone is not a managed zone is left
-- untouched by every write.
ALTER TABLE cf_dns_records ADD COLUMN zone_id TEXT;
ALTER TABLE pending_cf_removals ADD COLUMN zone_id TEXT;
