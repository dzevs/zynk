-- Refusal-only native owner pins. No session, hook payload or proof producer.
CREATE TABLE v4_rex_owner_pins (
    backend_host_id TEXT NOT NULL CHECK (length(backend_host_id) BETWEEN 1 AND 4096),
    backend_instance_id TEXT NOT NULL CHECK (length(backend_instance_id) BETWEEN 1 AND 4096),
    endpoint_id TEXT NOT NULL CHECK (length(endpoint_id) BETWEEN 1 AND 4096),
    root_generation TEXT NOT NULL CHECK (length(root_generation) BETWEEN 1 AND 64),
    owner_pid INTEGER NOT NULL CHECK (owner_pid BETWEEN 1 AND 2147483647),
    owner_birth INTEGER NOT NULL CHECK (owner_birth > 0),
    owner_uid INTEGER NOT NULL CHECK (owner_uid BETWEEN 1 AND 4294967295),
    created_at TEXT NOT NULL CHECK (length(created_at) > 0),
    PRIMARY KEY (backend_host_id, backend_instance_id, endpoint_id, root_generation,
                 owner_pid, owner_birth, owner_uid)
) WITHOUT ROWID, STRICT;
