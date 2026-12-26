-- Reverse the lists of ancestors once on opening the store. The normal
-- parent columns are indexed already. These extra links survive a missing
-- intermediate parent and include the work behind each fresh firing, not
-- everyone who ever changed its schedule.
CREATE TEMP VIEW session_ancestors AS
    SELECT s.id AS source, ancestor.value AS parent, 'session' AS kind, s.id AS child
    FROM main.sessions AS s, json_each(s.metadata_json, '$.started_in.sessions') AS ancestor
    WHERE s.origin_kind != 'direct' AND json_valid(s.metadata_json)
      AND json_type(s.metadata_json, '$.started_in.sessions') = 'array' AND ancestor.type = 'text';

CREATE TEMP VIEW firing_ancestors AS
    SELECT e.id AS source, ancestor.value AS parent,
           CASE e.entity_kind WHEN 'workflow_run' THEN 'run' ELSE 'session' END AS kind,
           e.entity_id AS child
    FROM main.audit_events AS e, json_each(e.metadata_json, '$.sessions') AS ancestor
    WHERE e.entity_kind IN ('session', 'workflow_run') AND e.event_kind = 'work_behind'
      AND json_type(e.metadata_json, '$.sessions') = 'array' AND ancestor.type = 'text';

CREATE TEMP TABLE call_links (
    source_table TEXT NOT NULL,
    source TEXT NOT NULL,
    parent TEXT NOT NULL,
    kind TEXT NOT NULL,
    child TEXT NOT NULL,
    PRIMARY KEY (source_table, source, parent)
) WITHOUT ROWID;
CREATE INDEX temp.call_links_parent ON call_links(parent, kind, child);

INSERT OR IGNORE INTO call_links SELECT 'sessions', * FROM session_ancestors;
INSERT OR IGNORE INTO call_links SELECT 'audit_events', * FROM firing_ancestors;

CREATE TEMP TRIGGER session_links_added AFTER INSERT ON main.sessions
WHEN NEW.origin_kind != 'direct' BEGIN
    INSERT OR IGNORE INTO call_links SELECT 'sessions', * FROM session_ancestors WHERE source = NEW.id;
END;
CREATE TEMP TRIGGER session_links_updated AFTER UPDATE OF metadata_json, origin_kind ON main.sessions
BEGIN
    DELETE FROM call_links WHERE source_table = 'sessions' AND source = OLD.id;
    INSERT OR IGNORE INTO call_links SELECT 'sessions', * FROM session_ancestors WHERE source = NEW.id;
END;
CREATE TEMP TRIGGER session_links_removed AFTER DELETE ON main.sessions BEGIN
    DELETE FROM call_links WHERE source_table = 'sessions' AND source = OLD.id;
END;

CREATE TEMP TRIGGER firing_links_added AFTER INSERT ON main.audit_events
WHEN NEW.event_kind = 'work_behind' BEGIN
    INSERT OR IGNORE INTO call_links SELECT 'audit_events', * FROM firing_ancestors WHERE source = NEW.id;
END;
CREATE TEMP TRIGGER firing_links_removed AFTER DELETE ON main.audit_events
WHEN OLD.event_kind = 'work_behind' BEGIN
    DELETE FROM call_links WHERE source_table = 'audit_events' AND source = OLD.id;
END;
