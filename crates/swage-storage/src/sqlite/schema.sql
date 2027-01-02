-- Tables, indexes and triggers for a fresh store. Storage creates them
-- in one transaction with the initial general topic.

CREATE TABLE turn_queue (
    id          TEXT    NOT NULL PRIMARY KEY,
    session_id  TEXT    NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    thread_id   TEXT    NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    origin      TEXT    NOT NULL CHECK (origin IN ('user', 'assistant', 'tool', 'delegation', 'schedule', 'workflow', 'platform')),
    content     TEXT    NOT NULL,
    attachments TEXT    NOT NULL DEFAULT '[]',
    created_at  TEXT    NOT NULL,
    delivery_targets TEXT NOT NULL DEFAULT '[]',
    schedule_run_id TEXT REFERENCES schedule_runs(id) ON DELETE CASCADE,
    attended    INTEGER NOT NULL CHECK (attended IN (0, 1)),
    own_turn INTEGER NOT NULL CHECK (own_turn IN (0, 1)),
    client_id   TEXT,
    requested_model TEXT,
    turn_options TEXT,
    skill_names TEXT NOT NULL DEFAULT '[]',
    -- What the run that handed on this work could use, as a `RunAccess`.
    -- NULL where a person sent it. Every table that keeps work for a later
    -- turn has this column, and the turn that does the work takes it.
    limits_handed_on_json TEXT,
    UNIQUE (session_id, seq)
);

-- message_id remains the request's identity after a veto deletes its message.
CREATE TABLE turn_input_accounts (
    message_id     TEXT PRIMARY KEY NOT NULL,
    batch_turn_id  TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    source         TEXT NOT NULL,
    turn_id        TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    outcome        TEXT NOT NULL CHECK (outcome IN ('awaiting', 'admitted', 'refused', 'requeued')),
    UNIQUE (batch_turn_id, seq)
);

