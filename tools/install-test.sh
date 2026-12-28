#!/bin/bash
# Installs the server on THIS machine with a certificate from a test authority, uses it, restores a
# backup and puts nginx in front. It changes system files, so run it only on a throwaway machine.
#
#   sudo tools/install-test.sh <directory with kybisis and kybisis-client> <Pebble's source, built>
set -euo pipefail

bin=$(realpath "$1")
pebble=$(realpath "$2")
name=sync.example.test
work=$(mktemp -d)
chmod 755 "$work"
[ "${CI:-}" = true ] || { echo "Set CI=true to say that this machine can be thrown away." >&2; exit 1; }

step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAILED: $*" >&2; journalctl -u kybisis --no-pager -n 40 >&2; tail -n 20 "$work/pebble.log" >&2; ss -ltnp >&2; exit 1; }
client() { "$bin/kybisis-client" --data "$work/$1.db" "${@:2}"; }

# connect <device with the vault> <new device> <its name> [digits]: one shows a code, the other reads it,
# or gets the digits.
connect() {
  local shown="$work/$3.shown" read="$work/$3.read" giver code=
  echo y | client "$1" connect > "$shown" &
  giver=$!
  for _ in $(seq 100); do
    code=$(grep -o "https://$name/c#connect=[A-Za-z0-9_-]*" "$shown") && break
    sleep 0.1
  done
  [ -n "$code" ] || fail "no code"
  local how=("$code")
  if [ "${4:-}" = digits ]; then
    code=$(grep -oE "connect [0-9]{3}-[0-9]{3}-[0-9]{3} " "$shown") || fail "no digits"
    how=("${code//[^0-9-]/}" --relay "https://$name")
  fi
  echo y | client "$2" connect "${how[@]}" --app test --name "$3" > "$read" || fail "$3 did not connect"
  wait "$giver" || fail "$1 did not connect $3"
  [ "$(grep 'same number' "$shown")" = "$(grep 'same number' "$read")" ] || fail "the numbers differ"
}

step "DNS and a certificate authority, which a real installation has already"
echo "127.0.0.1 $name" >> /etc/hosts
cat > "$work/pebble.json" <<END
{"pebble": {"listenAddress": "127.0.0.1:14000", "managementListenAddress": "127.0.0.1:15000",
 "certificate": "$pebble/test/certs/localhost/cert.pem", "privateKey": "$pebble/test/certs/localhost/key.pem",
 "httpPort": 80, "tlsPort": 443, "profiles": {"default": {"description": "", "validityPeriod": 7776000}}}}
END
(cd "$pebble" && exec ./pebble -config "$work/pebble.json") > "$work/pebble.log" 2>&1 &
trap 'kill %1' EXIT
trap 'fail "line $LINENO"' ERR
install -m 644 "$pebble/test/certs/pebble.minica.pem" /etc/pebble-ca.pem
for _ in $(seq 50); do curl -sk -o /dev/null https://localhost:15000/roots/0 && break; sleep 0.2; done
curl -skf https://localhost:15000/roots/0 > /usr/local/share/ca-certificates/pebble-root.crt
update-ca-certificates > /dev/null

step "Install"
# Some of GitHub's machines have a program of their own on port 443 of one local address. Then nobody
# else can have the port on every address. ONE_ADDRESS=true tests that way everywhere.
where=()
if [ "${ONE_ADDRESS:-}" = true ] || ss -Hltn 'sport = :443' | grep . ; then
  where=(--listen 127.0.0.1:443)
fi
echo "Listening on: ${where[1]:-every address}"
begun=$SECONDS
"$bin/kybisis" install --domain "$name" --agree-tos "${where[@]}" \
  --acme-directory https://localhost:14000/dir --acme-ca /etc/pebble-ca.pem | tee "$work/install.txt" || fail "install"
link=$(grep -o "https://$name/c#setup=.*" "$work/install.txt") || fail "no link"
client a create "$link" --app test --name first
client a put notes 1 text=hello
client a sync
took=$((SECONDS - begun))
echo "From nothing to a synced edit: $took seconds"
[ "$took" -lt 300 ] || fail "it took longer than five minutes"

