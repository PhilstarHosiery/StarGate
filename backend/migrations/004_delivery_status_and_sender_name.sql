-- Outbound dispatch state: 'PENDING' | 'SENT' (accepted by the gateway) | 'FAILED'.
-- NULL for inbound messages and for outbound ones stored before this migration,
-- whose outcome was never recorded.
ALTER TABLE messages ADD COLUMN delivery_status TEXT;

-- Sender's username at the time of sending, so history survives user deletion.
ALTER TABLE messages ADD COLUMN sent_by_username TEXT;

UPDATE messages
   SET sent_by_username = (SELECT username FROM users WHERE user_id = messages.sent_by_user_id)
 WHERE sent_by_user_id IS NOT NULL;
