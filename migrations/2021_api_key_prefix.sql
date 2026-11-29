-- Allow Kurokeep `kkp_` virtual API key prefixes alongside legacy `kgk_` keys.
ALTER TABLE api_keys DROP CONSTRAINT IF EXISTS api_keys_key_prefix_check;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_key_prefix_check
    CHECK (key_prefix ~ '^(?:kkp|kgk)_[A-Za-z0-9_-]{8}$');
