-- DBA step from server/README.md, automated for the isolated test deployment.
-- Runs once on first container start (docker-entrypoint-initdb.d). The
-- ParadeDB image pre-installs both extensions (template1 inheritance), so
-- this must be idempotent.
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;
