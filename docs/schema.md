# Scanner schema

## Payment destination and memo enrichment

The scanner adds nullable `payee_address text` and `payment_outputs jsonb`
columns to every configured reserve table. `recipient_address` remains the
watched wallet identity; it is **not** the outgoing destination.

`payee_address` contains the recovered receiver's canonical address when there
is one distinct non-change destination. It is null for multiple destinations
or an old row that has not yet been rescanned. A shielded output reveals the
receiver used, not the other receivers in the sender's original Unified Address.

`payment_outputs` preserves every non-change output with `pool`, `output_index`,
`payee_address`, `amount_zats`, decoded `memo`, and lossless 512-byte `memo_hex`.
The identity of one payment is `(recipient_address, txid, pool, output_index)`.
Amounts in the existing summary row still sum the non-change outputs. Fees are
transaction-level and must not be summed across individual payments.

The summary memo is the first **text memo from a non-change payment**. Change
memos never replace it. All individual memos remain available in
`payment_outputs`, including non-text memos via `memo_hex`.

Consumers may create a server-only `public.zn_payment_addresses(address text
primary key)` address book. The scanner decodes these with `zcash_keys` and adds
`payee_aliases` to each payment containing the book addresses with the same
receiver in that payment's pool. Matching must use exact amount plus recovered
receiver or one of these verified aliases, never amount or memo alone.

Older rows are filled in automatically: on its first run zecd reads each wallet's
whole history, and every row that differs is updated. Rows are never deleted.

All configuration and all detected outputs live in Supabase/Postgres. zecd keeps the viewing keys and its scan progress in `DATA_DIR`; that folder can be deleted at any time and is rebuilt by a rescan.

## Design

- One global config table: `zn_view_keys`.
- One reserve table per view key. The name is arbitrary and human-chosen: `zn_shithole`, `zn_crappoop`, `zn_waitlist_reserves_ops`, or anything else.
- The `zn_view_keys` row stores the exact reserve table name in `reserve_table_name`.
- Each reserve table is linked back to `zn_view_keys` through the stable `recipient_address`.

`recipient_address` is the natural primary key because, by design, each account table contains outputs for exactly one receiving address.

The scanner learns which physical table belongs to which view key by reading `reserve_table_name` directly from `zn_view_keys`.

---

## `zn_view_keys`

Single source of truth for what the scanner watches.

```sql
create table public.zn_view_keys (
    recipient_address   text primary key,
    view_key            text not null unique,
    reserve_table_name  text not null check (reserve_table_name ~ '^[a-zA-Z_][a-zA-Z0-9_]*$'),
    label               text,
    birthday_height     bigint,
    is_active           boolean not null default true,
    updated_at          timestamptz not null default now()
);
```

| Column | Meaning |
|--------|---------|
| `recipient_address` | The operator-chosen account identity. Should correspond to the UFVK's unified address, but the scanner does not validate it. Also the link to the per-account reserve table. |
| `view_key` | The canonical Unified Full Viewing Key (UFVK) the scanner uses to trial-decrypt. |
| `reserve_table_name` | The exact physical table where outputs for this view key are written, e.g. `zn_shithole`. |
| `label` | Optional human-readable name, e.g. `ops`, `treasury`, `shithole`. Used only for display/logging. |
| `birthday_height` | First block height to scan if the reserve table is empty. |
| `is_active` | If false, the scanner ignores this view key. |
| `updated_at` | Last time this config row changed. |

This table can live in `public`, but consider putting it in a non-browser schema such as `private` or `scanner` if your Supabase policies expose `public` tables to frontend clients.

The scanner reads every `is_active = true` row, uses `view_key` to trial-decrypt, and writes matches to `reserve_table_name`. `recipient_address` is not used during detection; it is only the database link and human identifier.

Operational rule: do not rename a reserve table directly. Instead create a new table and update `reserve_table_name` in `zn_view_keys`.

---

## Per-account reserve tables

One table per active view key. The name is arbitrary and chosen by you. The scanner reads `reserve_table_name` from `zn_view_keys` to know where to insert.

