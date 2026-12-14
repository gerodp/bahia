
CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    source_key TEXT NOT NULL,
    version TEXT NOT NULL,
    title TEXT NOT NULL,
    url TEXT NOT NULL,
    author TEXT NOT NULL,
    status TEXT NOT NULL,
    meta TEXT NOT NULL DEFAULT '{}',
    result TEXT,
    draft TEXT,
    session_id TEXT,
    cwd TEXT,
    cost_usd REAL NOT NULL DEFAULT 0,
    error TEXT,
    publish_info TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (source_key, version)
);

CREATE TABLE IF NOT EXISTS state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS task_events (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    summary TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_task_events_created ON task_events(id DESC);
CREATE INDEX IF NOT EXISTS idx_task_events_item ON task_events(item_id, id DESC);
-- An item's interactive sessions: n=1 is the one it started with (a task's, or a review's analysis), 2, 3… are
-- added to a task. A row is never deleted, so a number is never used twice: removed_at says it left the task.
CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL,
    n INTEGER NOT NULL,
    tool TEXT NOT NULL,
    purpose TEXT NOT NULL,
    session_id TEXT,
    created_at TEXT NOT NULL,
    removed_at TEXT,
    UNIQUE (item_id, n)
);
