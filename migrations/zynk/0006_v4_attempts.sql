-- REVIEWED WITH E1-E3 APPLIED, msg_7e1e1f8ecd4f04e6; not yet executed. Baseline 0001-0005 bytes stay unchanged.
-- The pre-existing bootstrap marker is validated before Migrator runs.

CREATE TABLE v4_recovery_epochs (
    id TEXT PRIMARY KEY,
    started_at TEXT NOT NULL,
    clean_shutdown INTEGER NOT NULL DEFAULT 0 CHECK (clean_shutdown IN (0,1)),
    finished_at TEXT NULL
);

-- Historical generation metadata is not live authority: every reuse requires
-- a fresh kernel/backend proof. Sessions/labels never join the default inbox.
CREATE TABLE v4_endpoint_anchors (
    id TEXT PRIMARY KEY,
    backend_host_id TEXT NOT NULL,
    backend_instance_id TEXT NOT NULL,
    backend TEXT NOT NULL,
    endpoint_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(backend_host_id, backend_instance_id, backend, endpoint_id, generation)
);

CREATE TABLE v4_attempts (
    local_order INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    origin_backend_host_id TEXT NOT NULL,
    origin_zynk_instance_id TEXT NOT NULL,
    request_id TEXT NOT NULL CHECK (length(request_id) > 0),
    request_epoch TEXT NOT NULL,
    fingerprint TEXT NOT NULL CHECK (length(fingerprint) = 64 AND fingerprint NOT GLOB '*[^0-9a-f]*'),
    message_id TEXT NULL UNIQUE REFERENCES messages(id),
    role TEXT NOT NULL CHECK (role IN ('local','origin','destination')),
    source_anchor_id TEXT NULL REFERENCES v4_endpoint_anchors(id),
    target_anchor_id TEXT NULL REFERENCES v4_endpoint_anchors(id),
    source_json TEXT NOT NULL CHECK (json_valid(source_json)),
    target_json TEXT NOT NULL CHECK (json_valid(target_json)),
    force INTEGER NOT NULL CHECK (force IN (0,1)),
    state TEXT NOT NULL CHECK (state IN ('in_flight','submitted','failed','unknown')),
    error_code TEXT NULL,
    result_json TEXT NULL CHECK (result_json IS NULL OR json_valid(result_json)),
    created_epoch TEXT NOT NULL REFERENCES v4_recovery_epochs(id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(origin_backend_host_id, origin_zynk_instance_id, request_id),
    CHECK (role = 'destination' OR request_epoch = created_epoch),
    CHECK ((state = 'in_flight' AND error_code IS NULL AND result_json IS NULL)
        OR (state = 'submitted' AND error_code IS NULL AND message_id IS NOT NULL AND result_json IS NOT NULL)
        OR (state = 'failed' AND error_code IS NOT NULL AND result_json IS NOT NULL)
        OR (state = 'unknown' AND error_code = 'delivery_unknown' AND result_json IS NOT NULL))
);
CREATE INDEX idx_v4_attempts_state ON v4_attempts(state, local_order);
CREATE INDEX idx_v4_attempts_target ON v4_attempts(target_anchor_id, local_order);

CREATE TRIGGER v4_attempt_identity_immutable
BEFORE UPDATE OF id, origin_backend_host_id, origin_zynk_instance_id, request_id, request_epoch,
                 fingerprint, message_id, role, source_anchor_id, target_anchor_id,
                 source_json, target_json, force, created_epoch, created_at
ON v4_attempts BEGIN
    SELECT RAISE(ABORT, 'immutable v4 attempt identity');
END;

CREATE TRIGGER v4_attempt_terminal_state
BEFORE UPDATE OF state ON v4_attempts
WHEN OLD.state IN ('submitted','failed') AND NEW.state != OLD.state BEGIN
    SELECT RAISE(ABORT, 'terminal v4 attempt state');
END;

-- fake proof is produced only by cfg(test) FakeAdapter. Release audit proves
-- it is unreachable; FakeEmbedder remains the allowed offline default model.
-- Rex operation names are measured and appended under M2, not guessed here.
-- Rebuild, as baseline 0004/0005 do, without modifying or relabelling old rows.
-- Old receipt/PTY values remain inert schema compatibility, never producers.
CREATE TABLE delivery_events_v4 (
    id TEXT PRIMARY KEY,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL CHECK (event_type IN ('drafted','submitted','received','processed','failed','unknown')),
    proof_source TEXT NOT NULL CHECK (proof_source IN (
        'pane.send_text','pane.send_input','pane.submit','integration','pane_tree',
        'operator','system.recovery','agent.prompt',
        'fake.block.event+write','adapter.refused','adapter.unknown'
    )),
    zynk_event_id TEXT NULL,
    seq INTEGER NOT NULL,
    timestamp TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}',
    UNIQUE(message_id, seq)
);
INSERT INTO delivery_events_v4
    (id,message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json)
SELECT id,message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json
FROM delivery_events;
DROP TABLE delivery_events;
ALTER TABLE delivery_events_v4 RENAME TO delivery_events;
CREATE INDEX idx_delivery_events_message_seq ON delivery_events(message_id, seq);

-- No vec0 table, receipt worker, global sequencer, replication table, offline
-- queue, new transport or trigger that emits a delivery event on a read.
