#!/bin/bash
# Runs the server in a container, alone and the way Home Assistant does.
#
#   tools/container-test.sh <directory with kybisis and kybisis-client>
set -euo pipefail

bin=$(realpath "$1")
here=$(realpath "$(dirname "$0")/..")
work=$(mktemp -d)
data=$work/data
step() { printf '\n== %s\n' "$*"; }
fail() {
  echo "FAILED: $*" >&2
  for name in kybisis-alone kybisis-home; do docker logs "$name" >&2 || true; done
  exit 1
}
clean() {
  docker rm -f kybisis-alone kybisis-home > /dev/null 2>&1 || true
  docker volume rm kybisis-test > /dev/null 2>&1 || true
  docker network rm kybisis-test > /dev/null 2>&1 || true
}
clean
trap clean EXIT
trap 'fail "line $LINENO"' ERR
client() { "$bin/kybisis-client" --data "$work/$1.db" "${@:2}"; }
up() {
  for _ in $(seq 100); do curl -sf "$1/healthz" > /dev/null && return; sleep 0.1; done
  fail "$1 does not answer"
}

step "Alone, without rights and with a read-only system"
cp "$here/integrations/container/Dockerfile" "$work"
# Without what only debuggers read.
strip -o "$work/kybisis" "$bin/kybisis"
docker build --quiet --tag kybisis:test "$work"
docker image ls kybisis:test
# As in docs/server.md. The client accepts plain HTTP only for this machine, so the port is the same.
cat > "$work/kybisis.toml" <<END
origin = "http://127.0.0.1:18787"
listen = "0.0.0.0:8787"
data_dir = "/data"
[tls]
mode = "off"
behind_proxy = true
[storage]
disk_reserve_mib = 1
END
alone() {
  docker run --detach --name kybisis-alone --read-only --cap-drop ALL --security-opt no-new-privileges \
    --volume kybisis-test:/data --volume "$work/kybisis.toml:/etc/kybisis/kybisis.toml:ro" \
    --publish 127.0.0.1:18787:8787 kybisis:test > /dev/null
  up http://127.0.0.1:18787
}
alone
link=$(docker exec kybisis-alone /kybisis link | head -n 1)
client a create "$link" --app test --name first
client a put notes 1 text=hello
client a sync
docker exec kybisis-alone /kybisis backup /data/copies
begun=$SECONDS
docker stop kybisis-alone > /dev/null
[ $((SECONDS - begun)) -lt 9 ] || fail "it did not end when asked to"
docker rm kybisis-alone > /dev/null
alone
docker exec kybisis-alone /kybisis status | grep -E "^vaults +1$" || fail "the vault is gone"
docker rm -f kybisis-alone > /dev/null

step "As an app of Home Assistant"
mkdir "$work/app" "$data"
cp "$here/integrations/home-assistant/kybisis/Dockerfile" "$work/kybisis" "$work/app"
docker build --quiet --tag kybisis-home:test "$work/app"
# The address that the program gives special trust to.
docker network create --subnet 172.30.32.0/23 kybisis-test > /dev/null
python3 -m venv "$work/python"
"$work/python/bin/pip" install --quiet pyyaml==6.0.3
options() {
  "$work/python/bin/python" - "$here/integrations/home-assistant/kybisis/config.yaml" "$1" <<'END'
import json, sys, yaml
options = yaml.safe_load(open(sys.argv[1]))["options"]
print(json.dumps(options | {"origin": sys.argv[2], "disk_reserve_mib": 1}))
END
}
home() {
  docker rm -f kybisis-home > /dev/null 2>&1 || true
  docker run --detach --name kybisis-home --network kybisis-test --ip 172.30.33.5 --volume "$data:/data" \
    --publish 127.0.0.1:18787:8787 kybisis-home:test > /dev/null
}
page() { # <address of the visitor> <path> [data]
  docker run --rm --network kybisis-test --ip "$1" busybox:1.37-musl \
    wget -q -T 5 -O - ${3+--post-data "$3"} "http://kybisis-home:8099/$2"
}
options "" > "$data/options.json"
home
[ "$(docker wait kybisis-home)" = 1 ] || fail "it started without an address"
docker logs kybisis-home 2>&1 | grep 'set "origin"' || fail "it does not say what is missing"
options http://127.0.0.1:18787 > "$data/options.json"
home
up http://127.0.0.1:18787
page 172.30.32.2 "" | grep "There are no vaults yet" || fail "no page"
if page 172.30.32.9 "" 2> /dev/null; then fail "others see the page"; fi
link=$(page 172.30.32.2 link "" | grep -oE 'http://127.0.0.1:18787/c#setup=[A-Za-z0-9_-]+') || fail "no link"
client h create "$link" --app test --name first
client h put notes 1 text=before
client h sync

step "A backup of Home Assistant, and going back to it"
docker stop kybisis-home > /dev/null
sudo tar -C "$data" --exclude ./here -cf "$work/backup.tar" .
home
up http://127.0.0.1:18787
if docker logs kybisis-home 2>&1 | grep "This is a backup"; then fail "a restart is not a restore"; fi
client h put notes 2 text=after
client h sync
docker stop kybisis-home > /dev/null
sudo rm -rf "$data" && mkdir "$data" && sudo tar -C "$data" -xf "$work/backup.tar"
home
up http://127.0.0.1:18787
docker logs kybisis-home 2>&1 | grep "This is a backup of Home Assistant. 1 vaults" || fail "it was not noticed"
page 172.30.32.2 "" | grep -E "^awaiting confirmation +1$" || fail "the vault does not wait"
client h put notes 3 text=waits
client h sync || true
client h confirm
client h sync
page 172.30.32.2 "" | grep -E "^awaiting confirmation +0$" || fail "it still waits"
client h list notes | tee "$work/notes"
for text in before after waits; do grep -q "$text" "$work/notes" || fail "$text is gone"; done
sudo rm -rf "$work"
echo "All good."
