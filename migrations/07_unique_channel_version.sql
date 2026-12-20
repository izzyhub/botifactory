-- A published channel/version is immutable. Fail the migration if legacy
-- duplicates need reconciliation against the on-disk binary (see README).
CREATE UNIQUE INDEX releases_channel_version ON releases(channel_id, version);
