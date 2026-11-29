# Jetstreamer Example

This example demonstrates how to backfill historical Token-2022 activity over a slot range via the Jetstream API (Solana Foundation's Old Faithful archive). It downloads every block in the range and filters the transactions in Carbon, uses multi-threaded fetch for higher throughput than serial RPC polling, and exits once the last slot of the range is processed, for a range in an epoch Old Faithful has archived.

## Setup Instructions

### Step 1: Clone the Repository

```sh
git clone git@github.com:sevenlabs-hq/carbon.git
cd carbon/examples/jetstreamer
```

### Step 2: Set Environment Variables

Create a `.env` file in the root of the example and set `RUST_LOG=info`: the example logs everything at `info`, so without it nothing is printed. The default constructor uses the Solana Foundation's public Old Faithful endpoint, and the other variables override the backfill window and fetch concurrency:

```env
START_SLOT=415500000
END_SLOT=415500999
WORKER_COUNT=4
STATS_INTERVAL_SLOTS=100
RUST_LOG=info
```

- `START_SLOT`: first slot to backfill. Defaults to `415500000`.
- `END_SLOT`: last slot to backfill. Defaults to `415500999`.
- `WORKER_COUNT`: parallel firehose workers. Defaults to `4`.
- `STATS_INTERVAL_SLOTS`: Jetstreamer stats-tracking interval, in slots. Defaults to `100`.
- `RUST_LOG`: log level. `info` shows decoded Token-2022 instructions and the final `backfill complete` message.

The transaction filter is configured in [`src/main.rs`](src/main.rs). It runs after the download, so it doesn't make the download smaller: the default window of 1,000 slots is about 1.6 GB of archive data, and a full epoch (432,000 slots) is about 700 GB.

### Step 3: Build the Project

To compile the project, run the following command:

```sh
cargo build --release
```

### Step 4: Run the Pipeline

After building, run the pipeline using:

```sh
cargo run --release -p jetstreamer-carbon-example
```

The pipeline processes the configured slot range and exits after its last slot. Old Faithful holds only finished epochs, so for slots it hasn't archived yet the example keeps retrying the download and doesn't exit. Throughput depends on your bandwidth and `WORKER_COUNT`. Keep the download size above in mind before you widen `START_SLOT` / `END_SLOT`.
