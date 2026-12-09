-- M2 G07: add the observed Rex paste plus Enter submission proof.
-- Keep all previous migrations, existing rows, constraints and index.
CREATE TABLE delivery_events_v4 (
    id TEXT PRIMARY KEY,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL CHECK (event_type IN ('drafted','submitted','received','processed','failed','unknown')),
    proof_source TEXT NOT NULL CHECK (proof_source IN (
        'pane.send_text','pane.send_input','pane.submit','integration','pane_tree',
        'operator','system.recovery','agent.prompt',
        'fake.block.event+write','adapter.refused','adapter.unknown',
        'engine.refused','engine.unknown','rex.block.event+send-key'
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
