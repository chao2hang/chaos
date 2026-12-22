-- Timestamp (RFC 3339) of the user's last password change. Tokens issued
-- before it are rejected, so changing a password revokes every outstanding
-- JWT. NULL = no restriction (the account has never changed its password).
ALTER TABLE users ADD COLUMN password_changed_at TEXT;
