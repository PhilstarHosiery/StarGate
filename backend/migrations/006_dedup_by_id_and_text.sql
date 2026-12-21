-- SMS Gate's message ID is only a 32-bit hash, so different messages can share
-- one. Only a repeat with the same text is a webhook retry.
DROP INDEX idx_messages_gateway_id;

CREATE UNIQUE INDEX idx_messages_gateway_id
    ON messages(gateway_message_id, text)
    WHERE gateway_message_id IS NOT NULL;
