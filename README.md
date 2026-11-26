# tunneling-speed-race

Scheduled, on-chain speed races between [Tunneling](https://tunneling.trade) and other Solana
transaction senders (Helius Sender, Astralane, Nozomi).

## How a race works

1. Read the current durable nonce from `NONCE_ACCOUNT`.
2. Sign **two copies of the same transaction** with that nonce. The copies are identical except
   for the tip recipient — each side tips its own provider:

   | # | Instruction | Both copies |
   |---|---|---|
   | 1 | Advance the durable nonce | same nonce account |
   | 2 | Set compute unit limit | `COMPUTE_UNIT_LIMIT` |
   | 3 | Set compute unit price (priority fee) | `COMPUTE_UNIT_PRICE` |
   | 4 | Payload (see [Payload](#payload)) | identical |
   | 5 | Transfer the tip | same amount, each to its own provider's published tip account |

   It carries no memo or other marker, so a provider cannot tell a race transaction from
   ordinary traffic.
3. Open both connections ahead of time, then send both copies at the same moment
   (spawned together, in random order).
4. Poll the signatures. Both copies use the same nonce, so **at most one can ever land**. The one
   that lands won; the other is permanently invalid.

In the raw record, `valid: true` means both providers accepted their copy and one copy landed.
The public file counts races more strictly against Tunneling; see [Public data](#public-data).

## Schedule

`RACES_PER_DAY` races per UTC day per region. The day is cut into equal slots (50 → 28 min 48 s)
and each race is sent at a random moment inside its slot. Each day's opponents are a balanced list
(every competitor gets the same number of races, ±1) in a random order. Run one instance per
region, each on a machine in that region and pointed at that region's endpoints. Races are never
re-run.

Send times and opponent order come from a private seed (`SECRET_SEED`, or derived from the payer
key when unset), so they cannot be predicted from this code:

```
tunneling-speed-race schedule      # today's send times and opponents (private: do not share)
```

## Fees

Both sides of a race always pay the same tip and priority fee and request the same compute unit
limit. Each race draws its values from the ranges `TIP_LAMPORTS_MIN..MAX`,
`COMPUTE_UNIT_PRICE_MIN..MAX` and `COMPUTE_UNIT_LIMIT_MIN..MAX` (or a single `TIP_LAMPORTS` etc.),
so race transactions have no fixed fingerprint. `<PROVIDER>_TIP_LAMPORTS[_MIN|_MAX]` overrides the
tip range for races against one competitor. Keep the whole tip range above every competitor's
current minimum tip: providers reject lower tips outright, and their minimums change over time.
Check each provider's documentation, and use `probe` to confirm that a tip is accepted and lands.

## Payload

`PAYLOAD` decides what the transaction does besides advancing the nonce and tipping:

- `transfer` (default): nothing. The transaction only moves the tip.
- `pump`: a small pump.fun buy, the kind of trade most latency-sensitive traffic is. Two
  instructions: create the buyer's token account if it does not exist (idempotent), then
  `buy_exact_quote_in_v3`, which spends an exact amount of SOL on a coin's bonding curve
  ([pump program docs](https://github.com/pump-fun/pump-public-docs/blob/main/docs/instructions/TRADE_V3.md)).
  Each race picks a coin from `PUMP_MINTS` (only SOL-paired coins still on their bonding curve;
  cashback coins are skipped), an amount from `PUMP_SPEND_LAMPORTS_MIN..MAX`, a slippage floor
  from `PUMP_MIN_TOKENS_OUT_MIN..MAX` and one of pump's published buyback fee recipients. Both
  copies carry the same buy. If no listed coin qualifies, the race runs as a plain transfer and
  the record says why (`payload_fallback`).

The pump settings have **no defaults** and are not published: which coins and amounts an
operator uses would otherwise single out its race transactions on-chain. Raise
`COMPUTE_UNIT_LIMIT_*` for `pump` (a buy uses several times the compute of a transfer) and check a
configuration before running it:

```
./target/release/tunneling-speed-race simulate 3   # build and simulate race transactions, send nothing
```

## Run

```
cp .env.example .env        # fill in keys, wallet, region, seed and ranges
cargo build --release
./target/release/tunneling-speed-race probe helius 3    # solo sends: is the tip accepted, does it land?
./target/release/tunneling-speed-race once astralane    # one race now
./target/release/tunneling-speed-race run               # race on schedule, forever
```

Run `run` under a process supervisor (systemd, supervisord). Each race is appended as one JSON
line to `RESULTS_FILE`; probes go to `probes.jsonl` next to it.

With `NONCE_ACCOUNT` left empty, the nonce account is derived from the payer (seed
`speed-race-<REGION>`) and created on first start. With `PAYER_KEYPAIR=PLACEHOLDER`, `run` waits
for the key instead of exiting.

## Public data

`PUBLIC_FILE` (`results/public-<REGION>.json`) is what a public board reads. It is designed so
that no individual race transaction can be picked out from it:

- it is rewritten only every six hours, at 00:00, 06:00, 12:00 and 18:00 UTC, and holds only races
  from finished six-hour blocks (last 35 days), so neither its contents nor the moment it changes
  reveal when a race was sent;
- times are rounded down to the hour, and race ids are opaque hashes;
- it contains no signature, slot, tip or fee. Each landed race instead carries a **proof**:
  `sha256("<day key>:<winner signature>")`, shown as its first and last four hex characters.

```jsonc
{ "version": 2, "region": "fra", "published_through": 1795413600000, "next_batch_at": 1795435200000,
  "races_per_day": 50,
  "races": [ { "id": "75e68a790722", "hour": 1795392000000, "rival": "helius",
               "result": "won", "reason": null, "proof": "4cb9…52b6" } ] }
```

Each race is counted strictly against Tunneling:

| Result | When |
|---|---|
| `won` | our copy landed and the competitor had accepted its copy |
| `lost` | the competitor's copy landed, whatever happened on our side |
| `void` | not counted: the competitor rejected its copy, or neither copy landed (reason published) |

### Verifying a proof

Every UTC day has its own proof key, derived from the private seed. To prove a race,
`tunneling-speed-race prove <public id>` prints the race's full signature and its day key:

```
printf '%s' '<day key>:<signature>' | sha256sum    # must match the proof on the board
```

The signature can then be looked up on any Solana explorer. Revealing a day key lets anyone match
every proof of that day, and nothing else.

## Raw record (private)

```jsonc
{
  "race_id": "fra-20261119-07",
  "region": "fra",
  "scheduled_at_ms": 1763537184000,   // planned send time
  "sent_at_ms": 1763537184002,
  "send_slot": 471292837,
  "send_leader": "…",                  // leader identity of send_slot
  "leader_path": [                     // leaders from send_slot to the winner's landing slot, one entry per run
    { "slot": 471292836, "identity": "…", "client": "JitoLabs", "version": "…" }   // as reported in gossip
  ],
  "nonce_account": "…", "nonce": "…",
  "tip_lamports": …, "compute_unit_price": …, "compute_unit_limit": …,   // this race's draw
  "payload": "pump",                   // or "transfer"
  "pump": { "mint": "…", "spend_lamports": …, "min_tokens_out": … },     // the buy, if payload is pump
  "payload_fallback": null,            // why a pump race ran as a transfer, if it did
  "tunneling": { "provider": "tunneling", "signature": "…", "tip_account": "…",
                 "send": { "accepted": true, "http_status": 200, "response_ms": 1, "error": null },
                 "landed_slot": 471292840, "landed_leader": "…", "landed_err": null },
  "rival":     { "provider": "helius", … "landed_slot": null },
  "winner": "tunneling",
  "valid": true
}
```

Records written before leaders were recorded get them added when `run` starts, marked
`"leaders_backfilled": true` (their client and version are the ones current at backfill time); records that
have leaders but no client name get it the same way, marked `"client_backfilled": true`. None of the
leader fields are published: with the hour, a leader narrows a race down to a few slots.

## License

MIT. See [LICENSE](LICENSE).
