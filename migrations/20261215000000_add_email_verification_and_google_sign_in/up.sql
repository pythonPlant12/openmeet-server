-- A Google-only account has no password. Password sign-in treats a missing hash as wrong credentials.
ALTER TABLE users ALTER COLUMN password_hash DROP NOT NULL;

-- NULL until the user proves they own the email: through the verification link, a password reset link,
-- or a Google sign-in that Google reports as verified. Existing accounts start unverified.
ALTER TABLE users ADD COLUMN email_verified_at TIMESTAMP;

-- Sign-in identities from external providers. An identity is keyed by the provider's stable subject,
-- never by email, because the email on a provider account can change.
CREATE TABLE user_identities (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider VARCHAR(32) NOT NULL CHECK (provider IN ('google')),
    provider_subject VARCHAR(255) NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT NOW(),
    UNIQUE (provider, provider_subject),
    UNIQUE (user_id, provider)
);

-- Single-use links sent by email. Only the SHA-256 hash of a token is stored, like refresh tokens.
CREATE TABLE email_tokens (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    purpose VARCHAR(32) NOT NULL CHECK (purpose IN ('verify_email', 'reset_password')),
    token_hash VARCHAR(64) NOT NULL UNIQUE,
    expires_at TIMESTAMP NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_email_tokens_user_purpose ON email_tokens(user_id, purpose);