step "HTTPS"
[ "$(curl -sS --http2 -o /dev/null -w '%{http_code} %{http_version}' "https://$name/healthz")" = "200 2" ] || fail "HTTP/2"
[ "$(curl -sS --http1.1 -o /dev/null -w '%{http_code}' "https://$name/healthz")" = 200 ] || fail "HTTP/1.1"

step "Another device"
connect a b second
client b get notes 1 | grep hello > /dev/null || fail "the second device lacks the edit"

step "Permissions"
[ "$(ps -o user= -C kybisis | sort -u)" = kybisis ] || fail "it runs as another user"
[ "$(stat -c '%U %a' /var/lib/kybisis)" = "kybisis 700" ] || fail "the data directory is open"
[ "$(stat -c %a /var/lib/kybisis/control)" = 600 ] || fail "the control file is open"
systemd-analyze security kybisis --no-pager | tail -n 1

step "A changed configuration"
sed -i 's/^default_vault_mib = 1$/default_vault_mib = 8/' /etc/kybisis/kybisis.toml
kybisis config check | grep "from 1 to 8 MiB for 1 of 1" || fail "no preview"
systemctl reload kybisis
client a usage | grep "of 8388608" || fail "the allowance did not change"

step "Restart, and update with the same command"
before=$(md5sum /var/lib/kybisis/acme/*)
systemctl restart kybisis
"$bin/kybisis" install --domain "$name" --agree-tos > /dev/null || fail "update"
[ "$before" = "$(md5sum /var/lib/kybisis/acme/*)" ] || fail "it requested another certificate"
client b sync

step "Backup and restore"
backup=$(kybisis backup "$work/backups")
client a put notes 2 text=later
client a sync
systemctl stop kybisis
kybisis restore --from "$backup"
systemctl start kybisis
for _ in $(seq 50); do kybisis status > /dev/null 2>&1 && break; sleep 0.2; done
kybisis status
kybisis status | grep "awaiting confirmation  1" > /dev/null || fail "the vault is not held"
client b sync | grep restored > /dev/null || fail "the device does not notice"
client a confirm
client b sync
client b get notes 2 | grep later > /dev/null || fail "the later edit is lost"

step "Behind nginx"
cat /var/lib/kybisis/acme/$name-*.pem > /etc/nginx/kybisis.pem
python3 - <<'END'
import re
path = "/etc/kybisis/kybisis.toml"
text = open(path).read()
text = re.sub(r'(?m)^listen = .*', 'listen = "127.0.0.1:8787"', text)
text = re.sub(r'(?s)\[tls\].*?\n\n', '[tls]\nmode = "off"\nbehind_proxy = true\n\n', text)
open(path, "w").write(text)
END
cat > /etc/nginx/nginx.conf <<END
events {}
http {
  server {
    listen 127.0.0.1:443 ssl;
    server_name $name;
    ssl_certificate /etc/nginx/kybisis.pem;
    ssl_certificate_key /etc/nginx/kybisis.pem;
$(sed -n '/^```nginx$/,/^```$/p' "$(dirname "$0")/../docs/server.md" | sed '/^```/d')
  }
}
END
systemctl restart kybisis
systemctl restart nginx
for _ in $(seq 50); do curl -sf -o /dev/null "https://$name/healthz" && break; sleep 0.2; done
client a put notes 3 text=proxied
client a sync
client b sync
client b get notes 3 | grep proxied > /dev/null || fail "it does not work behind a proxy"

step "A removed device"
connect a c third digits
client a remove third
client c sync | grep -i removed > /dev/null || fail "the removed device does not know"
client b sync
client a put notes 4 text=secret
client a sync
client b sync
client b get notes 4 | grep secret > /dev/null || fail "the remaining device did not follow"

step "Every device is lost"
client a recovery > "$work/sheet" || fail "no access code"
sheet=$(sed -n 's/^  Code     //p' "$work/sheet")
rm "$work"/a.db* "$work"/b.db*
client d recover "$sheet" --origin "https://$name" --name fourth || fail "the sheet does not work"
client d get notes 4 | grep secret > /dev/null || fail "the content is not back"
client d remove first | grep "access code still works" > /dev/null || fail "no warning about the sheet"
client d put notes 5 text=again
client d sync

step "A copy in a file"
client d export "$work/copy.age" > "$work/export.txt" || fail "no export"
link=$("$bin/kybisis" link | grep -o "https://$name/c#setup=.*") || fail "no second link"
client e create "$link" --app test --name fifth
sed -n 's/^  Passphrase  //p' "$work/export.txt" | client e import "$work/copy.age" > /dev/null || fail "the import failed"
client e get notes 4 | grep secret > /dev/null || fail "the import lacks a record"

step "The machine is gone"
connect d f sixth
mkdir "$work/elsewhere"
kybisis backup "$work/elsewhere" > /dev/null
# After the backup: an edit, and a device that is removed.
client d put notes 6 text="after the backup"
client d sync
client d remove sixth
# As an operator copies it with the backups.
cp -r /var/lib/kybisis/backups/transitions "$work/elsewhere/"
systemctl stop nginx kybisis
systemctl disable --quiet kybisis
rm -r /var/lib/kybisis /etc/kybisis /etc/systemd/system/kybisis.service "$(command -v kybisis)"
systemctl daemon-reload
userdel kybisis
client d put notes 7 text="while it was gone"
if client d sync > /dev/null 2>&1; then fail "there should be no server"; fi

begun=$SECONDS
"$bin/kybisis" install --domain "$name" --agree-tos "${where[@]}" \
  --acme-directory https://localhost:14000/dir --acme-ca /etc/pebble-ca.pem > /dev/null || fail "install again"
systemctl stop kybisis
kybisis restore --from "$(ls -d "$work"/elsewhere/kybisis-*)" || fail "restore on the new machine"
systemctl start kybisis
for _ in $(seq 50); do kybisis status > /dev/null 2>&1 && break; sleep 0.2; done
if client f sync > "$work/f.txt" 2>&1 && ! grep -i removed "$work/f.txt" > /dev/null; then
  fail "the restore brought a removed device back"
fi
client d sync || true
client d confirm
client d sync
echo "From an empty machine to a synced edit: $((SECONDS - begun)) seconds"
connect d g seventh
for n in 4 5 6 7; do
  client g get notes "$n" > /dev/null || fail "note $n is lost"
done
client g get notes 7 | grep "while it was gone" > /dev/null || fail "the edit made meanwhile is lost"

step "Everything works"
