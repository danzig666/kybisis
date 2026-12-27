# Running the server on Cloudflare

**Experimental. Do not use it for real data.** The protocol will change without a way to convert what
is stored. This version has run in Cloudflare's own program on a computer, but not at Cloudflare yet.

[`cloudflare`](../cloudflare) is a second server, for Cloudflare Workers. It needs no machine, no domain and no
certificate, and fits into the free plan. Apps cannot tell it from [the other one](server.md): both get the same
random requests in the tests, and have to give the same answers.

Cloudflare then stores the encrypted data, and sees IP addresses, sizes and times.

## Set it up

You need an account at Cloudflare, Git and Node 22.18 or newer.

```sh
git clone https://github.com/danzig666/kybisis
cd kybisis
npm ci
cd cloudflare
npx wrangler login                                                # opens the browser
npx wrangler deploy                                               # prints the address
node tools/operator.ts setup https://kybisis.<name>.workers.dev   # makes the operator's key
node tools/operator.ts link                                       # a link that creates one vault
```

Open the link with an app, or paste it there.

**Without links:** run `npx wrangler deploy --var CREATE:open` instead, also for every later version. Then apps need
only the address, and make their vaults themselves. So can anyone else who finds the address, until there are 100
vaults. They cannot see or change your data, but use up the free plan's limits, and vaults cannot be deleted yet.
After that many, a new one needs a link again.

To install a newer version later, run `git pull`, `npm ci` and
`npx wrangler deploy`, with `--var` if you used it. The data stays.

**Use a domain of your own if you have one,** under "Domains & Routes" of the Worker, and run `setup` again with
that address. Apps remember the address of their server. With your own domain, you can bring everything to another
server later, and no app notices. `workers.dev` belongs to Cloudflare.

To try it without an account, run `node tools/local.ts`. It runs on this computer and prints a link.

## Everyday commands

In the folder `cloudflare`:

| Command | What it does |
|---|---|
| `node tools/operator.ts link` | A link that creates one vault. It works once, for 15 minutes. |
| `node tools/operator.ts status` | What each vault uses |
| `node tools/operator.ts quota set <vault> <MiB>` | A larger or smaller allowance. `quota clear <vault>` goes back to the default. |
| `node tools/operator.ts backup <directory>` | A copy of everything |
| `node tools/operator.ts restore <backup>` | Puts a copy in place of everything that is there |

The key is in `cloudflare/operator.json`. Whoever has it can make vaults, and delete everything by restoring
something else, but cannot read any content. If it is lost or leaked, run `setup` again.

The settings are in [`wrangler.jsonc`](../cloudflare/wrangler.jsonc), with an explanation of each. Run
`npx wrangler deploy` after a change.

## What fits into the free plan

These numbers are calculated from [Cloudflare's limits](https://developers.cloudflare.com/durable-objects/platform/pricing/)
in December 2026, and not measured at Cloudflare.

| Limit per day | What uses it | Enough for |
|---|---|---|
| 100,000 requests | An app asks when it opens, when it comes back to the front, for every change, and about once an hour while it runs | About 2,000 devices with 50 requests each |
| | A [live](apps.md#live-or-not) app, while somebody looks at it: 72 an hour | About 1,400 hours of live apps, all together |
| 100,000 rows written | 5 for a change, measured on a computer, and a few more to clean up later. Looking writes nothing. | At least 10,000 changes |
| Running time | The whole service is one Durable Object, so apps that wait at the same time share it | Always |

- When a limit is reached, the service does not answer until midnight UTC. Apps go on with what they have, and send
  their changes afterwards.
- A vault has 1 MiB, unless you change that. All of them together have to fit into one Durable Object. Cloudflare's
  pages name 1 GB in one place and 5 GB in another as the limit for that.

## Backups

**Nothing makes them by itself.** Cloudflare keeps several copies, but those do not help against a mistake, a lost
account or a fault in this program. Run `backup` now and then. The copy is as confidential as the
database: it has no content that anyone could read, but shows who syncs how much.

The other server reads these copies, and the other way round. To move from Cloudflare to a server of your own at the
same address:

1. `node tools/operator.ts backup copies`
2. On the server, [restore](server.md#backup-and-restore) what that printed.
3. Let the domain lead to the new server.

As after every restore, each vault takes changes again once one of its administrators confirms it. If
the address changes, move [vault by vault](server.md#moving-to-another-server) instead.

## What is different

- Codes for connecting are in the database for ten minutes, not in memory. There can be 1,000 at the same
  time.
- A copy can have 48 MiB. Above that, neither `backup` nor `restore` works.
- After a quiet moment, the object has forgotten which requests it has seen. It refuses those that were signed
  before that moment, and apps sign them once more.
- There are no logs. `npx wrangler tail` shows faults while it runs, and also the addresses of requests, which
  name vaults.

**Not tested:** Cloudflare itself, so also its limits, its network and how it stops and moves objects. A large
number of vaults.
