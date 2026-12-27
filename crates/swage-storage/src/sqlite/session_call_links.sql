-- Reverse the lists of ancestors once on opening the store. The normal
-- parent columns are indexed already. These extra links survive a missing
-- intermediate parent and include the work whose request led to each fresh
-- firing, not everyone who ever changed its schedule. The sessions that only
-- restrict what the work may do are left out, where its record tells them
-- apart.
CREATE TEMP VIEW session_ancestors AS
    SELECT s.id AS source, ancestor.value AS parent, 'session' AS kind, s.id AS child
    FROM main.sessions AS s, json_each(s.metadata_json, '$.started_in.sessions') AS ancestor
    WHERE s.origin_kind != 'direct' AND json_valid(s.metadata_json)
      AND json_type(s.metadata_json, '$.started_in.sessions') = 'array' AND ancestor.type = 'text';

CREATE TEMP VIEW firing_ancestors AS
    SELECT e.id AS source, ancestor.value AS parent,
           CASE e.entity_kind WHEN 'workflow_run' THEN 'run' ELSE e.entity_kind END AS kind,
           e.entity_id AS child
    FROM main.audit_events AS e, json_each(
             e.metadata_json,
             CASE json_type(e.metadata_json, '$.requested_by')
                 WHEN 'array' THEN '$.requested_by' ELSE '$.sessions'
             END
         ) AS ancestor
    WHERE e.entity_kind IN ('session', 'workflow_run', 'turn') AND e.event_kind = 'work_behind'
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

-- A continued conversation keeps its own unrelated calls. Index just
-- the calls on turns another session set going. The turn's work is
-- recorded before the turn starts, including when a queued brief runs.
CREATE INDEX temp.caused_turns ON call_links(child) WHERE kind = 'turn';
CREATE TEMP TABLE turn_calls (
    turn_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    PRIMARY KEY (turn_id, event_id)
) WITHOUT ROWID;
INSERT INTO turn_calls
    SELECT turn_id, event_id FROM main.model_calls
    WHERE session_id IN (
        SELECT e.session_id FROM call_links AS link
        JOIN main.audit_events AS e ON e.id = link.source WHERE link.kind = 'turn'
    ) AND turn_id IN (SELECT child FROM call_links WHERE kind = 'turn');

CREATE TEMP TRIGGER turn_call_added AFTER INSERT ON main.model_calls
WHEN NEW.turn_id IS NOT NULL AND EXISTS (
    SELECT 1 FROM call_links WHERE kind = 'turn' AND child = NEW.turn_id
) BEGIN
    INSERT INTO turn_calls VALUES (NEW.turn_id, NEW.event_id);
END;
CREATE TEMP TRIGGER turn_call_removed AFTER DELETE ON main.model_calls
WHEN OLD.turn_id IS NOT NULL BEGIN
    DELETE FROM turn_calls WHERE turn_id = OLD.turn_id AND event_id = OLD.event_id;
END;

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

-- Move a shared completion before either foreign key can cascade. This
-- runs for individual conversations and for sessions deleted with a topic.
-- The pointing event remains under its session and is harmless when that
-- session owns the call too. Never choose the departing owner again.
CREATE TEMP TRIGGER shared_call_owner_leaving BEFORE DELETE ON main.sessions BEGIN
    UPDATE audit_events
       SET session_id = causes.successor
      FROM (
        SELECT call.event_id, MIN(link.session_id) AS successor
          FROM model_calls AS call
          JOIN audit_events AS link
            ON link.entity_kind = 'completion' AND link.entity_id = call.event_id
           AND link.event_kind = 'model_call_cause' AND link.session_id != OLD.id
         WHERE call.session_id = OLD.id
         GROUP BY call.event_id
      ) AS causes
     WHERE audit_events.id = causes.event_id;
    UPDATE model_calls
       SET session_id = owner.session_id
      FROM audit_events AS owner
     WHERE model_calls.session_id = OLD.id AND owner.id = model_calls.event_id
       AND owner.session_id != OLD.id;
END;
