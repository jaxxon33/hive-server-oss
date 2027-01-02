#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
umask 077
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GNUPGHOME="$work/gpg"
mkdir "$GNUPGHOME"
checker=$PWD/scripts/check-backup.py
cd "$work"
mkdir -p b/files/state b/volumes
for f in files/env files/state/{relay.env,s3.json,agentd-token} postgres.dump manifest.json; do echo fixture >"b/$f"; done
pack() {
  (cd b && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 $SHA256 > SHA256SUMS)
  tar -cf backup.tar b
}
pack
pass=only-a-test-pass
encrypt "$pass" <backup.tar >encrypted
decrypt_file "$pass" encrypted result
cmp backup.tar result
openssl enc -aes-256-cbc -pbkdf2 -iter 600000 -salt -pass fd:3 3<<<"$pass" <backup.tar >legacy
decrypt_file "$pass" legacy old
cmp backup.tar old
head -c 90 encrypted >short
if decrypt_file "$pass" short partial; then exit 1; fi
mkdir check
cp backup.tar check
python3 "$checker" check
echo changed >b/postgres.dump
tar -cf backup.tar b
if python3 "$checker" . 2>/dev/null; then exit 1; fi
ln -s ../files/env b/volumes/unsafe
pack
if python3 "$checker" . 2>/dev/null; then exit 1; fi
echo "round trips and malformed archives checked"
