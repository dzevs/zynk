-- Section 37 review candidate, not installed. 0001-0010 stay unchanged.
-- Only the pre-contact phase of a remote origin attempt lives here.
-- The sole writer deletes the intent and inserts its same-ID origin attempt
-- in one immediate transaction. No body, effect state, trigger dispatch or queue.
CREATE TABLE v4_origin_intents (
    origin_backend_host_id TEXT NOT NULL CHECK (length(origin_backend_host_id) > 0),
    origin_zynk_instance_id TEXT NOT NULL CHECK (length(origin_zynk_instance_id) > 0),
    request_id TEXT NOT NULL,
    request_epoch TEXT NOT NULL REFERENCES v4_recovery_epochs(id),
    attempt_id TEXT NOT NULL UNIQUE CHECK (length(attempt_id) > 0),
    intent_fingerprint TEXT NOT NULL
        CHECK (length(intent_fingerprint) = 64 AND intent_fingerprint NOT GLOB '*[^0-9a-f]*'),
    source_anchor_id TEXT NULL REFERENCES v4_endpoint_anchors(id),
    source_json TEXT NOT NULL
        CHECK (json_valid(source_json) AND length(CAST(source_json AS BLOB)) <= 1048576),
    target_intent_json TEXT NOT NULL
        CHECK (json_valid(target_intent_json) AND length(CAST(target_intent_json AS BLOB)) <= 1048576),
    force INTEGER NOT NULL CHECK (force IN (0,1)),
    created_at TEXT NOT NULL,
    PRIMARY KEY (origin_backend_host_id, origin_zynk_instance_id, request_id),
    CHECK (
        length(request_epoch) = 64 AND request_epoch NOT GLOB '*[^0-9a-f]*'
        AND length(request_id) = 102
        AND substr(request_id, 1, 70) = 'req4.' || request_epoch || '.'
        AND substr(request_id, 71, 32) NOT GLOB '*[^0-9a-f]*'
    )
) WITHOUT ROWID;

CREATE TRIGGER v4_origin_intent_immutable
BEFORE UPDATE ON v4_origin_intents BEGIN
    SELECT RAISE(ABORT, 'immutable v4 origin intent');
END;

CREATE TRIGGER v4_origin_intent_requires_unused_key
BEFORE INSERT ON v4_origin_intents
WHEN EXISTS (
    SELECT 1 FROM v4_attempts
    WHERE origin_backend_host_id = NEW.origin_backend_host_id
      AND origin_zynk_instance_id = NEW.origin_zynk_instance_id
      AND request_id = NEW.request_id
) BEGIN
    SELECT RAISE(ABORT, 'v4 origin key already has an attempt');
END;

-- All attempt roles share the same UNIQUE key. No role can coexist with an
-- intent, including a local submission racing the pending remote origin.
CREATE TRIGGER v4_attempt_requires_consumed_origin_intent
BEFORE INSERT ON v4_attempts
WHEN EXISTS (
    SELECT 1 FROM v4_origin_intents
    WHERE origin_backend_host_id = NEW.origin_backend_host_id
      AND origin_zynk_instance_id = NEW.origin_zynk_instance_id
      AND request_id = NEW.request_id
) BEGIN
    SELECT RAISE(ABORT, 'v4 origin intent has not been consumed');
END;