CREATE TABLE turn_queue_channel_messages (
    queued_id TEXT NOT NULL REFERENCES turn_queue(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL UNIQUE REFERENCES channel_inbound_messages(id) ON DELETE CASCADE
);

CREATE TABLE topics (
    id             TEXT NOT NULL PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    description    TEXT NOT NULL DEFAULT '',
    slug           TEXT NOT NULL DEFAULT '',
    is_general     INTEGER NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '[]'
);

CREATE UNIQUE INDEX idx_topics_slug ON topics(slug);

CREATE UNIQUE INDEX idx_topics_single_general
        ON topics(is_general) WHERE is_general = 1;

CREATE TABLE devices (
    device_id              TEXT NOT NULL PRIMARY KEY,
    label                TEXT,
    kind                 TEXT NOT NULL,
    shared_token         TEXT NOT NULL,
    workspace_root       TEXT NOT NULL,
    workspace_roots_json TEXT NOT NULL DEFAULT '[]',
    capabilities_json    TEXT NOT NULL,
    registered_at        TEXT NOT NULL
);

CREATE TABLE workspace_attachments (
    id               TEXT NOT NULL PRIMARY KEY,
    topic_id         TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    label            TEXT NOT NULL,
    path             TEXT NOT NULL,
    permissions_json TEXT NOT NULL,
    is_trusted       INTEGER NOT NULL DEFAULT 0,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    canonical_path TEXT NOT NULL DEFAULT '',
    is_missing INTEGER NOT NULL DEFAULT 0,
    is_default INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_workspace_attachments_topic_id
        ON workspace_attachments(topic_id);

CREATE UNIQUE INDEX idx_workspace_attachments_topic_path
        ON workspace_attachments(topic_id, path);

CREATE TABLE sessions (
    id         TEXT NOT NULL PRIMARY KEY,
    topic_id TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    agent_id   TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    metadata_json TEXT,
    dispatch_bounds_json TEXT NOT NULL DEFAULT '{}',
    delegated_selection_json TEXT,
    active_workspace_attachment_id TEXT REFERENCES workspace_attachments(id) ON DELETE SET NULL,
    -- The catalogue key of the session's model. A key and never an alias: an
    -- alias can come to name another model, and a key names the one model
    -- it was the key of.
    selected_model_id TEXT,
    origin_kind TEXT NOT NULL DEFAULT 'direct',
    origin_source_id TEXT,
    archived_at TEXT,
    permission_preset TEXT,
    -- Whether what the session's agent would change waits for the person's
    -- yes. Taken with the preset, and says nothing while there is none.
    ask_before_changes INTEGER NOT NULL DEFAULT 0 CHECK (ask_before_changes IN (0, 1)),
    -- A model chosen for the session by a name that was no one model's:
    -- an alias no offered model had, or one that several had. It is kept as
    -- it was given, for the person to read, and is never looked up in the
    -- catalogue, so it cannot come to name a model nobody chose. Choosing a
    -- model for the session clears it.
    unmatched_model_choice TEXT,
    CHECK (unmatched_model_choice IS NULL OR selected_model_id IS NULL)
);

CREATE INDEX idx_sessions_topic_id ON sessions(topic_id);

CREATE INDEX idx_sessions_agent_id   ON sessions(agent_id);

CREATE TABLE channel_link_codes (
    code TEXT NOT NULL PRIMARY KEY,
    integration TEXT NOT NULL,
    topic_id TEXT,
    agent_id TEXT,
    home_target_json TEXT,
    expires_at TEXT NOT NULL
);

CREATE TABLE channel_links (
    integration      TEXT NOT NULL,
    account          TEXT NOT NULL,
    conversation     TEXT NOT NULL,
    topic_id         TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    agent_id         TEXT NOT NULL,
    session_id       TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    home_target_json TEXT,
    linked_at        TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    PRIMARY KEY (integration, account, conversation)
);

CREATE INDEX idx_channel_links_topic_id
        ON channel_links(topic_id);

CREATE INDEX idx_channel_links_session_id
        ON channel_links(session_id);

-- Inbound link commands committed alongside the poll cursor so a shutdown
-- cannot lose an acknowledged command. Stores only the SHA-384 hex digest of
-- the link code until the command is decided, never the code itself.
CREATE TABLE pending_channel_link_commands (
    id           TEXT NOT NULL PRIMARY KEY,
    integration  TEXT NOT NULL,
    account      TEXT NOT NULL,
    conversation TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    code_digest  TEXT,
    outcome      TEXT CHECK (outcome IN ('linked', 'invalid')),
    sending      INTEGER NOT NULL DEFAULT 0 CHECK (sending IN (0, 1)),
    received_at  TEXT NOT NULL,
    UNIQUE (integration, account, external_id)
);

CREATE TABLE schedules (
    id             TEXT NOT NULL PRIMARY KEY,
    message        TEXT NOT NULL,
    status         TEXT NOT NULL,
    kind           TEXT NOT NULL,
    expression     TEXT NOT NULL,
    session_policy TEXT NOT NULL,
    topic_id       TEXT REFERENCES topics(id) ON DELETE CASCADE,
    agent_id       TEXT,
    session_id     TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    -- Provenance: 'user' or 'agent'. creator_agent_id names the agent
    -- for agent-created schedules, and is NULL for user-created ones.
    creator_kind     TEXT NOT NULL,
    creator_agent_id TEXT,
    delivery_json  TEXT NOT NULL,
    gate_model     TEXT,
    gate_criteria  TEXT,
    gate_observations TEXT,
    limits_handed_on_json TEXT,
    -- The script each run starts with, as JSON, and NULL where there is none.
    script_json    TEXT,
    -- A deleted topic agent may not be replaced by a global namesake.
    requires_topic_agent INTEGER NOT NULL DEFAULT 0 CHECK (requires_topic_agent IN (0, 1)),
    next_run_at    TEXT,
    last_run_at    TEXT,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL
);

CREATE INDEX idx_schedules_next_run
        ON schedules(status, next_run_at);

CREATE INDEX idx_schedules_session_id
        ON schedules(session_id);

-- Independent of run retention and of other unresolved problems.
CREATE TABLE schedule_notices_sent (
    schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
    trouble TEXT NOT NULL CHECK (trouble IN ('script_failed', 'agent_missing', 'agent_failed')),
    PRIMARY KEY (schedule_id, trouble)
);

CREATE TABLE schedule_runs (
    id             TEXT NOT NULL PRIMARY KEY,
    schedule_id    TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
    trigger_kind   TEXT NOT NULL,
    state          TEXT NOT NULL,
    skip_reason    TEXT,
    scheduled_for  TEXT,
    session_id     TEXT,
    turn_id        TEXT,
    gate_model     TEXT,
    gate_verdict   TEXT,
    gate_reasoning TEXT,
    -- Which unresolved problem this run tried to report. Cleared when
    -- it ends, so retrying an old notice cannot silence a new incident.
    active_notice  TEXT CHECK (active_notice IN ('script_failed', 'agent_missing', 'agent_failed')),
    -- The script as this run ran it and what came of it, as JSON.
    script_json    TEXT,
    -- The schedule's instructions and destinations as authorised when this run began.
    instructions   TEXT,
    delivery_json  TEXT,
    output_text    TEXT,
    sending_notice INTEGER NOT NULL DEFAULT 0 CHECK (sending_notice IN (0, 1)),
    delivery_interruption TEXT,
    error_message  TEXT,
    created_at     TEXT NOT NULL,
    started_at     TEXT,
    completed_at   TEXT
);

CREATE INDEX idx_schedule_runs_schedule_id
        ON schedule_runs(schedule_id, created_at);

CREATE INDEX idx_schedule_runs_state
        ON schedule_runs(schedule_id, state);

CREATE UNIQUE INDEX idx_schedule_runs_one_active
        ON schedule_runs(schedule_id)
        WHERE state IN ('pending', 'running');

CREATE TABLE threads (
    id         TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    agent_id   TEXT NOT NULL,
    state      TEXT NOT NULL DEFAULT 'idle',
    -- The conversation a maker's program keeps of this thread, as a
    -- `ProgramConversation`.
    program_conversation_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_threads_session_id ON threads(session_id);

CREATE INDEX idx_threads_agent_id   ON threads(agent_id);

CREATE TABLE turns (
    id                 TEXT    NOT NULL PRIMARY KEY,
    thread_id          TEXT    NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    agent_id           TEXT    NOT NULL,
    user_input         TEXT,
    assistant_response TEXT,
    input_tokens       INTEGER,
    output_tokens      INTEGER,
    state              TEXT    NOT NULL DEFAULT 'pending',
    created_at         TEXT    NOT NULL,
    completed_at       TEXT,
    attended           INTEGER NOT NULL DEFAULT 0,
    delivery_targets   TEXT NOT NULL DEFAULT '[]',
    -- From accepting chat input until its replies have destinations.
    reply_pending      TEXT CHECK (reply_pending IN ('all', 'refused')),
    automation_owned   INTEGER NOT NULL DEFAULT 0,
    resume_delegation  INTEGER NOT NULL DEFAULT 0,
    client_id          TEXT,
    -- The turn's whole cost, and what is known of it: the total is absent
    -- where any call of the turn has no known price.
    cost_microcents INTEGER,
    known_cost_microcents INTEGER,
    -- Whether nothing more can be charged to the turn, its hooks included.
    cost_settled INTEGER NOT NULL DEFAULT 0,
    structured_output TEXT,
    parent_turn_id TEXT,
    inbound_audit TEXT,
    history_compacted INTEGER NOT NULL DEFAULT 0,
    -- Names in the opening context, kept with the reply on branch copies.
    loaded_skills TEXT,
    delegated_input_tokens INTEGER,
    delegated_output_tokens INTEGER,
    isolation_kind TEXT,
    isolation_detail TEXT,
    failure_message TEXT,
    provider_failure_json TEXT,
    -- Provider refusals and truncated replies have their own transcript accounts.
    provider_ending_reason TEXT,
    branch_source_turn_id TEXT,
    step_failure_notices TEXT NOT NULL DEFAULT '[]',
    limits_handed_on_json TEXT
);

CREATE INDEX idx_turns_thread_id ON turns(thread_id);

CREATE INDEX idx_turns_agent_id  ON turns(agent_id);

CREATE INDEX idx_turns_reply_pending ON turns(reply_pending) WHERE reply_pending IS NOT NULL;

CREATE INDEX idx_turns_state     ON turns(state);

CREATE UNIQUE INDEX idx_turns_one_in_flight_per_thread
        ON turns(thread_id)
        WHERE state IN ('pending', 'processing', 'awaiting_approval', 'delegating');

CREATE TABLE channel_inbound_messages (
    id             TEXT NOT NULL PRIMARY KEY,
    integration    TEXT NOT NULL,
    account        TEXT NOT NULL,
    conversation   TEXT NOT NULL,
    external_id    TEXT NOT NULL,
    sender         TEXT NOT NULL,
    content        TEXT NOT NULL,
    state          TEXT NOT NULL CHECK (state IN ('pending', 'presented', 'discarded')),
    discard_reason TEXT,
    turn_id        TEXT,
    received_at    TEXT NOT NULL,
    presented_at   TEXT,
    sent_at        TEXT,
    external_message_id INTEGER,
    reply_to_message_id INTEGER,
    UNIQUE (integration, account, external_id)
);

CREATE INDEX idx_channel_inbound_pending_origin
        ON channel_inbound_messages(state, integration, account, conversation, received_at);

CREATE INDEX idx_channel_inbound_turn_id
        ON channel_inbound_messages(turn_id);

CREATE TABLE channel_cursors (
    integration TEXT NOT NULL,
    account     TEXT NOT NULL,
    cursor      TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    PRIMARY KEY (integration, account)
);

-- What each destination of a schedule's run has received, written before
-- each message goes out and again once it is answered. A row left at
-- 'sending' by a stopped gateway may have arrived. `received_bytes` counts
-- the start of `content` that is known to have arrived.
CREATE TABLE schedule_deliveries (
    run_id         TEXT NOT NULL REFERENCES schedule_runs(id) ON DELETE CASCADE,
    position       INTEGER NOT NULL,
    session_id     TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    turn_id        TEXT REFERENCES turns(id) ON DELETE SET NULL,
    target_json    TEXT NOT NULL,
    content        TEXT NOT NULL,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    status         TEXT NOT NULL CHECK (status IN (
                       'waiting', 'sending', 'sent', 'not_sent', 'failed', 'uncertain')),
    error          TEXT,
    updated_at     TEXT NOT NULL,
    PRIMARY KEY (run_id, position)
);

-- Keep only the return addresses of a message deleted while queued.
CREATE TABLE discarded_chat_inputs (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    targets TEXT NOT NULL,
    message_ids TEXT NOT NULL
);

-- A reply leaves here in the same transaction that logs the receipt.
-- Outlives its conversation or turn so a prepared reply still finishes
-- sending once, while settling with empty text once detached.
CREATE TABLE pending_chat_deliveries (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    turn_id TEXT REFERENCES turns(id) ON DELETE SET NULL,
    schedule_id TEXT,
    target_json TEXT NOT NULL,
    content TEXT NOT NULL,
    sending INTEGER NOT NULL DEFAULT 0 CHECK (sending IN (0, 1))
);

CREATE TABLE delivery_records (
    id           TEXT NOT NULL PRIMARY KEY,
    session_id   TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    run_id       TEXT REFERENCES schedule_runs(id) ON DELETE SET NULL,
    -- A schedule's receipts can outlive its run.
    scheduled    INTEGER NOT NULL DEFAULT 0 CHECK (scheduled IN (0, 1)),
    turn_id      TEXT REFERENCES turns(id) ON DELETE SET NULL,
    target_json  TEXT NOT NULL,
    content      TEXT NOT NULL,
    status       TEXT NOT NULL CHECK (status IN ('sent', 'failed', 'uncertain', 'not_sent', 'not_delivered')),
    error        TEXT,
    delivered_at TEXT NOT NULL
);

CREATE INDEX idx_delivery_records_session_id
        ON delivery_records(session_id, delivered_at);

CREATE INDEX idx_delivery_records_run_id
        ON delivery_records(run_id, delivered_at);

CREATE TABLE audit_events (
    id           TEXT NOT NULL PRIMARY KEY,
    session_id   TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    entity_kind  TEXT NOT NULL,
    entity_id    TEXT NOT NULL,
    event_kind   TEXT NOT NULL,
    summary      TEXT NOT NULL,
    -- For a shared record only the search keys stay here. Its complete
    -- metadata, before restoring inline images, is shared_bytes bytes.
    metadata_json TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    shared_bytes INTEGER CHECK (shared_bytes > 0)
);

CREATE INDEX idx_audit_events_session_id
        ON audit_events(session_id, created_at);

-- A read of one kind of a session's events goes to them without walking the
-- session's other events: a list of model calls reads the turns an installed
-- program ran this way, among events that are mostly something else.
CREATE INDEX idx_audit_events_session_kind
        ON audit_events(session_id, event_kind);

CREATE INDEX idx_audit_events_entity
        ON audit_events(entity_kind, entity_id, created_at);

CREATE INDEX idx_audit_events_created_at
        ON audit_events(created_at);

-- What an agent did in another conversation, found from its own.
CREATE INDEX idx_audit_events_agent_session
        ON audit_events(json_extract(metadata_json, '$.agent_session_id'));

-- What was done to something of a conversation's, found from it.
CREATE INDEX idx_audit_events_acted_on_session
        ON audit_events(json_extract(metadata_json, '$.acted_on_session_id'));

-- What was recorded of one turn, found from the turn.
CREATE INDEX idx_audit_events_turn
        ON audit_events(json_extract(metadata_json, '$.turn_id'), event_kind);

-- Each provider call's use of its prompt cache: how much of its input the
-- cache served and wrote, and how it fared with the cache it could expect
-- from the earlier requests of its conversation on the same provider and
-- model. `call_id` is the call's `completion` audit event where it has one;
-- a call a native harness made inside a turn has an id of its own. `model` is
-- empty where the harness did not say which model served the call.
CREATE TABLE prompt_cache_observations (
    call_id TEXT NOT NULL PRIMARY KEY,
    observed_at TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model TEXT NOT NULL,
    session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    turn_id TEXT,
    input_tokens INTEGER CHECK (input_tokens >= 0),
    cache_read_tokens INTEGER CHECK (cache_read_tokens >= 0),
    cache_write_tokens INTEGER CHECK (cache_write_tokens >= 0),
    cache_write_long_tokens INTEGER CHECK (cache_write_long_tokens >= 0),
    output_tokens INTEGER CHECK (output_tokens >= 0),
    verdict TEXT NOT NULL CHECK (verdict IN (
        'served', 'partly_served', 'missed', 'lapsed', 'changed', 'nothing_to_read',
        'unreported'
    )),
    changed_at TEXT,
    wait_ms INTEGER CHECK (wait_ms >= 0),
    expected_tokens INTEGER CHECK (expected_tokens >= 0),
    stated_lifetime_seconds INTEGER CHECK (stated_lifetime_seconds >= 0)
);

CREATE INDEX idx_prompt_cache_observations_observed
        ON prompt_cache_observations(observed_at);

-- A list of an installed program's turns reads what the program reported of
-- the calls each made.
CREATE INDEX idx_prompt_cache_observations_turn
        ON prompt_cache_observations(turn_id);

-- What a list of model calls shows of each call the gateway made. The call's
-- `completion` audit event (`event_id`) holds everything the call was sent
-- and returned; these few facts of it are kept apart, so that a list and its
-- totals are read without that.
CREATE TABLE model_calls (
    event_id TEXT NOT NULL PRIMARY KEY REFERENCES audit_events(id) ON DELETE CASCADE,
    session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    ended_at TEXT NOT NULL,
    turn_id TEXT,
    purpose TEXT,
    model TEXT NOT NULL,
    outcome TEXT NOT NULL,
    input_tokens INTEGER CHECK (input_tokens >= 0),
    output_tokens INTEGER CHECK (output_tokens >= 0),
    cache_read_tokens INTEGER CHECK (cache_read_tokens >= 0),
    cache_write_tokens INTEGER CHECK (cache_write_tokens >= 0),
    cache_write_long_tokens INTEGER CHECK (cache_write_long_tokens >= 0),
    cache_verdict TEXT,
    cost_usd REAL,
    duration_ms INTEGER CHECK (duration_ms >= 0),
    -- Whether the request may have reached its endpoint, and been charged for.
    sent INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX idx_model_calls_session
        ON model_calls(session_id, ended_at);

CREATE TABLE audit_payloads (
    digest TEXT NOT NULL PRIMARY KEY,
    base64 TEXT NOT NULL,
    size   INTEGER NOT NULL CHECK (size >= 0)
);

CREATE TABLE audit_payload_refs (
    event_id    TEXT NOT NULL REFERENCES audit_events(id) ON DELETE CASCADE,
    pointer     TEXT NOT NULL,
    byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
    digest      TEXT NOT NULL REFERENCES audit_payloads(digest),
    media_type  TEXT NOT NULL,
    padding     INTEGER NOT NULL CHECK (padding BETWEEN 0 AND 2),
    PRIMARY KEY (event_id, pointer, byte_offset)
);

CREATE INDEX idx_audit_payload_refs_digest ON audit_payload_refs(digest);

CREATE TRIGGER trg_audit_payload_released
    AFTER DELETE ON audit_payload_refs
    BEGIN
        DELETE FROM audit_payloads WHERE digest = OLD.digest
            AND NOT EXISTS (SELECT 1 FROM audit_payload_refs WHERE digest = OLD.digest);
    END;

CREATE TABLE messages (
    workflow_run_id TEXT,
    id           TEXT    NOT NULL PRIMARY KEY,
    client_id    TEXT,
    thread_id    TEXT    NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    role         TEXT    NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool')),
    -- Who authored the row: a person, the model, a tool, or the platform
    -- path that composed it. Keyed by the UI's author label; a row with
    -- no recorded origin is refused rather than guessed from its role.
    origin       TEXT    NOT NULL CHECK (origin IN ('user', 'assistant', 'tool', 'delegation', 'schedule', 'workflow', 'platform')),
    -- Whether the row was handed to the agent as material produced
    -- elsewhere (a delegated agent's result, a platform notice) rather
    -- than typed or addressed to it. The history rebuild frames delivered
    -- rows for the model; views show the content as stored either way.
    delivered    INTEGER NOT NULL DEFAULT 0,
    transcript_only INTEGER NOT NULL DEFAULT 0 CHECK (transcript_only IN (0, 1)),
    -- An inherited input follows its original message until admission settles.
    branch_input_source_id TEXT REFERENCES messages(id) ON DELETE CASCADE,
    content      TEXT    NOT NULL,
    -- Content parts submitted beside the text, as a JSON array of the
    -- client wire's tagged attachment values; '[]' for text-only rows.
    attachments  TEXT    NOT NULL DEFAULT '[]',
    position     INTEGER NOT NULL,
    agent_id     TEXT    NOT NULL,
    tool_call_id TEXT,
    tool_name    TEXT,
    created_at   TEXT    NOT NULL,
    turn_id TEXT REFERENCES turns(id) ON DELETE SET NULL
);

CREATE INDEX idx_messages_thread_id ON messages(thread_id);

CREATE INDEX idx_messages_agent_id  ON messages(agent_id);

CREATE INDEX idx_messages_branch_input_source ON messages(branch_input_source_id)
    WHERE branch_input_source_id IS NOT NULL;

CREATE UNIQUE INDEX idx_messages_thread_position
        ON messages(thread_id, position);

CREATE TABLE tool_calls (
        settled_at TEXT,
        admitted_tool TEXT,
        admitted_arguments TEXT,
        execution TEXT,
        model_result TEXT,
        provider_round INTEGER NOT NULL DEFAULT 0,
        display_summary TEXT,
        id             TEXT    NOT NULL PRIMARY KEY,
        turn_id        TEXT    NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
        call_id        TEXT    NOT NULL,
        tool           TEXT    NOT NULL,
        arguments      TEXT    NOT NULL,
        agent_id       TEXT    NOT NULL,
        result         TEXT,
        status         TEXT,
        duration_ms    INTEGER,
        truncated      INTEGER NOT NULL DEFAULT 0,
	        total_bytes    INTEGER,
	        position       INTEGER NOT NULL,
        parent_call_id TEXT,
        created_at     TEXT    NOT NULL
    );

CREATE INDEX idx_tool_calls_turn_id  ON tool_calls(turn_id);

CREATE INDEX idx_tool_calls_call_id  ON tool_calls(call_id);

CREATE INDEX idx_tool_calls_agent_id ON tool_calls(agent_id);

CREATE TABLE workflow_scripts (
    id                  TEXT NOT NULL PRIMARY KEY,
    topic_id            TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    name                TEXT NOT NULL,
    description         TEXT NOT NULL,
    delivery_grant_json TEXT,
    captured_sources_grant INTEGER NOT NULL DEFAULT 0,
    authoring_session_id TEXT,
    limits_handed_on_json TEXT,
    -- The conversations whose agents last wrote it, each with the preset it
    -- had then. No run of it is freer than any of them is now.
    held_by_json        TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE (topic_id, name)
);

CREATE TABLE workflow_script_versions (
    id         TEXT NOT NULL PRIMARY KEY,
    script_id  TEXT NOT NULL REFERENCES workflow_scripts(id) ON DELETE CASCADE,
    version    INTEGER NOT NULL,
    source     TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (script_id, version)
);

-- A summary stays as written. Its account may finish later, so a cut
-- through the conversation must be able to keep just the summary.
CREATE TABLE conversation_stretches (
    thread_id          TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    sequence           INTEGER NOT NULL CHECK (sequence > 0),
    turn_id            TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round              INTEGER NOT NULL CHECK (round >= 0),
    summary            TEXT NOT NULL CHECK (trim(summary) <> ''),
    reason             TEXT NOT NULL,
    written_at         TEXT NOT NULL,
    account            TEXT,
    account_written_at TEXT,
    CHECK ((account IS NULL) = (account_written_at IS NULL)),
    CHECK (account IS NULL OR (sequence > 1 AND trim(account) <> '')),
    PRIMARY KEY (thread_id, sequence)
);

CREATE INDEX idx_conversation_stretches_turn ON conversation_stretches(turn_id);

-- A message or tool round can belong to only one stretch in a thread.
CREATE TABLE conversation_stretch_records (
    thread_id TEXT NOT NULL,
    sequence  INTEGER NOT NULL,
    position  INTEGER NOT NULL,
    record_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, sequence, position),
    UNIQUE (thread_id, record_id),
    FOREIGN KEY (thread_id, sequence)
        REFERENCES conversation_stretches(thread_id, sequence) ON DELETE CASCADE
);

-- A turn's context report as it was assembled. The entries its lists have
-- gained since, or that have changed, are in context_report_entries, and
-- a reader puts them in their place. An older release kept them all here.
CREATE TABLE context_snapshots (
    turn_id     TEXT NOT NULL PRIMARY KEY REFERENCES turns(id) ON DELETE CASCADE,
    report_json TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    shared_bytes INTEGER CHECK (shared_bytes IS NULL OR (shared_bytes > 0 AND report_json = '')),
    -- Whether the report has yet to have its last write, which takes out of it
    -- every value registered as a secret while its turn ran. One a gateway
    -- leaves so as it stops can hold a value it had no time to take out, and
    -- stays so until every stored login could be read.
    unfinished  INTEGER NOT NULL DEFAULT 0 CHECK (unfinished IN (0, 1))
);

CREATE INDEX idx_context_snapshots_unfinished ON context_snapshots(turn_id) WHERE unfinished;

-- One entry of a list that grows while the turn runs, such as a request its
-- model was sent. Each is written by itself, so that recording a request
-- costs what that request does however long the turn has been.
CREATE TABLE context_report_entries (
    id         INTEGER PRIMARY KEY,
    turn_id    TEXT NOT NULL REFERENCES context_snapshots(turn_id) ON DELETE CASCADE,
    list       TEXT NOT NULL CHECK (list IN ('provider_attempts', 'requests', 'responses',
                                             'reasoning', 'compaction_applied')),
    position   INTEGER NOT NULL CHECK (position >= 0),
    round      INTEGER,
    entry_json TEXT NOT NULL,
    shared_bytes INTEGER CHECK (shared_bytes IS NULL OR (shared_bytes > 0 AND entry_json = '')),
    UNIQUE (turn_id, list, position)
);

-- A document belongs to one event, snapshot or report entry. Its short
-- integer key keeps each occurrence of an unchanged stretch of conversation cheap.
CREATE TABLE record_documents (
    id       INTEGER PRIMARY KEY,
    event_id TEXT UNIQUE REFERENCES audit_events(id) ON DELETE CASCADE,
    turn_id  TEXT UNIQUE REFERENCES context_snapshots(turn_id) ON DELETE CASCADE,
    entry_id INTEGER UNIQUE REFERENCES context_report_entries(id) ON DELETE CASCADE,
    CHECK ((event_id IS NOT NULL) + (turn_id IS NOT NULL) + (entry_id IS NOT NULL) = 1)
);

CREATE TABLE record_chunks (
    id      INTEGER PRIMARY KEY,
    digest  BLOB NOT NULL UNIQUE,
    content BLOB NOT NULL
);

CREATE TABLE record_parts (
    document_id INTEGER NOT NULL REFERENCES record_documents(id) ON DELETE CASCADE,
    byte_offset INTEGER NOT NULL CHECK (byte_offset >= 0),
    chunk_id    INTEGER NOT NULL REFERENCES record_chunks(id),
    PRIMARY KEY (document_id, byte_offset)
) WITHOUT ROWID;

CREATE INDEX idx_record_parts_chunk ON record_parts(chunk_id);

CREATE TRIGGER trg_record_chunk_released
    AFTER DELETE ON record_parts
    BEGIN
        DELETE FROM record_chunks WHERE id = OLD.chunk_id
            AND NOT EXISTS (SELECT 1 FROM record_parts WHERE chunk_id = OLD.chunk_id);
    END;

-- What a turn's requests opened with ahead of the conversation, where the
-- turn sent it for the first time, and what the turn told the model had
-- changed since. A conversation goes on opening as its latest `opening_json`
-- says, with the changes told by that turn and the turns after it standing in
-- its messages. A turn that did neither has no row.
CREATE TABLE turn_openings (
    turn_id      TEXT NOT NULL PRIMARY KEY REFERENCES turns(id) ON DELETE CASCADE,
    opening_json TEXT CHECK (json_valid(opening_json)),
    -- Why the turn opened afresh.
    opened_for   TEXT,
    changes_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(changes_json)),
    -- The words the changes were told in, sent again with the turn's message.
    told_text    TEXT,
    -- What the turn's instructions drew on that the person can take away
    -- again: their folders by path, and their reference material by id. A
    -- later turn with one of these no longer its own sends none of this again.
    lent_json    TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(lent_json)),
    CHECK ((opening_json IS NULL) = (opened_for IS NULL))
);

-- Each definition of a tool that an opening sent, by the digest the opening
-- names it by. Many conversations send the same one, so it is held once.
CREATE TABLE sent_tool_definitions (
    digest          TEXT NOT NULL PRIMARY KEY,
    definition_json TEXT NOT NULL CHECK (json_valid(definition_json))
);

CREATE TABLE active_skills (
    session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    skill_name    TEXT NOT NULL,
    activated_at  TEXT NOT NULL,
    PRIMARY KEY (session_id, skill_name)
);

-- A person's choice to switch a skill on or off for the install. A skill
-- with no row is as it is declared: a shipped skill as Swage ships it, an
-- authored skill on. A row's write shares a transaction with the audit event
-- recording it.
CREATE TABLE skill_switches (
    skill_name  TEXT    NOT NULL PRIMARY KEY,
    switched_on INTEGER NOT NULL CHECK (switched_on IN (0, 1)),
    changed_at  TEXT    NOT NULL
);

CREATE TABLE approval_requests (
    id              TEXT NOT NULL PRIMARY KEY,
    -- QuestionOwner in its protocol representation. Each parent key follows
    -- its own lifetime, including a reply that has no originating turn.
    owner           TEXT NOT NULL CHECK (json_valid(owner)),
    turn_id         TEXT GENERATED ALWAYS AS (json_extract(owner, '$.turn_id'))
                    REFERENCES turns(id) ON DELETE CASCADE,
    reply_message_id TEXT GENERATED ALWAYS AS (json_extract(owner, '$.reply_action.message_id'))
                    REFERENCES messages(id) ON DELETE CASCADE,
    owner_session_id TEXT GENERATED ALWAYS AS (json_extract(owner, '$.session_id'))
                    REFERENCES sessions(id) ON DELETE CASCADE,
    agent_id        TEXT NOT NULL,
    -- What the person is asked to allow, and the scopes an allowing answer
    -- may be given: a QuestionSubject and a list of AnswerScope, as JSON
    -- (swage-protocol, client/question.rs). A question withdrawn because it
    -- asks for nothing any more offers none, so it cannot be allowed later.
    subject         TEXT NOT NULL,
    offered         TEXT NOT NULL,
    -- Freeze the other subjects offered for a remembered yes in the order
    -- shown. Questions carried from earlier releases offered none.
    alternatives    TEXT NOT NULL DEFAULT '[]' CHECK (json_type(alternatives) = 'array'),
    alternative     INTEGER CHECK (alternative IS NULL OR
                    (state = 'approved' AND alternative >= 0 AND alternative < json_array_length(alternatives))),
    tool_name       TEXT,
    tool_arguments  TEXT,
    hook_name       TEXT,
    prompt          TEXT NOT NULL,
    context         TEXT,
    state           TEXT NOT NULL DEFAULT 'pending',
    timeout_at      TEXT,
    timeout_policy  TEXT NOT NULL,
    decision_reason TEXT,
    created_at      TEXT NOT NULL,
    decided_at      TEXT,
    -- Where the question was asked, a QuestionPlace as JSON, kept where the
    -- session alone does not say it: work a session does for a schedule or a
    -- task, or that another session did for it.
    place           TEXT CHECK (place IS NULL OR json_valid(place)),
    -- When the work took up a yes that nothing was waiting on when it was
    -- given: a question that belongs to its session is answered for one
    -- time, and the work it was asked for uses that once.
    used_at         TEXT,
    -- When the person ended the yes, by forgetting it or by having what it
    -- allowed wait for a new one. Work that had taken it up can no longer
    -- give it back to be used.
    ended_at        TEXT,
    -- How far the yes to a question that belongs to its session reaches, an
    -- AnswerScope as the wire names it.
    allowed_for     TEXT,
    -- Set in the write that settles such a question: its work is still to be
    -- told and taken up, or the change it asked about to be put back.
    -- Cleared once that is done, so a gateway that starts does what the one
    -- before it had not.
    follow_up_due   INTEGER NOT NULL DEFAULT 0 CHECK (follow_up_due IN (0, 1)),
    -- SHA-384 digest of the canonical unmasked (tool_name, tool_arguments), so
    -- two calls differing only in which stored secret they hold never match as
    -- one while keeping secret values out of storage.
    call_digest     TEXT,
    -- Short monotonic speakable number for referencing this question in linked
    -- chats without reusing codes across restarts or deletions.
    chat_code       INTEGER,
    CHECK (allowed_for IS NULL OR state = 'approved'),
    CHECK (follow_up_due = 0 OR (state <> 'pending' AND owner_session_id IS NOT NULL)),
    CHECK (used_at IS NULL OR (state = 'approved' AND owner_session_id IS NOT NULL)),
    CHECK (ended_at IS NULL OR used_at IS NOT NULL),
    CHECK ((turn_id IS NOT NULL) + (reply_message_id IS NOT NULL) + (owner_session_id IS NOT NULL) = 1),
    CHECK ((reply_message_id IS NOT NULL) = (json_extract(owner, '$.reply_action.invocation_id') IS NOT NULL))
);

CREATE TABLE chat_code_sequence (
    id INTEGER PRIMARY KEY AUTOINCREMENT
);

CREATE TABLE approval_chat_deliveries (
    approval_id  TEXT NOT NULL REFERENCES approval_requests(id) ON DELETE CASCADE,
    integration  TEXT NOT NULL,
    account      TEXT NOT NULL,
    conversation TEXT NOT NULL,
    started_at   TEXT,
    sent_at      TEXT NOT NULL,
    delivery_status TEXT NOT NULL DEFAULT 'delivered' CHECK (delivery_status IN ('delivered', 'uncertain')),
    external_message_ids TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(external_message_ids)),
    -- The part awaiting a receipt. A native reply can supply that receipt.
    pending_part BLOB,
    pending_part_is_last INTEGER NOT NULL DEFAULT 0,
    answered_here INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (approval_id, integration, account, conversation)
);

CREATE UNIQUE INDEX idx_approval_chat_pending_part
    ON approval_chat_deliveries(integration, account, conversation, pending_part)
    WHERE pending_part IS NOT NULL;

CREATE INDEX idx_approval_chat_deliveries_chat
    ON approval_chat_deliveries(integration, account, conversation, sent_at);

-- Resolve the session from the owner for listings, answer scopes and audit.
CREATE VIEW session_questions AS
    SELECT a.*, COALESCE(a.owner_session_id, th.session_id) AS session_id
    FROM approval_requests a
    LEFT JOIN turns t ON t.id = a.turn_id
    LEFT JOIN messages m ON m.id = a.reply_message_id
    LEFT JOIN threads th ON th.id = COALESCE(t.thread_id, m.thread_id);

CREATE INDEX idx_approval_requests_turn_id  ON approval_requests(turn_id);

CREATE INDEX idx_approval_requests_reply_message_id ON approval_requests(reply_message_id);

CREATE INDEX idx_approval_requests_agent_id ON approval_requests(agent_id);

CREATE INDEX idx_approval_requests_state    ON approval_requests(state);

-- What an agent changed of the way the person reaches Swage, a row for each
-- value until the person says whether it stays, somebody sets the value
-- again, or it is put back. A value is one setting of the install, or the
-- model of one conversation; the gateway names it in JSON
-- (`question::keep_change::Way`).
-- A row outlives the question that asks about it, so that a value whose
-- question goes with its conversation is still put back.
CREATE TABLE unsettled_changes (
    value        TEXT NOT NULL,
    -- 1 while the save that makes the change is under way, beside the row of
    -- the changes before it. Left at 1 by a gateway that stopped before it
    -- could ask.
    being_saved  INTEGER NOT NULL DEFAULT 0 CHECK (being_saved IN (0, 1)),
    -- What the value goes back to, and what the agent made it. A key is
    -- named here by its reference and never held.
    was          TEXT NOT NULL CHECK (json_valid(was)),
    made         TEXT NOT NULL CHECK (json_valid(made)),
    -- The conversation the question is put in, which may be gone.
    asked_in     TEXT NOT NULL,
    question_id  TEXT REFERENCES approval_requests(id) ON DELETE SET NULL,
    PRIMARY KEY (value, being_saved),
    CHECK (being_saved = 0 OR question_id IS NULL)
);

CREATE INDEX idx_unsettled_changes_question_id ON unsettled_changes(question_id);

CREATE TABLE agent_messages (
    id                  TEXT PRIMARY KEY,
    topic_id            TEXT,
    expires_at_ms       INTEGER NOT NULL,
    sender_agent_id     TEXT NOT NULL,
    recipient_agent_id  TEXT NOT NULL,
    kind                TEXT NOT NULL,
    correlation_id      TEXT,
    payload             TEXT NOT NULL,
    status              TEXT NOT NULL DEFAULT 'pending',
    failure_reason      TEXT,
    created_at          TEXT NOT NULL,
    delivered_at        TEXT
);

CREATE INDEX idx_agent_messages_pending_deadline
        ON agent_messages(expires_at_ms) WHERE status = 'pending';

CREATE INDEX idx_agent_messages_recipient_status
        ON agent_messages(recipient_agent_id, status);

CREATE INDEX idx_agent_messages_correlation
        ON agent_messages(correlation_id);

CREATE INDEX idx_agent_messages_sender
        ON agent_messages(sender_agent_id);

CREATE INDEX idx_turns_parent_turn_id
        ON turns(parent_turn_id);

-- Every allowing answer the person asked to be remembered, of every kind of
-- question: the one place a remembered answer is kept. `subject` is the
-- QuestionSubject it allows, as JSON. The sessions it applies to are one
-- session (`session_id` set), the sessions of one topic (`topic_id` set), the
-- runs of one schedule, the work done under one task definition, the sessions
-- of one agent, or every session (none of them set); the row goes with its
-- session, topic or schedule.
-- A skill's answer covers the skill in its directory, whatever its files
-- have become; the subject's `digest`, a SHA-384 in 96 hex digits, is the
-- version the person was asked about.
-- `leaves_out` is the work among those sessions the answer does not apply
-- to: a JSON array of session ids, the lineage of the agent that gave the
-- answer in the person's place, that agent's own session first. It is `[]`
-- for an answer the person gave. The ids are kept as given and outlive
-- their sessions, so that what a deleted session started is still left
-- out. The same answer leaving different work out is a different answer,
-- and each is kept.
CREATE TABLE remembered_answers (
    id           TEXT NOT NULL PRIMARY KEY,
    subject      TEXT NOT NULL,
    session_id   TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    topic_id     TEXT REFERENCES topics(id) ON DELETE CASCADE,
    schedule_id  TEXT REFERENCES schedules(id) ON DELETE CASCADE,
    task_id      TEXT,
    agent_id     TEXT,
    leaves_out   TEXT NOT NULL DEFAULT '[]',
    approval_id  TEXT REFERENCES approval_requests(id) ON DELETE SET NULL,
    created_at   TEXT NOT NULL,
    CHECK ((session_id IS NOT NULL) + (topic_id IS NOT NULL) + (schedule_id IS NOT NULL)
           + (task_id IS NOT NULL) + (agent_id IS NOT NULL) <= 1),
    CHECK (json_type(leaves_out) IS 'array'),
    CHECK (json_extract(subject, '$.kind') IS NOT 'skill'
           OR length(json_extract(subject, '$.digest')) = 96)
);

CREATE UNIQUE INDEX idx_remembered_answers_identity
        ON remembered_answers(subject, COALESCE(session_id, ''), COALESCE(topic_id, ''),
                              COALESCE(schedule_id, ''), COALESCE(task_id, ''),
                              COALESCE(agent_id, ''), leaves_out);

CREATE INDEX idx_remembered_answers_session_id ON remembered_answers(session_id);

CREATE INDEX idx_remembered_answers_topic_id ON remembered_answers(topic_id);

CREATE INDEX idx_remembered_answers_schedule_id ON remembered_answers(schedule_id);

CREATE TABLE thread_branches (
    child_thread_id          TEXT NOT NULL PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    parent_thread_id         TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    -- The recorded branch point remains identifiable after its message is removed.
    branched_from_message_id TEXT NOT NULL,
    created_at               TEXT NOT NULL
);

CREATE INDEX idx_thread_branches_parent_thread_id ON thread_branches(parent_thread_id);

CREATE INDEX idx_messages_turn_id ON messages(turn_id);

-- The transition captures the explanation held by the turn at settlement.
-- Some runtimes deliver an explanation after the state has been settled.
-- Keep that as a later event under the same turn.
CREATE TRIGGER trg_turns_state_audit
    AFTER UPDATE OF state, failure_message ON turns
    WHEN OLD.state <> NEW.state OR (
        NEW.state IN ('failed', 'interrupted')
        AND OLD.failure_message IS NULL AND NEW.failure_message IS NOT NULL
    )
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT session_id FROM threads WHERE id = NEW.thread_id),
            'turn',
            NEW.id,
            CASE WHEN OLD.state <> NEW.state THEN 'state_transition' ELSE 'ending_reason_recorded' END,
            CASE WHEN OLD.state <> NEW.state THEN 'turn state ' || OLD.state || ' -> ' || NEW.state
                 ELSE 'turn ending reason recorded' END,
            json_patch(
                json_object(
                    'from_state', OLD.state,
                    'to_state', NEW.state,
                    'thread_id', NEW.thread_id,
                    'agent_id', NEW.agent_id
                ),
                json_object('reason', CASE
                    WHEN NEW.state IN ('failed', 'interrupted') THEN NEW.failure_message
                    WHEN NEW.state IN ('refused', 'incomplete') THEN NEW.provider_ending_reason
                    WHEN NEW.state = 'cancelled' THEN 'A cancellation request stopped the turn.'
                END)
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

-- A queued input refused during admission can acquire a turn that is
-- already failed. Branch copies describe an existing ending.
CREATE TRIGGER trg_turns_insert_failed_audit
    AFTER INSERT ON turns
    WHEN NEW.state = 'failed' AND NEW.failure_message IS NOT NULL AND NEW.branch_source_turn_id IS NULL
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT session_id FROM threads WHERE id = NEW.thread_id),
            'turn',
            NEW.id,
            'state_transition',
            'turn recorded as ' || NEW.state,
            json_object(
                'to_state', NEW.state,
                'thread_id', NEW.thread_id,
                'agent_id', NEW.agent_id,
                'reason', NEW.failure_message
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

-- A question is in the audit trail from the moment it is asked, with what
-- the person was shown and the answers it offered; its settlement follows
-- as a state transition.
CREATE TRIGGER trg_approval_asked_audit
    AFTER INSERT ON approval_requests
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT session_id FROM session_questions WHERE id = NEW.id),
            'approval',
            NEW.id,
            'question_asked',
            'question asked: ' || json_extract(NEW.subject, '$.kind'),
            json_object(
                'owner', json(NEW.owner),
                'topic_id', (
                    SELECT sessions.topic_id FROM session_questions
                    JOIN sessions ON sessions.id = session_questions.session_id
                    WHERE session_questions.id = NEW.id
                ),
                'agent_id', NEW.agent_id,
                'kind', json_extract(NEW.subject, '$.kind'),
                'subject', json(NEW.subject),
                'offered', json(NEW.offered),
                'alternatives', json(NEW.alternatives),
                'tool_name', NEW.tool_name,
                'tool_arguments', json(NEW.tool_arguments),
                'hook_name', NEW.hook_name,
                'prompt', NEW.prompt,
                'context', json(NEW.context),
                'timeout_at', NEW.timeout_at,
                'timeout_policy', NEW.timeout_policy
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TRIGGER trg_approval_state_audit
    AFTER UPDATE OF state ON approval_requests
    WHEN OLD.state <> NEW.state
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT session_id FROM session_questions WHERE id = NEW.id),
            'approval',
            NEW.id,
            'state_transition',
            'approval state ' || OLD.state || ' -> ' || NEW.state,
            json_object(
                'from_state', OLD.state,
                'to_state', NEW.state,
                'owner', json(NEW.owner),
                'topic_id', (
                    SELECT sessions.topic_id FROM session_questions
                    JOIN sessions ON sessions.id = session_questions.session_id
                    WHERE session_questions.id = NEW.id
                ),
                'kind', json_extract(NEW.subject, '$.kind'),
                'subject', json(NEW.subject),
                'alternative', NEW.alternative,
                'decision_reason', COALESCE(NEW.decision_reason, '')
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TRIGGER trg_remembered_answer_audit
    AFTER INSERT ON remembered_answers
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            COALESCE(
                NEW.session_id,
                (
                    SELECT session_id FROM session_questions WHERE id = NEW.approval_id
                )
            ),
            'remembered_answer',
            NEW.id,
            'answer_remembered',
            'answer remembered for ' || CASE
                WHEN NEW.session_id IS NOT NULL THEN 'this session'
                WHEN NEW.topic_id IS NOT NULL THEN 'this topic'
                WHEN NEW.schedule_id IS NOT NULL THEN 'this schedule'
                WHEN NEW.task_id IS NOT NULL THEN 'this task'
                WHEN NEW.agent_id IS NOT NULL THEN 'this agent'
                ELSE 'every session'
            END || CASE
                WHEN NEW.leaves_out = '[]' THEN ''
                ELSE ', leaving out the work of the agent that gave it'
            END,
            json_object(
                'kind', json_extract(NEW.subject, '$.kind'),
                'subject', json(NEW.subject),
                'session_id', NEW.session_id,
                'topic_id', NEW.topic_id,
                'leaves_out', json(NEW.leaves_out),
                'remembered_for', json(CASE
                    WHEN NEW.session_id IS NOT NULL THEN json_object('scope', 'session', 'session_id', NEW.session_id)
                    WHEN NEW.topic_id IS NOT NULL THEN json_object('scope', 'topic', 'topic_id', NEW.topic_id)
                    WHEN NEW.schedule_id IS NOT NULL THEN json_object('scope', 'schedule', 'schedule_id', NEW.schedule_id)
                    WHEN NEW.task_id IS NOT NULL THEN json_object('scope', 'task', 'task_id', NEW.task_id)
                    WHEN NEW.agent_id IS NOT NULL THEN json_object('scope', 'agent', 'agent_id', NEW.agent_id)
                    ELSE json_object('scope', 'everywhere')
                END),
                'approval_id', NEW.approval_id
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TRIGGER trg_schedule_runs_state_audit
    AFTER UPDATE OF state ON schedule_runs
    WHEN OLD.state <> NEW.state
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            -- A retry can finish a retained run after its conversation is gone.
            (SELECT id FROM sessions WHERE id = NEW.session_id),
            'schedule_run',
            NEW.id,
            'state_transition',
            'schedule run state ' || OLD.state || ' -> ' || NEW.state,
            json_object(
                'from_state', OLD.state,
                'to_state', NEW.state,
                'schedule_id', NEW.schedule_id,
                'trigger', NEW.trigger_kind,
                'skip_reason', COALESCE(NEW.skip_reason, ''),
                'gate_verdict', COALESCE(NEW.gate_verdict, ''),
                'turn_id', COALESCE(NEW.turn_id, ''),
                'error_message', COALESCE(NEW.error_message, '')
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TRIGGER trg_delivery_record_audit
    AFTER INSERT ON delivery_records
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            NEW.session_id,
            'delivery_record',
            NEW.id,
            'delivery_recorded',
            'delivery recorded',
            json_object(
                'target', NEW.target_json,
                'content', NEW.content,
                'status', NEW.status,
                'error', COALESCE(NEW.error, '')
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

-- When a turn or thread is deleted on its own, scrub any chat reply text that
-- was already logged in delivery_records and its delivery_recorded audit event
-- before ON DELETE SET NULL clears delivery_records.turn_id.
CREATE TRIGGER trg_turn_delete_clear_chat_delivery_text
    BEFORE DELETE ON turns
    BEGIN
        UPDATE audit_events
        SET metadata_json = json_set(metadata_json, '$.content', '')
        WHERE entity_kind = 'delivery_record'
          AND event_kind = 'delivery_recorded'
          AND entity_id IN (
              SELECT id FROM delivery_records
              WHERE turn_id = OLD.id AND run_id IS NULL
          );
        UPDATE delivery_records
        SET content = ''
        WHERE turn_id = OLD.id AND run_id IS NULL;
    END;

CREATE TRIGGER trg_thread_delete_clear_chat_delivery_text
    BEFORE DELETE ON threads
    BEGIN
        UPDATE audit_events
        SET metadata_json = json_set(metadata_json, '$.content', '')
        WHERE entity_kind = 'delivery_record'
          AND event_kind = 'delivery_recorded'
          AND entity_id IN (
              SELECT dr.id FROM delivery_records dr
              JOIN turns t ON t.id = dr.turn_id
              WHERE t.thread_id = OLD.id AND dr.run_id IS NULL
          );
        UPDATE delivery_records
        SET content = ''
        WHERE run_id IS NULL
          AND turn_id IN (SELECT id FROM turns WHERE thread_id = OLD.id);
    END;

CREATE TRIGGER trg_channel_inbound_state_audit
    AFTER UPDATE OF state ON channel_inbound_messages
    WHEN OLD.state <> NEW.state
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (
                SELECT th.session_id
                FROM turns t
                INNER JOIN threads th ON th.id = t.thread_id
                WHERE t.id = NEW.turn_id
            ),
            'channel_inbound_message',
            NEW.id,
            'state_transition',
            'channel inbound message state ' || OLD.state || ' -> ' || NEW.state,
            json_object(
                'from_state', OLD.state,
                'to_state', NEW.state,
                'integration', NEW.integration,
                'account', NEW.account,
                'conversation', NEW.conversation,
                'external_id', NEW.external_id,
                'turn_id', COALESCE(NEW.turn_id, ''),
                'discard_reason', COALESCE(NEW.discard_reason, '')
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TABLE secrets (
    id                 TEXT NOT NULL PRIMARY KEY,
    name               TEXT NOT NULL,
    material_kind      TEXT NOT NULL,
    -- 'agent' says whose the value is: an agent gave it, or had it generated,
    -- and no one else has given one since. The gateway writes it only for a
    -- secret an agent's call stores. Any other owner is the label its creator
    -- gave.
    owner_kind         TEXT NOT NULL,
    backend_kind       TEXT NOT NULL,
    scope_kind         TEXT NOT NULL,
    scope_id           TEXT,
    reference          TEXT NOT NULL UNIQUE,
    external_reference TEXT,
    metadata_json      TEXT NOT NULL,
    status             TEXT NOT NULL,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    revoked_at         TEXT,
    purpose            TEXT,
    username           TEXT,
    -- The ids of the agents that may use a login, as a JSON list. NULL lets
    -- any agent use it as far as its own permissions go.
    agents_json        TEXT,
    waits_for_yes      INTEGER NOT NULL DEFAULT 0 CHECK (waits_for_yes IN (0, 1)),
    -- How often the login has been marked to wait for a yes. What a run was
    -- given before a mark ends with it, and is known by an earlier count.
    times_marked       INTEGER NOT NULL DEFAULT 0,
    -- How long the secret is kept: until the date, or until the session or
    -- schedule named here has ended. NULL keeps it until it is removed.
    kept_until_kind    TEXT CHECK (kept_until_kind IN ('date', 'conversation', 'schedule')),
    kept_until         TEXT,
    -- When the secret was found to have reached its end. It stays ended though
    -- what it was kept for goes on again, until it is given another end.
    ended_at           TEXT,
    -- When the value was last read to be used. Kept here as well as in the
    -- audit trail because deleting a conversation deletes its records.
    last_used_at       TEXT,
    CHECK ((kept_until_kind IS NULL) = (kept_until IS NULL)),
    CHECK (ended_at IS NULL OR kept_until IS NOT NULL)
);

CREATE INDEX idx_secrets_scope
        ON secrets(scope_kind, scope_id, created_at);

CREATE INDEX idx_secrets_material_kind
        ON secrets(material_kind, created_at);

CREATE INDEX idx_secrets_status
        ON secrets(status, created_at);

-- The address of a possible value, recorded before the save command starts.
-- A login points to the notice for its current entry in its metadata. The
-- others survive cancellation, replacement and deletion until accounted for.
CREATE TABLE password_store_notices (
    id          TEXT NOT NULL PRIMARY KEY,
    secret_id   TEXT NOT NULL,
    name        TEXT NOT NULL,
    detail      TEXT NOT NULL
);

CREATE TABLE managed_secret_values (
    secret_id       TEXT NOT NULL PRIMARY KEY REFERENCES secrets(id) ON DELETE CASCADE,
    algorithm       TEXT NOT NULL,
    key_source      TEXT NOT NULL,
    nonce_b64       TEXT NOT NULL,
    ciphertext_b64  TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

-- A login an agent asked the person to store: what the agent said of it and
-- what became of the request. The login's value goes straight into `secrets`
-- and is never held here.
CREATE TABLE login_requests (
    id            TEXT NOT NULL PRIMARY KEY,
    session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    -- A missing helper turn must remain distinguishable from a request
    -- made outside a turn. The requesting conversation owns this row.
    turn_id       TEXT,
    -- The name at settlement, until the answer has reached the queue.
    pending_name  TEXT,
    agent_id      TEXT NOT NULL,
    name          TEXT NOT NULL,
    purpose       TEXT NOT NULL,
    material_kind TEXT NOT NULL,
    username      TEXT,
    site          TEXT,
    -- The schedules whose run asked, as a JSON list of ids, so that the reply
    -- still goes where theirs do once their history is cleared.
    schedule_ids_json TEXT NOT NULL DEFAULT '[]',
    -- The authorised delivery routing captured for each schedule when the
    -- request was made. NULL only for rows carried from an earlier release.
    schedule_routing_json TEXT,
    state         TEXT NOT NULL CHECK (state IN ('waiting', 'stored', 'declined')),
    secret_id     TEXT REFERENCES secrets(id) ON DELETE SET NULL,
    created_at    TEXT NOT NULL,
    settled_at    TEXT
);

CREATE INDEX idx_login_answers_pending
        ON login_requests(settled_at) WHERE pending_name IS NOT NULL;

CREATE INDEX idx_login_requests_session
        ON login_requests(session_id, state, created_at);

CREATE INDEX idx_login_requests_turn_id ON login_requests(turn_id);

CREATE INDEX idx_login_requests_secret_id ON login_requests(secret_id);

CREATE TABLE attachments (
    id                TEXT NOT NULL PRIMARY KEY,
    scope_kind        TEXT NOT NULL,
    session_id        TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    topic_id        TEXT REFERENCES topics(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL,
    status            TEXT NOT NULL,
    filename          TEXT NOT NULL,
    mime_type         TEXT NOT NULL,
    content_bytes     BLOB NOT NULL,
    byte_count        INTEGER NOT NULL,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL
);

CREATE INDEX idx_attachments_session_id
        ON attachments(session_id, created_at);

CREATE INDEX idx_attachments_topic_id
        ON attachments(topic_id, created_at);

CREATE TABLE background_jobs (
    id             TEXT NOT NULL PRIMARY KEY,
    kind           TEXT NOT NULL,
    state          TEXT NOT NULL,
    attachment_id  TEXT REFERENCES attachments(id) ON DELETE CASCADE,
    payload_json   TEXT NOT NULL,
    result_json    TEXT,
    error_message  TEXT,
    attempt_count  INTEGER NOT NULL,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    started_at     TEXT,
    completed_at   TEXT
);

CREATE INDEX idx_background_jobs_state
        ON background_jobs(state, updated_at);

CREATE INDEX idx_background_jobs_attachment_id
        ON background_jobs(attachment_id, created_at);

CREATE TABLE materials (
    id                   TEXT NOT NULL PRIMARY KEY,
    scope_kind           TEXT NOT NULL,
    session_id           TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    topic_id           TEXT REFERENCES topics(id) ON DELETE CASCADE,
    source_kind          TEXT NOT NULL,
    source_attachment_id TEXT REFERENCES attachments(id) ON DELETE SET NULL,
    status               TEXT NOT NULL,
    title                TEXT NOT NULL,
    relative_path        TEXT NOT NULL,
    mime_type            TEXT NOT NULL,
    content_text         TEXT NOT NULL,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    archived_at          TEXT
);

CREATE INDEX idx_materials_session_id
        ON materials(session_id, created_at);

CREATE INDEX idx_materials_topic_id
        ON materials(topic_id, created_at);

CREATE UNIQUE INDEX idx_materials_source_attachment_id
        ON materials(source_attachment_id)
        WHERE source_attachment_id IS NOT NULL;

CREATE UNIQUE INDEX idx_workspace_attachments_topic_canonical_path
        ON workspace_attachments(topic_id, canonical_path);

CREATE UNIQUE INDEX idx_workspace_attachments_one_default_per_topic
        ON workspace_attachments(topic_id)
        WHERE is_default = 1;

CREATE INDEX idx_sessions_active_workspace_attachment_id
        ON sessions(active_workspace_attachment_id);

CREATE TABLE source_observations (
    id                TEXT NOT NULL PRIMARY KEY,
    topic_id          TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    origin_url        TEXT,
    origin_local_path TEXT,
    retrieved_at      TEXT NOT NULL,
    body_sha256       TEXT NOT NULL,
    body_bytes        INTEGER NOT NULL,
    media_type        TEXT NOT NULL,
    capture_scope     TEXT,
    created_at        TEXT NOT NULL,
    CHECK (origin_url IS NOT NULL OR origin_local_path IS NOT NULL)
);

CREATE UNIQUE INDEX idx_source_observations_topic_body
        ON source_observations(topic_id, body_sha256);

CREATE INDEX idx_source_observations_topic
        ON source_observations(topic_id, retrieved_at DESC);

CREATE TABLE source_captures (
    id                TEXT NOT NULL PRIMARY KEY,
    observation_id    TEXT NOT NULL REFERENCES source_observations(id) ON DELETE CASCADE,
    topic_id          TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    origin_url        TEXT,
    origin_local_path TEXT,
    capture_scope     TEXT NOT NULL,
    captured_at       TEXT NOT NULL,
    CHECK (origin_url IS NOT NULL OR origin_local_path IS NOT NULL)
);

CREATE UNIQUE INDEX idx_source_captures_scope_origin
        ON source_captures(
            topic_id,
            capture_scope,
            COALESCE(origin_url, ''),
            COALESCE(origin_local_path, '')
        );

CREATE INDEX idx_source_captures_topic_scope
        ON source_captures(topic_id, capture_scope);

CREATE TABLE extraction_derivations (
    id             TEXT NOT NULL PRIMARY KEY,
    observation_id TEXT NOT NULL REFERENCES source_observations(id) ON DELETE CASCADE,
    version        INTEGER NOT NULL,
    extracted_text TEXT NOT NULL,
    extractor      TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    UNIQUE (observation_id, version)
);

CREATE VIRTUAL TABLE extraction_fts USING fts5(
    extracted_text,
    content='extraction_derivations',
    content_rowid='rowid'
);

CREATE TRIGGER trg_extraction_fts_insert
    AFTER INSERT ON extraction_derivations
    BEGIN
        INSERT INTO extraction_fts (rowid, extracted_text)
        VALUES (NEW.rowid, NEW.extracted_text);
    END;

CREATE TRIGGER trg_extraction_fts_delete
    AFTER DELETE ON extraction_derivations
    BEGIN
        INSERT INTO extraction_fts (extraction_fts, rowid, extracted_text)
        VALUES ('delete', OLD.rowid, OLD.extracted_text);
    END;

CREATE TABLE agent_definitions (
    id                    TEXT NOT NULL,
    topic_id              TEXT REFERENCES topics(id) ON DELETE CASCADE,
    display_name          TEXT NOT NULL,
    description           TEXT NOT NULL DEFAULT '',
    instructions          TEXT NOT NULL DEFAULT '',
    model_id              TEXT,
    tool_permissions_json TEXT,
    skills_json           TEXT NOT NULL DEFAULT '[]',
    output_schema_json    TEXT,
    output_max_retries    INTEGER,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    -- 1 where the agent's work is light: a session delegated to it runs on
    -- the Light work model where one is chosen and no model is named.
    light_work            INTEGER NOT NULL DEFAULT 0 CHECK (light_work IN (0, 1)),
    PRIMARY KEY (id, topic_id)
);

CREATE UNIQUE INDEX idx_agent_definitions_global
        ON agent_definitions(id) WHERE topic_id IS NULL;

CREATE INDEX idx_agent_definitions_topic
        ON agent_definitions(topic_id);

CREATE TABLE knowledge_curation_assertions (
    id                    TEXT NOT NULL PRIMARY KEY,
    topic_id              TEXT NOT NULL REFERENCES topics(id),
    observation_id        TEXT NOT NULL REFERENCES source_observations(id),
    kind                   TEXT NOT NULL CHECK (kind IN ('duplicate-of', 'superseded-by', 'stale')),
    target_observation_id TEXT REFERENCES source_observations(id),
    created_at             TEXT NOT NULL,
    CHECK (
        (kind = 'stale' AND target_observation_id IS NULL) OR
        (kind IN ('duplicate-of', 'superseded-by') AND target_observation_id IS NOT NULL)
    ),
    CHECK (target_observation_id IS NULL OR target_observation_id <> observation_id)
);

CREATE INDEX idx_knowledge_curation_observation
        ON knowledge_curation_assertions(observation_id, created_at DESC);

CREATE TRIGGER trg_knowledge_curation_no_update
    BEFORE UPDATE ON knowledge_curation_assertions
    BEGIN
        SELECT RAISE(ABORT, 'knowledge curation assertions are append-only');
    END;

CREATE TRIGGER trg_knowledge_curation_no_delete
    BEFORE DELETE ON knowledge_curation_assertions
    BEGIN
        SELECT RAISE(ABORT, 'knowledge curation assertions are append-only');
    END;

CREATE TABLE knowledge_citations (
    id                 TEXT NOT NULL PRIMARY KEY,
    topic_id           TEXT NOT NULL REFERENCES topics(id),
    observation_id     TEXT NOT NULL,
    derivation_version INTEGER NOT NULL,
    start_offset       INTEGER NOT NULL CHECK (start_offset >= 0),
    end_offset         INTEGER NOT NULL CHECK (end_offset > start_offset),
    quoted_text        TEXT NOT NULL CHECK (length(quoted_text) > 0),
    created_at         TEXT NOT NULL,
    FOREIGN KEY (observation_id, derivation_version)
        REFERENCES extraction_derivations(observation_id, version)
);

CREATE INDEX idx_knowledge_citations_observation
        ON knowledge_citations(observation_id, derivation_version, created_at DESC);

CREATE TRIGGER trg_knowledge_citations_no_update
    BEFORE UPDATE ON knowledge_citations
    BEGIN
        SELECT RAISE(ABORT, 'knowledge citations are append-only');
    END;

CREATE TRIGGER trg_knowledge_citations_no_delete
    BEFORE DELETE ON knowledge_citations
    BEGIN
        SELECT RAISE(ABORT, 'knowledge citations are append-only');
    END;

CREATE UNIQUE INDEX idx_source_observations_id_topic
        ON source_observations(id, topic_id);

CREATE TABLE orientation_cards (
    id                 TEXT NOT NULL PRIMARY KEY,
    topic_id           TEXT NOT NULL REFERENCES topics(id),
    title              TEXT NOT NULL CHECK (length(trim(title)) > 0),
    content            TEXT NOT NULL CHECK (length(trim(content)) > 0),
    authored_by        TEXT NOT NULL CHECK (length(trim(authored_by)) > 0),
    evidence_anchor_id TEXT NOT NULL UNIQUE,
    created_at         TEXT NOT NULL,
    UNIQUE (id, topic_id),
    FOREIGN KEY (evidence_anchor_id, id, topic_id)
        REFERENCES orientation_card_observations(id, card_id, topic_id)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE orientation_card_observations (
    id             TEXT NOT NULL PRIMARY KEY,
    card_id        TEXT NOT NULL,
    topic_id       TEXT NOT NULL,
    observation_id TEXT NOT NULL,
    UNIQUE (id, card_id, topic_id),
    UNIQUE (card_id, observation_id),
    FOREIGN KEY (card_id, topic_id) REFERENCES orientation_cards(id, topic_id)
        DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY (observation_id, topic_id)
        REFERENCES source_observations(id, topic_id)
);

CREATE TABLE orientation_card_lifecycle (
    id                  TEXT NOT NULL PRIMARY KEY,
    card_id             TEXT NOT NULL UNIQUE REFERENCES orientation_cards(id),
    action              TEXT NOT NULL CHECK (action IN ('superseded', 'retired')),
    replacement_card_id TEXT REFERENCES orientation_cards(id),
    actor               TEXT NOT NULL CHECK (length(trim(actor)) > 0),
    created_at          TEXT NOT NULL,
    CHECK ((action = 'superseded' AND replacement_card_id IS NOT NULL)
        OR (action = 'retired' AND replacement_card_id IS NULL)),
    CHECK (replacement_card_id IS NULL OR replacement_card_id <> card_id)
);

CREATE VIRTUAL TABLE orientation_card_fts USING fts5(
    title, content, content='orientation_cards', content_rowid='rowid'
);

CREATE TRIGGER orientation_card_fts_insert AFTER INSERT ON orientation_cards BEGIN
        INSERT INTO orientation_card_fts(rowid, title, content)
        VALUES (new.rowid, new.title, new.content);
    END;

CREATE TRIGGER orientation_cards_no_update BEFORE UPDATE ON orientation_cards BEGIN
        SELECT RAISE(ABORT, 'orientation cards are immutable');
    END;

CREATE TRIGGER orientation_cards_no_delete BEFORE DELETE ON orientation_cards BEGIN
        SELECT RAISE(ABORT, 'orientation cards are append-only');
    END;

CREATE TRIGGER orientation_card_observations_no_update
    BEFORE UPDATE ON orientation_card_observations BEGIN
        SELECT RAISE(ABORT, 'orientation card evidence is immutable');
    END;

CREATE TRIGGER orientation_card_observations_no_delete
    BEFORE DELETE ON orientation_card_observations BEGIN
        SELECT RAISE(ABORT, 'orientation card evidence is append-only');
    END;

CREATE TRIGGER orientation_card_lifecycle_no_update
    BEFORE UPDATE ON orientation_card_lifecycle BEGIN
        SELECT RAISE(ABORT, 'orientation card lifecycle is append-only');
    END;

CREATE TRIGGER orientation_card_lifecycle_no_delete
    BEFORE DELETE ON orientation_card_lifecycle BEGIN
        SELECT RAISE(ABORT, 'orientation card lifecycle is append-only');
    END;

CREATE TABLE workflow_run_acknowledgements (
    run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    consumer TEXT NOT NULL,
    acknowledged_at TEXT NOT NULL,
    PRIMARY KEY (consumer, run_id)
);

CREATE TABLE workflow_run_events (
    id                 TEXT NOT NULL PRIMARY KEY,
    run_id             TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    journal_entry_id   TEXT NOT NULL UNIQUE,
    seq                INTEGER NOT NULL,
    kind               TEXT NOT NULL,
    payload_json       TEXT NOT NULL,
    source_surface     TEXT NOT NULL,
    source_agent_id    TEXT,
    source_session_id  TEXT,
    source_turn_id     TEXT,
    posted_at          TEXT NOT NULL,
    delivered_wake_seq INTEGER,
    delivered_at       TEXT,
    UNIQUE (run_id, seq)
);

CREATE INDEX idx_workflow_run_events_pending
        ON workflow_run_events(run_id, seq)
        WHERE delivered_at IS NULL;

CREATE TABLE "workflow_runs" (
    id                   TEXT NOT NULL PRIMARY KEY,
    topic_id             TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    script_version_id    TEXT REFERENCES workflow_script_versions(id),
    inline_workflow_id   TEXT,
    inline_workflow_name TEXT,
    inline_workflow_version INTEGER,
    carrying_skill       TEXT,
    task                 TEXT,
    source               TEXT,
    source_hash          TEXT NOT NULL,
    args_json            TEXT NOT NULL,
    budget_json          TEXT NOT NULL,
    state                TEXT NOT NULL CHECK (state IN ('running', 'completed', 'failed', 'cancelled', 'interrupted', 'parked')),
    final_output_json    TEXT,
    handover_json        TEXT,
    error_message        TEXT,
    engine_version       TEXT NOT NULL,
    -- Last command recorded when the script header still applied to
    -- every turn. Calls after that position use the opening choices.
    legacy_worker_options_through INTEGER,
    created_at           TEXT NOT NULL,
    completed_at         TEXT,
    parent_run_id        TEXT REFERENCES workflow_runs(id),
    parent_seq           INTEGER,
    dispatch_bound_agent_ids_json TEXT NOT NULL,
    dispatch_bound_task_definition_ids_json TEXT NOT NULL,
    workflow_call_tools_json TEXT,
    models_json TEXT NOT NULL,
    wake_at              TEXT,
    timer_wake_at        TEXT,
    inherited_worker_placement_json TEXT,
    -- The terminal account a run leaves when it ends by any path: the
    -- ending, the partition of its workers, and the completed work
    -- recoverable from a run that never returned. Generic JSON like
    -- every other run blob; the contract lives in `swage-protocol` and
    -- is enforced at the wire boundary.
    terminal_account_json TEXT,
    -- Every gateway interruption the run lived through, as a JSON list
    -- of { detected_at, run_state } entries written by the boot that
    -- found it running or parked with no gateway alive to serve it.
    interruptions_json   TEXT NOT NULL DEFAULT '[]',
    dispatching_session_id TEXT,
    dispatching_turn_id TEXT REFERENCES turns(id) ON DELETE SET NULL,
    limits_handed_on_json TEXT
);

CREATE INDEX idx_messages_workflow_run ON messages(workflow_run_id, thread_id) WHERE workflow_run_id IS NOT NULL;
CREATE INDEX idx_workflow_runs_dispatch_turn ON workflow_runs(dispatching_turn_id) WHERE dispatching_turn_id IS NOT NULL;

CREATE INDEX idx_workflow_runs_topic_created
        ON workflow_runs(topic_id, created_at DESC);

CREATE INDEX idx_workflow_runs_state
        ON workflow_runs(state);

CREATE UNIQUE INDEX idx_workflow_runs_parent_call
        ON workflow_runs(parent_run_id, parent_seq)
        WHERE parent_run_id IS NOT NULL;

CREATE TABLE task_definitions (
    id TEXT PRIMARY KEY,
    instructions TEXT NOT NULL DEFAULT '',
    model_id TEXT,
    tool_permissions_json TEXT,
    output_schema_json TEXT,
    output_max_retries INTEGER,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE session_variables (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    value TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (session_id, name)
);

CREATE TABLE workflow_run_holds (
    id                TEXT NOT NULL PRIMARY KEY,
    run_id            TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    journal_entry_id  TEXT NOT NULL UNIQUE,
    seq               INTEGER NOT NULL,
    content           TEXT NOT NULL,
    verdicts_json     TEXT NOT NULL,
    state             TEXT NOT NULL CHECK (state IN ('open', 'answered', 'closed')),
    verdict           TEXT,
    answer_surface    TEXT,
    answer_agent_id   TEXT,
    answer_session_id TEXT,
    answer_turn_id    TEXT,
    -- What the answerer said beside the verdict, where they said anything.
    answer_note       TEXT,
    raised_at         TEXT NOT NULL,
    answered_at       TEXT,
    UNIQUE (run_id, seq)
);

CREATE INDEX idx_workflow_run_holds_open
        ON workflow_run_holds(run_id, seq)
        WHERE state = 'open';

CREATE TABLE workflow_run_hold_rejections (
    id                TEXT NOT NULL PRIMARY KEY,
    hold_id           TEXT NOT NULL REFERENCES workflow_run_holds(id) ON DELETE CASCADE,
    attempted_verdict TEXT NOT NULL,
    feedback          TEXT NOT NULL,
    source_surface    TEXT NOT NULL,
    source_agent_id   TEXT,
    source_session_id TEXT,
    source_turn_id    TEXT,
    rejected_at       TEXT NOT NULL
);

CREATE INDEX idx_workflow_run_hold_rejections_hold
        ON workflow_run_hold_rejections(hold_id, rejected_at);

CREATE TABLE "workflow_journal" (
    id                TEXT NOT NULL PRIMARY KEY,
    run_id            TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    seq               INTEGER NOT NULL,
    completed_order   INTEGER,
    kind              TEXT NOT NULL CHECK (kind IN ('agent_call', 'worker_placement', 'effect', 'log', 'phase', 'workflow_call', 'timer', 'event', 'await_event', 'gate', 'hold', 'budget', 'terminal_budget', 'captured_sources', 'wind_down', 'worker', 'board')),
    status            TEXT NOT NULL CHECK (status IN ('started', 'completed', 'failed')),
    args_hash         TEXT NOT NULL,
    request_json      TEXT NOT NULL,
    result_json       TEXT,
    terminal_metadata_json TEXT,
    error_message     TEXT,
    effect_kind       TEXT,
    idempotency_key   TEXT,
    target_kind       TEXT,
    started_at        TEXT NOT NULL,
    completed_at      TEXT, dispatch_json TEXT, dispatch_attempts_json TEXT, termination_json TEXT,
    UNIQUE (run_id, seq),
    UNIQUE (run_id, completed_order)
);

CREATE INDEX idx_workflow_journal_run_seq
        ON workflow_journal(run_id, seq);

-- The run owns the board. Only an explicit script command creates one.
CREATE UNIQUE INDEX idx_workflow_journal_run_id ON workflow_journal(run_id, id);

CREATE TABLE workflow_boards (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    opening_id TEXT NOT NULL,
    addressed_turns TEXT NOT NULL CHECK (addressed_turns IN ('next_turn', 'when_idle')),
    FOREIGN KEY (run_id, opening_id) REFERENCES workflow_journal(run_id, id)
);

CREATE TABLE workflow_board_members (
    run_id TEXT NOT NULL REFERENCES workflow_boards(run_id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    address TEXT NOT NULL COLLATE NOCASE,
    responsibility TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('operator', 'workflow', 'worker', 'specialist')),
    worker_id TEXT,
    PRIMARY KEY (run_id, id),
    UNIQUE (run_id, address),
    UNIQUE (run_id, worker_id),
    CHECK ((role = 'worker') = (worker_id IS NOT NULL)),
    FOREIGN KEY (run_id, worker_id) REFERENCES workflow_journal(run_id, id)
);

-- A discussion is rooted at its opening post. Direct messages have no
-- discussion. A retry must also match the original request's contents.
CREATE TABLE workflow_board_posts (
    run_id TEXT NOT NULL REFERENCES workflow_boards(run_id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    author_id TEXT NOT NULL,
    source_json TEXT NOT NULL,
    request_id TEXT NOT NULL,
    intent_hash BLOB NOT NULL,
    discussion_id TEXT,
    reply_to_id TEXT,
    title TEXT,
    body TEXT NOT NULL,
    posted_at TEXT NOT NULL,
    PRIMARY KEY (run_id, id),
    UNIQUE (run_id, seq),
    UNIQUE (run_id, author_id, request_id),
    CHECK ((title IS NOT NULL) = (discussion_id IS id)),
    FOREIGN KEY (run_id, author_id) REFERENCES workflow_board_members(run_id, id),
    FOREIGN KEY (run_id, discussion_id) REFERENCES workflow_board_posts(run_id, id),
    FOREIGN KEY (run_id, reply_to_id) REFERENCES workflow_board_posts(run_id, id)
);

-- Keep who changed a subscription, including an agent acting for the
-- person. The last choice for a discussion and member is the current one.
CREATE TABLE workflow_board_subscriptions (
    seq INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL,
    discussion_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    following INTEGER NOT NULL CHECK (following IN (0, 1)),
    source_json TEXT NOT NULL,
    changed_at TEXT NOT NULL,
    FOREIGN KEY (run_id, discussion_id) REFERENCES workflow_board_posts(run_id, id) ON DELETE CASCADE,
    FOREIGN KEY (run_id, member_id) REFERENCES workflow_board_members(run_id, id)
);
CREATE INDEX idx_board_subscription ON workflow_board_subscriptions(run_id, discussion_id, member_id, seq);

-- Insert with the post, from the followers and explicit targets at send
-- time. The same key identifies work due after a restart. Keep evidence
-- even when a turn fails or its temporary session has been cleared.
CREATE TABLE workflow_board_deliveries (
    run_id TEXT NOT NULL,
    post_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('following', 'mention', 'direct', 'question', 'specialist')),
    task TEXT,
    -- How many board.worker_due events this post has raised while waiting.
    -- A turn that fails before its model is reached leaves the post waiting,
    -- so without a last one a script that goes on would be told for ever.
    wakes INTEGER NOT NULL DEFAULT 0 CHECK (wakes BETWEEN 0 AND 2),
    state TEXT NOT NULL CHECK (state IN ('waiting', 'inbox', 'sent', 'missed')),
    inbox_at TEXT,
    turn_id TEXT,
    notice_only INTEGER CHECK (notice_only IN (0, 1)),
    turn_state TEXT,
    unconfirmed_by TEXT,
    -- What Swage itself put before the worker. A later tool read may upgrade
    -- the receipt without changing what belongs in that earlier turn.
    carried_turn_id TEXT,
    carried_body TEXT,
    carried_whole INTEGER CHECK (carried_whole IN (0, 1)),
    carried_unconfirmed INTEGER NOT NULL DEFAULT 0 CHECK (carried_unconfirmed IN (0, 1)),
    -- Set where the post joined that turn once it was under way: the request
    -- that first carried it, and its place there. Replay puts it back there.
    -- Unset where it came with the turn's task.
    joined_round INTEGER CHECK (joined_round > 0),
    joined_position INTEGER CHECK (joined_position >= 0),
    joined_request TEXT CHECK (json_valid(joined_request)),
    missed_reason TEXT,
    -- The sole answer link. Read in reverse for BoardPostRequest.answers.
    answer_post_id TEXT,
    PRIMARY KEY (run_id, post_id, member_id),
    UNIQUE (run_id, answer_post_id),
    CHECK (answer_post_id IS NULL OR reason IN ('question', 'specialist')),
    CHECK ((reason = 'specialist') = (task IS NOT NULL)),
    CHECK ((state = 'inbox') = (inbox_at IS NOT NULL)),
    CHECK ((state = 'sent') = (turn_id IS NOT NULL)),
    CHECK ((state = 'sent') = (notice_only IS NOT NULL)),
    CHECK ((carried_turn_id IS NULL) = (carried_body IS NULL)),
    CHECK ((carried_turn_id IS NULL) = (carried_whole IS NULL)),
    CHECK (carried_turn_id IS NULL OR state = 'sent'),
    CHECK (joined_round IS NULL OR carried_turn_id IS NOT NULL),
    CHECK ((joined_round IS NULL) = (joined_position IS NULL)),
    CHECK ((joined_round IS NULL) = (joined_request IS NULL)),
    CHECK ((state = 'missed') = (missed_reason IS NOT NULL)),
    FOREIGN KEY (run_id, post_id) REFERENCES workflow_board_posts(run_id, id) ON DELETE CASCADE,
    FOREIGN KEY (run_id, member_id) REFERENCES workflow_board_members(run_id, id),
    FOREIGN KEY (run_id, answer_post_id) REFERENCES workflow_board_posts(run_id, id)
);

CREATE INDEX idx_workflow_board_waiting ON workflow_board_deliveries(run_id, member_id)
    WHERE state = 'waiting';
CREATE INDEX idx_workflow_board_joined ON workflow_board_deliveries(carried_turn_id)
    WHERE joined_round IS NOT NULL;

-- The receipt and the turn can settle in either order. Keep the ending
-- even if the run later removes its temporary worker conversations.
CREATE INDEX idx_board_delivery_turn ON workflow_board_deliveries(turn_id)
    WHERE turn_id IS NOT NULL;
CREATE TRIGGER trg_board_delivery_turn
    AFTER UPDATE OF turn_id ON workflow_board_deliveries
    WHEN NEW.turn_id IS NOT NULL
    BEGIN
        UPDATE workflow_board_deliveries SET turn_state=(SELECT state FROM turns WHERE id=NEW.turn_id)
        WHERE run_id=NEW.run_id AND post_id=NEW.post_id AND member_id=NEW.member_id;
    END;
CREATE TRIGGER trg_board_turn_ending
    AFTER UPDATE OF state ON turns WHEN OLD.state <> NEW.state
    BEGIN
        UPDATE workflow_board_deliveries SET turn_state=NEW.state WHERE turn_id=NEW.id;
    END;

-- A waiting post put before a worker's model and not known to have been
-- answered: with the task a turn opened on, as round 0, or in a request of a
-- turn under way, before the request leaves, whether Swage put it there or the
-- worker had read it with a tool. It proves nothing: a later round
-- may offer the same post again, and settling the delivery removes all its
-- offers. One left by a turn that has ended is how whoever is sent the post
-- again is told that they may have had it.
CREATE TABLE workflow_board_offers (
    run_id TEXT NOT NULL,
    post_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL CHECK (round >= 0),
    position INTEGER NOT NULL CHECK (position >= 0),
    shown_body TEXT NOT NULL,
    -- What became of the latest request with it. 'refused' is the one proof
    -- that the model had nothing to act on. 'unknown' stands until a request
    -- ends, and for good where Swage stops first. 'maybe_read' stands whatever
    -- becomes of a later request.
    outcome TEXT NOT NULL DEFAULT 'unknown'
        CHECK (outcome IN ('unknown', 'refused', 'maybe_read')),
    PRIMARY KEY (run_id, post_id, member_id, turn_id, round),
    FOREIGN KEY (run_id, post_id, member_id)
        REFERENCES workflow_board_deliveries(run_id, post_id, member_id) ON DELETE CASCADE
);
CREATE INDEX idx_workflow_board_offers_turn ON workflow_board_offers(turn_id);

CREATE TABLE provider_rounds (
    id TEXT NOT NULL PRIMARY KEY,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    started_at TEXT NOT NULL,
    completed_at TEXT,
    outcome_json TEXT NOT NULL,
    UNIQUE (turn_id, round)
);

CREATE INDEX idx_provider_rounds_turn ON provider_rounds(turn_id, round);

-- A retry shares its offer. A later round may offer the same pending
-- message again. Both settlement and ordinary drain remove all its offers.
CREATE TABLE steering_offers (
    queued_id TEXT NOT NULL REFERENCES turn_queue(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL CHECK (round > 0),
    position INTEGER NOT NULL CHECK (position >= 0),
    preview_count INTEGER,
    PRIMARY KEY (queued_id, turn_id, round)
);
CREATE INDEX idx_steering_offers_turn ON steering_offers(turn_id, round, position);

CREATE TABLE steering_receipts (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL CHECK (round > 0),
    position INTEGER NOT NULL CHECK (position >= 0),
    request TEXT NOT NULL CHECK (json_valid(request))
);
CREATE INDEX idx_steering_receipts_turn ON steering_receipts(turn_id, round, position);

-- The reasoning each provider round returned, in the provider's own form, so
-- that later requests can send it back to the model that produced it. Kept
-- apart from provider_rounds: the agent writes it as part of the
-- conversation, while the round rows are the audit trail's account.
CREATE TABLE provider_round_reasoning (
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    reasoning_json TEXT NOT NULL,
    PRIMARY KEY (turn_id, round, seq)
);

-- The text a round that kept reasoning or called tools settled its reply on,
-- so that a later request can put that text back in the round it came in,
-- beside the reasoning that came with it, rather than only in the turn's
-- reply. `emitted_text` is the reply text sent to views since the previous
-- recorded round, masked as the recorded reply is (empty when they were sent
-- none, NULL when carried from a release that did not record delivery order).
CREATE TABLE provider_round_text (
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    text TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    emitted_text TEXT,
    -- Readable reasoning and its byte offsets in emitted_text, in arrival order.
    reasoning_passages TEXT,
    PRIMARY KEY (turn_id, round)
);

CREATE INDEX idx_sessions_origin ON sessions(origin_kind, origin_source_id);

CREATE INDEX idx_sessions_archived ON sessions(archived_at);

CREATE INDEX idx_workflow_runs_dispatching_session
        ON workflow_runs(dispatching_session_id);

CREATE TABLE surfaces (
    id               TEXT NOT NULL PRIMARY KEY,
    session_id       TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    title            TEXT NOT NULL,
    library_entry_id TEXT REFERENCES surface_library_entries(id) ON DELETE SET NULL,
    seeded_from_name TEXT,
    shape_only       INTEGER NOT NULL DEFAULT 0 CHECK (shape_only IN (0, 1)),
    seeded_at        TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

CREATE INDEX idx_surfaces_session ON surfaces(session_id, created_at);

CREATE TABLE surface_modules (
    id            TEXT NOT NULL PRIMARY KEY,
    surface_id    TEXT NOT NULL REFERENCES surfaces(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL,
    position      INTEGER NOT NULL,
    source        TEXT NOT NULL,
    revision      INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    -- The run or turn that delivered the module, as JSON of the wire
    -- shape; NULL for a module written by hand.
    delivery_json TEXT
);

CREATE INDEX idx_surface_modules_surface ON surface_modules(surface_id);

CREATE TABLE surface_annotations (
    id          TEXT NOT NULL PRIMARY KEY,
    surface_id  TEXT NOT NULL REFERENCES surfaces(id) ON DELETE CASCADE,
    module_id   TEXT NOT NULL REFERENCES surface_modules(id) ON DELETE CASCADE,
    body        TEXT NOT NULL,
    tags        TEXT NOT NULL,
    author      TEXT NOT NULL,
    -- Who last changed the note's words or tags; NULL while they are the
    -- author's own, and for a note last changed before this was kept.
    edited_by   TEXT,
    resolved_at TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE INDEX idx_surface_annotations_surface ON surface_annotations(surface_id);

CREATE INDEX idx_surface_annotations_module ON surface_annotations(module_id);

CREATE TABLE surface_library_entries (
    id                    TEXT NOT NULL PRIMARY KEY,
    name                  TEXT NOT NULL,
    description           TEXT NOT NULL,
    tags                  TEXT NOT NULL,
    origin_topic_id       TEXT NOT NULL,
    saved_from_surface_id TEXT,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL
);

CREATE TABLE surface_library_entry_modules (
    id          TEXT NOT NULL PRIMARY KEY,
    entry_id    TEXT NOT NULL REFERENCES surface_library_entries(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    position    INTEGER NOT NULL,
    source      TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE INDEX idx_surface_library_entry_modules_entry
        ON surface_library_entry_modules(entry_id, position);

CREATE TABLE topic_default_surfaces (
    topic_id      TEXT NOT NULL REFERENCES topics(id) ON DELETE CASCADE,
    entry_id      TEXT NOT NULL REFERENCES surface_library_entries(id) ON DELETE CASCADE,
    designated_at TEXT NOT NULL,
    PRIMARY KEY (topic_id, entry_id)
);

CREATE TRIGGER trg_tool_calls_settled_audit
    AFTER UPDATE OF status ON tool_calls
    WHEN NEW.status IS NOT NULL AND (OLD.status IS NULL OR OLD.status <> NEW.status)
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT threads.session_id FROM turns
                JOIN threads ON threads.id = turns.thread_id
                WHERE turns.id = NEW.turn_id),
            'tool_call',
            NEW.id,
            'tool_call',
            -- A call handed over as another tool and then stopped before
            -- its execution began ran nothing, so it is not said to have
            -- run as that tool.
            'tool ' || NEW.tool
                || CASE WHEN NEW.admitted_tool IS NULL OR NEW.admitted_tool = NEW.tool THEN ''
                        WHEN json_extract(NEW.execution, '$.stage') = 'not_started'
                            THEN ' handed over as ' || NEW.admitted_tool
                        ELSE ' ran as ' || NEW.admitted_tool END
                || ' ' || NEW.status,
            json_object(
                'tool', NEW.tool,
                'status', NEW.status,
                'turn_id', NEW.turn_id,
                'call_id', NEW.call_id,
                'agent_id', NEW.agent_id,
                'duration_ms', NEW.duration_ms,
                'parent_call_id', NEW.parent_call_id,
                'display_summary', NEW.display_summary,
                'arguments', NEW.arguments,
                'result', NEW.result,
                -- The call's outcome can be unknown even when the reason
                -- its turn cut it off is known.
                'reason', CASE WHEN NEW.status = 'interrupted' THEN (
                    SELECT CASE
                        WHEN state IN ('interrupted', 'failed') THEN failure_message
                        WHEN state IN ('refused', 'incomplete') THEN provider_ending_reason
                    END FROM turns WHERE id = NEW.turn_id
                ) END,
                'truncated', NEW.truncated <> 0,
                'admitted_as', CASE WHEN NEW.admitted_tool IS NULL THEN NULL
                    ELSE json_object(
                        'tool', NEW.admitted_tool,
                        'arguments', NEW.admitted_arguments
                    ) END
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TRIGGER trg_tool_calls_inserted_settled_audit
    AFTER INSERT ON tool_calls
    WHEN NEW.status IS NOT NULL
        AND (SELECT state FROM turns WHERE id = NEW.turn_id)
            IN ('pending', 'processing', 'awaiting_approval', 'delegating')
    BEGIN
        INSERT INTO audit_events (
            id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
        ) VALUES (
            lower(hex(randomblob(16))),
            (SELECT threads.session_id FROM turns
                JOIN threads ON threads.id = turns.thread_id
                WHERE turns.id = NEW.turn_id),
            'tool_call',
            NEW.id,
            'tool_call',
            'tool ' || NEW.tool || ' ' || NEW.status,
            json_object(
                'tool', NEW.tool,
                'status', NEW.status,
                'turn_id', NEW.turn_id,
                'call_id', NEW.call_id,
                'agent_id', NEW.agent_id,
                'duration_ms', NEW.duration_ms,
                'parent_call_id', NEW.parent_call_id,
                'display_summary', NEW.display_summary,
                'arguments', NEW.arguments,
                'result', NEW.result,
                'truncated', NEW.truncated <> 0
            ),
            strftime('%Y-%m-%dT%H:%M:%fZ','now')
        );
    END;

CREATE TABLE plugin_revisions (
    id             TEXT    NOT NULL PRIMARY KEY,
    plugin_name    TEXT    NOT NULL,
    revision       INTEGER NOT NULL,
    version        TEXT    NOT NULL,
    description    TEXT    NOT NULL,
    manifest       TEXT    NOT NULL,
    installed_from TEXT    NOT NULL,
    provenance     TEXT    NOT NULL CHECK (provenance IN ('shipped', 'installed')),
    install_dir    TEXT    NOT NULL,
    installed_at   TEXT    NOT NULL,
    active         INTEGER NOT NULL CHECK (active IN (0, 1)),
    removed        INTEGER NOT NULL DEFAULT 0 CHECK (removed IN (0, 1) AND (removed = 0 OR active = 0)),
    UNIQUE (plugin_name, revision)
);

CREATE UNIQUE INDEX plugin_revisions_one_active
        ON plugin_revisions(plugin_name) WHERE active = 1;

CREATE TABLE plugin_enablement (
    plugin_name TEXT    NOT NULL,
    scope       TEXT    NOT NULL,
    enabled     INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    changed_at  TEXT    NOT NULL,
    PRIMARY KEY (plugin_name, scope)
);

-- A row is the live grant. Its creation, replacement or removal shares a
-- transaction with the audit event recording the old and new held-secret IDs.
CREATE TABLE plugin_secret_grants (
    plugin_name   TEXT    NOT NULL,
    revision      INTEGER NOT NULL,
    declared_name TEXT    NOT NULL,
    secret_id     TEXT    NOT NULL REFERENCES secrets(id),
    -- Whether an agent made the grant. Such a grant is removed once the
    -- secret stops being an agent's.
    made_by_agent INTEGER NOT NULL CHECK (made_by_agent IN (0, 1)),
    PRIMARY KEY (plugin_name, revision, declared_name),
    FOREIGN KEY (plugin_name, revision) REFERENCES plugin_revisions(plugin_name, revision)
);

CREATE TABLE plugin_settings (
    plugin_name    TEXT    NOT NULL,
    section        TEXT    NOT NULL,
    dimension      TEXT    NOT NULL,
    target_key     TEXT    NOT NULL,
    revision       INTEGER NOT NULL,
    setting_values TEXT    NOT NULL,
    changed_at     TEXT    NOT NULL,
    CHECK ((dimension = '') = (target_key = '')),
    PRIMARY KEY (plugin_name, section, dimension, target_key)
);

CREATE TABLE turn_graph_revisions (
    revision   INTEGER NOT NULL PRIMARY KEY,
    graph      TEXT    NOT NULL,
    activation TEXT    NOT NULL CHECK (activation IN ('active', 'failed', 'superseded')),
    failure    TEXT,
    created_at TEXT    NOT NULL
);

CREATE UNIQUE INDEX turn_graph_revisions_one_active
        ON turn_graph_revisions(activation) WHERE activation = 'active';
