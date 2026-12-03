-- In authority.sqlite3. Attach, retarget and re-trust mint a fresh grant id.
-- Clearing trust nulls the grant id. The declared access still bounds other
-- grants at this path. Detach removes the row. Neither operation rebinds a
-- worker whose grant the person revoked.
CREATE TABLE IF NOT EXISTS workspace_grants (
    attachment TEXT PRIMARY KEY NOT NULL,
    topic TEXT NOT NULL,
    root TEXT NOT NULL,
    label TEXT NOT NULL,
    grant_id TEXT UNIQUE,
    can_read INTEGER NOT NULL CHECK (can_read IN (0, 1)),
    can_write INTEGER NOT NULL CHECK (can_write IN (0, 1)),
    is_default INTEGER NOT NULL CHECK (is_default IN (0, 1))
) STRICT;

CREATE UNIQUE INDEX IF NOT EXISTS one_default_workspace
    ON workspace_grants(topic) WHERE is_default;

-- Created with session_authority, before the ordinary session is published.
-- An explicit topic placement uses the session's selection or the protected
-- topic default. Missing authority cannot turn a worker into a topic session.
CREATE TABLE IF NOT EXISTS session_directories (
    session TEXT PRIMARY KEY NOT NULL REFERENCES session_authority(session),
    kind TEXT NOT NULL CHECK (kind IN ('topic', 'workspace_worker')),
    active_attachment TEXT,
    source_grant TEXT,
    -- For a worker, the path below the granted root (empty at the root).
    relative_directory TEXT,
    dispatch_context TEXT,
    max_write INTEGER CHECK (max_write IN (0, 1)),
    CHECK ((kind = 'topic' AND source_grant IS NULL AND relative_directory IS NULL
                           AND dispatch_context IS NULL AND max_write IS NULL)
        OR (kind = 'workspace_worker' AND active_attachment IS NULL AND source_grant IS NOT NULL
                                      AND relative_directory IS NOT NULL
                                      AND dispatch_context IS NOT NULL AND max_write IS NOT NULL))
) STRICT;

CREATE TABLE IF NOT EXISTS named_workers (
    parent TEXT NOT NULL REFERENCES session_authority(session),
    name TEXT NOT NULL,
    child TEXT NOT NULL REFERENCES session_authority(session),
    thread TEXT NOT NULL,
    PRIMARY KEY (parent, name)
) STRICT;