Concrete example:

```sql
create table public.zn_shithole (
    recipient_address text not null
        references public.zn_view_keys(recipient_address),

    txid              text not null,
    pool              text not null,
    amount_zats       bigint not null,
    is_outgoing       boolean not null default false,

    status            text not null default 'mempool'
        check (status in ('mempool', 'confirmed', 'expired')),

    blockheight       bigint,
    detected_at       timestamptz not null default now(),

    memo              text,

    primary key (recipient_address, txid, is_outgoing)
);

create index idx_zn_shithole_status_time
    on public.zn_shithole (status, detected_at);

create index idx_zn_shithole_blockheight
    on public.zn_shithole (blockheight desc nulls last);
```

Template for another account:

```sql
create table public.<table_name_you_choose> (
    recipient_address text not null
        references public.zn_view_keys(recipient_address),

    txid              text not null,
    pool              text not null,
    amount_zats       bigint not null,
    is_outgoing       boolean not null default false,

    status            text not null default 'mempool'
        check (status in ('mempool', 'confirmed', 'expired')),

    blockheight       bigint,
    detected_at       timestamptz not null default now(),

    memo              text,

    primary key (recipient_address, txid, is_outgoing)
);

create index idx_<table_name_you_choose>_status_time
    on public.<table_name_you_choose> (status, detected_at);

create index idx_<table_name_you_choose>_blockheight
    on public.<table_name_you_choose> (blockheight desc nulls last);
```

| Column | Meaning |
|--------|---------|
| `recipient_address` | Foreign key to `zn_view_keys`. Every row in this table has the same value. |
| `txid` | Transaction id, hex-encoded. |
| `pool` | Shielded pool(s) involved: `sapling`, `orchard`, `ironwood`, `transparent`, or `+`-joined for multi-pool (e.g. `orchard+sapling`). Payments *to* a transparent address of a watched wallet are not detected. |
| `amount_zats` | Total amount in integer zatoshis, summed across all outputs in this direction. |
| `is_outgoing` | `false` = incoming payment (external IVK). `true` = outgoing spend or change (OVK / internal IVK). |
| `status` | `mempool`, `confirmed`, or `expired`. |
| `blockheight` | Block height where this output was mined. Null for mempool outputs. |
| `detected_at` | When the scanner's own full node first saw the transaction. |
| `memo` | Decoded payment memo, if any. |
| `fee_zats` | Transaction fee. Usually null for incoming payments: zecd reports it only for transactions a watched wallet sent. |

Primary key identity: one transaction can have both incoming and outgoing sides for the same account, so `(recipient_address, txid, is_outgoing)` is the smallest unique key. Multiple outputs in the same direction (including across pools) are aggregated into a single row.

---

## Mapping view keys to reserve tables

The scanner joins the two pieces of information at startup:

1. `view_key` from `zn_view_keys` — used to trial-decrypt.
2. `reserve_table_name` from `zn_view_keys` — used to decide where to write detected outputs.

Example scanner query:

```sql
select recipient_address, view_key, birthday_height, reserve_table_name
from public.zn_view_keys
where is_active = true;
```

For each returned row, the scanner inserts into `reserve_table_name` with the same `recipient_address` value. The foreign key inside the reserve table validates that the address exists in `zn_view_keys`.

---

## Resume logic

zecd saves its progress in `DATA_DIR`, so a restart continues where it stopped.
A confirmed payment is written once zecd has its memo and payee. If a reorg drops
its block, the row goes back to `mempool`; if it is never mined, it becomes
`expired` at its real expiry height.

---

## Key refresh

The active keys are read again every 30 seconds. When a key is added, removed or
changed, or its `birthday_height` changes, zecd's database is rebuilt from the
oldest birthday. Existing rows stay; new payments are late until the rescan ends.

The old `zn_view_keys_changed` trigger is no longer used and can be dropped.

---

## What the scanner does not store

- No spend authority: viewing keys cannot spend.
- No parsed claim or memo interpretation.

The scanner only writes to the reserve tables. It never changes `zn_view_keys`.
