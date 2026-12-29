# Running a server

**Experimental. Do not use it for real data.** The protocol will change without a way to convert what
is stored.

One program, `kybisis`, is the service and its administration. It keeps everything in one SQLite file.
It stores only encrypted content, but it does see IP addresses, sizes and times.

Without a machine for it, there is [a version for Cloudflare](cloudflare.md).

## Get the program

There are only [pre-releases for testing](https://github.com/danzig666/kybisis/releases) so far. Take
`kybisis-x86_64-unknown-linux-musl` or `kybisis-aarch64-unknown-linux-musl`, which run on any Linux, or build it
with `cargo build --release -p kybisis-server`, which needs Rust 1.89 and a C compiler.
Build the server alone: a build of the whole workspace also puts the client's encryption code into it.

## Try it

```sh
kybisis
```

This starts a service in `./kybisis-data` that only the same machine can reach, and prints its address. Enter that
in an app.

## Install on Linux

You need:

- a Linux machine with systemd, on x86-64 or 64-bit ARM;
- a DNS name with an A or AAAA record for this machine. If both exist, both must be right;
- port 443 reachable from the internet and free on the machine. Port 80 is not used. If something else has it
  on one address, choose another with `--listen 203.0.113.7:443`.

```sh
sudo ./kybisis install --domain sync.example.org --agree-tos
```

`--agree-tos` accepts the terms of Let's Encrypt, which issues the certificate. `--dry-run` shows what
would be done. The installer creates the user `kybisis`, puts the program in `/usr/local/bin`, writes
`/etc/kybisis/kybisis.toml` and a systemd unit, waits for the certificate and prints a password. Data is in
`/var/lib/kybisis`.

Enter the address in your apps. The first device of each app asks for the password. All others connect to that one
and do not need it.

To **update**, run the same command with the new program. It keeps configuration and data.

## Behind another web server or a tunnel

```sh
sudo ./kybisis install --domain sync.example.org --behind-proxy
```

The service then listens on `127.0.0.1:8787` without encryption, and the other server does HTTPS. It
must pass on path, query and headers unchanged, not cache, and wait at least 60 seconds for an answer.
For nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:8787;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_read_timeout 90s;
}
```

`proxy_pass` must have nothing after the port, or nginx rewrites the path and signatures fail. A
Cloudflare Tunnel that points to `http://127.0.0.1:8787` should work the same way. That has not been
tried yet.

## In a container

There is no image to download yet. [`integrations/container/Dockerfile`](../integrations/container/Dockerfile)
makes one from the program: put both into one directory, run `strip kybisis` to make it smaller, and then `docker build --tag kybisis .`. Write
a `kybisis.toml`:

```toml
origin = "https://sync.example.org"
listen = "0.0.0.0:8787"
data_dir = "/data"

[tls]
mode = "off"          # another web server does HTTPS, see above
behind_proxy = true
```

```sh
docker run --detach --name kybisis --restart unless-stopped --read-only --cap-drop ALL \
  --volume kybisis:/data --volume ./kybisis.toml:/etc/kybisis/kybisis.toml:ro \
  --publish 127.0.0.1:8787:8787 kybisis
docker exec kybisis /kybisis link
```

All commands below work the same way, with `docker exec kybisis /kybisis` in front. To restore, stop the
container and run `restore` in a new one with the same volumes. Do not copy the volume while the service runs.

## In Home Assistant

[`integrations/home-assistant`](../integrations/home-assistant) has an app for the Supervisor, with its settings,
a page for administrators and [instructions](../integrations/home-assistant/kybisis/DOCS.md). It is not in any
app store yet. If Home Assistant puts back one of its backups, the server notices, and every vault waits for
an administrator as after `kybisis restore`.

## Everyday commands

| Command | |
|---|---|
| `sudo kybisis link` | A link that creates one vault. It works once, for 15 minutes. |
| `sudo kybisis status` | Certificate, number of vaults, disk space, longest queue of writes, last backup |
| `sudo kybisis quota show` | What each vault uses |
| `sudo kybisis quota set --vault=ID --mib 64` | A larger or smaller allowance for one vault |
| `sudo kybisis quota clear --vault=ID` | Back to the default |
| `sudo kybisis config check` | What is wrong with the edited configuration, or what it would change |
| `sudo kybisis reload` | Apply it without a restart |

Allowances apply at once, also to connected devices. A vault above its allowance keeps everything and
can be read, but cannot grow. Deleting something makes room, on any device while there is space for the deletion
itself, which needs a few hundred bytes. If there is not even that, or the allowance was lowered below what the vault
holds, deletions only take effect from an administrator's device. It puts a smaller copy in the vault's place, and the
other devices follow by themselves.

## Configuration

