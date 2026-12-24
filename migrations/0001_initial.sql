CREATE TABLE configurations (
    config_sha256 TEXT PRIMARY KEY,
    schema_version INTEGER NOT NULL,
    name TEXT NOT NULL,
    document TEXT NOT NULL CHECK (json_valid(document)),
    created_unix_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE experiments (
    experiment_id INTEGER PRIMARY KEY,
    config_sha256 TEXT NOT NULL REFERENCES configurations (config_sha256),
    profiler_version TEXT NOT NULL,
    declared_evidence TEXT NOT NULL CHECK (declared_evidence IN ('simulated', 'live')),
    evidence_class TEXT NOT NULL CHECK (evidence_class IN ('simulated', 'live', 'unverified')),
    status TEXT NOT NULL CHECK (status IN ('running', 'completed', 'failed')),
    run_nonce INTEGER NOT NULL,
    environment TEXT NOT NULL CHECK (json_valid(environment)),
    started_unix_ms INTEGER NOT NULL,
    finished_unix_ms INTEGER
) STRICT;

CREATE TABLE cells (
    cell_id INTEGER PRIMARY KEY,
    experiment_id INTEGER NOT NULL REFERENCES experiments (experiment_id) ON DELETE CASCADE,
    execution_order INTEGER NOT NULL CHECK (execution_order >= 0),
    cell_key TEXT NOT NULL,
    prompt_words INTEGER NOT NULL CHECK (prompt_words > 0),
    completion_budget INTEGER NOT NULL CHECK (completion_budget > 0),
    cache_mode TEXT NOT NULL CHECK (cache_mode IN ('cold', 'warm')),
    concurrency INTEGER NOT NULL CHECK (concurrency > 0),
    streaming INTEGER NOT NULL CHECK (streaming IN (0, 1)),
    is_baseline INTEGER NOT NULL CHECK (is_baseline IN (0, 1)),
    varied_factors TEXT NOT NULL,
    wall_ms REAL NOT NULL CHECK (wall_ms >= 0),
    UNIQUE (experiment_id, cell_key),
    UNIQUE (experiment_id, execution_order)
) STRICT;

CREATE TABLE requests (
    request_id INTEGER PRIMARY KEY,
    cell_id INTEGER NOT NULL REFERENCES cells (cell_id) ON DELETE CASCADE,
    phase TEXT NOT NULL CHECK (phase IN ('warmup', 'measured')),
    sequence INTEGER NOT NULL CHECK (sequence >= 0),
    started_ms REAL NOT NULL,
    failure_kind TEXT,
    failure_detail TEXT,
    simulated_endpoint INTEGER NOT NULL CHECK (simulated_endpoint IN (0, 1)),
    http_status INTEGER,
    connect_ms REAL,
    ttft_any_ms REAL,
    ttft_visible_ms REAL,
    end_to_end_ms REAL NOT NULL,
    observed_decode_tokens_per_second REAL,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    reasoning_tokens INTEGER,
    cached_prompt_tokens INTEGER,
    prefill_ms REAL,
    prefill_tokens_per_second REAL,
    decode_ms REAL,
    decode_tokens_per_second REAL,
    finish_reason TEXT,
    visible_characters INTEGER NOT NULL,
    reasoning_characters INTEGER NOT NULL,
    CHECK ((failure_kind IS NULL) = (failure_detail IS NULL)),
    UNIQUE (cell_id, phase, sequence)
) STRICT;

CREATE TABLE retained_texts (
    request_id INTEGER PRIMARY KEY REFERENCES requests (request_id) ON DELETE CASCADE,
    prompt TEXT,
    visible TEXT,
    reasoning TEXT
) STRICT;

CREATE TABLE telemetry_samples (
    sample_id INTEGER PRIMARY KEY,
    cell_id INTEGER NOT NULL REFERENCES cells (cell_id) ON DELETE CASCADE,
    offset_ms REAL NOT NULL,
    collector TEXT NOT NULL,
    metric TEXT NOT NULL,
    device TEXT NOT NULL,
    value REAL,
    unknown_reason TEXT,
    CHECK ((value IS NULL) <> (unknown_reason IS NULL))
) STRICT;

CREATE TABLE cell_summaries (
    cell_id INTEGER NOT NULL REFERENCES cells (cell_id) ON DELETE CASCADE,
    metric TEXT NOT NULL,
    unit TEXT NOT NULL,
    report_schema_version INTEGER NOT NULL,
    sample_count INTEGER NOT NULL CHECK (sample_count >= 0),
    minimum REAL,
    mean REAL,
    p50 REAL,
    p50_lower REAL,
    p50_upper REAL,
    p95 REAL,
    p95_lower REAL,
    p95_upper REAL,
    maximum REAL,
    unknown_reason TEXT,
    PRIMARY KEY (cell_id, metric),
    CHECK ((p50 IS NULL) <> (unknown_reason IS NULL))
) STRICT;

CREATE INDEX experiments_by_configuration ON experiments (config_sha256);

CREATE INDEX telemetry_samples_by_cell ON telemetry_samples (cell_id, metric, device);
