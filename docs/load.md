# Measured load

Measured with [`tools/load`](../tools/load) on 26 December 2026. Nothing here is an estimate. **One small computer ran both the server and the
load**, so a server on a machine of its own can do more.

- AMD Ryzen 5 7600X, 4 of its cores and 12 GB of memory for a virtual machine (WSL2, Linux 6.18), with a virtual disk.
- HTTPS with HTTP/1.1, and a connection for each device. No backup ran meanwhile.
- 1,000,000 vaults with 7.6 GiB of content. Most have a few KiB, and one in 10,000 has 16 MiB. The database has 10 GiB.
- Each part took 60 seconds. Times are in milliseconds.

## 64 devices without a pause

In random vaults:

| Request | Per second | p50 | p95 | p99 | Longest | Errors |
|---|---:|---:|---:|---:|---:|---|
| Is there anything new? No | 7,899 | 7.3 | 13.9 | 21.3 | 114 | none |
| A change of 700 bytes | 2,804 | 16.5 | 46.7 | 63.4 | 2,111 | none |
| Everything from a vault with 16 MiB, 16 devices | 77 | 200 | 244 | 311 | 645 | none |

The downloads were 1,235 MiB in each second. The server used 1.1 to 2.4 cores and at most 180 MiB of memory. The write-ahead log had up to
5 MiB. At most 64 writes waited for their turn, which is one for each device.

## The turn of a month

The server does nothing by month. But it forgets receipts after 30 days, so many can expire at once. Here 533,889 expired within a second
while 64 devices wrote without a pause, and all were gone at the end:

| Request | Per second | p50 | p95 | p99 | Longest | Errors |
|---|---:|---:|---:|---:|---:|---|
| A change of 700 bytes | 2,860 | 17.3 | 48.9 | 61.3 | 97 | none |

That is as fast as without it.

## Devices that wait for news

100 changes were made in each second in vaults that somebody waited for. And 1,000 other devices in each second connected, asked once
and left. Their time counts from when they should have begun.

| | 10,000 waiting | 30,000 waiting |
|---|---:|---:|
| Memory for each | 28 KiB | 26 KiB |
| Memory of the server at most | 355 MiB | 917 MiB |
| From sending a change until the waiting device has it, p50 / p95 / p99 | 3.1 / 7.7 / 26.5 | 3.7 / 12.9 / 29.4 |
| Connecting and asking once, p50 / p95 / p99 | 3.6 / 17.2 / 87.8 | 2.6 / 22.4 / 82.2 |
| Errors | none | none |
| All lose the connection and come back at once: all are back after | 4.2 s | 25 s |

- **30,000 at once.** About 16,000 attempts failed before all were back. The server gave a handshake 10 seconds, and most of that was
  waiting for the processor. Now it gives 60. That was tried with 10,000 devices, and **not measured again with 30,000**.
- **A pause that is not explained.** The part with 10,000 devices ran five times. In two of the runs, everything stopped for several
  seconds: connecting took up to 7 and 10 seconds there, and nothing failed. The table has the last run. The other three had no pause, and one of them,
  recorded every half second, showed nothing unusual. It can be the virtual machine or the server.

## Limits

[The server's own limits](server.md#how-much-it-can-take) allow about 15,000 signed requests in each second on any machine.

**Not measured:** a server on a machine of its own, a slow disk, HTTP/2, a backup during the load, more than one hour, and real
networks.

## Try it

On Linux, with far less than above:

```sh
cargo build --release -p kybisis-server -p kybisis-load
target/release/kybisis-load --server target/release/kybisis --dir /tmp/load --report report.md --tls --seconds 5
```
