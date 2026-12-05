-- Squadron Lab step 1: global profile config as a key-value table. The
-- settings panel writes base_url/api_key/model/validator_model (and the
-- optional judge_models list); reading these from here replaces the old
-- env/secret lookups (OPENCODE_KEY et al). One global profile for the PoC.
CREATE TABLE config (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
