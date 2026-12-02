#!/bin/sh
# Runs in the db-reader service (postgres image) each time it starts.
# Creates or refreshes hive-api's read-only login, hive_reader, and grants it
# SELECT on only the relay tables hive-api reads (see READER_TABLES below).
# Its password is generated once into the db-reader volume (shared read-only
# with hive-api). Neither it nor the role is in backups: both are re-made here.
set -eu
rm -f /tmp/ready
pw_file=/secret/db-reader-password
if [ ! -s "$pw_file" ]; then
  umask 077
  head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$pw_file.new"
  mv "$pw_file.new" "$pw_file"
fi
# hive-api runs as uid 10001 in its container and reads the file there.
chown 10001:10001 "$pw_file"
chmod 400 "$pw_file"

# Every relay table hive-api queries (checked against its source at the
# pinned HIVE_API_COMMIT). A new hive-api that reads another table must add
# it here in the same release, or that route fails with "permission denied".
READER_TABLES="events channels channel_members thread_metadata reactions relay_members communities workflows workflow_runs"
tables=""
for t in $READER_TABLES; do tables="${tables:+$tables, }public.$t"; done

export PGPASSWORD="$POSTGRES_PASSWORD"
psql -v ON_ERROR_STOP=1 -q -h postgres -U buzz -d buzz \
  -v pw="$(cat "$pw_file")" -v tables="$tables" <<'SQL'
SELECT NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'hive_reader') AS missing \gset
\if :missing
  CREATE ROLE hive_reader LOGIN;
\endif
ALTER ROLE hive_reader WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
  NOINHERIT CONNECTION LIMIT 12 PASSWORD :'pw';
ALTER ROLE hive_reader SET default_transaction_read_only = on;
ALTER ROLE hive_reader SET statement_timeout = '30s';
REVOKE ALL ON ALL TABLES IN SCHEMA public FROM hive_reader;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT CONNECT ON DATABASE buzz TO hive_reader;
GRANT USAGE ON SCHEMA public TO hive_reader;
GRANT SELECT ON :tables TO hive_reader;
SQL
echo "hive_reader ready: SELECT on $READER_TABLES"
touch /tmp/ready
trap "exit 0" TERM INT
while :; do sleep 3600 & wait $!; done