`/etc/kybisis/kybisis.toml`. Only `origin`, `listen`, `data_dir` and `[tls]` are required. Unknown names
are errors.

| Name | Default | |
|---|---|---|
| `origin` | | What apps connect to, such as `https://sync.example.org`. Do not change it later: devices store it. |
| `listen` | | Address and port |
| `data_dir` | | Relative to the configuration file |
| `create` | `"key"` | `"key"`: a new vault needs the password or a link. `"open"`: as long as there is no password, anyone who reaches the service can make one. Only for a service that strangers cannot reach. `"closed"`: no new vaults. |
| `password` | | What the first device of an app needs, 8 to 200 characters. Apps can [have it built in](apps.md#the-password). An address can make ten vaults at once, and then one every ten minutes. Wrong passwords count too. |
| `browser_origins` | `[]` | Web pages that may use the service, such as `["https://app.example"]` |
| `max_connections` | `4096` | |
| `relay` | `true` | Devices can meet here to connect. It passes on small encrypted messages for ten minutes and stores nothing on disk. |
| `log_requests` | `false` | Kind, status and duration of each request. Never which vault. |
| `[tls] mode` | | `"acme"`, `"files"` or `"off"` |
| `[tls] agree_tos`, `contact`, `directory`, `directory_ca` | | For `acme`. The default directory is Let's Encrypt. |
| `[tls] certificate`, `key` | | For `files`, in PEM, relative to the configuration file. `reload` reads them again. |
| `[tls] behind_proxy` | `false` | For `off`, when `origin` is `https` |
| `[storage] default_vault_mib` | `1` | For every vault without an allowance of its own |
| `[storage] fragment_kib`, `snapshot_page_kib` | `256` | Largest encrypted batch and page |
| `[storage] read_page_kib` | `1024` | Largest answer to one read of the log |
| `[storage] max_tail_entries` | `1024` | A device has to compact at this length of the log |
| `[storage] staging_pool_mib` | `512` | Shared by all unfinished uploads |
| `[storage] open_vaults` | `20` | With `create = "open"`: from this many vaults on, a new one needs a link. Vaults cannot be removed yet, so raise this when it is reached. |
| `[storage] disk_reserve_mib` | `1024` | Writes stop when less is free |
| `[backup] keep` | `7` | Daily copies in `data_dir/backups`. `0` turns them off. |

`origin`, `listen`, `data_dir`, `max_connections`, `[tls]` and `[backup]` need a restart:
`sudo systemctl restart kybisis`.

## Backup and restore

The daily copies are on the same disk, so they do not help when the machine is lost. Copy them
elsewhere, or write one to another place while the service runs:

```sh
sudo kybisis backup /mnt/backup
```

Only directories named like the one below, with both files in them, count as backups. The server never deletes
anything else there. It also leaves alone what has a date in the future, from a time when the clock was wrong:
`kybisis status` counts those, and you can delete them. The copy is checked before it gets its final name. Never copy `cell-0.db` with ordinary tools while the
service runs.

```sh
sudo systemctl stop kybisis
sudo kybisis restore --from /mnt/backup/kybisis-20261231T030000Z
sudo systemctl start kybisis
```

On a new machine, install first with the same domain, then restore. The database that was there is kept
beside the new one. If a restore is interrupted, the next start finishes it, or nothing has changed yet. If the database is missing
and something of a restore is there, the server does not start, and says what to do. After a restore every vault can be read but not changed, until one of its
administrators confirms it: a backup can be older than what the devices have seen. The devices then
send again what the backup lacks. `kybisis status` counts the vaults that still wait.

So a backup protects against losing the server. It does not bring back what someone deleted or changed by
mistake: that is what [restore points](native.md#earlier-times) on the devices are for.

Removing a device replaces its vault. `data_dir/backups/transitions` holds a small signed file for every
such replacement, and `restore` reads it, so a device that was removed after the backup stays out. When
you copy backups to another machine, copy that directory as well and keep it beside them. Without it,
the restored service accepts no writes from the removed device, but lets it read what the backup
contains until an administrator confirms.

A disk image or snapshot of a machine that was put back is also a restore, but the service cannot know
that. Run `kybisis restore` with a backup from it instead of just starting it.

## Moving to another server

Every vault can move to another server, and its devices follow without being connected again. It takes one
administrator's device and a setup link from the other server, because each vault moves by itself:

```sh
kybisis-client move "https://new.example.org/c#setup=..."
```

- The content is copied first. The vault takes no changes only for the last few requests, and changes made then
  wait on the devices.
- If something fails, `kybisis-client move` goes on where it stopped, and `kybisis-client move --cancel` gives
  it up. Any other administrator can do that too once the vault takes no more changes.
- **Keep the old server running** until every device has synchronized once. It tells them where the vault
  is now. A device that comes back after it is gone has to be connected again.
- **Make a new access code.** The one from before has the address of the old server.
- Web pages can only follow if the new server has their address under `browser_origins`. A browser extension
  asks for permission to use the new address, and a userscript needs a `@connect` line for it.
- The old server knows where the vault went, and keeps the backups it made.

## When something is wrong

Start with `sudo kybisis status` and `journalctl -u kybisis`. Devices keep all their edits while the server is away
or refuses them, and send them later. There is no hurry that would justify deleting something.

| What you see | What it means | What to do |
|---|---|---|
| `certificate  failed, next try in …` | Let's Encrypt cannot reach this machine on port 443, or the DNS name points elsewhere | Correct that. It tries again by itself. An existing certificate is used until it expires |
| `free on disk` is below `disk_reserve_mib` | The server takes no new changes. Reading, compacting and removing devices go on until half of that | Make space. The daily copies are in `data_dir/backups`, and each is as large as the database |
| `allowance refusals` grows | A vault is full | `quota show` says which. Raise its allowance, or let its user delete something |
| `awaiting confirmation` is not 0 | Vaults that wait since a restore | One of their administrators has to confirm, in the app or with `kybisis-client confirm` |
| `longest queue of writes` is in the thousands | The disk is slow, or something else uses it | Look at what else runs on it |
| `the daily backup failed` in the log | Mostly no space for another copy | Make space, then run `kybisis backup` once |
| `the writer failed; stopping` in the log | An error in the program. systemd starts it again, and nothing that was acknowledged is lost | Report it with the lines before it |
| `the database has layout …` in the log | The program is older than the one that used the database before | Install the newer one again |
| The machine is gone | | Install with the same domain on another one, [restore](#backup-and-restore), change the DNS entry |
| A user has lost every device | | The access code or an exported file. The operator cannot open a vault |
| Someone else had access to the machine | They could read which vaults there are, how large, when and from which addresses they are used. Not what is in them. They could also hold changes back | Set up a new machine from a backup. The keys to the content were never on the old one |

**Updating.** Run `install` of the new version. It keeps the configuration. A new version can change
the layout of the database, and then the old one does not open it any more. So make a backup first.

## How much it can take

[Measured numbers](load.md) are from a small machine that also ran the load. Two limits do not depend on the machine:

- The server remembers the signature of each request for a minute, so that nobody can send a request twice. There is
  room for about 1,000,000 of them, and 8,192 for each vault. That is about 15,000 signed requests in each second, and 136 for one vault.
  Whoever sends more is told to come back later.
- One thread writes to the database, and each group of changes waits for the disk once. A slow disk
  makes writes slow, and `kybisis status` shows it as a long queue. With a million vaults, `status` itself takes
  half a minute or more if the system has nothing of the database in memory, because it adds up all vaults.

A device that waits for news keeps a connection open. `max_connections` is 4,096 at first, so more devices than that need a
higher number. `kybisis install` lets the service open 65,536 files, and each connection is one.

## Not there yet

Limits per address for anything but connecting, removing a vault, and giving a server another address. A vault can [move](#moving-to-another-server) instead.

## Try it with two devices

`connect` prints a QR code and a link. The other device takes the link. Both then show a number, and
connect only after you say on both that it is the same. The device without a vault can also show the
code: `kybisis-client connect --relay https://sync.example.org --app notes`. For a device that cannot
scan, it also shows nine digits: `kybisis-client connect 123-456-789 --relay https://sync.example.org --app notes`.

```sh
kybisis-client create "https://sync.example.org/c#setup=..." --app notes
kybisis-client put list 1 title="Hello" done:=false
kybisis-client sync
kybisis-client connect
kybisis-client --data other.db connect "https://sync.example.org/c#connect=..." --app notes --name Laptop
kybisis-client --data other.db list list
kybisis-client devices
kybisis-client remove Laptop
```

`kybisis-client access-code` prints the access code, and makes one if there is none. It works on the device that made
the code or was connected with it. `--new` replaces the code, for when somebody else may know it. From anywhere, also when every device is lost, `recover` connects a
new one with it, as long as the service still has the vault. It does not replace a backup:

```sh
kybisis-client --data new.db recover "https://sync.example.org/c#recover=..."
```

`export` writes an encrypted copy that needs neither the service nor a device, and prints its passphrase
once. `import` adds what is missing, on any service. It changes and deletes nothing that is there, unless
`--overwrite` is given:

```sh
kybisis-client export notes.age
kybisis-client --data new.db import notes.age --preview
```

The file is in the [age](https://age-encryption.org) format, so other programs for that format open it
too. They need the passphrase exactly as it was printed, with capitals and hyphens. Tried with the format's
JavaScript library, not with the `age` program.
