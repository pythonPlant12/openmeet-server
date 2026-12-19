DROP TABLE email_tokens;
DROP TABLE user_identities;

ALTER TABLE users DROP COLUMN email_verified_at;

-- Google-only accounts get a hash that matches no password, like the deleted-user placeholder.
UPDATE users
SET password_hash = '$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'
WHERE password_hash IS NULL;
ALTER TABLE users ALTER COLUMN password_hash SET NOT NULL;
