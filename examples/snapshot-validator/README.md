# snapshot-validator

Loads accounts from a Solana validator snapshot — either downloaded from a validator's RPC endpoint or read from a locally-extracted ledger directory. Filters at the snapshot layer by program owner and/or specific account pubkey, decodes each match through a generic passthrough decoder, and also wires the `account_deletions` pipe (the snapshot source produces both). Exits cleanly via `ProcessPending` when the snapshot drains.

## Setup Instructions

### Step 1: Clone the Repository

```sh
git clone git@github.com:sevenlabs-hq/carbon.git
cd carbon/examples/snapshot-validator
```

### Step 2: Set Environment Variables

Create a `.env` file in the example directory:

```env
# Snapshot source — set ONE of:
VALIDATOR_URL=https://api.mainnet-beta.solana.com
# SNAPSHOT_PATH=/path/to/extracted/ledger

# Filters — set at least ONE of PROGRAM_OWNERS or ACCOUNT_IDS:
PROGRAM_OWNERS=TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA
# ACCOUNT_IDS=EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v

RUST_LOG=info
```

- `VALIDATOR_URL` — base URL of a validator's RPC endpoint, without a file name. Carbon appends `/genesis.tar.bz2` and `/snapshot.tar.bz2` and downloads both into `ledger/` in the working directory.
- `SNAPSHOT_PATH` — local path to a ledger directory with `genesis.tar.bz2` and a full snapshot archive in `snapshots/`. Carbon only reads them: it unpacks into a `carbon-snapshot` folder inside the directory and removes it when the scan is done, or at the start of the next run if the process was killed.
- One of `VALIDATOR_URL` or `SNAPSHOT_PATH` is required.
- `PROGRAM_OWNERS` — comma-separated list of program owner pubkeys. Only accounts owned by one of these programs are loaded.
- `ACCOUNT_IDS` — comma-separated list of specific account pubkeys to load.
- At least one of `PROGRAM_OWNERS` or `ACCOUNT_IDS` is required.
- `RUST_LOG` — `info` shows each loaded account and any deletions.

A mainnet snapshot is about 130 GB compressed, so make sure you have the disk and memory.

The loader keeps a file open for each account storage, up to about 432,000 on mainnet. Carbon raises the soft limit on open files to the hard limit, or to 1,000,000 if the hard limit is higher, and logs a warning when the limit ends up below 1,000,000. If you see that warning, raise the hard limit (`ulimit -Hn`, or `LimitNOFILE=` for a systemd service). On macOS the kernel also limits each process to `kern.maxfilesperproc` open files, whatever the soft limit says.

### Step 3: Build

```sh
cargo build --release
```

### Step 4: Run

```sh
cargo run --release -p snapshot-validator-carbon-example
```
