# zns-mempool

Copies incoming and outgoing Zcash payments for a set of viewing keys to Postgres.
[zecd](https://github.com/zecrocks/zecd) runs inside it and finds the payments.

```
full node  ->  zns-mempool (with zecd inside)  ->  Postgres
```

## How it works

1. Reads the active keys from `zn_view_keys`. Every key has its own table.
2. Gives them all to one zecd, which scans them together in one database.
3. Every 2 seconds, writes new and changed payments to the tables.
4. When a key changes, rebuilds zecd's database and carries on.

A payment goes `mempool` -> `confirmed`, or `mempool` -> `expired` if it is never mined.
See [docs/schema.md](docs/schema.md) for the tables.

| File | Job |
|---|---|
| `main.rs` | starts zecd and runs the loop |
| `wallets.rs` | writes zecd's settings and key files |
| `rows.rs` | turns a zecd transaction into table rows |
| `store.rs` | reads and writes Postgres |

Only shielded payments are detected.

## Run

Settings are in [.env.example](.env.example). `DATA_DIR` holds the viewing keys and
zecd's database, so keep it private. Losing it only costs a rescan.

To try it without touching the real tables, point `DATABASE_URL` at an empty Postgres that has
a copy of `zn_view_keys`, then compare the tables.

## Test

`cargo test` skips the Postgres test. To include it, use a throwaway database:

```sh
TEST_DATABASE_URL=postgres://... cargo test -- --include-ignored
```

## Docker build

For an x86-64 Linux server, including from an Apple Silicon Mac:

```sh
docker buildx build --platform linux/amd64 --load -t zns-mempool:zecd .
```

## Network upgrades

Set the new `zecd` version in `Cargo.toml` and rebuild. Its Zcash libraries are
pre-releases, so keep `Cargo.lock` on the versions from that zecd release: start from
its `Cargo.lock` rather than running `cargo update`.
