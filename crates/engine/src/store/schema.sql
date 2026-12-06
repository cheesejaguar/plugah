CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    deadline_ms INTEGER NOT NULL,
    soft_micros INTEGER NOT NULL,
    hard_micros INTEGER NOT NULL,
    spent_micros INTEGER NOT NULL DEFAULT 0 CHECK (spent_micros >= 0),
    reserved_micros INTEGER NOT NULL DEFAULT 0 CHECK (reserved_micros >= 0)
);
CREATE TABLE IF NOT EXISTS plans (
    run_id TEXT NOT NULL REFERENCES runs(id),
    revision INTEGER NOT NULL,
    document TEXT NOT NULL,
    PRIMARY KEY (run_id, revision)
);
CREATE TABLE IF NOT EXISTS tasks (
    run_id TEXT NOT NULL REFERENCES runs(id),
    id TEXT NOT NULL,
    state TEXT NOT NULL,
    work_attempts INTEGER NOT NULL DEFAULT 0,
    review_attempts INTEGER NOT NULL DEFAULT 0,
    artifact TEXT,
    artifact_revision INTEGER,
    draft TEXT,
    attempt_id TEXT,
    feedback TEXT,
    ready_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (run_id, id)
);
CREATE TABLE IF NOT EXISTS attempts (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    phase TEXT NOT NULL,
    status TEXT NOT NULL,
    backend TEXT NOT NULL,
    route TEXT,
    reserve_micros INTEGER NOT NULL,
    actual_micros INTEGER,
    expires_ms INTEGER NOT NULL,
    artifact TEXT,
    FOREIGN KEY (run_id, revision) REFERENCES plans(run_id, revision)
);
CREATE INDEX IF NOT EXISTS active_attempts ON attempts (run_id, backend, expires_ms) WHERE status = 'active';
CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(id),
    revision INTEGER NOT NULL,
    time_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS run_events ON events (run_id, seq);
