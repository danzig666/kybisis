# Security

**There are only pre-releases for testing, and nobody independent has reviewed the protocol.** Do not put anything into Kybisis that must stay
secret.

## Reporting a problem

Until the first real release, please open an [issue](https://github.com/danzig666/kybisis/issues). Nobody depends on Kybisis yet, so a
public report harms nobody. This page will name a private way before there is a release.

Please leave out your own keys, connection codes, recovery sheets and databases. A problem that needs one can be shown with a new
vault.

## What counts

[For reviewers](docs/review.md#what-is-claimed) lists what Kybisis claims. Whatever breaks one of the claims is a security problem.
What is known and open is in the same document and in [status](docs/status.md).

## Checking a build

There is nothing to download yet. The [release workflow](.github/workflows/release.yml) builds every file twice, compares them, and signs
their checksums with GitHub's attestations. A file from it can be checked with

```sh
gh attestation verify <file> --repo danzig666/kybisis
```
