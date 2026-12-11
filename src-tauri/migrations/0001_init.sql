CREATE TABLE history (
  run_id TEXT PRIMARY KEY NOT NULL,
  provider TEXT NOT NULL,
  timestamp_utc TEXT NOT NULL,
  ingested_at_utc TEXT NOT NULL,
  download_mbps REAL,
  upload_mbps REAL,
  idle_latency_ms REAL,
  jitter_ms REAL,
  download_latency_ms REAL,
  upload_latency_ms REAL,
  packet_loss_pct REAL,
  server_id TEXT,
  server_name TEXT,
  server_city TEXT,
  server_country TEXT,
  legacy_server_label TEXT,
  isp TEXT,
  result_url TEXT
) STRICT;

CREATE INDEX history_time ON history(timestamp_utc DESC, ingested_at_utc DESC, run_id DESC);

CREATE TABLE favorites (
  provider TEXT NOT NULL,
  server_id TEXT NOT NULL,
  server_name TEXT,
  server_city TEXT,
  server_country TEXT,
  source TEXT NOT NULL CHECK(source IN ('nearby','directory','manualVerified','manualUnverified')),
  verification TEXT NOT NULL CHECK(verification IN ('listed','verified','unverified')),
  created_at_utc TEXT NOT NULL,
  updated_at_utc TEXT NOT NULL,
  PRIMARY KEY(provider, server_id)
) STRICT;

CREATE TABLE settings (
  key TEXT PRIMARY KEY NOT NULL,
  value_json TEXT NOT NULL
) STRICT;

CREATE TABLE migrations_applied (
  source_key TEXT PRIMARY KEY NOT NULL,
  imported_at_utc TEXT NOT NULL
) STRICT;
