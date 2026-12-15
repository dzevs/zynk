-- Proposed appended v4 migration; Major review required before execution.
-- Authority: msg_e1568c2d12b547b6, sections 37/55 of the frozen M1 spec.
-- No baseline message-table rebuild, placeholder message, fetch or later sync.
CREATE TABLE v4_external_parents (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    parent_id TEXT NOT NULL CHECK (length(parent_id) > 0 AND length(parent_id) <= 4096)
);
