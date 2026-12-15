-- REVIEWED WITH E1-E3 APPLIED, msg_7e1e1f8ecd4f04e6; not yet executed. Not installed in product migrations or executed.
-- Driver holds the DB/namespace lease, proves an empty owned pinned file,
-- then creates marker + bound identity row + application_id in one transaction.
-- Instance is the configured zynk instance, NOT the restartable Rex instance.
CREATE TABLE v4_store_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    format TEXT NOT NULL CHECK (format = 'zynk-message-v4'),
    format_version INTEGER NOT NULL CHECK (format_version = 4),
    backend_host_id TEXT NOT NULL CHECK (length(backend_host_id) > 0),
    zynk_instance_id TEXT NOT NULL CHECK (length(zynk_instance_id) > 0),
    created_at TEXT NOT NULL
);
PRAGMA application_id = 0x5a594e34;
-- INSERT uses bound backend_host_id/zynk_instance_id/time in the same transaction.
-- Resume only this exact bootstrap schema or a checksum-valid v4 prefix.
