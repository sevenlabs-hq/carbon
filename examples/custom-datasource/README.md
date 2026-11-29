# Custom Datasource Example

This example demonstrates a complete custom `Datasource` implementation: an HTTP-polling source over public Solana RPC. It polls `getSignaturesForAddress` for the Jupiter v6 program at a fixed cadence, fetches each transaction with `getTransaction`, and emits `TransactionUpdate`s into the pipeline. The lesson is the **shape** of a real custom datasource — every concern a production source has to handle: cancellation at sleep boundaries, paging back to the newest signature of the previous poll (the watermark) so nothing in between is skipped, retrying a failed `getTransaction` on the next poll (three attempts in all), backing off when listing signatures fails, and emitting custom `Counter` metrics into Carbon's registry.

## Setup Instructions

### Step 1: Clone the Repository

To get started, clone the repository:

```sh
git clone git@github.com:sevenlabs-hq/carbon.git
cd carbon/examples/custom-datasource
```

### Step 2: Set Environment Variables

Create a `.env` file in the root of the example:

```env
RPC_URL=https://api.mainnet-beta.solana.com
RUST_LOG=info
```

- `RPC_URL`: Solana RPC HTTP endpoint that supports `getSignaturesForAddress` and `getTransaction`. Required. Public mainnet runs the example but can't keep up with Jupiter; production loads need a dedicated provider.
- `RUST_LOG`: log level. `info` shows decoded Jupiter swap instructions plus the periodic counters.

### Step 3: Build the Project

To compile the project, run the following command:

```sh
cargo build --release
```

### Step 4: Run the Pipeline

After building, run the pipeline using:

```sh
cargo run --release -p custom-datasource-carbon-example
```

The pipeline polls Jupiter v6 signatures every 5 seconds and fetches each new transaction, oldest first. The first poll takes the newest 100 signatures; each later poll lists every signature since the previous one. Runs indefinitely — exit with ctrl-C. Jupiter has more transactions than public mainnet's rate limits let you fetch one by one, so on the public endpoint the example falls behind; use a dedicated RPC to keep up.
